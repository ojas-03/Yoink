//! Notification-area (system tray) icon (spec 3.1). Closing Yoink's main
//! window hides it here; a join request that arrives while the window is
//! hidden shows a notification from this icon.
//!
//! Design (proven in spike S5, `spikes/s5-gpui/src/tray.rs`): a dedicated
//! OS thread owns a hidden window and the icon, and runs its own message
//! loop. Clicks and menu choices become [`TrayEvent`]s sent over an
//! `async_channel`, so `yoink-app` can `recv().await` them from a GPUI task
//! without polling. Requests from other threads ([`TrayIcon::show_balloon`],
//! [`TrayIcon::set_paused`]) go through a command queue plus a posted wake-up
//! message, so `NOTIFYICONDATAW` is only ever touched on the tray thread.
//!
//! Differences from the spike:
//! - The host window is a hidden top-level tool window, not a message-only
//!   window. Only top-level windows receive the `TaskbarCreated` broadcast
//!   (used to re-add the icon after Explorer restarts), and the popup menu
//!   needs a window that can take the foreground so it closes when the user
//!   clicks elsewhere. The window has no title, is never shown and has no
//!   taskbar button.
//! - The icon asks for `NOTIFYICON_VERSION_4` semantics, which adds
//!   keyboard selection (`NIN_KEYSELECT`) and the keyboard context menu
//!   (Shift+F10 / the Menu key). If the shell refuses, the pre-4.0 mouse
//!   messages are used instead.
//!
//! Dropping [`TrayIcon`] removes the icon and destroys the window on the
//! tray thread before it exits (I10), and waits a bounded time for it.

use std::cell::Cell;
use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT, NINF_KEY, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, HICON, HMENU, IDI_APPLICATION, LoadIconW,
    MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, PostThreadMessageW,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, WM_APP, WM_CONTEXTMENU, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_QUIT, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_OVERLAPPED,
};
use windows::core::{HRESULT, PCWSTR, w};

/// Callback message the shell sends to the host window for icon events.
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
/// Wake-up message: drain the command queue.
const WM_TRAY_COMMAND: u32 = WM_APP + 2;
/// Asks the tray thread to remove the icon and exit.
const WM_TRAY_SHUTDOWN: u32 = WM_APP + 3;

/// `uID` of the single icon the host window owns.
const TRAY_ID: u32 = 1;

/// Keyboard selection of the icon (`NIN_SELECT | NINF_KEY`); the `windows`
/// crate has no named constant for it.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

/// Popup menu command ids. Zero is reserved: `TrackPopupMenu` returns it
/// when the menu is dismissed.
const MENU_OPEN: u32 = 1;
const MENU_TOGGLE_PAUSE: u32 = 2;
const MENU_QUIT: u32 = 3;

/// Icon resource id tried first in the executable; the stock application
/// icon is used if it is missing.
const APP_ICON_RESOURCE_ID: usize = 1;

/// Added to the tooltip while sharing is paused.
const PAUSED_TOOLTIP_SUFFIX: &str = " (sharing paused)";

/// How long [`TrayIcon::spawn`] waits for the thread to add the icon.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long dropping a [`TrayIcon`] waits for the thread to exit.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// What the user asked for through the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    /// Show and focus the main window: left click, double click, keyboard
    /// selection, a click on a notification, or "Open Yoink" in the menu.
    /// One gesture can produce more than one event (a double click is also
    /// a click), so handling must be idempotent.
    OpenWindow,
    /// "Pause sharing" or "Resume sharing" in the menu. The app decides
    /// the new state and reports it back with [`TrayIcon::set_paused`].
    TogglePauseSharing,
    /// "Quit" in the menu.
    Quit,
}

/// Errors returned by [`TrayIcon::spawn`].
#[derive(Debug, thiserror::Error)]
pub enum TrayError {
    /// The tray thread could not be started.
    #[error("could not start the tray thread: {0}")]
    Thread(#[source] std::io::Error),

    /// A Windows call failed while setting up the host window.
    #[error("{call} failed with HRESULT 0x{hresult:08X}")]
    Os {
        /// The API call that failed, for diagnostics.
        call: &'static str,
        /// The failure code as an `HRESULT`.
        hresult: u32,
    },

    /// The shell did not accept the icon, usually because Explorer's
    /// notification area is not running (for example on a session without
    /// a desktop). The app should then quit on close instead of hiding.
    #[error("the notification area did not accept the tray icon")]
    ShellUnavailable,

    /// The tray thread stopped, or did not report back in time, before the
    /// icon was ready.
    #[error("the tray thread stopped before the icon was ready")]
    ThreadStopped,
}

/// Requests from other threads, handled on the tray thread.
enum Command {
    /// Show a notification; both strings are already sanitised.
    Balloon { title: String, body: String },
    /// Update the menu label and tooltip for the sharing state.
    SetPaused(bool),
}

/// A live tray icon. Dropping it removes the icon and stops its thread.
pub struct TrayIcon {
    /// Raw value of the host window handle, used only with `PostMessageW`,
    /// which may be called from any thread. Stored as an integer because
    /// `HWND` is not `Send`.
    hwnd: isize,
    /// Win32 id of the tray thread, the fallback target for `WM_QUIT`.
    thread_id: u32,
    /// Queue of requests for the tray thread.
    commands: mpsc::Sender<Command>,
    /// The tray thread; `None` once joined or detached.
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for TrayIcon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrayIcon")
            .field("thread_id", &self.thread_id)
            .finish_non_exhaustive()
    }
}

impl TrayIcon {
    /// Starts the tray thread and adds the icon with `tooltip` (control
    /// characters removed, truncated to the shell's 127-character limit).
    /// Blocks until the icon is in the notification area, at most a few
    /// seconds.
    ///
    /// Events are sent with `try_send` so the tray thread never blocks:
    /// pass an unbounded channel. If the receiver is gone, events are
    /// dropped; drop the `TrayIcon` to remove the icon.
    ///
    /// The icon is the executable's icon resource 1, or the stock
    /// application icon if there is none.
    pub fn spawn(
        tooltip: &str,
        events: async_channel::Sender<TrayEvent>,
    ) -> Result<Self, TrayError> {
        let tooltip = sanitize_text(tooltip);
        let (commands, command_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("yoink-tray".to_string())
            .spawn(move || run_tray_thread(tooltip, events, command_rx, ready_tx))
            .map_err(TrayError::Thread)?;
        match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(ready)) => Ok(Self {
                hwnd: ready.hwnd,
                thread_id: ready.thread_id,
                commands,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                join_bounded(thread);
                Err(error)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                join_bounded(thread);
                Err(TrayError::ThreadStopped)
            }
            // The thread is left running detached; when it finally reports
            // back, the send fails and it removes the icon and exits.
            Err(mpsc::RecvTimeoutError::Timeout) => Err(TrayError::ThreadStopped),
        }
    }

    /// Shows a notification from the tray icon (an information balloon,
    /// shown by Windows 10/11 as a toast). Control characters and
    /// bidirectional overrides are removed; the title is cut to 63 and the
    /// body to 255 UTF-16 units. An empty body shows nothing. Best effort:
    /// nothing happens if the tray thread has stopped.
    pub fn show_balloon(&self, title: &str, body: &str) {
        self.send(Command::Balloon {
            title: sanitize_text(title),
            body: sanitize_text(body),
        });
    }

    /// Tells the tray whether sharing is paused: the menu then offers
    /// "Resume sharing" instead of "Pause sharing", and the tooltip says
    /// so. Best effort, like [`TrayIcon::show_balloon`].
    pub fn set_paused(&self, paused: bool) {
        self.send(Command::SetPaused(paused));
    }

    /// Queues `command` and wakes the tray thread.
    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            self.post(WM_TRAY_COMMAND);
        }
    }

    /// Posts `msg` to the host window; `false` if the window is gone.
    fn post(&self, msg: u32) -> bool {
        // SAFETY: `PostMessageW` may target a window owned by another
        // thread. If the window has been destroyed the call fails cleanly;
        // a recycled handle value would at worst receive a private
        // `WM_APP` message, which other windows ignore.
        unsafe { PostMessageW(Some(self.hwnd()), msg, WPARAM(0), LPARAM(0)) }.is_ok()
    }

    /// The host window handle, rebuilt from its raw value.
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut core::ffi::c_void)
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if !self.post(WM_TRAY_SHUTDOWN) {
            // SAFETY: posts `WM_QUIT` to the tray thread's queue; if the
            // thread has already exited the call fails harmlessly.
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(thread) = self.thread.take() {
            join_bounded(thread);
        }
    }
}

/// Joins `thread` if it finishes within [`SHUTDOWN_TIMEOUT`]; otherwise
/// leaves it detached. Returns whether it was joined.
fn join_bounded(thread: JoinHandle<()>) -> bool {
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    while !thread.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if thread.is_finished() {
        let _ = thread.join();
        true
    } else {
        false
    }
}

/// What the tray thread reports once the icon is in place.
struct Ready {
    /// Raw host window handle.
    hwnd: isize,
    /// Win32 thread id of the tray thread.
    thread_id: u32,
}

/// Body of the tray thread: window, icon, message loop, cleanup.
fn run_tray_thread(
    tooltip: String,
    events: async_channel::Sender<TrayEvent>,
    commands: mpsc::Receiver<Command>,
    ready: mpsc::Sender<Result<Ready, TrayError>>,
) {
    // Locals drop in reverse order: the state leaves the thread-local slot
    // first, then `window` removes the icon and destroys the window.
    let window = match HostWindow::create() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    let state = Rc::new(TrayState {
        hwnd: window.hwnd,
        icon: load_icon(window.instance),
        tooltip,
        paused: Cell::new(false),
        version_4: Cell::new(false),
        // SAFETY: the argument is a static NUL-terminated string. Zero
        // (failure) is never a real message id and is ignored below.
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        events,
        commands,
    });
    let _installed = InstalledState::install(Rc::clone(&state));
    if !state.add_icon() {
        let _ = ready.send(Err(TrayError::ShellUnavailable));
        return;
    }
    let report = Ready {
        hwnd: window.hwnd.0 as isize,
        // SAFETY: `GetCurrentThreadId` has no preconditions.
        thread_id: unsafe { GetCurrentThreadId() },
    };
    if ready.send(Ok(report)).is_err() {
        // `spawn` gave up waiting; clean up and exit.
        return;
    }
    pump_messages();
}

/// Runs the thread's message loop until `WM_QUIT` (or a `GetMessageW`
/// failure).
fn pump_messages() {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a live, writable `MSG`; a `None` window
        // retrieves messages for every window of this thread.
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        // 0 means `WM_QUIT`, -1 means an error: stop either way.
        if result.0 <= 0 {
            break;
        }
        // SAFETY: `msg` was just filled in by `GetMessageW`.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// The hidden top-level window that owns the icon. Dropping it removes the
/// icon and destroys the window; it must drop on the thread that created
/// it.
struct HostWindow {
    /// The window, owned by this wrapper.
    hwnd: HWND,
    /// The module the window class is registered in.
    instance: HINSTANCE,
}

impl HostWindow {
    /// Registers the window class (once per process) and creates the
    /// hidden window on the current thread.
    fn create() -> Result<Self, TrayError> {
        // SAFETY: a null module name returns this executable's handle,
        // which needs no release.
        let instance: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
            .map_err(|error| os_error("GetModuleHandleW", &error))?
            .into();
        register_class(instance)?;
        // SAFETY: the class was registered above with `tray_wndproc`. The
        // window has no title, no parent and no creation data, and is
        // created without `WS_VISIBLE`, so it is never shown. The handle is
        // owned by the returned wrapper.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name(),
                PCWSTR::null(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|error| os_error("CreateWindowExW", &error))?;
        Ok(Self { hwnd, instance })
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        delete_icon(self.hwnd);
        // SAFETY: `self.hwnd` was created on this thread by `create` and is
        // destroyed exactly once, here.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Name of the host window class.
fn class_name() -> PCWSTR {
    w!("Yoink.TrayHost")
}

/// Registers the host window class; a class left by an earlier tray in
/// this process is reused. The class lives until the process exits.
fn register_class(instance: HINSTANCE) -> Result<(), TrayError> {
    let class = WNDCLASSW {
        lpfnWndProc: Some(tray_wndproc),
        hInstance: instance,
        lpszClassName: class_name(),
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised for the call, the class name is
    // a static string and `tray_wndproc` matches `WNDPROC`.
    if unsafe { RegisterClassW(&class) } != 0 {
        return Ok(());
    }
    // SAFETY: `GetLastError` only reads thread-local state.
    let code = unsafe { GetLastError() };
    if code == ERROR_CLASS_ALREADY_EXISTS {
        Ok(())
    } else {
        Err(TrayError::Os {
            call: "RegisterClassW",
            hresult: HRESULT::from_win32(code.0).0 as u32,
        })
    }
}

/// Loads the executable's icon, or the stock application icon. Icons from
/// `LoadIconW` are shared and must not be destroyed.
fn load_icon(instance: HINSTANCE) -> HICON {
    // `MAKEINTRESOURCEW(APP_ICON_RESOURCE_ID)`: an integer resource id in
    // place of a name.
    let resource = PCWSTR(std::ptr::without_provenance(APP_ICON_RESOURCE_ID));
    // SAFETY: `instance` is this executable's module and `resource` is an
    // integer resource id, which `LoadIconW` accepts in place of a string.
    // The stock icon id is a documented predefined value.
    unsafe { LoadIconW(Some(instance), resource) }
        .or_else(|_| unsafe { LoadIconW(None, IDI_APPLICATION) })
        .unwrap_or_default()
}

/// A `NOTIFYICONDATAW` identifying this thread's icon, with nothing else
/// set.
fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        ..Default::default()
    }
}

/// Removes the icon owned by `hwnd`, if any.
fn delete_icon(hwnd: HWND) {
    let data = icon_data(hwnd);
    // SAFETY: `data` is a fully initialised `NOTIFYICONDATAW` with the
    // right `cbSize`, alive for the call. Deleting a missing icon fails
    // harmlessly.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
}

/// Per-thread state reached from the window procedure. Lives only on the
/// tray thread; fields that change use `Cell` so no borrow is ever held
/// across a call that can re-enter the window procedure (such as the
/// modal menu loop).
struct TrayState {
    /// The host window.
    hwnd: HWND,
    /// Shared icon from `LoadIconW`; never destroyed.
    icon: HICON,
    /// Sanitised base tooltip.
    tooltip: String,
    /// Whether sharing is paused, as last reported by the app.
    paused: Cell<bool>,
    /// Whether the shell accepted `NOTIFYICON_VERSION_4`.
    version_4: Cell<bool>,
    /// Id of the `TaskbarCreated` broadcast, or 0 if unavailable.
    taskbar_created: u32,
    /// Where user actions go.
    events: async_channel::Sender<TrayEvent>,
    /// Requests from other threads.
    commands: mpsc::Receiver<Command>,
}

impl TrayState {
    /// Sends `event` without blocking; dropped if the receiver is gone or
    /// a bounded channel is full.
    fn emit(&self, event: TrayEvent) {
        let _ = self.events.try_send(event);
    }

    /// The tooltip for the current sharing state.
    fn tooltip_text(&self) -> String {
        if self.paused.get() {
            format!("{}{PAUSED_TOOLTIP_SUFFIX}", self.tooltip)
        } else {
            self.tooltip.clone()
        }
    }

    /// Adds the icon and asks for version 4 behaviour. Returns `false` if
    /// the shell refused the icon.
    fn add_icon(&self) -> bool {
        let mut data = icon_data(self.hwnd);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY_CALLBACK;
        data.hIcon = self.icon;
        copy_utf16_truncated(&mut data.szTip, &self.tooltip_text());
        // SAFETY: `data` is fully initialised with the right `cbSize` and
        // alive for the call; the shell copies what it needs.
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
            return false;
        }
        data.Anonymous = NOTIFYICONDATAW_0 {
            uVersion: NOTIFYICON_VERSION_4,
        };
        // SAFETY: as above.
        let version_4 = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) }.as_bool();
        self.version_4.set(version_4);
        true
    }

    /// Updates the tooltip after a change of sharing state.
    fn update_tooltip(&self) {
        let mut data = icon_data(self.hwnd);
        data.uFlags = NIF_TIP | NIF_SHOWTIP;
        copy_utf16_truncated(&mut data.szTip, &self.tooltip_text());
        // SAFETY: `data` is fully initialised with the right `cbSize` and
        // alive for the call.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// Shows an information balloon. Both strings are already sanitised.
    fn show_balloon(&self, title: &str, body: &str) {
        // An empty `szInfo` would hide the current balloon instead.
        if body.is_empty() {
            return;
        }
        let mut data = icon_data(self.hwnd);
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        copy_utf16_truncated(&mut data.szInfoTitle, title);
        copy_utf16_truncated(&mut data.szInfo, body);
        // SAFETY: `data` is fully initialised with the right `cbSize` and
        // alive for the call.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    /// Handles every queued request.
    fn drain_commands(&self) {
        while let Ok(command) = self.commands.try_recv() {
            match command {
                Command::Balloon { title, body } => self.show_balloon(&title, &body),
                Command::SetPaused(paused) => {
                    self.paused.set(paused);
                    self.update_tooltip();
                }
            }
        }
    }

    /// Shows the popup menu at `anchor` (screen coordinates) and sends the
    /// chosen item's event.
    fn show_menu(&self, anchor: POINT) {
        let Some(menu) = PopupMenu::build(self.paused.get()) else {
            return;
        };
        // SAFETY: `menu` and `self.hwnd` are live and owned by this thread.
        // Per the `TrackPopupMenu` documentation the owner window is made
        // foreground first so the menu closes when the user clicks
        // elsewhere, and a `WM_NULL` is posted afterwards so it does not
        // need a second click. `TPM_RETURNCMD | TPM_NONOTIFY` returns the
        // chosen id (0 if dismissed) instead of sending `WM_COMMAND`.
        let chosen = unsafe {
            let _ = SetForegroundWindow(self.hwnd);
            let chosen = TrackPopupMenu(
                menu.0,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
                anchor.x,
                anchor.y,
                None,
                self.hwnd,
                None,
            );
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            chosen
        };
        drop(menu);
        if let Some(event) = u32::try_from(chosen.0).ok().and_then(menu_event) {
            self.emit(event);
        }
    }

    /// Removes and re-adds the icon after Explorer restarts.
    fn readd_icon(&self) {
        delete_icon(self.hwnd);
        let _ = self.add_icon();
    }
}

/// An owned popup menu, destroyed on drop.
struct PopupMenu(HMENU);

impl PopupMenu {
    /// Builds the tray menu for the given sharing state.
    fn build(paused: bool) -> Option<Self> {
        // SAFETY: creates an empty menu owned by the returned wrapper.
        let menu = Self(unsafe { CreatePopupMenu() }.ok()?);
        let pause_label = if paused {
            w!("&Resume sharing")
        } else {
            w!("&Pause sharing")
        };
        // SAFETY: `menu.0` is a live menu; every label is a static
        // NUL-terminated string, and a separator takes no label.
        unsafe {
            AppendMenuW(menu.0, MF_STRING, MENU_OPEN as usize, w!("&Open Yoink")).ok()?;
            AppendMenuW(menu.0, MF_STRING, MENU_TOGGLE_PAUSE as usize, pause_label).ok()?;
            AppendMenuW(menu.0, MF_SEPARATOR, 0, PCWSTR::null()).ok()?;
            AppendMenuW(menu.0, MF_STRING, MENU_QUIT as usize, w!("&Quit")).ok()?;
        }
        Some(menu)
    }
}

impl Drop for PopupMenu {
    fn drop(&mut self) {
        // SAFETY: `self.0` was created by `CreatePopupMenu`, is not
        // attached to any window, and is destroyed exactly once.
        unsafe {
            let _ = DestroyMenu(self.0);
        }
    }
}

thread_local! {
    /// The tray state of this thread, if it is a tray thread.
    static STATE: RefCell<Option<Rc<TrayState>>> = const { RefCell::new(None) };
}

/// Puts the state in the thread-local slot; takes it out again on drop.
struct InstalledState;

impl InstalledState {
    fn install(state: Rc<TrayState>) -> Self {
        let _ = STATE.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                *slot = Some(state);
            }
        });
        Self
    }
}

impl Drop for InstalledState {
    fn drop(&mut self) {
        let _ = STATE.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                slot.take();
            }
        });
    }
}

/// This thread's tray state. The borrow ends before returning, so callers
/// may re-enter the window procedure freely.
fn current_state() -> Option<Rc<TrayState>> {
    STATE
        .try_with(|slot| slot.try_borrow().ok().and_then(|slot| slot.clone()))
        .ok()
        .flatten()
}

/// A tray icon gesture, before it becomes an event or a menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gesture {
    /// Open the main window.
    Open,
    /// Show the popup menu.
    Menu,
}

/// Classifies the event code of a `WM_TRAY_CALLBACK` (the low word of
/// `lParam`). Version 4 also forwards raw mouse messages next to the
/// `NIN_*`/`WM_CONTEXTMENU` notifications, so only the latter are used
/// there; the pre-4.0 path uses the raw button-up messages.
fn classify(event: u32, version_4: bool) -> Option<Gesture> {
    if version_4 {
        match event {
            NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => {
                Some(Gesture::Open)
            }
            WM_CONTEXTMENU => Some(Gesture::Menu),
            _ => None,
        }
    } else {
        match event {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => Some(Gesture::Open),
            WM_RBUTTONUP => Some(Gesture::Menu),
            _ => None,
        }
    }
}

/// The event for a chosen menu command id.
fn menu_event(id: u32) -> Option<TrayEvent> {
    match id {
        MENU_OPEN => Some(TrayEvent::OpenWindow),
        MENU_TOGGLE_PAUSE => Some(TrayEvent::TogglePauseSharing),
        MENU_QUIT => Some(TrayEvent::Quit),
        _ => None,
    }
}

/// The low 16 bits of a message parameter.
fn low_word(value: usize) -> u32 {
    (value & 0xFFFF) as u32
}

/// The menu anchor a version 4 callback carries in `wParam`: signed 16-bit
/// screen coordinates (negative on monitors left of or above the primary).
fn anchor_from_wparam(wparam: usize) -> POINT {
    POINT {
        x: i32::from((wparam & 0xFFFF) as u16 as i16),
        y: i32::from(((wparam >> 16) & 0xFFFF) as u16 as i16),
    }
}

/// The cursor position, or the origin if it cannot be read.
fn cursor_position() -> POINT {
    let mut point = POINT::default();
    // SAFETY: `point` is a live, writable `POINT`.
    let _ = unsafe { GetCursorPos(&mut point) };
    point
}

/// Window procedure of the host window. Panics are caught and never cross
/// into the OS (I5); the message then gets default processing.
unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(|| {
        handle_message(hwnd, msg, wparam, lparam)
    })) {
        Ok(Some(result)) => result,
        // SAFETY: forwarding to the default procedure with the arguments
        // the OS gave us.
        Ok(None) | Err(_) => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Handles one message; `None` means "use default processing".
fn handle_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    match msg {
        WM_TRAY_CALLBACK => {
            if let Some(state) = current_state() {
                match classify(low_word(lparam.0 as usize), state.version_4.get()) {
                    Some(Gesture::Open) => state.emit(TrayEvent::OpenWindow),
                    Some(Gesture::Menu) => {
                        let anchor = if state.version_4.get() {
                            anchor_from_wparam(wparam.0)
                        } else {
                            cursor_position()
                        };
                        state.show_menu(anchor);
                    }
                    None => {}
                }
            }
            Some(LRESULT(0))
        }
        WM_TRAY_COMMAND => {
            if let Some(state) = current_state() {
                state.drain_commands();
            }
            Some(LRESULT(0))
        }
        WM_TRAY_SHUTDOWN => {
            // Ends the message loop; an open menu closes first, because
            // modal loops exit on `WM_QUIT` and re-post it.
            // SAFETY: affects only this thread's message queue.
            unsafe { PostQuitMessage(0) };
            Some(LRESULT(0))
        }
        WM_DESTROY => {
            delete_icon(hwnd);
            // SAFETY: affects only this thread's message queue.
            unsafe { PostQuitMessage(0) };
            Some(LRESULT(0))
        }
        _ => {
            let state = current_state()?;
            if state.taskbar_created != 0 && msg == state.taskbar_created {
                state.readd_icon();
                Some(LRESULT(0))
            } else {
                None
            }
        }
    }
}

/// Makes `text` safe to show in the shell: line breaks and tabs become
/// spaces, and other control characters and bidirectional formatting
/// characters (which could make a device name display misleadingly) are
/// removed.
fn sanitize_text(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() || is_bidi_control(c) => None,
            c => Some(c),
        })
        .collect()
}

/// Whether `c` is an invisible bidirectional mark, embedding, override or
/// isolate.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Copies `text` into the fixed UTF-16 buffer `dst` (such as `szTip`),
/// truncating at a character boundary so a surrogate pair is never split,
/// and always NUL-terminating. Unused units are zeroed. An empty `dst` is
/// left alone.
fn copy_utf16_truncated(dst: &mut [u16], text: &str) {
    let Some(capacity) = dst.len().checked_sub(1) else {
        return;
    };
    let mut written = 0;
    let mut units = [0u16; 2];
    for c in text.chars() {
        let encoded = c.encode_utf16(&mut units);
        let end = written + encoded.len();
        if end > capacity {
            break;
        }
        if let Some(slot) = dst.get_mut(written..end) {
            slot.copy_from_slice(encoded);
        }
        written = end;
    }
    if let Some(rest) = dst.get_mut(written..) {
        rest.fill(0);
    }
}

/// Builds a [`TrayError::Os`] from a failed `windows` call.
fn os_error(call: &'static str, error: &windows::core::Error) -> TrayError {
    TrayError::Os {
        call,
        hresult: error.code().0 as u32,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use windows::Win32::UI::Shell::NOTIFY_ICON_DATA_FLAGS;
    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, WM_MOUSEMOVE};

    /// The text a NUL-terminated buffer holds.
    fn text_of(buffer: &[u16]) -> String {
        let end = buffer.iter().position(|&u| u == 0).unwrap();
        String::from_utf16(&buffer[..end]).unwrap()
    }

    #[test]
    fn utf16_fixed_buffer_truncates_multibyte_safely_without_overflow() {
        // Exact fit: three units plus the NUL.
        let mut buffer = [0xFFFFu16; 4];
        copy_utf16_truncated(&mut buffer, "abc");
        assert_eq!(buffer, [b'a' as u16, b'b' as u16, b'c' as u16, 0]);

        // Longer than the buffer: cut, still terminated.
        let mut buffer = [0xFFFFu16; 4];
        copy_utf16_truncated(&mut buffer, "abcdef");
        assert_eq!(text_of(&buffer), "abc");
        assert_eq!(buffer[3], 0);

        // A surrogate pair that would straddle the end is dropped whole,
        // and the rest of the buffer is zeroed.
        let mut buffer = [0xFFFFu16; 4];
        copy_utf16_truncated(&mut buffer, "ab\u{1F600}");
        assert_eq!(buffer, [b'a' as u16, b'b' as u16, 0, 0]);

        // A surrogate pair that fits exactly is kept.
        let mut buffer = [0xFFFFu16; 4];
        copy_utf16_truncated(&mut buffer, "a\u{1F600}");
        assert_eq!(text_of(&buffer), "a\u{1F600}");
        assert_eq!(buffer[3], 0);

        // Empty text clears the buffer; an empty buffer is left alone.
        let mut buffer = [0xFFFFu16; 4];
        copy_utf16_truncated(&mut buffer, "");
        assert_eq!(buffer, [0; 4]);
        copy_utf16_truncated(&mut [], "abc");
        let mut one = [0xFFFFu16; 1];
        copy_utf16_truncated(&mut one, "abc");
        assert_eq!(one, [0]);

        // The real shell buffers, filled with emoji and accented text.
        let mut data = NOTIFYICONDATAW::default();
        let emoji = "\u{1F600}".repeat(200);
        copy_utf16_truncated(&mut data.szTip, &emoji);
        assert_eq!(text_of(&data.szTip), "\u{1F600}".repeat(63));
        assert_eq!(data.szTip[126..], [0, 0]);
        copy_utf16_truncated(&mut data.szInfoTitle, &format!("é{emoji}"));
        assert_eq!(
            text_of(&data.szInfoTitle),
            format!("é{}", "\u{1F600}".repeat(31))
        );
        copy_utf16_truncated(&mut data.szInfo, &"ü".repeat(300));
        assert_eq!(text_of(&data.szInfo), "ü".repeat(255));
        assert_eq!(data.szInfo[255], 0);

        // Control characters and bidi overrides are stripped first.
        assert_eq!(
            sanitize_text("Ojas\u{202E}'s\u{0007} PC\r\n\tjoined\u{0}\u{2066}"),
            "Ojas's PC   joined"
        );
        assert_eq!(sanitize_text("Laptop \u{1F4BB}"), "Laptop \u{1F4BB}");
        assert_eq!(sanitize_text(""), "");
    }

    #[test]
    fn tray_gestures_and_menu_ids_map_to_events() {
        for version_4 in [true, false] {
            assert_eq!(classify(WM_LBUTTONDBLCLK, version_4), Some(Gesture::Open));
            assert_eq!(
                classify(NIN_BALLOONUSERCLICK, version_4),
                Some(Gesture::Open)
            );
            assert_eq!(classify(WM_MOUSEMOVE, version_4), None);
        }
        assert_eq!(classify(NIN_SELECT, true), Some(Gesture::Open));
        assert_eq!(classify(NIN_KEYSELECT, true), Some(Gesture::Open));
        assert_eq!(classify(WM_CONTEXTMENU, true), Some(Gesture::Menu));
        // Version 4 also forwards raw button messages; they must not
        // double up with the notifications above.
        assert_eq!(classify(WM_LBUTTONUP, true), None);
        assert_eq!(classify(WM_RBUTTONUP, true), None);
        assert_eq!(classify(WM_LBUTTONUP, false), Some(Gesture::Open));
        assert_eq!(classify(WM_RBUTTONUP, false), Some(Gesture::Menu));

        assert_eq!(menu_event(0), None);
        assert_eq!(menu_event(MENU_OPEN), Some(TrayEvent::OpenWindow));
        assert_eq!(
            menu_event(MENU_TOGGLE_PAUSE),
            Some(TrayEvent::TogglePauseSharing)
        );
        assert_eq!(menu_event(MENU_QUIT), Some(TrayEvent::Quit));

        let anchor = anchor_from_wparam(0x0010_FFF6);
        assert_eq!((anchor.x, anchor.y), (-10, 16));
        assert_eq!(low_word(0x0001_0400), NIN_SELECT);
    }

    /// Spawns a tray icon. On a CI runner without a notification area the
    /// shell refuses the icon; the test is then skipped. Anywhere else a
    /// failure is a test failure.
    fn spawn_or_skip(events: async_channel::Sender<TrayEvent>) -> Option<TrayIcon> {
        match TrayIcon::spawn("Yoink test", events) {
            Ok(tray) => Some(tray),
            Err(TrayError::ShellUnavailable) if std::env::var_os("CI").is_some() => {
                eprintln!("skipped: this runner has no notification area");
                None
            }
            Err(error) => panic!("TrayIcon::spawn failed: {error}"),
        }
    }

    /// Whether the shell still knows an icon for `hwnd`.
    fn icon_exists(hwnd: HWND) -> bool {
        let mut data = icon_data(hwnd);
        data.uFlags = NOTIFY_ICON_DATA_FLAGS(0);
        // SAFETY: a fully initialised probe that changes nothing.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool()
    }

    /// The next event within two seconds.
    fn next_event(events: &async_channel::Receiver<TrayEvent>) -> Option<TrayEvent> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(event) = events.try_recv() {
                return Some(event);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    #[test]
    fn tray_icon_spawns_and_drops_cleanly() {
        let (tx, rx) = async_channel::unbounded();
        let Some(tray) = spawn_or_skip(tx) else {
            return;
        };
        let hwnd = tray.hwnd();
        assert!(icon_exists(hwnd));
        assert!(format!("{tray:?}").contains("TrayIcon"));

        tray.set_paused(true);
        tray.set_paused(false);

        // A simulated double click and an unrelated mouse move go through
        // the real window procedure and channel.
        let post = |event: u32| {
            let lparam = LPARAM((event | (TRAY_ID << 16)) as isize);
            // SAFETY: posting to the live host window.
            unsafe { PostMessageW(Some(hwnd), WM_TRAY_CALLBACK, WPARAM(0), lparam) }.unwrap();
        };
        post(WM_MOUSEMOVE);
        post(WM_LBUTTONDBLCLK);
        assert_eq!(next_event(&rx), Some(TrayEvent::OpenWindow));
        assert!(rx.try_recv().is_err());

        drop(tray);
        // The window and the thread are gone, and the thread dropped its
        // sender, which closes the channel. (The probe below cannot tell
        // a leftover icon apart once the window handle is invalid; see
        // `delete_icon_removes_a_live_icon` for that.)
        // SAFETY: `IsWindow` accepts any handle value.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        assert!(!icon_exists(hwnd));
        assert!(rx.is_closed());
    }

    #[test]
    fn delete_icon_removes_a_live_icon() {
        // The removal `HostWindow::drop` runs before destroying the window
        // (I10), checked while the window still exists.
        let window = HostWindow::create().unwrap();
        let mut data = icon_data(window.hwnd);
        data.uFlags = NIF_TIP;
        copy_utf16_truncated(&mut data.szTip, "Yoink test");
        // SAFETY: a fully initialised `NOTIFYICONDATAW` for a live window
        // owned by this thread.
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
            assert!(
                std::env::var_os("CI").is_some(),
                "the shell refused a tray icon"
            );
            eprintln!("skipped: this runner has no notification area");
            return;
        }
        assert!(icon_exists(window.hwnd));
        delete_icon(window.hwnd);
        assert!(!icon_exists(window.hwnd));
        drop(window);
    }

    /// Shows a real notification on the desktop. Run by hand with
    /// `--ignored` to see it; not run in CI because it pops up a toast.
    #[test]
    #[ignore = "shows a desktop notification; run by hand"]
    fn tray_balloon_shows_notification_manually() {
        let (tx, _rx) = async_channel::unbounded();
        let tray = TrayIcon::spawn("Yoink test", tx).unwrap();
        tray.set_paused(true);
        tray.show_balloon("Yoink test", "Join request from \u{202E}Test PC\r\n");
        std::thread::sleep(Duration::from_secs(4));
        drop(tray);
    }
}
