//! The GPUI shell: one centered window titled "Yoink" rendering a line of
//! state text read from the core snapshot (spec 3.3).
//!
//! Nothing here polls. Two cross-thread sources are awaited on the
//! foreground executor:
//!
//! - The single-instance watcher thread waits on the focus event. It must
//!   never touch `App` or a window from that thread, so it sends into an
//!   `async_channel`; a foreground task awaits it and activates the window.
//! - The core raises events on its engine thread. The root view awaits
//!   `EventReceiver::recv` and calls `cx.notify()` to re-render.

use std::thread;

use gpui::{
    App, Bounds, Context, Entity, FocusHandle, IntoElement, Task, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, prelude::*, px, size,
};
use yoink_core::{CoreHandle, RoomState};
use yoink_platform_windows::SingleInstance;

use crate::ui::{self, gallery::Gallery, theme};

/// Starts the GPUI application and blocks until it exits.
pub fn run(core: CoreHandle, instance: SingleInstance) -> anyhow::Result<()> {
    gpui_platform::application().run(move |cx: &mut App| {
        ui::keys::bind_keys(cx);
        let bounds = Bounds::centered(None, size(px(960.0), px(640.0)), cx);
        let view_core = core.clone();
        let window_task = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Yoink".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| YoinkView::new(view_core.clone(), window, cx)),
        );
        // The focus watcher owns the single-instance guard for the rest of
        // the process. It only sends on a channel: `App` and windows are
        // touched exclusively by the foreground task below. Requests made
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
            let window_handle = match window_task.await {
                Ok(window_handle) => window_handle,
                Err(error) => {
                    tracing::error!(%error, "cannot open the main window");
                    return;
                }
            };
            while focus_rx.recv().await.is_ok() {
                if window_handle
                    .update(cx, |_, window, _| window.activate_window())
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}

/// The root view: a centered line of state text read from the snapshot,
/// or the UI kit gallery when `YOINK_UI_GALLERY=1`.
struct YoinkView {
    /// Handle into the running engine; only `snapshot()` is read here.
    core: CoreHandle,
    /// Keeps the root on the key dispatch path before anything else has
    /// focus, so Tab reaches the traversal handlers.
    focus_handle: FocusHandle,
    /// The developer gallery, if requested.
    gallery: Option<Entity<Gallery>>,
    /// Re-renders on every core event; dropped with the view.
    _event_pump: Task<()>,
}

impl YoinkView {
    /// Creates the view bound to `core` and starts awaiting its events.
    fn new(core: CoreHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let events = core.events();
        let event_pump = cx.spawn(async move |this, cx| {
            while events.recv().await.is_ok() {
                // Coalesce a burst into one re-render.
                while events.try_recv().is_ok() {}
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let gallery = ui::gallery::requested().then(|| cx.new(|cx| Gallery::new(window, cx)));
        Self {
            core,
            focus_handle,
            gallery,
            _event_pump: event_pump,
        }
    }

    /// The one-line status: device name, room state, paused flag.
    fn status_line(&self) -> String {
        let snapshot = self.core.snapshot();
        let state = match snapshot.room {
            RoomState::Idle => "no room",
            RoomState::Hosting => "hosting",
            RoomState::Joining => "joining",
            RoomState::Joined => "joined",
            RoomState::Reconnecting => "reconnecting",
        };
        let paused = if snapshot.settings.sharing_paused {
            " · sharing paused"
        } else {
            ""
        };
        format!("{} — {state}{paused}", snapshot.this_device.name)
    }
}

impl Render for YoinkView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let line = self.status_line();
        let root = ui::keys::with_focus_traversal(
            div()
                .track_focus(&self.focus_handle)
                .flex()
                .flex_col()
                .size_full()
                .bg(theme::color(theme::BG))
                .text_color(theme::color(theme::TEXT)),
        );
        match &self.gallery {
            Some(gallery) => root
                .child(
                    div()
                        .px(theme::space(theme::SPACE_6))
                        .pt(theme::space(theme::SPACE_4))
                        .text_sm()
                        .text_color(theme::color(theme::TEXT_MUTED))
                        .child(line),
                )
                .child(div().flex_1().child(gallery.clone())),
            None => root
                .items_center()
                .justify_center()
                .child(div().child(line)),
        }
    }
}
