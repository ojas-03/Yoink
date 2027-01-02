//! What a program shows for itself in a small picture.
//!
//! A window is asked first; many say nothing, and the windows of the store never
//! do. Those belong to a frame that one program of Windows draws around all of
//! them, so neither their process nor its file says which program it is. What does
//! is the name that the taskbar knows it by, which the frame carries. Windows has a
//! picture for every such name. Then the program's own file is asked for what it
//! carries, and only when nothing answers is it the plain application picture.
//!
//! What [`of_window`] gives back is a copy that belongs to the caller: it stays
//! valid when its window or its program has gone, and it is freed with
//! `DestroyIcon` when it is not needed anymore.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, PROPERTYKEY, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{BITMAP, CreateBitmap, DeleteObject, GetObjectW};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{
    ExtractIconExW, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CopyIcon, CreateIconIndirect, FindWindowExW, GCLP_HICON, GetClassLongPtrW,
    GetWindowThreadProcessId, HICON, ICON_BIG, ICON_SMALL2, ICONINFO, IDI_APPLICATION, LoadIconW,
    SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETICON,
};
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR, w};

/// How long a program may take to say which icon it has.
const ASK_MS: u32 = 100;
/// How large the picture of a name is asked for: enough for a large scaling.
const SIDE: i32 = 96;
/// Where a window carries the name that the taskbar knows its program by.
const APP_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};

/// The icon a window shows for itself, or the best that stands for its program.
/// It belongs to the caller.
pub fn of_window(hwnd: HWND) -> HICON {
    // SAFETY: as each call is documented; what is created here is given to the
    // caller, and nothing is kept.
    unsafe {
        if let Some(icon) = asked(hwnd) {
            return CopyIcon(icon).unwrap_or(icon);
        }
        if let Some(icon) = of_app(hwnd).or_else(|| of_process(hwnd)) {
            return icon;
        }
        match GetClassLongPtrW(hwnd, GCLP_HICON) {
            0 => CopyIcon(stock()).unwrap_or_else(|_| stock()),
            icon => CopyIcon(HICON(icon as _)).unwrap_or_else(|_| stock_owned()),
        }
    }
}

/// What the window itself answers, if anything.
fn asked(hwnd: HWND) -> Option<HICON> {
    for kind in [ICON_BIG, ICON_SMALL2] {
        let mut icon = 0usize;
        let kind = WPARAM(kind as usize);
        // SAFETY: a live variable. A program that hangs is not waited for.
        unsafe {
            let how = SMTO_ABORTIFHUNG;
            SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                kind,
                LPARAM(0),
                how,
                ASK_MS,
                Some(&raw mut icon),
            );
        }
        if icon != 0 {
            return Some(HICON(icon as _));
        }
    }
    None
}

/// The plain application picture of Windows.
fn stock() -> HICON {
    // SAFETY: a stock object of Windows.
    unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() }
}

/// The same, owned by the caller.
fn stock_owned() -> HICON {
    // SAFETY: copying a stock icon.
    unsafe { CopyIcon(stock()).unwrap_or_else(|_| stock()) }
}

/// What Windows shows for the program by its name. Owned by the caller.
fn of_app(hwnd: HWND) -> Option<HICON> {
    app_of_window(hwnd)
        .or_else(|| app_of_content(hwnd))
        .or_else(|| with_process(hwnd, app_of_process))
        .and_then(|app| picture_of(&app))
}

/// The name that the window itself carries.
fn app_of_window(hwnd: HWND) -> Option<String> {
    // SAFETY: COM is up on this thread from here on; the store is dropped here.
    let name = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
        store.GetValue(&APP_NAME).ok()?
    };
    Some(name.to_string()).filter(|name| !name.is_empty())
}

/// What a program of the store draws lies in the frame as a window of its own.
fn app_of_content(frame: HWND) -> Option<String> {
    // SAFETY: a plain query.
    let class = w!("Windows.UI.Core.CoreWindow");
    let content = unsafe { FindWindowExW(Some(frame), None, class, None) }.ok()?;
    with_process(content, app_of_process)
}

/// The name of a process that came as a package.
fn app_of_process(process: HANDLE) -> Option<String> {
    let mut text = [0u16; 256];
    let mut len = text.len() as u32;
    // SAFETY: a live buffer of the size that is said.
    let error =
        unsafe { GetApplicationUserModelId(process, &raw mut len, Some(PWSTR(text.as_mut_ptr()))) };
    let name = text.get(..(len as usize).saturating_sub(1))?;
    error.is_ok().then(|| String::from_utf16_lossy(name))
}

/// The picture that Windows has for a program with this name. Owned by the caller.
fn picture_of(app: &str) -> Option<HICON> {
    let item = HSTRING::from(format!(r"shell:AppsFolder\{app}"));
    // SAFETY: COM is up on this thread from here on. The bitmaps are ours and are
    // deleted once the icon has its copies.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let item: IShellItemImageFactory = SHCreateItemFromParsingName(&item, None).ok()?;
        let size = SIZE { cx: SIDE, cy: SIDE };
        let color = item.GetImage(size, SIIGBF_ICONONLY).ok()?;
        let mut about = BITMAP::default();
        let len = size_of_val(&about) as i32;
        GetObjectW(color.into(), len, Some((&raw mut about).cast()));
        let (wide, high) = (about.bmWidth, about.bmHeight);
        // Nothing is cut out: the alpha of the picture says it all.
        let zeros = vec![0u8; (wide.max(0) as usize).div_ceil(16) * 2 * high.max(0) as usize];
        let mask = CreateBitmap(wide, high, 1, 1, Some(zeros.as_ptr().cast()));
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon.ok()
    }
}

/// What the program's file carries, if anything. Owned by the caller.
fn of_process(hwnd: HWND) -> Option<HICON> {
    of_exe(&with_process(hwnd, process_path)?)
}

/// Asks the process of a window something.
fn with_process<R>(hwnd: HWND, ask: impl FnOnce(HANDLE) -> Option<R>) -> Option<R> {
    let mut pid = 0u32;
    // SAFETY: a live variable; the handle is closed at the end.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let answer = ask(process);
        let _ = windows::Win32::Foundation::CloseHandle(process);
        answer
    }
}

/// The file the process runs, in letters.
fn process_path(process: HANDLE) -> Option<PathBuf> {
    let mut text = vec![0u16; 1024];
    let mut len = text.len() as u32;
    // SAFETY: a live buffer of the size that is said.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            process,
            windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
            PWSTR(text.as_mut_ptr()),
            &raw mut len,
        )
    };
    if ok.is_err() {
        return None;
    }
    text.truncate(len as usize);
    Some(PathBuf::from(String::from_utf16_lossy(&text)))
}

/// The first icon the file itself carries, if any. Owned by the caller.
fn of_exe(path: &Path) -> Option<HICON> {
    let wide = HSTRING::from(path.as_os_str());
    let mut big = [HICON::default()];
    // SAFETY: a live array of one.
    let found =
        unsafe { ExtractIconExW(PCWSTR(wide.as_ptr()), 0, Some(big.as_mut_ptr()), None, 1) };
    if found == u32::MAX || found == 0 || big[0].is_invalid() {
        return None;
    }
    Some(big[0])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo};

    use super::*;
    use crate::window::tests::{TestWindow, unique_title};

    /// The settings of Windows: a program of the store that every Windows has.
    const SETTINGS: &str =
        "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel";

    /// How wide the icon is, and how many of its pixels have a colour.
    fn seen(icon: HICON) -> (i32, usize) {
        // SAFETY: everything is ours and freed here.
        unsafe {
            let mut about = ICONINFO::default();
            GetIconInfo(icon, &raw mut about).unwrap();
            let mut size = BITMAP::default();
            let len = size_of_val(&size) as i32;
            GetObjectW(about.hbmColor.into(), len, Some((&raw mut size).cast()));
            let mut bits = vec![0u32; (size.bmWidth * size.bmHeight) as usize];
            let len = bits.len() as i32 * 4;
            let to = bits.as_mut_ptr().cast();
            windows::Win32::Graphics::Gdi::GetBitmapBits(about.hbmColor, len, to);
            let _ = DeleteObject(about.hbmColor.into());
            let _ = DeleteObject(about.hbmMask.into());
            DestroyIcon(icon).unwrap();
            (size.bmWidth, bits.iter().filter(|bit| **bit != 0).count())
        }
    }

    /// The frame around a program of the store is another program's window, and only says
    /// whose it is by its name. That is enough for the picture.
    #[test]
    fn a_window_with_the_name_of_an_app_shows_its_picture() {
        let window = TestWindow::create(&unique_title("icon"));
        assert_eq!(app_of_window(window.0), None);
        // SAFETY: a live window of our own.
        unsafe {
            let store: IPropertyStore = SHGetPropertyStoreForWindow(window.0).unwrap();
            let name = PROPVARIANT::from(SETTINGS);
            store.SetValue(&APP_NAME, &raw const name).unwrap();
        }
        assert_eq!(app_of_window(window.0).as_deref(), Some(SETTINGS));
        let (wide, coloured) = seen(of_window(window.0));
        assert_eq!(wide, SIDE);
        assert!(coloured > 500, "{coloured}");
    }

    /// A name that Windows does not know is no reason to show nothing.
    #[test]
    fn an_unknown_name_has_no_picture() {
        assert!(picture_of("Nobody.Knows_this!App").is_none());
        let window = TestWindow::create(&unique_title("icon"));
        assert!(seen(of_window(window.0)).0 > 0);
    }
}
