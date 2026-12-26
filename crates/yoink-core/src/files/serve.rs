//! The PC that has the files.

use std::convert::Infallible;
use std::fmt;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use yoink_net::{TransferReceiver, TransferSender};
use yoink_platform::{FoundFiles, UserRights, file_time};
use yoink_proto::{FILE_BLOCK_BYTES, FileEntry, FileTrouble, Manifest, TransferMessage};

use super::{FileReadError, RemoteFile, RemoteFiles, Transfer, TransferEnd};

/// Blocks read ahead of the network.
const READ_AHEAD: usize = 4;
/// Requests waiting while a message goes out.
const ASKS: usize = 4;
/// How long a peer may take to say what its channel is about.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The files of one copy made on this PC, as they were when they were
/// copied.
pub struct OfferedFiles {
    manifest: Arc<Manifest>,
    sources: Sources,
}

/// Where offered files are.
enum Sources {
    /// On this PC, one path for each entry, and the rights to open them
    /// with.
    Here(Vec<PathBuf>, Arc<dyn UserRights>),
    /// On yet another one: they only pass through.
    Away(Arc<RemoteFiles>),
}

impl fmt::Debug for OfferedFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OfferedFiles")
            .field("manifest", &self.manifest)
            .finish_non_exhaustive()
    }
}

impl OfferedFiles {
    /// Offers what was `found`, without what another PC could not create.
    /// The files are opened with `rights`.
    pub fn new(found: FoundFiles, rights: Arc<dyn UserRights>) -> Self {
        let mut manifest = Manifest::new();
        let mut sources = Vec::with_capacity(found.files.len());
        let mut left_out = found.links + found.unreadable + found.unnamed;
        for file in found.files {
            let entry = FileEntry {
                path: file.path,
                size: file.size,
                modified: file.modified,
                dir: file.dir,
                zone: file.zone,
            };
            match manifest.push(entry) {
                Ok(()) => sources.push(file.source),
                Err(_) => left_out += 1,
            }
        }
        manifest.leave_out(left_out.try_into().unwrap_or(u32::MAX));
        Self {
            manifest: Arc::new(manifest),
            sources: Sources::Here(sources, rights),
        }
    }

    /// Passes on files that are on another PC.
    pub fn relay(files: Arc<RemoteFiles>) -> Self {
        Self {
            manifest: Arc::clone(files.manifest()),
            sources: Sources::Away(files),
        }
    }

    /// The same for one channel. Files that only pass through come over a
    /// channel that ends with it.
    fn for_a_channel(self: Arc<Self>) -> Arc<Self> {
        match &self.sources {
            Sources::Here(..) => self,
            Sources::Away(files) => Arc::new(Self::relay(files.fork())),
        }
    }

    /// The list of files and folders.
    pub fn manifest(&self) -> &Arc<Manifest> {
        &self.manifest
    }

    /// Sends the contents of all files from a place on to `out`, until
    /// nobody takes them any more. Reads from disk.
    fn read_from(&self, first: usize, offset: u64, out: &mpsc::Sender<Step>) {
        let mut next = self.manifest.file_from(first);
        while let Some(entry) = next {
            let from = if entry == first { offset } else { 0 };
            match self.read_file(entry, from, out) {
                Ok(true) => {}
                Ok(false) => return,
                Err(Trouble::File(why)) => {
                    let entry = entry as u32;
                    let failed = TransferMessage::Failed { entry, why };
                    if out.blocking_send(Ok(failed)).is_err() {
                        return;
                    }
                }
                Err(Trouble::All(how)) => {
                    let _ = out.blocking_send(Err(how));
                    return;
                }
            }
            next = self.manifest.file_from(entry + 1);
        }
    }

    /// Sends one file from `at` on. `false` when nobody takes it any more.
    fn read_file(
        &self,
        entry: usize,
        mut at: u64,
        out: &mpsc::Sender<Step>,
    ) -> Result<bool, Trouble> {
        let wanted = self.manifest.entries().get(entry);
        let wanted = wanted.ok_or(FileTrouble::Unreadable)?;
        let mut file: Box<dyn Source> = match &self.sources {
            Sources::Here(paths, rights) => {
                let path = paths.get(entry).ok_or(FileTrouble::Unreadable)?;
                let opened = rights.with(|| Copied::open(path, wanted, at));
                Box::new(opened.unwrap_or(Err(FileTrouble::Unreadable))?)
            }
            Sources::Away(files) => Box::new(files.open(entry).map_err(Trouble::All)?),
        };
        while at < wanted.size {
            let len = (wanted.size - at).min(FILE_BLOCK_BYTES as u64);
            let mut bytes = vec![0; len as usize];
            file.fill(at, &mut bytes, at + len == wanted.size)?;
            let block = TransferMessage::Block {
                entry: entry as u32,
                offset: at,
                bytes,
            };
            if out.blocking_send(Ok(block)).is_err() {
                return Ok(false);
            }
            at += len;
        }
        Ok(true)
    }
}

/// What the reading thread hands on, or why it has stopped.
type Step = Result<TransferMessage, TransferEnd>;

/// Why a file is not sent.
enum Trouble {
    /// It cannot be had.
    File(FileTrouble),
    /// None can any more: the PC they come from no longer sends them.
    All(TransferEnd),
}

impl From<FileTrouble> for Trouble {
    fn from(why: FileTrouble) -> Self {
        Self::File(why)
    }
}

/// A file to send, read from front to back.
trait Source {
    /// Fills `buf` from `at` on, up to the end of the file if `last`.
    fn fill(&mut self, at: u64, buf: &mut [u8], last: bool) -> Result<(), Trouble>;
}

/// A file on this PC, sent only while it is the one that was copied.
struct Copied {
    file: File,
    size: u64,
    modified: u64,
}

impl Copied {
    fn open(path: &Path, wanted: &FileEntry, at: u64) -> Result<Self, FileTrouble> {
        let mut file = File::open(path).map_err(|_| FileTrouble::Unreadable)?;
        let start = file.seek(SeekFrom::Start(at));
        start.map_err(|_| FileTrouble::Unreadable)?;
        let copied = Self {
            file,
            size: wanted.size,
            modified: wanted.modified,
        };
        copied.check()?;
        Ok(copied)
    }

    fn check(&self) -> Result<(), FileTrouble> {
        let same = self.file.metadata().is_ok_and(|meta| {
            meta.is_file() && meta.len() == self.size && file_time(&meta) == self.modified
        });
        same.then_some(()).ok_or(FileTrouble::Changed)
    }
}

impl Source for Copied {
    fn fill(&mut self, _: u64, buf: &mut [u8], last: bool) -> Result<(), Trouble> {
        self.file.read_exact(buf).map_err(|e| match e.kind() {
            ErrorKind::UnexpectedEof => FileTrouble::Changed,
            _ => FileTrouble::Unreadable,
        })?;
        // The last block makes the file complete over there, so it only goes
        // out if the file is still the same.
        if last {
            self.check()?;
        }
        Ok(())
    }
}

impl Source for RemoteFile {
    fn fill(&mut self, at: u64, buf: &mut [u8], _: bool) -> Result<(), Trouble> {
        let mut read = 0;
        while read < buf.len() {
            match self.read(at + read as u64, &mut buf[read..]) {
                Ok(0) => return Err(FileTrouble::Changed.into()),
                Ok(got) => read += got,
                Err(FileReadError::File(why)) => return Err(why.into()),
                Err(FileReadError::Ended(how)) => return Err(Trouble::All(how)),
            }
        }
        Ok(())
    }
}

/// Which copy the peer opened its channel for; `None` when it does not
/// say.
pub async fn opened(rx: &mut TransferReceiver) -> Option<u64> {
    match tokio::time::timeout(OPEN_TIMEOUT, rx.recv()).await {
        Ok(Ok(Some(TransferMessage::Open { copy }))) => Some(copy),
        _ => None,
    }
}

/// Sends the peer what it asks for of `files`, until it closes the channel
/// or `transfer` is ended.
pub async fn serve(
    files: Arc<OfferedFiles>,
    mut tx: TransferSender,
    rx: TransferReceiver,
    transfer: Arc<Transfer>,
) {
    tx.go_last();
    let files = files.for_a_channel();
    let how = tokio::select! {
        how = transfer.wait() => how,
        how = answer(&files, &mut tx, rx, &transfer) => how,
    };
    transfer.end(how);
    if transfer.ended() == Some(TransferEnd::Finished) {
        let _ = tx.finish();
    } else {
        tx.cancel();
    }
}

async fn answer(
    files: &Arc<OfferedFiles>,
    tx: &mut TransferSender,
    mut rx: TransferReceiver,
    transfer: &Transfer,
) -> TransferEnd {
    let (asked, asks) = mpsc::channel(ASKS);
    // On its own, because a message half read is lost when the other side
    // of a `select!` wins.
    let listen = async {
        loop {
            match rx.recv().await {
                Ok(Some(ask)) => {
                    if asked.send(ask).await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                // It has got what it wanted.
                Ok(None) => return TransferEnd::Finished,
                Err(e) => return TransferEnd::of(&e),
            }
        }
    };
    tokio::select! {
        how = listen => how,
        Err(how) = reply(files, tx, asks, transfer) => how,
    }
}

/// Sends what is asked for until something ends it.
async fn reply(
    files: &Arc<OfferedFiles>,
    tx: &mut TransferSender,
    mut asks: mpsc::Receiver<TransferMessage>,
    transfer: &Transfer,
) -> Result<Infallible, TransferEnd> {
    let mut reading = Reading::default();
    loop {
        // What is asked for goes before the rest of what was.
        let message = tokio::select! {
            biased;
            Some(ask) = asks.recv() => match ask {
                TransferMessage::GetList => {
                    send_list(files, tx).await?;
                    continue;
                }
                TransferMessage::Get { entry, offset } => {
                    reading.start(files, entry as usize, offset).await?;
                    continue;
                }
                _ => return Err(TransferEnd::Broken),
            },
            step = reading.next() => step?,
        };
        tx.send(&message).await.map_err(|e| TransferEnd::of(&e))?;
        let before = |entry: usize| files.manifest.bytes_before(entry);
        match message {
            TransferMessage::Block {
                entry,
                offset,
                bytes,
            } => {
                let entry = entry as usize;
                transfer.move_to(entry, before(entry) + offset + bytes.len() as u64);
            }
            TransferMessage::Failed { entry, .. } => {
                let entry = entry as usize;
                transfer.note_failed();
                transfer.move_to(entry, before(entry + 1));
            }
            _ => {}
        }
    }
}

async fn send_list(files: &OfferedFiles, tx: &mut TransferSender) -> Result<(), TransferEnd> {
    let mut parts = files.manifest.parts().peekable();
    while let Some(part) = parts.next() {
        let more = parts.peek().is_some();
        let list = TransferMessage::List {
            entries: part.to_vec(),
            more,
            left_out: if more {
                0
            } else {
                files.manifest.left_out() as u32
            },
        };
        tx.send(&list).await.map_err(|e| TransferEnd::of(&e))?;
    }
    Ok(())
}

/// The thread that reads files for one channel, at most one at a time.
#[derive(Default)]
struct Reading(Option<(mpsc::Receiver<Step>, JoinHandle<()>)>);

impl Reading {
    /// Reads from another place on.
    async fn start(
        &mut self,
        files: &Arc<OfferedFiles>,
        entry: usize,
        offset: u64,
    ) -> Result<(), TransferEnd> {
        let wanted = files.manifest.entries().get(entry);
        if wanted.is_none_or(|wanted| offset > wanted.size) {
            return Err(TransferEnd::Broken);
        }
        if let Some((blocks, thread)) = self.0.take() {
            drop(blocks);
            let _ = thread.await;
        }
        let (out, blocks) = mpsc::channel(READ_AHEAD);
        let files = Arc::clone(files);
        let thread = tokio::task::spawn_blocking(move || files.read_from(entry, offset, &out));
        self.0 = Some((blocks, thread));
        Ok(())
    }

    /// The next message; waits for good when there is nothing to read.
    async fn next(&mut self) -> Step {
        if let Some((blocks, _)) = &mut self.0
            && let Some(step) = blocks.recv().await
        {
            return step;
        }
        std::future::pending().await
    }
}
