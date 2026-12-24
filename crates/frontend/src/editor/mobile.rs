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

impl Editor {
    pub fn native_id(&self) -> u64 {
        self.native_id
    }

    #[cfg(target_os = "android")]
    pub fn utf16_state(&self) -> Option<(usize, usize, usize, Option<Range<usize>>)> {
        let s = self.field.utf16_state();
        Some((s.len, s.anchor, s.focus, s.composing_start.zip(s.composing_end).map(|(a, b)| a..b)))
    }

    #[cfg(target_os = "android")]
    pub fn native_input(&self) -> Option<TextInputConfig> {
        if !self.mounted { return None; }
        let view = self.field.view?;
        Some(TextInputConfig {
            id: self.native_id,
            revision: self.field.state.ime_rev(),
            caret_rect: PhysicalRect::new(view.rect.x, view.rect.y, view.rect.width, view.rect.height),
            options: TextInputOptions { multiline: !self.field.single_line, secure: view.secret },
        })
    }

    #[cfg(any(target_os = "android", test))]
    pub fn read_utf16(&self, range: Range<usize>) -> Option<(Range<usize>, String)> {
        self.field.read_utf16(range)
    }

    #[cfg(any(target_os = "android", test))]
    pub fn apply_utf16(
        &mut self,
        replacement: Option<(Range<usize>, &str)>,
        selection: (usize, usize),
        composition: Option<Range<usize>>,
    ) -> Option<bool> {
        self.stop_scrolling();
        self.field.apply_utf16_strict(replacement, selection, composition)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/editor/mobile.rs"]
mod tests;
