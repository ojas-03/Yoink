//! The pages and dialogs of the main window. Each file is an `impl` block on the root view
//! [`YoinkView`] that turns a view model from `yoink-ui-model` into elements and wires
//! buttons to the root view's actions. No decisions are made here.
//!
//! - [`connect`]: the page of the PCs while there is no other one: how to connect them.
//! - [`pcs`]: the same page once they are connected: the chosen PC, and what goes from one
//!   to another.
//! - [`desk`]: the desk on that page.
//! - [`settings`]: everything that is set once.
//! - [`transfers`]: the window for copies of files.
//! - [`modals`]: pairing code, letting a PC in, identity reset, choosing a window.
//!
//! This file holds the top of the window, the messages and what the pages share.

pub mod connect;
pub mod desk;
pub mod modals;
pub mod pcs;
pub mod settings;
pub mod transfers;

use std::rc::Rc;

use gpui::{Context, Div, Role, ScrollEvent, div, point, prelude::*};
use yoink_core::{Command, Snapshot};
use yoink_ui_model::{
    HeaderAction, HeaderViewModel, NoticeBanner, PcsViewModel, Severity, Tone, notice_banners,
};

use crate::app::YoinkView;
use crate::state::{Held, Page};
use crate::ui::button::pressable;
use crate::ui::parts::{Weight, bar, column, dot, keys, line, said};
use crate::ui::theme::{self, Ink, Typeset, color, space};
use crate::ui::{Button, ButtonVariant, Icon, IconButton};

/// A page for a task, and the settings, are easier to read when they are no wider.
const NARROW: f32 = 720.0;

/// A page of this width in the middle of the window.
fn page(wide: f32) -> Div {
    column(theme::LG).w_full().max_w(space(wide)).mx_auto()
}

/// What a page is about: its name, and one sentence.
fn page_title(title: &'static str, about: impl Into<gpui::SharedString>) -> Div {
    column(2.0)
        .flex_1()
        .min_w_0()
        .child(div().title().child(said(title)))
        .child(crate::ui::parts::quiet(about))
}

/// Files are held, or were dropped, where no PC is meant.
pub(crate) fn undecided(vm: &PcsViewModel) -> &'static str {
    if vm.pcs.iter().any(|pc| pc.takes_files) {
        "Several PCs are connected. Drop files on the one that is to get them."
    } else {
        "No other PC takes files right now."
    }
}

impl Page {
    fn label(self) -> &'static str {
        match self {
            Self::Pcs => "PCs",
            Self::Settings => "Settings",
        }
    }
}

impl YoinkView {
    /// The line above every page: the pages, how it stands, and what to do about that.
    pub(crate) fn render_header(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        let mut vm = HeaderViewModel::from_snapshot(snapshot);
        if self.quit.is_quitting() {
            (vm.state, vm.tone, vm.action) = ("Closing…".to_owned(), Tone::Busy, None);
        }
        let mut tabs = div().flex().flex_none();
        for page in Page::ALL {
            tabs = tabs.child(self.page_tab(page, cx));
        }
        let state = div()
            .truncate()
            .text_color(color(Ink::Quiet))
            .child(said(vm.state));
        let state = line(theme::SM).min_w_0().child(dot(vm.tone)).child(state);
        let action = vm.action.map(|action| {
            let press = cx.listener(move |this, _: &(), _, cx| {
                this.core.send(match action {
                    HeaderAction::Pause => Command::SetSharingPaused(true),
                    HeaderAction::Resume => Command::SetSharingPaused(false),
                    HeaderAction::TakeBack => Command::TakeBackControl,
                    HeaderAction::LetGo => Command::SetCursorLocked(false),
                });
                cx.notify();
            });
            let button = Button::new("state", action.label());
            match action {
                HeaderAction::Pause => button.icon(Icon::Pause).variant(ButtonVariant::Subtle),
                HeaderAction::Resume => button.icon(Icon::Play),
                HeaderAction::TakeBack | HeaderAction::LetGo => button,
            }
            .on_press(press)
        });
        line(theme::MD)
            .flex_none()
            .justify_between()
            .h(space(44.0))
            .px(space(12.0))
            .border_b_1()
            .border_color(color(Ink::Line))
            .on_scroll(cx.listener(|this, turned: &ScrollEvent, window, cx| {
                let at = this.page_scroll.offset();
                let by = turned.delta.pixel_delta(window.line_height()).y;
                this.page_scroll.set_offset(point(at.x, at.y + by));
                cx.notify();
            }))
            .child(tabs)
            .child(
                line(12.0)
                    .min_w_0()
                    .child(state)
                    .children(vm.keys.map(keys))
                    .children(action),
            )
    }

    /// The way to one page.
    fn page_tab(&self, page: Page, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let chosen = self.page == page;
        let mark = div()
            .absolute()
            .bottom_0()
            .left(space(12.0))
            .right(space(12.0))
            .h(space(3.0))
            .rounded_full()
            .bg(color(Ink::Accent));
        let tab = div()
            .id(("page", page as usize))
            .role(Role::Tab)
            .aria_label(page.label())
            .aria_selected(chosen)
            .relative()
            .flex()
            .items_center()
            .h(space(43.0))
            .px(space(12.0))
            .border_1()
            .border_color(gpui::transparent_black())
            .rounded(space(theme::RADIUS))
            .child(page.label());
        let tab = if chosen {
            tab.heading().child(mark)
        } else {
            tab.text_color(color(Ink::Quiet))
                .hover(|style| style.text_color(color(Ink::Text)))
        };
        let open = cx.listener(move |this, _: &(), _, cx| this.open_page(page, cx));
        pressable(tab, None, Some(Rc::new(open)))
    }

    /// What Yoink has to say, over the bottom of the page: nothing moves below the mouse.
    pub(crate) fn render_messages(
        &self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let banners = notice_banners(snapshot);
        let banners = banners.iter().map(|banner| self.message(banner, cx));
        let mut all: Vec<Div> = banners.collect();
        let snackbar = self.snackbar.as_ref();
        all.extend(snackbar.map(|snackbar| bar(Weight::Plain, snackbar.text.clone())));
        all.extend(
            self.held_message(snapshot)
                .map(|text| bar(Weight::Plain, text)),
        );
        if all.is_empty() {
            return None;
        }
        let float = |message: Div| message.occlude().shadow(theme::floating());
        let list = column(theme::SM)
            .w_full()
            .max_w(space(640.0))
            .children(all.into_iter().map(float));
        let place = div()
            .absolute()
            .bottom(space(theme::MD))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .px(space(theme::LG))
            .child(list);
        Some(place)
    }

    /// Where the files go that are held over the window.
    fn held_message(&self, snapshot: &Snapshot) -> Option<String> {
        let vm = PcsViewModel::from_snapshot(snapshot, 0);
        Some(match self.held? {
            Held::For(to) => {
                let pc = vm.pcs.iter().find(|pc| pc.device == to)?;
                format!("Let go to send this to {}.", pc.name)
            }
            Held::Undecided => undecided(&vm).to_owned(),
        })
    }

    /// One of them. Only one that stays until it was read needs the button.
    fn message(&self, banner: &NoticeBanner, cx: &mut Context<Self>) -> Div {
        let index = banner.index;
        let weight = match banner.severity {
            Severity::Info => Weight::Plain,
            Severity::Warning => Weight::Warning,
            Severity::Error => Weight::Bad,
        };
        let dismiss = banner.dismissable.then(|| {
            IconButton::new(("dismiss-notice", index), Icon::Close, "Dismiss").on_press(
                cx.listener(move |this, _: &(), _, cx| {
                    this.core.send(Command::DismissNotice { index });
                    cx.notify();
                }),
            )
        });
        bar(weight, banner.text.clone()).children(dismiss)
    }
}
