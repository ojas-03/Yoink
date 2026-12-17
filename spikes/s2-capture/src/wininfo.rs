//! Window enumeration (`list` subcommand) and OS-version helpers.

use std::ffi::c_void;
use std::path::Path;
use std::process::ExitCode;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;
use windows::core::PWSTR;

/// RAII wrapper: closes the Win32 handle on drop.
pub struct HandleGuard(pub HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a handle returned by `OpenProcess`, closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// One visible top-level application window.
pub struct WindowInfo {
    pub hwnd: HWND,
    pub title: String,
    pub exe: String,
    pub rect: RECT,
    pub monitor: String,
}

/// Window classes that are shell / system noise rather than applications.
const IGNORED_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "ShellDll_DefView",
    "DV2ControlHost",
    "Windows.UI.Core.CoreWindow",
];

/// Enumerates visible top-level application windows.
pub fn enumerate_windows() -> Vec<WindowInfo> {
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` carries `&mut Vec<HWND>` provided by the caller below.
        // The pointer is valid for the duration of `EnumWindows`, which does not
        // outlive this call, and no unwinding crosses the FFI boundary (I5).
        let list = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        list.push(hwnd);
        BOOL(1)
    }

    let mut hwnds: Vec<HWND> = Vec::new();
    // SAFETY: `enum_proc` only dereferences `lparam` as the `Vec<HWND>` we pass.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&raw mut hwnds as isize));
    }

    let mut out: Vec<WindowInfo> = hwnds.into_iter().filter_map(window_info).collect();
    out.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));
    out
}

fn window_info(hwnd: HWND) -> Option<WindowInfo> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        // Skip tool windows (palettes, floating toolbars).
        let exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if (exstyle as u32) & WS_EX_TOOLWINDOW.0 != 0 {
            return None;
        }
        // Skip invisible windows: no title or DWM-cloaked.
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return None;
        }
        let mut cloaked: u32 = 0;
        // SAFETY: `pvattribute` points to a valid u32 of `cbattribute` bytes.
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &raw mut cloaked as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        );
        if hr.is_ok() && cloaked != 0 {
            return None;
        }
        // Skip shell / system windows by class.
        let mut cls = [0u16; 64];
        let cn = GetClassNameW(hwnd, &mut cls);
        if cn <= 0 {
            return None;
        }
        let class = String::from_utf16_lossy(&cls[..cn as usize]);
        if IGNORED_CLASSES.iter().any(|c| *c == class) {
            return None;
        }

        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, &mut buf);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);

        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect).ok()?;

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let exe = process_name(pid).unwrap_or_else(|| "<unknown>".into());
        let monitor = monitor_name(hwnd);

        Some(WindowInfo {
            hwnd,
            title,
            exe,
            rect,
            monitor,
        })
    }
}

fn process_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let _guard = HandleGuard(handle);
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    }
}

fn monitor_name(hwnd: HWND) -> String {
    unsafe {
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `MONITORINFOEXW` begins with a `MONITORINFO`; `GetMonitorInfoW`
        // fills `cbSize` bytes as declared.
        let ok = GetMonitorInfoW(mon, &raw mut mi as *mut MONITORINFO);
        if !ok.as_bool() {
            return "?".into();
        }
        let end = mi
            .szDevice
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(mi.szDevice.len());
        String::from_utf16_lossy(&mi.szDevice[..end])
    }
}

/// `s2-capture list`
pub fn cmd_list() -> ExitCode {
    println!("os: {}", os_version_string());
    println!(
        "{:<12} {:<22} {:<24} {}",
        "HWND", "MONITOR", "EXE", "TITLE (rect)"
    );
    for w in enumerate_windows() {
        println!(
            "0x{:08x}  {:<22} {:<24} {}  [{},{} {}x{}]",
            w.hwnd.0 as usize,
            w.monitor,
            w.exe,
            w.title,
            w.rect.left,
            w.rect.top,
            w.rect.right - w.rect.left,
            w.rect.bottom - w.rect.top
        );
    }
    ExitCode::SUCCESS
}

fn reg_sz(subkey: &windows::core::HSTRING, value: &windows::core::HSTRING) -> Option<String> {
    unsafe {
        let mut buf = [0u16; 64];
        let mut cb = (buf.len() * 2) as u32;
        let err = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            windows::core::PCWSTR::from_raw(subkey.as_ptr()),
            windows::core::PCWSTR::from_raw(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut cb),
        );
        if err != ERROR_SUCCESS {
            return None;
        }
        let chars = (cb as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..chars]))
    }
}

fn reg_dword(subkey: &windows::core::HSTRING, value: &windows::core::HSTRING) -> Option<u32> {
    unsafe {
        let mut data: u32 = 0;
        let mut cb = 4u32;
        let err = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            windows::core::PCWSTR::from_raw(subkey.as_ptr()),
            windows::core::PCWSTR::from_raw(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut data as *mut u32 as *mut c_void),
            Some(&mut cb),
        );
        if err != ERROR_SUCCESS {
            None
        } else {
            Some(data)
        }
    }
}

/// OS build info, e.g. `build 26100.4351 (24H2)`.
pub fn os_version_string() -> String {
    let key = windows::core::h!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let build = reg_sz(&key, windows::core::h!("CurrentBuild")).unwrap_or_else(|| "?".into());
    let ubr = reg_dword(&key, windows::core::h!("UBR")).unwrap_or(0);
    let display = reg_sz(&key, windows::core::h!("DisplayVersion")).unwrap_or_else(|| "?".into());
    format!("build {build}.{ubr} ({display})")
}

/// Parses the numeric build, used to gate 24H2-only APIs.
pub fn os_build() -> u32 {
    let key = windows::core::h!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    reg_sz(&key, windows::core::h!("CurrentBuild"))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0)
}
