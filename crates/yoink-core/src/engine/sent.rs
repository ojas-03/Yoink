//! Files that are sent to another PC without anybody going there: dropped on Yoink's
//! window. The other PC is told their id, fetches them like any other copy, and puts
//! them into its Downloads folder.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use yoink_proto::{Capabilities, ControlMessage, DeviceId, Manifest};

use super::Engine;
use super::clipboard::Clip;
use super::files::{ClipFiles, FilesEvent, Reader, remove, report, store};
use crate::contract::{Notice, SendTrouble};
use crate::files::TransferEnd;

/// How long the other PC may take to fetch them, or to go on with that after its
/// connection broke.
const OFFERED_MS: u64 = 120_000;
/// So many may be on their way at once.
const MOST: usize = 32;
/// A name that is taken gets a number up to this one.
const LAST_NUMBER: u32 = 9_999;

/// Files on their way from here and to here.
#[derive(Default)]
pub(super) struct SentFiles {
    out: Vec<Out>,
    /// The lists of these are on their way.
    asked: Vec<(DeviceId, u64)>,
}

/// Files that another PC may fetch.
struct Out {
    to: DeviceId,
    clip: Arc<Clip>,
    /// When they were fetched last, engine clock, ms.
    at: u64,
}

impl SentFiles {
    pub(super) fn clip(&self, id: u64) -> Option<Arc<Clip>> {
        let mut out = self.out.iter();
        out.find(|out| out.clip.id == id)
            .map(|out| Arc::clone(&out.clip))
    }

    /// The files with this id, if they are for `peer` (I7).
    pub(super) fn offered_to(&self, peer: DeviceId, id: u64) -> Option<Arc<Clip>> {
        self.clip(id)
            .filter(|_| self.out.iter().any(|o| o.to == peer && o.clip.id == id))
    }
}

/// Out.
impl Engine {
    /// The user wants the PC `to` to have these files.
    pub(super) fn send_files(&mut self, to: DeviceId, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if let Err(why) = self.may_send_files(to) {
            return self.files_not_sent(to, why);
        }
        let clip = Clip::of_files(rand::random(), None, ClipFiles::here(paths));
        let clip = Arc::new(clip);
        let at = self.clock.now_ms();
        if self.sent.out.len() >= MOST {
            self.sent.out.remove(0);
        }
        self.sent.out.push(Out {
            to,
            clip: Arc::clone(&clip),
            at,
        });
        self.look_through(&clip, to);
    }

    fn may_send_files(&self, to: DeviceId) -> Result<(), SendTrouble> {
        if self.settings.sharing_paused {
            return Err(SendTrouble::Paused);
        }
        let session = self.sessions.get(&to);
        let session = session.ok_or(SendTrouble::Unreachable)?;
        if !session.capabilities.contains(Capabilities::SEND) {
            return Err(SendTrouble::OldVersion);
        }
        self.shares_files_with(to)
            .then_some(())
            .ok_or(SendTrouble::NotAllowed)
    }

    fn files_not_sent(&mut self, to: DeviceId, why: SendTrouble) {
        let peer_name = self.member_name(to).unwrap_or_default();
        self.raise(Notice::FilesNotSent { peer_name, why });
    }

    /// It is known now what they are, so the other PC can have them.
    pub(super) fn on_sent_files_found(&mut self, id: u64, offered: bool) {
        let Some(at) = self.sent.out.iter().position(|out| out.clip.id == id) else {
            return;
        };
        let to = self.sent.out[at].to;
        if offered {
            self.send_control(to, ControlMessage::TakeFiles { id });
        } else {
            self.sent.out.remove(at);
            self.files_not_sent(to, SendTrouble::NotReadable);
        }
    }

    /// `peer` does not take files from here.
    pub(super) fn on_files_refused(&mut self, peer: DeviceId, id: u64) {
        let before = self.sent.out.len();
        self.sent
            .out
            .retain(|out| out.to != peer || out.clip.id != id);
        if self.sent.out.len() < before {
            self.files_not_sent(peer, SendTrouble::Refused);
        }
    }

    /// Forgets those that nobody fetches any more.
    pub(super) fn sent_files_tick(&mut self) {
        let now = self.clock.now_ms();
        for out in std::mem::take(&mut self.sent.out) {
            let list = out.clip.files.as_ref().and_then(ClipFiles::list);
            let fetched = list.is_some_and(|list| self.files.is_sending(&list));
            let at = if fetched { now } else { out.at };
            if now - at < OFFERED_MS {
                self.sent.out.push(Out { at, ..out });
            }
        }
    }
}

/// In.
impl Engine {
    /// The user of `peer` wants this PC to have files.
    pub(super) fn on_take_files(&mut self, peer: DeviceId, id: u64) {
        if self.settings.sharing_paused || !self.shares_files_with(peer) {
            tracing::info!(peer = %peer.short_hex(), "files are not taken from that PC");
            return self.send_control(peer, ControlMessage::FilesRefused { id });
        }
        if self.sent.asked.len() < MOST {
            self.sent.asked.push((peer, id));
            self.ask_for_files(peer, id);
        }
    }

    /// The list came. `false` when it is about other files.
    pub(super) fn on_sent_files_listed(
        &mut self,
        peer: DeviceId,
        id: u64,
        result: &Result<Manifest, TransferEnd>,
    ) -> bool {
        let Some(at) = self.sent.asked.iter().position(|a| *a == (peer, id)) else {
            return false;
        };
        self.sent.asked.remove(at);
        let Some(list) = result.as_ref().ok().filter(|l| !l.entries().is_empty()) else {
            return true;
        };
        let count = list.files();
        let files = self.remote_files(peer, id, Arc::new(list.clone()), Reader::Paste);
        let folder = self.paths.downloads_dir.clone();
        let (net, rights) = (self.net_tx.clone(), Arc::clone(&self.rights));
        tokio::task::spawn_blocking(move || {
            // The user can make his own folder lead anywhere, so Yoink writes there with
            // his rights and not with its own.
            let saved = rights.with(|| save(&files, &folder, id));
            let result = saved.unwrap_or_else(|| Err(io::ErrorKind::PermissionDenied.into()));
            let saved = FilesEvent::Saved {
                peer,
                files: count,
                result,
            };
            report(&net, saved);
        });
        true
    }

    /// They are all there, or none of them is.
    pub(super) fn on_files_saved(
        &mut self,
        peer: DeviceId,
        files: usize,
        result: io::Result<Vec<PathBuf>>,
    ) {
        match result {
            Ok(there) => {
                tracing::info!(peer = %peer.short_hex(), files, "files from another PC are in the Downloads folder");
                let name = there.first().and_then(|path| path.file_name());
                let name = name.map(|name| name.to_string_lossy().into_owned());
                self.raise(Notice::FilesArrived {
                    peer_name: self.member_name(peer).unwrap_or_default(),
                    name: name.unwrap_or_default(),
                    files,
                });
            }
            // How far it got is told where copies are.
            Err(error) => {
                tracing::info!(peer = %peer.short_hex(), reason = %error.kind(), "files from another PC were not saved");
            }
        }
    }
}

/// Fetches `files` into `folder`, first out of the way and then all at once, so that
/// nobody finds half a file. Returns what is there now.
fn save(
    files: &Arc<crate::files::RemoteFiles>,
    folder: &Path,
    id: u64,
) -> io::Result<Vec<PathBuf>> {
    fs::create_dir_all(folder)?;
    let aside = folder.join(format!(".yoink-{id:016x}"));
    let never = AtomicBool::new(false);
    let there = store(files, &aside, &never).and_then(|top| {
        let moved = top.iter().map(|from| move_in(from, folder));
        moved.collect()
    });
    remove(&aside);
    there
}

/// Moves one file or folder into `folder`, with a number behind its name if that is
/// taken.
fn move_in(from: &Path, folder: &Path) -> io::Result<PathBuf> {
    let part = |part: Option<&std::ffi::OsStr>| part.map(|p| p.to_string_lossy().into_owned());
    let is_dir = from.is_dir();
    let whole = part(from.file_name()).unwrap_or_default();
    let (stem, end) = match (part(from.file_stem()), part(from.extension())) {
        (Some(stem), Some(end)) if !is_dir => (stem, format!(".{end}")),
        _ => (whole.clone(), String::new()),
    };
    for number in 1..=LAST_NUMBER {
        let to = match number {
            1 => folder.join(&whole),
            _ => folder.join(format!("{stem} ({number}){end}")),
        };
        // Whoever makes something with this name first has it.
        let ours = if is_dir {
            fs::create_dir(&to).and_then(|()| fs::remove_dir(&to))
        } else {
            File::create_new(&to).map(drop)
        };
        match ours {
            Ok(()) => return fs::rename(from, &to).map(|()| to),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}
