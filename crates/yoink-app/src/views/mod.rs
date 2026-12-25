//! The pages and dialogs of the main window (spec P1-T8). Each file is an
//! `impl` block on the root view [`YoinkView`] that turns a view model
//! from `yoink-ui-model` into elements and wires buttons to the root
//! view's actions. No decisions are made here.
//!
//! - [`home`]: create a room, rooms on the network, saved rooms, join by
//!   address.
//! - [`room`]: hosting, joining, joined and reconnecting.
//! - [`settings`]: device name, sharing, tray, paired devices.
//! - [`topology`]: the screen layout diagram (spec §1.10).
//! - [`transfers`]: copies of files, and their window.
//! - [`modals`]: pairing code, join approval, identity reset.
//!
//! This file holds the header and the pieces every page shares.

pub mod home;
pub mod modals;
pub mod room;
pub mod settings;
pub mod topology;
pub mod transfers;

use gpui::{Context, Div, IntoElement, SharedString, div, prelude::*};
use yoink_core::{Command, RoomState, Snapshot};
use yoink_ui_model::{HomeViewModel, NoticeBanner, Severity};

use crate::app::YoinkView;
use crate::state::{Nav, Page};
use crate::ui::theme::{self, color, space};
use crate::ui::{Button, ButtonVariant};

/// A page's outer column.
pub(crate) fn page_column() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(space(theme::SPACE_4))
        .p(space(theme::SPACE_6))
}

/// A titled card grouping one task.
pub(crate) fn card(title: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(space(theme::SPACE_3))
        .p(space(theme::SPACE_4))
        .rounded(space(theme::RADIUS * 2.0))
        .border_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE))
        .child(div().text_lg().child(title.into()))
}

/// Small grey text: hints and captions.
pub(crate) fn muted(text: impl Into<SharedString>) -> Div {
    div()
        .text_sm()
        .text_color(color(theme::TEXT_MUTED))
        .child(text.into())
}

/// An inline error under a field.
pub(crate) fn error_text(text: impl Into<SharedString>) -> Div {
    div()
        .text_sm()
        .text_color(color(theme::DANGER_HOVER))
        .child(text.into())
}

/// A small rounded label such as "Trusted" or "Hosting".
pub(crate) fn badge(text: impl Into<SharedString>, accent: bool) -> Div {
    div()
        .flex_shrink_0()
        .px(space(theme::SPACE_2))
        .py(space(1.0))
        .rounded(space(theme::RADIUS))
        .border_1()
        .border_color(color(if accent { theme::ACCENT } else { theme::BORDER }))
        .text_xs()
        .text_color(color(if accent {
            theme::ACCENT_HOVER
        } else {
            theme::TEXT_MUTED
        }))
        .child(text.into())
}

/// A caption above a control.
pub(crate) fn field(label: &'static str, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(space(theme::SPACE_1))
        .child(muted(label))
        .child(control)
}

/// One list row: text on the left, actions on the right.
pub(crate) fn row() -> Div {
    div()
        .flex()
        .items_center()
        .gap(space(theme::SPACE_3))
        .px(space(theme::SPACE_3))
        .py(space(theme::SPACE_2))
        .rounded(space(theme::RADIUS))
        .bg(color(theme::BG))
}

/// The left side of a [`row`]: a title over a subtitle.
pub(crate) fn row_text(title: impl Into<SharedString>, subtitle: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w(space(0.0))
        .child(div().text_sm().child(title.into()))
        .child(
            div()
                .text_xs()
                .text_color(color(theme::TEXT_MUTED))
                .child(subtitle.into()),
        )
}

impl YoinkView {
    /// The bar across the top of every page: app name, this device, and
    /// the Settings / Back button.
    pub(crate) fn render_header(&self, snapshot: &Snapshot, cx: &mut Context<Self>) -> Div {
        let device_label = HomeViewModel::from_snapshot(snapshot).device_label;
        let nav_button = match self.page {
            Page::Main => Button::new("open-settings", "Settings")
                .variant(ButtonVariant::Secondary)
                .on_press(cx.listener(|this, _: &(), _, cx| this.navigate(Nav::OpenSettings, cx))),
            Page::Settings | Page::Topology => Button::new("page-back", "Back")
                .variant(ButtonVariant::Secondary)
                .on_press(cx.listener(|this, _: &(), _, cx| this.navigate(Nav::Back, cx))),
        };
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(space(theme::SPACE_3))
            .px(space(theme::SPACE_6))
            .py(space(theme::SPACE_3))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .child(div().text_xl().child("Yoink"))
            .child(muted(format!("This PC: {device_label}")).flex_1())
            .when(self.quit.is_quitting(), |bar| {
                bar.child(muted("Closing the room before Yoink quits…"))
            })
            // The topology page exists only inside a room (spec §1.10).
            .when(
                snapshot.room != RoomState::Idle && self.page != Page::Topology,
                |bar| {
                    bar.child(
                        Button::new("open-topology", "Layout")
                            .variant(ButtonVariant::Secondary)
                            .on_press(cx.listener(|this, _: &(), _, cx| {
                                this.navigate(Nav::OpenTopology, cx)
                            })),
                    )
                },
            )
            .child(nav_button)
    }

    /// Says on every page that sharing is paused. Nothing else explains a
    /// cursor that cannot leave this PC, and the setting outlives a restart.
    pub(crate) fn render_paused_bar(&self, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(space(theme::SPACE_3))
            .px(space(theme::SPACE_6))
            .py(space(theme::SPACE_2))
            .border_l_4()
            .border_color(color(theme::FOCUS_RING))
            .bg(color(theme::SURFACE_RAISED))
            .child(div().flex_1().text_sm().child(
                "Sharing is paused on this PC. Its cursor can't leave, and other PCs can't get in.",
            ))
            .child(
                Button::new("resume-sharing", "Resume sharing").on_press(cx.listener(
                    |this, _: &(), _, cx| {
                        this.core.send(Command::SetSharingPaused(false));
                        cx.notify();
                    },
                )),
            )
    }

    /// Notice banners, oldest first, each with a Dismiss button.
    pub(crate) fn render_banners(&self, banners: &[NoticeBanner], cx: &mut Context<Self>) -> Div {
        let mut list = div().flex().flex_col().gap(space(theme::SPACE_2));
        for banner in banners {
            let index = banner.index;
            let edge = match banner.severity {
                Severity::Info => theme::ACCENT,
                Severity::Warning => theme::FOCUS_RING,
                Severity::Error => theme::DANGER,
            };
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(space(theme::SPACE_3))
                    .px(space(theme::SPACE_4))
                    .py(space(theme::SPACE_2))
                    .rounded(space(theme::RADIUS))
                    .border_l_4()
                    .border_color(color(edge))
                    .bg(color(theme::SURFACE_RAISED))
                    // Without the zero minimum a long text runs past the
                    // banner's end instead of wrapping.
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .child(banner.text.clone()),
                    )
                    // Only a banner that stays up needs the button; the
                    // rest dismiss themselves (alpha finding).
                    .when(banner.dismissable, |row| {
                        row.child(
                            Button::new(("dismiss-notice", index), "Dismiss")
                                .variant(ButtonVariant::Secondary)
                                .on_press(cx.listener(move |this, _: &(), _, cx| {
                                    this.core.send(Command::DismissNotice { index });
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        list
    }
}
