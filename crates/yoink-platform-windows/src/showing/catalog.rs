//! [`WindowCatalog`] for Windows.

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetWindow, GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowThreadProcessId,
    IsWindowVisible, WINDOW_EX_STYLE, WINDOW_STYLE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WS_MAXIMIZE,
    WS_THICKFRAME,
};
use yoink_layout::PxPoint;
use yoink_platform::{
    CursorShape, Hitch, InHand, WindowCatalog, WindowFrame, WindowGone, WindowId, WindowInfo,
    WindowScale, WindowView,
};

use super::family::all_windows;
use super::unseen::{self, is_unseen};
use super::{hold, is_minimized, is_open, reach, sight, title};

/// Windows that are the desktop, the taskbar and the menus around it.
const SHELL: [&str; 6] = [
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "XamlExplorerHostIslandWindow",
];
/// The thread whose window is in front, whichever that is.
const IN_FRONT: u32 = 0;

/// The Win32 [`WindowCatalog`].
#[derive(Debug, Default)]
pub struct WinWindowCatalog;

impl WindowCatalog for WinWindowCatalog {
    fn list(&self) -> Vec<WindowInfo> {
        all_windows().into_iter().filter_map(about).collect()
    }

    fn info(&self, id: WindowId) -> Option<WindowInfo> {
        about(HWND(id.0 as _))
    }

    fn in_front(&self) -> Option<WindowInfo> {
        // SAFETY: plain queries; without a window in front both return none.
        about(unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) })
    }

    fn view(&self, id: WindowId) -> Result<Box<dyn WindowView>, WindowGone> {
        super::view(HWND(id.0 as _))
    }

    fn frame(&self, id: WindowId) -> Option<WindowFrame> {
        reach::frame_of(HWND(id.0 as _))
    }

    fn scale(&self, id: WindowId) -> Option<WindowScale> {
        let hwnd = HWND(id.0 as _);
        // SAFETY: a plain query; 0 for a window that is gone.
        let style = WINDOW_STYLE(unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32);
        is_open(hwnd).then(|| WindowScale {
            dpi: hold::dpi_of_screen(hwnd),
            sizable: style.contains(WS_THICKFRAME),
            whole: style.contains(WS_MAXIMIZE),
        })
    }

    fn mouse_reaches(&self, id: WindowId, at: PxPoint) -> bool {
        reach::mouse_reaches(HWND(id.0 as _), at)
    }

    fn wheel_reaches(&self, id: WindowId, at: PxPoint) -> bool {
        self.mouse_reaches(id, at) && unseen::wheel_gets_there(HWND(id.0 as _))
    }

    fn keys_reach(&self, id: WindowId) -> bool {
        reach::keys_reach(HWND(id.0 as _))
    }

    fn hitch(&self, id: WindowId) -> Option<Hitch> {
        sight::hitch(HWND(id.0 as _))
    }

    fn bring_to_front(&self, id: WindowId, click: Option<PxPoint>) {
        reach::bring_to_front(HWND(id.0 as _), click);
    }

    fn cursor(&self) -> Option<CursorShape> {
        reach::cursor()
    }

    fn moved(&self) -> Option<InHand<WindowId>> {
        let (hwnd, grip) = hold::moved(IN_FRONT)?;
        let window = about(hwnd)?.id;
        Some(InHand { window, grip })
    }

    fn stop_moving(&self) {
        hold::stop_moving(IN_FRONT);
    }
}

/// What decides whether a window can be shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Traits {
    visible: bool,
    titled: bool,
    /// On another virtual desktop, or an app that Windows holds ready.
    cloaked: bool,
    /// A palette, without an entry in the taskbar.
    tool: bool,
    /// A dialog of another window, also without one.
    dialog: bool,
    shell: bool,
    ours: bool,
    /// Its program does not want it in pictures.
    private: bool,
}

impl Traits {
    fn can_be_shown(self) -> bool {
        let hidden = self.cloaked || self.tool || self.dialog || self.private;
        self.visible && self.titled && !(hidden || self.shell || self.ours)
    }
}

/// Whether the user can go on in this window: it is one of his, and neither
/// minimised nor waiting for a dialog.
pub fn can_go_on(hwnd: HWND) -> bool {
    let about = Traits {
        ours: false,
        private: false,
        ..traits(hwnd)
    };
    // SAFETY: a plain query.
    let enabled = unsafe { IsWindowEnabled(hwnd) }.as_bool();
    about.can_be_shown() && enabled && !is_minimized(hwnd) && !is_unseen(hwnd)
}

fn about(hwnd: HWND) -> Option<WindowInfo> {
    if hwnd.is_invalid() || !traits(hwnd).can_be_shown() {
        return None;
    }
    Some(WindowInfo {
        id: WindowId(hwnd.0 as u64),
        title: title(hwnd),
        minimized: is_minimized(hwnd),
    })
}

fn traits(hwnd: HWND) -> Traits {
    let (mut pid, mut cloaked, mut kept) = (0u32, 0u32, 0u32);
    let mut class = [0u16; 64];
    // SAFETY: plain queries into live variables, about a window that may be
    // gone: then they change nothing.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let size = size_of_val(&cloaked) as u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size);
        let _ = GetWindowDisplayAffinity(hwnd, &mut kept);
        let len = GetClassNameW(hwnd, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..len]);
        let style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        let owned = GetWindow(hwnd, GW_OWNER).is_ok_and(|owner| !owner.is_invalid());
        let in_taskbar = style.contains(WS_EX_APPWINDOW);
        Traits {
            visible: IsWindowVisible(hwnd).as_bool(),
            titled: !title(hwnd).trim().is_empty(),
            cloaked: cloaked != 0,
            tool: style.contains(WS_EX_TOOLWINDOW) && !in_taskbar,
            dialog: owned && !in_taskbar,
            shell: SHELL.contains(&class.as_str()),
            ours: pid == GetCurrentProcessId(),
            private: kept != 0,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::w;

    use super::*;

    const NORMAL: Traits = Traits {
        visible: true,
        titled: true,
        cloaked: false,
        tool: false,
        dialog: false,
        shell: false,
        ours: false,
        private: false,
    };

    #[test]
    fn only_real_windows_are_listed() {
        assert!(NORMAL.can_be_shown());
        let others = [
            Traits {
                visible: false,
                ..NORMAL
            },
            Traits {
                titled: false,
                ..NORMAL
            },
            Traits {
                cloaked: true,
                ..NORMAL
            },
            Traits {
                tool: true,
                ..NORMAL
            },
            Traits {
                dialog: true,
                ..NORMAL
            },
            Traits {
                shell: true,
                ..NORMAL
            },
            Traits {
                ours: true,
                ..NORMAL
            },
            Traits {
                private: true,
                ..NORMAL
            },
        ];
        for other in others {
            assert!(!other.can_be_shown(), "{other:?}");
        }
    }

    /// What Windows says about real windows. They show for a moment.
    #[test]
    #[ignore = "opens windows"]
    fn real_windows_are_told_apart() {
        let open = |style: WINDOW_EX_STYLE, owner| {
            let (class, title) = (w!("STATIC"), w!("Told apart"));
            let look = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
            // SAFETY: a window of this thread and of a class of Windows.
            unsafe {
                CreateWindowExW(
                    style, class, title, look, 0, 0, 300, 200, owner, None, None, None,
                )
            }
            .unwrap()
        };
        let ours = Traits {
            ours: true,
            ..NORMAL
        };
        let main = open(WINDOW_EX_STYLE(0), None);
        assert_eq!(traits(main), ours);
        let dialog = open(WINDOW_EX_STYLE(0), Some(main));
        assert_eq!(
            traits(dialog),
            Traits {
                dialog: true,
                ..ours
            }
        );
        let palette = open(WS_EX_TOOLWINDOW, None);
        assert_eq!(traits(palette), Traits { tool: true, ..ours });
        // SAFETY: windows of this thread.
        unsafe {
            SetWindowDisplayAffinity(main, WDA_EXCLUDEFROMCAPTURE).unwrap();
            assert_eq!(
                traits(main),
                Traits {
                    private: true,
                    ..ours
                }
            );
            for hwnd in [palette, dialog, main] {
                DestroyWindow(hwnd).unwrap();
            }
        }
        assert!(!traits(main).visible);
        // The windows of others: at least they do not hang or crash it.
        let catalog = WinWindowCatalog;
        assert!(catalog.list().iter().all(|w| !w.title.trim().is_empty()));
        let _ = catalog.in_front();
    }
}
