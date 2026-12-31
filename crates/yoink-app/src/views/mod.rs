//! The pages and dialogs of the main window, in the owner's design. Each file is an
//! `impl` block on the root view [`YoinkView`] that turns a view model
//! from `yoink-ui-model` into elements and wires buttons to the root
//! view's actions. No decisions are made here.
//!
//! - [`workspace`]: the PCs on the desk, the room, what each PC may do, and what goes
//!   from one to another.
//! - [`desk`]: the desk on that page (spec §1.10).
//! - [`rooms`]: create a room, rooms on the network, saved rooms, join by address; and
//!   who is in the room.
//! - [`settings`]: this PC, sharing, mouse and keyboard, clipboard, paired devices.
//! - [`transfers`]: the window for copies of files.
//! - [`modals`]: pairing code, join approval, identity reset.
//!
//! This file holds the header, the messages and what the pages share.

pub mod desk;
pub mod modals;
pub mod rooms;
pub mod settings;
pub mod transfers;
pub mod workspace;

use gpui::{Context, Div, Role, div, prelude::*};
use yoink_core::{Command, Snapshot};
use yoink_ui_model::{HeaderViewModel, NoticeBanner, Severity, notice_banners};

use crate::app::YoinkView;
use crate::state::Page;
use crate::ui::button::pressable;
use crate::ui::parts::{apart, code, column, dot, line, note, said, tone_chip};
use crate::ui::theme::{self, Typeset, color, space};
use crate::ui::{Button, ButtonVariant, Icon, IconButton, Toggle};

/// A page gets no wider than this.
pub(crate) const WIDEST: f32 = 1440.0;
/// From this width of the window on, a page has two columns.
const TWO_COLUMNS: f32 = 1160.0;
/// Below this width the pages stand below the rest of the header.
const TWO_ROWS: f32 = 980.0;
/// From this width on there is room for the name of this PC in the header.
const WITH_NAME: f32 = 1180.0;

/// Two columns, `left` of twelve parts wide and the rest; below each other in a narrow
/// window.
pub(crate) fn columns(width: f32, left: u16, first: Div, second: Div) -> Div {
    if width < TWO_COLUMNS {
        return column(theme::LG).child(first).child(second);
    }
    div()
        .grid()
        .grid_cols(12)
        .items_start()
        .gap(space(theme::LG))
        .child(first.col_span(left))
        .child(second.col_span(12 - left))
}

/// What a page is, and what there is to do on all of it.
pub(crate) fn page_title(title: &'static str, about: &'static str, actions: Div) -> Div {
    let words = column(theme::XS)
        .min_w_0()
        .max_w_full()
        .child(div().headline_lg().child(said(title)))
        .child(crate::ui::parts::hint(about));
    apart(theme::MD).flex_wrap().child(words).child(actions)
}

impl Page {
    fn label(self) -> &'static str {
        match self {
            Self::Workspace => "Workspace",
            Self::Rooms => "Rooms",
            Self::Settings => "Settings",
        }
    }

    fn icon(self, chosen: bool) -> Icon {
        match (self, chosen) {
            (Self::Workspace, true) => Icon::WorkspaceChosen,
            (Self::Workspace, false) => Icon::Workspace,
            (Self::Rooms, true) => Icon::RoomsChosen,
            (Self::Rooms, false) => Icon::Rooms,
            (Self::Settings, true) => Icon::SettingsChosen,
            (Self::Settings, false) => Icon::Settings,
        }
    }
}

impl YoinkView {
    /// The bar above every page: Yoink and this PC, the pages, and how it stands.
    pub(crate) fn render_header(
        &self,
        snapshot: &Snapshot,
        width: f32,
        cx: &mut Context<Self>,
    ) -> Div {
        let vm = HeaderViewModel::from_snapshot(snapshot);
        let mark = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(space(40.0))
            .rounded(space(theme::RADIUS_LG))
            .bg(color(theme::PRIMARY))
            .child(Icon::Mark.draw(20.0, theme::ON_PRIMARY));
        let device = line(theme::SM)
            .px(space(theme::SM))
            .py(space(theme::XS))
            .rounded_full()
            .bg(color(theme::SURFACE_HIGH))
            .child(dot(8.0, vm.tone))
            .child(code(vm.device));
        let name = line(12.0)
            .flex_none()
            .child(mark)
            .child(div().headline_md().child("Yoink"))
            .when(width >= WITH_NAME, |name| name.child(device));
        let mut pages = line(theme::XS)
            .flex_none()
            .p(space(theme::XS))
            .rounded_full()
            .border_1()
            .border_color(theme::hairline())
            .bg(color(theme::SURFACE_CONTAINER));
        for page in Page::ALL {
            pages = pages.child(self.page_tab(page, cx));
        }
        let state = if self.quit.is_quitting() {
            "Closing the room…".to_owned()
        } else {
            vm.state
        };
        let state = tone_chip(vm.tone)
            .child(dot(10.0, vm.tone))
            .child(said(state));
        let state = line(theme::MD).flex_none().child(state).child(
            Toggle::new("pause-sharing", "Pause sharing", vm.paused)
                .quiet()
                .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                    this.core.send(Command::SetSharingPaused(*on));
                    cx.notify();
                })),
        );
        let bar = div()
            .flex_none()
            .px(space(theme::LG))
            .py(space(theme::MD))
            .rounded(space(theme::RADIUS_XL))
            .border_1()
            .border_color(theme::hairline())
            .bg(color(theme::SURFACE_LOW))
            .shadow(theme::card_shadow());
        let bar = if width < TWO_ROWS {
            let above = apart(theme::MD).child(name).child(state);
            let below = line(0.0).justify_center().child(pages);
            bar.child(column(12.0).child(above).child(below))
        } else {
            bar.child(apart(theme::MD).child(name).child(pages).child(state))
        };
        div()
            .flex_none()
            .w_full()
            .max_w(space(WIDEST))
            .mx_auto()
            .px(space(theme::LG))
            .pt(space(theme::MD))
            .pb(space(theme::MD))
            .child(bar)
            .when(vm.paused, |header| header.child(self.paused_bar(cx)))
    }

    /// The way to one page.
    fn page_tab(&self, page: Page, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let chosen = self.page == page;
        let ink = if chosen {
            theme::ON_PRIMARY
        } else {
            theme::ON_SURFACE_VARIANT
        };
        let tab = line(theme::SM)
            .id(("page", page as usize))
            .role(Role::Tab)
            .aria_label(page.label())
            .aria_selected(chosen)
            .label_lg()
            .px(space(theme::MD))
            .py(space(theme::XS))
            .rounded_full()
            .border_1()
            .border_color(gpui::transparent_black())
            .text_color(color(ink))
            .when(chosen, |tab| tab.bg(color(theme::PRIMARY)))
            .when(!chosen, |tab| {
                tab.hover(|style| style.text_color(color(theme::ON_SURFACE)))
            })
            .child(page.icon(chosen).draw(16.0, ink))
            .child(page.label());
        let open = cx.listener(move |this, _: &(), _, cx| this.open_page(page, cx));
        pressable(tab, None, Some(std::rc::Rc::new(open)))
    }

    /// Says on every page that sharing is paused. Nothing else explains a
    /// cursor that cannot leave this PC, and the setting outlives a restart.
    fn paused_bar(&self, cx: &mut Context<Self>) -> Div {
        apart(theme::MD)
            .mt(space(12.0))
            .px(space(theme::LG))
            .py(space(12.0))
            .rounded(space(theme::RADIUS_LG))
            .border_1()
            .border_color(theme::faded(theme::WARNING, 0.5))
            .bg(color(theme::SURFACE_CONTAINER))
            .child(Icon::Warning.draw(18.0, theme::WARNING))
            .child(div().flex_1().min_w_0().child(said(
                "Sharing is paused on this PC. Its cursor can't leave, and other PCs can't get in.",
            )))
            .child(
                Button::new("resume-sharing", "Resume sharing")
                    .variant(ButtonVariant::Secondary)
                    .small()
                    .on_press(cx.listener(|this, _: &(), _, cx| {
                        this.core.send(Command::SetSharingPaused(false));
                        cx.notify();
                    })),
            )
    }

    /// What Yoink has to say, over the bottom of the page: nothing moves below the mouse.
    pub(crate) fn render_messages(
        &self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let banners = notice_banners(snapshot);
        if banners.is_empty() && self.snackbar.is_none() {
            return None;
        }
        let all = banners.iter().map(|banner| self.message(banner, cx));
        let mut list = column(theme::SM).w_full().max_w(space(680.0)).children(all);
        if let Some(snackbar) = &self.snackbar {
            let text = div().flex_1().min_w_0().child(said(snackbar.text.clone()));
            list = list.child(message_box(Severity::Warning).child(text));
        }
        let place = div()
            .absolute()
            .bottom(space(theme::LG))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .px(space(theme::LG))
            .child(list);
        Some(place)
    }

    /// One of them. Only one that stays until it was read needs the button.
    fn message(&self, banner: &NoticeBanner, cx: &mut Context<Self>) -> Div {
        let index = banner.index;
        message_box(banner.severity)
            // Without the zero minimum a long text runs past the end instead of wrapping.
            .child(div().flex_1().min_w_0().child(said(banner.text.clone())))
            .when(banner.dismissable, |message| {
                message.child(
                    IconButton::new(("dismiss-notice", index), Icon::Close, "Dismiss")
                        .side(28.0)
                        .on_press(cx.listener(move |this, _: &(), _, cx| {
                            this.core.send(Command::DismissNotice { index });
                            cx.notify();
                        })),
                )
            })
    }
}

fn message_box(severity: Severity) -> Div {
    let hex = match severity {
        Severity::Info => theme::SYNCING,
        Severity::Warning => theme::WARNING,
        Severity::Error => theme::ERROR,
    };
    let mark = div()
        .flex_none()
        .size(space(8.0))
        .rounded_full()
        .bg(color(hex))
        .shadow(theme::glow(hex));
    line(12.0)
        .occlude()
        .px(space(theme::MD))
        .py(space(12.0))
        .rounded(space(theme::RADIUS_LG))
        .border_1()
        .border_color(theme::faded(hex, 0.45))
        .bg(color(theme::SURFACE_BRIGHT))
        .shadow(theme::floating_shadow())
        .child(mark)
}

/// Who somebody is: a light, the name and the id.
pub(crate) fn who(tone: yoink_ui_model::Tone, name: String, id: String) -> Div {
    let name = div().title_lg().truncate().child(said(name));
    apart(theme::SM)
        .child(line(theme::SM).min_w_0().child(dot(10.0, tone)).child(name))
        .child(code(id))
}

/// A line where there is nothing to show yet.
pub(crate) fn nothing(text: &'static str) -> Div {
    note(text).py(space(theme::XS))
}
