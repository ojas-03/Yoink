//! Reusable, keyboard-accessible GPUI building blocks for Yoink's screens,
//! in the look of Windows.
//!
//! - [`theme`]: colours, corners, spaces, type, focus ring.
//! - [`icon`]: the icons of Windows' own font.
//! - [`parts`]: rows on cards, texts, dots and bars.
//! - [`keys`]: actions, key map ([`keys::bind_keys`]) and focus traversal.
//! - [`Button`], [`IconButton`], [`Toggle`], [`Modal`]: stateless components
//!   built in `render` (`RenderOnce`).
//! - [`TextInput`]: a single-line input entity (`cx.new(..)`), with its
//!   window-free editing model [`text_input::EditBuffer`].

pub mod button;
pub mod icon;
pub mod keys;
pub mod modal;
pub mod parts;
pub mod text_input;
pub mod theme;
pub mod toggle;

pub use button::{Button, ButtonVariant, IconButton};
pub use icon::Icon;
pub use modal::Modal;
pub use text_input::{CharFilter, TextInput, TextInputEvent};
pub use toggle::Toggle;
