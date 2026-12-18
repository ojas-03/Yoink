//! Monitor enumeration and change notification (spec 3.4, task P2-T3).
//!
//! `enumerate` walks `EnumDisplayMonitors` + `GetMonitorInfoW` for bounds,
//! `GetDpiForMonitor` for scale, and the display-config API
//! (`QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`) for stable ids:
//! each active path joins `\\.\DISPLAYn` (`viewGdiDeviceName`) to a
//! `monitorDevicePath`, which identifies the physical monitor across
//! reboots and replugging. When the target name is unavailable the id
//! falls back to `"{szDevice}#{adapterLuid:08x}{id:08x}"`, and when a
//! `szDevice` joins to no path at all the GDI name itself is the id.
//!
//! `events` is a lazily started watcher thread: broadcast messages such
//! as `WM_DISPLAYCHANGE` do NOT reach `HWND_MESSAGE` windows, so the
//! thread owns a hidden TOP-LEVEL window (like the tray host) and pumps
//! messages. `WM_DISPLAYCHANGE` covers monitor add/remove, resolution,
//! DPI and layout changes; `WM_DEVICECHANGE` is treated as a hint too.
//! Every notification resets a 300 ms [`Debounce`]; when the burst
//! settles, one `()` is sent. `MsgWaitForMultipleObjects` with the
//! debounce deadline as its timeout drives both jobs, so no timers are
//! needed.
//!
//! Dropping [`WinDisplays`] posts a private `WM_APP` message to the host
//! window and joins the thread (RAII, I10). `PostThreadMessageW` is
//! deliberately not used: a reused thread id would post `WM_QUIT` into an
//! innocent message loop, while a recycled window handle at worst ignores
//! our private message.
//!
//! Coordinates are physical pixels in virtual-desktop space only when the
//! process is per-monitor-v2 DPI aware; `yoink-app` gets that from GPUI
//! at startup. Under a lesser awareness Windows virtualises the rects —
//! the values are still self-consistent for this process.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::{Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    ERROR_SUCCESS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, RECT, TRUE, WAIT_FAILED, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MONITORINFOF_PRIMARY, MSG,
    MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT,
    RegisterClassW, TranslateMessage, WM_APP, WM_DESTROY, WM_DEVICECHANGE, WM_DISPLAYCHANGE,
    WM_QUIT, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows::core::{BOOL, PCWSTR, w};

use yoink_layout::{Monitor, MonitorId, PxRect};
use yoink_platform::{Displays, DisplaysError, DisplaysEvents};

/// Quiet period after which a burst of display notifications settles
/// into one event.
const DEBOUNCE_MS: u64 = 300;

/// Upper bound on enumerated monitors; more is a driver bug, not real
/// hardware.
const MAX_MONITORS: usize = 64;

/// Upper bound on display-config paths and modes; a larger count points
/// at a corrupt driver response.
const MAX_DISPLAY_PATHS: u32 = 256;

/// DPI assumed when `GetDpiForMonitor` cannot answer (detached or
/// mirrored displays): 96 DPI = 100 %.
const FALLBACK_DPI: u32 = 96;

/// `dwMilliseconds` value that waits forever (`INFINITE`, 0xFFFFFFFF).
const INFINITE_MS: u32 = u32::MAX;

/// Private message asking the watcher thread to exit its message loop.
const WM_DISPLAYS_SHUTDOWN: u32 = WM_APP + 1;

/// How long the first `events()` call waits for the watcher to come up.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long dropping [`WinDisplays`] waits for the watcher to exit.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// The Win32 [`Displays`] implementation. `new` is cheap; the
/// notification thread (hidden top-level window + message pump) starts
/// lazily on the first `events()` call and stops on drop (RAII).
pub struct WinDisplays {
    /// The shared event channel plus the lazily started watcher.
    shared: Mutex<Shared>,
}

/// Shared state behind [`WinDisplays`].
struct Shared {
    /// Sends one `()` per settled display change; cloned into the
    /// watcher thread.
    events_tx: async_channel::Sender<()>,
    /// The single receive queue every `events()` call clones.
    events_rx: async_channel::Receiver<()>,
    /// The watcher thread, once `events()` has started it.
    watcher: Option<Watcher>,
}

impl WinDisplays {
    /// Creates the object; no threads or windows exist yet.
    pub fn new() -> Self {
        let (events_tx, events_rx) = async_channel::unbounded();
        Self {
            shared: Mutex::new(Shared {
                events_tx,
                events_rx,
                watcher: None,
            }),
        }
    }
}

impl Default for WinDisplays {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for WinDisplays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let watcher_active = self
            .shared
            .lock()
            .map(|shared| shared.watcher.is_some())
            .unwrap_or(false);
        f.debug_struct("WinDisplays")
            .field("watcher_active", &watcher_active)
            .finish()
    }
}

impl Drop for WinDisplays {
    fn drop(&mut self) {
        let shared = self.shared.get_mut().unwrap_or_else(|p| p.into_inner());
        if let Some(watcher) = shared.watcher.take() {
            watcher.stop();
        }
    }
}

impl Displays for WinDisplays {
    fn enumerate(&self) -> Result<Vec<Monitor>, DisplaysError> {
        enumerate_monitors()
    }

    fn events(&self) -> DisplaysEvents {
        let mut shared = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        if shared.watcher.is_none() {
            shared.watcher = Watcher::start(shared.events_tx.clone());
        }
        DisplaysEvents::new(shared.events_rx.clone())
    }
}

/// The lazily started watcher thread and its host window.
struct Watcher {
    /// Raw host window handle, used only with `PostMessageW`, which may
    /// be called from any thread. Stored as an integer because `HWND` is
    /// not `Send`.
    hwnd: isize,
    /// The `yoink-displays` thread; joined on stop.
    thread: JoinHandle<()>,
}

impl Watcher {
    /// Spawns the thread and waits — bounded — until its hidden window
    /// exists. Returns `None` if the thread or the window could not be
    /// created: `events()` then delivers a receiver that stays silent.
    fn start(events: async_channel::Sender<()>) -> Option<Self> {
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("yoink-displays".to_string())
            .spawn(move || run_watcher_thread(events, ready_tx))
            .ok()?;
        match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Some(hwnd)) => Some(Self { hwnd, thread }),
            Ok(None) => {
                // The thread failed to create its window and already
                // exited.
                join_bounded(thread);
                None
            }
            // The thread is left running detached; when it finally
            // reports back, the send fails and it exits.
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                join_bounded(thread);
                None
            }
        }
    }

    /// Posts the shutdown message and waits, bounded, for the thread.
    fn stop(self) {
        // SAFETY: `PostMessageW` may target a window owned by another
        // thread. If the window has been destroyed the call fails
        // cleanly; a recycled handle would at worst receive a private
        // `WM_APP` message, which other windows ignore. `WM_QUIT` is not
        // posted here for the same reason the tray avoids thread ids: it
        // could reach an unrelated message loop.
        let _ = unsafe {
            PostMessageW(
                Some(self.hwnd()),
                WM_DISPLAYS_SHUTDOWN,
                WPARAM(0),
                LPARAM(0),
            )
        };
        join_bounded(self.thread);
    }

    /// The host window handle, rebuilt from its raw value.
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut core::ffi::c_void)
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

/// Body of the watcher thread: create the hidden host window, install
/// the state its window procedure reaches, then pump messages.
fn run_watcher_thread(events: async_channel::Sender<()>, ready: mpsc::Sender<Option<isize>>) {
    // Locals drop in reverse order on exit: the state leaves the
    // thread-local slot first, then `window` destroys the window.
    let Some(window) = HostWindow::create() else {
        let _ = ready.send(None);
        return;
    };
    let state = Rc::new(WatcherState {
        events,
        epoch: Instant::now(),
        debounce: RefCell::new(Debounce::new(DEBOUNCE_MS)),
    });
    let _installed = InstalledState::install(Rc::clone(&state));
    if ready.send(Some(window.hwnd.0 as isize)).is_err() {
        // `Watcher::start` gave up waiting; clean up and exit.
        return;
    }
    // A display change that landed between thread spawn and window
    // creation was broadcast to nobody; this priming event makes the
    // first `enumerate` after `events()` refresh regardless.
    let _ = state.events.try_send(());
    pump_messages(&state);
}

/// Runs the message loop until `WM_QUIT`, firing one event per settled
/// notification burst. The debounce deadline is the wait timeout, so no
/// `SetTimer`/`WM_TIMER` machinery is needed.
fn pump_messages(state: &WatcherState) {
    let mut msg = MSG::default();
    'pump: loop {
        let timeout = state
            .debounce
            .borrow()
            .remaining_ms(state.now_ms())
            .map(|ms| u32::try_from(ms).unwrap_or(INFINITE_MS))
            .unwrap_or(INFINITE_MS);
        // SAFETY: no object handles; waits for new input on this
        // thread's message queue for at most `timeout` ms.
        let wait = unsafe { MsgWaitForMultipleObjects(Some(&[]), false, timeout, QS_ALLINPUT) };
        if wait == WAIT_FAILED {
            break;
        }
        loop {
            // SAFETY: `msg` is a live, writable `MSG`; a `None` window
            // retrieves both window and thread messages of this thread.
            let got = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
            if !got.as_bool() {
                break;
            }
            if msg.message == WM_QUIT {
                break 'pump;
            }
            // SAFETY: `msg` was just filled in by `PeekMessageW`.
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // Whether the wait timed out or messages arrived, a due burst
        // fires exactly once.
        if state.debounce.borrow_mut().fire_if_due(state.now_ms()) {
            state.emit();
        }
    }
}

/// Per-thread state reached from the window procedure. Lives only on the
/// watcher thread.
struct WatcherState {
    /// Where settled change notifications go.
    events: async_channel::Sender<()>,
    /// Base for `now_ms`.
    epoch: Instant,
    /// The pending-burst tracker; only ever borrowed on this thread.
    debounce: RefCell<Debounce>,
}

impl WatcherState {
    /// Monotonic milliseconds since the watcher started.
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Records a display notification, moving the burst's deadline.
    fn note_change(&self) {
        self.debounce.borrow_mut().note(self.now_ms());
    }

    /// Sends the settled event without blocking; dropped if the
    /// receiver is gone.
    fn emit(&self) {
        let _ = self.events.try_send(());
    }
}

/// Pure debounce state: a burst of signals within `window_ms` settles
/// into one shot, due `window_ms` after the LAST signal. Kept free of
/// Win32 so tests can drive it with a made-up clock.
struct Debounce {
    /// The quiet period, in milliseconds.
    window_ms: u64,
    /// Due time of the pending shot; `None` when idle.
    deadline_ms: Option<u64>,
}

impl Debounce {
    /// An idle debouncer with the given quiet period.
    fn new(window_ms: u64) -> Self {
        Self {
            window_ms,
            deadline_ms: None,
        }
    }

    /// Records a signal at `now_ms`; the shot is due `window_ms` later.
    fn note(&mut self, now_ms: u64) {
        self.deadline_ms = Some(now_ms.saturating_add(self.window_ms));
    }

    /// Milliseconds until the pending shot is due (`0` when overdue);
    /// `None` when idle, meaning the wait may be infinite.
    fn remaining_ms(&self, now_ms: u64) -> Option<u64> {
        self.deadline_ms.map(|d| d.saturating_sub(now_ms))
    }

    /// Consumes the pending shot if it is due; returns whether it fired.
    fn fire_if_due(&mut self, now_ms: u64) -> bool {
        if self.deadline_ms.is_some_and(|d| now_ms >= d) {
            self.deadline_ms = None;
            true
        } else {
            false
        }
    }
}

/// The hidden top-level window that receives display broadcasts.
/// Dropping it destroys the window; it must drop on the thread that
/// created it.
struct HostWindow {
    /// The window, owned by this wrapper.
    hwnd: HWND,
}

impl HostWindow {
    /// Registers the window class (best effort; a class left by an
    /// earlier watcher in this process is reused) and creates the hidden
    /// window on the current thread.
    fn create() -> Option<Self> {
        // SAFETY: a null module name returns this executable's handle,
        // which needs no release.
        let instance: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
            .ok()
            .map(HINSTANCE::from)?;
        register_class(instance);
        // SAFETY: the class was registered above with `displays_wndproc`.
        // The window has no title and no parent, is created without
        // `WS_VISIBLE` and shows no taskbar button. It must be top-level:
        // broadcasts such as `WM_DISPLAYCHANGE` never reach
        // `HWND_MESSAGE` windows. The handle is owned by the returned
        // wrapper.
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
        .ok()?;
        Some(Self { hwnd })
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        // SAFETY: `self.hwnd` was created on this thread by `create` and
        // is destroyed exactly once, here. `DestroyWindow` on an
        // already-destroyed handle fails harmlessly.
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Name of the host window class.
fn class_name() -> PCWSTR {
    w!("Yoink.DisplaysHost")
}

/// Registers the host window class; the class lives until the process
/// exits. A failure is not reported: `CreateWindowExW` then fails and the
/// watcher degrades to "no events".
fn register_class(instance: HINSTANCE) {
    let class = WNDCLASSW {
        lpfnWndProc: Some(displays_wndproc),
        hInstance: instance,
        lpszClassName: class_name(),
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised for the call, the class name
    // is a static string and `displays_wndproc` matches `WNDPROC`. A
    // repeat registration fails with `ERROR_CLASS_ALREADY_EXISTS` and
    // the earlier class — with the same procedure — is reused.
    let _ = unsafe { RegisterClassW(&class) };
}

thread_local! {
    /// The watcher state of this thread, if it is the watcher thread.
    static STATE: RefCell<Option<Rc<WatcherState>>> = const { RefCell::new(None) };
}

/// Puts the state in the thread-local slot; takes it out again on drop.
struct InstalledState;

impl InstalledState {
    fn install(state: Rc<WatcherState>) -> Self {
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

/// This thread's watcher state. The borrow ends before returning, so
/// callers may re-enter the window procedure freely.
fn current_state() -> Option<Rc<WatcherState>> {
    STATE
        .try_with(|slot| slot.try_borrow().ok().and_then(|slot| slot.clone()))
        .ok()
        .flatten()
}

/// Window procedure of the host window. Panics are caught and never
/// cross into the OS (I5); the message then gets default processing.
unsafe extern "system" fn displays_wndproc(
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
fn handle_message(_hwnd: HWND, msg: u32, _wparam: WPARAM, _lparam: LPARAM) -> Option<LRESULT> {
    match msg {
        // Monitor add/remove, resolution, DPI or layout change, plus
        // device arrivals as a bonus trigger.
        WM_DISPLAYCHANGE | WM_DEVICECHANGE => {
            if let Some(state) = current_state() {
                state.note_change();
            }
            Some(LRESULT(0))
        }
        WM_DISPLAYS_SHUTDOWN | WM_DESTROY => {
            // Ends the message loop.
            // SAFETY: affects only this thread's message queue.
            unsafe { PostQuitMessage(0) };
            Some(LRESULT(0))
        }
        _ => None,
    }
}

/// The fields of one monitor the enumeration pass collects.
struct RawMonitor {
    /// GDI device name, e.g. `\\.\DISPLAY1`; joins to display-config
    /// paths and anchors the fallback id.
    sz_device: String,
    /// Bounds in virtual-desktop coordinates (physical pixels under
    /// per-monitor-v2 awareness).
    rect: PxRect,
    /// `MONITORINFOF_PRIMARY` was set.
    primary: bool,
    /// `dpiX * 100 / 96`, rounded.
    scale_percent: u16,
}

/// Lists every attached display, bounded to [`MAX_MONITORS`].
fn enum_hmonitors() -> Result<Vec<HMONITOR>, DisplaysError> {
    let mut found: Vec<HMONITOR> = Vec::new();
    // SAFETY: `enum_monitors_proc` matches `MONITORENUMPROC`. The
    // `LPARAM` points to `found`, which outlives the call; the callback
    // runs synchronously on this thread, so the `&mut` it creates there
    // is the sole access while enumeration runs.
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_proc),
            LPARAM(&raw mut found as isize),
        )
    };
    if !ok.as_bool() {
        return Err(last_error("EnumDisplayMonitors"));
    }
    Ok(found)
}

/// `EnumDisplayMonitors` callback. Pure beyond pushing into the `Vec`
/// behind `lparam`; panics are caught and never cross into the OS (I5).
/// Always continues the enumeration, so a `FALSE` result from
/// `EnumDisplayMonitors` always means a real failure.
unsafe extern "system" fn enum_monitors_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `lparam` is the `&raw mut Vec<HMONITOR>` passed by
        // `enum_hmonitors`, which is alive and not otherwise accessed
        // while `EnumDisplayMonitors` runs.
        let found = unsafe { &mut *(lparam.0 as *mut Vec<HMONITOR>) };
        if found.len() < MAX_MONITORS {
            found.push(hmonitor);
        }
    }));
    TRUE
}

/// Reads bounds, flags, device name and effective DPI of one monitor.
/// Returns `None` when `GetMonitorInfoW` fails — the monitor went away
/// mid-enumeration and is correctly left out.
fn raw_monitor(hmonitor: HMONITOR) -> Option<RawMonitor> {
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: `hmonitor` came from the current enumeration pass and is
    // valid. `MONITORINFOEXW` is `MONITORINFO` followed by `szDevice`
    // (`repr(C)`), so a `*mut MONITORINFOEXW` is a valid
    // `*mut MONITORINFO` whose `cbSize` advertises the extended size;
    // `info` is live and writable for the call.
    let ok = unsafe { GetMonitorInfoW(hmonitor, (&raw mut info).cast::<MONITORINFO>()) };
    if !ok.as_bool() {
        return None;
    }
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    // SAFETY: `hmonitor` is valid as above; `dpi_x`/`dpi_y` are live,
    // writable locals the call fills in.
    let dpi = match unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
    {
        Ok(()) if dpi_x != 0 => dpi_x,
        _ => FALLBACK_DPI,
    };
    Some(RawMonitor {
        sz_device: utf16_z(&info.szDevice),
        rect: PxRect {
            left: info.monitorInfo.rcMonitor.left,
            top: info.monitorInfo.rcMonitor.top,
            right: info.monitorInfo.rcMonitor.right,
            bottom: info.monitorInfo.rcMonitor.bottom,
        },
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        scale_percent: scale_percent_from_dpi(dpi),
    })
}

/// DPI to scale percent, round-half-up: 96 → 100, 110 → 115, 144 → 150.
/// Saturates at `u16::MAX` on absurd input.
fn scale_percent_from_dpi(dpi: u32) -> u16 {
    u16::try_from((u64::from(dpi) * 100 + 48) / 96).unwrap_or(u16::MAX)
}

/// One active display-config path, reduced to what stable ids need.
struct PathJoin {
    /// `viewGdiDeviceName`, e.g. `\\.\DISPLAY1` — joins to a monitor's
    /// `szDevice`.
    gdi_device_name: String,
    /// `monitorDevicePath`, or `None` when `GET_TARGET_NAME` failed.
    monitor_device_path: Option<String>,
    /// The target's adapter LUID folded into one `u64`
    /// (`HighPart << 32 | LowPart`).
    adapter_luid: u64,
    /// The target id within the adapter.
    target_id: u32,
}

/// The stable [`MonitorId`] for the monitor behind `sz_device`: the
/// display-config `monitorDevicePath`, or `"{szDevice}#{adapterLuid:08x}{id:08x}"`
/// built from the target's adapter LUID and id when the target name is
/// unavailable, or `szDevice` itself when no active path joins to it.
fn monitor_id_for(sz_device: &str, paths: &[PathJoin]) -> MonitorId {
    match paths.iter().find(|p| p.gdi_device_name == sz_device) {
        Some(path) => match path.monitor_device_path.as_deref() {
            Some(device_path) if !device_path.is_empty() => MonitorId(device_path.to_string()),
            _ => MonitorId(format!(
                "{sz_device}#{:08x}{:08x}",
                path.adapter_luid, path.target_id
            )),
        },
        None => MonitorId(sz_device.to_string()),
    }
}

/// Reads the `QDC_ONLY_ACTIVE_PATHS` path table and turns each path into
/// a [`PathJoin`]. Paths whose source name cannot be resolved are
/// skipped; a path whose target name cannot be resolved keeps a
/// `None` `monitor_device_path` so the fallback id is used.
fn query_path_joins() -> Result<Vec<PathJoin>, DisplaysError> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    // SAFETY: `path_count` and `mode_count` are live, writable locals the
    // call fills in.
    let err = unsafe {
        GetDisplayConfigBufferSizes(
            QDC_ONLY_ACTIVE_PATHS,
            &raw mut path_count,
            &raw mut mode_count,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(error_code("GetDisplayConfigBufferSizes", err.0));
    }
    if path_count > MAX_DISPLAY_PATHS || mode_count > MAX_DISPLAY_PATHS {
        return Err(DisplaysError::Os(format!(
            "QueryDisplayConfig reported {path_count} paths and {mode_count} modes (limit {MAX_DISPLAY_PATHS})"
        )));
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    // SAFETY: both buffers hold at least the counts the first call
    // reported and stay alive for the call; the counts may shrink.
    let err = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &raw mut path_count,
            paths.as_mut_ptr(),
            &raw mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(error_code("QueryDisplayConfig", err.0));
    }
    paths.truncate(usize::try_from(path_count).unwrap_or(0));
    Ok(paths.iter().filter_map(path_join).collect())
}

/// Resolves the source and target device names of one path. `None` when
/// `GET_SOURCE_NAME` fails — without the GDI name the path cannot join
/// to any `szDevice`.
fn path_join(path: &DISPLAYCONFIG_PATH_INFO) -> Option<PathJoin> {
    let gdi_device_name = source_device_name(path)?;
    Some(PathJoin {
        gdi_device_name,
        monitor_device_path: target_device_path(path),
        adapter_luid: luid_to_u64(path.targetInfo.adapterId),
        target_id: path.targetInfo.id,
    })
}

/// The path's `viewGdiDeviceName` (`\\.\DISPLAYn`), or `None` if
/// `GET_SOURCE_NAME` failed.
fn source_device_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: `name` is a live, writable `DISPLAYCONFIG_SOURCE_DEVICE_NAME`
    // whose header carries its real size and type.
    let ok = unsafe { DisplayConfigGetDeviceInfo(&raw mut name.header) };
    if ok == ERROR_SUCCESS.0 as i32 {
        Some(utf16_z(&name.viewGdiDeviceName))
    } else {
        None
    }
}

/// The path's `monitorDevicePath` — the stable physical-monitor id — or
/// `None` if `GET_TARGET_NAME` failed.
fn target_device_path(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..Default::default()
    };
    // SAFETY: `name` is a live, writable `DISPLAYCONFIG_TARGET_DEVICE_NAME`
    // whose header carries its real size and type.
    let ok = unsafe { DisplayConfigGetDeviceInfo(&raw mut name.header) };
    if ok == ERROR_SUCCESS.0 as i32 {
        Some(utf16_z(&name.monitorDevicePath))
    } else {
        None
    }
}

/// Folds a `LUID` into one `u64` for id formatting.
fn luid_to_u64(luid: windows::Win32::Foundation::LUID) -> u64 {
    (u64::from(luid.HighPart as u32) << 32) | u64::from(luid.LowPart)
}

/// Full monitor enumeration (spec 3.4).
fn enumerate_monitors() -> Result<Vec<Monitor>, DisplaysError> {
    let hmonitors = enum_hmonitors()?;
    // `QueryDisplayConfig` can legitimately fail where `EnumDisplayMonitors`
    // still works (RDP/remote sessions, indirect-display drivers). Degrade
    // to the `szDevice` fallback ids rather than reporting zero monitors
    // on a machine with working displays — a degraded id beats none.
    let paths = query_path_joins().unwrap_or_default();
    let mut monitors = Vec::with_capacity(hmonitors.len());
    for hmonitor in hmonitors {
        // A monitor that vanished mid-pass is correctly left out.
        if let Some(raw) = raw_monitor(hmonitor) {
            monitors.push(Monitor {
                id: monitor_id_for(&raw.sz_device, &paths),
                rect: raw.rect,
                scale_percent: raw.scale_percent,
                primary: raw.primary,
            });
        }
    }
    Ok(monitors)
}

/// Decodes a NUL-terminated UTF-16 buffer (such as `szDevice` or
/// `monitorDevicePath`) up to its first NUL; unpaired surrogates become
/// the replacement character.
fn utf16_z(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

/// [`DisplaysError::Os`] for a failed call that sets `GetLastError`.
fn last_error(call: &'static str) -> DisplaysError {
    // SAFETY: `GetLastError` only reads thread-local state.
    let code = unsafe { GetLastError() }.0;
    DisplaysError::Os(format!("{call} failed with Win32 error {code}"))
}

/// [`DisplaysError::Os`] for a call that returns a Win32 error code.
fn error_code(call: &'static str, code: u32) -> DisplaysError {
    DisplaysError::Os(format!("{call} failed with Win32 error {code}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;
    use yoink_platform::TryRecvDisplaysError;

    /// Builds a join-table entry.
    fn path(gdi_name: &str, device_path: Option<&str>, luid: u64, target: u32) -> PathJoin {
        PathJoin {
            gdi_device_name: gdi_name.to_string(),
            monitor_device_path: device_path.map(str::to_string),
            adapter_luid: luid,
            target_id: target,
        }
    }

    #[test]
    fn target_name_join_maps_szdevice_to_monitor_path() {
        let paths = vec![
            path(
                r"\\.\DISPLAY1",
                Some(r"\\?\DISPLAY#SAM0A1B#5&1a2b3c4d&0&UID256#{e6f07b5f}"),
                0x1111_2222,
                7,
            ),
            path(
                r"\\.\DISPLAY2",
                Some(r"\\?\DISPLAY#DEL0FF0#5&deadbeef&0&UID512#{e6f07b5f}"),
                0x1111_2222,
                8,
            ),
        ];
        assert_eq!(
            monitor_id_for(r"\\.\DISPLAY1", &paths),
            MonitorId(r"\\?\DISPLAY#SAM0A1B#5&1a2b3c4d&0&UID256#{e6f07b5f}".to_string())
        );
        assert_eq!(
            monitor_id_for(r"\\.\DISPLAY2", &paths),
            MonitorId(r"\\?\DISPLAY#DEL0FF0#5&deadbeef&0&UID512#{e6f07b5f}".to_string())
        );
    }

    #[test]
    fn stable_id_falls_back_when_target_lookup_fails() {
        let paths = vec![path(r"\\.\DISPLAY3", None, 0x9abc, 0x12)];
        // The target name failed: id = "{szDevice}#{adapterLuid}{id}".
        assert_eq!(
            monitor_id_for(r"\\.\DISPLAY3", &paths),
            MonitorId(r"\\.\DISPLAY3#00009abc00000012".to_string())
        );

        // An empty target name is treated as unavailable too.
        let empty = vec![path("D", Some(""), 1, 2)];
        assert_eq!(
            monitor_id_for("D", &empty),
            MonitorId("D#0000000100000002".to_string())
        );

        // No path joins to the GDI name at all: the name itself is the id.
        assert_eq!(
            monitor_id_for(r"\\.\DISPLAY9", &paths),
            MonitorId(r"\\.\DISPLAY9".to_string())
        );
    }

    #[test]
    fn scale_percent_from_dpi() {
        for (dpi, percent) in [
            (96, 100),
            (110, 115),
            (120, 125),
            (144, 150),
            (192, 200),
            (216, 225),
        ] {
            assert_eq!(super::scale_percent_from_dpi(dpi), percent, "dpi {dpi}");
        }
        // Absurd values saturate instead of wrapping or panicking.
        assert_eq!(super::scale_percent_from_dpi(u32::MAX), u16::MAX);
        assert_eq!(super::scale_percent_from_dpi(0), 0);
    }

    #[test]
    fn debounce_collapses_burst_into_one_event() {
        let mut debounce = Debounce::new(300);
        // Idle: an infinite wait and nothing to fire.
        assert_eq!(debounce.remaining_ms(0), None);
        assert!(!debounce.fire_if_due(0));

        // A burst keeps moving the deadline out.
        debounce.note(0);
        debounce.note(100);
        debounce.note(250);
        assert_eq!(debounce.remaining_ms(250), Some(300));
        assert_eq!(debounce.remaining_ms(549), Some(1));
        assert!(!debounce.fire_if_due(549));
        assert!(debounce.fire_if_due(550));
        // One shot only: a second poll finds nothing pending.
        assert!(!debounce.fire_if_due(600));
        assert_eq!(debounce.remaining_ms(600), None);

        // A later burst fires again.
        debounce.note(1_000);
        assert_eq!(debounce.remaining_ms(1_000), Some(300));
        assert!(debounce.fire_if_due(1_300));

        // Absurd times saturate rather than wrap: the deadline clamps at
        // `u64::MAX` instead of wrapping to the past.
        debounce.note(u64::MAX - 10);
        assert_eq!(debounce.remaining_ms(u64::MAX - 10), Some(10));
        assert!(debounce.fire_if_due(u64::MAX));
    }

    #[test]
    fn enumerate_returns_sane_monitors() {
        let displays = WinDisplays::new();
        let monitors = match displays.enumerate() {
            Ok(monitors) if !monitors.is_empty() => monitors,
            // A runner without an interactive desktop reports no
            // monitors: skip rather than fail, like the tray tests do.
            other if std::env::var_os("CI").is_some() => {
                eprintln!("skipped: this runner reports no monitors: {other:?}");
                return;
            }
            Ok(_) => panic!("enumerate found no monitors"),
            Err(e) => panic!("enumerate failed: {e}"),
        };
        assert!(monitors.iter().any(|m| m.primary), "no primary monitor");
        for monitor in &monitors {
            assert!(monitor.rect.is_valid(), "{monitor:?}");
            assert!(!monitor.id.0.is_empty(), "{monitor:?}");
            assert!((25..=1000).contains(&monitor.scale_percent), "{monitor:?}");
        }
        // Stable ids are unique within the set.
        let mut ids: Vec<&str> = monitors.iter().map(|m| m.id.0.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), monitors.len(), "duplicate monitor ids");
    }

    /// Polls `events` until one is queued or the deadline passes.
    fn wait_for(events: &DisplaysEvents, within: Duration) -> Result<(), TryRecvDisplaysError> {
        let deadline = Instant::now() + within;
        loop {
            match events.try_recv() {
                Err(TryRecvDisplaysError::Empty) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                other => return other,
            }
        }
    }

    #[test]
    fn watcher_thread_debounces_bursts_and_stops_on_drop() {
        let displays = WinDisplays::new();
        let events = displays.events();
        let hwnd = displays
            .shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .watcher
            .as_ref()
            .map(Watcher::hwnd);
        // Without a desktop session the window cannot be created; skip.
        let Some(hwnd) = hwnd else {
            assert!(
                std::env::var_os("CI").is_some(),
                "the watcher thread did not start"
            );
            eprintln!("skipped: this runner cannot host the watcher window");
            return;
        };
        let post = || {
            // SAFETY: posting a broadcast message to the live host window
            // owned by the watcher thread.
            unsafe { PostMessageW(Some(hwnd), WM_DISPLAYCHANGE, WPARAM(0), LPARAM(0)) }.unwrap();
        };

        // The watcher primes one event at startup so callers re-enumerate
        // even if a change raced the window creation; drain it here.
        wait_for(&events, Duration::from_secs(2)).unwrap();

        // A burst of three collapse into exactly one event.
        post();
        post();
        post();
        wait_for(&events, Duration::from_secs(2)).unwrap();
        assert_eq!(events.try_recv(), Err(TryRecvDisplaysError::Empty));

        // A later signal fires again.
        post();
        wait_for(&events, Duration::from_secs(2)).unwrap();

        // Dropping stops the thread, destroys the window and closes the
        // channel (the queue is empty, so reads report Closed).
        drop(displays);
        // SAFETY: `IsWindow` accepts any handle value.
        assert!(!unsafe { IsWindow(Some(hwnd)) }.as_bool());
        assert_eq!(events.try_recv(), Err(TryRecvDisplaysError::Closed));
    }
}
