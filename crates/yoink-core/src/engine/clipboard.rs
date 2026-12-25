//! Clipboard sync policy (phase-4 plan P4-T3, ADR 0015): the clipboard
//! follows the cursor, never the room (assumption A3).
//!
//! **Out.** A copy made here goes to every PC we are in a session with:
//! the one our cursor is on and those whose cursors are here. Crossing
//! into another PC carries the current clipboard along, including a copy
//! picked up on a third PC. Never when the copy is marked private, too
//! large, or sharing with that peer is off.
//!
//! **In.** A peer's offer names formats and sizes; short text rides
//! along. Everything else is fetched at once, and until it is here the
//! clipboard is empty: a paste must not produce the previous picture.
//! Then it is written as real data. If the user copied something in the
//! meantime, theirs wins.
//!
//! **Serving (I7).** What is offered is a snapshot, and only that is
//! served: to the peer it was offered to, by its unguessable id, for
//! [`SERVE_AFTER_MS`] past the last session with that peer. Going home
//! right after copying therefore loses nothing.
//!
//! **Echo.** The platform tells our own writes from a user's copy, and a
//! copy keeps its id wherever it travels, so none can bounce between PCs.
//!
//! I6: no content is logged; the [`ShareRecord`] feed carries format ids
//! and sizes only.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use yoink_platform::{
    Clipboard, ClipboardChange, ClipboardError, ClipboardFormat, ClipboardSnapshot, ClipboardWrite,
};
use yoink_proto::{
    CLIPBOARD_FETCH_MAX, CLIPBOARD_TEXT_INLINE_MAX, Capabilities, ClipboardText, ControlMessage,
    DeviceId,
};

use super::Engine;
use super::net::{self, NetEvent};
use crate::contract::{MAX_ACTIVITY, Notice, ShareDirection, ShareRecord};
use crate::control::ControlPhase;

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
const FETCH_PER_MIB_MS: u64 = 1_000;
/// Programs announce one copy up to six times, most of them within
/// milliseconds. Waiting this long before reading makes that one offer.
const SETTLE: Duration = Duration::from_millis(60);
/// The same content copied again this soon is not a new copy: a program
/// finishing its own, or a clipboard manager putting back what a peer
/// sent.
const REWRITE_MS: u64 = 3_000;
/// How many of our own copies' ids are remembered.
const OWN_IDS: usize = 64;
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
    from: Option<DeviceId>,
    /// Payloads in the order the copying app placed them.
    formats: Vec<(ClipboardFormat, Vec<u8>)>,
}

impl Clip {
    /// `(wire format id, byte size)` pairs: what offers advertise and
    /// what may be logged.
    fn sizes(&self) -> Vec<(u8, u64)> {
        self.formats
            .iter()
            .map(|(format, bytes)| (format.wire_id(), bytes.len() as u64))
            .collect()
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
        snapshot.formats.iter().all(|f| self.formats.contains(f))
    }
}

/// What this PC's clipboard holds, as far as sharing goes.
#[derive(Default)]
enum Holding {
    /// It changed since we last looked.
    #[default]
    Unread,
    /// This copy.
    Clip(Arc<Clip>),
    /// Nothing that may be shared.
    Nothing,
}

/// The newest offer made to one peer: all it may fetch (I7).
struct Offer {
    clip: Arc<Clip>,
    /// The session it went out under.
    session: u32,
}

/// A read running on the worker.
struct Reading {
    /// Who the copy goes to.
    audience: BTreeSet<DeviceId>,
    /// The clipboard changed again since the read was asked for.
    again: bool,
    /// A peer's copy took the clipboard over since then.
    overtaken: bool,
}

/// A peer's copy on its way here.
struct Incoming {
    peer: DeviceId,
    id: u64,
    /// The offered formats we carry, with what has arrived so far.
    formats: Vec<(ClipboardFormat, Option<Vec<u8>>)>,
    /// Wire ids of the fetches still out.
    waiting: BTreeSet<u8>,
    /// When the fetches give up (engine clock ms).
    deadline_ms: u64,
    /// We cleared the clipboard for it: a user's copy since then wins.
    claimed: bool,
    /// Our own cursor was over there, so the copy travels on with it.
    picked_up: bool,
}

/// When we last had a session with a peer (engine clock ms).
#[derive(Default)]
struct Contact {
    /// Our cursor was there.
    out_ms: Option<u64>,
    /// Its cursor was here.
    inside_ms: Option<u64>,
    /// The tag its build expects on an offer.
    session: u32,
}

impl Contact {
    /// Whether there was a session either way at most `span` ago.
    fn within(&self, span: u64, now: u64) -> bool {
        within(self.out_ms.max(self.inside_ms), span, now)
    }
}

/// Whether `at` lies at most `span` before `now`.
fn within(at: Option<u64>, span: u64, now: u64) -> bool {
    at.is_some_and(|at| now.saturating_sub(at) <= span)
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
    /// The snapshot and, when it only repeats a copy we know, that copy.
    result: Result<(ClipboardSnapshot, Option<Arc<Clip>>), ClipboardError>,
}

/// A finished write of a peer's copy, reported back to the engine.
pub(super) struct WriteDone {
    clip: Arc<Clip>,
    /// See [`Incoming::picked_up`].
    picked_up: bool,
    /// The sequence number the clipboard settled at.
    result: Result<u64, ClipboardError>,
}

/// Clipboard sharing state: the worker owning the platform clipboard
/// plus the book-keeping.
#[derive(Default)]
pub(super) struct ClipboardSync {
    /// The platform clipboard's worker; `None` shares nothing.
    pub(super) worker: Option<ClipWorker>,
    /// What the clipboard holds.
    holding: Holding,
    /// The clipboard's sequence number when `holding` was last known.
    seq: u64,
    /// The newest change that was not ours.
    changed_seq: u64,
    /// The copy last read or received here, and when.
    latest: Option<(Arc<Clip>, u64)>,
    /// The read on the worker.
    reading: Option<Reading>,
    /// The newest offer to each peer.
    offers: HashMap<DeviceId, Offer>,
    /// The peer's copy being fetched.
    incoming: Option<Incoming>,
    /// Peers we have had sessions with lately.
    contacts: HashMap<DeviceId, Contact>,
    /// The leg the clipboard was last carried on.
    carried: Option<(DeviceId, u32)>,
    /// Ids of copies made here: one that comes back is old news.
    own_ids: VecDeque<u64>,
}

/// Who shares, and the clock.
impl Engine {
    /// Whether the clipboard is shared with `peer`: switched on here,
    /// not paused, allowed for that device (default on, spec 4.6) and
    /// supported by its build.
    fn shares_clipboard_with(&self, peer: DeviceId) -> bool {
        self.settings.clipboard_sharing
            && !self.settings.sharing_paused
            && self
                .settings
                .per_device
                .get(&peer.to_hex())
                .is_none_or(|perms| perms.allow_clipboard)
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
        Legs {
            out: out.filter(|(peer, _)| self.shares_clipboard_with(*peer)),
            inside: control
                .in_leg_peers()
                .into_iter()
                .filter(|peer| self.shares_clipboard_with(*peer))
                .filter_map(|peer| Some((peer, control.in_leg_session(peer)?)))
                .collect(),
        }
    }

    /// The most one copy may hold: the setting, or the wire's hard bound
    /// when that is smaller.
    fn clipboard_cap(&self) -> u64 {
        self.settings
            .clipboard_max_bytes
            .min(CLIPBOARD_FETCH_MAX as u64)
    }

    /// The clipboard's share of the control tick, also run whenever the
    /// control state changes: carries the clipboard along on a crossing
    /// and drops what has run out of time.
    pub(super) fn clipboard_tick(&mut self) {
        let now = self.clock.now_ms();
        let legs = self.clipboard_legs();
        let sync = &mut self.clipboard_sync;
        if let Some((peer, session)) = legs.out {
            let contact = sync.contacts.entry(peer).or_default();
            contact.out_ms = Some(now);
            contact.session = session;
        }
        // Second, so that its tag stays: while both cursors have
        // crossed, builds before 22 only take offers under their own.
        for (peer, session) in legs.inside {
            let contact = sync.contacts.entry(peer).or_default();
            contact.inside_ms = Some(now);
            contact.session = session;
        }
        sync.contacts.retain(|_, c| c.within(SERVE_AFTER_MS, now));
        if sync.carried != legs.out {
            sync.carried = legs.out;
            if let Some((peer, _)) = legs.out {
                self.carry_clipboard_to(peer);
            }
        }
        self.drop_stale_offers();
        let incoming = self.clipboard_sync.incoming.as_ref();
        if let Some((peer, late)) = incoming.map(|i| (i.peer, i.deadline_ms <= now))
            && (late || !self.shares_clipboard_with(peer))
        {
            tracing::info!(peer = %peer.short_hex(), late, "clipboard fetch gave up");
            self.finish_incoming();
        }
    }

    /// Takes back every offer whose peer had no session for a while or
    /// is no longer shared with.
    fn drop_stale_offers(&mut self) {
        let sync = &self.clipboard_sync;
        let stale: Vec<DeviceId> = sync
            .offers
            .keys()
            .copied()
            .filter(|peer| !sync.contacts.contains_key(peer) || !self.shares_clipboard_with(*peer))
            .collect();
        for peer in stale {
            if let Some(offer) = self.clipboard_sync.offers.remove(&peer) {
                let offer_id = offer.clip.id;
                self.send_control(peer, ControlMessage::ClipboardRevoke { offer_id });
            }
        }
    }

    /// A limit changed: what was too large may fit now.
    pub(super) fn clipboard_limit_changed(&mut self) {
        if matches!(self.clipboard_sync.holding, Holding::Nothing) {
            self.clipboard_sync.holding = Holding::Unread;
        }
    }

    /// `peer`'s display name for a notice.
    fn clipboard_peer_name(&self, peer: DeviceId) -> String {
        self.member_name(peer).unwrap_or_else(|| peer.to_hex())
    }

    /// Records one share in the activity feed (I6: ids and sizes only).
    fn record_share(&mut self, direction: ShareDirection, peer: DeviceId, formats: &[(u8, u64)]) {
        self.view.activity.insert(
            0,
            ShareRecord {
                direction,
                peer,
                formats: formats.iter().map(|(id, _)| *id).collect(),
                total_bytes: formats.iter().map(|(_, size)| *size).sum(),
                unix_secs: self.clock.unix_secs(),
            },
        );
        self.view.activity.truncate(MAX_ACTIVITY);
        self.dirty = true;
    }
}

/// Out: copies made here, and those carried along.
impl Engine {
    /// The clipboard changed. A copy by the user goes to every session
    /// peer, and to one whose cursor has only just left.
    pub(super) fn on_clipboard_change(&mut self, change: ClipboardChange) {
        let sync = &mut self.clipboard_sync;
        // At or below `seq`: a read has already seen this content, or a
        // write of ours has replaced it.
        if change.ours || change.seq <= sync.seq {
            return;
        }
        sync.changed_seq = sync.changed_seq.max(change.seq);
        sync.holding = Holding::Unread;
        if let Some(reading) = &mut sync.reading {
            reading.again = true;
        }
        let now = self.clock.now_ms();
        let legs = self.clipboard_legs();
        let live = legs.inside.iter().chain(&legs.out).map(|(peer, _)| *peer);
        let late = self
            .clipboard_sync
            .contacts
            .iter()
            .filter(|(_, contact)| within(contact.inside_ms, LATE_COPY_MS, now))
            .map(|(peer, _)| *peer);
        let audience: BTreeSet<DeviceId> = live.chain(late).collect();
        if !audience.is_empty() {
            self.read_clipboard(audience, SETTLE);
        }
    }

    /// Our cursor arrived on `peer`: this PC's clipboard comes along.
    /// Only the arriving side offers. If the visited PC did too, both
    /// clipboards would swap and the visitor would lose what it carried
    /// (alpha build 15).
    fn carry_clipboard_to(&mut self, peer: DeviceId) {
        match &self.clipboard_sync.holding {
            Holding::Unread => self.read_clipboard(BTreeSet::from([peer]), Duration::ZERO),
            Holding::Clip(clip) => {
                let clip = Arc::clone(clip);
                self.offer_clip(&clip, peer);
            }
            Holding::Nothing => {}
        }
    }

    /// Reads the clipboard on the worker, after `settle`, and offers it
    /// to `audience`. Joins a read already running.
    fn read_clipboard(&mut self, audience: BTreeSet<DeviceId>, settle: Duration) {
        let (cap, now) = (self.clipboard_cap(), self.clock.now_ms());
        let sync = &mut self.clipboard_sync;
        if let Some(reading) = &mut sync.reading {
            reading.audience.extend(audience);
            return;
        }
        let Some(worker) = &sync.worker else {
            return;
        };
        let known = sync
            .latest
            .as_ref()
            .filter(|(_, at)| within(Some(*at), REWRITE_MS, now))
            .map(|(clip, _)| Arc::clone(clip));
        let net = self.net_tx.clone();
        worker.run(move |clipboard| {
            thread::sleep(settle);
            let result = clipboard.read(cap).map(|snapshot| {
                let known = known.filter(|clip| clip.covers(&snapshot));
                (snapshot, known)
            });
            let _ = net.blocking_send(NetEvent::ClipboardRead(Box::new(ReadDone { result })));
        });
        sync.reading = Some(Reading {
            audience,
            again: false,
            overtaken: false,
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
        let outdated = match &done.result {
            Ok((snapshot, _)) => sync.changed_seq > snapshot.seq,
            Err(_) => reading.again,
        };
        if outdated {
            self.read_clipboard(reading.audience, SETTLE);
            return;
        }
        if reading.overtaken {
            return;
        }
        let (snapshot, known) = match done.result {
            Ok(read) => read,
            Err(reason) => {
                self.clipboard_not_shared(reason, &reading.audience);
                return;
            }
        };
        let clip = known.unwrap_or_else(|| {
            let id = rand::random();
            sync.own_ids.push_back(id);
            if sync.own_ids.len() > OWN_IDS {
                sync.own_ids.pop_front();
            }
            Arc::new(Clip {
                id,
                from: None,
                formats: snapshot.formats,
            })
        });
        sync.seq = snapshot.seq;
        sync.latest = Some((Arc::clone(&clip), now));
        sync.holding = Holding::Clip(Arc::clone(&clip));
        for peer in reading.audience {
            self.offer_clip(&clip, peer);
        }
    }

    /// The clipboard holds nothing to share, or could not be read: the
    /// log says why, and a copy over the limit tells the user.
    fn clipboard_not_shared(&mut self, reason: ClipboardError, audience: &BTreeSet<DeviceId>) {
        tracing::info!(reason = %reason, "clipboard not shared");
        // Any other reason may be gone by the next crossing.
        if matches!(
            reason,
            ClipboardError::Empty | ClipboardError::Private | ClipboardError::TooLarge(_)
        ) {
            self.clipboard_sync.holding = Holding::Nothing;
        }
        if let (ClipboardError::TooLarge(_), Some(peer)) = (reason, audience.first()) {
            let notice = Notice::ClipboardTooLarge {
                peer_name: self.clipboard_peer_name(*peer),
                cap: self.clipboard_cap(),
            };
            self.raise(notice);
        }
    }

    /// Offers `clip` to `peer`, unless it came from there or was already
    /// offered in this session.
    fn offer_clip(&mut self, clip: &Arc<Clip>, peer: DeviceId) {
        let sync = &self.clipboard_sync;
        let session = sync.contacts.get(&peer).map_or(0, |c| c.session);
        let last = sync.offers.get(&peer).filter(|o| o.clip.id == clip.id);
        if clip.from == Some(peer)
            || last.is_some_and(|o| o.session == session)
            || !self.shares_clipboard_with(peer)
        {
            return;
        }
        let repeat = last.is_some();
        let formats = clip.sizes();
        let text = clip
            .payload(ClipboardFormat::Text.wire_id())
            .filter(|text| text.len() <= CLIPBOARD_TEXT_INLINE_MAX)
            .and_then(|text| String::from_utf8(text.clone()).ok())
            .map(ClipboardText);
        self.send_control(
            peer,
            ControlMessage::ClipboardOffer {
                offer_id: clip.id,
                session,
                formats: formats.clone(),
                text,
            },
        );
        tracing::info!(peer = %peer.short_hex(), formats = ?formats, repeat, "clipboard offer sent");
        let clip = Arc::clone(clip);
        self.clipboard_sync
            .offers
            .insert(peer, Offer { clip, session });
        if !repeat {
            self.record_share(ShareDirection::Out, peer, &formats);
        }
    }

    /// Answers a peer's `ClipboardFetch` from the snapshot it was
    /// offered, or not at all (I7). The payload rides its own channel.
    fn serve_fetch(&mut self, peer: DeviceId, offer_id: u64, format: u8) {
        let clip = self
            .clipboard_sync
            .offers
            .get(&peer)
            .map(|offer| Arc::clone(&offer.clip))
            .filter(|clip| clip.id == offer_id && clip.payload(format).is_some())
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
                formats,
                text,
                // Informational since ADR 0015: with both cursors
                // crossed the two sessions carry different tags.
                session: _,
            } => self.on_clipboard_offer(peer, offer_id, &formats, text),
            ControlMessage::ClipboardFetch { offer_id, format } => {
                self.serve_fetch(peer, offer_id, format);
            }
            // The rest is not coming: make do with what is here.
            ControlMessage::ClipboardRevoke { offer_id }
            | ControlMessage::ClipboardGone { offer_id } => {
                let incoming = self.clipboard_sync.incoming.as_ref();
                if incoming.is_some_and(|i| i.peer == peer && i.id == offer_id) {
                    tracing::info!(peer = %peer.short_hex(), "clipboard copy withdrawn by its peer");
                    self.finish_incoming();
                }
            }
            _ => {}
        }
    }

    /// Why an offer from `peer` is not taken; `None` to take it.
    fn refuse_clipboard_offer(
        &self,
        peer: DeviceId,
        id: u64,
        wanted: &[(ClipboardFormat, u64)],
    ) -> Option<&'static str> {
        let sync = &self.clipboard_sync;
        let now = self.clock.now_ms();
        let met = sync
            .contacts
            .get(&peer)
            .is_some_and(|contact| contact.within(LATE_OFFER_MS, now));
        let total: u64 = wanted.iter().map(|(_, size)| size).sum();
        let here = matches!(&sync.holding, Holding::Clip(clip) if clip.id == id)
            || sync.incoming.as_ref().is_some_and(|i| i.id == id);
        [
            (!self.shares_clipboard_with(peer), "sharing with it is off"),
            (!met, "no session with it"),
            (wanted.is_empty(), "no format we carry"),
            (total > CLIPBOARD_FETCH_MAX as u64, "too large"),
            (sync.own_ids.contains(&id), "our own older copy"),
            (here, "already here"),
        ]
        .into_iter()
        .find_map(|(refused, why)| refused.then_some(why))
    }

    /// A peer offers a copy: the clipboard's old content goes at once
    /// and everything not sent along is fetched. The newest offer wins.
    fn on_clipboard_offer(
        &mut self,
        peer: DeviceId,
        id: u64,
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
        let refused = self.refuse_clipboard_offer(peer, id, &wanted);
        tracing::info!(peer = %peer.short_hex(), formats = ?offered, refused, "clipboard offer received");
        if refused.is_some() {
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
            .collect();
        let claimed = !waiting.is_empty();
        let now = self.clock.now_ms();
        let sync = &mut self.clipboard_sync;
        let Some(worker) = &sync.worker else {
            return;
        };
        if claimed {
            worker.run(move |clipboard| {
                let formats = text.map(|text| vec![(ClipboardFormat::Text, text)]);
                let cleared = match formats {
                    Some(formats) => clipboard
                        .write(ClipboardWrite {
                            formats,
                            claimed: false,
                        })
                        .map(|_| ()),
                    None => clipboard.claim(),
                };
                if let Err(e) = cleared {
                    tracing::warn!(error = %e, "the clipboard's old content could not be cleared");
                }
            });
        }
        sync.holding = Holding::Nothing;
        if let Some(reading) = &mut sync.reading {
            reading.overtaken = true;
        }
        let picked_up = sync
            .contacts
            .get(&peer)
            .is_some_and(|c| within(c.out_ms, LATE_OFFER_MS, now));
        sync.incoming = Some(Incoming {
            peer,
            id,
            formats,
            waiting: waiting.clone(),
            deadline_ms: now + FETCH_BASE_MS + (size >> 20) * FETCH_PER_MIB_MS,
            claimed,
            picked_up,
        });
        if !claimed {
            self.finish_incoming();
        }
        for format in waiting {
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
        let Some(incoming) = &mut self.clipboard_sync.incoming else {
            return;
        };
        if incoming.peer != peer || incoming.id != offer_id || !incoming.waiting.remove(&format) {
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
            self.finish_incoming();
        }
    }

    /// Nothing more of the incoming copy is to come: what arrived goes
    /// on the clipboard.
    fn finish_incoming(&mut self) {
        let Some(incoming) = self.clipboard_sync.incoming.take() else {
            return;
        };
        let formats: Vec<(ClipboardFormat, Vec<u8>)> = incoming
            .formats
            .into_iter()
            .filter_map(|(format, bytes)| Some((format, bytes?)))
            .collect();
        if formats.is_empty() {
            self.clipboard_not_arrived(incoming.peer);
            return;
        }
        let Some(worker) = &self.clipboard_sync.worker else {
            return;
        };
        let clip = Arc::new(Clip {
            id: incoming.id,
            from: Some(incoming.peer),
            formats,
        });
        let (claimed, picked_up) = (incoming.claimed, incoming.picked_up);
        let net = self.net_tx.clone();
        worker.run(move |clipboard| {
            let result = clipboard.write(ClipboardWrite {
                formats: clip.formats.clone(),
                claimed,
            });
            let done = WriteDone {
                clip,
                picked_up,
                result,
            };
            let _ = net.blocking_send(NetEvent::ClipboardWritten(Box::new(done)));
        });
    }

    /// A peer's copy is on the clipboard, or the write failed.
    pub(super) fn on_clipboard_written(&mut self, done: WriteDone) {
        let WriteDone {
            clip,
            picked_up,
            result,
        } = done;
        let Some(peer) = clip.from else {
            return;
        };
        let seq = match result {
            Ok(seq) => seq,
            Err(ClipboardError::Superseded) => {
                tracing::info!(peer = %peer.short_hex(), "a newer copy was made here; the peer's is dropped");
                return;
            }
            Err(e) => {
                tracing::warn!(peer = %peer.short_hex(), error = %e, "clipboard copy could not be written");
                self.clipboard_not_arrived(peer);
                return;
            }
        };
        let formats = clip.sizes();
        tracing::info!(peer = %peer.short_hex(), formats = ?formats, "clipboard copy applied");
        self.record_share(ShareDirection::In, peer, &formats);
        let now = self.clock.now_ms();
        let sync = &mut self.clipboard_sync;
        // Something newer is here, or on its way, already.
        if sync.changed_seq > seq || sync.incoming.is_some() {
            return;
        }
        sync.seq = seq;
        sync.latest = Some((Arc::clone(&clip), now));
        sync.holding = Holding::Clip(Arc::clone(&clip));
        if picked_up && let Some((target, _)) = self.clipboard_legs().out {
            self.offer_clip(&clip, target);
        }
    }

    /// A peer's copy was announced but never made it here. The clipboard
    /// was cleared for it, so the user is told why a paste gives nothing.
    fn clipboard_not_arrived(&mut self, peer: DeviceId) {
        tracing::warn!(peer = %peer.short_hex(), "clipboard copy did not arrive");
        let peer_name = self.clipboard_peer_name(peer);
        self.raise(Notice::ClipboardNotArrived { peer_name });
    }
}
