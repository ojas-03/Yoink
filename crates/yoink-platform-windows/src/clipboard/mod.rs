//! The system clipboard (phase-4 P4-T1): one `yoink-clipboard` thread
//! owns a hidden window that listens for `WM_CLIPBOARDUPDATE` and
//! serves `WM_RENDERFORMAT`. Every trait call is a command posted to
//! that thread — `OpenClipboard`, `GetClipboardData` and friends all
//! run there — so `SetClipboardData` ownership and deferred renders
//! live where Windows requires them.
//!
//! The thread is an STA in spirit: plain user32 clipboard calls need
//! no COM apartment, and no COM object is created here. Callback
//! discipline matches the other utility windows: `catch_unwind` around
//! the wndproc (I5), non-blocking event send only (I4), and every
//! blocking wait has a bound — a render parks the proc for at most
//! [`RENDER_TIMEOUT`].

mod formats;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_TIMEOUT, GetLastError, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats,
    GetClipboardData, GetClipboardFormatNameW, GetClipboardOwner, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PM_NOREMOVE, PeekMessageW, PostThreadMessageW, RegisterClassW, TranslateMessage,
    UnregisterClassW, WINDOW_STYLE, WM_APP, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROYCLIPBOARD,
    WM_QUIT, WM_RENDERALLFORMATS, WM_RENDERFORMAT, WNDCLASSW, WS_EX_TOOLWINDOW,
};
use windows::core::{PCWSTR, w};

use yoink_platform::{
    Clipboard, ClipboardChange, ClipboardError, ClipboardFormat, ClipboardOffer, ClipboardWrite,
    RenderRequest, RenderTicket,
};

use formats::{
    FormatIds, candidates_for, excluded, logical_for_os, names, payload_to_text, text_to_payload,
};

/// Window class of the listener window.
const CLASS: PCWSTR = w!("Yoink.Clipboard");
/// Wakes the pump to drain the command queue.
const WM_COMMAND: u32 = WM_APP;
/// Changes buffered for the engine; past this they drop rather than
/// block the window proc (a burst of copies just loses its middle).
const EVENT_QUEUE: usize = 64;
/// Text rides the offer inline at or under this many UTF-16 bytes
/// (phase-4 P4-T3's inline cap).
const INLINE_TEXT_MAX_BYTES: usize = 16 * 1024;
/// `OpenClipboard` retries while another app holds the clipboard —
/// then the call gives up quietly (phase-4 edge case).
const OPEN_RETRIES: u32 = 10;
/// The wait between `OpenClipboard` retries.
const OPEN_BACKOFF: Duration = Duration::from_millis(50);
/// Bound on a trait call's round trip to the clipboard thread.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on a `WM_RENDERFORMAT` wait for the engine's bytes — a paste
/// must never hang past this (phase-4 edge case).
const RENDER_TIMEOUT: Duration = Duration::from_secs(9);
/// Bound on thread setup and on the teardown wait in `Drop`.
const THREAD_TIMEOUT: Duration = Duration::from_secs(5);

/// A call routed to the clipboard thread; the reply channel carries
/// the answer.
enum Cmd {
    /// `read()` — snapshot the clipboard.
    Read(Sender<Result<ClipboardOffer, ClipboardError>>),
    /// `read_format()` — one format's bytes.
    ReadFormat(ClipboardFormat, Sender<Result<Vec<u8>, ClipboardError>>),
    /// `write()` — immediate payloads.
    Write(ClipboardWrite, Sender<Result<u64, ClipboardError>>),
    /// `write_deferred()` — advertised formats rendered on paste.
    WriteDeferred(
        Vec<ClipboardFormat>,
        Sender<Result<(Receiver<RenderRequest>, u64), ClipboardError>>,
    ),
}

impl std::fmt::Debug for Cmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Read(_) => "Read",
            Self::ReadFormat(..) => "ReadFormat",
            Self::Write(..) => "Write",
            Self::WriteDeferred(..) => "WriteDeferred",
        })
    }
}

/// What the window proc and command handler share. Everything here
/// lives on the clipboard thread.
struct Sink {
    /// Change events for the engine.
    tx: async_channel::Sender<ClipboardChange>,
    /// The command queue `WM_COMMAND` drains.
    commands: Receiver<Cmd>,
    /// Resolved registered-format ids.
    ids: FormatIds,
    /// `GetClipboardSequenceNumber` after our most recent write — a
    /// change with this seq is our own.
    last_write_seq: u32,
    /// Whether the current clipboard content is ours.
    we_own: bool,
    /// OS format ids the live deferred write promised.
    promised: Vec<u32>,
    /// The live deferred write's render-ask queue.
    asks: Option<Sender<RenderRequest>>,
    /// The listener window (kept for `OpenClipboard` ownership).
    hwnd: HWND,
}

impl Sink {
    /// Records the sequence number our write settled at and returns it.
    /// Read only once the clipboard is closed: `CloseClipboard`
    /// synthesises `CF_TEXT`/`CF_OEMTEXT`/`CF_LOCALE` and each bumps the
    /// sequence (measured: +3 past the last `SetClipboardData`), so a
    /// seq taken while still open never matches the update that
    /// follows — every write of ours read as a foreign copy and was
    /// offered straight back (alpha build 18: a 441-offer ping-pong in
    /// five seconds).
    fn settle_seq(&mut self) -> u64 {
        // SAFETY: read-only.
        let seq = unsafe { GetClipboardSequenceNumber() };
        self.last_write_seq = seq;
        u64::from(seq)
    }
}

/// The Win32 [`Clipboard`]: watches and edits the system clipboard
/// from its own window thread (phase-4 P4-T1). Dropping it stops the
/// thread; the channel closes once the thread exits.
#[derive(Debug)]
pub struct WinClipboard {
    /// The single event queue every `events()` call clones.
    changes: async_channel::Receiver<ClipboardChange>,
    /// The command queue — paired with the pump wakeup.
    commands: Sender<Cmd>,
    /// The clipboard thread's Win32 id for `PostThreadMessageW`.
    tid: u32,
    /// Reports setup results, then disconnects when the thread exits.
    exited: Receiver<Result<u32, u32>>,
    handle: Option<JoinHandle<()>>,
}

impl WinClipboard {
    /// Starts the clipboard thread. `Err` carries `GetLastError` from
    /// the failed setup step (`ERROR_TIMEOUT` for a thread that never
    /// reported); nothing stays registered.
    pub fn new() -> Result<Self, ClipboardError> {
        let (tx, changes) = async_channel::bounded(EVENT_QUEUE);
        let (commands, inbox) = mpsc::channel::<Cmd>();
        let (ready_tx, ready) = mpsc::channel::<Result<u32, u32>>();
        let handle = thread::Builder::new()
            .name("yoink-clipboard".to_string())
            .spawn(move || run(ready_tx, tx, inbox))
            .map_err(|e| {
                ClipboardError::Os(e.raw_os_error().map_or(ERROR_TIMEOUT.0, |c| c as u32))
            })?;
        let Ok(Ok(tid)) = ready.recv_timeout(THREAD_TIMEOUT) else {
            return Err(ClipboardError::Os(ERROR_TIMEOUT.0));
        };
        let this = Self {
            changes,
            commands,
            tid,
            exited: ready,
            handle: Some(handle),
        };
        match this.exited.recv_timeout(THREAD_TIMEOUT) {
            Ok(Ok(_)) => Ok(this),
            Ok(Err(code)) => Err(ClipboardError::Os(code)),
            Err(_) => Err(ClipboardError::Os(ERROR_TIMEOUT.0)),
        }
    }

    /// Sends `cmd` to the clipboard thread and waits for its reply —
    /// the one round trip every trait call takes.
    fn call<T>(&self, build: impl FnOnce(Sender<T>) -> Cmd) -> Result<T, ClipboardError> {
        let (tx, rx) = mpsc::channel();
        if self.commands.send(build(tx)).is_err() {
            return Err(ClipboardError::Closed);
        }
        // SAFETY: `tid` names our live thread; a dead queue fails
        // harmlessly and the recv below still times out.
        let _ = unsafe { PostThreadMessageW(self.tid, WM_COMMAND, WPARAM(0), LPARAM(0)) };
        rx.recv_timeout(CALL_TIMEOUT).map_err(|e| match e {
            mpsc::RecvTimeoutError::Disconnected => ClipboardError::Closed,
            mpsc::RecvTimeoutError::Timeout => ClipboardError::Busy,
        })
    }
}

impl Clipboard for WinClipboard {
    fn events(&self) -> async_channel::Receiver<ClipboardChange> {
        self.changes.clone()
    }

    fn read(&self) -> Result<ClipboardOffer, ClipboardError> {
        self.call(Cmd::Read)?
    }

    fn read_format(&self, format: ClipboardFormat) -> Result<Vec<u8>, ClipboardError> {
        self.call(|tx| Cmd::ReadFormat(format, tx))?
    }

    fn write(&self, write: ClipboardWrite) -> Result<u64, ClipboardError> {
        self.call(|tx| Cmd::Write(write, tx))?
    }

    fn write_deferred(
        &self,
        formats: Vec<ClipboardFormat>,
    ) -> Result<(RenderTicket, u64), ClipboardError> {
        let (requests, seq) = self.call(|tx| Cmd::WriteDeferred(formats, tx))??;
        Ok((RenderTicket::new(requests), seq))
    }
}

impl Drop for WinClipboard {
    fn drop(&mut self) {
        // SAFETY: `tid` names our thread, kept unique by the open
        // `handle`; a gone queue fails harmlessly.
        let _ = unsafe { PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        let exited = loop {
            match self.exited.recv_timeout(THREAD_TIMEOUT) {
                Ok(_) => {}
                Err(e) => break e == mpsc::RecvTimeoutError::Disconnected,
            }
        };
        if exited && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Thread body: queue, tid, window, listener, pump, teardown. `ready`
/// is held to the end so its disconnect marks the exit.
fn run(
    ready: Sender<Result<u32, u32>>,
    tx: async_channel::Sender<ClipboardChange>,
    commands: Receiver<Cmd>,
) {
    let mut msg = MSG::default();
    // SAFETY: `msg` is live; the peek forces this thread's message
    // queue into existence before the tid goes out.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let _ = ready.send(Ok(unsafe { GetCurrentThreadId() }));

    let (hinst, hwnd, ids) = match create_window() {
        Ok(created) => created,
        Err(code) => {
            let _ = ready.send(Err(code));
            return;
        }
    };
    SINK.with(|cell| {
        *cell.borrow_mut() = Some(Sink {
            tx,
            commands,
            ids,
            last_write_seq: 0,
            we_own: false,
            promised: Vec::new(),
            asks: None,
            hwnd,
        });
    });
    let _ = ready.send(Ok(0));

    // SAFETY: `msg` is a live, writable MSG; `None` retrieves every
    // message of this thread. 0 is WM_QUIT, -1 an error.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        // Thread-posted messages (hwnd = null) never reach a wndproc —
        // commands are handled here, before dispatch.
        if msg.hwnd.0.is_null() && msg.message == WM_COMMAND {
            SINK.with(|cell| {
                if let Ok(mut sink) = cell.try_borrow_mut()
                    && let Some(sink) = sink.as_mut()
                {
                    while let Ok(cmd) = sink.commands.try_recv() {
                        handle(sink, cmd);
                    }
                }
            });
            continue;
        }
        // SAFETY: `msg` was just filled in.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    // Phase-4 exit rule: we exit while owning promised-but-deferred
    // data — the formats cannot be rendered any more, so the clipboard
    // is cleared rather than left promising bytes that cannot arrive.
    let unrendered = SINK.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|s| s.we_own && !s.promised.is_empty())
            .unwrap_or(false)
    });
    if unrendered && let Ok(_open) = open(hwnd) {
        // SAFETY: clipboard open on this thread; no deferred owner
        // work runs past this point.
        let _ = unsafe { EmptyClipboard() };
    }
    // SAFETY: `hwnd` was registered on this thread.
    let _ = unsafe { RemoveClipboardFormatListener(hwnd) };
    destroy_window(hinst, hwnd);
    // Closes the engine's channel once every receiver clone is dropped.
    SINK.with(|cell| cell.borrow_mut().take());
}

thread_local! {
    /// The clipboard thread's [`Sink`]; the window proc runs on the
    /// thread that created the window, so no other thread touches it.
    static SINK: std::cell::RefCell<Option<Sink>> = const { std::cell::RefCell::new(None) };
}

/// The open-clipboard guard: `CloseClipboard` on drop. Every clipboard
/// access on the thread goes through it — the lock never escapes.
struct Open;

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: pairs with the `OpenClipboard` in `open` on the same
        // thread.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Opens the clipboard owned by `hwnd`, retrying a busy clipboard with
/// backoff (phase-4 edge case: another app holds it — bounded retries,
/// then give up quietly).
fn open(hwnd: HWND) -> Result<Open, ClipboardError> {
    for _ in 0..OPEN_RETRIES {
        // SAFETY: `hwnd` is this thread's window; the returned guard
        // closes the clipboard on drop.
        match unsafe { OpenClipboard(Some(hwnd)) } {
            Ok(()) => return Ok(Open),
            Err(_) => thread::sleep(OPEN_BACKOFF),
        }
    }
    Err(ClipboardError::Busy)
}

/// Reads `count` bytes from a clipboard handle — copies out of the
/// global memory block. `None` on a missing or empty handle.
fn read_handle(format: u32) -> Option<Vec<u8>> {
    // SAFETY: the clipboard is open on this thread; the returned handle
    // is borrowed (not freed) and valid until `CloseClipboard`.
    let mem = unsafe { GetClipboardData(format) }.ok()?;
    let hglobal = HGLOBAL(mem.0);
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 {
        return None;
    }
    // SAFETY: `hglobal` is a valid clipboard-owned block; the pointer is
    // used only inside the lock.
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` points at `size` readable bytes owned by the
    // clipboard for the lock's duration.
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) }.to_vec();
    // SAFETY: unlocks the block locked above.
    let _ = unsafe { GlobalUnlock(hglobal) };
    Some(bytes)
}

/// The `DWORD` payload of a registered privacy flag, when present.
fn flag_dword(format: u32) -> Option<u32> {
    read_handle(format).and_then(|b| {
        if b.len() >= 4 {
            Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        } else {
            None
        }
    })
}

/// The byte size of a clipboard handle's block without copying it —
/// an offer only advertises sizes, and copying a screenshot's DIB on
/// every change cost the clipboard thread (and the engine waiting on
/// it) tens of milliseconds. `None` on a missing or empty handle.
fn handle_size(format: u32) -> Option<usize> {
    // SAFETY: the clipboard is open on this thread; the handle is
    // borrowed and only measured.
    let mem = unsafe { GetClipboardData(format) }.ok()?;
    let size = unsafe { GlobalSize(HGLOBAL(mem.0)) };
    (size > 0).then_some(size)
}

/// Builds the offer snapshot: requires the clipboard open on this
/// thread.
fn read_offer(seq: u64, ids: &FormatIds) -> Result<ClipboardOffer, ClipboardError> {
    // SAFETY: only probes; the clipboard is open on this thread.
    let has = |f: u32| unsafe { IsClipboardFormatAvailable(f) }.is_ok();
    let excluded = excluded(
        has(ids.exclude_monitor),
        if has(ids.can_history) {
            flag_dword(ids.can_history)
        } else {
            None
        },
        if has(ids.can_cloud) {
            flag_dword(ids.can_cloud)
        } else {
            None
        },
    );
    let mut formats = Vec::new();
    let mut text = None;
    for format in [
        ClipboardFormat::Text,
        ClipboardFormat::Html,
        ClipboardFormat::Rtf,
        ClipboardFormat::Image,
        ClipboardFormat::Png,
    ] {
        // Every candidate in turn: a present id whose data cannot be
        // produced (a screenshot tool's empty bitmap) must not hide a
        // later one that can.
        let Some((os_id, size)) = candidates_for(format, ids)
            .into_iter()
            .filter(|f| has(*f))
            .find_map(|f| handle_size(f).map(|size| (f, size)))
        else {
            continue;
        };
        if format == ClipboardFormat::Text
            && size <= INLINE_TEXT_MAX_BYTES
            && let Some(s) = read_handle(os_id).and_then(|bytes| payload_to_text(&bytes))
        {
            text = Some(s);
        }
        formats.push((format, size as u64));
    }
    if formats.is_empty() {
        // Metadata only (I6): which formats were there, never content.
        tracing::info!(formats = ?present_formats(), "clipboard holds nothing offerable");
        return Err(ClipboardError::Empty);
    }
    Ok(ClipboardOffer {
        seq,
        excluded,
        formats,
        text,
    })
}

/// The ids and names of every format on the open clipboard — for the
/// "nothing offerable" diagnostic (names and ids only, never data).
fn present_formats() -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut format = 0u32;
    loop {
        // SAFETY: the clipboard is open on this thread; enumeration only.
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 || out.len() >= 32 {
            break;
        }
        let mut name = [0u16; 64];
        // SAFETY: `name` is a live, writable buffer of the given length.
        let len = unsafe { GetClipboardFormatNameW(format, &mut name) };
        let name = if len > 0 {
            String::from_utf16_lossy(&name[..len as usize])
        } else {
            "(standard)".to_string()
        };
        out.push((format, name));
    }
    out
}

/// Whether `hwnd` owns the clipboard right now — the ground truth for
/// "this content is our own write". A foreign copy empties the
/// clipboard and takes ownership whether or not our window got to
/// process the WM_DESTROYCLIPBOARD it was sent.
fn owned_by(hwnd: HWND) -> bool {
    // SAFETY: no preconditions; a null owner simply differs.
    unsafe { GetClipboardOwner() }.is_ok_and(|owner| owner == hwnd)
}

/// Allocates a clipboard-owned block holding `bytes` and hands it to
/// `SetClipboardData` — ownership moves to the clipboard on success.
fn set_bytes(format: u32, bytes: &[u8]) -> Result<(), ClipboardError> {
    // SAFETY: allocates a moveable block for the clipboard.
    let hglobal =
        unsafe { GlobalAlloc(windows::Win32::System::Memory::GMEM_MOVEABLE, bytes.len()) }
            .map_err(|e| ClipboardError::Os(e.code().0 as u32))?;
    // SAFETY: `hglobal` is a fresh block of `bytes.len()` bytes.
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return Err(ClipboardError::Os(last_error()));
    }
    // SAFETY: `ptr` points at `bytes.len()` writable bytes.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len()) };
    // SAFETY: unlocks the block locked above.
    let _ = unsafe { GlobalUnlock(hglobal) };
    // SAFETY: clipboard open on this thread; on success the block is
    // owned by the clipboard and must not be freed here. A deferred
    // render does the same call outside the open window (allowed for
    // WM_RENDERFORMAT).
    unsafe { SetClipboardData(format, Some(windows::Win32::Foundation::HANDLE(hglobal.0))) }
        .map_err(|e| ClipboardError::Os(e.code().0 as u32))?;
    Ok(())
}

/// The raw payload a [`ClipboardFormat`] stores for `bytes`, or `None`
/// when the payload cannot be built (bad text encoding).
fn payload_for(format: ClipboardFormat, bytes: &[u8]) -> Option<Vec<u8>> {
    match format {
        ClipboardFormat::Text => text_to_payload(bytes),
        _ => Some(bytes.to_vec()),
    }
}

/// Handles one command. Runs on the clipboard thread inside the pump.
fn handle(sink: &mut Sink, cmd: Cmd) {
    match cmd {
        Cmd::Read(reply) => {
            // While we own the clipboard it holds what the engine wrote
            // — a peer's offer or its settle — never a local copy, and
            // reading our own delayed formats would render to
            // ourselves. Nothing to offer.
            if owned_by(sink.hwnd) {
                let _ = reply.send(Err(ClipboardError::Empty));
                return;
            }
            let out = open(sink.hwnd).and_then(|_open| {
                // SAFETY: read-only; clipboard open on this thread.
                let seq = unsafe { GetClipboardSequenceNumber() } as u64;
                read_offer(seq, &sink.ids)
            });
            let _ = reply.send(out);
        }
        Cmd::ReadFormat(format, reply) => {
            let out = open(sink.hwnd).and_then(|_open| {
                let has = |f: u32| unsafe { IsClipboardFormatAvailable(f) }.is_ok();
                candidates_for(format, &sink.ids)
                    .into_iter()
                    .filter(|f| has(*f))
                    .find_map(read_handle)
                    .map(|bytes| {
                        if format == ClipboardFormat::Text {
                            payload_to_text(&bytes)
                                .map(|s| s.into_bytes())
                                .unwrap_or(bytes)
                        } else {
                            bytes
                        }
                    })
                    .ok_or(ClipboardError::Empty)
            });
            let _ = reply.send(out);
        }
        Cmd::Write(write, reply) => {
            let out = open(sink.hwnd).and_then(|_open| {
                // SAFETY: clipboard open on this thread.
                unsafe { EmptyClipboard() }.map_err(|e| ClipboardError::Os(e.code().0 as u32))?;
                for (format, bytes) in &write.formats {
                    let Some(payload) = payload_for(*format, bytes) else {
                        continue;
                    };
                    // A format goes under every candidate id; one id
                    // failing loses only that form, not the write.
                    for os_id in candidates_for(*format, &sink.ids) {
                        let _ = set_bytes(os_id, &payload);
                    }
                }
                sink.we_own = true;
                sink.promised.clear();
                sink.asks = None;
                Ok(())
            });
            let _ = reply.send(out.map(|()| sink.settle_seq()));
        }
        Cmd::WriteDeferred(formats, reply) => {
            let out = open(sink.hwnd).and_then(|_open| {
                unsafe { EmptyClipboard() }.map_err(|e| ClipboardError::Os(e.code().0 as u32))?;
                let mut promised = Vec::new();
                for format in &formats {
                    for os_id in candidates_for(*format, &sink.ids) {
                        // SAFETY: a null handle advertises the format for
                        // delayed rendering; `WM_RENDERFORMAT` answers it.
                        // An id that refuses the promise loses only that
                        // form — the rest of the offer still lands.
                        if unsafe { SetClipboardData(os_id, None) }.is_ok() {
                            promised.push(os_id);
                        }
                    }
                }
                let (tx, rx) = mpsc::channel::<RenderRequest>();
                sink.we_own = true;
                sink.promised = promised;
                sink.asks = Some(tx);
                Ok(rx)
            });
            let _ = reply.send(out.map(|rx| (rx, sink.settle_seq())));
        }
    }
}

/// Answers one `WM_RENDERFORMAT`/`WM_RENDERALLFORMATS` ask: sends the
/// engine a [`RenderRequest`] and waits for its bytes at most
/// [`RENDER_TIMEOUT`]. Returns whether the format was supplied.
///
/// The wait services queued [`Cmd`]s between slices: a remote fetch
/// can hold this ask for the full timeout and a bare wait would park
/// the pump — and every engine call queued behind it — that long
/// (alpha build 15: a paste ask during a session stalled the engine
/// long enough to lag the cursor).
fn render(sink: &mut Sink, os_id: u32) -> bool {
    let Some(asks) = sink.asks.clone() else {
        return false;
    };
    let Some(format) = logical_for_os(os_id, &sink.ids) else {
        return false;
    };
    let (reply, wait) = mpsc::sync_channel::<Option<Vec<u8>>>(1);
    if asks.send(RenderRequest::new(format, reply)).is_err() {
        return false;
    }
    let deadline = Instant::now() + RENDER_TIMEOUT;
    let bytes = loop {
        match wait.recv_timeout(Duration::from_millis(15)) {
            Ok(bytes) => break bytes,
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    return false;
                }
                while let Ok(cmd) = sink.commands.try_recv() {
                    handle(sink, cmd);
                }
            }
        }
    };
    let Some(bytes) = bytes else { return false };
    // Replies carry the engine's payload convention (Text is UTF-8);
    // `SetClipboardData` wants the OS form, so the same transcode
    // `Cmd::Write` performs applies here too — UTF-8 dropped verbatim
    // into `CF_UNICODETEXT` pastes as mojibake or nothing (alpha build
    // 17: deferred text renders produced unreadable pastes).
    let Some(payload) = payload_for(format, &bytes) else {
        return false;
    };
    // WM_RENDERFORMAT answers go straight to SetClipboardData — no
    // OpenClipboard, no EmptyClipboard (per the API contract).
    let ok = set_bytes(os_id, &payload).is_ok();
    if ok {
        // The render is OUR write: refresh the write seq so the
        // listener marks the coming update `ours`. Without this the
        // render's seq bump looks like a foreign copy and the engine
        // re-offers the peer's own content back — an offer/apply
        // ping-pong (alpha build 16: shares feed spammed "text 50 B",
        // clipboards thrashing, engine lagging).
        // SAFETY: read-only.
        sink.last_write_seq = unsafe { GetClipboardSequenceNumber() };
    }
    ok
}

/// Creates the class, the hidden window, the format listener and the
/// registered-format ids. `Err` carries `GetLastError`.
fn create_window() -> Result<(HINSTANCE, HWND, FormatIds), u32> {
    // SAFETY: a null module name returns this executable's handle.
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(PCWSTR::null()) }
        .map_err(|_| last_error())?
        .into();
    let class = WNDCLASSW {
        lpfnWndProc: Some(clipboard_wnd_proc),
        hInstance: hinst,
        lpszClassName: CLASS,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised; the name is static and the
    // proc matches `WNDPROC`. A second instance finds the class already
    // registered, which is fine.
    if unsafe { RegisterClassW(&class) } == 0
        && last_error() != windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS.0
    {
        return Err(last_error());
    }
    // SAFETY: the class is registered; the tool style keeps it off the
    // taskbar and it is never shown.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            CLASS,
            w!("yoink-clipboard"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
    }
    .map_err(|_| last_error())?;
    // SAFETY: `hwnd` is a live window owned by this thread.
    if unsafe { AddClipboardFormatListener(hwnd) }.is_err() {
        let code = last_error();
        destroy_window(hinst, hwnd);
        return Err(code);
    }
    // Registered formats resolve to runtime ids; a failed registration
    // yields 0, which simply never matches a real format.
    // SAFETY: static strings; no preconditions.
    let reg = |name: &str| -> u32 {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
    };
    let ids = FormatIds {
        html: reg(names::HTML),
        png: reg(names::PNG),
        rtf: reg(names::RTF),
        exclude_monitor: reg(names::EXCLUDE_MONITOR),
        can_history: reg(names::CAN_HISTORY),
        can_cloud: reg(names::CAN_CLOUD),
    };
    Ok((hinst, hwnd, ids))
}

/// Destroys the window and unregisters the class.
fn destroy_window(hinst: HINSTANCE, hwnd: HWND) {
    // SAFETY: `hwnd` was created on this thread and is destroyed once.
    let _ = unsafe { DestroyWindow(hwnd) };
    // SAFETY: unregisters the class registered in `create_window`.
    let _ = unsafe { UnregisterClassW(CLASS, Some(hinst)) };
}

fn last_error() -> u32 {
    // SAFETY: `GetLastError` only reads thread-local state.
    unsafe { GetLastError() }.0
}

unsafe extern "system" fn clipboard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    catch_unwind(AssertUnwindSafe(|| {
        // Only `Drop` ends this window (same rule as the session-events
        // window).
        if msg == WM_CLOSE {
            return LRESULT(0);
        }
        SINK.with(|cell| {
            if let Ok(mut sink) = cell.try_borrow_mut()
                && let Some(sink) = sink.as_mut()
            {
                match msg {
                    WM_COMMAND => {
                        while let Ok(cmd) = sink.commands.try_recv() {
                            handle(sink, cmd);
                        }
                    }
                    WM_CLIPBOARDUPDATE => {
                        // SAFETY: read-only.
                        let seq = unsafe { GetClipboardSequenceNumber() };
                        // Ours while we still own the clipboard: a
                        // foreign copy empties it first, which sends us
                        // WM_DESTROYCLIPBOARD (clearing `we_own`) before
                        // this posted update arrives — so sequence bumps
                        // from synthesised formats or render-time writes
                        // never pass for a copy.
                        let _ = sink.tx.try_send(ClipboardChange {
                            seq: seq as u64,
                            ours: owned_by(hwnd) || seq == sink.last_write_seq,
                        });
                    }
                    WM_RENDERFORMAT => {
                        let _ = render(sink, wparam.0 as u32);
                    }
                    WM_RENDERALLFORMATS => {
                        let promised = sink.promised.clone();
                        let mut failed = Vec::new();
                        for os_id in promised {
                            if !render(sink, os_id) {
                                failed.push(os_id);
                            }
                        }
                        if !failed.is_empty()
                            && let Ok(_open) = open(hwnd)
                        {
                            // SAFETY: clipboard open on this thread —
                            // undeliverable promised formats are cleared,
                            // not left to hang a paste.
                            let _ = unsafe { EmptyClipboard() };
                        }
                    }
                    WM_DESTROYCLIPBOARD => {
                        sink.we_own = false;
                        sink.promised.clear();
                        sink.asks = None;
                    }
                    _ => {}
                }
            }
        });
        // SAFETY: forwards this message unchanged to the default proc.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }))
    .unwrap_or(LRESULT(0))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// Real end-to-end roundtrip through the system clipboard — it
    /// replaces the user's clipboard, so it runs only on demand:
    /// `cargo test -p yoink-platform-windows -- --ignored`.
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn write_then_read_roundtrips() {
        let clip = WinClipboard::new().unwrap();
        let events = clip.events();
        let seq = clip
            .write(ClipboardWrite {
                formats: vec![(ClipboardFormat::Text, b"yoink-e2e".to_vec())],
            })
            .unwrap();
        assert!(seq > 0);
        // Another app's copy can bump the sequence before our update
        // is delivered, so drain for a bounded time and check the
        // event that actually carries our seq (if it survives).
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            match events.try_recv() {
                Ok(change) if change.seq == seq => assert!(change.ours),
                Ok(_) => continue,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        // While we own the clipboard a read offers nothing: the content
        // is the engine's own write, never a local copy.
        assert_eq!(clip.read(), Err(ClipboardError::Empty));
        // Another process pastes exactly what we wrote.
        assert_eq!(powershell("Get-Clipboard"), "yoink-e2e");
    }

    /// Runs a PowerShell snippet in an STA (WinForms clipboard needs it)
    /// and returns its trimmed stdout.
    fn powershell(script: &str) -> String {
        let out = std::process::Command::new("powershell")
            .args(["-NoProfile", "-STA", "-Command", script])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Every update our own write causes reads `ours` — including the
    /// sequence bumps `CloseClipboard`'s synthesised formats add (alpha
    /// build 18: they made each write look foreign and ping-pong).
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn own_write_updates_all_read_ours() {
        let clip = WinClipboard::new().unwrap();
        let events = clip.events();
        while events.try_recv().is_ok() {}
        clip.write(ClipboardWrite {
            formats: vec![(ClipboardFormat::Text, b"yoink-ours".to_vec())],
        })
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_millis(800);
        let mut seen = 0;
        while std::time::Instant::now() < deadline {
            match events.try_recv() {
                Ok(change) => {
                    seen += 1;
                    assert!(change.ours, "our write read as foreign: {change:?}");
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(seen > 0, "no update arrived for our write");
    }

    /// A screenshot-like image on the clipboard offers `Image` with its
    /// size, and `read_format` returns exactly that many bytes.
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn foreign_image_offers_and_reads() {
        let clip = WinClipboard::new().unwrap();
        powershell(
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing;              $b = New-Object System.Drawing.Bitmap 64,32;              [System.Windows.Forms.Clipboard]::SetImage($b)",
        );
        std::thread::sleep(Duration::from_millis(300));
        let offer = clip.read().unwrap();
        let size = offer
            .formats
            .iter()
            .find(|(f, _)| *f == ClipboardFormat::Image)
            .map(|(_, s)| *s)
            .expect("an Image format");
        let bytes = clip.read_format(ClipboardFormat::Image).unwrap();
        assert_eq!(bytes.len() as u64, size);
    }

    /// The paste side end to end: a deferred `Image` write renders for
    /// another process's paste from the bytes the ticket answers.
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn deferred_image_renders_for_another_process() {
        let clip = WinClipboard::new().unwrap();
        powershell(
            "Add-Type -AssemblyName System.Windows.Forms,System.Drawing;              $b = New-Object System.Drawing.Bitmap 64,32;              [System.Windows.Forms.Clipboard]::SetImage($b)",
        );
        std::thread::sleep(Duration::from_millis(300));
        let dib = clip.read_format(ClipboardFormat::Image).unwrap();
        let (ticket, _) = clip.write_deferred(vec![ClipboardFormat::Image]).unwrap();
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = answered.clone();
        let responder = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if let Some(ask) = ticket.next_timeout(Duration::from_millis(100)) {
                    assert_eq!(ask.format, ClipboardFormat::Image);
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ask.reply(Some(dib.clone()));
                }
            }
        });
        let width = powershell(
            "Add-Type -AssemblyName System.Windows.Forms;              $i = [System.Windows.Forms.Clipboard]::GetImage();              if ($i) { $i.Width } else { 'none' }",
        );
        assert_eq!(width, "64");
        assert!(answered.load(std::sync::atomic::Ordering::SeqCst) > 0);
        drop(clip);
        let _ = responder.join();
    }

    /// A 1x1 PNG — the payload only has to round-trip, not decode.
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    /// Places what Windows' screenshot tool (Win+Shift+S) leaves: the
    /// image as `PNG`, a `CF_BITMAP` nobody can render, the history and
    /// cloud allow-flags set — owned by no window of ours.
    fn place_snip_style(png: &[u8]) {
        let reg = |name: &str| -> u32 {
            let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
            // SAFETY: a NUL-terminated name.
            unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
        };
        // SAFETY: a null owner opens the clipboard for this thread only.
        unsafe { OpenClipboard(None) }.unwrap();
        // SAFETY: the clipboard is open on this thread.
        unsafe { EmptyClipboard() }.unwrap();
        set_bytes(reg(names::PNG), png).unwrap();
        set_bytes(reg(names::CAN_HISTORY), &1u32.to_le_bytes()).unwrap();
        set_bytes(reg(names::CAN_CLOUD), &1u32.to_le_bytes()).unwrap();
        // SAFETY: a delayed CF_BITMAP with no owner to render it.
        let _ = unsafe { SetClipboardData(2, None) };
        // SAFETY: pairs with the OpenClipboard above.
        unsafe { CloseClipboard() }.unwrap();
    }

    /// A snip-style clipboard offers `Png` — the unrenderable bitmap
    /// hides nothing — and even right after our own write it reads as a
    /// foreign copy (alpha build 20: screenshots never left the PC).
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn snip_style_png_is_offered_after_own_write() {
        let clip = WinClipboard::new().unwrap();
        let events = clip.events();
        clip.write(ClipboardWrite {
            formats: vec![(ClipboardFormat::Text, b"from the peer".to_vec())],
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        while events.try_recv().is_ok() {}
        place_snip_style(PNG_1X1);
        std::thread::sleep(Duration::from_millis(300));
        let mut foreign = false;
        while let Ok(change) = events.try_recv() {
            foreign |= !change.ours;
        }
        assert!(foreign, "the snip's update read as our own");
        let offer = clip.read().unwrap();
        assert!(!offer.excluded);
        assert!(
            offer
                .formats
                .contains(&(ClipboardFormat::Png, PNG_1X1.len() as u64))
        );
        assert_eq!(clip.read_format(ClipboardFormat::Png).unwrap(), PNG_1X1);
    }

    /// The paste side for `Png`: a deferred `PNG` renders for another
    /// process's paste from the bytes the ticket answers.
    #[test]
    #[ignore = "touches the real system clipboard"]
    fn deferred_png_renders_for_another_process() {
        let clip = WinClipboard::new().unwrap();
        let (ticket, _) = clip.write_deferred(vec![ClipboardFormat::Png]).unwrap();
        let responder = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if let Some(ask) = ticket.next_timeout(Duration::from_millis(100)) {
                    ask.reply(Some(PNG_1X1.to_vec()));
                }
            }
        });
        let len = powershell(
            "Add-Type -AssemblyName System.Windows.Forms;              $s = [System.Windows.Forms.Clipboard]::GetDataObject().GetData('PNG');              if ($s) { $s.Length } else { 'none' }",
        );
        assert_eq!(len, PNG_1X1.len().to_string());
        drop(clip);
        let _ = responder.join();
    }
}
