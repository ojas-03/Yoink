//! The settings, as rows like in Windows' own: a name and what it means on the left, a
//! switch or a field on the right. A switch counts at once, and what is typed as soon as
//! the field is left. What a single PC may do is at that PC, on the other page.

use gpui::{AnyElement, Context, Div, IntoElement, div, prelude::*};
use yoink_core::{Command, MapPlacement, Snapshot};
use yoink_ui_model::{
    HotkeyField, SettingsViewModel, TrustedDeviceRow, UpdateAction, UpdateViewModel,
};

use super::connect::field;
use super::page;
use crate::app::YoinkView;
use crate::state::{Done, Ended};
use crate::ui::parts::{
    Weight, bar, card, column, line, progress, row, section, setting, small, trouble, two_lines,
};
use crate::ui::theme::{Ink, Typeset, color, space};
use crate::ui::{Button, ButtonVariant, Icon, Toggle};

/// The page gets no wider than this.
const WIDE: f32 = 800.0;

/// A switch of the settings. Flipping it sends what `command` makes of that.
fn switch(
    (id, label): (&'static str, &'static str),
    on: bool,
    about: &'static str,
    command: fn(bool) -> Command,
    cx: &mut Context<YoinkView>,
) -> Toggle {
    let flip = cx.listener(move |this: &mut YoinkView, on: &bool, _, cx| {
        this.core.send(command(*on));
        cx.notify();
    });
    Toggle::new(id, label, on).explained(about).on_toggle(flip)
}

impl YoinkView {
    /// Renders the settings page.
    pub(crate) fn render_settings(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vm = SettingsViewModel::from_snapshot(snapshot);
        let remote = "This PC is used through Remote Desktop, so it can't share its mouse and keyboard right now.";
        let remote = vm.remote_session.then(|| bar(Weight::Warning, remote));
        let known = vm.trusted_devices.iter().enumerate();
        let known: Vec<_> = known.map(|(n, pc)| known_row(n, pc, cx)).collect();
        page(WIDE)
            .children(remote)
            .child(self.this_pc_section(&vm, cx))
            .child(sharing_section(&vm, cx))
            .child(self.keys_section())
            .when(!known.is_empty(), |page| {
                page.child(section("PCs that were connected", card(known)))
            })
            .child(update_section(snapshot, cx))
            .into_any_element()
    }

    /// Says for a moment that a field was saved.
    fn saved(&self, what: Done) -> Option<Div> {
        self.is_done(what).then(|| {
            line(6.0)
                .flex_none()
                .small()
                .text_color(color(Ink::Quiet))
                .child(Icon::Check.draw(12.0, Ink::Good))
                .child("Saved")
        })
    }

    fn this_pc_section(&self, vm: &SettingsViewModel, cx: &mut Context<Self>) -> Div {
        let name = row()
            .child(setting("Name", vm.device_name_note.clone()))
            .children(self.saved(Done::NameSaved))
            .child(field(&self.device_name_input, 240.0));
        let start = switch(
            ("start-with-windows", "Start with Windows"),
            vm.starts_with_windows,
            vm.start_blocked.unwrap_or(
                "Yoink is there after you sign in, without a window. Its icon is in the taskbar corner.",
            ),
            Command::SetStartWithWindows,
            cx,
        );
        let open = switch(
            (
                "open-after-start",
                "Other PCs may use this one right after that",
            ),
            vm.open_after_start,
            "Otherwise not before you allow it below, each time Windows has started.",
            Command::SetOpenAfterStart,
            cx,
        );
        let rows = [
            name.into_any_element(),
            start
                .disabled(vm.start_blocked.is_some())
                .into_any_element(),
            open.disabled(!vm.starts_with_windows).into_any_element(),
        ];
        section("This PC", card(rows))
    }

    fn keys_section(&mut self) -> Div {
        let rows = HotkeyField::ALL.map(|hotkey| {
            let about = match self.hotkey_error(hotkey) {
                Some(error) => trouble(error.clone()),
                None => small(hotkey.hint()),
            };
            let words = column(0.0)
                .flex_1()
                .min_w_0()
                .child(hotkey.label())
                .child(about);
            row()
                .child(words)
                .children(self.saved(Done::HotkeySaved(hotkey)))
                .child(field(self.hotkey_input(hotkey), 180.0))
                .into_any_element()
        });
        section("Shortcuts", card(rows))
    }
}

fn sharing_section(vm: &SettingsViewModel, cx: &mut Context<YoinkView>) -> Div {
    let control = switch(
        ("allow-control", "Other PCs may use this one"),
        vm.allow_control,
        "Their cursor can come here, and they can type here. You can also decide that for each PC.",
        Command::SetAllowControl,
        cx,
    );
    let clipboard = switch(
        ("clipboard-sharing", "Clipboard"),
        vm.clipboard_sharing_on,
        "Copy on one PC, paste on the other: text, pictures, files and folders.",
        Command::SetClipboardSharing,
        cx,
    );
    let windows = switch(
        (
            "windows-leave",
            "Windows leave this screen when they go to another PC",
        ),
        vm.windows_leave,
        "A small picture of each stays, and a click on it brings the window back. With this off, both PCs show it.",
        Command::SetWindowsLeave,
        cx,
    );
    let map = switch(
        ("minimap-placement", "Map at the left edge"),
        vm.minimap_placement == MapPlacement::LeftMiddle,
        "While your cursor is on another PC, a small map shows where. Otherwise it is at the top.",
        |on| {
            Command::SetMinimapPlacement(if on {
                MapPlacement::LeftMiddle
            } else {
                MapPlacement::TopCentre
            })
        },
        cx,
    );
    let rows = [control, clipboard, windows, map];
    section("Sharing", card(rows.map(Toggle::into_any_element)))
}

/// A PC that needs no code here, until it is forgotten.
fn known_row(n: usize, pc: &TrustedDeviceRow, cx: &mut Context<YoinkView>) -> AnyElement {
    let device = pc.device_id;
    let state = if pc.online {
        "Connected now"
    } else {
        "Not here now"
    };
    let forget = Button::new(("forget", n), pc.remove_label).on_press(cx.listener(
        move |this, _: &(), _, cx| {
            this.core.send(Command::RemoveTrustedDevice { device });
            cx.notify();
        },
    ));
    let about = format!("{state}. It connects without a code. · #{}", pc.fp_prefix);
    row()
        .child(Icon::Pc.draw(20.0, Ink::Text))
        .child(two_lines(pc.name.clone(), about))
        .child(forget)
        .into_any_element()
}

/// New versions. It asks for them only when somebody presses the button.
fn update_section(snapshot: &Snapshot, cx: &mut Context<YoinkView>) -> Div {
    let vm = UpdateViewModel::from_snapshot(snapshot);
    let about = if vm.failed {
        trouble(vm.text)
    } else {
        small(vm.text)
    };
    let button = vm.action.map(|(label, action)| {
        let press = cx.listener(move |this: &mut YoinkView, _: &(), _, cx| match action {
            UpdateAction::Look => this.core.send(Command::LookForUpdate),
            UpdateAction::Load => this.core.send(Command::LoadUpdate),
            UpdateAction::Restart => this.begin_quit(Ended::ForUpdate, cx),
        });
        let variant = match action {
            UpdateAction::Look => ButtonVariant::Standard,
            UpdateAction::Load | UpdateAction::Restart => ButtonVariant::Accent,
        };
        Button::new("update", label)
            .variant(variant)
            .on_press(press)
    });
    let words = column(0.0)
        .flex_1()
        .min_w_0()
        .child(div().child(crate::ui::parts::said(vm.version)))
        .child(about)
        .children(vm.progress.map(|part| progress(part).mt(space(6.0))));
    let row = row().child(words).children(button);
    section("Version", card([row.into_any_element()]))
}
