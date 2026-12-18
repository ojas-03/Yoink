//! Reusable, keyboard-accessible GPUI building blocks for Yoink's screens.
//!
//! - [`theme`]: palette, spacing, focus ring.
//! - [`keys`]: actions, key map ([`keys::bind_keys`]) and focus traversal.
//! - [`Button`], [`Toggle`], [`Modal`]: stateless components built in
//!   `render` (`RenderOnce`).
//! - [`TextInput`]: a single-line input entity (`cx.new(..)`), with its
//!   window-free editing model [`text_input::EditBuffer`].
//! - [`gallery`]: a developer view of all of the above
//!   (`YOINK_UI_GALLERY=1`).

pub mod button;
pub mod gallery;
pub mod keys;
pub mod modal;
pub mod text_input;
pub mod theme;
pub mod toggle;

pub use button::{Button, ButtonVariant};
pub use modal::Modal;
pub use text_input::{CharFilter, TextInput, TextInputEvent};
pub use toggle::Toggle;
