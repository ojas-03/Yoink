//! The GPUI shell: one centered window titled "Yoink" rendering a line of
//! state text read from the core snapshot (spec 3.3).
//!
//! Two cross-thread concerns live here:
//!
//! - The single-instance watcher thread waits on the focus event. It must
//!   never touch `App` or a window from that thread, so it sets an atomic
//!   flag that the foreground pump drains before activating the window.
//! - The core raises `SnapshotChanged` on its engine thread. The same pump
//!   drains the event queue and calls `cx.notify()` to re-render.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use gpui::{
    App, Bounds, Context, IntoElement, TitlebarOptions, Window, WindowBounds, WindowOptions, div,
    prelude::*, px, rgb, size,
};
use yoink_core::{CoreHandle, RoomState};
use yoink_platform_windows::SingleInstance;

/// How often the foreground pump drains the focus flag and core events.
const PUMP_INTERVAL: Duration = Duration::from_millis(250);

/// Starts the GPUI application and blocks until it exits.
pub fn run(core: CoreHandle, instance: SingleInstance) -> anyhow::Result<()> {
    gpui_platform::application().run(move |cx: &mut App| {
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
            move |_, cx| cx.new(|_| YoinkView::new(view_core.clone())),
        );
        // The focus watcher owns the single-instance guard for the rest of
        // the process. It only sets a flag: `App` and windows are touched
        // exclusively by the foreground pump below.
        let focus_requested = Arc::new(AtomicBool::new(false));
        let _ = thread::Builder::new()
            .name("yoink-focus-watch".into())
            .spawn({
                let flag = Arc::clone(&focus_requested);
                move || {
                    while instance.wait_for_focus() {
                        flag.store(true, Ordering::SeqCst);
                    }
                }
            });
        let events = core.events();
        // Foreground pump: awaits the window handle, then drains the focus
        // flag and core events on a timer so the UI thread never blocks.
        cx.spawn(async move |cx| {
            let window_handle = match window_task.await {
                Ok(window_handle) => window_handle,
                Err(_) => return,
            };
            loop {
                cx.background_executor().timer(PUMP_INTERVAL).await;
                if focus_requested.swap(false, Ordering::SeqCst) {
                    let _ = window_handle.update(cx, |_, window, _| window.activate_window());
                }
                let mut changed = false;
                while events.try_recv().is_ok() {
                    changed = true;
                }
                if changed {
                    let _ = window_handle.update(cx, |_, _, cx| cx.notify());
                }
            }
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}

/// The root view: a centered line of state text read from the snapshot.
struct YoinkView {
    /// Handle into the running engine; only `snapshot()` is read here.
    core: CoreHandle,
}

impl YoinkView {
    /// Creates the view bound to `core`.
    fn new(core: CoreHandle) -> Self {
        Self { core }
    }
}

impl Render for YoinkView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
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
        let line = format!("{} — {state}{paused}", snapshot.this_device.name);
        div()
            .flex()
            .size_full()
            .items_center()
            .justify_center()
            .bg(rgb(0x14161d))
            .child(div().text_color(rgb(0xd8dee9)).child(line))
    }
}
