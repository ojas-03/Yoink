//! The GPUI shell (spec 3.3, P1-T8): one window whose root view renders
//! the core snapshot through the `yoink-ui-model` view models and sends
//! `yoink_core::Command`s. The pages live in [`crate::views`]; this file
//! owns the state they share and everything that is not drawing:
//!
//! - **Events.** Nothing polls. The core raises events on its engine
//!   thread; the root view awaits `EventReceiver::recv` on the foreground
//!   executor, routes pairing notices and join requests, then re-renders.
//! - **Tray.** A [`TrayIcon`] is spawned at startup. If the shell refuses
//!   it there is no tray and closing the window quits. Tray events arrive
//!   on an `async_channel` awaited by a foreground task.
//! - **Close.** Closing the window hides it to the tray when "Keep running
//!   in the tray" is on and the tray exists; otherwise it quits.
//! - **Quit.** Leaves the room first and waits (at most
//!   [`QUIT_LEAVE_TIMEOUT`]) for an idle snapshot, so members see "room
//!   closed" at once instead of a dropped connection.
//! - **Single instance.** A second launch signals the watcher thread,
//!   which un-hides and focuses this window.
//!
//! Win32 show/hide (`show_own_window`, `hide_own_window`) is called only
//! from foreground tasks, never inside a GPUI update: `ShowWindow` sends
//! messages to the window synchronously and GPUI's handlers would find the
//! app already borrowed.

use std::thread;
use std::time::{Duration, Instant};

use gpui::{
    App, AsyncApp, Bounds, Context, Entity, FocusHandle, IntoElement, Pixels, SharedString,
    Subscription, Task, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowOptions, div,
    prelude::*, px, size,
};
use yoink_core::{
    Command, CoreHandle, Event, Hotkey, Notice, RoomState, RoomTarget, Snapshot,
    WindowCatalog as _, WindowId,
};
use yoink_platform_windows::{
    SingleInstance, TrayEvent, TrayIcon, WinWindowCatalog, WindowPlace, fit_own_window,
    show_own_window, take_no_drops,
};
use yoink_ui_model::{
    ActiveModal, EditorModel, EditorState, HomeViewModel, HotkeyField, LinearEditor, MemberRow,
    RoomScreenViewModel, SLOT_COUNT, ScreenKind, WindowPicker, active_modal_from_snapshot,
    copy_window_rows, is_copying, validate_pairing_code, window_targets,
};

use crate::state::{
    CodePrompt, ModalKey, Nav, Page, QUIT_LEAVE_TIMEOUT, QuitFlow, QuitStep, TopologyPopup,
    TrayMenu, default_room_name, lockout_remaining, pairing_notice_indices_desc,
};
use crate::ui::keys::Cancel;
use crate::ui::{self, CharFilter, TextInput, TextInputEvent, gallery::Gallery, theme};
use crate::views::transfers::Copies;

/// Longest name the engine keeps (`yoink_proto::MAX_NAME_CHARS`).
const MAX_NAME_CHARS: usize = 64;
/// Longest "join by address" input: an IPv6 address with brackets and port.
const MAX_ADDRESS_CHARS: usize = 64;
/// Digits in a pairing code.
const CODE_DIGITS: usize = 6;
/// How long the layout page says why it cannot be saved.
const SNACKBAR_TIME: Duration = Duration::from_secs(7);
/// The window's size to start with, unless the screen is smaller.
const WINDOW_SIZE: (f32, f32) = (1120.0, 720.0);
/// It cannot be made smaller than this: the text would break after each letter.
const SMALLEST_WINDOW: (f32, f32) = (800.0, 480.0);
/// Longest hotkey field input; `ctrl+alt+shift+win+scrolllock` fits.
const MAX_HOTKEY_CHARS: usize = 40;

/// Starts the GPUI application and blocks until it exits. `title` names
/// the window and the tray icon. If Windows has started Yoink there is only that icon.
pub fn run(
    core: CoreHandle,
    instance: SingleInstance,
    title: String,
    by_windows: bool,
) -> anyhow::Result<()> {
    gpui_platform::application().run(move |cx: &mut App| {
        ui::keys::bind_keys(cx);
        let (tray_tx, tray_rx) = async_channel::unbounded::<TrayEvent>();
        let tray = match TrayIcon::spawn(&title, &title, by_windows, tray_tx) {
            Ok(tray) => Some(tray),
            Err(error) => {
                tracing::warn!(%error, "no tray icon; closing the window will quit");
                None
            }
        };
        // Without an icon nobody would find it.
        let hidden = by_windows && tray.is_some();
        let screen = cx.primary_display().map(|display| display.bounds().size);
        let fit = |wanted: f32, screen: Option<Pixels>| {
            px(screen.map_or(wanted, |screen| wanted.min(f32::from(screen) * 0.85)))
        };
        let window_size = size(
            fit(WINDOW_SIZE.0, screen.map(|s| s.width)),
            fit(WINDOW_SIZE.1, screen.map(|s| s.height)),
        );
        let smallest = size(px(SMALLEST_WINDOW.0), px(SMALLEST_WINDOW.1)).min(&window_size);
        let bounds = Bounds::centered(None, window_size, cx);
        let contents = (window_size.width.into(), window_size.height.into());
        let view_title = title.clone();
        let window_task = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(smallest),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.clone().into()),
                    ..Default::default()
                }),
                show: !hidden,
                focus: !hidden,
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    let mut view = YoinkView::new(core, view_title, tray, window, cx);
                    view.hidden = hidden;
                    view.never_shown = hidden.then_some(contents);
                    view
                })
            },
        );
        // The focus watcher owns the single-instance guard for the rest of
        // the process. It only sends on a channel: `App` and windows are
        // touched exclusively by the foreground tasks below. Requests made
        // before the window exists wait in the channel.
        let (focus_tx, focus_rx) = async_channel::unbounded::<()>();
        let watcher = thread::Builder::new()
            .name("yoink-focus-watch".into())
            .spawn(move || {
                while instance.wait_for_focus() {
                    if focus_tx.send_blocking(()).is_err() {
                        break;
                    }
                }
            });
        if let Err(error) = watcher {
            tracing::warn!(%error, "cannot start the single-instance focus watcher");
        }
        cx.spawn(async move |cx| {
            let window = match window_task.await {
                Ok(window) => window,
                Err(error) => {
                    tracing::error!(%error, "cannot open the main window");
                    return;
                }
            };
            if let Err(error) = take_no_drops(&title) {
                tracing::warn!(%error, "files can be dropped on the main window");
            }
            let tray_title = title.clone();
            cx.spawn(async move |cx| {
                while let Ok(event) = tray_rx.recv().await {
                    if !on_tray_event(event, window, &tray_title, cx) {
                        break;
                    }
                }
            })
            .detach();
            while focus_rx.recv().await.is_ok() {
                if !reveal_window(window, &title, cx) {
                    break;
                }
            }
        })
        .detach();
        if !hidden {
            cx.activate(true);
        }
    });
    Ok(())
}

/// Handles one tray event. Returns `false` once the window is gone.
fn on_tray_event(
    event: TrayEvent,
    window: WindowHandle<YoinkView>,
    title: &str,
    cx: &mut AsyncApp,
) -> bool {
    match event {
        // May repeat for one gesture; revealing twice is harmless.
        TrayEvent::OpenWindow => reveal_window(window, title, cx),
        TrayEvent::TogglePauseSharing => window
            .update(cx, |view, _, _| {
                let paused = view.core.snapshot().settings.sharing_paused;
                view.core.send(Command::SetSharingPaused(!paused));
            })
            .is_ok(),
        TrayEvent::ShowWindowOn(name) => {
            let picks = window.update(cx, |view, _, cx| view.pick_window_for(&name, cx));
            picks.is_ok() && reveal_window(window, title, cx)
        }
        TrayEvent::LeaveRoom => window
            .update(cx, |view, _, cx| {
                // The menu item is greyed out outside a room; a click
                // racing a state change is dropped here.
                if view.core.snapshot().room != RoomState::Idle {
                    view.leave_room(cx);
                }
            })
            .is_ok(),
        TrayEvent::Quit => {
            let asks = window.update(cx, |view, _, cx| {
                view.begin_quit(cx);
                view.quit.is_asking()
            });
            match asks {
                Ok(true) => reveal_window(window, title, cx),
                asks => asks.is_ok(),
            }
        }
    }
}

/// Shows (un-hides) and focuses the main window. Returns `false` once the
/// window is gone. Must run outside any GPUI update (see the module docs).
fn reveal_window(window: WindowHandle<YoinkView>, title: &str, cx: &mut AsyncApp) -> bool {
    // GPUI could do both, but it presses Alt for that, and the program in front gets it.
    let first = window.update(cx, |view, _, _| view.never_shown.take());
    if let Ok(Some(size)) = first
        && let Err(error) = fit_own_window(title, size, WindowPlace::Middle)
    {
        tracing::warn!(%error, "cannot place the main window");
    }
    if let Err(error) = show_own_window(title) {
        tracing::warn!(%error, "cannot show the main window");
    }
    window
        .update(cx, |view, _, cx| {
            view.hidden = false;
            cx.notify();
        })
        .is_ok()
}

/// When the current pairing lockout started.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Lockout {
    /// Seconds the host blocks pairing for.
    seconds: u32,
    /// When the notice arrived.
    since: Instant,
}

/// A message at the bottom of the page that goes away by itself.
pub(crate) struct Snackbar {
    /// What it says.
    pub(crate) text: SharedString,
    /// Takes it down; dropped, and so cancelled, with it.
    _timer: Task<()>,
}

/// What keyboard focus was last moved for; when it changes the root view
/// moves focus into the new dialog or back to the page.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FocusKey {
    /// A dialog is open.
    Modal(ModalKey),
    /// No dialog; this page and room screen are showing.
    Page(Page, ScreenKind),
}

/// The root view. The page views in [`crate::views`] are `impl` blocks on
/// it, so they share its fields.
pub(crate) struct YoinkView {
    /// Handle into the running engine.
    pub(crate) core: CoreHandle,
    /// The window title, used to hide and show the window.
    _title: String,
    /// The tray icon; `None` if the shell refused it.
    pub(crate) tray: Option<TrayIcon>,
    /// The window is hidden to the tray.
    pub(crate) hidden: bool,
    /// It has never been anywhere else, as Windows has started Yoink. It will be so large.
    never_shown: Option<(f32, f32)>,
    /// Which page is open.
    pub(crate) page: Page,
    /// Root focus: keeps the root on the key dispatch path before anything
    /// else has focus, so Tab reaches the traversal handlers.
    focus_handle: FocusHandle,
    /// The layout page's scene: focused while the page is open.
    pub(crate) topology_focus: FocusHandle,
    /// The layout page's model: the row of PCs the host arranges.
    pub(crate) linear: LinearEditor,
    /// Which picker pop-up the linear editor has open.
    pub(crate) topology_popup: Option<TopologyPopup>,
    /// The PC a window is to be shown on, and the windows there were when the
    /// user asked for that.
    window_picker: Option<WindowPicker>,
    /// Where a dragged card would land: the gap before this slot
    /// (0..=SLOT_COUNT). `None` when it would not move.
    pub(crate) linear_insert_at: Option<usize>,
    /// The slot a card is being dragged from.
    pub(crate) linear_dragging: Option<usize>,
    /// Where the cards stand (window x of their centers), as of the last
    /// pointer move of a drag.
    pub(crate) card_centers: [f32; SLOT_COUNT],
    /// The message at the bottom of the layout page, if any.
    pub(crate) snackbar: Option<Snackbar>,
    /// The latest room state the editor may load: members see it on
    /// Refresh.
    pub(crate) editor_state: EditorState,
    /// False until the editor has seen room state once: the very first
    /// sync loads whatever layout exists regardless of role.
    pub(crate) editor_seeded: bool,
    /// Marks the extent of the open dialog for its Tab trap.
    pub(crate) modal_focus: FocusHandle,
    /// The "Deny" button of the join approval dialog (focused first).
    pub(crate) deny_focus: FocusHandle,
    /// The "Create new identity" button.
    pub(crate) reset_focus: FocusHandle,
    /// The quit dialog's "Don't quit" button.
    pub(crate) stay_focus: FocusHandle,
    /// Home: name of a new room.
    pub(crate) room_name_input: Entity<TextInput>,
    /// The user typed in the room name; stop filling in the default.
    room_name_edited: bool,
    /// Home: "join by address" field.
    pub(crate) address_input: Entity<TextInput>,
    /// Why the typed address was refused.
    pub(crate) address_error: Option<String>,
    /// Pairing-code dialog: the code field.
    pub(crate) code_input: Entity<TextInput>,
    /// Why the typed code was refused.
    pub(crate) code_error: Option<String>,
    /// The join attempt the code dialog belongs to.
    pub(crate) code_prompt: CodePrompt,
    /// The current pairing lockout, if any.
    lockout: Option<Lockout>,
    /// Re-renders once a second while a lockout counts down.
    lockout_tick: Option<Task<()>>,
    /// Settings: the device name field.
    pub(crate) device_name_input: Entity<TextInput>,
    /// Settings: the take-back-control hotkey field.
    panic_hotkey_input: Entity<TextInput>,
    /// Settings: the lock-cursor hotkey field.
    lock_hotkey_input: Entity<TextInput>,
    /// Settings: the send-window hotkey field.
    window_hotkey_input: Entity<TextInput>,
    /// Why the typed hotkey was refused, per [`HotkeyField::ALL`] slot.
    hotkey_errors: [Option<String>; 3],
    /// The copy window, while files are pasted here.
    pub(crate) copies: Copies,
    /// The quit sequence.
    pub(crate) quit: QuitFlow,
    /// Quits anyway if leaving the room takes too long.
    quit_timer: Option<Task<()>>,
    /// The menu state last sent to the tray.
    tray_menu: Option<TrayMenu>,
    /// What focus was last moved for.
    focus_key: Option<FocusKey>,
    /// The developer gallery, if requested.
    gallery: Option<Entity<Gallery>>,
    /// Routes core events; dropped with the view.
    _event_pump: Task<()>,
    /// Text input subscriptions.
    _subscriptions: Vec<Subscription>,
}

impl YoinkView {
    /// Creates the view bound to `core`, starts awaiting its events and
    /// takes over the window's close button.
    fn new(
        core: CoreHandle,
        title: String,
        tray: Option<TrayIcon>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let events = core.events();
        let event_pump = cx.spawn_in(window, async move |this, cx| {
            while let Ok(first) = events.recv().await {
                let mut batch = vec![first];
                while let Ok(event) = events.try_recv() {
                    batch.push(event);
                }
                if this
                    .update_in(cx, |view, window, cx| {
                        view.on_core_events(batch, window, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            // Hiding or the quit flow decide what happens, so the close is
            // always vetoed while the view is alive.
            this.update(cx, |view, cx| view.on_close_requested(cx))
                .unwrap_or(true)
        });

        let device_name = core.snapshot().settings.device_name.clone();
        let room_name_input = cx.new(|cx| {
            let mut input = TextInput::new(cx, "Room name", MAX_NAME_CHARS, CharFilter::Any);
            input.set_text(&default_room_name(&device_name), cx);
            input
        });
        let address_input = cx.new(|cx| {
            TextInput::new(
                cx,
                "192.168.1.20 or 192.168.1.20:47800",
                MAX_ADDRESS_CHARS,
                CharFilter::AsciiGraphic,
            )
        });
        let code_input =
            cx.new(|cx| TextInput::new(cx, "6-digit code", CODE_DIGITS, CharFilter::Digits));
        let device_name_input =
            cx.new(|cx| TextInput::new(cx, "Device name", MAX_NAME_CHARS, CharFilter::Any));
        let hotkey_input = |placeholder: Hotkey, cx: &mut Context<Self>| {
            cx.new(|cx| {
                TextInput::new(
                    cx,
                    placeholder.to_string(),
                    MAX_HOTKEY_CHARS,
                    CharFilter::AsciiGraphic,
                )
            })
        };
        let panic_hotkey_input = hotkey_input(Hotkey::DEFAULT_PANIC, cx);
        let lock_hotkey_input = hotkey_input(Hotkey::DEFAULT_LOCK_CURSOR, cx);
        let window_hotkey_input = hotkey_input(Hotkey::DEFAULT_SEND_WINDOW, cx);
        let subscriptions = vec![
            cx.subscribe(
                &room_name_input,
                |this, _, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed => this.room_name_edited = true,
                    TextInputEvent::Submitted => this.create_room(cx),
                },
            ),
            cx.subscribe(
                &address_input,
                |this, _, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed => {
                        if this.address_error.take().is_some() {
                            cx.notify();
                        }
                    }
                    TextInputEvent::Submitted => this.join_by_address(cx),
                },
            ),
            cx.subscribe(
                &code_input,
                |this, _, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed => {
                        if this.code_error.take().is_some() {
                            cx.notify();
                        }
                    }
                    TextInputEvent::Submitted => this.submit_code(cx),
                },
            ),
            cx.subscribe(&device_name_input, |this, _, event: &TextInputEvent, cx| {
                if *event == TextInputEvent::Submitted {
                    this.save_device_name(cx);
                }
            }),
            Self::subscribe_hotkey(&panic_hotkey_input, HotkeyField::Panic, cx),
            Self::subscribe_hotkey(&lock_hotkey_input, HotkeyField::LockCursor, cx),
            Self::subscribe_hotkey(&window_hotkey_input, HotkeyField::SendWindow, cx),
        ];

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let gallery = ui::gallery::requested().then(|| cx.new(|cx| Gallery::new(window, cx)));
        let editor_state = EditorModel::state_from_snapshot(&core.snapshot());
        let mut view = Self {
            core,
            _title: title,
            tray,
            hidden: false,
            never_shown: None,
            page: Page::Main,
            focus_handle,
            topology_focus: cx.focus_handle(),
            linear: LinearEditor::new(),
            topology_popup: None,
            window_picker: None,
            linear_insert_at: None,
            linear_dragging: None,
            card_centers: [0.0; SLOT_COUNT],
            snackbar: None,
            editor_state,
            editor_seeded: false,
            modal_focus: cx.focus_handle(),
            deny_focus: cx.focus_handle(),
            reset_focus: cx.focus_handle(),
            stay_focus: cx.focus_handle(),
            room_name_input,
            room_name_edited: false,
            address_input,
            address_error: None,
            code_input,
            code_error: None,
            code_prompt: CodePrompt::default(),
            lockout: None,
            lockout_tick: None,
            device_name_input,
            panic_hotkey_input,
            lock_hotkey_input,
            window_hotkey_input,
            hotkey_errors: Default::default(),
            copies: Copies::default(),
            quit: QuitFlow::default(),
            quit_timer: None,
            tray_menu: None,
            focus_key: None,
            gallery,
            _event_pump: event_pump,
            _subscriptions: subscriptions,
        };
        view.sync_with_snapshot(cx);
        view
    }

    /// Handles a burst of core events, then re-renders once.
    fn on_core_events(&mut self, batch: Vec<Event>, window: &mut Window, cx: &mut Context<Self>) {
        for event in batch {
            match event {
                Event::SnapshotChanged => {}
                Event::Notice(notice) => {
                    if self.code_prompt.on_notice(&notice) {
                        self.code_error = None;
                        self.code_input
                            .update(cx, |input, cx| input.set_text("", cx));
                        if let Notice::PairingLockedOut { seconds } = notice {
                            self.start_lockout(seconds, cx);
                        }
                    }
                }
                Event::JoinRequested { name, .. } => {
                    // The dialog comes from the snapshot; the balloon makes
                    // sure a host who is not looking sees the request
                    // before the engine times it out.
                    let unseen = self.hidden || !window.is_window_active();
                    if let Some(tray) = self.tray.as_ref().filter(|_| unseen) {
                        tray.show_balloon(
                            "Join request",
                            &format!("{name} wants to join your room"),
                        );
                    }
                }
            }
        }
        self.sync_with_snapshot(cx);
        self.update_copy_window(cx);
        cx.notify();
    }

    /// Follows the latest snapshot: ends a finished join attempt, finishes
    /// a pending quit, keeps the tray, the editor model and the default
    /// room name current.
    fn sync_with_snapshot(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.core.snapshot();
        let editor_state = EditorModel::state_from_snapshot(&snapshot);
        // A refused publish puts the draft back into "unsent work".
        let layout_rejected = snapshot
            .notices
            .iter()
            .any(|n| matches!(n, Notice::LayoutUpdateRejected));
        if self.linear.publish_pending() && layout_rejected {
            self.linear.note_publish_rejected();
        }
        // Host edits stay in the draft until Save; members see the room
        // layout at join and on Refresh (or when the roster or their
        // role changes — a handover hands over the new truth either
        // way). A newer room revision in between flags the toolbar
        // hint instead of redrawing under them. The roster compare is
        // on the whole member record so online flips and renames still
        // refresh the page.
        let roster_changed = self.editor_state.members != editor_state.members;
        let role_changed = self.editor_state.editable != editor_state.editable;
        if editor_state.editable || role_changed || roster_changed || !self.editor_seeded {
            self.linear.sync(&editor_state);
            self.editor_seeded = true;
        }
        if role_changed && !editor_state.editable {
            // Stepped down to member: a picker open against the old
            // linear editor must not resurface on the read-only page.
            self.topology_popup = None;
        }
        self.editor_state = editor_state;
        if self.code_prompt.on_room_state(snapshot.room) {
            self.dismiss_pairing_notices();
            self.lockout = None;
        }
        if self.quit.on_room_state(snapshot.room) {
            self.finish_quit(cx);
            return;
        }
        if self.quit.is_asking() && !is_copying(&snapshot) {
            // Done as asked, unless there is something to read first.
            if copy_window_rows(&snapshot).is_empty() {
                self.quit(false, cx);
            } else {
                self.quit.stay();
            }
        }
        let paused = snapshot.settings.sharing_paused;
        let menu = TrayMenu::new(snapshot.room, paused, window_targets(&snapshot));
        if self.tray_menu.as_ref() != Some(&menu) {
            if let Some(tray) = &self.tray {
                tray.set_paused(menu.paused);
                tray.set_in_room(menu.leave_enabled);
                tray.set_others(menu.others.clone());
            }
            self.tray_menu = Some(menu);
        }
        if !self.room_name_edited {
            let name = default_room_name(&snapshot.settings.device_name);
            if self.room_name_input.read(cx).text() != name {
                self.room_name_input
                    .update(cx, |input, cx| input.set_text(&name, cx));
            }
        }
    }

    /// Starts counting down a pairing lockout of `seconds`.
    fn start_lockout(&mut self, seconds: u32, cx: &mut Context<Self>) {
        self.lockout = Some(Lockout {
            seconds,
            since: Instant::now(),
        });
        self.lockout_tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let running = this.update(cx, |view, cx| {
                    cx.notify();
                    view.lockout_seconds_left() > 0
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Seconds left of the current pairing lockout; 0 if none.
    pub(crate) fn lockout_seconds_left(&self) -> u32 {
        self.lockout
            .map(|lockout| lockout_remaining(lockout.seconds, lockout.since.elapsed()))
            .unwrap_or(0)
    }

    /// Dismisses every pairing notice in the snapshot.
    fn dismiss_pairing_notices(&self) {
        for index in pairing_notice_indices_desc(&self.core.snapshot().notices) {
            self.core.send(Command::DismissNotice { index });
        }
    }

    /// The window's close button (or Alt+F4). Returns `false` to veto the
    /// close: the quit flow quits the app (alpha ask — closing the
    /// window must not park Yoink in the tray).
    fn on_close_requested(&mut self, cx: &mut Context<Self>) -> bool {
        // The taskbar can close it too, and that is there for visitors.
        if self.core.snapshot().visitor_has_mouse {
            tracing::info!("a visitor cannot close Yoink");
        } else {
            self.begin_quit(cx);
        }
        false
    }

    /// Starts the quit flow (window close, or tray "Quit").
    pub(crate) fn begin_quit(&mut self, cx: &mut Context<Self>) {
        self.quit(is_copying(&self.core.snapshot()), cx);
    }

    /// The next step of the quit flow; `copying` asks the user first.
    pub(crate) fn quit(&mut self, copying: bool, cx: &mut Context<Self>) {
        match self.quit.request(self.core.snapshot().room, copying) {
            QuitStep::AskFirst => cx.notify(),
            QuitStep::AlreadyQuitting => {}
            QuitStep::QuitNow => self.finish_quit(cx),
            QuitStep::LeaveThenWait => {
                self.core.send(Command::LeaveRoom);
                self.quit_timer = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(QUIT_LEAVE_TIMEOUT).await;
                    let _ = this.update(cx, |view, cx| {
                        if view.quit.on_timeout() {
                            view.finish_quit(cx);
                        }
                    });
                }));
                cx.notify();
            }
        }
    }

    /// Removes the tray icon and quits the app.
    fn finish_quit(&mut self, cx: &mut Context<Self>) {
        // Dropping the icon removes it now rather than leaving a ghost
        // icon until the pointer passes over it.
        drop(self.tray.take());
        cx.quit();
    }

    /// Shows `text` at the bottom of the layout page for a few seconds.
    pub(crate) fn show_snackbar(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SNACKBAR_TIME).await;
            let _ = this.update(cx, |view, cx| {
                view.snackbar = None;
                cx.notify();
            });
        });
        self.snackbar = Some(Snackbar {
            text: text.into(),
            _timer: timer,
        });
        cx.notify();
    }

    /// Opens settings or goes back.
    pub(crate) fn navigate(&mut self, nav: Nav, cx: &mut Context<Self>) {
        let page = self.page.navigate(nav);
        if page != Page::Topology {
            self.topology_popup = None;
            self.snackbar = None;
        } else if !self.editor_state.editable {
            // Opening the page is as good as pressing Refresh.
            self.linear.sync(&self.editor_state);
        }
        if page == Page::Settings && self.page != Page::Settings {
            let settings = self.core.snapshot().settings.clone();
            self.device_name_input
                .update(cx, |input, cx| input.set_text(&settings.device_name, cx));
            for field in HotkeyField::ALL {
                let text = field.current(&settings).to_string();
                self.hotkey_input(field)
                    .update(cx, |input, cx| input.set_text(&text, cx));
            }
            self.hotkey_errors = Default::default();
        }
        self.page = page;
        cx.notify();
    }

    /// Home: "Create room", or Enter in the room name.
    pub(crate) fn create_room(&mut self, cx: &mut Context<Self>) {
        let typed = self.room_name_input.read(cx).text().trim().to_owned();
        let name = if typed.is_empty() {
            default_room_name(&self.core.snapshot().settings.device_name)
        } else {
            typed
        };
        self.core.send(Command::CreateRoom { name });
        cx.notify();
    }

    /// Home: a Join button on a discovered or saved room, or a valid
    /// typed address. `label` is what the user saw for the room.
    pub(crate) fn start_join(&mut self, target: RoomTarget, label: String, cx: &mut Context<Self>) {
        self.code_prompt.started_join(target.clone(), label);
        self.code_error = None;
        self.lockout = None;
        self.core.send(Command::JoinRoom { target, code: None });
        cx.notify();
    }

    /// Home: "Join" next to the address field, or Enter in it.
    pub(crate) fn join_by_address(&mut self, cx: &mut Context<Self>) {
        let parsed = HomeViewModel::validate_join_address(self.address_input.read(cx).text());
        match parsed {
            Ok(addr) => {
                self.address_error = None;
                self.start_join(RoomTarget::Address(addr), addr.to_string(), cx);
            }
            Err(message) => {
                self.address_error = Some(message);
                cx.notify();
            }
        }
    }

    /// Pairing dialog: "Join", or Enter.
    pub(crate) fn submit_code(&mut self, cx: &mut Context<Self>) {
        if self.lockout_seconds_left() > 0 {
            return;
        }
        let Some((target, _)) = self.code_prompt.visible_target() else {
            return;
        };
        let target = target.clone();
        let parsed = validate_pairing_code(self.code_input.read(cx).text());
        match parsed {
            Ok(code) => {
                self.code_error = None;
                self.code_prompt.submitted();
                self.code_input
                    .update(cx, |input, cx| input.set_text("", cx));
                self.core.send(Command::JoinRoom {
                    target,
                    code: Some(code),
                });
            }
            Err(message) => self.code_error = Some(message),
        }
        cx.notify();
    }

    /// Pairing dialog: "Cancel", or Escape.
    pub(crate) fn cancel_code(&mut self, cx: &mut Context<Self>) {
        self.code_prompt.cancel();
        self.code_error = None;
        self.lockout = None;
        self.code_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.dismiss_pairing_notices();
        cx.notify();
    }

    /// Room screen: "Leave room", or "Cancel" while joining.
    pub(crate) fn leave_room(&mut self, cx: &mut Context<Self>) {
        self.code_prompt.cancel();
        self.core.send(Command::LeaveRoom);
        cx.notify();
    }

    /// Room screen: "Close room for everyone" (the host only; members
    /// get no such button).
    pub(crate) fn close_room(&mut self, cx: &mut Context<Self>) {
        self.core.send(Command::CloseRoom);
        cx.notify();
    }

    /// Settings: "Save" next to the device name, or Enter in it.
    pub(crate) fn save_device_name(&mut self, cx: &mut Context<Self>) {
        let name = self.device_name_input.read(cx).text().to_owned();
        self.core.send(Command::UpdateDeviceName { name });
        cx.notify();
    }

    /// Settings: a hotkey field's text input.
    pub(crate) fn hotkey_input(&self, field: HotkeyField) -> &Entity<TextInput> {
        match field {
            HotkeyField::Panic => &self.panic_hotkey_input,
            HotkeyField::LockCursor => &self.lock_hotkey_input,
            HotkeyField::SendWindow => &self.window_hotkey_input,
        }
    }

    /// Settings: why a hotkey field's text was refused.
    pub(crate) fn hotkey_error(&mut self, field: HotkeyField) -> &mut Option<String> {
        &mut self.hotkey_errors[field as usize]
    }

    /// Clears a hotkey field's error on edit and saves it on Enter.
    fn subscribe_hotkey(
        input: &Entity<TextInput>,
        field: HotkeyField,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe(
            input,
            move |this, _, event: &TextInputEvent, cx| match event {
                TextInputEvent::Changed => {
                    if this.hotkey_error(field).take().is_some() {
                        cx.notify();
                    }
                }
                TextInputEvent::Submitted => this.save_hotkey(field, cx),
            },
        )
    }

    /// Settings: "Save" next to a hotkey field, or Enter in it. Text that
    /// does not make a usable hotkey shows an error and is not sent.
    pub(crate) fn save_hotkey(&mut self, field: HotkeyField, cx: &mut Context<Self>) {
        let text = self.hotkey_input(field).read(cx).text().to_owned();
        match field.parse(&text, &self.core.snapshot().settings) {
            Ok(hotkey) => {
                *self.hotkey_error(field) = None;
                self.core.send(field.command(hotkey));
                // Shows the canonical spelling of what was saved.
                let canonical = hotkey.to_string();
                self.hotkey_input(field)
                    .update(cx, |input, cx| input.set_text(&canonical, cx));
            }
            Err(message) => *self.hotkey_error(field) = Some(message),
        }
        cx.notify();
    }

    /// The dialog to show now.
    fn active_modal(&self, snapshot: &Snapshot) -> Option<ActiveModal> {
        if self.quit.is_asking() {
            return Some(ActiveModal::ConfirmQuit);
        }
        active_modal_from_snapshot(snapshot, self.code_prompt.visible_target())
            .or_else(|| self.window_picker.as_ref()?.modal(snapshot))
    }

    /// Room screen: "Show a window" in the row of another PC.
    pub(crate) fn pick_window(&mut self, on: &MemberRow, cx: &mut Context<Self>) {
        self.window_picker = Some(WindowPicker::new(on, WinWindowCatalog.list()));
        cx.notify();
    }

    /// Tray menu: the same for the PC with this name, if it is still there.
    fn pick_window_for(&mut self, name: &str, cx: &mut Context<Self>) {
        let room = RoomScreenViewModel::from_snapshot(&self.core.snapshot());
        let mut members = room.members.iter().filter(|m| m.can_show_window);
        if let Some(member) = members.find(|m| m.display_name == name) {
            if self.page != Page::Main {
                self.navigate(Nav::Back, cx);
            }
            self.pick_window(member, cx);
        }
    }

    /// The list of windows: one of them, or none with "Cancel" and Escape.
    pub(crate) fn picked_window(&mut self, window: Option<WindowId>, cx: &mut Context<Self>) {
        if let (Some(picker), Some(window)) = (self.window_picker.take(), window) {
            self.core.send(picker.command(window));
        }
        cx.notify();
    }

    /// Moves keyboard focus when a dialog opens or closes or the page
    /// changes: into the dialog's first control, or back to the root so
    /// Tab starts from the top of the new page.
    fn update_focus(&mut self, key: FocusKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_key.as_ref() == Some(&key) {
            return;
        }
        let target = match &key {
            FocusKey::Modal(ModalKey::Code(false)) => self.code_input.read(cx).focus_handle(),
            FocusKey::Modal(ModalKey::Code(true)) => self.modal_focus.clone(),
            FocusKey::Modal(ModalKey::Approve(_)) => self.deny_focus.clone(),
            FocusKey::Modal(ModalKey::Reset) => self.reset_focus.clone(),
            FocusKey::Modal(ModalKey::Quit) => self.stay_focus.clone(),
            FocusKey::Modal(ModalKey::PickWindow) => self.modal_focus.clone(),
            FocusKey::Page(Page::Topology, _) => self.topology_focus.clone(),
            FocusKey::Page(..) => self.focus_handle.clone(),
        };
        // The first frame keeps the page focus set in `new`, but a dialog
        // open from the start (identity reset) must still take focus so its
        // Tab trap engages.
        let keep_initial = self.focus_key.is_none() && matches!(key, FocusKey::Page(..));
        self.focus_key = Some(key);
        if !keep_initial {
            // After this frame, once the new elements are in the tree.
            window.defer(cx, move |window, cx| window.focus(&target, cx));
        }
    }
}

impl Render for YoinkView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = self.core.snapshot();
        let root = ui::keys::with_focus_traversal(
            div()
                .track_focus(&self.focus_handle)
                .relative()
                .flex()
                .flex_col()
                .size_full()
                .bg(theme::color(theme::BG))
                .text_color(theme::color(theme::TEXT)),
        )
        .on_action(cx.listener(|this, _: &Cancel, _, cx| {
            // Escape leaves Settings only when no dialog is open; dialogs
            // without a cancel action must not switch the page behind them.
            let dialog_open = this.active_modal(&this.core.snapshot()).is_some();
            if this.page == Page::Settings && !dialog_open {
                this.navigate(Nav::Back, cx);
            }
        }));
        if let Some(gallery) = &self.gallery {
            return root
                .child(div().flex_1().child(gallery.clone()))
                .into_any_element();
        }
        let modal = self.active_modal(&snapshot);
        let locked = self.lockout_seconds_left() > 0;
        let screen = ScreenKind::from_room_state(snapshot.room);
        let key = match &modal {
            Some(modal) => FocusKey::Modal(ModalKey::of(modal, locked)),
            None => FocusKey::Page(self.page, screen),
        };
        self.update_focus(key, window, cx);

        let root = root
            .child(self.render_header(&snapshot, cx))
            .when(snapshot.settings.sharing_paused, |root| {
                root.child(self.render_paused_bar(cx))
            });
        let root = match (self.page, screen) {
            // Scrolls by itself, below its toolbar.
            (Page::Topology, _) => root.child(self.render_topology(&snapshot, cx)),
            (Page::Settings, _) => root.child(
                div()
                    .id("page")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(self.render_settings(&snapshot, cx)),
            ),
            (Page::Main, ScreenKind::Home) => root.child(
                div()
                    .id("page")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(self.render_home(&snapshot, cx)),
            ),
            (Page::Main, _) => root.child(
                div()
                    .id("page")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(self.render_room(&snapshot, cx)),
            ),
        };
        match modal {
            Some(modal) => root
                .child(self.render_modal(modal, locked, cx))
                .into_any_element(),
            None => root.into_any_element(),
        }
    }
}
