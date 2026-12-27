//! The settings page: device name, sharing pause, tray behaviour, mouse
//! and keyboard control (the global switch and the two hotkeys), and the
//! paired devices with what each may do.

use gpui::{AnyElement, Context, Div, IntoElement, div, prelude::*};
use yoink_core::{Command, MapPlacement, Snapshot};
use yoink_ui_model::{HotkeyField, SettingsViewModel, TrustedDeviceRow};

use super::{card, error_text, field, muted, page_column, row_text};
use crate::app::YoinkView;
use crate::ui::theme::{self, color, space};
use crate::ui::{Button, ButtonVariant, Toggle};

impl YoinkView {
    /// Renders the settings page.
    pub(crate) fn render_settings(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vm = SettingsViewModel::from_snapshot(snapshot);

        let name = card("This PC")
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(space(theme::SPACE_2))
                    .child(field("Device name", self.device_name_input.clone()).w(space(360.0)))
                    .child(
                        Button::new("save-device-name", "Save")
                            .on_press(cx.listener(|this, _: &(), _, cx| this.save_device_name(cx))),
                    ),
            )
            .child(muted(vm.device_name_note.clone()));

        let sharing = card("Sharing")
            .child(div().flex().child(
                Toggle::new("pause-sharing", "Pause sharing", vm.sharing_paused).on_toggle(
                    cx.listener(|this, on: &bool, _, cx| {
                        this.core.send(Command::SetSharingPaused(*on));
                        cx.notify();
                    }),
                ),
            ))
            .child(muted(
                "While paused, nothing leaves this PC: no mouse, keyboard, clipboard or screens.",
            ))
            .child(muted(
                "Closing the window quits Yoink; the tray icon offers the same controls while it runs.",
            ));

        let input = card("Mouse and keyboard")
            .child(div().flex().child(
                Toggle::new(
                    "allow-control",
                    "Let paired devices control this PC",
                    vm.allow_control,
                )
                .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                    this.core.send(Command::SetAllowControl(*on));
                    cx.notify();
                })),
            ))
            .child(muted(
                "When off, no device can take over this PC's mouse and keyboard, even one allowed under Paired devices.",
            ))
            .when(vm.remote_session, |card| {
                card.child(muted(
                    "This PC is used through Remote Desktop, so mouse and keyboard sharing is off.",
                ))
            })
            .child(div().flex().child(
                Toggle::new(
                    "minimap-placement",
                    "Pin the room map to the left edge",
                    vm.minimap_placement == MapPlacement::LeftMiddle,
                )
                .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                    let placement = if *on {
                        MapPlacement::LeftMiddle
                    } else {
                        MapPlacement::TopCentre
                    };
                    this.core.send(Command::SetMinimapPlacement(placement));
                    cx.notify();
                })),
            ))
            .child(muted(
                "While your cursor is on another PC, a small map shows where it is. Dots stand for the PCs whose cursors are on this one. It sits at the top, or at the left edge if you pin it there.",
            ))
            .children(HotkeyField::ALL.map(|f| self.hotkey_field(f, cx)))
            .child(muted(
                "Type a combination such as ctrl+alt+shift+h, using ctrl, alt, shift or win plus one key.",
            ));

        let clipboard = card("Clipboard")
            .child(div().flex().child(
                Toggle::new(
                    "clipboard-sharing",
                    "Share my clipboard while I control another PC",
                    vm.clipboard_sharing_on,
                )
                .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                    this.core.send(Command::SetClipboardSharing(*on));
                    cx.notify();
                })),
            ))
            .child(muted(
                "Text, pictures, files and folders you copy come along when your cursor goes to another PC, and back home with it. Large files move when you paste them.",
            ));

        let windows = card("Windows")
            .child(div().flex().child(
                Toggle::new(
                    "windows-leave",
                    "Move a window to the other PC when I send it there",
                    vm.windows_leave,
                )
                .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                    this.core.send(Command::SetWindowsLeave(*on));
                    cx.notify();
                })),
            ))
            .child(muted(
                "A small widget with a live picture stays here. Drag it where you like; it sticks to the edges of the screen. Point at it and click the icon to bring the window back. When off, a window can be seen on both PCs.",
            ));

        let start = card("When Windows starts")
            .child(
                div().flex().child(
                    Toggle::new(
                        "start-with-windows",
                        "Start Yoink with Windows",
                        vm.starts_with_windows,
                    )
                    .disabled(vm.start_blocked.is_some())
                    .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                        this.core.send(Command::SetStartWithWindows(*on));
                        cx.notify();
                    })),
                ),
            )
            .child(muted(vm.start_blocked.unwrap_or(
                "Yoink is there after you sign in, without a window. You find it at its icon in the taskbar corner.",
            )))
            .child(
                div().flex().child(
                    Toggle::new(
                        "open-after-start",
                        "Let other PCs use this one right away",
                        vm.open_after_start,
                    )
                    .disabled(!vm.starts_with_windows)
                    .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                        this.core.send(Command::SetOpenAfterStart(*on));
                        cx.notify();
                    })),
                ),
            )
            .child(muted(
                "When off, no other cursor gets in after such a start until you turn on \"Let paired devices control this PC\" here.",
            ));

        let mut devices = card("Paired devices");
        if vm.trusted_devices.is_empty() {
            devices = devices.child(muted(
                "No paired devices yet. Devices you allow and remember show up here.",
            ));
        }
        for (index, device) in vm.trusted_devices.iter().enumerate() {
            devices = devices.child(self.trusted_device(index, device, cx));
        }

        page_column()
            .child(div().text_2xl().child("Settings"))
            .child(name)
            .child(sharing)
            .child(start)
            .child(input)
            .child(clipboard)
            .child(windows)
            .child(devices)
            .into_any_element()
    }

    /// One hotkey: its text field, a Save button, what it does and why
    /// the last text was refused.
    fn hotkey_field(&mut self, hotkey: HotkeyField, cx: &mut Context<Self>) -> Div {
        let error = self.hotkey_error(hotkey).clone();
        div()
            .flex()
            .flex_col()
            .gap(space(theme::SPACE_1))
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(space(theme::SPACE_2))
                    .child(field(hotkey.label(), self.hotkey_input(hotkey).clone()).w(space(360.0)))
                    .child(
                        Button::new(("save-hotkey", hotkey as usize), "Save").on_press(
                            cx.listener(move |this, _: &(), _, cx| this.save_hotkey(hotkey, cx)),
                        ),
                    ),
            )
            .child(muted(hotkey.hint()))
            .when_some(error, |col, error| col.child(error_text(error)))
    }

    /// One paired device: its permissions and a Forget button.
    fn trusted_device(
        &self,
        index: usize,
        device: &TrustedDeviceRow,
        cx: &mut Context<Self>,
    ) -> Div {
        let device_id = device.device_id;
        let mut toggles = div().flex().flex_col().gap(space(theme::SPACE_1));
        for toggle in &device.toggles {
            let kind = toggle.kind;
            let current = device.permissions.clone();
            toggles = toggles.child(
                div().flex().child(
                    Toggle::new(
                        ("permission", index * 4 + permission_slot(kind)),
                        toggle.label,
                        toggle.enabled,
                    )
                    .on_toggle(cx.listener(move |this, on: &bool, _, cx| {
                        this.core.send(Command::UpdateDevicePermissions {
                            device: device_id,
                            perms: kind.with(&current, *on),
                        });
                        cx.notify();
                    })),
                ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(space(theme::SPACE_2))
            .p(space(theme::SPACE_3))
            .rounded(space(theme::RADIUS))
            .bg(color(theme::BG))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(space(theme::SPACE_3))
                    .child(row_text(
                        device.name.clone(),
                        format!("Device ID #{}", device.fp_prefix),
                    ))
                    .child(
                        Button::new(("forget-device", index), device.remove_label)
                            .variant(ButtonVariant::Danger)
                            .on_press(cx.listener(move |this, _: &(), _, cx| {
                                this.core
                                    .send(Command::RemoveTrustedDevice { device: device_id });
                                cx.notify();
                            })),
                    ),
            )
            .child(toggles)
    }
}

/// A stable 0..4 slot per permission, for element ids.
fn permission_slot(kind: yoink_ui_model::PermissionKind) -> usize {
    yoink_ui_model::PermissionKind::ALL
        .iter()
        .position(|candidate| *candidate == kind)
        .unwrap_or(0)
}
