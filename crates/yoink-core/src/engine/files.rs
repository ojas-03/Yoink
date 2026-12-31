//! Files on people's clipboards (phase-5 plan P5-T5, ADR 0018).
//!
//! An offer only says that there are files. The PC that gets it asks for the
//! list at once and puts the files on its clipboard; their contents move
//! when they are pasted, straight to where they are pasted. A small copy is
//! also fetched right away, because many programs only take files that are
//! on disk.
//!
//! What is offered is what was found when the copy was first offered, by its
//! unguessable id and to nobody else (I7), until something newer is copied.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use yoink_net::{TransferReceiver, TransferSender};
use yoink_platform::{
    ClipboardFiles, FindFilesError, FoundFiles, StayOn, VirtualFile, VirtualFiles, VirtualRead,
    VirtualReadError, date_of, find_files, mark_zone,
};
use yoink_proto::{
    Capabilities, DeviceId, FILE_BLOCK_BYTES, FileEntry, MAX_FILE_ENTRIES, Manifest,
    TransferMessage,
};

use super::Engine;
use super::clipboard::Clip;
use super::net::NetEvent;
use crate::contract::{RoomState, ShareDirection, ShareKind, TransferInfo, TransferState};
use crate::files::{
    FileReadError, LaneTask, OfferedFiles, RemoteFile, RemoteFiles, Transfer, TransferEnd, fetch,
    fetch_list, serve,
};

/// The largest copy that is fetched before anyone pastes it, in bytes and in
/// files.
const SMALL_BYTES: u64 = 64 << 20;
const SMALL_FILES: usize = 1_000;
/// Fetched copies kept on disk that nobody has on a clipboard any more. A
/// program may still be reading them.
const KEPT_COPIES: usize = 3;
/// The longest path most programs can open.
const LONGEST_PATH: usize = 259;
/// A paste that has read nothing for this long has been given up.
const IDLE_MS: u64 = 30_000;
/// How long a transfer whose connection broke waits for it to come back.
const RESUME_MS: u64 = 30_000;
/// How long a PC may be out of the room before its copies are given up. More
/// than a transfer waits, because the two may notice the loss at different
/// times. A member that is alone for a moment even makes a room of its own.
const AWAY_MS: u64 = 45_000;
/// How soon whoever reads takes such a transfer up again, at the latest.
const TAKEN_UP_MS: u64 = 3_000;
/// How long programs that paste may take to notice that Yoink quits.
const LAST_WORD: Duration = Duration::from_secs(1);
/// How long a transfer is still shown after its end.
const SHOWN_AFTER_MS: u64 = 5_000;
/// The span the speed is measured over.
const SPEED_SPAN_MS: u64 = 3_000;

/// The files of a copy.
pub(super) struct ClipFiles {
    state: Mutex<FilesState>,
    /// Ends the work on a copy that nobody has any more.
    stop: Arc<AtomicBool>,
}

struct FilesState {
    /// As the clipboard here shows them.
    shown: ClipboardFiles,
    /// What other PCs get of them, once that is known.
    offered: Option<Arc<OfferedFiles>>,
}

impl Drop for ClipFiles {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl ClipFiles {
    /// Files copied on this PC.
    pub(super) fn here(paths: Vec<PathBuf>) -> Self {
        Self::new(ClipboardFiles::Here(paths), None)
    }

    /// Files on another PC: read through `files` here, and through `relay`
    /// for a third one.
    fn away(files: Arc<RemoteFiles>, relay: Arc<RemoteFiles>) -> Self {
        let shown = ClipboardFiles::Away(Arc::new(Pasted(files)));
        Self::new(shown, Some(Arc::new(OfferedFiles::relay(relay))))
    }

    fn new(shown: ClipboardFiles, offered: Option<Arc<OfferedFiles>>) -> Self {
        Self {
            state: Mutex::new(FilesState { shown, offered }),
            stop: Arc::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, FilesState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What to put on the clipboard here.
    pub(super) fn shown(&self) -> ClipboardFiles {
        self.state().shown.clone()
    }

    /// The paths, when they are on this PC.
    pub(super) fn paths(&self) -> Option<Vec<PathBuf>> {
        match &self.state().shown {
            ClipboardFiles::Here(paths) | ClipboardFiles::Fetched(paths) => Some(paths.clone()),
            ClipboardFiles::Away(_) => None,
        }
    }

    /// All sizes together, 0 while they are not known.
    pub(super) fn bytes(&self) -> u64 {
        let offered = self.state().offered.clone();
        offered.map_or(0, |files| files.manifest().total_bytes())
    }

    /// Whether other PCs can already get them.
    pub(super) fn known(&self) -> bool {
        self.state().offered.is_some()
    }

    /// What there is, once that is known.
    pub(super) fn list(&self) -> Option<Arc<Manifest>> {
        let state = self.state();
        state
            .offered
            .as_ref()
            .map(|files| Arc::clone(files.manifest()))
    }
}

/// Files on another PC, for the clipboard here.
struct Pasted(Arc<RemoteFiles>);

struct PastedFile(RemoteFile);

impl VirtualFiles for Pasted {
    fn list(&self) -> Vec<VirtualFile> {
        let entries = self.0.manifest().entries().iter();
        let files = entries.map(|entry| VirtualFile {
            path: entry.path.clone(),
            size: entry.size,
            modified: entry.modified,
            dir: entry.dir,
        });
        files.collect()
    }

    fn set_pasting(&self, now: bool) {
        self.0.set_pasting(now);
    }

    fn open(&self, index: usize) -> Result<Box<dyn VirtualRead>, VirtualReadError> {
        match self.0.open(index) {
            Ok(file) => Ok(Box::new(PastedFile(file))),
            Err(_) => Err(VirtualReadError::Ended),
        }
    }
}

impl VirtualRead for PastedFile {
    fn read(&mut self, at: u64, buf: &mut [u8]) -> Result<usize, VirtualReadError> {
        self.0.read(at, buf).map_err(|e| match e {
            FileReadError::File(_) => VirtualReadError::File,
            FileReadError::Ended(_) => VirtualReadError::Ended,
        })
    }
}

/// What the tasks that work on files report.
pub(super) enum FilesEvent {
    /// A copy made here was looked through.
    Found {
        /// The copy.
        id: u64,
        /// Its files, or why there are none.
        result: Result<OfferedFiles, FindFilesError>,
    },
    /// A peer opened a channel for a copy.
    Asked {
        /// Who.
        peer: DeviceId,
        /// The id it named.
        id: u64,
        /// The channel.
        channel: Channel,
    },
    /// The list of a peer's copy came, or not.
    Listed {
        /// Whose.
        peer: DeviceId,
        /// The copy.
        id: u64,
        /// The list.
        result: Result<Manifest, TransferEnd>,
    },
    /// Someone reads files of a copy and needs a channel.
    Wanted {
        /// Where the files are.
        peer: DeviceId,
        /// The copy.
        id: u64,
        /// Its files.
        list: Arc<Manifest>,
        /// Who reads them.
        reader: Reader,
        /// What waits for the channel.
        lane: LaneTask,
    },
    /// A small copy was fetched: its files, and what is at their top.
    Fetched {
        /// The copy.
        id: u64,
        /// The files on this PC.
        result: io::Result<(Vec<PathBuf>, OfferedFiles)>,
    },
    /// Files that were sent here are in the Downloads folder, or not.
    Saved {
        /// Who has sent them.
        peer: DeviceId,
        /// How many there are.
        files: usize,
        /// What is at their top.
        result: io::Result<Vec<PathBuf>>,
    },
}

/// Both halves of a file-transfer channel a peer opened.
pub(super) type Channel = (TransferSender, TransferReceiver);

/// Who reads files on another PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reader {
    /// A program they are pasted in.
    Paste,
    /// Yoink, before anyone has pasted them.
    Ahead,
    /// A third PC, through this one. What the user sees here is the transfer
    /// to it.
    Relay,
}

/// A transfer under way, or just over.
struct Running {
    transfer: Arc<Transfer>,
    peer: DeviceId,
    direction: ShareDirection,
    list: Arc<Manifest>,
    reader: Reader,
    /// Engine clock, ms.
    began: u64,
    ended: Option<u64>,
    /// When it was how far, over the last [`SPEED_SPAN_MS`].
    steps: VecDeque<(u64, u64)>,
    /// Since when a paste has not read on, and where.
    resting: Option<(u64, (usize, u64))>,
    /// It has no connection yet, or none any more.
    waiting: bool,
    /// It is in the list of what went to and fro.
    recorded: bool,
}

impl Running {
    /// Someone pasted here and did not get everything, for a reason they
    /// cannot know yet.
    fn is_to_be_read(&self) -> bool {
        use TransferEnd::{Broken, EndedThere, Finished, Gone, LinkLost, Unreachable};
        let pasted = self.direction == ShareDirection::In && self.reader == Reader::Paste;
        pasted
            && match self.transfer.ended() {
                Some(LinkLost | Unreachable | EndedThere | Gone | Broken) => true,
                Some(Finished) => self.transfer.failed() > 0 || self.list.left_out() > 0,
                _ => false,
            }
    }

    /// Gives up a paste here that does not read on. A program may be gone,
    /// or have been told to stop, without Yoink ever hearing of it.
    fn end_if_resting(&mut self, now: u64) {
        let at = self.transfer.at();
        match self.resting {
            _ if self.direction == ShareDirection::Out || self.transfer.is_awaited() => {
                self.resting = None;
            }
            Some((since, there)) if there == at => {
                if now - since > IDLE_MS {
                    self.transfer.end(TransferEnd::GivenUp);
                }
            }
            _ => self.resting = Some((now, at)),
        }
    }

    /// Its state now, for the user.
    fn info(&mut self, id: u64, now: u64) -> TransferInfo {
        let (entry, done) = self.transfer.at();
        if self.ended.is_none() {
            self.steps.push_back((now, done));
            while self.steps.len() > 2 && now - self.steps[1].0 >= SPEED_SPAN_MS {
                self.steps.pop_front();
            }
            self.ended = self.transfer.ended().map(|_| now);
        }
        let (since, before) = self.steps.front().copied().unwrap_or((now, done));
        let span = self.steps.back().map_or(0, |last| last.0 - since);
        let name = self.list.entries().get(entry).map(|e| e.path.clone());
        let ended = self.transfer.ended();
        // A program that still reads takes it up again.
        let since = self.ended.map_or(0, |at| now - at);
        let broke = self.direction == ShareDirection::In
            && ended == Some(TransferEnd::LinkLost)
            && since < TAKEN_UP_MS;
        TransferInfo {
            id,
            peer: self.peer,
            direction: self.direction,
            name: name.unwrap_or_default(),
            file: (self.list.files_before(entry) + 1).min(self.list.files()),
            files: self.list.files(),
            done,
            total: self.list.total_bytes(),
            bytes_per_sec: (done.saturating_sub(before) * 1_000)
                .checked_div(span)
                .unwrap_or(0),
            failed: self.transfer.failed(),
            left_out: self.list.left_out(),
            ahead: self.reader == Reader::Ahead,
            waiting: broke || (self.waiting && ended.is_none()),
            running_ms: self.ended.unwrap_or(now) - self.began,
            state: match ended {
                Some(how) if !broke => TransferState::Ended(how),
                _ => TransferState::Running,
            },
        }
    }
}

/// A transfer that needs a connection to another PC.
struct Waiting {
    peer: DeviceId,
    /// The copy.
    id: u64,
    lane: LaneTask,
    /// Until when, engine clock, ms.
    until: u64,
}

/// The engine's book-keeping on files.
#[derive(Default)]
pub(super) struct FileShare {
    /// Copies made here that are being looked through, each with the
    /// channels that wait for it.
    looking: HashMap<u64, (DeviceId, Vec<(DeviceId, Channel)>)>,
    /// Transfers under way or just over, by id.
    running: Vec<(u64, Running)>,
    /// The last id given out.
    last_id: u64,
    /// Transfers from other PCs that need a connection.
    waiting: Vec<Waiting>,
    /// When each PC was last in the room, engine clock, ms.
    seen: HashMap<DeviceId, u64>,
    /// Those in it and connected at the last look.
    here: HashSet<DeviceId>,
    /// Those that have left it on purpose, and when. They do not come back
    /// soon.
    left: HashMap<DeviceId, u64>,
    /// Copies from other PCs that may still be pasted.
    remotes: Vec<Weak<RemoteFiles>>,
    /// Where fetched copies are on disk, oldest first, and what copies they
    /// are.
    fetched: Vec<(PathBuf, Weak<Clip>)>,
    /// The number of the last one.
    last_fetched: u64,
    /// What the PC may not turn off by itself right now.
    on: StayOn,
}

impl FileShare {
    /// Whether a PC is getting files of this list right now.
    pub(super) fn is_sending(&self, list: &Arc<Manifest>) -> bool {
        let mut running = self.running.iter();
        running.any(|(_, r)| {
            r.direction == ShareDirection::Out && r.ended.is_none() && Arc::ptr_eq(&r.list, list)
        })
    }

    /// The folders of fetched copies to remove now: all that nobody has on a
    /// clipboard any more, but for the last few.
    fn no_longer_needed(&mut self) -> Vec<PathBuf> {
        let unused = |(_, clip): &(PathBuf, Weak<Clip>)| clip.strong_count() == 0;
        let count = self.fetched.iter().filter(|copy| unused(copy)).count();
        let mut surplus = count.saturating_sub(KEPT_COPIES);
        let mut old = Vec::new();
        self.fetched.retain(|copy| {
            if surplus == 0 || !unused(copy) {
                return true;
            }
            surplus -= 1;
            old.push(copy.0.clone());
            false
        });
        old
    }
}

/// Out: files copied on this PC, or passing through it.
impl Engine {
    /// Whether files go to and come from `peer`: clipboards are shared, files
    /// are allowed for it, and its build knows how.
    pub(super) fn shares_files_with(&self, peer: DeviceId) -> bool {
        self.may_share_files_with(peer)
            && self.shares_clipboard_with(peer)
            && self
                .sessions
                .get(&peer)
                .is_some_and(|s| s.capabilities.contains(Capabilities::FILES))
    }

    /// Whether the user allows files to and from `peer`, connected or not.
    fn may_share_files_with(&self, peer: DeviceId) -> bool {
        let allowed = self.settings.per_device.get(&peer.to_hex());
        self.may_share_clipboard_with(peer) && allowed.is_none_or(|perms| perms.allow_files)
    }

    /// Whether an offer of files to or from `peer` still stands. It outlives
    /// visits and short losses of the connection: the paste may come at any
    /// time. Files move only while `peer` is connected.
    pub(super) fn keeps_offering_files_to(&self, peer: DeviceId) -> bool {
        self.may_share_files_with(peer)
            && self.files.seen.contains_key(&peer)
            && !self.files.left.contains_key(&peer)
    }

    /// Whether `peer` has left the room on purpose and is not back.
    pub(super) fn has_left(&self, peer: DeviceId) -> bool {
        self.files.left.contains_key(&peer)
    }

    /// `peer` has left the room on purpose.
    pub(super) fn note_leaving(&mut self, peer: DeviceId) {
        self.files.left.insert(peer, self.clock.now_ms());
    }

    /// Notes who is in the room, before offers are looked at.
    pub(super) fn see_members(&mut self) {
        let now = self.clock.now_ms();
        let roster = self.room.iter().flat_map(|room| room.roster());
        let online = roster.clone().filter(|member| member.online);
        let online: HashSet<DeviceId> = online.map(|member| member.device_id).collect();
        let FileShare {
            seen, here, left, ..
        } = &mut self.files;
        seen.extend(roster.map(|member| (member.device_id, now)));
        seen.retain(|_, at| now - *at <= AWAY_MS);
        let back = |peer: &DeviceId| online.contains(peer) && !here.contains(peer);
        left.retain(|peer, at| now - *at <= AWAY_MS && !back(peer));
        *here = online;
    }

    /// Finds out what a copy made here consists of, before the first PC gets
    /// it. Thousands of files take a moment.
    pub(super) fn look_through(&mut self, clip: &Arc<Clip>, peer: DeviceId) {
        let Some(files) = clip.files.as_ref().filter(|files| !files.known()) else {
            return;
        };
        let (id, Some(paths)) = (clip.id, files.paths()) else {
            return;
        };
        if self.files.looking.contains_key(&id) {
            return;
        }
        self.files.looking.insert(id, (peer, Vec::new()));
        let (net, stop) = (self.net_tx.clone(), Arc::clone(&files.stop));
        let rights = Arc::clone(&self.rights);
        tokio::task::spawn_blocking(move || {
            let found = rights.with(|| {
                let mut found = find_files(&paths, MAX_FILE_ENTRIES, &stop)?;
                // Windows has no way to pass it on with a larger copy.
                let bytes = found.files.iter().map(|file| file.size).sum();
                if is_small(bytes, found.files.len()) {
                    found.note_zones();
                }
                Ok(found)
            });
            let nothing = || FoundFiles {
                unreadable: paths.len(),
                ..FoundFiles::default()
            };
            let found = found.unwrap_or_else(|| Ok(nothing()));
            let result = found.map(|found| OfferedFiles::new(found, rights));
            report(&net, FilesEvent::Found { id, result });
        });
    }

    fn on_files_found(&mut self, id: u64, result: Result<OfferedFiles, FindFilesError>) {
        let Some((peer, waiting)) = self.files.looking.remove(&id) else {
            return;
        };
        let (clip, offered) = (self.copy(id), result.is_ok());
        match (result, clip.as_ref().and_then(|clip| clip.files.as_ref())) {
            (Ok(offered), Some(files)) => {
                tracing::info!(
                    entries = offered.manifest().entries().len(),
                    bytes = offered.manifest().total_bytes(),
                    left_out = offered.manifest().left_out(),
                    "copied files looked through"
                );
                files.state().offered = Some(Arc::new(offered));
                self.record_files(id);
            }
            (Err(e), Some(_)) => {
                tracing::warn!(peer = %peer.short_hex(), reason = %e, "copied files not offered");
            }
            // Something else was copied meanwhile.
            (_, None) => {}
        }
        for (peer, channel) in waiting {
            self.on_files_asked(peer, id, channel);
        }
        self.on_sent_files_found(id, offered);
        self.on_dragged_files_found(id, offered);
    }

    /// The copy with this id, on a clipboard or carried by a cursor.
    fn copy(&self, id: u64) -> Option<Arc<Clip>> {
        let clip = self.clipboard_sync.clip(id);
        let clip = clip.or_else(|| self.drag.clip(id));
        clip.or_else(|| self.sent.clip(id))
    }

    /// A peer wants files. It gets those it was offered and no others (I7).
    fn on_files_asked(&mut self, peer: DeviceId, id: u64, channel: Channel) {
        let allowed = self.shares_files_with(peer);
        let clip = self.clipboard_sync.offered_to(peer, id);
        let clip = clip.or_else(|| self.drag.offered_to(peer, id));
        let clip = clip.or_else(|| self.sent.offered_to(peer, id));
        let clip = clip.filter(|_| allowed);
        let files = clip.as_ref().and_then(|clip| clip.files.as_ref());
        let offered = files.and_then(|files| files.state().offered.clone());
        if files.is_some()
            && offered.is_none()
            && let Some((_, waiting)) = self.files.looking.get_mut(&id)
        {
            waiting.push((peer, channel));
            return;
        }
        let (mut tx, rx) = channel;
        let Some(files) = offered else {
            tracing::info!(peer = %peer.short_hex(), "files asked for that are not offered");
            tokio::spawn(async move {
                let _ = tx.send(&TransferMessage::Gone).await;
                let _ = tx.finish();
            });
            return;
        };
        let transfer = Arc::new(Transfer::default());
        let list = Arc::clone(files.manifest());
        self.watch(peer, ShareDirection::Out, list, Reader::Paste, &transfer);
        tokio::spawn(serve(files, tx, rx, transfer));
    }
}

/// In: files on other PCs.
impl Engine {
    /// Asks `peer` for the list of the files it offers as `id`.
    pub(super) fn ask_for_files(&mut self, peer: DeviceId, id: u64) {
        let (conn, hello) = (self.links.get(&peer).cloned(), self.local_hello());
        let net = self.net_tx.clone();
        tokio::spawn(async move {
            let result = match (conn, hello) {
                (Some(conn), Some(hello)) => fetch_list(&conn, &hello, id).await,
                _ => Err(TransferEnd::LinkLost),
            };
            let listed = FilesEvent::Listed { peer, id, result };
            let _ = net.send(NetEvent::Files(Box::new(listed))).await;
        });
    }

    /// The files `list` names, to be read here from `peer`.
    pub(super) fn remote_files(
        &mut self,
        peer: DeviceId,
        id: u64,
        list: Arc<Manifest>,
        reader: Reader,
    ) -> Arc<RemoteFiles> {
        let (net, of) = (self.net_tx.clone(), Arc::clone(&list));
        let files = RemoteFiles::new(list, move |lane| {
            let list = Arc::clone(&of);
            let wanted = FilesEvent::Wanted {
                peer,
                id,
                list,
                reader,
                lane,
            };
            report(&net, wanted);
        });
        self.files.remotes.push(Arc::downgrade(&files));
        files
    }

    /// The files of an incoming copy; `None` when the list says there are
    /// none.
    pub(super) fn incoming_files(
        &mut self,
        peer: DeviceId,
        id: u64,
        list: Manifest,
    ) -> Option<ClipFiles> {
        if list.entries().is_empty() {
            return None;
        }
        let list = Arc::new(list);
        let files = self.remote_files(peer, id, Arc::clone(&list), Reader::Paste);
        let relay = self.remote_files(peer, id, list, Reader::Relay);
        Some(ClipFiles::away(files, relay))
    }

    /// `reader` needs a channel to `peer`.
    fn on_files_wanted(
        &mut self,
        (peer, id): (DeviceId, u64),
        list: Arc<Manifest>,
        reader: Reader,
        lane: LaneTask,
    ) {
        let transfer = Arc::clone(lane.transfer());
        let resumed = lane.resumes() && self.take_up(peer, &list, reader, &transfer);
        if !resumed {
            self.watch(peer, ShareDirection::In, list, reader, &transfer);
        }
        let patience = if lane.resumes() { RESUME_MS } else { 0 };
        self.files.waiting.push(Waiting {
            peer,
            id,
            lane,
            until: self.clock.now_ms() + patience,
        });
        self.connect_waiting();
    }

    /// `transfer` goes on with one whose connection broke: for the user they
    /// are the same. `false` when there is none.
    fn take_up(
        &mut self,
        peer: DeviceId,
        list: &Arc<Manifest>,
        reader: Reader,
        transfer: &Arc<Transfer>,
    ) -> bool {
        let mut running = self.files.running.iter_mut().rev();
        let broken = running.find(|(_, r)| {
            r.peer == peer
                && r.reader == reader
                && r.direction == ShareDirection::In
                && Arc::ptr_eq(&r.list, list)
                && r.transfer.ended() == Some(TransferEnd::LinkLost)
        });
        let Some((_, broken)) = broken else {
            return false;
        };
        broken.transfer = Arc::clone(transfer);
        broken.steps.clear();
        (broken.ended, broken.resting, broken.waiting) = (None, None, true);
        true
    }

    /// Connects the transfers whose PC can be reached, and ends those that
    /// have waited long enough or have nothing to wait for.
    fn connect_waiting(&mut self) {
        let now = self.clock.now_ms();
        let alone = self.room_state() == RoomState::Idle;
        for waiting in std::mem::take(&mut self.files.waiting) {
            let transfer = Arc::clone(waiting.lane.transfer());
            if transfer.ended().is_some() {
                continue;
            }
            let peer = waiting.peer;
            let conn = self.links.get(&peer).cloned();
            let conn = conn.filter(|c| c.close_reason().is_none() && self.shares_files_with(peer));
            match (conn, self.local_hello()) {
                (Some(conn), Some(hello)) => {
                    let mut running = self.files.running.iter_mut();
                    let same = running.find(|(_, r)| Arc::ptr_eq(&r.transfer, &transfer));
                    if let Some((_, running)) = same {
                        running.waiting = false;
                    }
                    tokio::spawn(fetch(conn, hello, waiting.id, waiting.lane));
                }
                _ if self.files.left.contains_key(&peer) => {
                    transfer.end(TransferEnd::EndedThere);
                }
                _ if alone || now >= waiting.until => {
                    tracing::info!(peer = %peer.short_hex(), "files cannot be fetched: no connection");
                    transfer.end(TransferEnd::Unreachable);
                }
                _ => self.files.waiting.push(waiting),
            }
        }
    }

    /// Fetches a small copy from `peer` to this PC's disk.
    pub(super) fn fetch_ahead(&mut self, clip: &Arc<Clip>, peer: DeviceId) {
        let Some(files) = &clip.files else {
            return;
        };
        let Some(offered) = files.state().offered.clone() else {
            return;
        };
        let list = Arc::clone(offered.manifest());
        let number = self.files.last_fetched + 1;
        let folder = self.paths.files_cache().join(format!("copy-{number}"));
        let room = LONGEST_PATH.saturating_sub(folder.as_os_str().len() + 1);
        let too_long = |entry: &FileEntry| entry.path.encode_utf16().count() > room;
        // A copy that is not complete is told about when it is pasted.
        if list.left_out() > 0
            || !is_small(list.total_bytes(), list.entries().len())
            || list.entries().iter().any(too_long)
        {
            return;
        }
        let (id, stop) = (clip.id, Arc::clone(&files.stop));
        let remote = self.remote_files(peer, id, list, Reader::Ahead);
        let old = self.files.no_longer_needed();
        self.files.last_fetched = number;
        let ours = (folder.clone(), Arc::downgrade(clip));
        self.files.fetched.push(ours);
        let (net, rights) = (self.net_tx.clone(), Arc::clone(&self.rights));
        tokio::task::spawn_blocking(move || {
            for folder in old {
                remove(&folder);
            }
            let stored = store(&remote, &folder, &stop).and_then(|top| {
                let found = find_files(&top, MAX_FILE_ENTRIES, &stop);
                let found = found.map_err(io::Error::other)?;
                Ok((top, OfferedFiles::new(found, rights)))
            });
            if stored.is_err() {
                remove(&folder);
            }
            report(&net, FilesEvent::Fetched { id, result: stored });
        });
    }

    fn on_files_fetched(&mut self, id: u64, result: io::Result<(Vec<PathBuf>, OfferedFiles)>) {
        let (top, offered) = match result {
            Ok(fetched) => fetched,
            // They can still be pasted from where they are.
            Err(e) => {
                tracing::info!(reason = %e.kind(), "a small copy was not fetched ahead");
                return;
            }
        };
        let clip = self.copy(id);
        if let Some(files) = clip.as_ref().and_then(|clip| clip.files.as_ref()) {
            self.on_dragged_files_fetched(id, &top);
            tracing::info!(
                bytes = offered.manifest().total_bytes(),
                "a small copy is here"
            );
            *files.state() = FilesState {
                shown: ClipboardFiles::Fetched(top),
                offered: Some(Arc::new(offered)),
            };
            self.clipboard_sync.changed(id);
            self.show_clipboard();
        }
    }
}

/// Transfers and what the user sees of them.
impl Engine {
    /// Something happened to files.
    pub(super) fn on_files(&mut self, event: FilesEvent) {
        match event {
            FilesEvent::Found { id, result } => self.on_files_found(id, result),
            FilesEvent::Asked { peer, id, channel } => self.on_files_asked(peer, id, channel),
            FilesEvent::Listed { peer, id, result } => self.on_files_listed(peer, id, result),
            FilesEvent::Wanted {
                peer,
                id,
                list,
                reader,
                lane,
            } => self.on_files_wanted((peer, id), list, reader, lane),
            FilesEvent::Fetched { id, result } => self.on_files_fetched(id, result),
            FilesEvent::Saved {
                peer,
                files,
                result,
            } => self.on_files_saved(peer, files, result),
        }
    }

    /// Keeps an eye on `transfer` from now on.
    fn watch(
        &mut self,
        peer: DeviceId,
        direction: ShareDirection,
        list: Arc<Manifest>,
        reader: Reader,
        transfer: &Arc<Transfer>,
    ) {
        self.files.last_id += 1;
        // Trying again says that the last try has been noticed.
        if direction == ShareDirection::In && reader == Reader::Paste {
            let running = &mut self.files.running;
            running.retain(|(_, r)| r.peer != peer || !r.is_to_be_read());
        }
        let running = Running {
            transfer: Arc::clone(transfer),
            peer,
            direction,
            list,
            reader,
            began: self.clock.now_ms(),
            ended: None,
            steps: VecDeque::new(),
            resting: None,
            waiting: false,
            recorded: false,
        };
        self.files.running.push((self.files.last_id, running));
    }

    /// The user stops a transfer.
    pub(super) fn cancel_transfer(&mut self, id: u64) {
        let running = self.files.running.iter().find(|(n, _)| *n == id);
        if let Some((_, running)) = running {
            tracing::info!(peer = %running.peer.short_hex(), "copy of files cancelled here");
            running.transfer.end(TransferEnd::Cancelled);
        }
    }

    /// The user has read how a transfer went.
    pub(super) fn dismiss_transfer(&mut self, id: u64) {
        let running = &mut self.files.running;
        running.retain(|(n, r)| *n != id || r.transfer.ended().is_none());
        self.files_tick();
    }

    /// The files' share of the control tick: how far the transfers are, and
    /// which have to end.
    pub(super) fn files_tick(&mut self) {
        let now = self.clock.now_ms();
        for (_, running) in &self.files.running {
            // Switched off here. A lost connection ends them by itself.
            if !self.may_share_files_with(running.peer) {
                running.transfer.end(TransferEnd::Cancelled);
            }
        }
        for (_, running) in &mut self.files.running {
            running.end_if_resting(now);
        }
        self.connect_waiting();
        self.files.remotes.retain(|files| {
            let files = files.upgrade();
            files.inspect(|files| files.tidy()).is_some()
        });
        let running = &mut self.files.running;
        let (mut transfers, mut over) = (Vec::new(), Vec::new());
        for (id, running) in running.iter_mut() {
            let info = running.info(*id, now);
            if let TransferState::Ended(end) = info.state
                && !std::mem::replace(&mut running.recorded, true)
                && running.reader == Reader::Paste
                && (info.done > 0 || info.failed > 0)
            {
                over.push((info.clone(), end));
            }
            // A paste that got nothing at all is worth a word; a channel that
            // was only for the list is not.
            let in_vain = info.direction == ShareDirection::In
                && matches!(
                    info.state,
                    TransferState::Ended(TransferEnd::Unreachable | TransferEnd::Gone)
                );
            let shown = info.done > 0 || info.failed > 0 || in_vain;
            if shown && running.reader != Reader::Relay {
                transfers.push(info);
            }
        }
        running.retain(|(_, r)| {
            r.is_to_be_read() || r.ended.is_none_or(|at| now - at < SHOWN_AFTER_MS)
        });
        let moving = |t: &TransferInfo| t.state == TransferState::Running && t.bytes_per_sec > 0;
        let on = if self.needs_screen() {
            StayOn::WithScreen
        } else if transfers.iter().any(moving) {
            StayOn::Awake
        } else {
            StayOn::Nothing
        };
        if self.files.on != on
            && let Some(input) = &self.input
        {
            self.files.on = on;
            input.session_events.stay_on(on);
        }
        if self.view.transfers != transfers {
            self.view.transfers = transfers;
            self.dirty = true;
        }
        for (info, end) in over {
            let (files, name) = (info.files, info.name);
            let what = ShareKind::Files { name, files, end };
            self.record(info.direction, info.peer, what, info.total);
        }
    }

    /// Ends every transfer, and waits a moment until the programs that paste
    /// here have noticed. Once Yoink is gone, all they could tell their user
    /// is that a call has failed.
    pub(super) async fn end_transfers(&mut self) {
        for (_, running) in &self.files.running {
            running.transfer.end(TransferEnd::Cancelled);
        }
        self.files.waiting.clear();
        let remotes: Vec<_> = self
            .files
            .remotes
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        let awaited = |(_, r): &(u64, Running)| r.transfer.is_awaited();
        let give_up = Instant::now() + LAST_WORD;
        while Instant::now() < give_up
            && (remotes.iter().any(|files| files.is_pasting())
                || self.files.running.iter().any(awaited))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Drops what an earlier run may have left on disk (I10).
    pub(super) fn sweep_files(&self) {
        remove(&self.paths.files_cache());
    }
}

/// Whether a copy with this many files and folders is fetched before anyone
/// pastes it.
fn is_small(bytes: u64, entries: usize) -> bool {
    bytes <= SMALL_BYTES && entries <= SMALL_FILES
}

/// Hands an event to the engine from a thread that may wait. An engine that
/// has stopped does not need it.
pub(super) fn report(net: &tokio::sync::mpsc::Sender<NetEvent>, event: FilesEvent) {
    let _ = net.blocking_send(NetEvent::Files(Box::new(event)));
}

/// Removes a folder that may not exist. What a program still has open stays
/// until the next sweep.
pub(super) fn remove(folder: &Path) {
    if let Err(e) = fs::remove_dir_all(folder)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::debug!(error = %e, "a folder of copied files was not removed");
    }
}

/// Writes the files of a small copy below `folder`; returns the paths of
/// what is at its top. All of them or none: nobody would be told about one
/// that is missing here.
pub(super) fn store(
    files: &Arc<RemoteFiles>,
    folder: &Path,
    stop: &AtomicBool,
) -> io::Result<Vec<PathBuf>> {
    fs::create_dir_all(folder)?;
    let mut top = Vec::new();
    let mut buf = vec![0; FILE_BLOCK_BYTES];
    for (n, entry) in files.manifest().entries().iter().enumerate() {
        // The list was checked when it came: this stays below `folder`.
        let path = folder.join(&entry.path);
        if entry.dir {
            fs::create_dir(&path)?;
        } else {
            let mut file = files.open(n).map_err(io::Error::other)?;
            let mut out = File::create_new(&path)?;
            let mut at = 0;
            while at < entry.size {
                if stop.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let got = file.read(at, &mut buf).map_err(io::Error::other)?;
                out.write_all(&buf[..got])?;
                at += got as u64;
            }
            // Not every disk can hold it.
            let _ = mark_zone(&path, entry.zone);
            if let Some(date) = date_of(entry.modified) {
                out.set_modified(date)?;
            }
        }
        if !entry.path.contains('/') {
            top.push(path);
        }
    }
    Ok(top)
}
