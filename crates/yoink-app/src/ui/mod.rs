//! Reusable, keyboard-accessible GPUI building blocks for Yoink's screens,
//! in the owner's design.
//!
//! - [`theme`]: colours, corners, spaces, type, shadows, focus ring.
//! - [`assets`]: fonts and icons, which are part of the program.
//! - [`parts`]: cards, chips, dots and hints.
//! - [`keys`]: actions, key map ([`keys::bind_keys`]) and focus traversal.
//! - [`Button`], [`IconButton`], [`Toggle`], [`Modal`]: stateless components
//!   built in `render` (`RenderOnce`).
//! - [`TextInput`]: a single-line input entity (`cx.new(..)`), with its
//!   window-free editing model [`text_input::EditBuffer`].

pub mod assets;
pub mod button;
pub mod keys;
pub mod modal;
pub mod parts;
pub mod text_input;
pub mod theme;
pub mod toggle;

pub use assets::Icon;
pub use button::{Button, ButtonVariant, IconButton};
pub use modal::Modal;
pub use text_input::{CharFilter, TextInput, TextInputEvent};
pub use toggle::Toggle;
