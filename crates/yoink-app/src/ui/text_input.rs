//! A single-line text input.
//!
//! Split in two layers:
//!
//! - [`EditBuffer`]: plain Rust, no GPUI. Text, selection, caret movement
//!   by `char` boundaries, max length and the character filter. Unit-tested
//!   without a window.
//! - [`TextInput`]: the GPUI entity. Focus, key actions, mouse selection,
//!   clipboard, IME (via [`EntityInputHandler`]) and painting. Ported from
//!   `gpui-0.3.0/examples/input.rs`, reduced to one line and using `char`
//!   boundaries instead of grapheme clusters (our fields are short ASCII-ish
//!   values: names, 6-digit codes, IP addresses).
//!
//! Offsets are UTF-8 byte offsets that always sit on `char` boundaries. The
//! IME interface speaks UTF-16, converted at the edge.

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, GlobalElementId, KeyDownEvent,
    Keystroke, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad,
    Pixels, Point, Role, ShapedLine, SharedString, Style, TextRun, UTF16Selection, UnderlineStyle,
    Window, div, fill, point, prelude::*, px, relative, size,
};

use super::keys::{
    Backspace, Confirm, Copy, Cut, Delete, End, Home, Left, Paste, Right, SelectAll, SelectEnd,
    SelectHome, SelectLeft, SelectRight, TEXT_INPUT_CONTEXT,
};
use super::theme::{self, Ink, Typeset, color, space};

/// Which characters a field accepts. Rejected characters are dropped from
/// typed and pasted text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CharFilter {
    /// Any non-control character (names).
    #[default]
    Any,
    /// ASCII digits only (pairing codes).
    Digits,
    /// Printable ASCII without spaces (IP addresses, host names, ports).
    AsciiGraphic,
}

impl CharFilter {
    /// Whether `c` may appear in the field.
    pub fn accepts(self, c: char) -> bool {
        match self {
            CharFilter::Any => !c.is_control(),
            CharFilter::Digits => c.is_ascii_digit(),
            CharFilter::AsciiGraphic => c.is_ascii_graphic(),
        }
    }
}

/// The editing model of a single-line field: text, selection, limits.
/// `Debug` never prints the text: fields may hold pairing codes (I6).
#[derive(Clone)]
pub struct EditBuffer {
    text: String,
    /// Byte range of the selection; empty means a caret.
    selection: Range<usize>,
    /// True when the caret is at `selection.start` (selected leftwards).
    reversed: bool,
    max_chars: usize,
    filter: CharFilter,
}

impl std::fmt::Debug for EditBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditBuffer")
            .field("chars", &self.text.chars().count())
            .field("selection", &self.selection)
            .field("reversed", &self.reversed)
            .field("max_chars", &self.max_chars)
            .field("filter", &self.filter)
            .finish()
    }
}

impl EditBuffer {
    /// An empty buffer holding at most `max_chars` characters that pass `filter`.
    pub fn new(max_chars: usize, filter: CharFilter) -> Self {
        Self {
            text: String::new(),
            selection: 0..0,
            reversed: false,
            max_chars,
            filter,
        }
    }

    /// The current text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The selection as a byte range.
    pub fn selection(&self) -> Range<usize> {
        self.selection.clone()
    }

    /// Whether the caret sits at the start of the selection.
    pub fn is_reversed(&self) -> bool {
        self.reversed
    }

    /// Byte offset of the caret (the moving end of the selection).
    pub fn cursor(&self) -> usize {
        if self.reversed {
            self.selection.start
        } else {
            self.selection.end
        }
    }

    /// The selected text.
    pub fn selected_text(&self) -> &str {
        &self.text[self.selection.clone()]
    }

    /// Cleans `input` for this field: `\n` and `\t` become a space, `\r`
    /// is dropped, then characters the filter rejects are dropped. Lazy and
    /// not length-limited, so callers can stop early instead of copying a
    /// huge paste.
    fn sanitized_chars<'a>(&'a self, input: &'a str) -> impl Iterator<Item = char> + 'a {
        input
            .chars()
            .filter(|&c| c != '\r')
            .map(|c| if c == '\n' || c == '\t' { ' ' } else { c })
            .filter(|&c| self.filter.accepts(c))
    }

    /// Replaces all text (sanitized and truncated) and puts the caret at
    /// the end. Returns whether the text changed.
    pub fn set_text(&mut self, text: &str) -> bool {
        let before = std::mem::take(&mut self.text);
        self.selection = 0..0;
        self.reversed = false;
        self.replace(0..0, text);
        self.text != before
    }

    /// Replaces the selection with `input` (see [`Self::replace`]). Returns
    /// whether the text changed.
    pub fn insert(&mut self, input: &str) -> bool {
        let before = self.text.clone();
        self.replace(self.selection.clone(), input);
        self.text != before
    }

    /// Replaces `range` (clamped to `char` boundaries) with `input`,
    /// sanitized and truncated so the text stays within `max_chars`. The
    /// caret lands after the inserted text. Returns the inserted byte range.
    pub fn replace(&mut self, range: Range<usize>, input: &str) -> Range<usize> {
        let range = self.clamp_range(range);
        let removed_chars = self.text[range.clone()].chars().count();
        let kept_chars = self.text.chars().count() - removed_chars;
        let room = self.max_chars.saturating_sub(kept_chars);
        // Stream, so a huge paste never becomes a huge allocation.
        let insert: String = self.sanitized_chars(input).take(room).collect();
        self.text.replace_range(range.clone(), &insert);
        let end = range.start + insert.len();
        self.selection = end..end;
        self.reversed = false;
        range.start..end
    }

    /// Deletes the selection, or the character before the caret. Returns
    /// whether anything was deleted.
    pub fn backspace(&mut self) -> bool {
        if self.selection.is_empty() {
            let cursor = self.cursor();
            let prev = self.prev_boundary(cursor);
            if prev == cursor {
                return false;
            }
            self.selection = prev..cursor;
        }
        self.delete_selection()
    }

    /// Deletes the selection, or the character after the caret. Returns
    /// whether anything was deleted.
    pub fn delete(&mut self) -> bool {
        if self.selection.is_empty() {
            let cursor = self.cursor();
            let next = self.next_boundary(cursor);
            if next == cursor {
                return false;
            }
            self.selection = cursor..next;
        }
        self.delete_selection()
    }

    /// Moves one character left; collapses a selection to its start first.
    /// With `extend`, moves the caret end of the selection instead.
    pub fn move_left(&mut self, extend: bool) {
        if extend {
            self.select_to(self.prev_boundary(self.cursor()));
        } else if self.selection.is_empty() {
            self.move_to(self.prev_boundary(self.cursor()));
        } else {
            self.move_to(self.selection.start);
        }
    }

    /// Moves one character right; collapses a selection to its end first.
    pub fn move_right(&mut self, extend: bool) {
        if extend {
            self.select_to(self.next_boundary(self.cursor()));
        } else if self.selection.is_empty() {
            self.move_to(self.next_boundary(self.cursor()));
        } else {
            self.move_to(self.selection.end);
        }
    }

    /// Moves (or with `extend`, selects) to the start.
    pub fn move_home(&mut self, extend: bool) {
        if extend {
            self.select_to(0);
        } else {
            self.move_to(0);
        }
    }

    /// Moves (or with `extend`, selects) to the end.
    pub fn move_end(&mut self, extend: bool) {
        let end = self.text.len();
        if extend {
            self.select_to(end);
        } else {
            self.move_to(end);
        }
    }

    /// Selects all text.
    pub fn select_all(&mut self) {
        self.selection = 0..self.text.len();
        self.reversed = false;
    }

    /// Puts a caret at `offset` (clamped to a `char` boundary).
    pub fn move_to(&mut self, offset: usize) {
        let offset = self.clamp(offset);
        self.selection = offset..offset;
        self.reversed = false;
    }

    /// Moves the caret end of the selection to `offset`, keeping the anchor.
    pub fn select_to(&mut self, offset: usize) {
        let offset = self.clamp(offset);
        if self.reversed {
            self.selection.start = offset;
        } else {
            self.selection.end = offset;
        }
        if self.selection.end < self.selection.start {
            self.reversed = !self.reversed;
            self.selection = self.selection.end..self.selection.start;
        }
    }

    /// Sets the selection to `range` (clamped).
    pub fn set_selection(&mut self, range: Range<usize>) {
        self.selection = self.clamp_range(range);
        self.reversed = false;
    }

    /// Offset of the character boundary before `offset` (0 at the start).
    pub fn prev_boundary(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        self.text[..offset]
            .char_indices()
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    /// Offset of the character boundary after `offset` (len at the end).
    pub fn next_boundary(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        self.text[offset..]
            .chars()
            .next()
            .map_or(self.text.len(), |c| offset + c.len_utf8())
    }

    /// Clamps `offset` to the text and rounds it down to a `char` boundary.
    pub fn clamp(&self, offset: usize) -> usize {
        let mut offset = offset.min(self.text.len());
        while !self.text.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    }

    /// Clamps both ends of `range` and orders them.
    pub fn clamp_range(&self, range: Range<usize>) -> Range<usize> {
        let a = self.clamp(range.start);
        let b = self.clamp(range.end);
        a.min(b)..a.max(b)
    }

    /// Converts a byte offset to a UTF-16 offset.
    pub fn offset_to_utf16(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        self.text[..offset].encode_utf16().count()
    }

    /// Converts a UTF-16 offset to a byte offset on a `char` boundary.
    pub fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        for (index, c) in self.text.char_indices() {
            if utf16 >= offset {
                return index;
            }
            utf16 += c.len_utf16();
        }
        self.text.len()
    }

    /// Converts a byte range to a UTF-16 range.
    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    /// Converts a UTF-16 range to a byte range.
    pub fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    fn delete_selection(&mut self) -> bool {
        let range = self.selection.clone();
        if range.is_empty() {
            return false;
        }
        self.text.replace_range(range.clone(), "");
        self.selection = range.start..range.start;
        self.reversed = false;
        true
    }
}

/// Events a [`TextInput`] emits. Subscribe with
/// `cx.subscribe(&input, |this, input, event: &TextInputEvent, cx| ..)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextInputEvent {
    /// The user changed the text (typing, deleting, paste, cut, IME commit).
    /// Not emitted for [`TextInput::set_text`].
    Changed,
    /// The user pressed Enter in the field.
    Submitted,
}

/// A single-line text input entity. Create with
/// `cx.new(|cx| TextInput::new(cx, "Placeholder", 32, CharFilter::Any))`.
pub struct TextInput {
    focus_handle: FocusHandle,
    buffer: EditBuffer,
    placeholder: SharedString,
    /// Byte range of uncommitted IME composition text.
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    /// Horizontal scroll so the caret stays visible in long text.
    scroll_x: Pixels,
    is_selecting: bool,
    /// What pressed keys are written as, if it is for those.
    pressed: Option<fn(&Keystroke) -> Option<String>>,
    /// What it is for, for a screen reader.
    name: &'static str,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl TextInput {
    /// An empty field for `name`, showing `placeholder`, holding at most `max_chars`
    /// characters accepted by `filter`. It is a tab stop at tab index 0.
    pub fn new(
        cx: &mut Context<Self>,
        name: &'static str,
        placeholder: impl Into<SharedString>,
        max_chars: usize,
        filter: CharFilter,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle().tab_stop(true),
            buffer: EditBuffer::new(max_chars, filter),
            placeholder: placeholder.into(),
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            scroll_x: px(0.0),
            is_selecting: false,
            pressed: None,
            name,
        }
    }

    /// Keys that `pressed` knows are not typed into it, but written down as a whole.
    pub fn for_keys(mut self, pressed: fn(&Keystroke) -> Option<String>) -> Self {
        self.pressed = Some(pressed);
        self
    }

    /// The current text.
    pub fn text(&self) -> &str {
        self.buffer.text()
    }

    /// Replaces the text (sanitized and truncated) without emitting
    /// [`TextInputEvent::Changed`].
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.buffer.set_text(text);
        self.marked_range = None;
        cx.notify();
    }

    /// The field's focus handle: `window.focus(&input.read(cx).focus_handle(), cx)`.
    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    fn after_edit(&mut self, changed: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        if changed {
            cx.emit(TextInputEvent::Changed);
        }
        cx.notify();
    }

    fn after_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.backspace();
        self.after_edit(changed, window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.buffer.delete();
        self.after_edit(changed, window, cx);
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_left(false);
        self.after_move(window, cx);
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_right(false);
        self.after_move(window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_left(true);
        self.after_move(window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_right(true);
        self.after_move(window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_home(false);
        self.after_move(window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_end(false);
        self.after_move(window, cx);
    }

    fn select_home(&mut self, _: &SelectHome, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_home(true);
        self.after_move(window, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.move_end(true);
        self.after_move(window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.buffer.select_all();
        self.after_move(window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let changed = self.buffer.insert(&text);
            self.after_edit(changed, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let selected = self.buffer.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.buffer.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
            let changed = self.buffer.insert("");
            self.after_edit(changed, window, cx);
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.pressed.and_then(|pressed| pressed(&event.keystroke)) else {
            return;
        };
        self.buffer.set_text(&text);
        self.after_edit(true, window, cx);
        cx.stop_propagation();
    }

    fn confirm(&mut self, _: &Confirm, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextInputEvent::Submitted);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.is_selecting = true;
        let index = self.index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.buffer.select_to(index);
        } else {
            self.buffer.move_to(index);
        }
        self.after_move(window, cx);
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            let index = self.index_for_mouse_position(event.position);
            self.buffer.select_to(index);
            self.after_move(window, cx);
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return 0;
        };
        if self.buffer.text().is_empty() {
            return 0;
        }
        self.buffer
            .clamp(line.closest_index_for_x(position.x - bounds.left() + self.scroll_x))
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self
            .buffer
            .clamp_range(self.buffer.range_from_utf16(&range_utf16));
        actual_range.replace(self.buffer.range_to_utf16(&range));
        Some(self.buffer.text()[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.buffer.range_to_utf16(&self.buffer.selection()),
            reversed: self.buffer.is_reversed(),
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.buffer.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range| self.buffer.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.buffer.selection());
        let before = self.buffer.text().to_owned();
        self.buffer.replace(range, new_text);
        let changed = self.buffer.text() != before;
        self.after_edit(changed, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range| self.buffer.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.buffer.selection());
        let inserted = self.buffer.replace(range, new_text);
        self.marked_range = (!inserted.is_empty()).then_some(inserted.clone());
        if let Some(selected) = new_selected_range_utf16 {
            let start16 = self.buffer.offset_to_utf16(inserted.start);
            let len16 = self.buffer.text()[inserted.clone()].encode_utf16().count();
            let selected = self.buffer.range_from_utf16(
                &(start16 + selected.start.min(len16)..start16 + selected.end.min(len16)),
            );
            self.buffer.set_selection(selected);
        }
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.last_layout.as_ref()?;
        if layout.text.as_ref() != self.buffer.text() {
            return None;
        }
        let range = self.buffer.range_from_utf16(&range_utf16);
        let left = bounds.left() - self.scroll_x;
        Some(Bounds::from_corners(
            point(left + layout.x_for_index(range.start), bounds.top()),
            point(left + layout.x_for_index(range.end), bounds.bottom()),
        ))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        self.bounds_for_range(range_utf16, bounds, window, cx)
            .into_iter()
            .collect()
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let local = self.last_bounds?.localize(&point)?;
        let layout = self.last_layout.as_ref()?;
        if layout.text.as_ref() != self.buffer.text() {
            return None;
        }
        let index = self
            .buffer
            .clamp(layout.closest_index_for_x(local.x + self.scroll_x));
        Some(self.buffer.offset_to_utf16(index))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.buffer.range_from_utf16(&range_utf16);
        self.buffer.set_selection(range);
        self.after_move(window, cx);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.buffer.text().encode_utf16().count())
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let field = div()
            .id("text-input")
            .role(Role::TextInput)
            .aria_label(self.name)
            .aria_value(self.buffer.text().to_owned())
            .aria_placeholder(self.placeholder.clone())
            .flex()
            .items_center()
            .w_full()
            .h(space(32.0))
            .px(space(10.0))
            .overflow_hidden()
            .key_context(TEXT_INPUT_CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_key_down(cx.listener(Self::on_key))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::confirm))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .rounded(space(theme::RADIUS))
            .border_1()
            .border_color(color(if focused { Ink::Accent } else { Ink::Faint }))
            .bg(color(if focused { Ink::Inset } else { Ink::Control }))
            .text_color(color(Ink::Text))
            .body();
        field.child(TextElement { input: cx.entity() })
    }
}

/// Paints the text, selection and caret of a [`TextInput`] and registers
/// it as the window's IME target while focused.
struct TextElement {
    input: Entity<TextInput>,
}

/// What `prepaint` computed for `paint`.
struct PrepaintState {
    line: Option<ShapedLine>,
    scroll_x: Pixels,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let content: SharedString = input.buffer.text().to_owned().into();
        let selection = input.buffer.selection();
        let cursor = input.buffer.cursor();
        let marked = input.marked_range.clone();
        let previous_scroll = input.scroll_x;
        let style = window.text_style();

        let (display_text, text_color) = if content.is_empty() {
            (input.placeholder.clone(), color(Ink::Faint))
        } else {
            (content.clone(), style.color)
        };
        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = match marked.filter(|_| !content.is_empty()) {
            Some(marked) => vec![
                TextRun {
                    len: marked.start,
                    ..run.clone()
                },
                TextRun {
                    len: marked.end - marked.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - marked.end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect(),
            None => vec![run],
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        // Keep the caret inside the visible width.
        let caret_x = if content.is_empty() {
            px(0.0)
        } else {
            line.x_for_index(cursor)
        };
        let width = bounds.size.width - px(2.0);
        let mut scroll_x = previous_scroll;
        if caret_x - scroll_x > width {
            scroll_x = caret_x - width;
        }
        if caret_x < scroll_x {
            scroll_x = caret_x;
        }
        if content.is_empty() || line.width() <= width {
            scroll_x = px(0.0);
        }
        let left = bounds.left() - scroll_x;

        let (selection, cursor) = if selection.is_empty() {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(left + caret_x, bounds.top()),
                        size(px(2.0), bounds.size.height),
                    ),
                    color(Ink::Text),
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(left + line.x_for_index(selection.start), bounds.top()),
                        point(left + line.x_for_index(selection.end), bounds.bottom()),
                    ),
                    color(Ink::Accent).opacity(0.4),
                )),
                None,
            )
        };
        PrepaintState {
            line: Some(line),
            scroll_x,
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let scroll_x = prepaint.scroll_x;
        let line = prepaint.line.take();
        let selection = prepaint.selection.take();
        let cursor = prepaint.cursor.take();
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            if let Some(selection) = selection {
                window.paint_quad(selection);
            }
            if let Some(line) = line.as_ref() {
                let origin = point(bounds.left() - scroll_x, bounds.top());
                if let Err(error) = line.paint(
                    origin,
                    window.line_height(),
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                ) {
                    tracing::warn!(%error, "text input paint failed");
                }
            }
            if focus_handle.is_focused(window)
                && let Some(cursor) = cursor
            {
                window.paint_quad(cursor);
            }
        });
        // Only keep a layout of the real text: the placeholder must not be
        // used for mouse hit-testing or IME bounds.
        self.input.update(cx, |input, _| {
            input.last_layout = line.filter(|line| line.text.as_ref() == input.buffer.text());
            input.last_bounds = Some(bounds);
            input.scroll_x = scroll_x;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_buffer_inserts_deletes_and_moves_by_char_boundaries() {
        let mut b = EditBuffer::new(64, CharFilter::Any);
        assert!(b.insert("aé🙂z"));
        assert_eq!(b.text(), "aé🙂z");
        assert_eq!(b.cursor(), b.text().len());

        // Left steps over whole characters: z (1 byte), 🙂 (4 bytes).
        b.move_left(false);
        assert_eq!(b.cursor(), 1 + 2 + 4);
        b.move_left(false);
        assert_eq!(b.cursor(), 1 + 2);

        // Backspace removes é (2 bytes), not half of it.
        assert!(b.backspace());
        assert_eq!(b.text(), "a🙂z");
        assert_eq!(b.cursor(), 1);

        // Delete removes the emoji after the caret.
        assert!(b.delete());
        assert_eq!(b.text(), "az");

        // Insert at the caret.
        assert!(b.insert("bc"));
        assert_eq!(b.text(), "abcz");
        assert_eq!(b.cursor(), 3);

        // Home / End and boundary no-ops.
        b.move_home(false);
        assert_eq!(b.cursor(), 0);
        assert!(!b.backspace());
        b.move_end(false);
        assert_eq!(b.cursor(), 4);
        assert!(!b.delete());

        // Shift-selection then typing replaces the selection.
        b.move_left(true);
        b.move_left(true);
        assert_eq!(b.selected_text(), "cz");
        assert!(b.is_reversed());
        assert!(b.insert("Y"));
        assert_eq!(b.text(), "abY");

        // Left collapses a selection to its start.
        b.select_all();
        b.move_left(false);
        assert_eq!(b.selection(), 0..0);

        // Offsets inside a character are rounded down.
        b.set_text("🙂");
        b.move_to(2);
        assert_eq!(b.cursor(), 0);

        // UTF-16 conversions for the IME.
        b.set_text("aé🙂z");
        assert_eq!(b.offset_to_utf16(b.text().len()), 5);
        assert_eq!(b.offset_from_utf16(2), 3);
        assert_eq!(b.offset_from_utf16(4), 7);
    }

    #[test]
    fn edit_buffer_enforces_max_len_and_filter() {
        let mut code = EditBuffer::new(6, CharFilter::Digits);
        assert!(code.insert("12ab34"));
        assert_eq!(code.text(), "1234");
        assert!(code.insert("56789"));
        assert_eq!(code.text(), "123456");
        // Full: further input is dropped and reports no change.
        assert!(!code.insert("7"));
        assert_eq!(code.text(), "123456");
        // Replacing a selection frees its room first.
        code.move_left(true);
        code.move_left(true);
        assert!(code.insert("9999"));
        assert_eq!(code.text(), "123499");
        // Only rejected characters: nothing changes.
        code.backspace();
        assert!(!code.insert("x"));
        assert_eq!(code.text(), "12349");

        let mut ip = EditBuffer::new(15, CharFilter::AsciiGraphic);
        ip.set_text(" 192.168.1.20 é");
        assert_eq!(ip.text(), "192.168.1.20");

        // max_chars counts characters, not bytes.
        let mut name = EditBuffer::new(3, CharFilter::Any);
        name.insert("éé🙂🙂");
        assert_eq!(name.text(), "éé🙂");
    }

    #[test]
    fn paste_strips_newlines_and_respects_filter() {
        let mut name = EditBuffer::new(64, CharFilter::Any);
        assert_eq!(
            name.sanitized_chars("a\r\nb\tc\u{7}").collect::<String>(),
            "a b c"
        );
        name.insert("Ojas\r\nLaptop\n");
        assert_eq!(name.text(), "Ojas Laptop ");
        assert!(!name.text().contains('\n'));

        let mut code = EditBuffer::new(6, CharFilter::Digits);
        code.insert("12 34\r\n56\n78");
        assert_eq!(code.text(), "123456");

        let mut ip = EditBuffer::new(32, CharFilter::AsciiGraphic);
        ip.insert("10.0.0.5\r\n");
        assert_eq!(ip.text(), "10.0.0.5");
    }

    #[test]
    fn edit_buffer_debug_never_prints_the_text() {
        let mut code = EditBuffer::new(6, CharFilter::Digits);
        code.set_text("472915");
        let shown = format!("{code:?} {code:#?}");
        assert!(!shown.contains("472915"), "{shown}");
        assert!(shown.contains("chars: 6"), "{shown}");
    }

    #[test]
    fn huge_paste_is_truncated_to_max_chars() {
        let mut code = EditBuffer::new(6, CharFilter::Digits);
        code.replace(0..0, &"9".repeat(1_000_000));
        assert_eq!(code.text(), "999999");
    }
}
