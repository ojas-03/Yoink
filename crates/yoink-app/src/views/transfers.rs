//! Copies of files (phase-5 plan P5-T6): the copy window, which opens on the
//! PC they are pasted on, and the card on the room page.
//!
//! The root view opens the window, hands it the rows of every new snapshot
//! and closes it when there are none left. It never takes the focus: whoever
//! pasted goes on with what they were doing.

use gpui::{
    AsyncApp, Bounds, Context, Div, FocusHandle, IntoElement, Render, TitlebarOptions, WeakEntity,
    Window, WindowBounds, WindowHandle, WindowOptions, div, point, prelude::*, px, relative, size,
};
use yoink_core::{Command, CoreHandle};
use yoink_platform_windows::{WindowPlace, fit_own_window, take_no_drops};
use yoink_ui_model::{CopyRow, copy_window_rows, room_copies};

use super::card;
use crate::app::YoinkView;
use crate::ui::theme::{self, color, space};
use crate::ui::{Button, ButtonVariant, keys};

/// The window's title, which also finds it.
const TITLE: &str = "Copying files";
/// The width of its contents, and the height of one copy in it.
const WIDTH: f32 = 440.0;
const ROW_HEIGHT: f32 = 96.0;
/// More copies than this scroll.
const MOST_ROWS: usize = 4;

/// One copy: what, how far, and a button to stop it or to say it was read.
fn copy_row(row: &CopyRow, core: &CoreHandle) -> Div {
    let (core, id) = (core.clone(), row.id);
    let button = if row.running {
        Button::new(("cancel-copy", id as usize), "Cancel")
            .variant(ButtonVariant::Secondary)
            .on_press(move |_, _, _| core.send(Command::CancelTransfer(id)))
    } else {
        Button::new(("dismiss-copy", id as usize), "OK")
            .variant(ButtonVariant::Secondary)
            .on_press(move |_, _, _| core.send(Command::DismissTransfer(id)))
    };
    let edge = if row.trouble {
        theme::FOCUS_RING
    } else {
        theme::TEXT_MUTED
    };
    let small = |text: String| {
        div()
            .text_xs()
            .text_color(color(theme::TEXT_MUTED))
            .child(text)
    };
    let text = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(space(theme::SPACE_1))
        .child(div().text_sm().truncate().child(row.title.clone()))
        .children(row.file.clone().map(|file| small(file).truncate()))
        .when(row.running, |text| {
            let done = div()
                .h_full()
                .w(relative(row.fraction))
                .rounded_full()
                .bg(color(theme::ACCENT));
            text.child(
                div()
                    .my(space(2.0))
                    .h(space(6.0))
                    .w_full()
                    .rounded_full()
                    .bg(color(theme::SURFACE_RAISED))
                    .child(done),
            )
        })
        .child(small(row.detail.clone()).text_color(color(edge)));
    div()
        .flex()
        .items_center()
        .gap(space(theme::SPACE_4))
        .child(text)
        .when(row.running || row.trouble, |line| line.child(button))
}

/// The copy window's view.
pub(crate) struct CopyWindow {
    core: CoreHandle,
    rows: Vec<CopyRow>,
    /// Keeps Tab working before a button has the focus.
    focus_handle: FocusHandle,
}

impl CopyWindow {
    fn new(
        core: CoreHandle,
        rows: Vec<CopyRow>,
        owner: WeakEntity<YoinkView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let this = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            // The copies go on without it; what it had to say was read.
            let rows = this.update(cx, |view, _| std::mem::take(&mut view.rows));
            let _ = owner.update(cx, |owner, _| owner.copies.closed(rows.unwrap_or_default()));
            true
        });
        Self {
            core,
            rows,
            focus_handle: cx.focus_handle(),
        }
    }
}

impl Render for CopyWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let mut list = div()
            .id("copies")
            .flex()
            .flex_col()
            .size_full()
            .overflow_y_scroll();
        for (n, row) in self.rows.iter().enumerate() {
            let line = copy_row(row, &self.core)
                .flex_shrink_0()
                .h(space(ROW_HEIGHT))
                .px(space(theme::SPACE_4))
                .when(n > 0, |line| {
                    line.border_t_1().border_color(color(theme::BORDER))
                });
            list = list.child(line);
        }
        keys::with_focus_traversal(
            div()
                .track_focus(&self.focus_handle)
                .size_full()
                .bg(color(theme::BG))
                .text_color(color(theme::TEXT)),
        )
        .child(list)
    }
}

/// The root view's side of the copy window.
#[derive(Default)]
pub(crate) struct Copies {
    window: Option<WindowHandle<CopyWindow>>,
    /// It is being opened.
    opening: bool,
    /// How many copies it has room for.
    room_for: usize,
    /// Copies whose window the user has closed.
    unwatched: Vec<u64>,
}

impl Copies {
    fn closed(&mut self, rows: Vec<CopyRow>) {
        self.window = None;
        self.unwatched.extend(rows.iter().map(|row| row.id));
    }
}

impl YoinkView {
    /// Opens, refreshes or closes the copy window.
    pub(crate) fn update_copy_window(&mut self, cx: &mut Context<Self>) {
        let mut rows = copy_window_rows(&self.core.snapshot());
        // Closing the window is as good as "OK".
        for row in rows.iter().filter(|row| !row.running) {
            if self.copies.unwatched.contains(&row.id) {
                self.core.send(Command::DismissTransfer(row.id));
            }
        }
        let unwatched = &mut self.copies.unwatched;
        unwatched.retain(|id| rows.iter().any(|row| row.id == *id));
        rows.retain(|row| !unwatched.contains(&row.id));
        let count = rows.len().min(MOST_ROWS);
        match self.copies.window {
            _ if self.copies.opening => {}
            None if rows.is_empty() => {}
            None => self.open_copy_window(rows, cx),
            Some(window) if rows.is_empty() => {
                self.copies.window = None;
                let _ = window.update(cx, |_, window, _| window.remove_window());
            }
            Some(window) => {
                let _ = window.update(cx, |view, _, cx| {
                    view.rows = rows;
                    cx.notify();
                });
                if self.copies.room_for != count {
                    self.copies.room_for = count;
                    // Not from within an update: Windows calls the window
                    // back at once.
                    cx.spawn(async move |_, _: &mut AsyncApp| fit(count, WindowPlace::Here))
                        .detach();
                }
            }
        }
    }

    fn open_copy_window(&mut self, rows: Vec<CopyRow>, cx: &mut Context<Self>) {
        let count = rows.len().min(MOST_ROWS);
        (self.copies.opening, self.copies.room_for) = (true, count);
        let contents = size(px(WIDTH), px(ROW_HEIGHT * count as f32));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.0), px(0.0)),
                contents,
            ))),
            titlebar: Some(TitlebarOptions {
                title: Some(TITLE.into()),
                ..Default::default()
            }),
            focus: false,
            is_resizable: false,
            ..Default::default()
        };
        let (core, owner) = (self.core.clone(), cx.weak_entity());
        let opened = cx.open_window(options, move |window, cx| {
            cx.new(|cx| CopyWindow::new(core, rows, owner, window, cx))
        });
        cx.spawn(async move |this, cx| {
            let window = opened.await;
            if let Err(error) = &window {
                tracing::warn!(%error, "cannot open the copy window");
            }
            fit(count, WindowPlace::Corner);
            if let Err(error) = take_no_drops(TITLE) {
                tracing::warn!(%error, "files can be dropped on the copy window");
            }
            let _ = this.update(cx, |view, cx| {
                view.copies.window = window.ok();
                view.copies.opening = false;
                // It may be over by now.
                view.update_copy_window(cx);
            });
        })
        .detach();
    }

    /// The room page's card: every copy, both ways. `None` without any.
    pub(crate) fn render_copies(&self) -> Option<Div> {
        let rows = room_copies(&self.core.snapshot());
        let mut copies = (!rows.is_empty()).then(|| card("Copying files"))?;
        for row in &rows {
            copies = copies.child(copy_row(row, &self.core));
        }
        Some(copies)
    }
}

/// Gives the window room for `count` copies.
fn fit(count: usize, place: WindowPlace) {
    let contents = (WIDTH, ROW_HEIGHT * count as f32);
    if let Err(error) = fit_own_window(TITLE, contents, place) {
        tracing::warn!(%error, "cannot place the copy window");
    }
}
