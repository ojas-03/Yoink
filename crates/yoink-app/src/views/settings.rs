//! The settings page: device name, sharing pause, tray behaviour, and the
//! paired devices with what each may do.

use gpui::{AnyElement, Context, Div, IntoElement, div, prelude::*};
use yoink_core::{Command, Snapshot};
use yoink_ui_model::{SettingsViewModel, TrustedDeviceRow};

use super::{card, field, muted, page_column, row_text};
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
            .child(muted(format!(
                "Other PCs see this PC as \"{}\". Leave it empty to use the computer name.",
                vm.device_name
            )));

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
            .child(
                div().flex().child(
                    Toggle::new(
                        "close-to-tray",
                        "Keep running in the tray when the window is closed",
                        vm.close_to_tray,
                    )
                    .on_toggle(cx.listener(|this, on: &bool, _, cx| {
                        this.core.send(Command::SetCloseToTray(*on));
                        cx.notify();
                    })),
                ),
            )
            .when(self.tray.is_none(), |card| {
                card.child(muted(
                    "The notification area isn't available, so closing the window quits Yoink.",
                ))
            });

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
            .child(devices)
            .into_any_element()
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
