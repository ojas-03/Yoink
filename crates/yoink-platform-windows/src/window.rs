//! Hide and show this process's own top-level window by title (spec 3.1:
//! closing the main window hides Yoink to the tray).
//!
//! GPUI's Windows backend has no public way to hide a window:
//! `Platform::hide` is a no-op (`gpui_platform_windows` 0.3.0,
//! `platform.rs:729`), and raw `HWND`s must not travel between crates. So
//! `yoink-app` calls [`hide_own_window`] / [`show_own_window`] with its main
//! window's title, and this module finds the window itself.
//!
//! Only top-level windows of the calling thread are considered (for `yoink-app`,
//! the GPUI main thread): another program's window with the same title is never
//! touched, nor are Yoink's own ones above all others, which have it too.

use std::panic::{AssertUnwindSafe, catch_unwind};

use windows::UI::ViewManagement::{UIColorType, UISettings};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Ole::RevokeDragDrop;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetCursorPos,
    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST,
    InternalGetWindowText, IsIconic, SW_HIDE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, ShowWindow, WINDOW_EX_STYLE,
    WINDOW_STYLE,
};
use windows::core::BOOL;

/// Errors returned by [`hide_own_window`] and [`show_own_window`].
#[derive(Debug, thiserror::Error)]
pub enum WindowError {
    /// The title to look for may not be empty: helper windows without a
    /// title (such as the tray host window) must never match.
    #[error("window title must not be empty")]
    EmptyTitle,

    /// A Windows call failed.
    #[error("{call} failed with HRESULT 0x{hresult:08X}")]
    Os {
        /// The API call that failed, for diagnostics.
        call: &'static str,
        /// The failure code as an `HRESULT`.
        hresult: u32,
    },
}

/// Hides every top-level window of this thread whose title is exactly
/// `title` (`ShowWindow(SW_HIDE)`). The window keeps running and can be
/// shown again with [`show_own_window`].
///
/// Returns `Ok(true)` if at least one window was found, `Ok(false)` if none.
pub fn hide_own_window(title: &str) -> Result<bool, WindowError> {
    let windows = find_own_windows(title)?;
    for &hwnd in &windows {
        // SAFETY: `hwnd` was just reported by `EnumWindows` as a top-level
        // window of this process. If it has been destroyed since, the call
        // fails harmlessly. The return value is the previous visibility,
        // not an error.
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
    Ok(!windows.is_empty())
}

/// Shows every top-level window of this thread whose title is exactly
/// `title`, restoring it if it was minimised, and tries to bring it to the
/// foreground. Bringing it forward is best effort: Windows may refuse if
/// this process does not currently have the right to take focus.
///
/// Returns `Ok(true)` if at least one window was found, `Ok(false)` if none.
pub fn show_own_window(title: &str) -> Result<bool, WindowError> {
    let windows = find_own_windows(title)?;
    for &hwnd in &windows {
        // SAFETY: as in `hide_own_window`, `hwnd` is a top-level window of
        // this process; on a stale handle each call fails harmlessly.
        // `ShowWindow` and `SetForegroundWindow` return states, not errors.
        unsafe {
            let command = if IsIconic(hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            let _ = ShowWindow(hwnd, command);
            let _ = SetForegroundWindow(hwnd);
        }
    }
    Ok(!windows.is_empty())
}

/// Lets the window of another program come to the front, for instance the one that this
/// one starts next. Only the program in front can give that away, and only until its user
/// presses something elsewhere: nobody's window is covered while he works.
pub fn yield_foreground() {
    // SAFETY: a plain call. Without that right nothing changes.
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
}

/// Takes the promise from every top-level window of this thread titled
/// exactly `title` that files can be dropped on it: GPUI makes it for each
/// window. Yoink does nothing with them, and the cursor should say so.
///
/// Returns `Ok(true)` if at least one window was found, `Ok(false)` if none.
pub fn take_no_drops(title: &str) -> Result<bool, WindowError> {
    let windows = find_own_windows(title)?;
    for &hwnd in &windows {
        // SAFETY: as in `hide_own_window`. One that has made no such promise
        // only gives an error, which changes nothing.
        let _ = unsafe { RevokeDragDrop(hwnd) };
    }
    Ok(!windows.is_empty())
}

/// Gives the title bar of every top-level window of this thread titled exactly `title`
/// this colour (`0xRRGGBB`), with dark letters on it if it is `light`. Windows 10 only
/// makes it light or dark.
///
/// Returns `Ok(true)` if at least one window was found, `Ok(false)` if none.
pub fn dress_own_window(title: &str, ground: u32, light: bool) -> Result<bool, WindowError> {
    let windows = find_own_windows(title)?;
    let [_, red, green, blue] = ground.to_be_bytes();
    let ground = COLORREF(u32::from_be_bytes([0, blue, green, red]));
    let (dark, bytes) = (BOOL::from(!light), size_of::<u32>() as u32);
    for &hwnd in &windows {
        // SAFETY: as in `hide_own_window`; the values are live locals of the sizes that
        // are said. What this Windows does not know gives an error and changes nothing.
        unsafe {
            let (dark, ground) = ((&raw const dark).cast(), (&raw const ground).cast());
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, dark, bytes);
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, ground, bytes);
        }
    }
    Ok(!windows.is_empty())
}

/// The accent colour that the user has chosen in Windows' settings, as `0xRRGGBB`, in the
/// shade that programs use on a light or a dark ground. `None` if Windows does not say.
pub fn accent_color(light: bool) -> Option<u32> {
    let shade = if light {
        UIColorType::AccentDark1
    } else {
        UIColorType::AccentLight2
    };
    let color = UISettings::new().ok()?.GetColorValue(shade).ok()?;
    Some(u32::from_be_bytes([0, color.R, color.G, color.B]))
}

/// Where [`fit_own_window`] puts a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowPlace {
    /// In the bottom right corner of the screen the cursor is on, above the
    /// other windows. The focus stays with whatever has it.
    Corner,
    /// Where it is: its bottom edge stays, and it stays on the screen.
    Here,
    /// In the middle of the screen the cursor is on.
    Middle,
}

/// The space between a window in the corner and the edges, at 96 dpi.
const CORNER_MARGIN: f32 = 16.0;

/// Gives every top-level window of this thread titled exactly `title`
/// room for contents of this width and height (at 96 dpi).
///
/// Returns `Ok(true)` if at least one window was found, `Ok(false)` if none.
pub fn fit_own_window(
    title: &str,
    (width, height): (f32, f32),
    place: WindowPlace,
) -> Result<bool, WindowError> {
    let windows = find_own_windows(title)?;
    for &hwnd in &windows {
        // The first move may take it to a screen with another scale, for
        // which Windows changes its size again.
        for _ in 0..2 {
            fit(hwnd, width, height, place)?;
        }
        if place == WindowPlace::Corner {
            let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            for level in [HWND_TOPMOST, HWND_NOTOPMOST] {
                // SAFETY: as in `hide_own_window`. Being topmost for a moment
                // puts it above the others without activating it.
                unsafe { SetWindowPos(hwnd, Some(level), 0, 0, 0, 0, keep) }
                    .map_err(|error| os_error("SetWindowPos", &error))?;
            }
        }
    }
    Ok(!windows.is_empty())
}

/// One round of [`fit_own_window`].
fn fit(hwnd: HWND, width: f32, height: f32, place: WindowPlace) -> Result<(), WindowError> {
    let (mut cursor, mut now, mut frame) = (POINT::default(), RECT::default(), RECT::default());
    let mut screen = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `hwnd` as in `hide_own_window`; the other pointers are live
    // locals of the types the calls fill in.
    let (scale, outer) = unsafe {
        let _ = GetCursorPos(&mut cursor);
        GetWindowRect(hwnd, &mut now).map_err(|error| os_error("GetWindowRect", &error))?;
        let monitor = match place {
            WindowPlace::Corner | WindowPlace::Middle => {
                MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST)
            }
            WindowPlace::Here => MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
        };
        let _ = GetMonitorInfoW(monitor, &mut screen);
        let dpi = GetDpiForWindow(hwnd).max(96);
        let scale = dpi as f32 / 96.0;
        frame.right = (width * scale).round() as i32;
        frame.bottom = (height * scale).round() as i32;
        let style = WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32);
        let ex_style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        AdjustWindowRectExForDpi(&mut frame, style, false, ex_style, dpi)
            .map_err(|error| os_error("AdjustWindowRectExForDpi", &error))?;
        (scale, (frame.right - frame.left, frame.bottom - frame.top))
    };
    let work = screen.rcWork;
    let margin = (CORNER_MARGIN * scale) as i32;
    let (right, bottom) = match place {
        WindowPlace::Corner => (work.right - margin, work.bottom - margin),
        WindowPlace::Here => (now.left + outer.0, now.bottom),
        WindowPlace::Middle => (
            (work.left + work.right + outer.0) / 2,
            (work.top + work.bottom + outer.1) / 2,
        ),
    };
    let (left, top) = (
        (right - outer.0).max(work.left),
        (bottom - outer.1).max(work.top),
    );
    let flags = SWP_NOACTIVATE | SWP_NOZORDER;
    // SAFETY: as above.
    unsafe { SetWindowPos(hwnd, None, left, top, outer.0, outer.1, flags) }
        .map_err(|error| os_error("SetWindowPos", &error))
}

/// State shared with [`enum_windows_proc`] for one `EnumWindows` pass.
struct Search {
    /// The current thread's id. No other process has one with the same.
    thread: u32,
    /// The wanted title in UTF-16, without a terminating NUL.
    title: Vec<u16>,
    /// Matching windows, in enumeration order.
    found: Vec<HWND>,
}

impl Search {
    /// Records `hwnd` if it belongs to this thread and has the wanted
    /// title.
    fn visit(&mut self, hwnd: HWND) {
        // SAFETY: `hwnd` comes from `EnumWindows`; nothing else is asked for.
        if unsafe { GetWindowThreadProcessId(hwnd, None) } != self.thread {
            return;
        }
        // One spare slot beyond the title plus NUL, so a longer title is
        // truncated to `title.len() + 1` characters and cannot match.
        let mut buffer = vec![0u16; self.title.len() + 2];
        // SAFETY: `hwnd` comes from `EnumWindows`; `buffer` is a live,
        // writable slice whose length bounds the copy. Unlike
        // `GetWindowTextW`, `InternalGetWindowText` reads the stored title
        // without sending a message to the owning thread, so it cannot
        // block on a busy thread.
        let copied = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
        let Ok(copied) = usize::try_from(copied) else {
            return;
        };
        if buffer.get(..copied) == Some(self.title.as_slice()) {
            self.found.push(hwnd);
        }
    }
}

/// Lists the top-level windows of this thread titled exactly `title`.
pub(crate) fn find_own_windows(title: &str) -> Result<Vec<HWND>, WindowError> {
    if title.is_empty() {
        return Err(WindowError::EmptyTitle);
    }
    let mut search = Search {
        // SAFETY: `GetCurrentThreadId` has no preconditions.
        thread: unsafe { GetCurrentThreadId() },
        title: title.encode_utf16().collect(),
        found: Vec::new(),
    };
    // SAFETY: `enum_windows_proc` matches `WNDENUMPROC`. The `LPARAM`
    // points to `search`, which outlives the call; `EnumWindows` invokes
    // the callback synchronously on this thread only, so the `&mut`
    // created there is the sole access while it runs.
    unsafe { EnumWindows(Some(enum_windows_proc), LPARAM(&raw mut search as isize)) }
        .map_err(|error| os_error("EnumWindows", &error))?;
    Ok(search.found)
}

/// `EnumWindows` callback. Always continues the enumeration, so a `FALSE`
/// result from `EnumWindows` always means a real failure. Panics are caught
/// here and never cross into the OS (I5).
unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `lparam` is the `&raw mut search` passed by
        // `find_own_windows`, which is alive and not otherwise accessed
        // while `EnumWindows` runs.
        let search = unsafe { &mut *(lparam.0 as *mut Search) };
        search.visit(hwnd);
    }));
    TRUE
}

/// Builds a [`WindowError::Os`] from a failed `windows` call.
pub(crate) fn os_error(call: &'static str, error: &windows::core::Error) -> WindowError {
    WindowError::Os {
        call,
        hresult: error.code().0 as u32,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use windows::Win32::Foundation::POINTL;
    use windows::Win32::System::Com::IDataObject;
    use windows::Win32::System::Ole::{
        DROPEFFECT, IDropTarget, IDropTarget_Impl, OleInitialize, OleUninitialize, RegisterDragDrop,
    };
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::core::Ref;

    use super::*;
    use windows::Win32::Foundation::{LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetForegroundWindow,
        IsWindowVisible, RegisterClassW, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    /// A title unique to this test run, so parallel tests never collide.
    pub(crate) fn unique_title(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("Yoink.Test.{tag}.{}.{nanos}", std::process::id())
    }

    unsafe extern "system" fn test_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: forwarding to the default procedure with the arguments
        // the OS gave us.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// A hidden 1x1 tool window placed far off-screen, destroyed on drop.
    pub(crate) struct TestWindow(pub(crate) HWND);

    impl TestWindow {
        pub(crate) fn create(title: &str) -> Self {
            let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
            // SAFETY: standard class registration and window creation on
            // this thread; the class name and title outlive the calls. A
            // repeat registration fails harmlessly and the class is reused.
            unsafe {
                let instance = GetModuleHandleW(PCWSTR::null()).unwrap().into();
                let class = WNDCLASSW {
                    lpfnWndProc: Some(test_wndproc),
                    hInstance: instance,
                    lpszClassName: w!("Yoink.WindowTest"),
                    ..Default::default()
                };
                let _ = RegisterClassW(&class);
                let hwnd = CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("Yoink.WindowTest"),
                    PCWSTR(title.as_ptr()),
                    WS_POPUP,
                    -20_000,
                    -20_000,
                    1,
                    1,
                    None,
                    None,
                    Some(instance),
                    None,
                )
                .unwrap();
                Self(hwnd)
            }
        }

        fn visible(&self) -> bool {
            // SAFETY: `self.0` is a live window owned by this thread.
            unsafe { IsWindowVisible(self.0) }.as_bool()
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            // SAFETY: `self.0` was created on this thread and is destroyed
            // exactly once.
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    #[test]
    fn hide_and_show_unknown_title_returns_false() {
        let title = unique_title("unknown");
        assert!(matches!(hide_own_window(&title), Ok(false)));
        assert!(matches!(show_own_window(&title), Ok(false)));
        assert!(matches!(hide_own_window(""), Err(WindowError::EmptyTitle)));
        assert!(matches!(show_own_window(""), Err(WindowError::EmptyTitle)));
    }

    #[test]
    fn hide_and_show_own_test_window() {
        let title = unique_title("own");
        let window = TestWindow::create(&title);
        assert!(!window.visible());

        assert!(show_own_window(&title).unwrap());
        assert!(window.visible());

        assert!(hide_own_window(&title).unwrap());
        assert!(!window.visible());

        assert!(show_own_window(&title).unwrap());
        assert!(window.visible());

        // A title that is only a prefix or an extension does not match.
        assert!(!hide_own_window(&title[..title.len() - 1]).unwrap());
        assert!(!hide_own_window(&format!("{title}x")).unwrap());
        assert!(window.visible());

        drop(window);
        assert!(!hide_own_window(&title).unwrap());
    }

    /// Yoink's map above all windows has the title of the main window, and is not meant.
    #[test]
    fn a_window_of_another_thread_is_left_alone() {
        let title = unique_title("Thread");
        let ours = TestWindow::create(&title);
        let theirs = title.clone();
        let (made, wait) = std::sync::mpsc::channel();
        let (over, end) = std::sync::mpsc::channel::<()>();
        let other = std::thread::spawn(move || {
            let window = TestWindow::create(&theirs);
            made.send(window.0.0 as isize).unwrap();
            let _ = end.recv();
        });
        let theirs = wait.recv().unwrap();
        let found = find_own_windows(&title).unwrap();
        assert_eq!(found, [ours.0]);
        assert_ne!(ours.0.0 as isize, theirs);
        drop(over);
        other.join().unwrap();
    }

    #[test]
    fn a_window_gets_its_room_in_the_corner_and_grows_upwards() {
        let title = unique_title("Fit");
        let window = TestWindow::create(&title);
        let measure = || {
            let (mut outer, mut inner) = (RECT::default(), RECT::default());
            // SAFETY: the window lives until the end of the test, and the
            // pointers are live locals.
            let scale = unsafe {
                GetWindowRect(window.0, &mut outer).unwrap();
                GetClientRect(window.0, &mut inner).unwrap();
                GetDpiForWindow(window.0) as f32 / 96.0
            };
            let size = [inner.right, inner.bottom].map(|side| (side as f32 / scale).round());
            (size, outer)
        };
        assert!(fit_own_window(&title, (300.0, 100.0), WindowPlace::Corner).unwrap());
        let (size, first) = measure();
        assert_eq!(size, [300.0, 100.0]);
        assert!(first.left > -10_000 && first.top > -10_000, "{first:?}");
        assert!(fit_own_window(&title, (300.0, 200.0), WindowPlace::Here).unwrap());
        let (size, second) = measure();
        assert_eq!(size, [300.0, 200.0]);
        assert_eq!((second.left, second.bottom), (first.left, first.bottom));
        // SAFETY: no preconditions.
        assert_ne!(unsafe { GetForegroundWindow() }, window.0);
        assert!(fit_own_window(&title, (300.0, 200.0), WindowPlace::Middle).unwrap());
        let (size, third) = measure();
        assert_eq!(size, [300.0, 200.0]);
        let mut screen = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: as above.
        unsafe {
            let monitor = MonitorFromWindow(window.0, MONITOR_DEFAULTTONEAREST);
            assert!(GetMonitorInfoW(monitor, &mut screen).as_bool());
        }
        let work = screen.rcWork;
        let across = (third.left - work.left) - (work.right - third.right);
        let down = (third.top - work.top) - (work.bottom - third.bottom);
        assert!(across.abs() <= 1 && down.abs() <= 1, "{third:?} {work:?}");
        assert!(!fit_own_window(&unique_title("None"), (1.0, 1.0), WindowPlace::Here).unwrap());
    }

    /// GPUI's part in the next test.
    #[windows::core::implement(IDropTarget)]
    struct TakesAll;

    #[allow(non_snake_case, reason = "named by COM")]
    impl IDropTarget_Impl for TakesAll_Impl {
        fn DragEnter(
            &self,
            _: Ref<'_, IDataObject>,
            _: MODIFIERKEYS_FLAGS,
            _: &POINTL,
            _: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn DragOver(
            &self,
            _: MODIFIERKEYS_FLAGS,
            _: &POINTL,
            _: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn DragLeave(&self) -> windows::core::Result<()> {
            Ok(())
        }

        fn Drop(
            &self,
            _: Ref<'_, IDataObject>,
            _: MODIFIERKEYS_FLAGS,
            _: &POINTL,
            _: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn nothing_can_be_dropped_on_a_window_any_more() {
        let title = unique_title("Drop");
        let window = TestWindow::create(&title);
        let target: IDropTarget = TakesAll.into();
        // SAFETY: OLE runs on this thread, which owns the window.
        let register = || unsafe { RegisterDragDrop(window.0, &target) };
        // SAFETY: the thread is this test's own.
        unsafe { OleInitialize(None) }.unwrap();
        register().unwrap();
        assert!(register().is_err(), "a window has one of them at most");
        assert!(take_no_drops(&title).unwrap());
        register().unwrap();
        for _ in 0..2 {
            assert!(take_no_drops(&title).unwrap());
        }
        assert!(!take_no_drops(&unique_title("None")).unwrap());
        // SAFETY: pairs with the call above.
        unsafe { OleUninitialize() };
    }
}
