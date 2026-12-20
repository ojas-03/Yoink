//! Clipboard sync policy (phase-4 plan P4-T3): the clipboard follows
//! the cursor — offers flow only to the one live session peer, never
//! broadcast to the room (assumption A3).
//!
//! Offering: a local `ClipboardChanged` while `Remote` (or while an
//! in-leg holds the floor) reads the clipboard and sends a bounded
//! `ClipboardOffer` to that peer — never when the copy was privacy-
//! flagged (`excluded`), when `sharing_paused` is on, when the peer's
//! `allow_clipboard` is off, or when its negotiated `Hello` lacks
//! `Capabilities::CLIPBOARD`.
//!
//! Echo prevention: the platform marks changes our own writes caused
//! (`ClipboardChange::ours`); those are never offered back — an applied
//! offer cannot loop A→B→A.
//!
//! Serving (I7): a `ClipboardFetch` is answered only for the offer id
//! we currently have live; anything else gets `ClipboardGone`. The
//! payload travels on the fetcher's acceptor channel, not the control
//! stream (the 64 KiB frame cap).
//!
//! Applying: an offer with inline text writes it at once; a deferred
//! write advertises every offered format and its pastes ask us for the
//! bytes — `Text` answers locally from the inlined payload, other
//! formats send `ClipboardFetch` and wait at most
//! [`FETCH_TIMEOUT_MS`], so a paste after the peer left yields nothing
//! without hanging.
//!
//! I6: no content is logged or stored beyond the session — the
//! [`crate::contract::ShareRecord`] feed carries format ids and sizes
//! only.

use std::collections::HashMap;

use yoink_platform::clipboard::{
    Clipboard, ClipboardError, ClipboardFormat, ClipboardOffer, ClipboardWrite, RenderTicket,
};
use yoink_proto::{Capabilities, ClipboardText, ControlMessage, DeviceId};

use super::Engine;
use super::net;
use crate::contract::{MAX_ACTIVITY, Notice, ShareDirection, ShareRecord};
use crate::control::ControlPhase;

/// How long a paste-side render waits on the peer's fetch channel
/// before the paste yields nothing (phase-4 edge cases). A screenshot
/// is several MiB — over Wi-Fi it needs seconds, not the 2 s a text
/// fetch does; the platform's render wait sits just above this.
const FETCH_TIMEOUT_MS: u64 = 8_000;

/// One clipboard call run on the [`ClipWorker`] thread.
type ClipJob = Box<dyn FnOnce(&dyn Clipboard) + Send>;

/// Owns the platform clipboard on its own thread and runs every call
/// there in order: a clipboard another app holds open (bounded retries)
/// or a multi-MiB read must never park the engine loop, which also
/// carries the cursor (alpha build 18: the cursor dropped to 20–30 fps
/// while the clipboard was busy). Results come back as `NetEvent`s;
/// FIFO keeps latest-wins for writes. Dropping it ends the thread,
/// which drops the clipboard.
pub(super) struct ClipWorker {
    jobs: std::sync::mpsc::Sender<ClipJob>,
}

impl ClipWorker {
    /// Moves `clip` onto a new worker thread.
    pub(super) fn spawn(clip: Box<dyn Clipboard>) -> Self {
        let (jobs, rx) = std::sync::mpsc::channel::<ClipJob>();
        let spawned = std::thread::Builder::new()
            .name("yoink-clipboard-jobs".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    job(clip.as_ref());
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "clipboard worker could not start; sharing is off");
        }
        Self { jobs }
    }

    /// Queues `job`; a gone worker drops it (sharing simply stops).
    fn run(&self, job: impl FnOnce(&dyn Clipboard) + Send + 'static) {
        let _ = self.jobs.send(Box::new(job));
    }
}

/// What an apply's write produced on the worker.
pub(super) enum AppliedWrite {
    /// A text-only offer written at once; its sequence number.
    Immediate(u64),
    /// A deferred write: its render-ask ticket and sequence number.
    Deferred(RenderTicket, u64),
}

/// A finished apply write, reported back to the engine.
pub(super) struct ApplyDone {
    /// The offerer.
    pub(super) peer: DeviceId,
    /// The session the offer came under.
    pub(super) session: u32,
    /// The offer's id.
    pub(super) offer_id: u64,
    /// `(wire format id, byte size)` pairs it advertised.
    pub(super) formats: Vec<(u8, u64)>,
    /// Its inlined text.
    pub(super) text: Option<String>,
    /// The write's outcome.
    pub(super) result: Result<AppliedWrite, ClipboardError>,
}

/// The offer we currently serve to the session peer: only its id is
/// fetchable — a fetch naming anything else gets `ClipboardGone` (I7,
/// latest-wins).
pub(super) struct LiveOffer {
    /// The session peer it was sent to.
    peer: DeviceId,
    /// The session it belongs to.
    session: u32,
    /// Its unguessable id.
    id: u64,
    /// `(wire format id, byte size)` pairs it advertised.
    formats: Vec<(u8, u64)>,
}

/// The session peer's offer placed on the local clipboard.
struct AppliedOffer {
    /// Who offered it.
    peer: DeviceId,
    /// The session it was offered under — a new leg to the same peer
    /// makes this offer's fetches unanswerable too.
    session: u32,
    /// Its id — fetches name it.
    id: u64,
    /// `(wire format id, byte size)` pairs it advertised; renders for
    /// formats outside this set fail without a fetch.
    formats: Vec<(u8, u64)>,
    /// The clipboard sequence our apply write got. A session-start
    /// offer that reads this seq back is the peer's own content coming
    /// home — an echo, not a copy — and must not be offered back.
    seq: u64,
    /// The inlined text payload, kept so a deferred `Text` render
    /// answers locally without a fetch.
    text: Option<Vec<u8>>,
    /// Payloads already fetched, by wire format id — renders answer
    /// from here and the materialising write carries them.
    cache: HashMap<u8, Vec<u8>>,
    /// Wire format ids still being prefetched.
    pending: Vec<u8>,
    /// The deferred write's render pump; `None` after an immediate
    /// write (a text-only offer, or once materialised). Dropping it
    /// ends the pump.
    _pump: Option<net::RenderPump>,
}

/// A `ClipboardFetch` we sent, waiting for the peer's channel answer.
struct FetchWait {
    /// Render asks parked on these bytes — none for a prefetch nobody
    /// has pasted yet.
    asks: Vec<yoink_platform::clipboard::RenderRequest>,
    /// When the fetch gives up (engine clock ms).
    deadline_ms: u64,
}

/// Clipboard sharing state: the worker owning the platform clipboard
/// plus the session-scoped book-keeping.
#[derive(Default)]
pub(super) struct ClipboardSync {
    /// The platform clipboard's worker; `None` shares nothing.
    pub(super) worker: Option<ClipWorker>,
    /// A `read` for an offer is on the worker.
    reading: bool,
    /// A newer change landed while `reading`: re-read for this peer
    /// once the in-flight result returns (it may be stale).
    read_again: Option<(DeviceId, u32)>,
    /// The peer+session tag we currently sync with — recomputed by
    /// `reconcile`, which also spots it changing (leg end, floor loss,
    /// link down).
    peer: Option<(DeviceId, u32)>,
    /// Our live offer to `peer`.
    live: Option<LiveOffer>,
    /// `peer`'s offer applied locally.
    applied: Option<AppliedOffer>,
    /// An applied offer whose session ended while its prefetch was
    /// still in flight: it finishes and materialises anyway, so a copy
    /// carried home outlives the leg it arrived on.
    settling: Option<AppliedOffer>,
    /// The newest offer id queued for apply — a materialising write
    /// for anything older would clobber it.
    latest_offer: Option<u64>,
    /// `(offer_id, format)` → the fetch in flight and its parked asks.
    outstanding: HashMap<(u64, u8), FetchWait>,
}

impl Engine {
    /// The clipboard worker, or `None` (no input stack, or the backend
    /// failed to start — sharing is simply off).
    fn clipboard(&self) -> Option<&ClipWorker> {
        self.clipboard_sync.worker.as_ref()
    }

    /// The peer's `allow_clipboard` setting (default on, spec 4.6).
    fn allows_clipboard(&self, peer: DeviceId) -> bool {
        self.settings
            .per_device
            .get(&peer.to_hex())
            .map(|perms| perms.allow_clipboard)
            .unwrap_or(true)
    }

    /// Who the clipboard syncs with: the `Remote` target while we
    /// control, else the floor-holding controller while controlled
    /// (A3 — at most one peer). Gated on an established session whose
    /// negotiated caps carry CLIPBOARD, the peer's toggle and
    /// `sharing_paused`.
    fn clipboard_peer(&self) -> Option<(DeviceId, u32)> {
        let control = self.control.as_ref()?;
        let (peer, session) = match control.phase() {
            ControlPhase::Remote {
                target, session, ..
            } => (target, session),
            _ => {
                // The floor holder while controlled — or the only
                // in-leg when our own input holds the floor: a copy
                // made with our own hands belongs to the session just
                // as much (alpha build 16: a local copy on the target
                // never reached the controller).
                let holder = control.floor_holder().or_else(|| {
                    let legs = control.in_leg_peers();
                    (legs.len() == 1).then(|| legs[0])
                })?;
                (holder, control.in_leg_session(holder)?)
            }
        };
        // Sharing is on by default; a PC that switched it off neither
        // offers nor applies — sharing needs it on at both ends.
        if !self.settings.clipboard_sharing {
            return None;
        }
        if self.settings.sharing_paused || !self.allows_clipboard(peer) {
            return None;
        }
        let session_row = self.sessions.get(&peer)?;
        if !session_row.capabilities.contains(Capabilities::CLIPBOARD) {
            return None;
        }
        Some((peer, session))
    }

    /// Recomputes the sync peer (leg end, floor change, link down,
    /// toggle flip, pause): on a change the old peer's live offer is
    /// revoked, the applied write's parked asks fail, and fetches for
    /// the torn-down peer answer `Gone`. Driven by the control tick so
    /// no transition can be missed.
    fn reconcile_clipboard(&mut self) {
        let now = self.clipboard_peer();
        // `peer` alone can miss a leg that both started and ended
        // between two ticks — a transition too short to ever have
        // been observed. The pieces are checked on their own instead:
        // a live offer or applied write whose peer+session no longer
        // matches the current sync peer is stale however briefly it
        // lived.
        let live_stale = self
            .clipboard_sync
            .live
            .as_ref()
            .is_some_and(|live| Some((live.peer, live.session)) != now);
        let applied_stale = self
            .clipboard_sync
            .applied
            .as_ref()
            .is_some_and(|applied| Some((applied.peer, applied.session)) != now);
        if self.clipboard_sync.peer == now && !live_stale && !applied_stale {
            return;
        }
        if live_stale && let Some(live) = self.clipboard_sync.live.take() {
            self.send_control(
                live.peer,
                ControlMessage::ClipboardRevoke { offer_id: live.id },
            );
        }
        if applied_stale {
            self.expire_applied();
        }
        self.clipboard_sync.peer = now;
        // The cursor carries its owner's clipboard: only the
        // controlling side offers on a peer transition — what was
        // copied before crossing is part of what the user carries
        // (A3). The controlled side must not: its grant goes out
        // before the controller knows the session started, so its
        // carry-over would always land first, apply on the
        // controller, and get the controller's own offer echo-skipped
        // — the target's clipboard would win every session and the
        // controller's contents would never ride across (alpha build
        // 15: "pc1's copy into pc2 wasn't working").
        if let Some((peer, session)) = now
            && self
                .control
                .as_ref()
                .is_some_and(|c| matches!(c.phase(), ControlPhase::Remote { .. }))
        {
            self.offer_current(peer, session);
        }
    }

    /// A local clipboard change: offer it to the session peer unless it
    /// is our own applied write (echo), privacy-flagged, gated, or
    /// carrying nothing we can express.
    pub(super) fn on_clipboard_change(
        &mut self,
        change: yoink_platform::clipboard::ClipboardChange,
    ) {
        // Echo suppression: a write we performed (applying the peer's
        // offer, or a stale ticket's render) is never offered back.
        if change.ours {
            return;
        }
        let Some((peer, session)) = self.clipboard_peer() else {
            return;
        };
        self.offer_current(peer, session);
    }

    /// Offers the local clipboard's current contents to `peer` under
    /// `session`: the shared body of a change-driven offer and the
    /// session-start "carry it with you" offer. Privacy-flagged,
    /// over-cap or empty contents are never offered.
    fn offer_current(&mut self, peer: DeviceId, session: u32) {
        let Some(worker) = self.clipboard() else {
            return;
        };
        if self.clipboard_sync.reading {
            self.clipboard_sync.read_again = Some((peer, session));
            return;
        }
        let net = self.net_tx.clone();
        worker.run(move |clip| {
            let result = clip.read();
            let _ = net.blocking_send(net::NetEvent::ClipboardRead {
                peer,
                session,
                result,
            });
        });
        self.clipboard_sync.reading = true;
    }

    /// The worker's `read` for [`Engine::offer_current`] returned: offer
    /// it if the session it was read for is still the sync peer and no
    /// newer change superseded it.
    pub(super) fn on_clipboard_read(
        &mut self,
        peer: DeviceId,
        session: u32,
        result: Result<ClipboardOffer, ClipboardError>,
    ) {
        self.clipboard_sync.reading = false;
        if let Some((peer, session)) = self.clipboard_sync.read_again.take() {
            self.offer_current(peer, session);
            return;
        }
        if self.clipboard_peer() != Some((peer, session)) {
            return;
        }
        let mut read = match result {
            Ok(read) => read,
            // Our own write (or an unrecognised copy) holds the
            // clipboard: nothing to offer, nothing wrong.
            Err(ClipboardError::Empty) => return,
            Err(e) => {
                tracing::info!(error = %e, "clipboard read failed; nothing offered");
                return;
            }
        };
        // The clipboard still holds exactly what `peer` offered and we
        // applied — a transition (or delayed event) trying to hand it
        // straight back is an echo, not a copy.
        if self.clipboard_sync.applied.as_ref().is_some_and(|applied| {
            applied.peer == peer && applied.session == session && applied.seq == read.seq
        }) {
            return;
        }
        // Privacy flags (password managers): never synced (phase-4).
        if read.excluded {
            tracing::info!("clipboard copy marked private by its app; not offered");
            return;
        }
        // The share cap (P4-T5): a copy advertising more than the
        // setting — or the wire's hard bound, whichever is smaller —
        // is never offered; the user hears it once per burst.
        let cap = self
            .settings
            .clipboard_max_bytes
            .min(yoink_proto::CLIPBOARD_FETCH_MAX as u64);
        let total = |formats: &[(ClipboardFormat, u64)]| -> u64 {
            formats.iter().map(|(_, size)| size).sum()
        };
        // A screenshot's bitmap is several times its PNG: over the cap,
        // the PNG alone still carries the picture.
        if total(&read.formats) > cap
            && read.formats.iter().any(|(f, _)| *f == ClipboardFormat::Png)
        {
            read.formats.retain(|(f, _)| *f != ClipboardFormat::Image);
        }
        if total(&read.formats) > cap {
            tracing::info!(
                bytes = total(&read.formats),
                cap,
                "clipboard copy over the share limit; not offered"
            );
            let peer_name = self
                .control_owned()
                .names
                .get(&peer)
                .cloned()
                .unwrap_or_else(|| peer.to_hex());
            self.raise(Notice::ClipboardTooLarge { peer_name, cap });
            return;
        }
        let formats: Vec<(u8, u64)> = read
            .formats
            .iter()
            .map(|(format, size)| (format.wire_id(), *size))
            .collect();
        if formats.is_empty() {
            return;
        }
        let offer_id = rand::random();
        let text = read.text.clone().map(ClipboardText);
        self.send_control(
            peer,
            ControlMessage::ClipboardOffer {
                offer_id,
                session,
                formats: formats.clone(),
                text,
            },
        );
        tracing::info!(peer = %peer.short_hex(), formats = ?formats, "clipboard offer sent");
        self.clipboard_sync.live = Some(LiveOffer {
            peer,
            session,
            id: offer_id,
            formats: formats.clone(),
        });
        self.record_share(ShareDirection::Out, peer, &formats);
    }

    /// A `ClipboardOffer`/`Revoke`/`Fetch`/`Gone` on the control stream.
    pub(super) fn on_clipboard_wire(&mut self, peer: DeviceId, msg: ControlMessage) {
        match msg {
            ControlMessage::ClipboardOffer {
                offer_id,
                session,
                formats,
                text,
            } => self.on_offer(peer, offer_id, session, formats, text),
            ControlMessage::ClipboardRevoke { offer_id } => {
                if self
                    .clipboard_sync
                    .applied
                    .as_ref()
                    .is_some_and(|a| a.id == offer_id)
                {
                    self.expire_applied();
                }
            }
            ControlMessage::ClipboardFetch { offer_id, format } => {
                self.serve_fetch(peer, offer_id, format);
            }
            ControlMessage::ClipboardGone { offer_id } => {
                let dead: Vec<u8> = self
                    .clipboard_sync
                    .outstanding
                    .keys()
                    .filter(|(id, _)| *id == offer_id)
                    .map(|(_, format)| *format)
                    .collect();
                for format in dead {
                    self.fetch_result(offer_id, format, None);
                }
            }
            _ => {}
        }
    }

    /// Applies a peer's offer: inline text writes at once; otherwise a
    /// deferred write advertises the formats and pastes fetch. Replaces
    /// the previously applied offer (latest-wins).
    fn on_offer(
        &mut self,
        peer: DeviceId,
        offer_id: u64,
        session: u32,
        formats: Vec<(u8, u64)>,
        text: Option<ClipboardText>,
    ) {
        // Only the current sync peer, only its live session's tag.
        if self.clipboard_peer() != Some((peer, session)) {
            tracing::info!(
                peer = %peer.short_hex(),
                session,
                "clipboard offer dropped: no live session with the offerer"
            );
            return;
        }
        let local: Vec<ClipboardFormat> = formats
            .iter()
            .filter_map(|(id, _)| ClipboardFormat::from_wire_id(*id))
            .collect();
        if local.is_empty() {
            return;
        }
        let text = text.map(|t| t.0);
        let Some(worker) = self.clipboard() else {
            tracing::info!("clipboard offer dropped: no clipboard backend");
            return;
        };
        // A text-only offer writes its payload at once — no deferred
        // formats to render. Either write runs on the worker; the
        // bookkeeping finishes in `on_clipboard_applied`.
        let immediate = (local == [ClipboardFormat::Text])
            .then(|| text.clone())
            .flatten();
        let net = self.net_tx.clone();
        worker.run(move |clip| {
            let result = match immediate {
                Some(body) => clip
                    .write(ClipboardWrite {
                        formats: vec![(ClipboardFormat::Text, body.into_bytes())],
                    })
                    .map(AppliedWrite::Immediate),
                None => clip
                    .write_deferred(local)
                    .map(|(ticket, seq)| AppliedWrite::Deferred(ticket, seq)),
            };
            let _ = net.blocking_send(net::NetEvent::ClipboardApplied(Box::new(ApplyDone {
                peer,
                session,
                offer_id,
                formats,
                text,
                result,
            })));
        });
        self.clipboard_sync.latest_offer = Some(offer_id);
    }

    /// An apply write finished on the worker: the applied offer takes
    /// over (latest-wins) — unless its session ended meanwhile, when a
    /// deferred write nobody can serve is settled at once.
    pub(super) fn on_clipboard_applied(&mut self, done: ApplyDone) {
        let ApplyDone {
            peer,
            session,
            offer_id,
            formats,
            text,
            result,
        } = done;
        let written = match result {
            Ok(written) => written,
            Err(e) => {
                tracing::warn!(error = %e, "clipboard apply failed");
                return;
            }
        };
        let live = self.clipboard_peer() == Some((peer, session));
        match written {
            // Real bytes survive the peer; only a live session records
            // the apply.
            AppliedWrite::Immediate(_) if !live => {}
            AppliedWrite::Immediate(seq) => {
                self.drop_applied();
                self.clipboard_sync.applied = Some(AppliedOffer {
                    peer,
                    session,
                    id: offer_id,
                    formats,
                    seq,
                    text: None,
                    cache: HashMap::new(),
                    pending: Vec::new(),
                    _pump: None,
                });
                tracing::info!(peer = %peer.short_hex(), "clipboard offer applied (text)");
                self.record_share(ShareDirection::In, peer, &self.applied_formats());
            }
            AppliedWrite::Deferred(..) if !live => self.settle(text.map(String::into_bytes)),
            AppliedWrite::Deferred(ticket, seq) => {
                self.drop_applied();
                let pump = net::spawn_render_pump(ticket, self.net_tx.clone());
                let text = text.map(String::into_bytes);
                // Everything the inline text does not already cover is
                // fetched now, not at paste time: the bytes then land
                // as a real write that outlives the session — copy,
                // cross home, paste (alpha build 19: images never
                // pasted because the leg ended first and its deferred
                // promise was cleared).
                let pending: Vec<u8> = formats
                    .iter()
                    .map(|(id, _)| *id)
                    .filter(|id| !(*id == ClipboardFormat::Text.wire_id() && text.is_some()))
                    .collect();
                self.clipboard_sync.applied = Some(AppliedOffer {
                    peer,
                    session,
                    id: offer_id,
                    formats: formats.clone(),
                    seq,
                    text,
                    cache: HashMap::new(),
                    pending: pending.clone(),
                    _pump: Some(pump),
                });
                tracing::info!(
                    peer = %peer.short_hex(),
                    formats = ?formats,
                    "clipboard offer applied (deferred); prefetching"
                );
                self.record_share(ShareDirection::In, peer, &formats);
                let deadline = self.clock.now_ms() + FETCH_TIMEOUT_MS;
                for format in pending {
                    self.send_control(peer, ControlMessage::ClipboardFetch { offer_id, format });
                    self.clipboard_sync.outstanding.insert(
                        (offer_id, format),
                        FetchWait {
                            asks: Vec::new(),
                            deadline_ms: deadline,
                        },
                    );
                }
            }
        }
    }

    /// `applied`'s formats for the activity record — kept a helper so
    /// the borrow ends before `record_share` mutates.
    fn applied_formats(&self) -> Vec<(u8, u64)> {
        self.clipboard_sync
            .applied
            .as_ref()
            .map(|a| a.formats.clone())
            .unwrap_or_default()
    }

    /// Clears the applied offer: the pump ends, its fetches and parked
    /// asks fail. A settling offer's fetches are left alone.
    fn drop_applied(&mut self) {
        if let Some(applied) = self.clipboard_sync.applied.take() {
            self.fail_fetches(applied.id);
        }
    }

    /// Resolves every fetch of `offer_id` `None` and forgets it.
    fn fail_fetches(&mut self, offer_id: u64) {
        let dead: Vec<(u64, u8)> = self
            .clipboard_sync
            .outstanding
            .keys()
            .filter(|(id, _)| *id == offer_id)
            .copied()
            .collect();
        for key in dead {
            if let Some(wait) = self.clipboard_sync.outstanding.remove(&key) {
                for ask in wait.asks {
                    ask.reply(None);
                }
            }
        }
    }

    /// The applied offer's session is over (phase-4 render-or-clear).
    /// Real bytes survive. A prefetch still in flight keeps running in
    /// the `settling` slot and materialises when it lands. Otherwise
    /// the deferred write cannot be served any more: it is rendered
    /// from the cached inline text and fetched bytes when there are
    /// any, and cleared outright otherwise — no later paste may hang
    /// for the platform's render timeout.
    fn expire_applied(&mut self) {
        let Some(applied) = self.clipboard_sync.applied.take() else {
            return;
        };
        if applied._pump.is_none() {
            self.fail_fetches(applied.id);
            return;
        }
        if !applied.pending.is_empty() {
            if let Some(old) = self.clipboard_sync.settling.take() {
                self.fail_fetches(old.id);
            }
            self.clipboard_sync.settling = Some(applied);
            return;
        }
        self.fail_fetches(applied.id);
        self.materialize(applied);
    }

    /// Writes `offer`'s inline text and fetched payloads as one real
    /// write — unless a newer offer is queued or applied, which must
    /// not be clobbered. With nothing to write the clipboard is
    /// cleared (an unservable promise must not linger). Returns the
    /// offer, now without its pump, when the write was queued.
    fn materialize(&mut self, mut offer: AppliedOffer) -> Option<AppliedOffer> {
        if self.clipboard_sync.latest_offer != Some(offer.id) {
            return None;
        }
        let mut formats: Vec<(ClipboardFormat, Vec<u8>)> = offer
            .text
            .clone()
            .map(|text| vec![(ClipboardFormat::Text, text)])
            .unwrap_or_default();
        for (id, bytes) in &offer.cache {
            if let Some(format) = ClipboardFormat::from_wire_id(*id)
                && !(format == ClipboardFormat::Text && offer.text.is_some())
            {
                formats.push((format, bytes.clone()));
            }
        }
        tracing::info!(
            formats = formats.len(),
            "clipboard offer materialised as a real write"
        );
        let worker = self.clipboard()?;
        worker.run(move |clip| {
            if let Err(e) = clip.write(ClipboardWrite { formats }) {
                tracing::warn!(error = %e, "clipboard materialising write failed");
            }
        });
        offer._pump = None;
        Some(offer)
    }

    /// Replaces an unservable deferred write: the cached inline text
    /// when there is one, an empty clipboard otherwise.
    fn settle(&self, text: Option<Vec<u8>>) {
        if let Some(worker) = self.clipboard() {
            let formats = text
                .map(|text| vec![(ClipboardFormat::Text, text)])
                .unwrap_or_default();
            worker.run(move |clip| {
                let _ = clip.write(ClipboardWrite { formats });
            });
        }
    }

    /// Answers a peer's `ClipboardFetch`: only for the live offer and
    /// only an advertised format (I7) — the payload rides a
    /// `clipboard` channel back to the fetcher.
    fn serve_fetch(&mut self, peer: DeviceId, offer_id: u64, format: u8) {
        let live = self.clipboard_sync.live.as_ref();
        let serve = live.is_some_and(|live| {
            live.peer == peer
                && live.id == offer_id
                && live.formats.iter().any(|(id, _)| *id == format)
                && self.clipboard_peer() == Some((peer, live.session))
        });
        tracing::info!(peer = %peer.short_hex(), format, served = serve, "clipboard fetch asked");
        let Some(fmt) = ClipboardFormat::from_wire_id(format) else {
            self.send_control(peer, ControlMessage::ClipboardGone { offer_id });
            return;
        };
        if !serve {
            self.send_control(peer, ControlMessage::ClipboardGone { offer_id });
            return;
        }
        let (Some(worker), Some(conn), Some(hello)) = (
            self.clipboard(),
            self.links.get(&peer).cloned(),
            self.local_hello(),
        ) else {
            return;
        };
        // The bytes are read on the worker (a screenshot is MiBs), then
        // the answer channel opens from the runtime.
        let runtime = tokio::runtime::Handle::current();
        worker.run(move |clip| {
            let payload = match clip.read_format(fmt) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    tracing::warn!(error = %e, format = ?fmt, "clipboard fetch: local read failed");
                    None
                }
            };
            runtime.spawn(net::clipboard_opener(
                conn, hello, offer_id, format, payload,
            ));
        });
    }

    /// A paste of a deferred format asked for its bytes: fetched bytes
    /// and inline `Text` answer at once; a format still prefetching
    /// parks the ask on that fetch; anything else fetches from the
    /// offering peer, parked until the answer or [`FETCH_TIMEOUT_MS`].
    pub(super) fn on_clipboard_render(&mut self, ask: yoink_platform::clipboard::RenderRequest) {
        let format = ask.format;
        let wire = format.wire_id();
        let sync = &mut self.clipboard_sync;
        // The pump of a settling offer still feeds asks here.
        let Some(offer) = sync.applied.as_ref().or(sync.settling.as_ref()) else {
            tracing::info!(format = ?format, "clipboard render declined: no applied offer");
            ask.reply(None);
            return;
        };
        if !offer.formats.iter().any(|(id, _)| *id == wire) {
            tracing::info!(format = ?format, "clipboard render declined: format not advertised");
            ask.reply(None);
            return;
        }
        if let Some(bytes) = offer.cache.get(&wire) {
            ask.reply(Some(bytes.clone()));
            return;
        }
        if format == ClipboardFormat::Text
            && let Some(text) = &offer.text
        {
            ask.reply(Some(text.clone()));
            return;
        }
        let (peer, offer_id, live) = (
            offer.peer,
            offer.id,
            sync.applied.as_ref().is_some_and(|a| a.id == offer.id),
        );
        if let Some(wait) = sync.outstanding.get_mut(&(offer_id, wire)) {
            wait.asks.push(ask);
            return;
        }
        if !live {
            ask.reply(None);
            return;
        }
        tracing::info!(
            peer = %peer.short_hex(),
            format = ?format,
            "clipboard render: fetching from the offerer"
        );
        self.send_control(
            peer,
            ControlMessage::ClipboardFetch {
                offer_id,
                format: wire,
            },
        );
        let deadline = self.clock.now_ms() + FETCH_TIMEOUT_MS;
        self.clipboard_sync.outstanding.insert(
            (offer_id, wire),
            FetchWait {
                asks: vec![ask],
                deadline_ms: deadline,
            },
        );
    }

    /// The offerer's fetch channel answered (or failed to).
    pub(super) fn on_clipboard_fetch_done(
        &mut self,
        peer: DeviceId,
        offer_id: u64,
        format: u8,
        result: Option<Vec<u8>>,
    ) {
        let sync = &self.clipboard_sync;
        let ours = [sync.applied.as_ref(), sync.settling.as_ref()]
            .into_iter()
            .flatten()
            .any(|offer| offer.id == offer_id && offer.peer == peer);
        if ours {
            self.fetch_result(offer_id, format, result);
        }
    }

    /// One fetch of `offer_id` finished (`None`: failed, gone or timed
    /// out): parked asks get the answer, the bytes join the offer's
    /// cache, and once nothing is pending the offer materialises as a
    /// real write.
    fn fetch_result(&mut self, offer_id: u64, format: u8, result: Option<Vec<u8>>) {
        let Some(wait) = self.clipboard_sync.outstanding.remove(&(offer_id, format)) else {
            return;
        };
        match &result {
            Some(bytes) => tracing::info!(format, bytes = bytes.len(), "clipboard fetch landed"),
            None => tracing::info!(format, "clipboard fetch came back empty"),
        }
        for ask in wait.asks {
            ask.reply(result.clone());
        }
        let sync = &mut self.clipboard_sync;
        let (offer, settling) = match (&mut sync.applied, &mut sync.settling) {
            (Some(a), _) if a.id == offer_id => (a, false),
            (_, Some(s)) if s.id == offer_id => (s, true),
            _ => return,
        };
        offer.pending.retain(|f| *f != format);
        if let Some(bytes) = result {
            offer.cache.insert(format, bytes);
        }
        if !offer.pending.is_empty() {
            return;
        }
        let taken = if settling {
            sync.settling.take()
        } else {
            sync.applied.take()
        };
        let Some(taken) = taken else {
            return;
        };
        let has_bytes = !taken.cache.is_empty();
        if settling {
            self.materialize(taken);
            return;
        }
        // Live: materialise once something real arrived; with nothing
        // fetched the deferred promise stays for paste-time retries.
        if has_bytes {
            let back = match self.materialize(taken) {
                Some(done) => done,
                None => return,
            };
            self.clipboard_sync.applied = Some(back);
        } else {
            self.clipboard_sync.applied = Some(taken);
        }
    }

    /// The control tick's clipboard work: recompute the sync peer, then
    /// fail fetches that outlived [`FETCH_TIMEOUT_MS`].
    pub(super) fn clipboard_tick(&mut self) {
        self.reconcile_clipboard();
        let now = self.clock.now_ms();
        let due: Vec<(u64, u8)> = self
            .clipboard_sync
            .outstanding
            .iter()
            .filter(|(_, wait)| wait.deadline_ms <= now)
            .map(|(key, _)| *key)
            .collect();
        for (offer_id, format) in due {
            tracing::info!(format, "clipboard fetch timed out");
            self.fetch_result(offer_id, format, None);
        }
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
