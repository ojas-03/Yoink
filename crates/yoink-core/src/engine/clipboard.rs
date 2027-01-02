//! Clipboard sync policy (phase-4 plan P4-T3, ADR 0015): the clipboard
//! follows the cursor, never the room (assumption A3).
//!
//! **Per person (ADR 0017).** Windows has one clipboard per PC, people
//! have one each. This PC keeps a [`Slot`] for its own user and for every
//! visitor, and shows the one of whoever holds the floor.
//!
//! **Out.** A copy belongs to whoever made it and goes to that person's
//! own PC. Crossing into another PC carries the user's own clipboard
//! along. Never when the copy is marked private, too large, or sharing
//! with that peer is off.
//!
//! **In.** A peer's offer names formats and sizes; short text rides
//! along. Everything else is fetched at once, and until it is here that
//! person's clipboard is empty: a paste must not produce the previous
//! picture. If they copied something in the meantime, that wins.
//!
//! **Serving (I7).** What is offered is a snapshot, and only that is
//! served: to the peer it was offered to, by its unguessable id, for
//! [`SERVE_AFTER_MS`] past the last session with that peer. Going home
//! right after copying therefore loses nothing.
//!
//! **Files (ADR 0018).** They are only announced: the PC that gets an offer
//! fetches the list instead of a payload, and `files` does the rest. Such an
//! offer stands until something newer is copied.
//!
//! **Echo.** The platform tells our own writes from a user's copy, and a
//! copy only ever goes to its owner's PC, so none can bounce.
//!
//! I6: no content is logged; the [`ShareRecord`] feed carries format ids
//! and sizes only.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use yoink_platform::{
    Clipboard, ClipboardChange, ClipboardContent, ClipboardError, ClipboardFiles, ClipboardFormat,
    ClipboardSnapshot, ClipboardWrite, ClipboardWritten, KeptClipboard,
};
use yoink_proto::{
    CLIPBOARD_FETCH_MAX, CLIPBOARD_FILES, CLIPBOARD_OFFER_YOURS, CLIPBOARD_TEXT_INLINE_MAX,
    Capabilities, ClipboardText, ControlMessage, DeviceId, Manifest,
};

use super::Engine;
use super::files::ClipFiles;
use super::net::{self, NetEvent};
use crate::contract::{MAX_ACTIVITY, Notice, ShareDirection, ShareKind, ShareRecord};
use crate::control::ControlPhase;
use crate::files::TransferEnd;

/// How long an offer stays fetchable after the last session with its
/// peer ended.
const SERVE_AFTER_MS: u64 = 30_000;
/// A copy made here this soon after a peer's cursor left still belongs
/// to its visit: a screenshot reaches the clipboard a moment after the
/// click that took it.
const LATE_COPY_MS: u64 = 3_000;
/// Offers are accepted this long after a session: [`LATE_COPY_MS`] plus
/// the time to read and encode a large picture.
const LATE_OFFER_MS: u64 = 15_000;
/// How long the fetches of one offer may take, plus
/// [`FETCH_PER_MIB_MS`]. No app waits on them, so slow Wi-Fi gets time.
const FETCH_BASE_MS: u64 = 10_000;
/// See [`FETCH_BASE_MS`].
const FETCH_PER_MIB_MS: u64 = 3_000;
/// How long the list of files may take: a peer may have to look through
/// thousands of them first.
const LIST_MS: u64 = 60_000;
/// Programs announce one copy up to six times, most of them within
/// milliseconds. Waiting this long before reading makes that one offer.
const SETTLE: Duration = Duration::from_millis(60);
/// The same content copied again this soon is not a new copy: a program
/// finishing its own, or a clipboard manager putting back what a peer
/// sent.
const REWRITE_MS: u64 = 3_000;
/// How long shutdown waits for the worker to put the clipboard in order.
const WORKER_EXIT: Duration = Duration::from_secs(3);

/// One clipboard call run on the [`ClipWorker`] thread.
type ClipJob = Box<dyn FnOnce(&dyn Clipboard) + Send>;

/// Owns the platform clipboard on its own thread and runs every call
/// there in order: a clipboard another app holds open (bounded retries)
/// or a multi-MiB read must never park the engine loop, which also
/// carries the cursor (alpha build 18: the cursor dropped to 20–30 fps
/// while the clipboard was busy). Results come back as [`NetEvent`]s;
/// FIFO keeps latest-wins for writes. Dropping it waits, briefly, until
/// the clipboard is dropped too, which removes received files (I10).
pub(super) struct ClipWorker {
    /// `None` only while dropping.
    jobs: Option<mpsc::Sender<ClipJob>>,
    /// Disconnects once the thread has dropped the clipboard.
    ended: mpsc::Receiver<()>,
}

impl ClipWorker {
    /// Moves `clip` onto a new worker thread.
    pub(super) fn spawn(clip: Box<dyn Clipboard>) -> Self {
        let (jobs, queue) = mpsc::channel::<ClipJob>();
        let (end, ended) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("yoink-clipboard-jobs".to_string())
            .spawn(move || {
                while let Ok(job) = queue.recv() {
                    job(clip.as_ref());
                }
                drop(clip);
                drop(end);
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "clipboard worker could not start; sharing is off");
        }
        Self {
            jobs: Some(jobs),
            ended,
        }
    }

    /// Queues `job`; a gone worker drops it (sharing simply stops).
    fn run(&self, job: impl FnOnce(&dyn Clipboard) + Send + 'static) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Box::new(job));
        }
    }
}

impl Drop for ClipWorker {
    fn drop(&mut self) {
        self.jobs = None;
        let _ = self.ended.recv_timeout(WORKER_EXIT);
    }
}

/// One copy: what a clipboard held at one moment. It keeps its id on
/// every PC it travels to.
pub(super) struct Clip {
    /// Unguessable; what fetches name.
    pub(super) id: u64,
    /// The peer it came from; `None` when it was made here.
    pub(super) from: Option<DeviceId>,
    /// Payloads in the order the copying app placed them.
    formats: Vec<(ClipboardFormat, Vec<u8>)>,
    /// Copied files and folders.
    pub(super) files: Option<ClipFiles>,
}

impl Clip {
    /// Nothing but files.
    pub(super) fn of_files(id: u64, from: Option<DeviceId>, files: ClipFiles) -> Self {
        Self {
            id,
            from,
            formats: Vec::new(),
            files: Some(files),
        }
    }

    /// `(wire format id, byte size)` pairs: what offers advertise and
    /// what may be logged.
    fn sizes(&self) -> Vec<(u8, u64)> {
        let formats = self.formats.iter();
        let formats = formats.map(|(format, bytes)| (format.wire_id(), bytes.len() as u64));
        let files = self.files.as_ref();
        let files = files.map(|files| (CLIPBOARD_FILES, files.bytes()));
        formats.chain(files).collect()
    }

    /// The payload of wire format `wire`.
    pub(super) fn payload(&self, wire: u8) -> Option<&Vec<u8>> {
        self.formats
            .iter()
            .find(|(format, _)| format.wire_id() == wire)
            .map(|(_, bytes)| bytes)
    }

    /// Whether `snapshot` is this copy again, perhaps with some formats
    /// left out.
    fn covers(&self, snapshot: &ClipboardSnapshot) -> bool {
        let files = || self.files.as_ref().and_then(ClipFiles::paths);
        snapshot.formats.iter().all(|f| self.formats.contains(f))
            && (snapshot.files.is_empty() || files().is_some_and(|f| f == snapshot.files))
    }

    /// What to put on the clipboard for it.
    fn content(&self) -> ClipboardContent {
        match &self.files {
            Some(files) => ClipboardContent::Files(files.shown(), self.formats.clone()),
            None => ClipboardContent::Formats(self.formats.clone()),
        }
    }

    /// Its files are on the PC it came from.
    fn files_away(&self) -> bool {
        let files = self.files.as_ref();
        files.is_some_and(|files| matches!(files.shown(), ClipboardFiles::Away(_)))
    }
}

/// Whose clipboard: a visitor's, or with `None` this PC's own user's.
type Person = Option<DeviceId>;

/// What one person's clipboard holds, as far as sharing goes.
#[derive(Default)]
enum Holding {
    /// A copy nobody has looked at yet. It exists only on the Windows
    /// clipboard.
    Unread,
    /// This copy.
    Clip(Arc<Clip>),
    /// A copy on its way here, and what of it can be pasted already.
    Arriving(Vec<(ClipboardFormat, Vec<u8>)>),
    /// Nothing that may be shared.
    #[default]
    Nothing,
}

/// One person's clipboard on this PC (ADR 0017).
#[derive(Default)]
struct Slot {
    holding: Holding,
    /// All formats of the user's own copy, while someone else's content
    /// is on the Windows clipboard.
    kept: Option<KeptClipboard>,
    /// Changes with every new content.
    version: u64,
}

/// The newest offer made to one peer: all it may fetch (I7).
struct Offer {
    clip: Arc<Clip>,
    /// The session it went out under.
    session: Option<u32>,
}

/// A read running on the worker.
struct Reading {
    /// Whose copy it is.
    person: Person,
    /// Who the copy goes to.
    audience: BTreeSet<DeviceId>,
    /// The clipboard changed again since the read was asked for.
    again: bool,
    /// What `person` had before this copy.
    prior: Option<Slot>,
    /// The version of `person`'s clipboard being read.
    version: u64,
}

/// A copy on its way here from a peer.
struct Incoming {
    peer: DeviceId,
    id: u64,
    /// The offered formats we carry, with what has arrived so far.
    formats: Vec<(ClipboardFormat, Option<Vec<u8>>)>,
    /// The offered files, once their list is here.
    files: Option<ClipFiles>,
    /// Wire ids of the fetches still out.
    waiting: BTreeSet<u8>,
    /// When the fetches give up (engine clock ms).
    deadline_ms: u64,
}

/// When we last had a session with a peer (engine clock ms), and the
/// session's tag.
#[derive(Default)]
struct Contact {
    /// Our cursor was there.
    out: Option<(u64, u32)>,
    /// Its cursor was here.
    inside: Option<(u64, u32)>,
}

/// Whether `contact` lies at most `span` before `now`.
fn within(contact: Option<(u64, u32)>, span: u64, now: u64) -> bool {
    contact.is_some_and(|(at, _)| now.saturating_sub(at) <= span)
}

/// The live sessions with peers we share the clipboard with, each with
/// its tag.
#[derive(Default)]
struct Legs {
    /// The PC our cursor is on.
    out: Option<(DeviceId, u32)>,
    /// The PCs whose cursors are here.
    inside: Vec<(DeviceId, u32)>,
}

/// A finished read, reported back to the engine.
pub(super) struct ReadDone {
    /// The snapshot, or why there is none and the sequence number that
    /// goes for.
    result: Result<ClipboardSnapshot, (ClipboardError, u64)>,
}

/// A finished write, reported back to the engine.
pub(super) struct WriteDone {
    person: Person,
    version: u64,
    /// The version of the user's own content it displaced.
    own: u64,
    result: Result<ClipboardWritten, ClipboardError>,
}

/// Clipboard sharing state: the worker owning the platform clipboard
/// plus the book-keeping.
#[derive(Default)]
pub(super) struct ClipboardSync {
    /// The platform clipboard's worker; `None` shares nothing.
    pub(super) worker: Option<ClipWorker>,
    /// Everyone's clipboard. The user's own is always there after
    /// [`Self::new`].
    slots: HashMap<Person, Slot>,
    /// Whose content is on the Windows clipboard, and which version.
    on_os: (Person, u64),
    /// An app put it there, not we.
    foreign: bool,
    /// The last version given out.
    versions: u64,
    /// Who last did something here that can copy.
    actor: Person,
    /// The clipboard's sequence number when its content was last known.
    seq: u64,
    /// The newest change that was not ours.
    changed_seq: u64,
    /// The copy last read or written here, whose it is, and when.
    latest: Option<(Arc<Clip>, Person, u64)>,
    /// The read on the worker.
    reading: Option<Reading>,
    /// A write is on the worker.
    writing: bool,
    /// The newest offer to each peer, one per person it can be for: the
    /// peer's user (`true`) or ours, who is visiting there.
    offers: HashMap<(DeviceId, bool), Offer>,
    /// The copies being fetched.
    incoming: HashMap<Person, Incoming>,
    /// Peers we have had sessions with lately.
    contacts: HashMap<DeviceId, Contact>,
    /// The last copy of each visitor: it need not travel again.
    seen: HashMap<DeviceId, Arc<Clip>>,
    /// The leg the clipboard was last carried on.
    carried: Option<(DeviceId, u32)>,
}

impl ClipboardSync {
    /// Shares the clipboard `worker` owns; it holds something unknown.
    pub(super) fn new(worker: ClipWorker) -> Self {
        let own = Slot {
            holding: Holding::Unread,
            ..Slot::default()
        };
        Self {
            worker: Some(worker),
            slots: HashMap::from([(None, own)]),
            foreign: true,
            ..Self::default()
        }
    }

    /// Gives `person` new content; returns what was there.
    fn put(&mut self, person: Person, holding: Holding) -> Option<Slot> {
        self.versions += 1;
        let slot = Slot {
            holding,
            kept: None,
            version: self.versions,
        };
        self.slots.insert(person, slot)
    }

    /// The copy with this id, wherever it is still in use.
    pub(super) fn clip(&self, id: u64) -> Option<Arc<Clip>> {
        let held = self.slots.values().filter_map(|slot| match &slot.holding {
            Holding::Clip(clip) => Some(clip),
            _ => None,
        });
        held.chain(self.offers.values().map(|offer| &offer.clip))
            .find(|clip| clip.id == id)
            .cloned()
    }

    /// The copy with this id, if it is on offer to `peer`.
    pub(super) fn offered_to(&self, peer: DeviceId, id: u64) -> Option<Arc<Clip>> {
        let offers = [true, false].map(|yours| self.offers.get(&(peer, yours)));
        let mut clips = offers.into_iter().flatten().map(|offer| &offer.clip);
        clips.find(|clip| clip.id == id).cloned()
    }

    /// The copy with this id is to be put on the clipboard anew where it is
    /// shown.
    pub(super) fn changed(&mut self, id: u64) {
        for slot in self.slots.values_mut() {
            if matches!(&slot.holding, Holding::Clip(clip) if clip.id == id) {
                self.versions += 1;
                slot.version = self.versions;
            }
        }
    }

    /// Our own user works in a window of `peer`: what is copied there may be
    /// his, also before `peer` has said that it takes him for a visitor.
    pub(super) fn worked_there(&mut self, peer: DeviceId, now: u64) {
        let out = &mut self.contacts.entry(peer).or_default().out;
        let session = out.map_or(0, |(_, session)| session);
        *out = Some((now, session));
    }

    /// Whether the Windows clipboard holds `person`'s newest content.
    fn shows(&self, person: Person) -> bool {
        self.on_os.0 == person
            && self
                .slots
                .get(&person)
                .is_some_and(|slot| slot.version == self.on_os.1)
    }
}

/// Who shares, and the clock.
impl Engine {
    /// Whether the user shares the clipboard with `peer`, connected or not:
    /// switched on, not paused, and allowed for that device (default on,
    /// spec 4.6).
    pub(super) fn may_share_clipboard_with(&self, peer: DeviceId) -> bool {
        let allowed = self.settings.per_device.get(&peer.to_hex());
        self.settings.clipboard_sharing
            && !self.settings.sharing_paused
            && allowed.is_none_or(|perms| perms.allow_clipboard)
    }

    /// Whether the clipboard is shared with `peer`: allowed here, and
    /// supported by its build.
    pub(super) fn shares_clipboard_with(&self, peer: DeviceId) -> bool {
        self.may_share_clipboard_with(peer)
            && self
                .sessions
                .get(&peer)
                .is_some_and(|s| s.capabilities.contains(Capabilities::CLIPBOARD))
    }

    /// The sessions the clipboard follows right now.
    fn clipboard_legs(&self) -> Legs {
        let Some(control) = &self.control else {
            return Legs::default();
        };
        let out = match control.phase() {
            ControlPhase::Remote {
                target, session, ..
            } => Some((target, session)),
            _ => None,
        };
        // Whoever uses a window from afar is a visitor too, without a cursor.
        let out = match control.phase() {
            ControlPhase::Local => self.visit_there(),
            _ => out,
        };
        let visitors = control.in_leg_peers();
        let from_afar = self.visit_here();
        let from_afar = from_afar.filter(|(peer, _)| !visitors.contains(peer));
        Legs {
            out: out.filter(|(peer, _)| self.shares_clipboard_with(*peer)),
            inside: visitors
                .into_iter()
                .filter_map(|peer| Some((peer, control.in_leg_session(peer)?)))
                .chain(from_afar)
                .filter(|(peer, _)| self.shares_clipboard_with(*peer))
                .collect(),
        }
    }

    /// Who is using this PC: the visitor holding the floor, or its own
    /// user. A visitor we do not share with uses the user's clipboard.
    fn person_here(&self) -> Person {
        let holder = match self.hands_here() {
            Some(user) => user,
            None => self.control.as_ref()?.floor_holder(),
        }?;
        self.shares_clipboard_with(holder).then_some(holder)
    }

    /// `person` pressed a key or button here: a copy that follows is
    /// theirs.
    pub(super) fn clipboard_actor(&mut self, visitor: bool) {
        self.clipboard_sync.actor = if visitor { self.person_here() } else { None };
    }

    /// The clipboard's share of the control tick, also run whenever the
    /// control state changes, and that of files and windows.
    pub(super) fn clipboard_tick(&mut self) {
        self.clipboard_follow();
        self.files_tick();
        self.windows_tick();
    }

    /// Carries the clipboard along on a crossing, shows the clipboard of
    /// whoever is using this PC, and drops what has run out of time.
    pub(super) fn clipboard_follow(&mut self) {
        let now = self.clock.now_ms();
        let legs = self.clipboard_legs();
        let here = self.person_here();
        let sync = &mut self.clipboard_sync;
        if let Some((peer, session)) = legs.out {
            sync.contacts.entry(peer).or_default().out = Some((now, session));
        }
        for (peer, session) in &legs.inside {
            let contact = sync.contacts.entry(*peer).or_default();
            let known = contact.inside.replace((now, *session));
            if known.is_none_or(|(_, last)| last != *session) {
                // A new visit: what it brings along is offered next.
                sync.incoming.remove(&Some(*peer));
                sync.put(Some(*peer), Holding::Nothing);
            }
        }
        if here.is_some() && sync.on_os.0 != here {
            // Taking the floor takes a moment's rest of everybody else,
            // so no copy of theirs is still under way.
            sync.actor = here;
        }
        sync.contacts
            .retain(|_, c| within(c.out.max(c.inside), SERVE_AFTER_MS, now));
        let (contacts, on_os) = (&sync.contacts, sync.on_os.0);
        sync.slots.retain(|person, _| {
            let visits = |peer| {
                contacts
                    .get(peer)
                    .is_some_and(|c| within(c.inside, LATE_OFFER_MS, now))
            };
            *person == on_os || person.as_ref().is_none_or(visits)
        });
        if legs.out.is_none() {
            sync.carried = None;
        } else if sync.carried != legs.out
            && let Some((peer, _)) = legs.out
            && self.carry_clipboard_to(peer)
        {
            self.clipboard_sync.carried = legs.out;
        }
        self.see_members();
        self.drop_stale_offers();
        self.drop_files_of_the_gone();
        let ended: Vec<(Person, DeviceId, bool)> = self
            .clipboard_sync
            .incoming
            .iter()
            .map(|(person, i)| (*person, i.peer, i.deadline_ms <= now))
            .filter(|(_, peer, late)| *late || !self.shares_clipboard_with(*peer))
            .collect();
        for (person, peer, late) in ended {
            tracing::info!(peer = %peer.short_hex(), late, "clipboard fetch gave up");
            self.finish_incoming(person);
        }
        self.show_clipboard();
    }

    /// Takes files off the clipboards here whose PC has been out of the room
    /// for a while or may not give us any: they could not be pasted any more.
    fn drop_files_of_the_gone(&mut self) {
        let slots = self.clipboard_sync.slots.iter();
        let gone: Vec<Person> = slots
            .filter(|(_, slot)| match &slot.holding {
                Holding::Clip(clip) if clip.files_away() => clip
                    .from
                    .is_none_or(|peer| !self.keeps_offering_files_to(peer)),
                _ => false,
            })
            .map(|(person, _)| *person)
            .collect();
        for person in gone {
            tracing::info!("copied files are out of reach; taken off the clipboard");
            self.clipboard_sync.put(person, Holding::Nothing);
        }
    }

    /// Takes back every offer whose peer had no session for a while or
    /// is no longer shared with.
    fn drop_stale_offers(&mut self) {
        let sync = &self.clipboard_sync;
        let stale: Vec<(DeviceId, bool)> = sync
            .offers
            .iter()
            .filter(|((peer, _), offer)| {
                let lately = sync.contacts.contains_key(peer) && self.shares_clipboard_with(*peer);
                !lately && !(offer.clip.files.is_some() && self.keeps_offering_files_to(*peer))
            })
            .map(|(key, _)| *key)
            .collect();
        for key in stale {
            if let Some(offer) = self.clipboard_sync.offers.remove(&key) {
                let offer_id = offer.clip.id;
                self.send_control(key.0, ControlMessage::ClipboardRevoke { offer_id });
            }
        }
    }

    /// `peer`'s display name for a notice.
    fn clipboard_peer_name(&self, peer: DeviceId) -> String {
        self.member_name(peer).unwrap_or_else(|| peer.to_hex())
    }

    /// Records one share in the activity feed (I6: ids and sizes only).
    fn record_share(&mut self, direction: ShareDirection, peer: DeviceId, formats: &[(u8, u64)]) {
        let what = ShareKind::Clipboard(formats.iter().map(|(id, _)| *id).collect());
        let total_bytes = formats.iter().map(|(_, size)| *size).sum();
        self.record(direction, peer, what, total_bytes);
    }

    /// The same for anything.
    pub(super) fn record(
        &mut self,
        direction: ShareDirection,
        peer: DeviceId,
        what: ShareKind,
        total_bytes: u64,
    ) {
        let record = ShareRecord {
            direction,
            peer,
            what,
            total_bytes,
            unix_secs: self.clock.unix_secs(),
        };
        self.view.activity.insert(0, record);
        self.view.activity.truncate(MAX_ACTIVITY);
        self.dirty = true;
    }
}

/// The one Windows clipboard, shown to several people.
impl Engine {
    /// Puts the clipboard of whoever is using this PC on the Windows
    /// clipboard, unless it is there. What it displaces is read first if
    /// nobody has yet, and the user's own copy is kept whole.
    pub(super) fn show_clipboard(&mut self) {
        let person = self.person_here();
        let sync = &mut self.clipboard_sync;
        if sync.worker.is_none() || sync.reading.is_some() || sync.writing || sync.shows(person) {
            return;
        }
        let displaced = sync.on_os.0;
        if displaced != person
            && sync.shows(displaced)
            && matches!(
                sync.slots.get(&displaced).map(|slot| &slot.holding),
                Some(Holding::Unread)
            )
        {
            self.read_clipboard(displaced, BTreeSet::new(), Duration::ZERO);
            return;
        }
        let own = sync.slots.get(&None);
        let keep = person.is_some()
            && sync.foreign
            && sync.shows(None)
            && own.is_some_and(|slot| slot.kept.is_none());
        let own = own.map_or(0, |slot| slot.version);
        let (content, version) = sync.content_of(person);
        let write = ClipboardWrite {
            content,
            over: sync.seq,
            keep,
            // Everything but a copy its owner is about to paste for the
            // first time.
            discreet: person.is_some() || displaced.is_some(),
        };
        let net = self.net_tx.clone();
        if let Some(worker) = &self.clipboard_sync.worker {
            worker.run(move |clipboard| {
                let done = WriteDone {
                    person,
                    version,
                    own,
                    result: clipboard.write(write),
                };
                let _ = net.blocking_send(NetEvent::ClipboardWritten(Box::new(done)));
            });
            self.clipboard_sync.writing = true;
        }
    }

    /// A write returned.
    pub(super) fn on_clipboard_written(&mut self, done: WriteDone) {
        let now = self.clock.now_ms();
        let sync = &mut self.clipboard_sync;
        sync.writing = false;
        match done.result {
            Ok(written) => {
                if let Some(own) = sync.slots.get_mut(&None)
                    && own.version == done.own
                    && written.kept.is_some()
                {
                    own.kept = written.kept;
                }
                // Something newer is there already.
                if sync.changed_seq <= written.seq {
                    sync.seq = written.seq;
                    sync.on_os = (done.person, done.version);
                    sync.foreign = false;
                    if let Some(Slot {
                        holding: Holding::Clip(clip),
                        ..
                    }) = sync.slots.get(&done.person)
                    {
                        sync.latest = Some((Arc::clone(clip), done.person, now));
                    }
                }
                let of = done.person.map_or("user".to_owned(), |p| p.short_hex());
                tracing::info!(of, "clipboard shown");
            }
            // A copy we have not heard of, or an app that filled in a
            // format it had promised: look again.
            Err(ClipboardError::Superseded) => {
                if sync.changed_seq <= sync.seq && sync.reading.is_none() {
                    sync.foreign = true;
                    let of = sync.on_os.0;
                    self.read_clipboard(of, BTreeSet::new(), SETTLE);
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "the clipboard could not be written");
                // Tried again with the next tick.
                if e != ClipboardError::Empty {
                    return;
                }
                // None of it made sense to Windows.
                let lost = sync.put(done.person, Holding::Nothing);
                if let Some(Slot {
                    holding: Holding::Clip(clip),
                    ..
                }) = lost
                    && let Some(peer) = clip.from
                {
                    self.clipboard_not_arrived(peer);
                }
            }
        }
        self.show_clipboard();
    }

    /// The engine stops: the user's own content goes back on the
    /// clipboard. The worker runs this before it ends.
    pub(super) fn release_clipboard(&mut self) -> Option<ClipWorker> {
        let sync = &mut self.clipboard_sync;
        let worker = sync.worker.take()?;
        if sync.on_os.0.is_some() || sync.writing {
            let write = ClipboardWrite {
                content: sync.content_of(None).0,
                over: sync.seq,
                keep: false,
                discreet: true,
            };
            worker.run(move |clipboard| {
                if let Err(e) = clipboard.write(write) {
                    tracing::info!(reason = %e, "the user's own clipboard was not put back");
                }
            });
        }
        Some(worker)
    }
}

impl ClipboardSync {
    /// What to write for `person`, and its version.
    fn content_of(&self, person: Person) -> (ClipboardContent, u64) {
        let Some(slot) = self.slots.get(&person) else {
            return (ClipboardContent::Formats(Vec::new()), 0);
        };
        let formats = match (&slot.kept, &slot.holding) {
            (Some(kept), _) => return (ClipboardContent::Kept(kept.clone()), slot.version),
            (None, Holding::Clip(clip)) => return (clip.content(), slot.version),
            (None, Holding::Arriving(formats)) => formats.clone(),
            (None, Holding::Unread | Holding::Nothing) => Vec::new(),
        };
        (ClipboardContent::Formats(formats), slot.version)
    }
}

/// Out: copies made here, and those carried along.
impl Engine {
    /// The clipboard changed: someone here copied something. It goes to
    /// that person's own PC, or, if it is this PC's user, along with
    /// their cursor.
    pub(super) fn on_clipboard_change(&mut self, change: ClipboardChange) {
        let now = self.clock.now_ms();
        let sync = &self.clipboard_sync;
        // At or below `seq`: a read has already seen this content, or a
        // write of ours has replaced it.
        if change.ours || change.seq <= sync.seq {
            return;
        }
        let person = sync.actor.filter(|peer| {
            let visit = sync.contacts.get(peer).and_then(|c| c.inside);
            within(visit, LATE_COPY_MS, now) && self.shares_clipboard_with(*peer)
        });
        if person.is_none() {
            // It stays his, also while somebody uses a window from afar.
            self.hands.own_copied();
        }
        let audience: BTreeSet<DeviceId> = match person {
            Some(peer) => BTreeSet::from([peer]),
            None => self
                .clipboard_legs()
                .out
                .map(|(p, _)| p)
                .into_iter()
                .collect(),
        };
        let sync = &mut self.clipboard_sync;
        sync.changed_seq = sync.changed_seq.max(change.seq);
        let prior = sync.put(person, Holding::Unread);
        sync.on_os = (person, sync.versions);
        sync.foreign = true;
        // Theirs is newer than what was on its way.
        sync.incoming.remove(&person);
        if let Some(reading) = &mut sync.reading {
            reading.again = true;
            if reading.person != person {
                reading.person = person;
                reading.prior = prior;
            }
            reading.audience = audience;
            reading.version = sync.versions;
            return;
        }
        // Soon after a write of ours it may be a clipboard manager
        // putting that back; only a look can tell.
        let rewrite = sync
            .latest
            .as_ref()
            .is_some_and(|(_, _, at)| now.saturating_sub(*at) <= REWRITE_MS);
        if rewrite || !audience.is_empty() {
            self.read_clipboard(person, audience, SETTLE);
            if let Some(reading) = &mut self.clipboard_sync.reading {
                reading.prior = prior;
            }
        }
        self.show_clipboard();
    }

    /// Our cursor arrived on `peer`: our clipboard comes along. `false`
    /// when that has to wait for a read of someone else's copy.
    fn carry_clipboard_to(&mut self, peer: DeviceId) -> bool {
        let sync = &mut self.clipboard_sync;
        match sync.slots.get(&None).map(|slot| &slot.holding) {
            Some(Holding::Unread) if sync.shows(None) => {
                if let Some(reading) = &mut sync.reading {
                    if reading.person.is_some() {
                        return false;
                    }
                    reading.audience.insert(peer);
                } else {
                    self.read_clipboard(None, BTreeSet::from([peer]), Duration::ZERO);
                }
            }
            Some(Holding::Clip(clip)) => {
                let clip = Arc::clone(clip);
                self.offer_clip(&clip, peer, false);
            }
            _ => {}
        }
        true
    }

    /// Reads the clipboard on the worker, after `settle`: `person`'s
    /// copy, to be offered to `audience`.
    fn read_clipboard(&mut self, person: Person, audience: BTreeSet<DeviceId>, settle: Duration) {
        let net = self.net_tx.clone();
        let sync = &mut self.clipboard_sync;
        let Some(worker) = &sync.worker else {
            return;
        };
        worker.run(move |clipboard| {
            thread::sleep(settle);
            let seq = clipboard.seq();
            let result = clipboard
                .read(CLIPBOARD_FETCH_MAX as u64)
                .map_err(|e| (e, seq));
            let _ = net.blocking_send(NetEvent::ClipboardRead(Box::new(ReadDone { result })));
        });
        sync.reading = Some(Reading {
            person,
            audience,
            again: false,
            prior: None,
            version: sync.slots.get(&person).map_or(0, |slot| slot.version),
        });
    }

    /// The worker's read returned: offers the copy, unless something
    /// newer replaced it while it was read.
    pub(super) fn on_clipboard_read(&mut self, done: ReadDone) {
        let now = self.clock.now_ms();
        let sync = &mut self.clipboard_sync;
        let Some(reading) = sync.reading.take() else {
            return;
        };
        let person = reading.person;
        let outdated = match &done.result {
            Ok(snapshot) => sync.changed_seq > snapshot.seq,
            Err(_) => reading.again,
        };
        if outdated {
            self.read_clipboard(person, reading.audience, SETTLE);
            if let Some(again) = &mut self.clipboard_sync.reading {
                again.prior = reading.prior;
                again.version = reading.version;
            }
            return;
        }
        // The user has copied something on another PC since: that is
        // newer than what lies here.
        if person.is_none()
            && sync
                .slots
                .get(&None)
                .is_some_and(|slot| slot.version != reading.version)
        {
            sync.seq = match done.result {
                Ok(snapshot) => snapshot.seq,
                Err((_, seq)) => sync.seq.max(seq),
            };
            self.clipboard_tick();
            return;
        }
        match done.result {
            Ok(snapshot) => {
                sync.seq = snapshot.seq;
                let known = sync.latest.as_ref().filter(|(clip, _, at)| {
                    now.saturating_sub(*at) <= REWRITE_MS && clip.covers(&snapshot)
                });
                let known = known.map(|(clip, of, _)| (Arc::clone(clip), *of));
                if let Some((_, of)) = known
                    && of != person
                {
                    // A clipboard manager put back what we had shown:
                    // still the same person's, and nobody's new copy.
                    match reading.prior {
                        Some(prior) => sync.slots.insert(person, prior),
                        None => sync.slots.remove(&person),
                    };
                    let version = sync.slots.get(&of).map_or(0, |slot| slot.version);
                    sync.on_os = (of, version);
                    self.show_clipboard();
                    return;
                }
                let clip = known.map_or_else(
                    || {
                        Arc::new(Clip {
                            id: rand::random(),
                            from: None,
                            formats: snapshot.formats,
                            files: (!snapshot.files.is_empty())
                                .then(|| ClipFiles::here(snapshot.files)),
                        })
                    },
                    |(clip, _)| clip,
                );
                sync.latest = Some((Arc::clone(&clip), person, now));
                if let Some(slot) = sync.slots.get_mut(&person) {
                    slot.holding = Holding::Clip(Arc::clone(&clip));
                }
                if let Some(peer) = person {
                    sync.seen.insert(peer, Arc::clone(&clip));
                }
                for peer in reading.audience {
                    self.offer_clip(&clip, peer, person == Some(peer));
                }
            }
            Err((reason, seq)) => {
                sync.seq = sync.seq.max(seq);
                self.clipboard_not_shared(reason, person, &reading.audience);
            }
        }
        self.clipboard_tick();
    }

    /// The clipboard holds nothing to share, or could not be read: the
    /// log says why, and a copy over the limit tells the user.
    fn clipboard_not_shared(
        &mut self,
        reason: ClipboardError,
        person: Person,
        audience: &BTreeSet<DeviceId>,
    ) {
        tracing::info!(reason = %reason, "clipboard not shared");
        // Any other reason may be gone by the next crossing, but someone
        // waiting for the clipboard does not wait for that.
        let settled = matches!(
            reason,
            ClipboardError::Empty | ClipboardError::Private | ClipboardError::TooLarge(_)
        );
        if (settled || audience.is_empty())
            && let Some(slot) = self.clipboard_sync.slots.get_mut(&person)
        {
            slot.holding = Holding::Nothing;
        }
        if let (ClipboardError::TooLarge(_), Some(peer)) = (reason, audience.first()) {
            let notice = Notice::ClipboardTooLarge {
                peer_name: self.clipboard_peer_name(*peer),
                cap: CLIPBOARD_FETCH_MAX as u64,
            };
            self.raise(notice);
        }
    }

    /// Offers `clip` to `peer`, as its user's own copy (`yours`) or as
    /// ours, unless it has it already.
    fn offer_clip(&mut self, clip: &Arc<Clip>, peer: DeviceId, yours: bool) {
        let sync = &self.clipboard_sync;
        let contact = sync.contacts.get(&peer);
        let session = contact
            .and_then(|c| if yours { c.inside } else { c.out })
            .map(|(_, session)| session);
        let last = sync
            .offers
            .get(&(peer, yours))
            .filter(|o| o.clip.id == clip.id);
        if (yours && clip.from == Some(peer))
            || last.is_some_and(|o| o.session == session)
            || !self.shares_clipboard_with(peer)
        {
            return;
        }
        let repeat = last.is_some();
        let mut formats = clip.sizes();
        if !self.shares_files_with(peer) {
            formats.retain(|(id, _)| *id != CLIPBOARD_FILES);
        }
        if formats.is_empty() {
            tracing::info!(peer = %peer.short_hex(), "copied files stay here: not shared with it");
            return;
        }
        let text = clip
            .payload(ClipboardFormat::Text.wire_id())
            .filter(|text| text.len() <= CLIPBOARD_TEXT_INLINE_MAX)
            .and_then(|text| String::from_utf8(text.clone()).ok())
            .map(ClipboardText);
        let whose = if yours { CLIPBOARD_OFFER_YOURS } else { 0 };
        self.send_control(
            peer,
            ControlMessage::ClipboardOffer {
                offer_id: clip.id,
                session: (session.unwrap_or(0) & !CLIPBOARD_OFFER_YOURS) | whose,
                formats: formats.clone(),
                text,
            },
        );
        tracing::info!(peer = %peer.short_hex(), formats = ?formats, repeat, yours, "clipboard offer sent");
        let offer = Offer {
            clip: Arc::clone(clip),
            session,
        };
        self.clipboard_sync.offers.insert((peer, yours), offer);
        self.look_through(clip, peer);
        // How much copied files are is only known later.
        if !repeat && clip.files.as_ref().is_none_or(ClipFiles::known) {
            self.record_share(ShareDirection::Out, peer, &formats);
        }
    }

    /// Records the shares of a copy whose files have now been looked
    /// through.
    pub(super) fn record_files(&mut self, id: u64) {
        let offers = self.clipboard_sync.offers.iter();
        let shares: Vec<(DeviceId, Vec<(u8, u64)>)> = offers
            .filter(|(_, offer)| offer.clip.id == id)
            .map(|((peer, _), offer)| (*peer, offer.clip.sizes()))
            .collect();
        for (peer, sizes) in shares {
            self.record_share(ShareDirection::Out, peer, &sizes);
        }
    }

    /// Answers a peer's `ClipboardFetch` from the snapshot it was
    /// offered, or not at all (I7). The payload rides its own channel.
    fn serve_fetch(&mut self, peer: DeviceId, offer_id: u64, format: u8) {
        let clip = self
            .clipboard_sync
            .offered_to(peer, offer_id)
            .filter(|clip| clip.payload(format).is_some())
            .filter(|_| self.shares_clipboard_with(peer));
        tracing::info!(peer = %peer.short_hex(), format, served = clip.is_some(), "clipboard fetch asked");
        let conn = self.links.get(&peer).cloned();
        match (clip, conn, self.local_hello()) {
            (Some(clip), Some(conn), Some(hello)) => {
                tokio::spawn(net::clipboard_opener(conn, hello, clip, format));
            }
            _ => self.send_control(peer, ControlMessage::ClipboardGone { offer_id }),
        }
    }
}

/// In: copies from peers.
impl Engine {
    /// A clipboard message on the control stream.
    pub(super) fn on_clipboard_wire(&mut self, peer: DeviceId, msg: ControlMessage) {
        match msg {
            ControlMessage::ClipboardOffer {
                offer_id,
                session,
                formats,
                text,
            } => {
                let yours = session & CLIPBOARD_OFFER_YOURS != 0;
                self.on_clipboard_offer(peer, offer_id, yours, &formats, text);
            }
            ControlMessage::ClipboardFetch { offer_id, format } => {
                self.serve_fetch(peer, offer_id, format);
            }
            // The rest is not coming: make do with what is here.
            ControlMessage::ClipboardRevoke { offer_id }
            | ControlMessage::ClipboardGone { offer_id } => {
                if let Some(person) = self.incoming_for(peer, offer_id) {
                    tracing::info!(peer = %peer.short_hex(), "clipboard copy withdrawn by its peer");
                    self.finish_incoming(person);
                }
                self.files_withdrawn(peer, offer_id);
            }
            _ => {}
        }
    }

    /// `peer` takes back the files it offered as `id`.
    fn files_withdrawn(&mut self, peer: DeviceId, id: u64) {
        let slots = self.clipboard_sync.slots.iter();
        let whose: Vec<Person> = slots
            .filter(|(_, slot)| {
                matches!(&slot.holding, Holding::Clip(clip)
                    if clip.id == id && clip.from == Some(peer) && clip.files_away())
            })
            .map(|(person, _)| *person)
            .collect();
        for person in whose {
            tracing::info!(peer = %peer.short_hex(), "copied files withdrawn by their peer");
            self.clipboard_sync.put(person, Holding::Nothing);
            self.show_clipboard();
        }
    }

    /// Whose clipboard copy `id` from `peer` is on its way to.
    fn incoming_for(&self, peer: DeviceId, id: u64) -> Option<Person> {
        let mut incoming = self.clipboard_sync.incoming.iter();
        incoming
            .find(|(_, i)| i.peer == peer && i.id == id)
            .map(|(person, _)| *person)
    }

    /// Why an offer from `peer` is not taken; `None` to take it.
    fn refuse_clipboard_offer(
        &self,
        peer: DeviceId,
        person: Person,
        id: u64,
        wanted: &[(ClipboardFormat, u64)],
        files: bool,
    ) -> Option<&'static str> {
        let sync = &self.clipboard_sync;
        let now = self.clock.now_ms();
        let met = sync.contacts.get(&peer).is_some_and(|contact| {
            let side = if person.is_some() {
                contact.inside
            } else {
                contact.out
            };
            within(side, LATE_OFFER_MS, now)
        });
        let total: u64 = wanted.iter().map(|(_, size)| size).sum();
        let here = matches!(
            sync.slots.get(&person).map(|slot| &slot.holding),
            Some(Holding::Clip(clip)) if clip.id == id
        ) || sync.incoming.get(&person).is_some_and(|i| i.id == id);
        [
            (!self.shares_clipboard_with(peer), "sharing with it is off"),
            (!met, "no session with it"),
            (wanted.is_empty() && !files, "no format we carry"),
            (total > CLIPBOARD_FETCH_MAX as u64, "too large"),
            (here, "already here"),
        ]
        .into_iter()
        .find_map(|(refused, why)| refused.then_some(why))
    }

    /// A peer offers a copy, made there by our user (`yours`) or brought
    /// along by its own: that person's old content goes at once and
    /// everything not sent along is fetched. The newest offer wins.
    fn on_clipboard_offer(
        &mut self,
        peer: DeviceId,
        id: u64,
        yours: bool,
        offered: &[(u8, u64)],
        text: Option<ClipboardText>,
    ) {
        let mut wanted: Vec<(ClipboardFormat, u64)> = Vec::new();
        for (wire, size) in offered {
            if let Some(format) = ClipboardFormat::from_wire_id(*wire)
                && !wanted.iter().any(|(f, _)| *f == format)
            {
                wanted.push((format, *size));
            }
        }
        let now = self.clock.now_ms();
        let contact = self.clipboard_sync.contacts.get(&peer);
        // Builds before 23 do not say: a visitor brings its own.
        let visits = contact.is_some_and(|c| within(c.inside, LATE_OFFER_MS, now));
        let person = (!yours && visits).then_some(peer);
        let files = offered.iter().any(|(wire, _)| *wire == CLIPBOARD_FILES);
        let files = files && self.shares_files_with(peer);
        let refused = self.refuse_clipboard_offer(peer, person, id, &wanted, files);
        tracing::info!(peer = %peer.short_hex(), formats = ?offered, own = person.is_none(), refused, "clipboard offer received");
        if refused.is_some() {
            return;
        }
        let sync = &mut self.clipboard_sync;
        let seen = sync.seen.get(&peer).filter(|clip| clip.id == id);
        if let (Some(clip), true) = (seen.cloned(), person.is_some()) {
            sync.incoming.remove(&person);
            sync.put(person, Holding::Clip(clip));
            self.show_clipboard();
            return;
        }
        let size: u64 = wanted.iter().map(|(_, size)| size).sum();
        let text = text.map(|text| text.0.into_bytes());
        let formats: Vec<(ClipboardFormat, Option<Vec<u8>>)> = wanted
            .iter()
            .map(|(format, _)| {
                let inline = text.clone().filter(|_| *format == ClipboardFormat::Text);
                (*format, inline)
            })
            .collect();
        let waiting: BTreeSet<u8> = formats
            .iter()
            .filter(|(_, bytes)| bytes.is_none())
            .map(|(format, _)| format.wire_id())
            .chain(files.then_some(CLIPBOARD_FILES))
            .collect();
        let limit = FETCH_BASE_MS + (size >> 20) * FETCH_PER_MIB_MS;
        let limit = if files { limit.max(LIST_MS) } else { limit };
        let ready = formats
            .iter()
            .filter_map(|(format, bytes)| Some((*format, bytes.clone()?)))
            .collect();
        sync.put(person, Holding::Arriving(ready));
        sync.incoming.insert(
            person,
            Incoming {
                peer,
                id,
                formats,
                files: None,
                waiting: waiting.clone(),
                deadline_ms: now + limit,
            },
        );
        if waiting.is_empty() {
            self.finish_incoming(person);
            return;
        }
        self.show_clipboard();
        for format in waiting {
            if format == CLIPBOARD_FILES {
                self.ask_for_files(peer, id);
                continue;
            }
            let fetch = ControlMessage::ClipboardFetch {
                offer_id: id,
                format,
            };
            self.send_control(peer, fetch);
        }
    }

    /// The offerer answered one fetch; `None` when it could not.
    pub(super) fn on_clipboard_fetch_done(
        &mut self,
        peer: DeviceId,
        offer_id: u64,
        format: u8,
        result: Option<Vec<u8>>,
    ) {
        let bytes = result.as_ref().map(Vec::len);
        tracing::info!(peer = %peer.short_hex(), format, bytes, "clipboard fetch answered");
        let Some(person) = self.incoming_for(peer, offer_id) else {
            return;
        };
        let Some(incoming) = self.clipboard_sync.incoming.get_mut(&person) else {
            return;
        };
        if !incoming.waiting.remove(&format) {
            return;
        }
        if let Some((_, slot)) = incoming
            .formats
            .iter_mut()
            .find(|(wanted, _)| wanted.wire_id() == format)
        {
            *slot = result;
        }
        if incoming.waiting.is_empty() {
            self.finish_incoming(person);
        }
    }

    /// The list of a peer's files came, or not.
    pub(super) fn on_files_listed(
        &mut self,
        peer: DeviceId,
        id: u64,
        result: Result<Manifest, TransferEnd>,
    ) {
        let list = result.as_ref();
        let (files, bytes) = list.map_or((0, 0), |l| (l.files(), l.total_bytes()));
        tracing::info!(peer = %peer.short_hex(), files, bytes, failed = ?list.err(), "list of copied files");
        let Some(person) = self.incoming_for(peer, id) else {
            if !self.on_sent_files_listed(peer, id, &result) {
                self.on_dragged_files_listed(peer, id, result);
            }
            return;
        };
        let files = result.ok().and_then(|l| self.incoming_files(peer, id, l));
        if let Some(incoming) = self.clipboard_sync.incoming.get_mut(&person) {
            incoming.files = files;
            incoming.waiting.remove(&CLIPBOARD_FILES);
            if incoming.waiting.is_empty() {
                self.finish_incoming(person);
            }
        }
    }

    /// Nothing more of `person`'s incoming copy is to come: what arrived
    /// is their clipboard now.
    fn finish_incoming(&mut self, person: Person) {
        let Some(incoming) = self.clipboard_sync.incoming.remove(&person) else {
            return;
        };
        let peer = incoming.peer;
        let formats: Vec<(ClipboardFormat, Vec<u8>)> = incoming
            .formats
            .into_iter()
            .filter_map(|(format, bytes)| Some((format, bytes?)))
            .collect();
        if formats.is_empty() && incoming.files.is_none() {
            self.clipboard_sync.put(person, Holding::Nothing);
            self.clipboard_not_arrived(peer);
            self.show_clipboard();
            return;
        }
        let clip = Arc::new(Clip {
            id: incoming.id,
            from: Some(peer),
            formats,
            files: incoming.files,
        });
        let sizes = clip.sizes();
        tracing::info!(peer = %peer.short_hex(), formats = ?sizes, own = person.is_none(), "clipboard copy arrived");
        self.record_share(ShareDirection::In, peer, &sizes);
        let sync = &mut self.clipboard_sync;
        sync.put(person, Holding::Clip(Arc::clone(&clip)));
        if person.is_some() {
            sync.seen.insert(peer, Arc::clone(&clip));
        } else {
            // The PC it was made on has it for this visit; the next one
            // our cursor goes to does not.
            let out = sync.contacts.get(&peer).and_then(|c| c.out);
            let offer = Offer {
                clip: Arc::clone(&clip),
                session: out.map(|(_, session)| session),
            };
            sync.offers.insert((peer, false), offer);
            if let Some((target, _)) = self.clipboard_legs().out {
                self.offer_clip(&clip, target, false);
            }
        }
        self.show_clipboard();
        self.fetch_ahead(&clip, peer);
    }

    /// A copy was announced but never made it here. The clipboard was
    /// cleared for it, so the user is told why a paste gives nothing.
    fn clipboard_not_arrived(&mut self, peer: DeviceId) {
        tracing::warn!(peer = %peer.short_hex(), "clipboard copy did not arrive");
        let peer_name = self.clipboard_peer_name(peer);
        self.raise(Notice::ClipboardNotArrived { peer_name });
    }
}
