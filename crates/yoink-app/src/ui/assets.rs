//! Fonts and icons, which are part of the program: nothing is loaded from anywhere.
//!
//! Alata, Instrument Sans and Source Code Pro (SIL Open Font License 1.1), and Material
//! Symbols (Apache License 2.0). Their licences lie beside them in `assets`.

use std::borrow::Cow;

use gpui::{App, AssetSource, IntoElement, SharedString, Styled, Svg, svg};

use super::theme::{color, space};

macro_rules! icons {
    ($($(#[$about:meta])* $name:ident = $file:literal),* $(,)?) => {
        /// An icon by what it stands for.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Icon {
            $($(#[$about])* $name),*
        }

        impl Icon {
            const ALL: &[Self] = &[$(Self::$name),*];

            fn path(self) -> &'static str {
                match self {
                    $(Self::$name => concat!("icons/", $file, ".svg")),*
                }
            }

            fn bytes(self) -> &'static [u8] {
                match self {
                    $(Self::$name => include_bytes!(concat!("../../assets/icons/", $file, ".svg"))),*
                }
            }
        }
    };
}

icons! {
    /// Yoink itself.
    Mark = "near_me_fill",
    Add = "add",
    Back = "arrow_back",
    Bridge = "sync_alt",
    Check = "check",
    Clipboard = "content_paste",
    Close = "close",
    Collapse = "close_fullscreen",
    Computer = "computer",
    Connected = "sensors",
    Copy = "content_copy",
    Cursor = "arrow_selector_tool_fill",
    Display = "desktop_windows",
    Drop = "drive_file_move",
    Expand = "open_in_full",
    File = "description",
    Files = "folder_shared",
    History = "history",
    Join = "login",
    Keyboard = "keyboard",
    Mouse = "mouse",
    Network = "wifi_find",
    Paired = "devices_other",
    PanelClose = "right_panel_close",
    PanelOpen = "right_panel_open",
    Power = "power_settings_new",
    Rooms = "lan",
    RoomsChosen = "lan_fill",
    SendWindow = "send_to_mobile",
    Settings = "tune",
    SettingsChosen = "tune_fill",
    Share = "share",
    Update = "system_update_alt",
    Upload = "upload_file",
    Warning = "warning",
    Window = "picture_in_picture_alt",
    Workspace = "devices",
    WorkspaceChosen = "devices_fill",
}

impl Icon {
    /// So large, in this colour.
    pub fn draw(self, size: f32, hex: u32) -> Svg {
        svg()
            .flex_none()
            .path(self.path())
            .size(space(size))
            .text_color(color(hex))
    }
}

impl IntoElement for Icon {
    type Element = Svg;

    /// As large as the text beside it usually is.
    fn into_element(self) -> Svg {
        self.draw(16.0, super::theme::ON_SURFACE)
    }
}

/// Hands GPUI the icons by their paths.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let icon = Icon::ALL.iter().find(|icon| icon.path() == path);
        Ok(icon.map(|icon| Cow::Borrowed(icon.bytes())))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let paths = Icon::ALL.iter().map(|icon| icon.path());
        Ok(paths
            .filter(|p| p.starts_with(path))
            .map(SharedString::from)
            .collect())
    }
}

/// Makes the fonts known. Without them the system's own font is used.
pub fn add_fonts(cx: &App) {
    let fonts: [&'static [u8]; 6] = [
        include_bytes!("../../assets/fonts/Alata-Regular.ttf"),
        include_bytes!("../../assets/fonts/InstrumentSans-Regular.ttf"),
        include_bytes!("../../assets/fonts/InstrumentSans-Medium.ttf"),
        include_bytes!("../../assets/fonts/InstrumentSans-SemiBold.ttf"),
        include_bytes!("../../assets/fonts/SourceCodePro-Medium.ttf"),
        include_bytes!("../../assets/fonts/SourceCodePro-Semibold.ttf"),
    ];
    let fonts = fonts.map(Cow::Borrowed).to_vec();
    if let Err(error) = cx.text_system().add_fonts(fonts) {
        tracing::warn!(%error, "Yoink's own fonts are missing");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One colour, one path and no picture from elsewhere: GPUI only takes the shape.
    #[test]
    fn every_icon_is_there() {
        for icon in Icon::ALL {
            let bytes = Assets.load(icon.path()).ok().flatten();
            let text = String::from_utf8(bytes.unwrap_or_default().into_owned());
            let text = text.unwrap_or_default();
            assert!(
                text.starts_with("<svg") && text.contains("<path"),
                "{icon:?}"
            );
            assert!(!text.contains("href"), "{icon:?}");
        }
        assert!(Assets.load("icons/none.svg").ok().flatten().is_none());
        let all = Assets.list("icons/").unwrap_or_default();
        assert_eq!(all.len(), Icon::ALL.len());
    }
}
