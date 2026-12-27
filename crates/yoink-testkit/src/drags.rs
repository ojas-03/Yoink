//! A fake [`FileDrags`]: tests say what a program drags, and look at what is
//! carried on.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use yoink_layout::PxPoint;
use yoink_platform::{ClipboardFiles, DragEvent, FileDrags};

/// A drag that goes on here.
#[derive(Debug, Clone)]
pub struct CarriedHere {
    /// Its number.
    pub number: u64,
    /// The files as they were at its start.
    pub files: ClipboardFiles,
    /// The same files on this PC, once they are.
    pub fetched: Option<Vec<PathBuf>>,
}

#[derive(Debug, Default)]
struct State {
    dragged: Option<Vec<PathBuf>>,
    stuck: bool,
    /// A drag that goes on here takes a while to begin.
    slow: bool,
    asks: Arc<AtomicU32>,
    taken: Vec<PxPoint>,
    carried: Option<CarriedHere>,
    cancels: u32,
}

/// A fake [`FileDrags`]. `Arc`-shared, so a clone kept by the test observes
/// and scripts the engine's copy.
#[derive(Debug, Clone)]
pub struct FakeDrags {
    state: Arc<Mutex<State>>,
    tx: async_channel::Sender<DragEvent>,
    rx: async_channel::Receiver<DragEvent>,
}

impl Default for FakeDrags {
    fn default() -> Self {
        let (tx, rx) = async_channel::unbounded();
        Self {
            state: Arc::default(),
            tx,
            rx,
        }
    }
}

impl FakeDrags {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A program drags these files, or with none of them something else.
    pub fn drag(&self, files: Vec<PathBuf>) {
        self.state().dragged = Some(files);
    }

    /// The program lets go by itself.
    pub fn stop_dragging(&self) {
        self.state().dragged = None;
    }

    /// From now on a drag that is to be taken is not over for a while.
    pub fn answer_late(&self) {
        self.state().stuck = true;
    }

    /// Now it is.
    pub fn answer_now(&self) {
        self.state().stuck = false;
        let files = self.state().dragged.take().unwrap_or_default();
        let _ = self.tx.try_send(DragEvent::Taken(files));
    }

    /// From now on a drag that goes on here takes a while to begin.
    pub fn begin_late(&self) {
        self.state().slow = true;
    }

    /// Now it does.
    pub fn begin_now(&self) {
        let mut state = self.state();
        state.slow = false;
        if let Some(carried) = &state.carried {
            let _ = self.tx.try_send(DragEvent::Begun(carried.number));
        }
    }

    /// How often it was asked whether something is dragged.
    pub fn asks(&self) -> u32 {
        self.state().asks.load(Ordering::SeqCst)
    }

    /// Where drags were taken, in order.
    pub fn taken(&self) -> Vec<PxPoint> {
        self.state().taken.clone()
    }

    /// The drag that goes on here, if one does.
    pub fn carried(&self) -> Option<CarriedHere> {
        self.state().carried.clone()
    }

    /// Calls of [`FileDrags::cancel`] so far.
    pub fn cancels(&self) -> u32 {
        self.state().cancels
    }
}

impl FileDrags for FakeDrags {
    fn dragging(&self) -> bool {
        let state = self.state();
        state.asks.fetch_add(1, Ordering::SeqCst);
        state.dragged.is_some() || state.carried.is_some()
    }

    fn take(&self, at: PxPoint) -> bool {
        let mut state = self.state();
        if state.dragged.is_none() {
            return false;
        }
        state.taken.push(at);
        let stuck = state.stuck;
        drop(state);
        if !stuck {
            self.answer_now();
        }
        true
    }

    fn carry(&self, number: u64, files: ClipboardFiles) {
        let mut state = self.state();
        state.carried = Some(CarriedHere {
            number,
            files,
            fetched: None,
        });
        if !state.slow {
            let _ = self.tx.try_send(DragEvent::Begun(number));
        }
    }

    fn fetched(&self, number: u64, files: Vec<PathBuf>) {
        if let Some(carried) = &mut self.state().carried
            && carried.number == number
        {
            carried.fetched = Some(files);
        }
    }

    fn cancel(&self) {
        let mut state = self.state();
        state.carried = None;
        state.cancels += 1;
    }

    fn events(&self) -> async_channel::Receiver<DragEvent> {
        self.rx.clone()
    }
}
