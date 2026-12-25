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

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use yoink_net::{TransferReceiver, TransferSender};
use yoink_platform::{
    ClipboardFiles, FindFilesError, VirtualFile, VirtualFiles, VirtualRead, VirtualReadError,
    date_of, find_files,
};
use yoink_proto::{
    Capabilities, DeviceId, FILE_BLOCK_BYTES, MAX_FILE_ENTRIES, Manifest, TransferMessage,
};

use super::Engine;
use super::clipboard::Clip;
use super::net::NetEvent;
use crate::contract::{ShareDirection, TransferInfo, TransferState};
use crate::files::{
    FileReadError, LaneTask, OfferedFiles, RemoteFile, RemoteFiles, Transfer, TransferEnd, fetch,
    fetch_list, serve,
};

/// The largest copy that is fetched before anyone pastes it, in bytes and in
/// files.
const SMALL_BYTES: u64 = 64 << 20;
const SMALL_FILES: usize = 1_000;
/// Fetched copies kept on disk. More than one, because a program may still
/// be reading the last one when the next arrives.
const KEPT_COPIES: u64 = 4;
/// A paste that has asked for nothing for this long has been given up.
const IDLE: Duration = Duration::from_secs(30);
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

    /// Files on another PC. A third one gets them through this one.
    pub(super) fn away(files: Arc<RemoteFiles>) -> Self {
        let relay = OfferedFiles::relay(Arc::clone(&files));
        let shown = ClipboardFiles::Away(Arc::new(Pasted(files)));
        Self::new(shown, Some(Arc::new(relay)))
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
            ClipboardFiles::Here(paths) => Some(paths.clone()),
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
    /// A paste, or fetching a small copy, needs a channel.
    Wanted {
        /// Where the files are.
        peer: DeviceId,
        /// The copy.
        id: u64,
        /// Its files.
        list: Arc<Manifest>,
        /// Nobody has pasted it yet.
        ahead: bool,
        /// Who waits for the channel.
        lane: LaneTask,
    },
    /// A small copy was fetched: its files, and what is at their top.
    Fetched {
        /// The copy.
        id: u64,
        /// The files on this PC.
        result: io::Result<(Vec<PathBuf>, OfferedFiles)>,
    },
}

/// Both halves of a file-transfer channel a peer opened.
pub(super) type Channel = (TransferSender, TransferReceiver);

/// A transfer the user can see.
struct Shown {
    transfer: Arc<Transfer>,
    peer: DeviceId,
    direction: ShareDirection,
    list: Arc<Manifest>,
    ahead: bool,
    /// Engine clock, ms.
    began: u64,
    ended: Option<u64>,
    /// When it was how far, over the last [`SPEED_SPAN_MS`].
    steps: VecDeque<(u64, u64)>,
}

impl Shown {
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
            ahead: self.ahead,
            running_ms: self.ended.unwrap_or(now) - self.began,
            state: match self.transfer.ended() {
                None => TransferState::Running,
                Some(how) => TransferState::Ended(how),
            },
        }
    }
}

/// The engine's book-keeping on files.
#[derive(Default)]
pub(super) struct FileShare {
    /// Copies made here that are being looked through, each with the
    /// channels that wait for it.
    looking: HashMap<u64, (DeviceId, Vec<(DeviceId, Channel)>)>,
    /// Transfers under way or just over, by id.
    shown: Vec<(u64, Shown)>,
    /// The last id given out.
    last_id: u64,
    /// Copies from other PCs that may still be pasted.
    remotes: Vec<Weak<RemoteFiles>>,
    /// How many small copies have been fetched.
    fetched: u64,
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

    /// Whether an offer of files to `peer` still stands. It outlives visits
    /// and short losses of the connection: the paste may come at any time.
    pub(super) fn keeps_offering_files_to(&self, peer: DeviceId) -> bool {
        self.may_share_files_with(peer) && self.member_name(peer).is_some()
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
        tokio::task::spawn_blocking(move || {
            let found = find_files(&paths, MAX_FILE_ENTRIES, &stop);
            let result = found.map(OfferedFiles::new);
            report(&net, FilesEvent::Found { id, result });
        });
    }

    fn on_files_found(&mut self, id: u64, result: Result<OfferedFiles, FindFilesError>) {
        let Some((peer, waiting)) = self.files.looking.remove(&id) else {
            return;
        };
        let clip = self.clipboard_sync.clip(id);
        match (result, clip.as_ref().and_then(|clip| clip.files.as_ref())) {
            (Ok(offered), Some(files)) => {
                tracing::info!(
                    entries = offered.manifest().entries().len(),
                    bytes = offered.manifest().total_bytes(),
                    left_out = offered.left_out(),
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
    }

    /// A peer wants files. It gets those it was offered and no others (I7).
    fn on_files_asked(&mut self, peer: DeviceId, id: u64, channel: Channel) {
        let allowed = self.shares_files_with(peer);
        let clip = self.clipboard_sync.offered_to(peer, id).filter(|_| allowed);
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
        self.show_transfer(peer, ShareDirection::Out, list, false, &transfer);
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
    fn remote_files(
        &mut self,
        peer: DeviceId,
        id: u64,
        list: Arc<Manifest>,
        ahead: bool,
    ) -> Arc<RemoteFiles> {
        let (net, of) = (self.net_tx.clone(), Arc::clone(&list));
        let files = RemoteFiles::new(list, move |lane| {
            let list = Arc::clone(&of);
            let wanted = FilesEvent::Wanted {
                peer,
                id,
                list,
                ahead,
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
        Some(ClipFiles::away(self.remote_files(
            peer,
            id,
            Arc::new(list),
            false,
        )))
    }

    /// A paste, or [`Self::fetch_ahead`], needs a channel to `peer`.
    fn on_files_wanted(
        &mut self,
        (peer, id): (DeviceId, u64),
        list: Arc<Manifest>,
        ahead: bool,
        lane: LaneTask,
    ) {
        let conn = self.links.get(&peer).cloned();
        let conn = conn.filter(|_| self.shares_files_with(peer));
        let (Some(conn), Some(hello)) = (conn, self.local_hello()) else {
            tracing::info!(peer = %peer.short_hex(), "files cannot be fetched: no connection");
            lane.transfer().end(TransferEnd::LinkLost);
            return;
        };
        let transfer = Arc::clone(lane.transfer());
        self.show_transfer(peer, ShareDirection::In, list, ahead, &transfer);
        tokio::spawn(fetch(conn, hello, id, lane));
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
        if list.total_bytes() > SMALL_BYTES || list.entries().len() > SMALL_FILES {
            return;
        }
        let (id, stop) = (clip.id, Arc::clone(&files.stop));
        let remote = self.remote_files(peer, id, list, true);
        self.files.fetched += 1;
        let (cache, number) = (self.paths.files_cache(), self.files.fetched);
        let net = self.net_tx.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(old) = number.checked_sub(KEPT_COPIES) {
                remove(&copy_folder(&cache, old));
            }
            let folder = copy_folder(&cache, number);
            let stored = store(&remote, &folder, &stop).and_then(|top| {
                let found = find_files(&top, MAX_FILE_ENTRIES, &stop);
                let found = found.map_err(io::Error::other)?;
                Ok((top, OfferedFiles::new(found)))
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
        let clip = self.clipboard_sync.clip(id);
        if let Some(files) = clip.as_ref().and_then(|clip| clip.files.as_ref()) {
            tracing::info!(
                bytes = offered.manifest().total_bytes(),
                "a small copy is here"
            );
            *files.state() = FilesState {
                shown: ClipboardFiles::Here(top),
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
                ahead,
                lane,
            } => self.on_files_wanted((peer, id), list, ahead, lane),
            FilesEvent::Fetched { id, result } => self.on_files_fetched(id, result),
        }
    }

    fn show_transfer(
        &mut self,
        peer: DeviceId,
        direction: ShareDirection,
        list: Arc<Manifest>,
        ahead: bool,
        transfer: &Arc<Transfer>,
    ) {
        self.files.last_id += 1;
        let shown = Shown {
            transfer: Arc::clone(transfer),
            peer,
            direction,
            list,
            ahead,
            began: self.clock.now_ms(),
            ended: None,
            steps: VecDeque::new(),
        };
        self.files.shown.push((self.files.last_id, shown));
    }

    /// The user stops a transfer.
    pub(super) fn cancel_transfer(&mut self, id: u64) {
        let shown = self.files.shown.iter().find(|(n, _)| *n == id);
        if let Some((_, shown)) = shown {
            tracing::info!(peer = %shown.peer.short_hex(), "copy of files cancelled here");
            shown.transfer.end(TransferEnd::Cancelled);
        }
    }

    /// The files' share of the control tick: how far the transfers are, and
    /// which have to end.
    pub(super) fn files_tick(&mut self) {
        let now = self.clock.now_ms();
        for (_, shown) in &self.files.shown {
            // Switched off here. A lost connection ends them by itself.
            if !self.may_share_files_with(shown.peer) {
                shown.transfer.end(TransferEnd::Cancelled);
            }
        }
        self.files.remotes.retain(|files| {
            let files = files.upgrade();
            files.inspect(|files| files.close_idle(IDLE)).is_some()
        });
        let shown = &mut self.files.shown;
        // One that only asked for the list is none.
        let transfers: Vec<TransferInfo> = shown
            .iter_mut()
            .map(|(id, shown)| shown.info(*id, now))
            .filter(|info| info.done > 0 || info.failed > 0)
            .collect();
        shown.retain(|(_, s)| s.ended.is_none_or(|at| now - at < SHOWN_AFTER_MS));
        if self.view.transfers != transfers {
            self.view.transfers = transfers;
            self.dirty = true;
        }
    }

    /// Drops what an earlier run may have left on disk (I10).
    pub(super) fn sweep_files(&self) {
        remove(&self.paths.files_cache());
    }
}

/// Hands an event to the engine from a thread that may wait. An engine that
/// has stopped does not need it.
fn report(net: &tokio::sync::mpsc::Sender<NetEvent>, event: FilesEvent) {
    let _ = net.blocking_send(NetEvent::Files(Box::new(event)));
}

/// Where the small copy with this number goes.
fn copy_folder(cache: &Path, number: u64) -> PathBuf {
    cache.join(format!("copy-{number}"))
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
/// what is at its top. A file that cannot be had is left out.
fn store(files: &Arc<RemoteFiles>, folder: &Path, stop: &AtomicBool) -> io::Result<Vec<PathBuf>> {
    fs::create_dir_all(folder)?;
    let mut top = Vec::new();
    let mut buf = vec![0; FILE_BLOCK_BYTES];
    for (n, entry) in files.manifest().entries().iter().enumerate() {
        // The list was checked when it came: this stays below `folder`.
        let path = folder.join(&entry.path);
        if entry.dir {
            fs::create_dir(&path)?;
        } else {
            let mut file = files.open(n).map_err(ended)?;
            let mut out = File::create_new(&path)?;
            let mut at = 0;
            let whole = loop {
                if stop.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                match file.read(at, &mut buf) {
                    Ok(0) => break true,
                    Ok(got) => {
                        out.write_all(&buf[..got])?;
                        at += got as u64;
                    }
                    Err(FileReadError::File(_)) => break false,
                    Err(FileReadError::Ended(how)) => return Err(ended(how)),
                }
            };
            if !whole {
                drop(out);
                fs::remove_file(&path)?;
                continue;
            }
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

fn ended(how: TransferEnd) -> io::Error {
    io::Error::other(format!("{how:?}"))
}
