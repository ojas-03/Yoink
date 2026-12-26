//! Files on their way from one PC to another (phase-5 plan P5-T3).
//!
//! The PC that has the files offers them ([`OfferedFiles`]) and sends what
//! is asked for ([`serve`]). The PC they are pasted on reads them much like
//! local files ([`RemoteFiles`]), from threads that may wait, while a task
//! brings the contents ([`fetch`]). Every paste has a channel of its own.
//!
//! A [`Transfer`] says how far one paste is and how it ended. Whoever ends
//! it, the tasks and threads at work on it stop.

mod remote;
mod serve;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use tokio::sync::watch;
use yoink_net::TransportError;

pub use remote::{FileReadError, LaneTask, RemoteFile, RemoteFiles, fetch, fetch_list};
pub use serve::{OfferedFiles, opened, serve};

/// How a transfer ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the transfer has ended: {self:?}")]
pub enum TransferEnd {
    /// All of it has arrived, or been sent.
    Finished,
    /// Cancelled on this PC.
    Cancelled,
    /// Cancelled or given up on the other PC.
    EndedThere,
    /// The program that pasted here gave up before the end, or has not read
    /// on for long. If it does after all, that is a new transfer.
    GivenUp,
    /// The connection between the PCs broke. A paste goes on when it comes
    /// back.
    LinkLost,
    /// The other PC is not connected, or did not come back in time.
    Unreachable,
    /// The other PC no longer offers these files.
    Gone,
    /// The other PC did not keep to the protocol.
    Broken,
}

impl TransferEnd {
    /// The end that `error` on a transfer's channel means.
    fn of(error: &TransportError) -> Self {
        match error {
            TransportError::Connection(_) => Self::LinkLost,
            TransportError::Cancelled | TransportError::Stream(_) => Self::EndedThere,
            _ => Self::Broken,
        }
    }
}

/// One paste, seen from the PC that sends or the one that receives.
#[derive(Debug)]
pub struct Transfer {
    entry: AtomicUsize,
    done: AtomicU64,
    failed: AtomicUsize,
    awaited: AtomicBool,
    end: watch::Sender<Option<TransferEnd>>,
}

impl Default for Transfer {
    fn default() -> Self {
        Self {
            entry: AtomicUsize::new(0),
            done: AtomicU64::new(0),
            failed: AtomicUsize::new(0),
            awaited: AtomicBool::new(false),
            end: watch::Sender::new(None),
        }
    }
}

impl Transfer {
    /// The place in the list of the file at work, and how many bytes of the
    /// whole copy lie behind.
    pub fn at(&self) -> (usize, u64) {
        let done = self.done.load(Ordering::Relaxed);
        (self.entry.load(Ordering::Relaxed), done)
    }

    /// How many files could not be had.
    pub fn failed(&self) -> usize {
        self.failed.load(Ordering::Relaxed)
    }

    /// Whether the program that pastes waits for contents right now.
    pub fn is_awaited(&self) -> bool {
        self.awaited.load(Ordering::Relaxed)
    }

    fn set_awaited(&self, now: bool) {
        self.awaited.store(now, Ordering::Relaxed);
    }

    /// Ends it, unless it has ended already.
    pub fn end(&self, how: TransferEnd) {
        self.end.send_if_modified(|end| {
            let first = end.is_none();
            end.get_or_insert(how);
            first
        });
    }

    /// How it ended, or `None` while it runs.
    pub fn ended(&self) -> Option<TransferEnd> {
        *self.end.borrow()
    }

    /// Waits for the end.
    pub async fn wait(&self) -> TransferEnd {
        let mut end = self.end.subscribe();
        let ended = end.wait_for(Option::is_some).await;
        // The sender is `self`, so waiting cannot fail.
        ended
            .ok()
            .and_then(|end| *end)
            .unwrap_or(TransferEnd::Broken)
    }

    fn move_to(&self, entry: usize, done: u64) {
        self.entry.store(entry, Ordering::Relaxed);
        self.done.store(done, Ordering::Relaxed);
    }

    fn note_failed(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }
}
