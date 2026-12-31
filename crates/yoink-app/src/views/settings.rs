//! The settings page: this PC, sharing, starting with Windows, mouse and keyboard with
//! their hotkeys, clipboard and windows, updates; and beside that the paired devices with what
//! each may do, also in a compact form.

use gpui::{AnyElement, Context, Div, IntoElement, div, prelude::*};
use yoink_core::{Command, MapPlacement, Snapshot};
use yoink_ui_model::{
    HotkeyField, PermissionKind, SettingsViewModel, Tone, TrustedDeviceRow, UpdateAction,
    UpdateViewModel,
};

use super::desk::allowed;
use super::rooms::field;
use super::{columns, nothing, page_title};
use crate::app::YoinkView;
use crate::state::{Done, Ended, Page};
use crate::ui::parts::{
    apart, card, code, column, divider, dot, heading, hint, inset, line, note, progress, said,
    trouble,
};
use crate::ui::theme::{self, Typeset, color, space};
use crate::ui::{Button, ButtonVariant, Icon, IconButton, Toggle};

/// A switch of the settings. Flipping it sends what `command` makes of that.
fn setting(
    (id, label): (&'static str, &'static str),
    on: bool,
    text: &'static str,
    command: fn(bool) -> Command,
    cx: &mut Context<YoinkView>,
) -> Toggle {
    let flip = cx.listener(move |this: &mut YoinkView, on: &bool, _, cx| {
        this.core.send(command(*on));
        cx.notify();
    });
    Toggle::new(id, label, on).explained(text).on_toggle(flip)
}

impl YoinkView {
    /// Renders the settings page.
    pub(crate) fn render_settings(
        &mut self,
        snapshot: &Snapshot,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vm = SettingsViewModel::from_snapshot(snapshot);
        let (label, icon) = if self.compact {
            ("Expand sidebar", Icon::PanelOpen)
        } else {
            ("Compact sidebar", Icon::PanelClose)
        };
        let compact = Button::new("compact", label)
            .variant(ButtonVariant::Secondary)
            .icon(icon)
            .on_press(cx.listener(|this, _: &(), _, cx| this.flip_compact(cx)));
        let back = Button::new("settings-back", "Back to workspace")
            .variant(ButtonVariant::Secondary)
            .icon(Icon::Back)
            .on_press(cx.listener(|this, _: &(), _, cx| this.open_page(Page::Workspace, cx)));
        let title = page_title(
            "Settings",
            "Configure device identity, global cursor hotkeys, clipboard behavior, and per-device permissions.",
            line(theme::SM).flex_wrap().child(compact).child(back),
        );
        let left = column(theme::LG)
            .child(self.this_pc_card(snapshot, &vm, cx))
            .child(sharing_card(&vm, cx))
            .child(start_card(&vm, cx))
            .child(self.input_card(&vm, cx))
            .child(clipboard_card(&vm, cx))
            .child(update_card(snapshot, cx));
        let right = if self.compact {
            self.paired_compact(&vm, cx)
        } else {
            self.paired_card(&vm, cx)
        };
        column(theme::LG)
            .child(title)
            .child(columns(
                width,
                if self.compact { 9 } else { 7 },
                left,
                right,
            ))
            .into_any_element()
    }

    /// The paired devices take less room, or all they need.
    fn flip_compact(&mut self, cx: &mut Context<Self>) {
        self.compact = !self.compact;
        cx.notify();
    }

    /// A button that saves a field, and says so for a moment.
    fn save_button(&self, id: (&'static str, usize), what: Done) -> Button {
        Button::new(id, if self.is_done(what) { "Saved" } else { "Save" })
    }

    fn this_pc_card(
        &self,
        snapshot: &Snapshot,
        vm: &SettingsViewModel,
        cx: &mut Context<Self>,
    ) -> Div {
        let id = format!("#{}", snapshot.this_device.fp_prefix);
        let save = self
            .save_button(("save-device-name", 0), Done::NameSaved)
            .on_press(cx.listener(|this, _: &(), _, cx| this.save_device_name(cx)));
        card()
            .child(
                apart(theme::MD)
                    .child(heading(Icon::Computer, theme::PRIMARY, "This PC"))
                    .child(code(id)),
            )
            .child(
                line(theme::SM)
                    .items_end()
                    .child(field("Device name", self.device_name_input.clone()))
                    .child(save),
            )
            .child(hint(vm.device_name_note.clone()))
    }

    fn input_card(&mut self, vm: &SettingsViewModel, cx: &mut Context<Self>) -> Div {
        let control = setting(
            ("allow-control", "Let paired devices control this PC"),
            vm.allow_control,
            "When off, no device can take over this PC's mouse and keyboard, even one allowed under Paired devices.",
            Command::SetAllowControl,
            cx,
        );
        let pin = |on| {
            Command::SetMinimapPlacement(if on {
                MapPlacement::LeftMiddle
            } else {
                MapPlacement::TopCentre
            })
        };
        let map = setting(
            ("minimap-placement", "Pin the room map to the left edge"),
            vm.minimap_placement == MapPlacement::LeftMiddle,
            "While your cursor is on another PC, a small map shows where it is. It sits at the top, or at the left edge if pinned.",
            pin,
            cx,
        );
        let remote = vm.remote_session.then(|| {
            hint("This PC is used through Remote Desktop, so mouse and keyboard sharing is off.")
                .text_color(color(theme::WARNING))
        });
        let hotkeys = HotkeyField::ALL.map(|hotkey| self.hotkey_field(hotkey, cx));
        card()
            .child(heading(
                Icon::Keyboard,
                theme::PRIMARY,
                "Mouse and keyboard",
            ))
            .child(control)
            .children(remote)
            .child(divider())
            .child(map)
            .child(divider())
            .children(hotkeys)
    }

    /// One hotkey: its field, a button that saves it, what it does, and why
    /// the last text was refused.
    fn hotkey_field(&mut self, hotkey: HotkeyField, cx: &mut Context<Self>) -> Div {
        let error = self.hotkey_error(hotkey).clone();
        let save = self
            .save_button(("save-hotkey", hotkey as usize), Done::HotkeySaved(hotkey))
            .on_press(cx.listener(move |this, _: &(), _, cx| this.save_hotkey(hotkey, cx)));
        column(6.0)
            .child(
                line(theme::SM)
                    .items_end()
                    .child(field(hotkey.label(), self.hotkey_input(hotkey).clone()))
                    .child(save),
            )
            .child(note(hotkey.hint()))
            .children(error.map(trouble))
    }

    /// The paired devices with everything about them.
    fn paired_card(&self, vm: &SettingsViewModel, cx: &mut Context<Self>) -> Div {
        let saved = code(format!("{} saved", vm.trusted_devices.len()))
            .px(space(theme::SM))
            .py(space(theme::XS))
            .rounded_full()
            .bg(color(theme::SURFACE_HIGH));
        let smaller = IconButton::new("compact-here", Icon::Collapse, "Compact")
            .side(32.0)
            .on_press(cx.listener(|this, _: &(), _, cx| this.flip_compact(cx)));
        let head = apart(theme::MD)
            .child(heading(Icon::Paired, theme::PRIMARY, "Paired devices"))
            .child(line(theme::SM).child(saved).child(smaller));
        let devices = vm.trusted_devices.iter().enumerate();
        let devices: Vec<Div> = devices.map(|(n, it)| self.paired(n, it, cx)).collect();
        card()
            .child(head)
            .when(devices.is_empty(), |card| {
                card.child(nothing(
                    "None yet. Devices you allow and remember show up here.",
                ))
            })
            .children(devices)
    }

    /// One of them: what it may do, and a button that forgets it.
    fn paired(&self, n: usize, device: &TrustedDeviceRow, cx: &mut Context<Self>) -> Div {
        let device_id = device.device_id;
        let name = column(theme::XS)
            .min_w_0()
            .child(
                line(theme::SM)
                    .child(dot(8.0, online(device)))
                    .child(div().title_md().truncate().child(said(device.name.clone()))),
            )
            .child(code(format!("Device ID #{}", device.fp_prefix)));
        let forget = Button::new(("forget-device", n), device.remove_label)
            .variant(ButtonVariant::Danger)
            .tiny()
            .on_press(cx.listener(move |this, _: &(), _, cx| {
                this.core
                    .send(Command::RemoveTrustedDevice { device: device_id });
                cx.notify();
            }));
        let toggles = device.toggles.iter().enumerate().map(|(slot, toggle)| {
            let (kind, before) = (toggle.kind, device.permissions.clone());
            let id = ("permission", n * PermissionKind::ALL.len() + slot);
            Toggle::new(id, toggle.label, toggle.enabled).on_toggle(cx.listener(
                move |this: &mut Self, on: &bool, _, cx| {
                    this.core.send(Command::UpdateDevicePermissions {
                        device: device_id,
                        perms: kind.with(&before, *on),
                    });
                    cx.notify();
                },
            ))
        });
        let toggles: Vec<Toggle> = toggles.collect();
        inset().rounded(space(theme::RADIUS_XL)).child(
            column(12.0)
                .child(apart(theme::SM).flex_wrap().child(name).child(forget))
                .child(divider())
                .children(toggles),
        )
    }

    /// The paired devices with one switch each for everything they may do, and the two
    /// hotkeys that are needed most.
    fn paired_compact(&self, vm: &SettingsViewModel, cx: &mut Context<Self>) -> Div {
        let larger = IconButton::new("expand-here", Icon::Expand, "Show everything")
            .side(32.0)
            .on_press(cx.listener(|this, _: &(), _, cx| this.flip_compact(cx)));
        let devices = vm.trusted_devices.iter().enumerate();
        let devices: Vec<Div> = devices
            .map(|(n, it)| self.paired_small(n, it, cx))
            .collect();
        let key = |what: &'static str, hotkey: String| {
            apart(theme::SM)
                .child(note(what))
                .child(code(hotkey).text_color(color(theme::PRIMARY)))
        };
        let quick = inset().bg(color(theme::SURFACE_LOW)).child(
            column(theme::SM)
                .child(div().label_md().child(said("Quick hotkeys")))
                .child(key("Lock", vm.lock_cursor_hotkey.clone()))
                .child(key("Send", vm.send_window_hotkey.clone())),
        );
        card()
            .child(
                apart(theme::SM)
                    .child(heading(Icon::Paired, theme::PRIMARY, "Paired"))
                    .child(larger),
            )
            .children(devices)
            .child(quick)
    }

    fn paired_small(&self, n: usize, device: &TrustedDeviceRow, cx: &mut Context<Self>) -> Div {
        let (device_id, before) = (device.device_id, device.permissions.clone());
        let any = device.toggles.iter().any(|toggle| toggle.enabled);
        let all = Toggle::new(("permission-all", n), device.name.clone(), any)
            .small()
            .on_toggle(cx.listener(move |this, on: &bool, _, cx| {
                let each = PermissionKind::ALL.iter();
                let perms = each.fold(before.clone(), |perms, kind| kind.with(&perms, *on));
                this.core.send(Command::UpdateDevicePermissions {
                    device: device_id,
                    perms,
                });
                cx.notify();
            }));
        inset().p(space(12.0)).child(
            column(theme::XS).child(all).child(
                line(theme::SM)
                    .child(dot(8.0, online(device)))
                    .child(code(format!("#{}", device.fp_prefix)).flex_1())
                    .child(allowed(&device.toggles)),
            ),
        )
    }
}

/// Whether a paired device is in the room now, as a light.
fn online(device: &TrustedDeviceRow) -> Tone {
    if device.online {
        Tone::Good
    } else {
        Tone::Quiet
    }
}

fn sharing_card(vm: &SettingsViewModel, cx: &mut Context<YoinkView>) -> Div {
    card()
        .child(heading(Icon::Share, theme::SECONDARY, "Sharing"))
        .child(setting(
            ("pause-here", "Pause sharing"),
            vm.sharing_paused,
            "While paused, nothing leaves this PC: no mouse, keyboard, clipboard or screens. Closing the window quits Yoink; the tray icon offers the same controls while it runs.",
            Command::SetSharingPaused,
            cx,
        ))
}

fn start_card(vm: &SettingsViewModel, cx: &mut Context<YoinkView>) -> Div {
    let start = setting(
        ("start-with-windows", "Start Yoink with Windows"),
        vm.starts_with_windows,
        vm.start_blocked.unwrap_or(
            "Yoink is there after you sign in, without a window. You find it at its icon in the taskbar corner.",
        ),
        Command::SetStartWithWindows,
        cx,
    );
    let open = setting(
        ("open-after-start", "Let other PCs use this one right away"),
        vm.open_after_start,
        "When off, no other cursor gets in after such a start until you turn on \"Let paired devices control this PC\" here.",
        Command::SetOpenAfterStart,
        cx,
    );
    card()
        .child(heading(
            Icon::Power,
            theme::SECONDARY,
            "When Windows starts",
        ))
        .child(start.disabled(vm.start_blocked.is_some()))
        .child(divider())
        .child(open.disabled(!vm.starts_with_windows))
}

/// New versions. It asks for them only when somebody presses the button.
fn update_card(snapshot: &Snapshot, cx: &mut Context<YoinkView>) -> Div {
    let vm = UpdateViewModel::from_snapshot(snapshot);
    let text = if vm.failed {
        trouble(vm.text)
    } else {
        hint(vm.text)
    };
    let button = vm.action.map(|(label, action)| {
        let press = cx.listener(move |this: &mut YoinkView, _: &(), _, cx| match action {
            UpdateAction::Look => this.core.send(Command::LookForUpdate),
            UpdateAction::Load => this.core.send(Command::LoadUpdate),
            UpdateAction::Restart => this.begin_quit(Ended::ForUpdate, cx),
        });
        let variant = match action {
            UpdateAction::Look => ButtonVariant::Secondary,
            UpdateAction::Load | UpdateAction::Restart => ButtonVariant::Primary,
        };
        Button::new("update", label)
            .variant(variant)
            .on_press(press)
    });
    card()
        .child(
            apart(theme::MD)
                .child(heading(Icon::Update, theme::PRIMARY, "Updates"))
                .child(code(vm.version)),
        )
        .child(
            apart(theme::MD)
                .child(text.flex_1().min_w_0())
                .children(button.map(|button| div().flex_none().child(button))),
        )
        .children(vm.progress.map(progress))
}

fn clipboard_card(vm: &SettingsViewModel, cx: &mut Context<YoinkView>) -> Div {
    let clipboard = setting(
        (
            "clipboard-sharing",
            "Share my clipboard while I control another PC",
        ),
        vm.clipboard_sharing_on,
        "Text, pictures, files and folders you copy come along when your cursor goes to another PC, and back home with it. Large files move when you paste them.",
        Command::SetClipboardSharing,
        cx,
    );
    let windows = setting(
        (
            "windows-leave",
            "Move a window to the other PC when I send it there",
        ),
        vm.windows_leave,
        "When off, the window stays open here too, and both PCs can use it.",
        Command::SetWindowsLeave,
        cx,
    );
    let widget = inset()
        .flex()
        .gap(space(12.0))
        .child(Icon::Window.draw(18.0, theme::TERTIARY))
        .child(
            hint("A small widget with a live picture stays on screen when a window is sent. Drag it to any edge; point at it and click the icon to bring the window back.")
                .flex_1()
                .min_w_0(),
        );
    card()
        .child(heading(
            Icon::Clipboard,
            theme::SECONDARY,
            "Clipboard & live window widget",
        ))
        .child(clipboard)
        .child(divider())
        .child(windows)
        .child(widget)
}
