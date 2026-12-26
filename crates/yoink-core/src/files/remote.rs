//! The PC the files are pasted on.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::fmt;
use std::io::Read;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use yoink_net::{PeerConnection, TransferReceiver, TransferSender};
use yoink_proto::{FILE_BLOCK_BYTES, FileTrouble, Hello, Manifest, TransferMessage};

use super::{Transfer, TransferEnd};

/// Messages that wait here for the program that pastes: 8 MB of blocks.
const WAITING: usize = 8 * 1024 * 1024 / FILE_BLOCK_BYTES;
/// Requests on their way to the other PC.
const ASKS: usize = 4;
/// How long opening a channel may take.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a piece of the list may take.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// How often a file is taken up again after the connection broke, and how
/// soon. Whoever dials waits for the connection to come back; this is for one
/// that breaks again at once.
const RESUMES: usize = 20;
const RESUME_PAUSE: Duration = Duration::from_millis(250);

/// Why reading a file of a copy failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FileReadError {
    /// Only this file cannot be had.
    #[error("the file cannot be had: {0:?}")]
    File(FileTrouble),
    /// The whole transfer has ended.
    #[error(transparent)]
    Ended(TransferEnd),
}

/// Asks for a channel to the PC that has the files.
type Dial = Arc<dyn Fn(LaneTask) + Send + Sync>;

/// A copy whose files are on another PC. They can be pasted as often as
/// wanted; every paste reads through a channel of its own.
///
/// Reading waits for the network, so it belongs on threads of its own, such
/// as those File Explorer calls on.
pub struct RemoteFiles {
    manifest: Arc<Manifest>,
    dial: Dial,
    idle: Mutex<Idle>,
}

/// What is known of pastes that are between two files.
#[derive(Default)]
struct Idle {
    /// Their channels, and those that ended before their paste knew.
    lanes: Vec<Lane>,
    /// Programs that say when they are done are pasting.
    pasting: bool,
}

impl fmt::Debug for RemoteFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteFiles")
            .field("manifest", &self.manifest)
            .finish_non_exhaustive()
    }
}

impl RemoteFiles {
    /// The files in `manifest`. `dial` gets a [`LaneTask`] for every channel
    /// needed; it must not wait, and [`fetch`] does the rest.
    pub fn new(
        manifest: impl Into<Arc<Manifest>>,
        dial: impl Fn(LaneTask) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            manifest: manifest.into(),
            dial: Arc::new(dial),
            idle: Mutex::default(),
        })
    }

    /// The same files for one more reader, whose channels are its own and end
    /// with it.
    pub(super) fn fork(&self) -> Arc<Self> {
        Arc::new(Self {
            manifest: Arc::clone(&self.manifest),
            dial: Arc::clone(&self.dial),
            idle: Mutex::default(),
        })
    }

    /// The list of files and folders.
    pub fn manifest(&self) -> &Arc<Manifest> {
        &self.manifest
    }

    /// The file at `entry` of the list; a folder reads as an empty one.
    /// Nothing moves before it is read. Fails when the paste that comes to
    /// this file has been cancelled or broke off.
    pub fn open(self: &Arc<Self>, entry: usize) -> Result<RemoteFile, TransferEnd> {
        if let Some(how) = self.ended_before(entry) {
            return Err(how);
        }
        Ok(RemoteFile {
            size: self.manifest.entries().get(entry).map_or(0, |e| e.size),
            files: Arc::clone(self),
            entry,
            lane: None,
        })
    }

    /// How the paste ended that would come to `entry` next, if it did not
    /// come that far. Told once to programs that take that as the end, and
    /// for every file to those that go on asking. A broken connection is not
    /// the end.
    fn ended_before(&self, entry: usize) -> Option<TransferEnd> {
        let mut idle = self.idle();
        idle.lanes.retain(|lane| !lane.is_over());
        // A paste that still runs and has come as far may be the one.
        let last = |over: bool| {
            let lanes = idle.lanes.iter().enumerate();
            let is_over = |lane: &Lane| {
                let how = lane.transfer.ended();
                how.is_some_and(|how| how != TransferEnd::LinkLost)
            };
            lanes
                .filter(|(_, lane)| lane.last < entry && is_over(lane) == over)
                .max_by_key(|(_, lane)| lane.last)
                .map(|(n, lane)| (n, lane.last))
        };
        let (n, at) = last(true)?;
        if last(false).is_some_and(|(_, running)| running >= at) {
            return None;
        }
        let how = idle.lanes[n].transfer.ended();
        if idle.pasting {
            idle.lanes[n].last = entry;
        } else {
            idle.lanes.swap_remove(n);
        }
        how
    }

    /// Whether programs that say when they are done are pasting. When none is
    /// any more, nobody comes for the next file, and nobody has to be told
    /// how a paste ended.
    pub fn set_pasting(&self, now: bool) {
        let mut idle = self.idle();
        idle.pasting = now;
        if !now {
            idle.lanes.clear();
        }
    }

    /// See [`RemoteFiles::set_pasting`].
    pub fn is_pasting(&self) -> bool {
        self.idle().pasting
    }

    /// Frees what pastes that have ended between two files still hold.
    pub fn tidy(&self) {
        let mut idle = self.idle();
        idle.lanes.retain(|lane| !lane.is_over());
        for lane in &mut idle.lanes {
            if lane.transfer.ended().is_some() {
                lane.blocks.close();
                while lane.blocks.try_recv().is_ok() {}
                lane.block = VecDeque::new();
            }
        }
    }

    fn idle(&self) -> MutexGuard<'_, Idle> {
        self.idle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The channel of the paste that comes to this place now, or a new one.
    /// `resumes` when the last one broke.
    fn lane(&self, (entry, at): (usize, u64), mut resumes: bool) -> Lane {
        let lanes = &mut self.idle().lanes;
        // A paste goes forwards. It may leave files out, or try the last one
        // again. Anything else is another paste.
        let mine = (0..lanes.len())
            .filter(|n| {
                let ended = lanes[*n].transfer.ended();
                lanes[*n].last <= entry && matches!(ended, None | Some(TransferEnd::LinkLost))
            })
            .max_by_key(|n| lanes[*n].last);
        if let Some(lane) = mine.map(|n| lanes.swap_remove(n)) {
            if lane.transfer.ended().is_none() {
                return lane;
            }
            resumes = true;
        }
        let (asks, asked) = mpsc::channel(ASKS);
        let (arrived, blocks) = mpsc::channel(WAITING);
        let transfer = Arc::new(Transfer::default());
        if resumes {
            transfer.move_to(entry, self.manifest.bytes_before(entry) + at);
        }
        (self.dial)(LaneTask {
            asked,
            arrived,
            transfer: Arc::clone(&transfer),
            resumes,
        });
        Lane {
            transfer,
            asks,
            blocks,
            next: None,
            block: VecDeque::new(),
            last: entry,
        }
    }
}

/// The reading end of a channel.
struct Lane {
    transfer: Arc<Transfer>,
    asks: mpsc::Sender<(usize, u64)>,
    blocks: mpsc::Receiver<TransferMessage>,
    /// The place the other PC sends from next, as far as we have read. `None`
    /// before the first request.
    next: Option<(usize, u64)>,
    /// What is left of the block that place lies in.
    block: VecDeque<u8>,
    /// The file last read.
    last: usize,
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.transfer.end(TransferEnd::GivenUp);
    }
}

impl Lane {
    /// Whether whoever reads on needs a new one: all of the copy has arrived,
    /// or it was given up after a long rest.
    fn is_over(&self) -> bool {
        let ended = self.transfer.ended();
        matches!(ended, Some(TransferEnd::Finished | TransferEnd::GivenUp))
    }

    /// Reads a file that is not at its end at `at`.
    fn read(
        &mut self,
        manifest: &Manifest,
        (entry, at): (usize, u64),
        size: u64,
        buf: &mut [u8],
    ) -> Result<usize, FileReadError> {
        self.last = entry;
        if self.next != Some((entry, at)) {
            self.next = Some((entry, at));
            self.block.clear();
            if self.asks.blocking_send((entry, at)).is_err() {
                return Err(self.over());
            }
        }
        loop {
            // At once, whatever is here already.
            if self.transfer.ended() == Some(TransferEnd::Cancelled) {
                return Err(self.over());
            }
            if !self.block.is_empty() {
                break;
            }
            match self.blocks.blocking_recv() {
                Some(TransferMessage::Block {
                    entry: of,
                    offset,
                    bytes,
                }) => {
                    // Others were on their way when we asked for this place.
                    if (of as usize, offset) == (entry, at) {
                        if bytes.len() as u64 > size - at {
                            return Err(self.broken());
                        }
                        self.block = bytes.into();
                    }
                }
                Some(TransferMessage::Failed { entry: of, why }) => {
                    if of as usize == entry {
                        self.transfer.note_failed();
                        self.go_on(manifest, entry + 1);
                        return Err(FileReadError::File(why));
                    }
                }
                Some(_) => return Err(self.broken()),
                None => return Err(self.over()),
            }
        }
        // Reading from memory cannot fail.
        let got = self.block.read(buf).unwrap_or(0);
        let now = at + got as u64;
        self.transfer
            .move_to(entry, manifest.bytes_before(entry) + now);
        if now == size {
            self.go_on(manifest, entry + 1);
        } else {
            self.next = Some((entry, now));
        }
        Ok(got)
    }

    /// The other PC goes on with the next file that has contents.
    fn go_on(&mut self, manifest: &Manifest, entry: usize) {
        self.next = manifest.file_from(entry).map(|next| (next, 0));
        if self.next.is_none() {
            self.transfer.end(TransferEnd::Finished);
        }
    }

    fn over(&self) -> FileReadError {
        // If it is not over yet, whoever dials has stopped.
        self.transfer.end(TransferEnd::Unreachable);
        FileReadError::Ended(self.transfer.ended().unwrap_or(TransferEnd::Unreachable))
    }

    fn broken(&self) -> FileReadError {
        self.transfer.end(TransferEnd::Broken);
        self.over()
    }
}

/// One file of a copy, read for one paste.
pub struct RemoteFile {
    files: Arc<RemoteFiles>,
    entry: usize,
    size: u64,
    lane: Option<Lane>,
}

impl fmt::Debug for RemoteFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteFile")
            .field("entry", &self.entry)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl RemoteFile {
    /// Its size in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Reads from `at` on into `buf` and returns how many bytes: what is
    /// here already, or else what comes next. 0 only at the end.
    pub fn read(&mut self, at: u64, buf: &mut [u8]) -> Result<usize, FileReadError> {
        if at >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let mut resumed = 0;
        loop {
            let mut lane = match self.lane.take().filter(|lane| !lane.is_over()) {
                Some(lane) => lane,
                None => self.files.lane((self.entry, at), resumed > 0),
            };
            lane.transfer.set_awaited(true);
            let got = lane.read(&self.files.manifest, (self.entry, at), self.size, buf);
            lane.transfer.set_awaited(false);
            match got {
                // Given up in this very moment: someone does read on.
                Err(FileReadError::Ended(TransferEnd::GivenUp)) => {}
                // It may come back, and then the file goes on from here.
                Err(FileReadError::Ended(TransferEnd::LinkLost)) if resumed < RESUMES => {
                    resumed += 1;
                    std::thread::sleep(RESUME_PAUSE);
                }
                got => {
                    self.lane = Some(lane);
                    return got;
                }
            }
        }
    }
}

impl Drop for RemoteFile {
    fn drop(&mut self) {
        // The paste goes on with the next file, or is told that it ended.
        if let Some(lane) = self.lane.take()
            && !lane.is_over()
        {
            self.files.idle().lanes.push(lane);
        }
    }
}

/// The network's end of one paste's channel, for [`fetch`].
pub struct LaneTask {
    asked: mpsc::Receiver<(usize, u64)>,
    arrived: mpsc::Sender<TransferMessage>,
    transfer: Arc<Transfer>,
    resumes: bool,
}

impl fmt::Debug for LaneTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LaneTask").finish_non_exhaustive()
    }
}

impl LaneTask {
    /// The transfer it is about.
    pub fn transfer(&self) -> &Arc<Transfer> {
        &self.transfer
    }

    /// Whether it takes up a transfer whose connection broke. It is worth
    /// waiting for that one to come back.
    pub fn resumes(&self) -> bool {
        self.resumes
    }
}

/// Brings the paste of `lane` what it asks for of the copy offered on `conn`
/// as `copy`. Returns when that transfer has ended.
pub async fn fetch(conn: PeerConnection, hello: Hello, copy: u64, lane: LaneTask) {
    let LaneTask {
        mut asked,
        arrived,
        transfer,
        ..
    } = lane;
    let opened = tokio::select! {
        how = transfer.wait() => Err(how),
        opened = open(&conn, &hello, copy) => opened,
    };
    match opened {
        Ok((mut tx, rx)) => {
            let how = tokio::select! {
                how = transfer.wait() => how,
                Err(how) = bring(&mut tx, rx, &mut asked, &arrived) => how,
            };
            // A paste that has got everything says so before it closes its
            // end, so its word counts, whichever of the two comes first here.
            transfer.end(how);
            if transfer.ended() == Some(TransferEnd::Finished) {
                let _ = tx.finish();
            } else {
                tx.cancel();
            }
        }
        // Before `arrived` goes: a paste that waits then sees why.
        Err(how) => transfer.end(how),
    }
}

async fn bring(
    tx: &mut TransferSender,
    mut rx: TransferReceiver,
    asked: &mut mpsc::Receiver<(usize, u64)>,
    arrived: &mpsc::Sender<TransferMessage>,
) -> Result<Infallible, TransferEnd> {
    let ask = async {
        while let Some((entry, offset)) = asked.recv().await {
            let entry = entry as u32;
            say(tx, &TransferMessage::Get { entry, offset }).await;
        }
        Err(TransferEnd::GivenUp)
    };
    // On its own, because a message half read is lost when the other side of
    // a `select!` wins.
    let take = async {
        loop {
            match rx.recv().await.map_err(|e| TransferEnd::of(&e))? {
                None | Some(TransferMessage::Gone) => return Err(TransferEnd::Gone),
                Some(message) => {
                    if arrived.send(message).await.is_err() {
                        return Err(TransferEnd::GivenUp);
                    }
                }
            }
        }
    };
    tokio::select! {
        ended = ask => ended,
        ended = take => ended,
    }
}

/// Gets the list of files of the copy offered on `conn` as `copy`.
pub async fn fetch_list(
    conn: &PeerConnection,
    hello: &Hello,
    copy: u64,
) -> Result<Manifest, TransferEnd> {
    let (mut tx, mut rx) = open(conn, hello, copy).await?;
    say(&mut tx, &TransferMessage::GetList).await;
    let mut manifest = Manifest::new();
    loop {
        let part = tokio::time::timeout(LIST_TIMEOUT, rx.recv()).await;
        let part = part.map_err(|_| TransferEnd::LinkLost)?;
        match part.map_err(|e| TransferEnd::of(&e))? {
            Some(TransferMessage::List {
                entries,
                more,
                left_out,
            }) if !(more && entries.is_empty()) => {
                for entry in entries {
                    manifest.push(entry).map_err(|_| TransferEnd::Broken)?;
                }
                manifest.leave_out(left_out);
                if !more {
                    return Ok(manifest);
                }
            }
            None | Some(TransferMessage::Gone) => return Err(TransferEnd::Gone),
            Some(_) => return Err(TransferEnd::Broken),
        }
    }
}

async fn open(
    conn: &PeerConnection,
    hello: &Hello,
    copy: u64,
) -> Result<(TransferSender, TransferReceiver), TransferEnd> {
    let opened = tokio::time::timeout(OPEN_TIMEOUT, conn.open_transfer(hello)).await;
    let opened = opened.map_err(|_| TransferEnd::LinkLost)?;
    let (mut tx, rx, _) = opened.map_err(|e| TransferEnd::of(&e))?;
    say(&mut tx, &TransferMessage::Open { copy }).await;
    Ok((tx, rx))
}

/// Sends `message`. A peer that does not take it has ended the channel; what
/// it says about that is read from the other direction.
async fn say(tx: &mut TransferSender, message: &TransferMessage) {
    if let Err(e) = tx.send(message).await {
        tracing::debug!(error = %e, "a request for files was not taken");
    }
}

#[cfg(test)]
impl LaneTask {
    /// Stands in for a peer that sends `message` and nothing else.
    pub(super) fn pretend(self, message: TransferMessage) {
        self.arrived.try_send(message).ok();
        // Keeps the channel open.
        std::mem::forget(self);
    }
}
