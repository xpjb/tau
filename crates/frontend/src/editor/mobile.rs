use super::*;
#[cfg(any(target_os = "android", test))]
use chad::{PhysicalRect, TextInputOptions, TextInputState};
#[cfg(test)]
use chad::TextInputEvent;
#[cfg(any(target_os = "android", test))]
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(target_os = "android")]
fn byte_to_utf16(text: &str, byte: usize) -> Option<usize> {
    (byte <= text.len() && text.is_char_boundary(byte))
        .then(|| text[..byte].encode_utf16().count())
}

#[cfg(any(target_os = "android", test))]
pub(crate) fn utf16_to_byte(text: &str, index: usize) -> Option<usize> {
    let mut units = 0;
    for (byte, character) in text.char_indices() {
        if units == index { return Some(byte); }
        units += character.len_utf16();
        if units > index { return None; }
    }
    (units == index).then_some(text.len())
}

#[cfg(any(target_os = "android", test))]
fn utf16_read_boundary(text: &str, index: usize, round_up: bool) -> Option<(usize, usize)> {
    let mut units = 0;
    for (byte, character) in text.char_indices() {
        if units == index { return Some((units, byte)); }
        let next = units + character.len_utf16();
        if index < next {
            return Some(if round_up { (next, byte + character.len_utf8()) } else { (units, byte) });
        }
        units = next;
    }
    (units == index).then_some((units, text.len()))
}

impl Editor {
    pub fn native_id(&self) -> u64 { self.native_id }
    #[cfg(target_os = "android")]
    pub fn utf16_state(&self) -> Option<(usize, usize, usize, Option<Range<usize>>)> {
        let anchor = byte_to_utf16(&self.value, self.anchor)?;
        let focus = byte_to_utf16(&self.value, self.caret.byte_index)?;
        let composition = match &self.native_composition {
            Some(range) => Some(byte_to_utf16(&self.value, range.start)?..byte_to_utf16(&self.value, range.end)?),
            None => None,
        };
        Some((self.value.encode_utf16().count(), anchor, focus, composition))
    }
    #[cfg(any(target_os = "android", test))]
    pub fn native_input(&self) -> Option<TextInputState> {
        if !self.visible { return None; }
        let view = self.view?;
        Some(TextInputState {
            id: self.native_id,
            revision: self.native_revision,
            caret_rect: PhysicalRect::new(view.rect.x, view.rect.y, view.rect.width, view.rect.height),
            options: TextInputOptions { multiline: !self.single_line, secure: view.secret },
        })
    }
    #[cfg(any(target_os = "android", test))]
    pub fn read_utf16(&self, range: Range<usize>) -> Option<(Range<usize>, String)> {
        if range.start > range.end || range.end > self.value.encode_utf16().count() { return None; }
        let (actual_start, start) = utf16_read_boundary(&self.value, range.start, false)?;
        let (actual_end, end) = utf16_read_boundary(&self.value, range.end, true)?;
        Some((actual_start..actual_end, self.value[start..end].to_owned()))
    }
    #[cfg(any(target_os = "android", test))]
    pub fn apply_utf16(
        &mut self,
        replacement: Option<(Range<usize>, &str)>,
        selection: (usize, usize),
        composition: Option<Range<usize>>,
    ) -> Option<bool> {
        let mut candidate = self.value.clone();
        if let Some((range, text)) = replacement {
            if range.start > range.end { return None; }
            let start = utf16_to_byte(&candidate, range.start)?;
            let end = utf16_to_byte(&candidate, range.end)?;
            candidate.replace_range(start..end, text);
        }
        if candidate.len() > tau_net::MAX_REQUEST_BYTES { return None; }
        let anchor_raw = utf16_to_byte(&candidate, selection.0)?;
        let focus_raw = utf16_to_byte(&candidate, selection.1)?;
        let comp_raw = match composition {
            Some(range) => {
                if range.start > range.end { return None; }
                Some(utf16_to_byte(&candidate, range.start)?..utf16_to_byte(&candidate, range.end)?)
            }
            None => None,
        };
        Some(self.commit_native(candidate, anchor_raw, focus_raw, comp_raw))
    }
    #[cfg(test)]
    pub fn accepts_native_edit(&self, edit: &TextInputEvent) -> bool {
        self.native_id == edit.id && self.native_revision == edit.generation
    }
    /// Native composition is applied to the real value immediately. Selection
    /// and composition-only events never write a draft.
    #[cfg(test)]
    pub fn native_edit(&mut self, edit: TextInputEvent) -> bool {
        if !self.accepts_native_edit(&edit) { return false; }
        let mut candidate = self.value.clone();
        if let Some(splice) = edit.splice {
            if splice.range.start > splice.range.end
                || splice.range.end > candidate.len()
                || !candidate.is_char_boundary(splice.range.start)
                || !candidate.is_char_boundary(splice.range.end)
            {
                return false;
            }
            candidate.replace_range(splice.range, &splice.replacement);
        }
        if candidate.len() > tau_net::MAX_REQUEST_BYTES
            || edit.selection.anchor > candidate.len()
            || edit.selection.focus > candidate.len()
            || !candidate.is_char_boundary(edit.selection.anchor)
            || !candidate.is_char_boundary(edit.selection.focus)
            || edit.composition.as_ref().is_some_and(|range| {
                range.start > range.end
                    || range.end > candidate.len()
                    || !candidate.is_char_boundary(range.start)
                    || !candidate.is_char_boundary(range.end)
            })
        {
            return false;
        }
        self.commit_native(candidate, edit.selection.anchor, edit.selection.focus, edit.composition)
    }
    #[cfg(any(target_os = "android", test))]
    fn commit_native(&mut self, candidate: String, anchor_raw: usize, focus_raw: usize, comp_raw: Option<Range<usize>>) -> bool {
        let byte = |offset| normalize(&candidate[..offset], self.single_line).len();
        let anchor = byte(anchor_raw);
        let caret = byte(focus_raw);
        let composition = comp_raw.map(|range| byte(range.start)..byte(range.end));
        let value = normalize(&candidate, self.single_line);
        let changed = self.value != value;
        if !changed && self.anchor == anchor && self.caret.byte_index == caret
            && self.native_composition == composition { return false; }
        self.stop_scrolling();
        if changed {
            self.undo.push(self.snapshot());
            if self.undo.len() > 64 { self.undo.remove(0); }
            self.redo.clear();
            self.value = value;
            self.layout = None;
        }
        self.caret = Caret { byte_index: caret, line_index: 0 };
        self.anchor = anchor;
        self.composition = None;
        self.native_composition = composition;
        self.after_edit = true;
        self.goal = None;
        self.follow_caret = true;
        changed
    }
}

#[cfg(test)]
#[path = "../../tests/unit/editor/mobile.rs"]
mod tests;
