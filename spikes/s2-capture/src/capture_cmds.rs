//! `capture`, `border`, `secondary` and `encoder-test` subcommands.

use std::process::ExitCode;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowRect, HWND_TOP, IsIconic, IsWindow, SW_MINIMIZE, SW_RESTORE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos, ShowWindow,
};
use windows::core::Interface;

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::encoder::ImageFormat;
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::{flag, opt, probe, require_hwnd, seconds_arg, wininfo};

/// Stats shared between the capture callback thread and the main thread.
#[derive(Default)]
pub struct Stats {
    pub frames: u64,
    pub errors: u64,
    /// Milliseconds since capture start, one entry per delivered frame.
    pub arrivals_ms: Vec<f64>,
    /// Frame timestamp (QPC domain) to arrival, in ms.
    pub latencies_ms: Vec<f64>,
    /// Copy-to-"encode"-texture time per frame (encoder-test only), in ms.
    pub copy_ms: Vec<f64>,
    /// Staging copy + Map + checksum per frame (encoder-test only), in ms.
    pub readback_ms: Vec<f64>,
    /// Frame timestamp (QPC domain) to `Present` return (proxy only), in ms.
    pub present_ms: Vec<f64>,
    pub size: (u32, u32),
    pub fg_attempts: u64,
    pub fg_ok: u64,
    pub forwarded: u64,
}

/// Locks a mutex, recovering from poisoning (prototype tolerance).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Current QPC time in milliseconds (matches `Frame::timestamp`, which is
/// `SystemRelativeTime` — QPC-based, in 100 ns units).
pub fn qpc_ms() -> f64 {
    let mut count = 0i64;
    let mut freq = 0i64;
    // SAFETY: out-pointers are valid locals.
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    if freq == 0 {
        return 0.0;
    }
    count as f64 * 1000.0 / freq as f64
}

/// Flags passed into the capture handler via `Context`.
pub struct Flags {
    pub stats: Arc<Mutex<Stats>>,
    /// Directory to save periodic PNG frames into (visual verification).
    pub dump_dir: Option<String>,
    /// Measure copy + readback cost per frame (encoder-test).
    pub measure_copy: bool,
}

/// windows-capture frame handler used by `capture`, `secondary` and
/// `encoder-test`.
pub struct Handler {
    stats: Arc<Mutex<Stats>>,
    dump_dir: Option<String>,
    measure_copy: bool,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    start: Instant,
    encode_tex: Option<ID3D11Texture2D>,
    staging: Option<ID3D11Texture2D>,
    seen: u64,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Flags;
    type Error = windows::core::Error;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            stats: ctx.flags.stats,
            dump_dir: ctx.flags.dump_dir,
            measure_copy: ctx.flags.measure_copy,
            device: ctx.device,
            context: ctx.device_context,
            start: Instant::now(),
            encode_tex: None,
            staging: None,
            seen: 0,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let arrival_ms = self.start.elapsed().as_secs_f64() * 1000.0;
        let ts_ms = frame
            .timestamp()
            .map(|t| t.Duration as f64 / 10_000.0)
            .unwrap_or(0.0);
        let latency = qpc_ms() - ts_ms;

        self.seen += 1;
        {
            let mut s = lock(&self.stats);
            s.frames += 1;
            s.arrivals_ms.push(arrival_ms);
            s.latencies_ms.push(latency);
            s.size = (frame.width(), frame.height());
        }

        // Periodic PNG dumps for visual verification (e.g. secondary windows).
        if let Some(dir) = &self.dump_dir {
            // Save frame 1 and then roughly one frame per second.
            if self.seen == 1 || self.seen % 30 == 0 {
                let path = format!("{dir}/frame-{:04}.png", self.seen);
                if let Err(e) = frame.save_as_image(&path, ImageFormat::Png) {
                    eprintln!("save {path}: {e}");
                }
            }
        }

        if self.measure_copy {
            self.measure_copy_cost(frame);
        }
        Ok(())
    }
}

impl Handler {
    /// "Encode" stand-in: GPU copy into a private texture, then a CPU readback
    /// (staging + Map + checksum), each timed separately.
    fn measure_copy_cost(&mut self, frame: &mut Frame) {
        let src_tex: &ID3D11Texture2D = frame.as_raw_texture();
        let (w, h) = (frame.width(), frame.height());

        if self.encode_tex.is_none() {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            // SAFETY: `desc` is a valid texture description; out-param is valid.
            let mut encode_tex: Option<ID3D11Texture2D> = None;
            let _ = unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut encode_tex))
            };
            self.encode_tex = encode_tex;
            let mut sdesc = desc;
            sdesc.Usage = D3D11_USAGE_STAGING;
            sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            // SAFETY: as above, with a staging description.
            let mut staging: Option<ID3D11Texture2D> = None;
            let _ = unsafe {
                self.device
                    .CreateTexture2D(&sdesc, None, Some(&mut staging))
            };
            self.staging = staging;
        }
        let (Some(encode), Some(staging)) = (&self.encode_tex, &self.staging) else {
            lock(&self.stats).errors += 1;
            return;
        };

        // SAFETY: COM calls on the capture thread; resources are same-device,
        // same-size BGRA textures created above.
        unsafe {
            let src: ID3D11Resource = match src_tex.cast() {
                Ok(r) => r,
                Err(_) => {
                    lock(&self.stats).errors += 1;
                    return;
                }
            };
            let dst_e: ID3D11Resource = match encode.cast() {
                Ok(r) => r,
                Err(_) => {
                    lock(&self.stats).errors += 1;
                    return;
                }
            };
            let dst_s: ID3D11Resource = match staging.cast() {
                Ok(r) => r,
                Err(_) => {
                    lock(&self.stats).errors += 1;
                    return;
                }
            };

            let t0 = Instant::now();
            self.context.CopyResource(&dst_e, &src);
            let copy_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let t1 = Instant::now();
            self.context.CopyResource(&dst_s, &src);
            let mut sum: u64 = 0;
            let mut mapped =
                windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
            match self
                .context
                .Map(&dst_s, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            {
                Ok(()) => {
                    let bytes = std::slice::from_raw_parts(
                        mapped.pData as *const u8,
                        (mapped.RowPitch * h) as usize,
                    );
                    for chunk in bytes.chunks(4096) {
                        sum = sum.wrapping_add(chunk[0] as u64);
                    }
                    self.context.Unmap(&dst_s, 0);
                }
                Err(e) => {
                    eprintln!("Map failed: {e}");
                    lock(&self.stats).errors += 1;
                }
            }
            let readback_ms = t1.elapsed().as_secs_f64() * 1000.0;
            let _ = sum; // keep the checksum alive

            let mut s = lock(&self.stats);
            s.copy_ms.push(copy_ms);
            s.readback_ms.push(readback_ms);
        }
    }
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

fn latency_line(label: &str, data: &[f64]) {
    if data.is_empty() {
        println!("  {label}: n/a");
        return;
    }
    let mut v = data.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let avg: f64 = v.iter().sum::<f64>() / v.len() as f64;
    println!(
        "  {label}: avg {:.2} ms | p50 {:.2} | p95 {:.2} | max {:.2}",
        avg,
        pct(&v, 0.5),
        pct(&v, 0.95),
        v[v.len() - 1]
    );
}

/// Prints the standard frame-arrival report.
fn report(stats: &Stats, seconds: u64) {
    println!("\n=== capture report ===");
    println!("  frames delivered : {}", stats.frames);
    println!("  wall time        : {seconds} s");
    println!(
        "  achieved fps     : {:.1} (WGC only delivers frames when the window repaints)",
        stats.frames as f64 / seconds.max(1) as f64
    );
    println!("  last frame size  : {}x{}", stats.size.0, stats.size.1);
    println!("  errors           : {}", stats.errors);
    latency_line("frame timestamp -> callback latency", &stats.latencies_ms);
    latency_line("GPU copy (encode stand-in)", &stats.copy_ms);
    latency_line("staging map+readback (decode stand-in)", &stats.readback_ms);
    latency_line("frame timestamp -> present done", &stats.present_ms);

    if !stats.arrivals_ms.is_empty() {
        println!("  arrivals per second:");
        let mut buckets = vec![0u32; seconds as usize];
        for a in &stats.arrivals_ms {
            let b = (*a / 1000.0) as usize;
            if b < buckets.len() {
                buckets[b] += 1;
            }
        }
        for (i, n) in buckets.iter().enumerate() {
            println!("    [{i:>2}s, {:>2}s): {n} frames", i + 1);
        }
    }
}

/// Tries `strict` settings first, falls back to all-default on failure
/// (older builds reject border/secondary settings).
fn start_capture(
    hwnd: HWND,
    flags: Flags,
) -> Option<windows_capture::capture::CaptureControl<Handler, windows::core::Error>> {
    let win = Window::from_raw_hwnd(hwnd.0);
    if !win.is_valid() {
        eprintln!(
            "window 0x{:x} is not capturable (is_valid() failed)",
            hwnd.0 as usize
        );
        return None;
    }
    let strict = Settings::new(
        win,
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Exclude,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        Flags {
            stats: flags.stats.clone(),
            dump_dir: flags.dump_dir.clone(),
            measure_copy: flags.measure_copy,
        },
    );
    match Handler::start_free_threaded(strict) {
        Ok(c) => {
            println!("capture started (borderless, no cursor)");
            Some(c)
        }
        Err(e) => {
            println!("strict settings failed ({e:?}); retrying with defaults");
            let fallback = Settings::new(
                Window::from_raw_hwnd(hwnd.0),
                CursorCaptureSettings::Default,
                DrawBorderSettings::Default,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Default,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                flags,
            );
            match Handler::start_free_threaded(fallback) {
                Ok(c) => {
                    println!("capture started (default settings)");
                    Some(c)
                }
                Err(e2) => {
                    eprintln!("capture failed: {e2:?}");
                    None
                }
            }
        }
    }
}

/// `s2-capture capture --hwnd 0x… [--seconds N] [--minimize] [--offscreen] [--dump DIR]`
pub fn cmd_capture(args: &[String]) -> ExitCode {
    let hwnd = require_hwnd(args);
    let seconds = seconds_arg(args, 8);
    let do_minimize = flag(args, "--minimize");
    let do_offscreen = flag(args, "--offscreen");
    let dump_dir = opt(args, "--dump");

    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            eprintln!("0x{:x} is not a window", hwnd.0 as usize);
            return ExitCode::FAILURE;
        }
        if IsIconic(hwnd).as_bool() {
            println!("NOTE: the window is minimised — WGC cannot capture it; expect 0 frames.");
        }
    }
    println!("os: {}", wininfo::os_version_string());

    if let Some(d) = &dump_dir {
        let _ = std::fs::create_dir_all(d);
    }

    let stats = Arc::new(Mutex::new(Stats::default()));
    let control = match start_capture(
        hwnd,
        Flags {
            stats: stats.clone(),
            dump_dir,
            measure_copy: false,
        },
    ) {
        Some(c) => c,
        None => return ExitCode::FAILURE,
    };

    // Scenario manipulation on a helper thread so the main thread can sleep.
    if do_minimize || do_offscreen {
        let raw = hwnd.0 as usize;
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(1));
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            unsafe {
                if do_minimize {
                    println!("  [scenario] minimising window for ~2s …");
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                    thread::sleep(Duration::from_secs(2));
                    println!("  [scenario] restoring window");
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                if do_offscreen {
                    let mut r = windows::Win32::Foundation::RECT::default();
                    // SAFETY: `r` is a valid out-pointer; hwnd is a real window.
                    let _ = GetWindowRect(hwnd, &mut r);
                    let w = r.right - r.left;
                    let h = r.bottom - r.top;
                    println!("  [scenario] moving window ~75% off the left screen edge for ~2s …");
                    // SAFETY: moving a normal top-level window; restored below.
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        r.left - (w * 3 / 4),
                        r.top,
                        w,
                        h,
                        SWP_NOZORDER | SWP_SHOWWINDOW,
                    );
                    thread::sleep(Duration::from_secs(2));
                    println!("  [scenario] moving window back");
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        r.left,
                        r.top,
                        w,
                        h,
                        SWP_NOZORDER | SWP_SHOWWINDOW,
                    );
                }
            }
        });
    } else {
        println!("Tip: cover / uncover the window during the run to see frame flow change.");
    }

    thread::sleep(Duration::from_secs(seconds));
    if let Err(e) = control.stop() {
        eprintln!("stop failed: {e}");
    }
    let s = lock(&stats);
    report(&s, seconds);
    if s.frames == 0 {
        println!("  (0 frames — window static, minimised, or not capturable)");
    }
    ExitCode::SUCCESS
}

/// `s2-capture border [--hwnd 0x…]` — defaults to the current foreground window.
pub fn cmd_border(args: &[String]) -> ExitCode {
    println!("os: {}", wininfo::os_version_string());
    println!(
        "note: IsBorderRequired requires build >= 20348; borderless access for\n\
         unpackaged apps goes through GraphicsCaptureAccess::RequestAccessAsync."
    );
    let hwnd = match opt(args, "--hwnd").as_deref().and_then(crate::parse_hwnd) {
        Some(h) => h,
        None => {
            // SAFETY: no out-params.
            let fg = unsafe { GetForegroundWindow() };
            println!(
                "no --hwnd given; using foreground window 0x{:x}",
                fg.0 as usize
            );
            fg
        }
    };
    match probe::probe_session(hwnd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("probe failed: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `s2-capture secondary --hwnd 0x… [--seconds N] [--dump DIR]`
pub fn cmd_secondary(args: &[String]) -> ExitCode {
    let hwnd = require_hwnd(args);
    let seconds = seconds_arg(args, 15);
    let dump_dir = opt(args, "--dump").unwrap_or_else(|| "out/secondary".into());
    let _ = std::fs::create_dir_all(&dump_dir);

    println!("os: {}", wininfo::os_version_string());
    if wininfo::os_build() < 26100 {
        println!("build < 26100: IncludeSecondaryWindows is not expected to be available.");
    }
    if let Err(e) = probe::probe_session(hwnd) {
        eprintln!("probe failed: {e}");
    }

    println!("\n>>> Open menus / dropdowns / hover tooltips in the target window NOW <<<");
    let stats = Arc::new(Mutex::new(Stats::default()));
    let win = Window::from_raw_hwnd(hwnd.0);
    let settings = Settings::new(
        win,
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Include,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        Flags {
            stats: stats.clone(),
            dump_dir: Some(dump_dir.clone()),
            measure_copy: false,
        },
    );
    match Handler::start_free_threaded(settings) {
        Ok(control) => {
            thread::sleep(Duration::from_secs(seconds));
            if let Err(e) = control.stop() {
                eprintln!("stop failed: {e}");
            }
            let s = lock(&stats);
            report(&s, seconds);
            println!("  frames saved to {dump_dir}/ — inspect them for menus/tooltips.");
        }
        Err(e) => {
            eprintln!("secondary capture failed to start: {e:?}");
            println!("  (likely SecondaryWindowsUnsupported on this build)");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// `s2-capture encoder-test --hwnd 0x… [--seconds N]`
pub fn cmd_encoder_test(args: &[String]) -> ExitCode {
    let hwnd = require_hwnd(args);
    let seconds = seconds_arg(args, 10);
    println!("os: {}", wininfo::os_version_string());
    println!("measuring GPU copy + CPU readback cost per frame (codec stand-in)");

    let stats = Arc::new(Mutex::new(Stats::default()));
    let control = match start_capture(
        hwnd,
        Flags {
            stats: stats.clone(),
            dump_dir: None,
            measure_copy: true,
        },
    ) {
        Some(c) => c,
        None => return ExitCode::FAILURE,
    };
    thread::sleep(Duration::from_secs(seconds));
    if let Err(e) = control.stop() {
        eprintln!("stop failed: {e}");
    }
    let s = lock(&stats);
    report(&s, seconds);
    ExitCode::SUCCESS
}
