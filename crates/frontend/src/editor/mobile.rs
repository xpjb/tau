use super::*;
#[cfg(target_os = "android")]
use chad::android::{PhysicalRect, TextInputConfig, TextInputOptions};
#[cfg(any(target_os = "android", test))]
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[cfg(any(target_os = "android", test))]
use sanscale::edit::{EditState, TextStore};

#[cfg(any(target_os = "android", test))]
pub(crate) fn utf16_to_byte(text: &String, index: usize) -> Option<usize> {
    if index > text.utf16_len() {
        return None;
    }
    let byte = text.utf16_to_byte(index);
    (text.byte_to_utf16(byte) == index).then_some(byte)
}

impl Editor {
    pub fn native_id(&self) -> u64 { self.native_id }
    #[cfg(target_os = "android")]
    pub fn utf16_state(&self) -> Option<(usize, usize, usize, Option<Range<usize>>)> {
        if self.anchor > self.value.len() || !self.value.is_char_boundary(self.anchor)
            || self.caret.byte_index > self.value.len() || !self.value.is_char_boundary(self.caret.byte_index)
        {
            return None;
        }
        let mut state = EditState::new();
        state.caret = self.caret;
        state.anchor = (self.anchor != self.caret.byte_index).then_some(self.anchor);
        state.composing = self.native_composition.clone();
        let s = state.read_utf16_state(&self.value);
        Some((s.len, s.anchor, s.focus, s.composing_start.zip(s.composing_end).map(|(a, b)| a..b)))
    }
    #[cfg(target_os = "android")]
    pub fn native_input(&self) -> Option<TextInputConfig> {
        if !self.mounted { return None; }
        let view = self.view?;
        Some(TextInputConfig {
            id: self.native_id,
            revision: self.native_revision,
            caret_rect: PhysicalRect::new(view.rect.x, view.rect.y, view.rect.width, view.rect.height),
            options: TextInputOptions { multiline: !self.single_line, secure: view.secret },
        })
    }
    #[cfg(any(target_os = "android", test))]
    pub fn read_utf16(&self, range: Range<usize>) -> Option<(Range<usize>, String)> {
        if range.start > range.end || range.end > self.value.utf16_len() { return None; }
        Some(EditState::new().read_utf16(&self.value, range))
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
        let byte = |offset| normalize(&candidate[..offset], self.single_line).len();
        let anchor = byte(anchor_raw);
        let caret = byte(focus_raw);
        let composition = comp_raw.map(|range| byte(range.start)..byte(range.end));
        let value = normalize(&candidate, self.single_line);
        let changed = self.value != value;
        if !changed && self.anchor == anchor && self.caret.byte_index == caret
            && self.native_composition == composition { return Some(false); }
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
        Some(changed)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/editor/mobile.rs"]
mod tests;
