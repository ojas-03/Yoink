//! Scripted fakes for the phase-3 input traits (spec 3.4): tests record
//! what the engine asks of the platform and drive capture, session and
//! foreground events by hand, so multi-device simulations never install
//! a real hook or call `SendInput`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use yoink_layout::{PxPoint, PxRect};
use yoink_platform::{
    CaptureConfig, CaptureEvent, CaptureMode, CaptureSink, CursorPresenter, ForegroundState,
    GuestSprite, HeldKey, HeldState, InputCapture, InputDevices, InputError, InputEvent,
    InputHeartbeat, InputInjector, MapPlacement, MouseButton, RoomMap, SessionEvent, SessionEvents,
    StayOn, TopologyOverlay, WindowId,
};

use crate::windows::FakeWindows;

/// Locks `mutex`, recovering it if a holder panicked: the scripted
/// state stays consistent after any single update.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The I1 fail-open bound in fake-clock milliseconds, mirroring
/// `WATCHDOG_MS` in `yoink-platform-windows`'s input capture (phase-3
/// §1.17): a heartbeat this stale can no longer justify swallowing.
const WATCHDOG_MS: u64 = 2_000;

/// The scripted state of a [`FakeInputCapture`].
#[derive(Debug)]
struct CaptureState {
    /// The sink `start` was given; `None` before the first `start` and
    /// after `stop`.
    sink: Option<CaptureSink>,
    /// The mode the fake is currently in (the watchdog reads this; the
    /// last `set_mode` or a watchdog-forced `Observe`).
    mode: CaptureMode,
    /// Every mode the fake has been put in, in order — `set_mode`
    /// calls and watchdog-forced `Observe` drops alike.
    modes: Vec<CaptureMode>,
    /// Every `configure` call, in order.
    configs: Vec<CaptureConfig>,
    /// Successful `start` calls.
    starts: u32,
    /// `stop` calls.
    stops: u32,
    /// `forget_held` calls.
    forgets: u32,
    /// The last `keep_escape` call.
    escape: bool,
    /// The mouse is lent, and so many events were kept since then.
    lent: Option<u64>,
    /// As many in all.
    kept: u64,
    /// Makes `start` fail with this error instead of recording.
    start_error: Option<InputError>,
}

impl Default for CaptureState {
    fn default() -> Self {
        Self {
            sink: None,
            mode: CaptureMode::Observe,
            modes: Vec::new(),
            configs: Vec::new(),
            starts: 0,
            stops: 0,
            forgets: 0,
            escape: false,
            lent: None,
            kept: 0,
            start_error: None,
        }
    }
}

/// A fake [`InputCapture`]: records modes, configs and the call
/// ordering, and pushes scripted events into the sink `start` gave it.
///
/// The fake runs its own millisecond clock (advanced by
/// [`FakeInputCapture::advance_ms`]) so tests can model the I1
/// watchdog: heartbeats stamp the clock, and while the mode is
/// [`CaptureMode::Swallow`] a heartbeat `WATCHDOG_MS` stale drops the
/// fake back to `Observe` and pushes [`CaptureEvent::WatchdogTripped`]
/// — the same contract the real capture's hook callbacks implement.
#[derive(Debug, Default, Clone)]
pub struct FakeInputCapture {
    /// `set_mode`/`configure` take `&self`, so the record lives behind
    /// a lock (never held across a `.await` — this is not a hot path).
    /// `Arc`-shared so a clone kept by the test observes the fake after
    /// it is boxed into [`InputDevices`].
    state: Arc<Mutex<CaptureState>>,
    /// The beat counter the returned [`FakeInputHeartbeat`] shares.
    beats: Arc<AtomicU64>,
    /// The fake's clock, in milliseconds; shared with the heartbeat
    /// handle so beats timestamp themselves.
    now_ms: Arc<AtomicU64>,
    /// Fake-clock timestamp of the most recent beat.
    last_beat_ms: Arc<AtomicU64>,
}

impl FakeInputCapture {
    /// A stopped fake with nothing recorded.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes [`InputCapture::start`] fail with `error` until cleared.
    pub fn fail_starts_with(&self, error: Option<InputError>) {
        lock(&self.state).start_error = error;
    }

    /// Queues a scripted event, as the input thread would. Silently
    /// dropped before `start` and after `stop`, like a dead hook.
    pub fn push_event(&self, event: CaptureEvent) {
        if let Some(sink) = &lock(&self.state).sink {
            let _ = sink.try_send(event);
        }
    }

    /// What this PC's own user does. While the mouse is lent, no program gets it.
    pub fn own(&self, event: InputEvent) {
        let mut state = lock(&self.state);
        let moves = matches!(event, InputEvent::MouseDelta { .. });
        let event = match &mut state.lent {
            Some(kept) => {
                *kept += u64::from(!moves);
                state.kept += u64::from(!moves);
                CaptureEvent::Kept(event)
            }
            None => CaptureEvent::Input(event),
        };
        if let Some(sink) = &state.sink {
            let _ = sink.try_send(event);
        }
    }

    /// How many events but movements no program has got, ever.
    pub fn kept(&self) -> u64 {
        lock(&self.state).kept
    }

    /// Whether the mouse is lent.
    pub fn is_lent(&self) -> bool {
        lock(&self.state).lent.is_some()
    }

    /// Every mode set so far, in order.
    pub fn modes(&self) -> Vec<CaptureMode> {
        lock(&self.state).modes.clone()
    }

    /// Every [`CaptureConfig`] applied so far, in order.
    pub fn configs(&self) -> Vec<CaptureConfig> {
        lock(&self.state).configs.clone()
    }

    /// Successful `start` calls.
    pub fn starts(&self) -> u32 {
        lock(&self.state).starts
    }

    /// `stop` calls.
    pub fn stops(&self) -> u32 {
        lock(&self.state).stops
    }

    /// `forget_held` calls (lock, unlock, suspend, resume).
    pub fn forgets(&self) -> u32 {
        lock(&self.state).forgets
    }

    /// Whether Escape reaches no program right now.
    pub fn keeps_escape(&self) -> bool {
        lock(&self.state).escape
    }

    /// The beats the heartbeat handles have written so far (I1).
    pub fn beats(&self) -> u64 {
        self.beats.load(Ordering::SeqCst)
    }

    /// Advances the fake's clock by `ms` and applies the I1 watchdog:
    /// while the fake is [`CaptureMode::Swallow`]-ing and the last beat
    /// is `WATCHDOG_MS` stale, the mode drops to `Observe` (recorded in
    /// [`FakeInputCapture::modes`]) and [`CaptureEvent::WatchdogTripped`]
    /// is pushed — so a simulated dead engine never keeps input
    /// swallowed for longer than 2 s.
    pub fn advance_ms(&self, ms: u64) {
        let now = self.now_ms.fetch_add(ms, Ordering::SeqCst) + ms;
        let mut state = lock(&self.state);
        if state.mode == CaptureMode::Swallow
            && now.saturating_sub(self.last_beat_ms.load(Ordering::SeqCst)) >= WATCHDOG_MS
        {
            state.mode = CaptureMode::Observe;
            state.modes.push(CaptureMode::Observe);
            if let Some(sink) = &state.sink {
                let _ = sink.try_send(CaptureEvent::WatchdogTripped);
            }
        }
    }

    /// The fake's current time in milliseconds.
    pub fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

impl InputCapture for FakeInputCapture {
    fn start(&mut self, sink: CaptureSink) -> Result<Arc<dyn InputHeartbeat>, InputError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.start_error {
            return Err(error);
        }
        state.starts += 1;
        state.sink = Some(sink);
        Ok(Arc::new(FakeInputHeartbeat {
            beats: Arc::clone(&self.beats),
            now_ms: Arc::clone(&self.now_ms),
            last_beat_ms: Arc::clone(&self.last_beat_ms),
        }))
    }

    fn set_mode(&self, mode: CaptureMode) {
        let mut state = lock(&self.state);
        state.mode = mode;
        state.modes.push(mode);
    }

    fn heartbeat(&self) {
        self.beats.fetch_add(1, Ordering::SeqCst);
        self.last_beat_ms
            .store(self.now_ms.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    fn configure(&self, config: CaptureConfig) {
        lock(&self.state).configs.push(config);
    }

    fn stop(&mut self) {
        let mut state = lock(&self.state);
        state.stops += 1;
        state.sink = None;
        state.lent = None;
    }

    fn forget_held(&self) {
        lock(&self.state).forgets += 1;
    }

    fn keep_escape(&self, on: bool) {
        lock(&self.state).escape = on;
    }

    fn lend(&self) {
        lock(&self.state).lent.get_or_insert(0);
    }

    fn end_lending(&self, done: u64) -> bool {
        let lent = &mut lock(&self.state).lent;
        let all = lent.is_none_or(|kept| kept == done);
        lent.take_if(|_| all);
        all
    }
}

/// The heartbeat handle [`FakeInputCapture::start`] returns: every beat
/// lands on the counter the fake reports through
/// [`FakeInputCapture::beats`].
#[derive(Debug)]
pub struct FakeInputHeartbeat {
    /// The shared beat counter.
    beats: Arc<AtomicU64>,
    /// The fake's clock, shared with [`FakeInputCapture`].
    now_ms: Arc<AtomicU64>,
    /// Where beats timestamp themselves for the watchdog.
    last_beat_ms: Arc<AtomicU64>,
}

impl InputHeartbeat for FakeInputHeartbeat {
    fn beat(&self) {
        self.beats.fetch_add(1, Ordering::SeqCst);
        self.last_beat_ms
            .store(self.now_ms.load(Ordering::SeqCst), Ordering::SeqCst);
    }
}

/// The scripted state of a [`FakeInputInjector`].
#[derive(Debug, Default)]
struct InjectorState {
    /// Every accepted inject plus the ups `release_all` replayed.
    injected: Vec<InputEvent>,
    /// `release_all` calls.
    releases: u32,
    /// What a scripted `inject` fails with until cleared.
    error: Option<InputError>,
    /// The held set `held()` reports.
    held: HeldState,
    /// Where each held button went down; the replayed up carries it.
    button_pos: BTreeMap<MouseButton, PxPoint>,
    /// The windows of this PC, and which one had the keyboard at each event.
    windows: Option<FakeWindows>,
    went_to: Vec<Option<WindowId>>,
}

impl InjectorState {
    fn put(&mut self, event: InputEvent) {
        self.injected.push(event);
        self.went_to
            .push(self.windows.as_ref().and_then(FakeWindows::front));
    }
}

/// A fake [`InputInjector`]: records injected events and tracks held
/// keys and buttons the way §1.5's real injector does. `Arc`-shared, so
/// a clone kept by the test observes the fake after it is boxed into
/// [`InputDevices`].
#[derive(Debug, Default, Clone)]
pub struct FakeInputInjector {
    /// The shared record.
    state: Arc<Mutex<InjectorState>>,
}

impl FakeInputInjector {
    /// A fake holding nothing.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every accepted event plus the ups `release_all` replayed, in
    /// order.
    pub fn injected(&self) -> Vec<InputEvent> {
        lock(&self.state).injected.clone()
    }

    /// The same with the window that had the keyboard then, from
    /// [`Self::watch`] on.
    pub fn went_to(&self) -> Vec<(InputEvent, Option<WindowId>)> {
        let state = lock(&self.state);
        let to = state.went_to.iter().copied();
        state.injected.iter().copied().zip(to).collect()
    }

    /// Looks from now on which of these windows has the keyboard.
    pub fn watch(&self, windows: &FakeWindows) {
        lock(&self.state).windows = Some(windows.clone());
    }

    /// `release_all` calls so far.
    pub fn releases(&self) -> u32 {
        lock(&self.state).releases
    }

    /// Makes every `inject` fail with `error` (for example
    /// [`InputError::Blocked`], the secure-desktop path) until cleared.
    pub fn set_error(&self, error: Option<InputError>) {
        lock(&self.state).error = error;
    }
}

impl InputInjector for FakeInputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.error {
            return Err(error);
        }
        state.put(*event);
        match *event {
            InputEvent::Key {
                scan_code,
                vk,
                extended,
                down,
            } => {
                let key = HeldKey {
                    scan_code,
                    vk,
                    extended,
                };
                if down {
                    state.held.keys.insert(key);
                } else {
                    state.held.keys.remove(&key);
                }
            }
            InputEvent::MouseButton { button, down, x, y } => {
                if down {
                    state.held.buttons.insert(button);
                    state.button_pos.insert(button, PxPoint { x, y });
                } else {
                    state.held.buttons.remove(&button);
                    state.button_pos.remove(&button);
                }
            }
            InputEvent::MouseMove { .. }
            | InputEvent::MouseDelta { .. }
            | InputEvent::Wheel { .. } => {}
        }
        Ok(())
    }

    fn release_all(&mut self) {
        let mut state = lock(&self.state);
        state.releases += 1;
        // I3: replays an up for everything still held — keys, and each
        // button at the position it went down. Must not fail.
        for key in std::mem::take(&mut state.held.keys) {
            state.put(InputEvent::Key {
                scan_code: key.scan_code,
                vk: key.vk,
                extended: key.extended,
                down: false,
            });
        }
        for (button, pos) in std::mem::take(&mut state.button_pos) {
            state.put(InputEvent::MouseButton {
                button,
                down: false,
                x: pos.x,
                y: pos.y,
            });
        }
        state.held.buttons.clear();
    }

    fn held(&self) -> HeldState {
        lock(&self.state).held.clone()
    }

    /// Recorded without a place, and never as held.
    fn press_for_hand(&mut self, button: MouseButton) -> Result<(), InputError> {
        let PxPoint { x, y } = PxPoint::default();
        let down = true;
        let press = InputEvent::MouseButton { button, down, x, y };
        lock(&self.state).put(press);
        Ok(())
    }

    /// Recorded, and never as held.
    fn redo(&mut self, event: &InputEvent) -> Result<(), InputError> {
        let mut state = lock(&self.state);
        state.put(*event);
        state.error.map_or(Ok(()), Err)
    }

    fn adopt(&mut self, button: MouseButton) {
        let mut state = lock(&self.state);
        state.held.buttons.insert(button);
        state.button_pos.insert(button, PxPoint::default());
    }
}

/// One recorded [`CursorPresenter`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorCall {
    /// `hide()`.
    Hidden,
    /// `show_at(point)`.
    ShownAt(PxPoint),
    /// `park()`.
    Parked,
    /// `lend(place)`, once for each time it is lent.
    Lent(Option<PxPoint>),
    /// `move_picture(point)`.
    Picture(PxPoint),
    /// `take_back(place)`.
    Back(Option<PxPoint>),
}

/// The scripted state of a [`FakeCursorPresenter`].
#[derive(Debug, Default)]
struct CursorState {
    /// Every call, in order.
    calls: Vec<CursorCall>,
    lent: bool,
    /// It takes a while until it is out of sight.
    slow: bool,
    /// What a scripted call fails with until cleared.
    error: Option<InputError>,
}

/// A fake [`CursorPresenter`]: records calls, with a scripted error
/// knob so engine tests can cover the failure paths. `Arc`-shared, so
/// a clone kept by the test observes the fake after it is boxed into
/// [`InputDevices`].
#[derive(Debug, Default, Clone)]
pub struct FakeCursorPresenter {
    /// The shared record.
    state: Arc<Mutex<CursorState>>,
}

impl FakeCursorPresenter {
    /// A fake with nothing recorded.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every call, in order.
    pub fn calls(&self) -> Vec<CursorCall> {
        lock(&self.state).calls.clone()
    }

    /// From now on it takes a while until a cursor that is lent is out of sight,
    /// or no longer.
    pub fn set_slow(&self, slow: bool) {
        lock(&self.state).slow = slow;
    }

    /// Makes every call fail with `error` until cleared — window
    /// creation and `SetCursorPos` can fail on the real impl.
    pub fn set_error(&self, error: Option<InputError>) {
        lock(&self.state).error = error;
    }
}

impl CursorPresenter for FakeCursorPresenter {
    fn hide(&mut self) -> Result<(), InputError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.error {
            return Err(error);
        }
        state.calls.push(CursorCall::Hidden);
        Ok(())
    }

    fn show_at(&mut self, at: PxPoint) -> Result<(), InputError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.error {
            return Err(error);
        }
        state.calls.push(CursorCall::ShownAt(at));
        Ok(())
    }

    fn park(&mut self) -> Result<(), InputError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.error {
            return Err(error);
        }
        state.calls.push(CursorCall::Parked);
        Ok(())
    }

    fn lend(&mut self, at: Option<PxPoint>) -> Result<bool, InputError> {
        let mut state = lock(&self.state);
        if let Some(error) = state.error {
            return Err(error);
        }
        if !std::mem::replace(&mut state.lent, true) {
            state.calls.push(CursorCall::Lent(at));
        }
        Ok(!state.slow)
    }

    fn move_picture(&mut self, at: PxPoint) {
        lock(&self.state).calls.push(CursorCall::Picture(at));
    }

    fn take_back(&mut self, at: Option<PxPoint>) -> Result<(), InputError> {
        let mut state = lock(&self.state);
        state.lent = false;
        state.calls.push(CursorCall::Back(at));
        state.error.map_or(Ok(()), Err)
    }
}

/// The scripted state of a [`FakeOverlay`].
#[derive(Debug, Default)]
struct OverlayState {
    /// Every map `set_map` was called with, in order.
    maps: Vec<Option<RoomMap>>,
    /// Every placement applied, in order.
    placements: Vec<MapPlacement>,
    /// Every guest-sprite set `set_guests` was called with, in order
    /// (phase-3b §P3b-C).
    guests: Vec<Vec<GuestSprite>>,
}

/// A fake [`TopologyOverlay`]: records maps, placements and guest
/// sprites. `Arc`-shared, so a clone kept by the test observes the fake
/// after it is boxed into [`InputDevices`].
#[derive(Debug, Default, Clone)]
pub struct FakeOverlay {
    /// The shared record.
    state: Arc<Mutex<OverlayState>>,
}

impl FakeOverlay {
    /// A fake with nothing recorded.
    pub fn new() -> Self {
        Self::default()
    }

    /// The map on screen, if any.
    pub fn map(&self) -> Option<RoomMap> {
        lock(&self.state).maps.last().cloned().flatten()
    }

    /// Every placement applied, in order.
    pub fn placements(&self) -> Vec<MapPlacement> {
        lock(&self.state).placements.clone()
    }

    /// Every guest-sprite set the fake was given, in order (phase-3b
    /// §P3b-C); the latest is what would be drawn.
    pub fn guests(&self) -> Vec<Vec<GuestSprite>> {
        lock(&self.state).guests.clone()
    }
}

impl TopologyOverlay for FakeOverlay {
    fn set_map(&mut self, map: Option<RoomMap>) {
        lock(&self.state).maps.push(map);
    }

    fn set_placement(&mut self, placement: MapPlacement) {
        lock(&self.state).placements.push(placement);
    }

    fn set_guests(&mut self, guests: Vec<GuestSprite>) {
        lock(&self.state).guests.push(guests);
    }
}

/// A fake [`SessionEvents`]: a scripted remote-session flag plus an
/// event queue the test drives explicitly (like [`crate::FakeDisplays`]).
/// `Arc`-shared, so a clone kept by the test can still drive events
/// after the fake is boxed into [`InputDevices`].
#[derive(Debug, Clone)]
pub struct FakeSessionEvents {
    /// What `remote_session()` reports.
    remote: Arc<AtomicBool>,
    /// The last `stay_on()`.
    on: Arc<Mutex<StayOn>>,
    /// Produces session events.
    tx: async_channel::Sender<SessionEvent>,
    /// The single queue every `events()` call clones.
    rx: async_channel::Receiver<SessionEvent>,
}

impl FakeSessionEvents {
    /// A fake reporting `remote` from `remote_session()`.
    pub fn new(remote: bool) -> Self {
        let (tx, rx) = async_channel::unbounded();
        Self {
            remote: Arc::new(AtomicBool::new(remote)),
            on: Arc::default(),
            tx,
            rx,
        }
    }

    /// Changes what `remote_session()` reports.
    pub fn set_remote(&self, remote: bool) {
        self.remote.store(remote, Ordering::SeqCst);
    }

    /// What the PC may not turn off by itself right now.
    pub fn stays_on(&self) -> StayOn {
        *self.on.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues a session event, as a `WTS_SESSION_*` notification or
    /// `WM_POWERBROADCAST` would.
    pub fn push_event(&self, event: SessionEvent) {
        let _ = self.tx.try_send(event);
    }
}

impl Default for FakeSessionEvents {
    fn default() -> Self {
        Self::new(false)
    }
}

impl SessionEvents for FakeSessionEvents {
    fn remote_session(&self) -> bool {
        self.remote.load(Ordering::SeqCst)
    }

    fn events(&self) -> async_channel::Receiver<SessionEvent> {
        self.rx.clone()
    }

    fn stay_on(&self, what: StayOn) {
        *self.on.lock().unwrap_or_else(PoisonError::into_inner) = what;
    }
}

/// A fake [`ForegroundState`]: a scripted exclusive-fullscreen flag.
/// `Arc`-shared, so a clone kept by the test can still flip the flag
/// after the fake is boxed into [`InputDevices`].
#[derive(Debug, Default, Clone)]
pub struct FakeForegroundState {
    /// What `exclusive_fullscreen()` reports.
    exclusive: Arc<AtomicBool>,
    /// Where Yoink's own window is, and whether it is in front.
    yoink: Arc<Mutex<(Option<PxRect>, bool)>>,
}

impl FakeForegroundState {
    /// A fake reporting `exclusive` from `exclusive_fullscreen()`.
    pub fn new(exclusive: bool) -> Self {
        Self {
            exclusive: Arc::new(AtomicBool::new(exclusive)),
            yoink: Arc::default(),
        }
    }

    /// Yoink's own window lies there now, and is in front or not.
    pub fn set_yoink(&self, at: Option<PxRect>, in_front: bool) {
        *lock(&self.yoink) = (at, in_front);
    }

    /// Changes what `exclusive_fullscreen()` reports.
    pub fn set_exclusive(&self, exclusive: bool) {
        self.exclusive.store(exclusive, Ordering::SeqCst);
    }
}

impl ForegroundState for FakeForegroundState {
    fn exclusive_fullscreen(&self) -> bool {
        self.exclusive.load(Ordering::SeqCst)
    }

    fn yoink_has_mouse(&self, PxPoint { x, y }: PxPoint) -> bool {
        let at = lock(&self.yoink).0;
        at.is_some_and(|at| (at.left..at.right).contains(&x) && (at.top..at.bottom).contains(&y))
    }

    fn yoink_has_keys(&self) -> bool {
        lock(&self.yoink).1
    }
}

/// A whole fake input stack (phase-3 §1.15): every trait of
/// [`InputDevices`] as a scripted fake. [`FakeInput::bundle`] packs it
/// for `EngineConfig::input`; every fake's record is `Arc`-shared, so a
/// clone kept before `bundle` still observes and scripts the engine's
/// copy.
#[derive(Debug, Default, Clone)]
pub struct FakeInput {
    /// Observes or swallows local input.
    pub capture: FakeInputCapture,
    /// Injects input and releases held keys.
    pub injector: FakeInputInjector,
    /// Hides, parks and restores the local cursor.
    pub cursor: FakeCursorPresenter,
    /// The strip mini-map overlay.
    pub overlay: FakeOverlay,
    /// Lock, suspend and remote-session notifications.
    pub session_events: FakeSessionEvents,
    /// Exclusive-fullscreen detection.
    pub foreground: FakeForegroundState,
    /// The fake clipboard (phase-4).
    pub clipboard: crate::FakeClipboard,
    /// Files dragged with the mouse (phase 5b).
    pub drags: crate::FakeDrags,
    /// The windows of this PC (phase 6).
    pub windows: crate::FakeWindows,
    /// Where windows of other PCs are shown (phase 6).
    pub stage: crate::FakeStage,
    /// The windows of this PC that have left it (phase 7).
    pub away: crate::FakeAway,
}

impl FakeInput {
    /// A fake stack in the default, console-session state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Packs the fakes into the platform bundle `EngineConfig::input`
    /// takes.
    pub fn bundle(self) -> InputDevices {
        InputDevices {
            capture: Box::new(self.capture),
            injector: Box::new(self.injector),
            cursor: Box::new(self.cursor),
            overlay: Box::new(self.overlay),
            session_events: Box::new(self.session_events),
            foreground: Box::new(self.foreground),
            clipboard: Some(Box::new(self.clipboard)),
            drags: Some(Box::new(self.drags)),
            windows: Some(std::sync::Arc::new(self.windows)),
            stage: Some(Box::new(self.stage)),
            away: Some(Box::new(self.away)),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::path::PathBuf;

    use yoink_core::{AppPaths, EngineConfig};

    use crate::{FakeClock, MemSecretStore};

    #[test]
    fn fake_capture_records_modes_and_heartbeats() {
        let (sink, rx) = async_channel::unbounded();
        let mut capture = FakeInputCapture::new();

        // Nothing is pushed before `start`.
        capture.push_event(CaptureEvent::PanicHotkey);
        assert!(rx.try_recv().is_err());

        let heartbeat = capture.start(sink).unwrap();
        capture.set_mode(CaptureMode::Observe);
        capture.set_mode(CaptureMode::Swallow);
        capture.configure(CaptureConfig::default());
        assert_eq!(
            capture.modes(),
            [CaptureMode::Observe, CaptureMode::Swallow]
        );
        assert_eq!(capture.configs(), [CaptureConfig::default()]);

        // The returned handle carries the engine's liveness beats (I1);
        // clones beat the same counter the fake reports — and so does
        // `heartbeat(&self)` on the capture object.
        let clone = Arc::clone(&heartbeat);
        heartbeat.beat();
        clone.beat();
        capture.heartbeat();
        assert_eq!(capture.beats(), 3);

        // Scripted events reach the sink `start` was given.
        let motion = InputEvent::MouseDelta { dx: 5, dy: -7 };
        capture.push_event(CaptureEvent::Input(motion));
        assert_eq!(rx.try_recv().unwrap(), CaptureEvent::Input(motion));

        // `stop` releases the sink; the cloneable handle keeps working.
        capture.stop();
        capture.push_event(CaptureEvent::PanicHotkey);
        assert!(rx.try_recv().is_err());
        heartbeat.beat();
        assert_eq!(capture.beats(), 4);
        assert_eq!((capture.starts(), capture.stops()), (1, 1));

        // A scripted start failure propagates and records no start.
        let mut broken = FakeInputCapture::new();
        broken.fail_starts_with(Some(InputError::Os(5)));
        let (sink2, _rx2) = async_channel::unbounded();
        assert!(matches!(broken.start(sink2), Err(InputError::Os(5))));
        assert_eq!(broken.starts(), 0);
        broken.fail_starts_with(None);
        let (sink3, _rx3) = async_channel::unbounded();
        assert!(broken.start(sink3).is_ok());
        assert_eq!(broken.starts(), 1);
    }

    #[test]
    fn fake_injector_tracks_held_and_releases() {
        let mut injector = FakeInputInjector::new();
        assert!(injector.held().keys.is_empty());
        assert!(injector.held().buttons.is_empty());

        let key_down = InputEvent::Key {
            scan_code: 0x1e,
            vk: 0x41,
            extended: false,
            down: true,
        };
        let button_down = InputEvent::MouseButton {
            button: MouseButton::Left,
            down: true,
            x: 10,
            y: 20,
        };
        injector.inject(&key_down).unwrap();
        injector.inject(&button_down).unwrap();
        injector
            .inject(&InputEvent::MouseMove { x: 11, y: 21 })
            .unwrap();

        let held = injector.held();
        assert_eq!(
            held.keys.iter().collect::<Vec<_>>(),
            [&HeldKey {
                scan_code: 0x1e,
                vk: 0x41,
                extended: false,
            }]
        );
        assert_eq!(
            held.buttons.iter().collect::<Vec<_>>(),
            [&MouseButton::Left]
        );

        // A matching up clears the hold without `release_all`.
        injector
            .inject(&InputEvent::Key {
                scan_code: 0x1e,
                vk: 0x41,
                extended: false,
                down: false,
            })
            .unwrap();
        assert!(injector.held().keys.is_empty());

        // A vk-only key (a media key, scan_code 0) is held too.
        injector
            .inject(&InputEvent::Key {
                scan_code: 0,
                vk: 0xad,
                extended: false,
                down: true,
            })
            .unwrap();
        assert_eq!(injector.held().keys.len(), 1);

        // `release_all` replays an up for every held input — the key,
        // and the button at the spot it went down — then clears (I3).
        injector.release_all();
        assert_eq!(injector.releases(), 1);
        let log = injector.injected();
        assert_eq!(
            &log[log.len() - 2..],
            [
                InputEvent::Key {
                    scan_code: 0,
                    vk: 0xad,
                    extended: false,
                    down: false,
                },
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    down: false,
                    x: 10,
                    y: 20,
                },
            ]
        );
        assert!(injector.held().keys.is_empty());
        assert!(injector.held().buttons.is_empty());
        // It never fails, even with nothing held.
        injector.release_all();
        assert_eq!(injector.releases(), 2);

        // A scripted failure propagates and holds nothing.
        injector.set_error(Some(InputError::Blocked));
        assert!(matches!(
            injector.inject(&key_down),
            Err(InputError::Blocked)
        ));
        assert!(injector.held().keys.is_empty());
        injector.set_error(None);
        injector.inject(&key_down).unwrap();
        assert_eq!(injector.held().keys.len(), 1);
    }

    #[test]
    fn fake_bundle_builds_engine_config() {
        let fake = FakeInput::new();
        fake.session_events.set_remote(true);
        fake.session_events.push_event(SessionEvent::Locked);
        fake.foreground.set_exclusive(true);

        let mut config = EngineConfig {
            paths: AppPaths::with_root(PathBuf::from("cfg"), PathBuf::from("data")),
            secrets: Arc::new(MemSecretStore),
            clock: Arc::new(FakeClock::new(0)),
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            enable_mdns: false,
            displays: None,
            rights: Arc::new(yoink_platform::OwnRights),
            autostart: None,
            by_windows: false,
            updates: None,
            input: Some(fake.bundle()),
        };
        assert!(config.input.is_some());

        // The boxed stack is a working one: every trait is reachable
        // through `InputDevices` the way the engine will call it.
        let input = config.input.as_mut().unwrap();
        let (sink, _rx) = async_channel::unbounded();
        let heartbeat = input.capture.start(sink).unwrap();
        heartbeat.beat();
        input.capture.set_mode(CaptureMode::Swallow);
        input.capture.configure(CaptureConfig::default());
        input.capture.stop();

        input
            .injector
            .inject(&InputEvent::MouseMove { x: 0, y: 0 })
            .unwrap();
        input.injector.release_all();
        input.cursor.hide().unwrap();
        input.cursor.park().unwrap();
        input.cursor.show_at(PxPoint { x: 100, y: 50 }).unwrap();
        // The scripted event survived the move into the bundle.
        assert_eq!(
            input.session_events.events().try_recv(),
            Ok(SessionEvent::Locked)
        );
        assert!(input.session_events.remote_session());
        assert!(input.foreground.exclusive_fullscreen());
    }

    #[test]
    fn fakes_satisfy_the_trait_bounds() {
        fn send_sync<T: Send + Sync>() {}
        fn send<T: Send>() {}
        send_sync::<FakeInputCapture>();
        send_sync::<FakeInputHeartbeat>();
        send::<FakeInputInjector>();
        send::<FakeCursorPresenter>();
        send::<FakeSessionEvents>();
        send_sync::<FakeForegroundState>();
        // The bundle moves to the engine thread.
        send::<InputDevices>();
    }
}
