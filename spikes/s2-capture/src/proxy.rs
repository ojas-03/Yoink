//! `proxy` subcommand — the S2 pass criterion.
//!
//! Captures the source window with WGC and presents every frame into a second,
//! plain Win32 window (the "proxy"). Mouse and key events in the proxy are
//! mapped into the source window's client area and injected with `SendInput`
//! at the mapped screen coordinates after bringing the source to the
//! foreground.
//!
//! Single-cursor reality of the spike: `SendInput` moves the REAL cursor to
//! the source window's actual location, so it teleports away from the proxy.
//! That is the known limitation of this injection scheme and is one of the
//! measurements this spike records.

use std::ffi::c_void;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN,
    DXGI_MODE_SCALING_UNSPECIFIED, DXGI_MODE_SCANLINE_ORDER_UNSPECIFIED, DXGI_RATIONAL,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FULLSCREEN_DESC, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
    SetActiveWindow, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{IUnknown, Interface, PCWSTR, w};

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::capture_cmds::{Stats, lock, qpc_ms};
use crate::{require_hwnd, wininfo};

/// Per-proxy state stored behind GWLP_USERDATA for the wndproc.
struct ProxyState {
    source: HWND,
    stats: Arc<Mutex<Stats>>,
    /// Last forwarded source-space client point (for wheel events).
    last_src_pt: POINT,
}

fn state_of(hwnd: HWND) -> *mut ProxyState {
    // SAFETY: set in WM_NCCREATE and cleared in WM_NCDESTROY.
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ProxyState }
}

/// Tries hard to make `src` the foreground window. Records attempts/successes.
fn ensure_foreground(st: &mut ProxyState) {
    let src = st.source;
    st.stats_ok_attempt();
    unsafe {
        if GetForegroundWindow() == src {
            st.stats_ok();
            return;
        }
        let _ = SetForegroundWindow(src);
        if GetForegroundWindow() != src {
            // AttachThreadInput trick: borrow the foreground thread's right to
            // change the foreground window.
            let cur = GetCurrentThreadId();
            let fg = GetWindowThreadProcessId(GetForegroundWindow(), None);
            let tgt = GetWindowThreadProcessId(src, None);
            let _ = AttachThreadInput(cur, fg, true);
            let _ = AttachThreadInput(cur, tgt, true);
            let _ = SetForegroundWindow(src);
            let _ = BringWindowToTop(src);
            let _ = SetActiveWindow(src);
            let _ = AttachThreadInput(cur, fg, false);
            let _ = AttachThreadInput(cur, tgt, false);
        }
        if GetForegroundWindow() == src {
            st.stats_ok();
        }
    }
}

impl ProxyState {
    fn stats_ok_attempt(&mut self) {
        lock(&self.stats).fg_attempts += 1;
    }
    fn stats_ok(&mut self) {
        lock(&self.stats).fg_ok += 1;
    }
    fn stats_forwarded(&mut self) {
        lock(&self.stats).forwarded += 1;
    }
}

/// Maps a proxy client coordinate to the source window's screen coordinate.
fn map_to_source(src: HWND, proxy: HWND, px: i32, py: i32) -> Option<POINT> {
    unsafe {
        let mut sr = RECT::default();
        let mut pr = RECT::default();
        let _ = GetClientRect(src, &mut sr);
        let _ = GetClientRect(proxy, &mut pr);
        if sr.right <= sr.left || pr.right <= pr.left {
            return None;
        }
        let sw = (sr.right - sr.left).max(1);
        let sh = (sr.bottom - sr.top).max(1);
        let pw = (pr.right - pr.left).max(1);
        let ph = (pr.bottom - pr.top).max(1);
        let sx = px * sw / pw;
        let sy = py * sh / ph;
        let mut pt = POINT { x: sx, y: sy };
        // SAFETY: `pt` is a valid in/out pointer; if conversion fails we still
        // forward using the raw client point (harmless for a spike).
        let _ = ClientToScreen(src, &mut pt);
        Some(pt)
    }
}

/// Injects a mouse event at absolute virtual-screen coordinates.
fn send_mouse_abs(x: i32, y: i32, flags: u32, data: u32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        let nx = ((x - vx) * 65535) / (vw - 1).max(1);
        let ny = ((y - vy) * 65535) / (vh - 1).max(1);
        let mi = MOUSEINPUT {
            dx: nx,
            dy: ny,
            mouseData: data,
            dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS(
                flags | MOUSEEVENTF_MOVE.0 | MOUSEEVENTF_ABSOLUTE.0 | MOUSEEVENTF_VIRTUALDESK.0,
            ),
            time: 0,
            dwExtraInfo: 0,
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi },
        };
        // SAFETY: `input` is a valid single-element array.
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

fn forward_mouse(st: &mut ProxyState, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    unsafe {
        if !IsWindow(Some(st.source)).as_bool() || IsIconic(st.source).as_bool() {
            return;
        }
    }
    let (px, py) = (
        (lparam.0 & 0xffff) as i16 as i32,
        ((lparam.0 >> 16) & 0xffff) as i16 as i32,
    );

    if msg == WM_MOUSEWHEEL {
        // lParam for wheel messages is in screen coords; the delta is in the
        // high word of wParam. Move to the last forwarded source point first so
        // the wheel lands on the source window.
        let delta = ((wparam.0 >> 16) as i16) as i32;
        ensure_foreground(st);
        let pt = st.last_src_pt;
        if pt.x != 0 || pt.y != 0 {
            send_mouse_abs(pt.x, pt.y, MOUSEEVENTF_WHEEL.0, delta as u32);
            st.stats_forwarded();
        }
        return;
    }

    let Some(pt) = map_to_source(st.source, hwnd, px, py) else {
        return;
    };
    st.last_src_pt = pt;

    // `send_mouse_abs` always ORs in MOVE|ABSOLUTE|VIRTUALDESK, so 0 means a
    // pure move; the other entries add the button flag.
    let flags = match msg {
        WM_MOUSEMOVE => 0,
        WM_LBUTTONDOWN => MOUSEEVENTF_LEFTDOWN.0,
        WM_LBUTTONUP => MOUSEEVENTF_LEFTUP.0,
        WM_RBUTTONDOWN => MOUSEEVENTF_RIGHTDOWN.0,
        WM_RBUTTONUP => MOUSEEVENTF_RIGHTUP.0,
        WM_MBUTTONDOWN => MOUSEEVENTF_MIDDLEDOWN.0,
        WM_MBUTTONUP => MOUSEEVENTF_MIDDLEUP.0,
        _ => return,
    };

    if msg != WM_MOUSEMOVE {
        ensure_foreground(st);
    }
    send_mouse_abs(pt.x, pt.y, flags, 0);
    st.stats_forwarded();
}

fn forward_key(st: &mut ProxyState, msg: u32, wparam: WPARAM, lparam: LPARAM) {
    unsafe {
        if !IsWindow(Some(st.source)).as_bool() || IsIconic(st.source).as_bool() {
            return;
        }
    }
    ensure_foreground(st);
    let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
    let extended = (lparam.0 >> 24) & 1 == 1;
    let mut fl = 0u32;
    if up {
        fl |= KEYEVENTF_KEYUP.0;
    }
    if extended {
        fl |= KEYEVENTF_EXTENDEDKEY.0;
    }
    let ki = KEYBDINPUT {
        wVk: VIRTUAL_KEY(wparam.0 as u16),
        wScan: 0,
        dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(fl),
        time: 0,
        dwExtraInfo: 0,
    };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    };
    // SAFETY: `input` is a valid single-element array.
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
    st.stats_forwarded();
}

// SAFETY contract: called only by the OS message loop on the thread that owns
// the proxy window. No unwinding crosses the FFI boundary (invariant I5) —
// all fallible work happens in helpers that return normally.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            // SAFETY: `lparam` points to the CREATESTRUCTW passed to
            // CreateWindowExW; `lpCreateParams` is our Box<ProxyState>.
            unsafe {
                let cs = lparam.0 as *const CREATESTRUCTW;
                let ptr = (*cs).lpCreateParams;
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_NCDESTROY => {
            let ptr = state_of(hwnd);
            if !ptr.is_null() {
                // SAFETY: `ptr` came from `Box::into_raw` in `cmd_proxy` and
                // is reclaimed exactly once here.
                unsafe {
                    drop(Box::from_raw(ptr));
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    PostQuitMessage(0);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let st = state_of(hwnd);
            // SAFETY: `st` is valid per state_of; `(*st).source` reads the
            // proxy state set at creation.
            unsafe {
                if !st.is_null() && !IsWindow(Some((*st).source)).as_bool() {
                    println!("source window closed — quitting proxy");
                    PostQuitMessage(0);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_MOUSEMOVE | WM_MOUSEWHEEL => {
            let st = state_of(hwnd);
            // SAFETY: `st` is valid per state_of.
            unsafe {
                if !st.is_null() {
                    forward_mouse(&mut *st, hwnd, msg, wparam, lparam);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let st = state_of(hwnd);
            // SAFETY: `st` is valid per state_of.
            unsafe {
                if !st.is_null() {
                    forward_key(&mut *st, msg, wparam, lparam);
                }
            }
            LRESULT(0)
        }
        // SAFETY: forwarding unhandled messages is the normal wndproc path.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// RAII guard that destroys the proxy window on drop.
struct WindowGuard(HWND);
impl Drop for WindowGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a window created by `CreateWindowExW` in cmd_proxy.
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

/// Sizes the proxy window so its client area matches `w`x`h`.
fn fit_window(hwnd: HWND, w: u32, h: u32) {
    unsafe {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: w as i32,
            bottom: h as i32,
        };
        let _ = AdjustWindowRectEx(
            &mut rect,
            WS_OVERLAPPEDWINDOW,
            false,
            WINDOW_EX_STYLE::default(),
        );
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            0,
            0,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOMOVE | SWP_NOZORDER,
        );
    }
}

fn create_swapchain(
    device: &ID3D11Device,
    hwnd: HWND,
    w: u32,
    h: u32,
) -> windows::core::Result<IDXGISwapChain1> {
    unsafe {
        let factory: IDXGIFactory2 = CreateDXGIFactory1()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: windows::core::BOOL(0),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let fullscreen = DXGI_SWAP_CHAIN_FULLSCREEN_DESC {
            RefreshRate: DXGI_RATIONAL {
                Numerator: 0,
                Denominator: 1,
            },
            ScanlineOrdering: DXGI_MODE_SCANLINE_ORDER_UNSPECIFIED,
            Scaling: DXGI_MODE_SCALING_UNSPECIFIED,
            Windowed: windows::core::BOOL(1),
        };
        factory.CreateSwapChainForHwnd(
            &device.cast::<IUnknown>()?,
            hwnd,
            &desc,
            Some(&fullscreen),
            None,
        )
    }
}

/// Flags passed to the presenter via `Context`.
pub struct PresenterFlags {
    /// Proxy window handle, as usize so the flags are `Send`.
    pub hwnd_raw: usize,
    pub stats: Arc<Mutex<Stats>>,
}

/// Presents every captured frame into the proxy swapchain. Runs on the
/// windows-capture callback thread; the D3D11 device/context are the ones
/// windows-capture created for the frame pool, so `CopyResource` is legal.
struct Presenter {
    /// HWND as usize: `*mut c_void` is not `Send` and `start_free_threaded`
    /// requires the handler to be `Send`.
    hwnd_raw: usize,
    stats: Arc<Mutex<Stats>>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swapchain: Option<IDXGISwapChain1>,
    size: (u32, u32),
}

impl Presenter {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd_raw as *mut c_void)
    }
}

impl GraphicsCaptureApiHandler for Presenter {
    type Flags = PresenterFlags;
    type Error = windows::core::Error;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            hwnd_raw: ctx.flags.hwnd_raw,
            stats: ctx.flags.stats,
            device: ctx.device,
            context: ctx.device_context,
            swapchain: None,
            size: (0, 0),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _cc: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (w, h) = (frame.width(), frame.height());
        if w == 0 || h == 0 {
            return Ok(());
        }
        if self.swapchain.is_none() {
            self.swapchain = Some(create_swapchain(&self.device, self.hwnd(), w, h)?);
            self.size = (w, h);
            fit_window(self.hwnd(), w, h);
        } else if (w, h) != self.size {
            if let Some(sc) = &self.swapchain {
                // SAFETY: standard resize path for a changed frame size.
                unsafe {
                    sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
                }
            }
            self.size = (w, h);
            fit_window(self.hwnd(), w, h);
        }

        let Some(sc) = &self.swapchain else {
            return Ok(());
        };
        // SAFETY: backbuffer and frame texture are BGRA8 textures of identical
        // dimensions on the same device; copied on the immediate context.
        unsafe {
            let back: ID3D11Texture2D = sc.GetBuffer(0)?;
            let dst: ID3D11Resource = back.cast()?;
            let src: ID3D11Resource = frame.as_raw_texture().cast()?;
            self.context.CopyResource(&dst, &src);
            let _ = sc.Present(0, DXGI_PRESENT(0)).ok();
        }

        let ts_ms = frame
            .timestamp()
            .map(|t| t.Duration as f64 / 10_000.0)
            .unwrap_or(0.0);
        let latency = qpc_ms() - ts_ms;
        let mut s = lock(&self.stats);
        s.frames += 1;
        s.present_ms.push(latency);
        s.size = (w, h);
        Ok(())
    }
}

/// `s2-capture proxy --hwnd 0x…`
pub fn cmd_proxy(args: &[String]) -> ExitCode {
    let hwnd = require_hwnd(args);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            eprintln!("0x{:x} is not a window", hwnd.0 as usize);
            return ExitCode::FAILURE;
        }
        if IsIconic(hwnd).as_bool() {
            eprintln!("minimised windows cannot be captured (known WGC limitation)");
            return ExitCode::FAILURE;
        }
    }
    println!("os: {}", wininfo::os_version_string());
    println!(">>> A proxy window WILL open on your screen now. <<<");
    println!("    Clicks and keys in it are injected into the source window's real");
    println!("    position — the real cursor teleports there. Close the proxy to quit.");

    // --- proxy window ---
    let class = w!("s2-capture-proxy");
    let hmodule = match unsafe { GetModuleHandleW(None) } {
        Ok(m) => m,
        Err(e) => {
            eprintln!("GetModuleHandleW: {e}");
            return ExitCode::FAILURE;
        }
    };
    let hinst = windows::Win32::Foundation::HINSTANCE(hmodule.0);
    let wnd = WNDCLASSW {
        style: WNDCLASS_STYLES::default(),
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: windows::Win32::UI::WindowsAndMessaging::HICON::default(),
        // SAFETY: IDC_ARROW is a valid system cursor resource id.
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH::default(),
        lpszMenuName: PCWSTR::null(),
        lpszClassName: class,
    };
    // SAFETY: `wnd` is a fully initialised class description.
    unsafe { RegisterClassW(&wnd) };

    let stats = Arc::new(Mutex::new(Stats::default()));
    let state = Box::new(ProxyState {
        source: hwnd,
        stats: stats.clone(),
        last_src_pt: POINT { x: 0, y: 0 },
    });
    // SAFETY: `class` is registered above; `lpCreateParams` carries the boxed
    // ProxyState that the wndproc reclaims in WM_NCDESTROY.
    let proxy = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("s2 proxy (close to quit)"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            200,
            200,
            640,
            400,
            None,
            None,
            Some(hinst),
            Some(Box::into_raw(state) as *const c_void),
        )
    } {
        Ok(h) => h,
        Err(e) => {
            eprintln!("CreateWindowExW failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let _proxy_guard = WindowGuard(proxy);

    // Timer that notices when the source window closes.
    // SAFETY: `proxy` is a live window owned by this thread.
    unsafe {
        SetTimer(Some(proxy), 1, 500, None);
    }

    // --- capture, presenting into the proxy ---
    let settings = Settings::new(
        Window::from_raw_hwnd(hwnd.0),
        CursorCaptureSettings::WithoutCursor,
        DrawBorderSettings::WithoutBorder,
        SecondaryWindowSettings::Include, // best effort; ignored on old builds? see below
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        PresenterFlags {
            hwnd_raw: proxy.0 as usize,
            stats: stats.clone(),
        },
    );
    let control = match Presenter::start_free_threaded(settings) {
        Ok(c) => c,
        Err(e) => {
            println!("secondary-inclusive settings failed ({e:?}); retrying defaults");
            let settings = Settings::new(
                Window::from_raw_hwnd(hwnd.0),
                CursorCaptureSettings::WithoutCursor,
                DrawBorderSettings::WithoutBorder,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Default,
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                PresenterFlags {
                    hwnd_raw: proxy.0 as usize,
                    stats: stats.clone(),
                },
            );
            match Presenter::start_free_threaded(settings) {
                Ok(c) => c,
                Err(e2) => {
                    eprintln!("capture failed: {e2:?}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };

    // --- message loop (this thread owns the proxy window) ---
    unsafe {
        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    if let Err(e) = control.stop() {
        eprintln!("capture stop failed: {e}");
    }

    let s = lock(&stats);
    println!("\n=== proxy report ===");
    println!("  frames presented        : {}", s.frames);
    println!("  last frame size         : {}x{}", s.size.0, s.size.1);
    if !s.present_ms.is_empty() {
        let mut v = s.present_ms.clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let avg = v.iter().sum::<f64>() / v.len() as f64;
        let p = |q: f64| v[((v.len() as f64 - 1.0) * q).round() as usize];
        println!(
            "  capture->present latency: avg {avg:.2} ms | p50 {:.2} | p95 {:.2} | max {:.2}",
            p(0.5),
            p(0.95),
            v[v.len() - 1]
        );
    }
    println!("  input events forwarded  : {}", s.forwarded);
    println!("  foreground attempts ok  : {}/{}", s.fg_ok, s.fg_attempts);
    ExitCode::SUCCESS
}
