//! Traits for everything OS-specific (displays, input, clipboard, drag
//! and drop, window catalogues, capture and proxy windows), plus the
//! shared input event types. Implementations live in
//! `yoink-platform-windows`; fakes for tests live in `yoink-testkit`.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod autostart;
pub mod clipboard;
pub mod cursor_load;
pub mod displays;
pub mod file_drags;
pub mod find_files;
pub mod found_files;
pub mod image_files;
pub mod input;
pub mod persistence;
pub mod releases;
pub mod secret_store;
pub mod time;
pub mod user_rights;
pub mod virtual_files;
pub mod windows;

pub use autostart::{Autostart, StartState};
pub use clipboard::{
    Clipboard, ClipboardChange, ClipboardContent, ClipboardError, ClipboardFiles, ClipboardFormat,
    ClipboardSnapshot, ClipboardWrite, ClipboardWritten, KeptClipboard,
};
pub use cursor_load::{CursorLoad, format_size};
pub use displays::{
    Displays, DisplaysError, DisplaysEvents, RecvDisplaysError, TryRecvDisplaysError,
};
pub use file_drags::{DragEvent, FileDrags};
pub use find_files::find_files;
pub use found_files::{FindFilesError, FoundFile, FoundFiles, date_of, file_time, mark_zone};
pub use image_files::{
    ImageFile, MAX_IMAGE_FILES, decode_image_files, encode_image_files, is_image_name,
};
pub use input::{
    CaptureConfig, CaptureEvent, CaptureMode, CaptureSink, CursorPresenter, ForegroundState,
    GuestSprite, HeldKey, HeldState, Hotkey, InputCapture, InputDevices, InputError, InputEvent,
    InputHeartbeat, InputInjector, MapPlacement, MapRect, MapScreen, MapVisitor, MouseButton,
    RoomMap, SessionEvent, SessionEvents, StayOn, TopologyOverlay, guest_color,
};
pub use persistence::{
    AppPaths, MAX_QUARANTINE_SUFFIX, PersistenceError, atomic_write, quarantine_corrupt_file,
    read_bounded,
};
pub use releases::{GetError, Releases};
pub use secret_store::{SecretStore, SecretStoreError};
pub use time::{Clock, SystemClock};
pub use user_rights::{OwnRights, UserRights};
pub use virtual_files::{VirtualFile, VirtualFiles, VirtualRead, VirtualReadError};
pub use windows::{
    AwayEvent, AwayWindows, CursorShape, FilmLook, Hitch, InHand, Look, PATIENCE, Return,
    ShownAccess, ShownEvent, ShownId, ShownInput, ShownState, ShownWindow, Used, WidgetPlace,
    WindowCatalog, WindowFrame, WindowGone, WindowId, WindowInfo, WindowScale, WindowStage,
    WindowView,
};

/// The name of this crate, for smoke tests and diagnostics.
pub const CRATE_NAME: &str = "yoink-platform";

#[cfg(test)]
mod tests {
    #[test]
    fn crate_name_matches_package_name() {
        assert_eq!(super::CRATE_NAME, env!("CARGO_PKG_NAME"));
    }
}
