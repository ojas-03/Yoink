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
//! - **Close.** Closing the window quits, unless a visitor from another PC
//!   does it.
//! - **Quit.** Leaves the room first and waits (at most
//!   [`QUIT_LEAVE_TIMEOUT`]) for an idle snapshot, so members see "room
//!   closed" at once instead of a dropped connection.
//! - **New version.** Once it is loaded, Yoink quits for it as it always does,
//!   and `main` changes over ([`crate::change`]).
//! - **Single instance.** A second launch signals the watcher thread,
//!   which un-hides and focuses this window. An installer asks it to quit
//!   the same way.
//!
//! - **Files.** What the user drops on the window goes to another PC. It says
//!   where that would be while something is dragged over it.
//!
//! Win32 show/hide (`show_own_window`, `hide_own_window`) is called only
//! from foreground tasks, never inside a GPUI update: `ShowWindow` sends
//! messages to the window synchronously and GPUI's handlers would find the
//! app already borrowed.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::thread;
use std::time::{Duration, Instant};

use gpui::{
    App, AsyncApp, Bounds, Context, Entity, FocusHandle, IntoElement, PathPromptOptions, Pixels,
    Point, ScrollHandle, SharedString, Subscription, Task, TitlebarOptions, Window,
    WindowAppearance, WindowBounds, WindowHandle, WindowOptions, div, point, prelude::*, px, size,
};
use yoink_core::{
    Command, CoreHandle, Event, Hotkey, Notice, RoomState, RoomTarget, Snapshot, UpdateState,
    Version, WindowCatalog as _, WindowId,
};
use yoink_platform_windows::{
    Asked, FileDrop, SingleInstance, TrayEvent, TrayIcon, WinWindowCatalog, WindowPlace,
    fit_own_window, show_own_window, take_drops, yield_foreground,
};
use yoink_ui_model::{
    ActiveModal, ConnectViewModel, Desk, DeskState, HotkeyField, LayoutChange, PcsViewModel,
    PeerId, WindowPicker, active_modal_from_snapshot, copy_window_rows, hotkey_text, is_copying,
    validate_pairing_code, window_targets,
};

use crate::change;
use crate::profile::Launch;
use crate::state::{
    CodePrompt, Dialog, Done, DropSpots, Ended, Held, ModalKey, Page, QUIT_LEAVE_TIMEOUT, QuitFlow,
    QuitStep, TrayMenu, default_room_name, lockout_remaining, pairing_notice_indices_desc,
    pressed_keys,
};
use crate::ui::keys::Cancel;
use crate::ui::theme::{self, Ink, Typeset, color, space};
use crate::ui::{self, CharFilter, TextInput, TextInputEvent};
use crate::views::desk::Moving;

/// Little pictures of one window: how it looks, and its program's own picture.
/// Both as the graphics card wants them, made once on the thread that draws
/// them and never copied again.
#[derive(Default)]
pub(crate) struct Previews {
    /// By window: what there is of it so far.
    pub windows: std::collections::HashMap<WindowId, WindowPreview>,
}

/// What there is of one of them.
#[derive(Clone, Default)]
pub(crate) struct WindowPreview {
    /// The window itself.
    pub picture: Option<std::sync::Arc<gpui::RenderImage>>,
    /// Its program's picture.
    pub icon: Option<std::sync::Arc<gpui::RenderImage>>,
}

/// As the graphics card wants it: the pixels are blue, green, red, alpha
/// already, as Windows gives them.
fn as_image(preview: yoink_platform_windows::Preview) -> Option<std::sync::Arc<gpui::RenderImage>> {
    let buffer = image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(
        preview.wide,
        preview.high,
        preview.pixels,
    )?;
    Some(std::sync::Arc::new(gpui::RenderImage::new(
        smallvec::smallvec![image::Frame::new(buffer)],
    )))
}

/// Draws the little pictures of one window into `previews` — on a thread of
/// their own, for a window that hangs answering must never hold back Yoink's.
fn capture_preview(window: WindowId, previews: &std::sync::Mutex<Previews>) {
    let picture = yoink_platform_windows::thumbnail(window, (480, 300)).and_then(as_image);
    let icon = yoink_platform_windows::icon_preview(window, 48).and_then(as_image);
    tracing::info!(picture = picture.is_some(), icon = icon.is_some(),);
    let preview = WindowPreview { picture, icon };
    let mut previews = previews.lock().unwrap_or_else(|dead| dead.into_inner());
    previews.windows.insert(window, preview);
}
use crate::views::transfers::Copies;
use crate::views::undecided;

/// Longest name the engine keeps (`yoink_proto::MAX_NAME_CHARS`).
const MAX_NAME_CHARS: usize = 64;
/// Longest "join by address" input: an IPv6 address with brackets and port.
const MAX_ADDRESS_CHARS: usize = 64;
/// Digits in a pairing code.
const CODE_DIGITS: usize = 6;
/// How long a message at the bottom stays.
const SNACKBAR_TIME: Duration = Duration::from_secs(7);
/// How long a button says that it has done its work.
const DONE_TIME: Duration = Duration::from_millis(1_200);
/// How often the page is drawn anew without a reason: it says how long ago things were.
const REDRAW: Duration = Duration::from_secs(20);
/// The window's size to start with, unless the screen is smaller.
const WINDOW_SIZE: (f32, f32) = (1100.0, 760.0);
/// It cannot be made smaller than this: the text would break after each letter.
const SMALLEST_WINDOW: (f32, f32) = (680.0, 480.0);
/// Longest hotkey field input; `ctrl+alt+shift+win+scrolllock` fits.
const MAX_HOTKEY_CHARS: usize = 40;

/// Starts the GPUI application and blocks until it exits, and says why it does. If
/// Windows has started Yoink there is only the tray icon at first.
pub fn run(core: CoreHandle, instance: SingleInstance, launch: &Launch) -> anyhow::Result<Ended> {
    let (title, by_windows) = (launch.window_title.clone(), launch.by_windows);
    let updated = launch.updated;
    let ended = Rc::new(Cell::new(Ended::Quit));
    let (asked_tx, asked_rx) = async_channel::unbounded::<Asked>();
    let (view_ended, questions) = (ended.clone(), asked_rx.clone());
    let app = gpui_platform::application();
    app.run(move |cx: &mut App| {
        ui::keys::bind_keys(cx);
        theme::find_fonts(cx);
        theme::follow_windows(is_light(cx.window_appearance()));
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
                    view.ended = view_ended;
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
        let watcher = thread::Builder::new()
            .name("yoink-focus-watch".into())
            .spawn(move || {
                while let Some(asked) = instance.wait() {
                    if asked_tx.send_blocking(asked).is_err() {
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
            let (drop_tx, drop_rx) = async_channel::unbounded();
            if let Err(error) = take_drops(&title, &drop_tx) {
                tracing::warn!(%error, "no files can be dropped on the main window");
            }
            drop(drop_tx);
            theme::dress(&title);
            cx.spawn(async move |cx| {
                while let Ok(event) = drop_rx.recv().await {
                    let told = window.update(cx, |view, _, cx| view.on_file_drop(event, cx));
                    if told.is_err() {
                        break;
                    }
                }
            })
            .detach();
            if updated {
                change::say_here();
                let text = format!("This is Yoink {} now.", Version::this());
                let _ = window.update(cx, |view, _, cx| view.show_snackbar(text, cx));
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
            while let Ok(asked) = asked_rx.recv().await {
                let is_there = match asked {
                    Asked::Focus => reveal_window(window, &title, cx),
                    Asked::Quit => on_tray_event(TrayEvent::Quit, window, &title, cx),
                };
                if !is_there {
                    break;
                }
            }
        })
        .detach();
        if !hidden {
            cx.activate(true);
        }
    });
    // The watcher ends at the next question, and lets go of the name.
    questions.close();
    Ok(ended.get())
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
                view.begin_quit(Ended::Quit, cx);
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
    /// No dialog; this page is showing.
    Page(Page),
}

/// The root view. The page views in [`crate::views`] are `impl` blocks on
/// it, so they share its fields.
pub(crate) struct YoinkView {
    /// Handle into the running engine.
    pub(crate) core: CoreHandle,
    /// The window title, which finds the window.
    title: String,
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
    pub(crate) focus_handle: FocusHandle,
    /// How far the page is scrolled. The wheel over the header moves it too.
    pub(crate) page_scroll: ScrollHandle,
    /// The PCs in the order they stand in.
    pub(crate) desk: Desk,
    /// The one that the page says more about; the first other one if nothing was chosen.
    pub(crate) chosen: Option<PeerId>,
    /// A PC is being dragged to another place on the desk.
    pub(crate) moving: Option<Moving>,
    /// The dialog that the user has opened on the page of the PCs.
    pub(crate) dialog: Option<Dialog>,
    /// Where files could be dropped, as of the last time the page was drawn.
    pub(crate) drop_spots: DropSpots,
    /// Files are being held over the window.
    pub(crate) held: Option<Held>,
    /// The PC a window is to be shown on, and the windows there were when the
    /// user asked for that.
    window_picker: Option<WindowPicker>,
    /// Little pictures of those windows, as a thread that draws them hands
    /// them over; emptied when the choosing ends.
    pub(crate) window_previews: Option<std::sync::Arc<std::sync::Mutex<Previews>>>,
    /// The message at the bottom of the window, if any.
    pub(crate) snackbar: Option<Snackbar>,
    /// The button that has just done something, until it says so no more.
    done: Option<(Done, Task<()>)>,
    /// Marks the extent of the open dialog for its Tab trap.
    pub(crate) modal_focus: FocusHandle,
    /// The "Deny" button of the join approval dialog (focused first).
    pub(crate) deny_focus: FocusHandle,
    /// The "Create new identity" button.
    pub(crate) reset_focus: FocusHandle,
    /// The quit dialog's "Don't quit" button.
    pub(crate) stay_focus: FocusHandle,
    /// The field for an address is there.
    pub(crate) by_address: bool,
    /// The address of a PC that is not in the list.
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
    /// Why it quits, for whoever has started this.
    ended: Rc<Cell<Ended>>,
    /// A new version is loaded, and Yoink has tried to restart for it.
    update_ready: bool,
    /// Quits anyway if leaving the room takes too long.
    quit_timer: Option<Task<()>>,
    /// The menu state last sent to the tray.
    tray_menu: Option<TrayMenu>,
    /// What focus was last moved for.
    focus_key: Option<FocusKey>,
    /// Draws the page anew now and then.
    _redraw: Task<()>,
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

        let address_input = cx.new(|cx| {
            TextInput::new(
                cx,
                "Address of the other PC",
                "192.168.1.20",
                MAX_ADDRESS_CHARS,
                CharFilter::AsciiGraphic,
            )
        });
        let code_input =
            cx.new(|cx| TextInput::new(cx, "Code", "6 digits", CODE_DIGITS, CharFilter::Digits));
        let device_name_input = cx
            .new(|cx| TextInput::new(cx, "Name", "Computer name", MAX_NAME_CHARS, CharFilter::Any));
        let hotkey_input = |field: HotkeyField, placeholder: Hotkey, cx: &mut Context<Self>| {
            cx.new(|cx| {
                TextInput::new(
                    cx,
                    field.label(),
                    hotkey_text(placeholder),
                    MAX_HOTKEY_CHARS,
                    CharFilter::Any,
                )
                .for_keys(pressed_keys)
            })
        };
        let panic_hotkey_input = hotkey_input(HotkeyField::Panic, Hotkey::DEFAULT_PANIC, cx);
        let lock_hotkey_input =
            hotkey_input(HotkeyField::LockCursor, Hotkey::DEFAULT_LOCK_CURSOR, cx);
        let window_hotkey_input =
            hotkey_input(HotkeyField::SendWindow, Hotkey::DEFAULT_SEND_WINDOW, cx);
        let mut subscriptions = vec![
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
            Self::on_enter(&device_name_input, window, cx),
            Self::on_left(&device_name_input, window, cx, Self::save_device_name),
            Self::on_left(&panic_hotkey_input, window, cx, |this, cx| {
                this.save_hotkey(HotkeyField::Panic, cx);
            }),
            Self::on_left(&lock_hotkey_input, window, cx, |this, cx| {
                this.save_hotkey(HotkeyField::LockCursor, cx);
            }),
            Self::on_left(&window_hotkey_input, window, cx, |this, cx| {
                this.save_hotkey(HotkeyField::SendWindow, cx);
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.follow_windows(window, cx);
            }),
            // The accent colour has no news of its own.
            cx.observe_window_activation(window, |this, window, cx| {
                this.follow_windows(window, cx);
            }),
        ];
        let hotkeys = [
            (&panic_hotkey_input, HotkeyField::Panic),
            (&lock_hotkey_input, HotkeyField::LockCursor),
            (&window_hotkey_input, HotkeyField::SendWindow),
        ];
        for (input, field) in hotkeys {
            subscriptions.extend(Self::subscribe_hotkey(input, field, window, cx));
        }

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let redraw = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(REDRAW).await;
                let drawn = this.update(cx, |view: &mut Self, cx| {
                    if !view.hidden {
                        cx.notify();
                    }
                });
                if drawn.is_err() {
                    break;
                }
            }
        });
        let mut view = Self {
            core,
            title,
            tray,
            hidden: false,
            never_shown: None,
            page: Page::default(),
            focus_handle,
            page_scroll: ScrollHandle::new(),
            desk: Desk::default(),
            chosen: None,
            moving: None,
            dialog: None,
            drop_spots: DropSpots::default(),
            held: None,
            window_picker: None,
            window_previews: None,
            snackbar: None,
            done: None,
            modal_focus: cx.focus_handle(),
            deny_focus: cx.focus_handle(),
            reset_focus: cx.focus_handle(),
            stay_focus: cx.focus_handle(),
            by_address: false,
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
            ended: Rc::default(),
            update_ready: false,
            quit_timer: None,
            tray_menu: None,
            focus_key: None,
            _redraw: redraw,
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
                    } else if notice == Notice::LayoutUpdateRejected {
                        self.desk.refused();
                    }
                }
                Event::JoinRequested { name, .. } => {
                    // The dialog comes from the snapshot; the balloon makes
                    // sure a host who is not looking sees the request
                    // before the engine times it out.
                    let unseen = self.hidden || !window.is_window_active();
                    if let Some(tray) = self.tray.as_ref().filter(|_| unseen) {
                        tray.show_balloon(
                            &format!("{name} wants to connect"),
                            "Open Yoink to let it in.",
                        );
                    }
                }
            }
        }
        self.sync_with_snapshot(cx);
        self.update_copy_window(cx);
        let name = self.device_name_input.read(cx).focus_handle();
        if !name.is_focused(window) {
            self.show_device_name(cx);
        }
        cx.notify();
    }

    /// Follows the latest snapshot: ends a finished attempt to connect, finishes a pending
    /// quit, and keeps the tray and the desk current.
    fn sync_with_snapshot(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.core.snapshot();
        self.desk.sync(&DeskState::from_snapshot(&snapshot));
        self.send_desk();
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
        let ready = matches!(snapshot.update, UpdateState::Ready(_));
        if ready && !std::mem::replace(&mut self.update_ready, ready) {
            self.begin_quit(Ended::ForUpdate, cx);
        }
        let paused = snapshot.settings.sharing_paused;
        let others = window_targets(&snapshot).into_iter().map(|(_, name)| name);
        let menu = TrayMenu::new(snapshot.room, paused, others.collect());
        if self.tray_menu.as_ref() != Some(&menu) {
            if let Some(tray) = &self.tray {
                tray.set_paused(menu.paused);
                tray.set_in_room(menu.leave_enabled);
                tray.set_others(menu.others.clone());
            }
            self.tray_menu = Some(menu);
        }
    }

    /// The room gets what is new on the desk.
    pub(crate) fn send_desk(&mut self) {
        if let Some(change) = self.desk.send() {
            let LayoutChange {
                base_revision,
                layout,
            } = change;
            self.core.send(Command::ReplaceLayout {
                base_revision,
                layout,
            });
        }
    }

    /// Windows has got another look, or may have.
    fn follow_windows(&mut self, window: &Window, cx: &mut Context<Self>) {
        if theme::follow_windows(is_light(window.appearance())) {
            theme::dress(&self.title);
            cx.refresh_windows();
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
            self.begin_quit(Ended::Quit, cx);
        }
        false
    }

    /// Starts the quit flow (window close, tray "Quit", or a new version).
    pub(crate) fn begin_quit(&mut self, why: Ended, cx: &mut Context<Self>) {
        if !self.quit.is_quitting() {
            self.ended.set(why);
        }
        self.quit(is_copying(&self.core.snapshot()), cx);
    }

    /// The next step of the quit flow; `copying` asks the user first.
    pub(crate) fn quit(&mut self, copying: bool, cx: &mut Context<Self>) {
        match self.quit.request(self.core.snapshot().room, copying) {
            QuitStep::AskFirst => cx.notify(),
            QuitStep::AlreadyQuitting => {}
            QuitStep::QuitNow => self.finish_quit(cx),
            QuitStep::LeaveThenWait => {
                self.core.send(Command::LeaveUntilNextStart);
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
        if self.ended.get() == Ended::ForUpdate {
            // The new version comes to the front, as this one was there.
            yield_foreground();
        }
        cx.quit();
    }

    /// Shows `text` at the bottom of the window for a few seconds.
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

    /// The button for `what` says for a moment that it has done it.
    pub(crate) fn mark_done(&mut self, what: Done, cx: &mut Context<Self>) {
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DONE_TIME).await;
            let _ = this.update(cx, |view, cx| {
                view.done = None;
                cx.notify();
            });
        });
        self.done = Some((what, timer));
        cx.notify();
    }

    /// Whether it still says so.
    pub(crate) fn is_done(&self, what: Done) -> bool {
        self.done.as_ref().is_some_and(|(done, _)| *done == what)
    }

    /// Opens a page.
    pub(crate) fn open_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.dialog = None;
        if page == Page::Settings && self.page != Page::Settings {
            self.show_settings(cx);
        }
        self.page = page;
        self.page_scroll.set_offset(Point::default());
        cx.notify();
    }

    /// The fields of the settings show what is saved.
    fn show_settings(&mut self, cx: &mut Context<Self>) {
        self.show_device_name(cx);
        let settings = self.core.snapshot().settings.clone();
        for field in HotkeyField::ALL {
            let text = hotkey_text(field.current(&settings));
            self.hotkey_input(field)
                .update(cx, |input, cx| input.set_text(&text, cx));
        }
        self.hotkey_errors = Default::default();
    }

    fn show_device_name(&self, cx: &mut Context<Self>) {
        let name = self.core.snapshot().settings.device_name.clone();
        if self.device_name_input.read(cx).text() != name {
            self.device_name_input
                .update(cx, |input, cx| input.set_text(&name, cx));
        }
    }

    /// Escape: what was typed and not saved is forgotten; without that it goes back to the
    /// first page. A dialog has its own.
    fn on_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let is_dialog = self.active_modal(&self.core.snapshot()).is_some();
        if self.page == Page::Pcs || is_dialog {
            return;
        }
        let has_focus =
            |field: &Entity<TextInput>| field.read(cx).focus_handle().is_focused(window);
        let is_typing = has_focus(&self.device_name_input)
            || HotkeyField::ALL
                .into_iter()
                .any(|field| has_focus(self.hotkey_input(field)));
        if is_typing {
            self.show_settings(cx);
            window.focus(&self.focus_handle, cx);
        } else {
            self.open_page(Page::Pcs, cx);
        }
    }

    /// "Start here": the other PCs find this one from now on.
    pub(crate) fn create_room(&mut self, cx: &mut Context<Self>) {
        let name = default_room_name(&self.core.snapshot().settings.device_name);
        self.core.send(Command::CreateRoom { name });
        cx.notify();
    }

    /// "Connect": to a PC on the network, or at a valid address. `label` is what the user
    /// saw for it.
    pub(crate) fn start_join(&mut self, target: RoomTarget, label: String, cx: &mut Context<Self>) {
        self.code_prompt.started_join(target.clone(), label);
        self.code_error = None;
        self.lockout = None;
        self.core.send(Command::JoinRoom { target, code: None });
        cx.notify();
    }

    /// "Connect" next to the address, or Enter in it.
    pub(crate) fn join_by_address(&mut self, cx: &mut Context<Self>) {
        let parsed = ConnectViewModel::validate_join_address(self.address_input.read(cx).text());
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

    /// The dialog for the code: "Connect", or Enter.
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

    /// The dialog for the code: "Cancel", or Escape.
    pub(crate) fn cancel_code(&mut self, cx: &mut Context<Self>) {
        self.code_prompt.cancel();
        self.code_error = None;
        self.lockout = None;
        self.code_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.dismiss_pairing_notices();
        cx.notify();
    }

    /// "Disconnect", or "Cancel" while it is only just connecting.
    pub(crate) fn leave_room(&mut self, cx: &mut Context<Self>) {
        self.code_prompt.cancel();
        self.core.send(Command::LeaveRoom);
        cx.notify();
    }

    /// "Disconnect all".
    pub(crate) fn close_room(&mut self, cx: &mut Context<Self>) {
        self.core.send(Command::CloseRoom);
        cx.notify();
    }

    /// What was typed counts as soon as the field is left.
    fn on_left(
        input: &Entity<TextInput>,
        window: &mut Window,
        cx: &mut Context<Self>,
        save: fn(&mut Self, &mut Context<Self>),
    ) -> Subscription {
        let field = input.read(cx).focus_handle();
        // GPUI says so while it draws, when it does not notice that something changes.
        cx.on_blur(&field, window, move |_, window, cx| {
            cx.defer_in(window, move |this, _, cx| save(this, cx));
        })
    }

    /// Settings: the name of this PC was left.
    pub(crate) fn save_device_name(&mut self, cx: &mut Context<Self>) {
        let name = self.device_name_input.read(cx).text().to_owned();
        if name != self.core.snapshot().settings.device_name {
            self.core.send(Command::UpdateDeviceName { name });
            self.mark_done(Done::NameSaved, cx);
        }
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

    /// Clears a hotkey field's error on edit. Enter leaves the field, which saves it.
    fn subscribe_hotkey(
        input: &Entity<TextInput>,
        field: HotkeyField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [Subscription; 2] {
        let edited = cx.subscribe(input, move |this, _, event: &TextInputEvent, cx| {
            if *event == TextInputEvent::Changed && this.hotkey_error(field).take().is_some() {
                cx.notify();
            }
        });
        [edited, Self::on_enter(input, window, cx)]
    }

    /// Enter in a field of the settings: the user is done with it.
    fn on_enter(
        input: &Entity<TextInput>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            input,
            window,
            |this, _, event: &TextInputEvent, window, cx| {
                if *event == TextInputEvent::Submitted {
                    window.focus(&this.focus_handle, cx);
                }
            },
        )
    }

    /// Settings: the keys for something were left. Text that does not make usable ones shows
    /// an error and is not sent.
    pub(crate) fn save_hotkey(&mut self, field: HotkeyField, cx: &mut Context<Self>) {
        let text = self.hotkey_input(field).read(cx).text().to_owned();
        let settings = self.core.snapshot().settings.clone();
        match field.parse(&text, &settings) {
            Ok(hotkey) => {
                *self.hotkey_error(field) = None;
                // As they stand on the keys.
                let text = hotkey_text(hotkey);
                self.hotkey_input(field)
                    .update(cx, |input, cx| input.set_text(&text, cx));
                if hotkey != field.current(&settings) {
                    self.core.send(field.command(hotkey));
                    self.mark_done(Done::HotkeySaved(field), cx);
                }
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

    /// Somebody drags files over the window, or drops them there.
    fn on_file_drop(&mut self, event: FileDrop, cx: &mut Context<Self>) {
        let snapshot = self.core.snapshot();
        // Yoink itself is not for visitors.
        if snapshot.visitor_has_mouse {
            return;
        }
        let vm = PcsViewModel::from_snapshot(&snapshot, 0);
        // Where only one PC can be meant, it does not matter where they are dropped.
        let target = |at: (f32, f32)| {
            let at = point(px(at.0), px(at.1));
            let spots = self.drop_spots.borrow();
            let below = spots.iter().find(|(_, bounds)| bounds.contains(&at));
            below.map(|(pc, _)| *pc).or(vm.drop_target)
        };
        let held = match event {
            FileDrop::Over(at) => Some(target(at).map_or(Held::Undecided, Held::For)),
            FileDrop::Gone => None,
            FileDrop::Dropped(files, at) => {
                match target(at) {
                    Some(to) => self.send_files(to, files),
                    None => self.show_snackbar(undecided(&vm), cx),
                }
                None
            }
        };
        if self.held != held {
            self.held = held;
            cx.notify();
        }
    }

    /// Lets the user choose files, and sends them to the PC `to`.
    pub(crate) fn choose_files(&mut self, to: PeerId, cx: &mut Context<Self>) {
        let asked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = asked.await {
                let _ = this.update(cx, |view, _| view.send_files(to, paths));
            }
        })
        .detach();
    }

    fn send_files(&self, to: PeerId, paths: Vec<PathBuf>) {
        self.core.send(Command::SendFiles { to, paths });
    }

    /// "Send a window" to another PC.
    pub(crate) fn pick_window(&mut self, on: PeerId, cx: &mut Context<Self>) {
        let open = WinWindowCatalog.list();
        // The pictures are drawn on a thread of their own: a window that hangs
        // answering must never hold back this one. Each that arrives wakes the
        // list, which opens at once with what there is already.
        let previews = std::sync::Arc::new(std::sync::Mutex::new(Previews::default()));
        let shared = std::sync::Arc::clone(&previews);
        let windows: Vec<WindowId> = open.iter().map(|window| window.id).collect();
        let (ready_tx, ready_rx) = async_channel::unbounded();
        let drawn = thread::Builder::new()
            .name("yoink-previews".into())
            .spawn(move || {
                for window in windows {
                    capture_preview(window, &shared);
                    if ready_tx.send_blocking(()).is_err() {
                        break;
                    }
                }
            });
        if let Err(error) = drawn {
            tracing::warn!(%error, "cannot start the preview thread");
        }
        cx.spawn(async move |this, cx| {
            while ready_rx.recv().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        self.window_previews = Some(previews);
        self.window_picker = Some(WindowPicker::new(on, open));
        cx.notify();
    }

    /// Tray menu: the same for the PC with this name, if it is still there.
    fn pick_window_for(&mut self, name: &str, cx: &mut Context<Self>) {
        let targets = window_targets(&self.core.snapshot());
        if let Some((on, _)) = targets.into_iter().find(|(_, there)| there == name) {
            self.open_page(Page::Pcs, cx);
            self.pick_window(on, cx);
        }
    }

    /// The list of windows: one of them, or none with "Cancel" and Escape.
    pub(crate) fn picked_window(&mut self, window: Option<WindowId>, cx: &mut Context<Self>) {
        self.window_previews = None;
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
            FocusKey::Page(_) => self.focus_handle.clone(),
        };
        // The first frame keeps the page focus set in `new`, but a dialog
        // open from the start (identity reset) must still take focus so its
        // Tab trap engages.
        let keep_initial = self.focus_key.is_none() && matches!(key, FocusKey::Page(_));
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
        let modal = self.active_modal(&snapshot);
        let locked = self.lockout_seconds_left() > 0;
        // A dialog that comes from elsewhere takes the place of ours, which could not be
        // reached below it.
        if modal.is_some() {
            self.dialog = None;
        }
        self.update_focus(
            match &modal {
                Some(modal) => FocusKey::Modal(ModalKey::of(modal, locked)),
                None => FocusKey::Page(self.page),
            },
            window,
            cx,
        );
        let wide = f32::from(window.viewport_size().width) - 2.0 * theme::LG;
        self.drop_spots.borrow_mut().clear();
        let page = match self.page {
            Page::Pcs => self.render_pcs(&snapshot, wide, cx),
            Page::Settings => self.render_settings(&snapshot, cx),
        };
        let root = ui::keys::with_focus_traversal(
            div()
                .track_focus(&self.focus_handle)
                .relative()
                .flex()
                .flex_col()
                .size_full()
                .bg(color(Ink::Ground))
                .body()
                .text_color(color(Ink::Text)),
        )
        .on_action(cx.listener(|this, _: &Cancel, window, cx| this.on_escape(window, cx)))
        .child(self.render_header(&snapshot, cx))
        .child(
            div()
                .id(match self.page {
                    Page::Pcs => "pcs",
                    Page::Settings => "settings",
                })
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&self.page_scroll)
                .child(
                    div()
                        .px(space(theme::LG))
                        .pt(space(20.0))
                        .pb(space(theme::LG))
                        .child(page),
                ),
        )
        .children(self.render_messages(&snapshot, cx));
        let dialog = self.render_dialog(cx);
        match modal {
            Some(modal) => root.child(self.render_modal(modal, locked, cx)),
            None => root.children(dialog),
        }
    }
}

fn is_light(appearance: WindowAppearance) -> bool {
    matches!(
        appearance,
        WindowAppearance::Light | WindowAppearance::VibrantLight
    )
}
