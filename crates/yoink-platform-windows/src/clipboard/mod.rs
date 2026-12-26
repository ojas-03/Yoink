//! The system clipboard (phase-4 P4-T1, ADR 0015): one
//! `yoink-clipboard` thread owns a hidden window that listens for
//! `WM_CLIPBOARDUPDATE` and makes every clipboard call, because Windows
//! ties clipboard ownership to a window.
//!
//! That thread never waits. While another app holds the clipboard open
//! the next command is retried from a timer, and slow work — encoding a
//! screenshot, reading the copied files — runs on the calling thread.
//! Callback discipline matches the other utility windows:
//! `catch_unwind` around the wndproc (I5) and non-blocking event sends
//! only (I4).

mod files;
mod formats;
mod picture;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CLIPBRD_E_CANT_OPEN, ERROR_TIMEOUT, GetLastError, GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND,
    LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, EnumClipboardFormats,
    GetClipboardData, GetClipboardFormatNameW, GetClipboardOwner, GetClipboardSequenceNumber,
    OpenClipboard, RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{OleInitialize, OleSetClipboard, OleUninitialize};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowThreadProcessId, KillTimer, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW,
    PostThreadMessageW, RegisterClassW, SetTimer, TranslateMessage, UnregisterClassW, WINDOW_STYLE,
    WM_APP, WM_CLIPBOARDUPDATE, WM_CLOSE, WM_QUIT, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW,
};
use windows::core::{PCWSTR, w};

use yoink_platform::{
    Clipboard, ClipboardChange, ClipboardContent, ClipboardError, ClipboardFiles, ClipboardFormat,
    ClipboardSnapshot, ClipboardWrite, ClipboardWritten, KeptClipboard, VirtualFiles,
    decode_image_files,
};

use crate::files::data_object;
use crate::user_rights::WinUserRights;
use files::FileCache;
use formats::{
    CF_DIB, CF_HDROP, CF_UNICODETEXT, FormatIds, excluded, fit, is_block, logical_for_os, names,
    payload_to_text, text_to_payload,
};
use picture::{MAX_FILE_BITMAP_PIXELS, MAX_PICTURE_PIXELS, dib_to_png, image_to_dib, is_png};

/// Window class of the listener window.
const CLASS: PCWSTR = w!("Yoink.Clipboard");
/// Posted when a command was queued.
const WM_COMMAND: u32 = WM_APP;
/// Retries the front command while another app holds the clipboard.
const RETRY_TIMER: usize = 1;
/// How often that is.
const RETRY_MS: u32 = 15;
/// How long a command is retried before it fails as busy.
const OPEN_DEADLINE: Duration = Duration::from_secs(4);
/// Bound on a call's round trip to the clipboard thread; above
/// [`OPEN_DEADLINE`], so the thread's own verdict normally arrives.
const CALL_TIMEOUT: Duration = Duration::from_secs(6);
/// Bound on thread setup and on the teardown wait in `Drop`.
const THREAD_TIMEOUT: Duration = Duration::from_secs(5);
/// Changes buffered for the engine; past this they drop rather than
/// block the window proc (a burst of copies just loses its middle).
const EVENT_QUEUE: usize = 64;
/// Largest format copied out of the clipboard before it is made smaller:
/// room for the raw bitmap of an 8K screen.
const MAX_RAW_BYTES: u64 = 256 * 1024 * 1024;
/// How long an app may take to produce the formats it promised before
/// its copy is kept without the rest.
const KEEP_TIME: Duration = Duration::from_millis(1_500);
/// `Preferred DropEffect` for received files: always a copy.
const DROPEFFECT_COPY: u32 = 1;

/// What the clipboard thread answers a call with.
type Reply<T> = Sender<Result<T, ClipboardError>>;

/// `(OS format id, bytes)` pairs.
type Payloads = Arc<Vec<(u32, Vec<u8>)>>;

/// A call routed to the clipboard thread.
enum Cmd {
    /// Copy out every format Yoink carries, unconverted, with the
    /// sequence number they stand for. A single format over the byte
    /// limit is refused; `fit` judges the whole.
    Read(u64, Reply<(u64, Vec<Raw>)>),
    /// Replace the content with these OS payloads while the clipboard is
    /// still ours or at this sequence number. With the flag set, hand
    /// back what was there.
    Write(Content, u64, bool, Reply<ClipboardWritten>),
}

/// What a write puts on the clipboard.
enum Content {
    /// These payloads. With the flag set they name files that are removed
    /// when Yoink ends.
    Here(Payloads, bool),
    /// Files that are elsewhere, and payloads beside them. Only OLE can
    /// offer those.
    Away(Arc<dyn VirtualFiles>, Payloads),
}

/// One format as found on the clipboard.
enum Raw {
    /// A payload in the form Windows stores it.
    Bytes(ClipboardFormat, Vec<u8>),
    /// Copied files and folders.
    Files(Vec<PathBuf>),
}

/// The clipboard thread's state; only that thread touches it.
struct Sink {
    /// Change events for the engine.
    tx: async_channel::Sender<ClipboardChange>,
    /// New commands, announced by `WM_COMMAND`.
    commands: Receiver<Cmd>,
    /// Commands waiting for the clipboard, each with its deadline.
    queue: VecDeque<(Cmd, Instant)>,
    /// Resolved registered-format ids.
    ids: FormatIds,
    /// The sequence number our latest write settled at.
    last_write_seq: u64,
    /// Our latest write named files that are removed when Yoink ends.
    holds_files: bool,
    /// Our latest write went through OLE.
    away: bool,
    /// The listener window, which owns what we write.
    hwnd: HWND,
}

/// The Win32 [`Clipboard`]: watches and edits the system clipboard
/// from its own window thread (phase-4 P4-T1). Dropping it stops the
/// thread and removes the received files; the event channel closes once
/// the thread exits.
#[derive(Debug)]
pub struct WinClipboard {
    /// The single event queue every `events()` call clones.
    changes: async_channel::Receiver<ClipboardChange>,
    /// The command queue, announced with `WM_COMMAND`.
    commands: Sender<Cmd>,
    /// The listener window as an integer: `HWND` is not `Send`.
    hwnd: isize,
    /// The clipboard thread's Win32 id for `WM_QUIT`.
    tid: u32,
    /// Disconnects when the thread exits.
    exited: Receiver<Result<Started, u32>>,
    handle: Option<JoinHandle<()>>,
    /// The registered formats' ids.
    ids: FormatIds,
    /// Received files, while they may be pasted.
    cache: FileCache,
    /// For the files that other programs name.
    rights: WinUserRights,
}

/// What the clipboard thread reports once it runs.
struct Started {
    tid: u32,
    hwnd: isize,
    ids: FormatIds,
}

impl std::fmt::Debug for Cmd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Read(..) => "Read",
            Self::Write(..) => "Write",
        })
    }
}

impl WinClipboard {
    /// Starts the clipboard thread. Received files are kept under
    /// `cache_dir`, which is emptied now and removed on drop (I10).
    /// `Err` carries `GetLastError` from the failed setup step
    /// (`ERROR_TIMEOUT` for a thread that never reported); nothing stays
    /// registered.
    pub fn new(cache_dir: PathBuf) -> Result<Self, ClipboardError> {
        let (tx, changes) = async_channel::bounded(EVENT_QUEUE);
        let (commands, inbox) = mpsc::channel();
        let (ready, exited) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("yoink-clipboard".to_string())
            .spawn(move || run(ready, tx, inbox))
            .map_err(|e| {
                ClipboardError::Os(e.raw_os_error().map_or(ERROR_TIMEOUT.0, |c| c as u32))
            })?;
        let started = exited
            .recv_timeout(THREAD_TIMEOUT)
            .unwrap_or(Err(ERROR_TIMEOUT.0))
            .map_err(ClipboardError::Os)?;
        Ok(Self {
            changes,
            commands,
            hwnd: started.hwnd,
            tid: started.tid,
            exited,
            handle: Some(handle),
            ids: started.ids,
            cache: FileCache::new(cache_dir),
            rights: WinUserRights::new(),
        })
    }

    /// Sends a command to the clipboard thread and waits for its reply.
    fn call<T>(&self, build: impl FnOnce(Reply<T>) -> Cmd) -> Result<T, ClipboardError> {
        let (tx, rx) = mpsc::channel();
        if self.commands.send(build(tx)).is_err() {
            return Err(ClipboardError::Closed);
        }
        // SAFETY: `hwnd` is our thread's window; if it is gone the post
        // fails harmlessly and the recv below ends the call.
        let _ =
            unsafe { PostMessageW(Some(HWND(self.hwnd as _)), WM_COMMAND, WPARAM(0), LPARAM(0)) };
        rx.recv_timeout(CALL_TIMEOUT).unwrap_or_else(|e| {
            Err(match e {
                mpsc::RecvTimeoutError::Disconnected => ClipboardError::Closed,
                mpsc::RecvTimeoutError::Timeout => ClipboardError::Busy,
            })
        })
    }

    /// The OS payloads one received format becomes, most useful first.
    /// Empty when a peer's payload makes no sense.
    fn os_payloads(&self, format: ClipboardFormat, bytes: Vec<u8>) -> Vec<(u32, Vec<u8>)> {
        match format {
            ClipboardFormat::Text => text_to_payload(&bytes)
                .map(|text| (CF_UNICODETEXT, text))
                .into_iter()
                .collect(),
            ClipboardFormat::Html => vec![(self.ids.html, bytes)],
            ClipboardFormat::Rtf => vec![(self.ids.rtf, bytes)],
            ClipboardFormat::Png => {
                let dib = image_to_dib(&bytes, MAX_PICTURE_PIXELS).map(|dib| (CF_DIB, dib));
                [(self.ids.png, bytes)].into_iter().chain(dib).collect()
            }
            // From an older build, or a bitmap its sender could not
            // encode.
            ClipboardFormat::Image => match dib_to_png(&bytes) {
                Some(png) => self.os_payloads(ClipboardFormat::Png, png),
                None => vec![(CF_DIB, bytes)],
            },
            ClipboardFormat::ImageFiles => self.received_files(&bytes),
        }
    }

    /// The OS payloads of all `formats`.
    fn all_payloads(&self, formats: Vec<(ClipboardFormat, Vec<u8>)>) -> Vec<(u32, Vec<u8>)> {
        let formats = formats.into_iter();
        let payloads = formats.flat_map(|(format, bytes)| self.os_payloads(format, bytes));
        payloads.collect()
    }

    /// Image files received from an older build.
    fn received_files(&self, bytes: &[u8]) -> Vec<(u32, Vec<u8>)> {
        let Some(images) = decode_image_files(bytes) else {
            tracing::warn!("received image files are malformed; dropped");
            return Vec::new();
        };
        match self.cache.store(&images) {
            Ok(paths) => self.files_here(&paths),
            Err(e) => {
                tracing::warn!(error = %e, "received image files could not be stored");
                Vec::new()
            }
        }
    }

    /// Files on this PC as Explorer would have copied them. One that is a
    /// picture also comes as such, for apps like Paint that do not paste
    /// files; browsers still see a single item.
    fn files_here(&self, paths: &[PathBuf]) -> Vec<(u32, Vec<u8>)> {
        let mut out = vec![
            (CF_HDROP, files::drop_list(paths)),
            (self.ids.drop_effect, DROPEFFECT_COPY.to_le_bytes().into()),
        ];
        if let [path] = paths
            && let Some(bytes) = files::read_picture(&self.rights, path)
            && let Some(dib) = image_to_dib(&bytes, MAX_FILE_BITMAP_PIXELS)
        {
            if is_png(&bytes) {
                out.push((self.ids.png, bytes));
            }
            out.push((CF_DIB, dib));
        }
        out
    }
}

impl Clipboard for WinClipboard {
    fn events(&self) -> async_channel::Receiver<ClipboardChange> {
        self.changes.clone()
    }

    fn read(&self, max_bytes: u64) -> Result<ClipboardSnapshot, ClipboardError> {
        let (seq, raw) = self.call(|reply| Cmd::Read(max_bytes, reply))?;
        // The receiver makes the picture from the file itself, so a
        // bitmap beside a file it can decode would only travel twice.
        let file_is_picture = raw.iter().any(|raw| match raw {
            Raw::Files(paths) => {
                files::all_images(paths)
                    && paths.iter().all(|path| {
                        let ext = path.extension().unwrap_or_default().to_ascii_lowercase();
                        !["heic", "heif", "avif"].iter().any(|e| ext == *e)
                    })
            }
            Raw::Bytes(..) => false,
        });
        let (mut formats, mut files) = (Vec::new(), Vec::new());
        for raw in raw {
            formats.push(match raw {
                Raw::Files(paths) => {
                    files = paths;
                    continue;
                }
                Raw::Bytes(format, _) if format.is_picture() && file_is_picture => continue,
                Raw::Bytes(ClipboardFormat::Image, dib) => match dib_to_png(&dib) {
                    Some(png) => (ClipboardFormat::Png, png),
                    None => (ClipboardFormat::Image, dib),
                },
                Raw::Bytes(ClipboardFormat::Text, bytes) => match payload_to_text(&bytes) {
                    Some(text) => (ClipboardFormat::Text, text.into_bytes()),
                    None => continue,
                },
                Raw::Bytes(format, bytes) => (format, bytes),
            });
        }
        if formats.is_empty() && files.is_empty() {
            return Err(ClipboardError::Empty);
        }
        fit(&mut formats, max_bytes).map_err(ClipboardError::TooLarge)?;
        Ok(ClipboardSnapshot {
            seq,
            formats,
            files,
        })
    }

    fn seq(&self) -> u64 {
        sequence_number()
    }

    fn write(&self, write: ClipboardWrite) -> Result<ClipboardWritten, ClipboardError> {
        let (mut away, mut fetched) = (None, false);
        let mut payloads: Vec<(u32, Vec<u8>)> = match write.content {
            ClipboardContent::Formats(formats) => {
                let wanted = !formats.is_empty();
                let is_files = |(format, _): &(_, _)| *format == ClipboardFormat::ImageFiles;
                fetched = formats.iter().any(is_files);
                let payloads = self.all_payloads(formats);
                if wanted && payloads.is_empty() {
                    return Err(ClipboardError::Empty);
                }
                payloads
            }
            ClipboardContent::Files(
                ref files @ (ClipboardFiles::Here(ref paths) | ClipboardFiles::Fetched(ref paths)),
                formats,
            ) => {
                fetched = matches!(files, ClipboardFiles::Fetched(_));
                let mut payloads = self.files_here(paths);
                payloads.extend(self.all_payloads(formats));
                payloads
            }
            ClipboardContent::Files(ClipboardFiles::Away(files), formats) => {
                away = Some(files);
                let mut payloads = self.all_payloads(formats);
                payloads.push((self.ids.drop_effect, DROPEFFECT_COPY.to_le_bytes().into()));
                payloads
            }
            ClipboardContent::Kept(kept) => Arc::unwrap_or_clone(kept.0),
        };
        if write.discreet && !(payloads.is_empty() && away.is_none()) {
            let flags = [
                self.ids.exclude_monitor,
                self.ids.can_history,
                self.ids.can_cloud,
            ];
            payloads.retain(|(id, _)| !flags.contains(id));
            payloads.extend(flags.map(|id| (id, 0u32.to_le_bytes().into())));
        }
        let payloads = Arc::new(payloads);
        let content = match away {
            Some(files) => Content::Away(files, payloads),
            None => Content::Here(payloads, fetched),
        };
        self.call(|reply| Cmd::Write(content, write.over, write.keep, reply))
    }
}

impl Drop for WinClipboard {
    fn drop(&mut self) {
        // SAFETY: `tid` names our thread, kept unique by the open
        // `handle`; a gone queue fails harmlessly.
        let _ = unsafe { PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
        let exited = matches!(
            self.exited.recv_timeout(THREAD_TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        if exited && let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        // The thread took our files off the clipboard before it ended.
        self.cache.clear();
    }
}

/// Thread body: window, listener, pump, teardown. `ready` is held to
/// the end so its disconnect marks the exit.
fn run(
    ready: Sender<Result<Started, u32>>,
    tx: async_channel::Sender<ClipboardChange>,
    commands: Receiver<Cmd>,
) {
    let mut msg = MSG::default();
    // SAFETY: `msg` is live; the peek forces this thread's message
    // queue into existence before the tid goes out.
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    // For offering files that are elsewhere; everything else works without.
    // SAFETY: this thread is ours and pumps messages until it ends.
    let ole = unsafe { OleInitialize(None) }.is_ok();
    if !ole {
        tracing::warn!("OLE is not available; files from other PCs cannot be pasted");
    }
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
            queue: VecDeque::new(),
            ids,
            last_write_seq: 0,
            holds_files: false,
            away: false,
            hwnd,
        });
    });
    let _ = ready.send(Ok(Started {
        // SAFETY: `GetCurrentThreadId` has no preconditions.
        tid: unsafe { GetCurrentThreadId() },
        hwnd: hwnd.0 as isize,
        ids,
    }));

    // SAFETY: `msg` is a live, writable MSG; `None` retrieves every
    // message of this thread. 0 is WM_QUIT, -1 an error.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        // SAFETY: `msg` was just filled in.
        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    // Closes the engine's channel, and answers queued commands with
    // "closed", once this scope ends.
    let sink = SINK.with(|cell| cell.borrow_mut().take());
    if let Some(sink) = sink
        && ours()
    {
        if sink.holds_files {
            retract_files(hwnd, &ids);
        } else if sink.away {
            // SAFETY: OLE runs on this thread. Nobody could fetch these
            // files any more.
            let _ = unsafe { OleSetClipboard(None) };
        }
    }
    if ole {
        // SAFETY: pairs with the successful call at the start.
        unsafe { OleUninitialize() };
    }
    // SAFETY: `hwnd` was registered on this thread.
    let _ = unsafe { RemoveClipboardFormatListener(hwnd) };
    destroy_window(hinst, hwnd);
}

/// Our files are about to be deleted: takes them off the clipboard, so
/// no paste points at nothing, and leaves the picture that came along.
fn retract_files(hwnd: HWND, ids: &FormatIds) {
    let give_up = Instant::now() + Duration::from_millis(500);
    let _open = loop {
        match Open::new(hwnd) {
            Some(open) => break open,
            None if Instant::now() >= give_up => return,
            None => thread::sleep(Duration::from_millis(u64::from(RETRY_MS))),
        }
    };
    let kept: Vec<(u32, Vec<u8>)> = [ids.png, CF_DIB]
        .into_iter()
        .filter_map(|id| read_handle(id).map(|bytes| (id, bytes)))
        .collect();
    // SAFETY: the clipboard is open on this thread and ours.
    if unsafe { EmptyClipboard() }.is_ok() {
        for (id, bytes) in kept {
            let _ = set_bytes(id, &bytes);
        }
    }
}

thread_local! {
    /// The clipboard thread's [`Sink`]; the window proc runs on the
    /// thread that created the window, so no other thread touches it.
    static SINK: std::cell::RefCell<Option<Sink>> = const { std::cell::RefCell::new(None) };
}

/// The open-clipboard guard: `CloseClipboard` on drop. Every clipboard
/// access on the thread goes through it — the lock never escapes.
struct Open;

impl Open {
    /// Opens the clipboard for `hwnd`; `None` while another app has it.
    fn new(hwnd: HWND) -> Option<Self> {
        // SAFETY: `hwnd` is this thread's window; the guard closes the
        // clipboard on drop.
        unsafe { OpenClipboard(Some(hwnd)) }.ok().map(|()| Self)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: pairs with the `OpenClipboard` in `new` on this thread.
        let _ = unsafe { CloseClipboard() };
    }
}

impl Sink {
    /// Runs every waiting command in order. While another app has the
    /// clipboard open the front one waits for the retry timer, and past
    /// its deadline fails as busy.
    fn drain(&mut self) {
        let deadline = Instant::now() + OPEN_DEADLINE;
        while let Ok(cmd) = self.commands.try_recv() {
            self.queue.push_back((cmd, deadline));
        }
        while let Some((cmd, deadline)) = self.queue.pop_front() {
            match Open::new(self.hwnd) {
                Some(open) => self.execute(cmd, open),
                None if Instant::now() >= deadline => cmd.fail(ClipboardError::Busy),
                None => {
                    self.queue.push_front((cmd, deadline));
                    // SAFETY: our own live window; a repeated id
                    // restarts the timer.
                    unsafe { SetTimer(Some(self.hwnd), RETRY_TIMER, RETRY_MS, None) };
                    return;
                }
            }
        }
        // SAFETY: as above; stopping a timer that is not set fails
        // harmlessly.
        let _ = unsafe { KillTimer(Some(self.hwnd), RETRY_TIMER) };
    }

    /// Runs one command with the clipboard open, and answers it once the
    /// clipboard is closed again.
    fn execute(&mut self, cmd: Cmd, open: Open) {
        match cmd {
            Cmd::Read(max_bytes, reply) => {
                let raw = if ours() {
                    Err(ClipboardError::Ours)
                } else {
                    // Taken while the clipboard is still open, so it
                    // covers what reading made the owner render, and no
                    // copy made after it.
                    read_raw(max_bytes, &self.ids).map(|raw| (sequence_number(), raw))
                };
                drop(open);
                let _ = reply.send(raw);
            }
            Cmd::Write(_, over, _, reply) if !ours() && sequence_number() != over => {
                drop(open);
                let _ = reply.send(Err(ClipboardError::Superseded));
            }
            Cmd::Write(content, _, keep, reply) => {
                let kept = if keep { keep_all(&self.ids) } else { None };
                let done = match content {
                    Content::Here(payloads, fetched) => {
                        let done = empty().and_then(|()| {
                            if payloads.is_empty() {
                                Ok(())
                            } else {
                                write_all(&payloads)
                            }
                        });
                        self.holds_files = fetched;
                        self.away = false;
                        drop(open);
                        done
                    }
                    Content::Away(files, payloads) => {
                        // OLE opens the clipboard itself. Should another app
                        // be quicker, the caller tries again.
                        drop(open);
                        let object = data_object(files, payloads);
                        // SAFETY: OLE runs on this thread, which pumps
                        // messages for as long as the object is offered.
                        let done = unsafe { OleSetClipboard(&object) };
                        if done.is_ok() {
                            self.holds_files = false;
                            self.away = true;
                        }
                        done.map_err(|e| match e.code() {
                            CLIPBRD_E_CANT_OPEN => ClipboardError::Busy,
                            code => ClipboardError::Os(code.0 as u32),
                        })
                    }
                };
                self.settle();
                let seq = self.last_write_seq;
                let _ = reply.send(done.map(|()| ClipboardWritten { seq, kept }));
            }
        }
    }

    /// Records the sequence number the clipboard settled at after a write
    /// of ours. Read only once it is closed: `CloseClipboard`
    /// adds the synthesised text formats and each bumps the number, so
    /// one taken while open never matches the update that follows, and
    /// our own write would read as the user's copy (alpha build 18: 441
    /// offers bounced between two PCs in five seconds).
    fn settle(&mut self) {
        self.last_write_seq = sequence_number();
    }
}

impl Cmd {
    /// Answers the command without running it.
    fn fail(self, error: ClipboardError) {
        match self {
            Self::Read(_, reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Write(_, _, _, reply) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

/// Whether the open clipboard's content is marked not to be shared.
fn private(present: &[u32], ids: &FormatIds) -> bool {
    let flag = |id: u32| {
        present.contains(&id).then(|| read_handle(id)).flatten()?[..]
            .first_chunk::<4>()
            .map(|dword| u32::from_le_bytes(*dword))
    };
    excluded(
        present.contains(&ids.exclude_monitor),
        flag(ids.can_history),
        flag(ids.can_cloud),
    )
}

/// Everything on the open clipboard that can be put back later. `None`
/// for private content, which is not ours to hold on to. Apps that only
/// promised their formats produce them now; past [`KEEP_TIME`] or
/// [`MAX_RAW_BYTES`] the rest is left out, and the best formats are first.
fn keep_all(ids: &FormatIds) -> Option<KeptClipboard> {
    let present = present_formats();
    if private(&present, ids) {
        return None;
    }
    let give_up = Instant::now() + KEEP_TIME;
    let mut left = MAX_RAW_BYTES;
    let mut kept = Vec::new();
    for id in present {
        if !is_block(id) || ids.ole.contains(&id) || Instant::now() >= give_up {
            continue;
        }
        if let Some(size) = handle_size(id)
            && size <= left
            && let Some(bytes) = read_handle(id)
        {
            left -= size;
            kept.push((id, bytes));
        }
    }
    Some(KeptClipboard(Arc::new(kept)))
}

/// Copies out what Yoink carries, in the order the copying app placed
/// it. The clipboard must be open on this thread.
fn read_raw(max_bytes: u64, ids: &FormatIds) -> Result<Vec<Raw>, ClipboardError> {
    let present = present_formats();
    if private(&present, ids) {
        return Err(ClipboardError::Private);
    }
    let mut out: Vec<Raw> = Vec::new();
    let has = |out: &[Raw], format: ClipboardFormat| {
        out.iter()
            .any(|raw| matches!(raw, Raw::Bytes(f, _) if *f == format))
    };
    // An app's own PNG is the same picture as its bitmap, already small.
    let png = present.contains(&ids.png) && handle_size(ids.png).is_some();
    for id in present.iter().copied() {
        match logical_for_os(id, ids) {
            None => {}
            Some(ClipboardFormat::ImageFiles) => {
                let paths = dropped_files(id);
                if !paths.is_empty() {
                    out.push(Raw::Files(paths));
                }
            }
            Some(ClipboardFormat::Image) if png => {}
            Some(format) if has(&out, format) => {}
            Some(format) => {
                // What the limit applies to is made from these.
                let limit = match format {
                    ClipboardFormat::Image | ClipboardFormat::Html | ClipboardFormat::Rtf => {
                        MAX_RAW_BYTES
                    }
                    _ => max_bytes,
                };
                match handle_size(id) {
                    Some(size) if size > limit => return Err(ClipboardError::TooLarge(size)),
                    Some(_) => out.extend(read_handle(id).map(|bytes| Raw::Bytes(format, bytes))),
                    None => {}
                }
            }
        }
    }
    if out.is_empty() {
        // Metadata only (I6): which formats were there, never content.
        let names: Vec<String> = present.iter().map(|id| format_name(*id)).collect();
        tracing::info!(formats = ?names, "clipboard holds nothing Yoink carries");
        return Err(ClipboardError::Empty);
    }
    Ok(out)
}

/// Every format on the open clipboard, in the order it was placed.
fn present_formats() -> Vec<u32> {
    // SAFETY: the clipboard is open on this thread; enumeration only.
    let next = |id: u32| match unsafe { EnumClipboardFormats(id) } {
        0 => None,
        id => Some(id),
    };
    std::iter::successors(next(0), |id| next(*id))
        .take(64)
        .collect()
}

/// A format's registered name, or its number for the standard ones.
fn format_name(id: u32) -> String {
    let mut name = [0u16; 64];
    // SAFETY: `name` is a live, writable buffer of the given length.
    match unsafe { GetClipboardFormatNameW(id, &mut name) } {
        1.. => String::from_utf16_lossy(&name)
            .trim_end_matches('\0')
            .into(),
        _ => format!("#{id}"),
    }
}

/// The paths a `CF_HDROP` on the open clipboard names.
fn dropped_files(id: u32) -> Vec<PathBuf> {
    // SAFETY: the clipboard is open on this thread; the handle is
    // borrowed until it closes.
    let Ok(handle) = (unsafe { GetClipboardData(id) }) else {
        return Vec::new();
    };
    let drop = HDROP(handle.0);
    // SAFETY: `drop` is a valid file list; index -1 asks for the count.
    let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
    (0..count)
        .map(|index| {
            // SAFETY: a valid index; no buffer asks for the length.
            let len = unsafe { DragQueryFileW(drop, index, None) } as usize;
            let mut path = vec![0u16; len + 1];
            // SAFETY: `path` has room for the name and its terminator.
            unsafe { DragQueryFileW(drop, index, Some(&mut path)) };
            PathBuf::from(
                <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&path[..len]),
            )
        })
        .collect()
}

/// The clipboard's sequence number, which grows with every change.
fn sequence_number() -> u64 {
    // SAFETY: read-only, no preconditions.
    u64::from(unsafe { GetClipboardSequenceNumber() })
}

/// Whether a window of this thread owns the clipboard right now — the
/// ground truth for "this content is our own write": whoever empties the
/// clipboard owns it, and a copy always empties it first. The window is the
/// listener, or the one OLE keeps here for what it offers.
fn ours() -> bool {
    // SAFETY: no preconditions; without an owner the thread is 0.
    unsafe {
        let owner = GetClipboardOwner().unwrap_or_default();
        GetWindowThreadProcessId(owner, None) == GetCurrentThreadId()
    }
}

/// Empties the open clipboard, which makes our window its owner.
fn empty() -> Result<(), ClipboardError> {
    // SAFETY: the clipboard is open on this thread.
    unsafe { EmptyClipboard() }.map_err(|e| ClipboardError::Os(e.code().0 as u32))
}

/// Places every payload on the open, emptied clipboard. One that Windows
/// refuses loses only that format; the call fails when none lands.
fn write_all(payloads: &[(u32, Vec<u8>)]) -> Result<(), ClipboardError> {
    let mut landed = Err(ClipboardError::Empty);
    for (id, bytes) in payloads {
        match set_bytes(*id, bytes) {
            Ok(()) => landed = Ok(()),
            Err(e) => {
                tracing::warn!(format = %format_name(*id), bytes = bytes.len(), error = %e, "a clipboard format was refused");
                landed = landed.or(Err(e));
            }
        }
    }
    landed
}

/// Allocates a clipboard-owned block holding `bytes` and hands it to
/// `SetClipboardData`; ownership moves to the clipboard on success.
fn set_bytes(format: u32, bytes: &[u8]) -> Result<(), ClipboardError> {
    let os = |e: windows::core::Error| ClipboardError::Os(e.code().0 as u32);
    // SAFETY: allocates a moveable block, as the clipboard requires.
    let block = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }.map_err(os)?;
    // SAFETY: `block` is a fresh block of `bytes.len()` bytes; the
    // pointer is used only while it is locked.
    let filled = unsafe {
        let ptr = GlobalLock(block);
        if ptr.is_null() {
            Err(ClipboardError::Os(last_error()))
        } else {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(block);
            Ok(())
        }
    };
    // SAFETY: the clipboard is open on this thread and ours.
    let placed = filled.and_then(|()| {
        unsafe { SetClipboardData(format, Some(HANDLE(block.0))) }
            .map(|_| ())
            .map_err(os)
    });
    if placed.is_err() {
        // SAFETY: the clipboard did not take the block, so it is still
        // ours to free, once.
        let _ = unsafe { GlobalFree(Some(block)) };
    }
    placed
}

/// The byte size of a format's block; `None` when its data cannot be
/// produced.
fn handle_size(format: u32) -> Option<u64> {
    // SAFETY: the clipboard is open on this thread; the handle is
    // borrowed and only measured.
    let size = unsafe { GlobalSize(HGLOBAL(GetClipboardData(format).ok()?.0)) };
    (size > 0).then_some(size as u64)
}

/// A copy of a format's block; `None` when its data cannot be produced.
fn read_handle(format: u32) -> Option<Vec<u8>> {
    // SAFETY: the clipboard is open on this thread; the handle is
    // borrowed (not freed) and valid until it closes.
    let block = HGLOBAL(unsafe { GetClipboardData(format) }.ok()?.0);
    // SAFETY: `block` is a clipboard-owned block; the pointer covers
    // `GlobalSize` bytes and is used only while it is locked.
    unsafe {
        let ptr = GlobalLock(block);
        if ptr.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), GlobalSize(block)).to_vec();
        let _ = GlobalUnlock(block);
        (!bytes.is_empty()).then_some(bytes)
    }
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
        rtf: reg(names::RTF),
        png: reg(names::PNG),
        drop_effect: reg(names::DROP_EFFECT),
        exclude_monitor: reg(names::EXCLUDE_MONITOR),
        can_history: reg(names::CAN_HISTORY),
        can_cloud: reg(names::CAN_CLOUD),
        ole: names::OLE.map(reg),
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
        // A message Windows sends while a command runs (our own window
        // losing the clipboard to our own write) finds the sink taken;
        // none of those matter here.
        SINK.with(|cell| {
            if let Ok(mut sink) = cell.try_borrow_mut()
                && let Some(sink) = sink.as_mut()
            {
                match msg {
                    WM_COMMAND => sink.drain(),
                    WM_TIMER if wparam.0 == RETRY_TIMER => sink.drain(),
                    WM_CLIPBOARDUPDATE => {
                        let seq = sequence_number();
                        let _ = sink.tx.try_send(ClipboardChange {
                            seq,
                            ours: ours() || seq == sink.last_write_seq,
                        });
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
