//! Spike S2 — window capture and forwarding (throwaway prototype).
//!
//! Answers the design questions listed under "S2 Window capture and
//! forwarding" in `docs/IMPLEMENTATION_PLAN.md`:
//!
//! * Does per-window capture keep producing frames when the window is
//!   covered, partly off-screen or on another monitor?
//! * Can the capture border be removed on this OS build?
//! * On Windows 11 24H2, are menus / tooltips / dropdowns included?
//! * What is the per-stage latency capture -> (copy) -> present?
//! * Can the source window be brought to the foreground reliably so
//!   injected input reaches it?
//!
//! Everything here is prototype code; it is never copied into production
//! crates without normal review.

mod capture_cmds;
mod probe;
mod proxy;
mod wininfo;

use std::env;
use std::process::ExitCode;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

/// RAII wrapper for the WinRT apartment initialisation.
struct WinRt;

impl WinRt {
    fn init() -> windows::core::Result<Self> {
        // SAFETY: `RoInitialize` is safe to call on any thread. MTA is what a
        // free-threaded WGC frame pool expects.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

impl Drop for WinRt {
    fn drop(&mut self) {
        // SAFETY: balances the successful `RoInitialize` in `init`.
        unsafe { RoUninitialize() };
    }
}

fn usage() -> ! {
    eprintln!(
        "s2-capture — spike S2 prototype\n\
         \n\
         USAGE:\n\
         \x20   s2-capture list\n\
         \x20   s2-capture capture  --hwnd <hex|dec> [--seconds N] [--minimize] [--offscreen] [--dump DIR]\n\
         \x20   s2-capture border   [--hwnd <hex|dec>]\n\
         \x20   s2-capture secondary --hwnd <hex|dec> [--seconds N] [--dump DIR]\n\
         \x20   s2-capture proxy    --hwnd <hex|dec>\n\
         \x20   s2-capture encoder-test --hwnd <hex|dec> [--seconds N]\n\
         \n\
         `list` prints HWNDs in hex; pass them to the other subcommands.\n\
         NOTE: `proxy` opens a live window on your screen and forwards real input\n\
         into the source window — close the proxy window to quit."
    );
    std::process::exit(2);
}

/// Returns true if a flag like `--minimize` is present.
fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// Returns the value following `--name`, if present.
fn opt(args: &[String], name: &str) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == name {
            return it.next().cloned();
        }
    }
    None
}

/// Parses `0x1a2b` or decimal `6699` into an HWND.
fn parse_hwnd(s: &str) -> Option<HWND> {
    let stripped = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"));
    let raw = match stripped {
        Some(h) => usize::from_str_radix(h, 16).ok()?,
        None => s.parse::<usize>().ok()?,
    };
    if raw == 0 {
        None
    } else {
        Some(HWND(raw as *mut std::ffi::c_void))
    }
}

fn require_hwnd(args: &[String]) -> HWND {
    match opt(args, "--hwnd").as_deref().and_then(parse_hwnd) {
        Some(h) => h,
        None => {
            eprintln!("error: --hwnd <hex|dec> is required. Run `s2-capture list` to find one.");
            usage();
        }
    }
}

fn seconds_arg(args: &[String], default: u64) -> u64 {
    opt(args, "--seconds")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(default)
}

fn main() -> ExitCode {
    let _winrt = match WinRt::init() {
        Ok(w) => w,
        Err(e) => {
            eprintln!("RoInitialize failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    // SAFETY: process-wide DPI context. Per-monitor V2 gives physical-pixel
    // window rects, which is what the capture and coordinate mapping want.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("list") => wininfo::cmd_list(),
        Some("capture") => capture_cmds::cmd_capture(&args),
        Some("border") => capture_cmds::cmd_border(&args),
        Some("secondary") => capture_cmds::cmd_secondary(&args),
        Some("proxy") => proxy::cmd_proxy(&args),
        Some("encoder-test") => capture_cmds::cmd_encoder_test(&args),
        _ => usage(),
    }
}
