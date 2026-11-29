//! Same-window IME adapter. All input destinations are retained, source-bound fields.
use super::*;
use chad::{PhysicalRect, TextInputState};
#[cfg(test)]
use chad::TextInputEvent;
#[cfg(target_os = "android")]
use chad::winit::text_input::{
    TextInputApplyResult, TextInputEdit, TextInputRequest, TextInputResponse,
    TextInputSessionId, TextInputState as PlatformTextInputState, TextSelection, TextSnapshot,
};

impl App {
    fn native_editor(&self) -> Option<&Editor> {
        if !self.ui.mobile || self.root.viewer.is_some() || self.root.menu.is_some() {
            return None;
        }
        let edit = self.ui.native.as_ref()?;
        if !self.root.owns(edit.target, &self.controller, &self.ui) { return None; }
        if !edit.matches(edit.token, &self.controller) || self.ui.focus != Some(edit.target) {
            return None;
        }
        let field = self.root.editor_ref(Some(edit.target))?;
        if !field.control.enabled
            || field.control.rect.is_none()
            || field.control.clip.width <= 0.
            || field.control.clip.height <= 0.
        {
            return None;
        }
        (field.editor.native_id() == edit.token).then_some(&field.editor)
    }
    pub fn native_input(&self) -> Option<(TextInputState, u64)> {
        let mut input = self.native_editor()?.native_input()?;
        let field = self.root.editor_ref(Some(self.ui.native.as_ref()?.target))?;
        let rect = crate::render::intersect(field.control.rect?, field.control.clip);
        if rect.width <= 0. || rect.height <= 0. {
            return None;
        }
        let selection = crate::render::intersect(
            field.editor.selection_rect(&self.services.renderer.text).unwrap_or(rect), rect);
        input.caret_rect = PhysicalRect::new(selection.x, selection.y, selection.width, selection.height);
        Some((input, self.ui.input_request))
    }
    #[cfg(test)]
    pub fn native_edit(&mut self, edit: TextInputEvent) {
        if !self.native_editor().is_some_and(|editor| editor.accepts_native_edit(&edit)) {
            return;
        }
        let target = self.ui.native.as_ref().unwrap().target;
        let changed = self.root.editor(Some(target)).is_some_and(|field| field.editor.native_edit(edit));
        if changed {
            self.edited();
        }
        self.ui.dirty = true;
    }
    #[cfg(target_os = "android")]
    pub fn has_native_selection(&self) -> bool {
        self.native_editor().is_some_and(|editor| !editor.selected().is_empty())
    }
    #[cfg(target_os = "android")]
    pub fn text_input_request(
        &mut self,
        session_id: TextInputSessionId,
        request: TextInputRequest,
    ) -> TextInputResponse {
        let platform_state = |editor: &Editor| -> Option<PlatformTextInputState> {
            let (text_len, anchor, focus, composition) = editor.utf16_state()?;
            Some(PlatformTextInputState { text_len, selection: TextSelection::new(anchor, focus), composition })
        };
        let Some(editor) = self.native_editor().filter(|e| e.native_id() == session_id.into_raw()) else {
            return match request {
                TextInputRequest::Apply(_) => TextInputResponse::Applied(TextInputApplyResult::StaleSession),
                _ => TextInputResponse::Unsupported,
            };
        };
        let Some(current) = platform_state(editor) else {
            return TextInputResponse::Unsupported;
        };
        match request {
            TextInputRequest::State => TextInputResponse::State(current),
            TextInputRequest::Read { range } => editor
                .read_utf16(range)
                .map(|(actual, text)| TextInputResponse::Text(TextSnapshot { range: actual, text, state: current }))
                .unwrap_or(TextInputResponse::Unsupported),
            TextInputRequest::Apply(TextInputEdit { replacement, selection, composition }) => {
                let target = self.ui.native.as_ref().unwrap().target;
                let applied = self.root.editor(Some(target)).and_then(|field| {
                    let rep = replacement.as_ref().map(|r| (r.range.clone(), r.text.as_str()));
                    field.editor.apply_utf16(rep, (selection.anchor, selection.focus), composition)
                });
                let Some(changed) = applied else {
                    return TextInputResponse::Applied(TextInputApplyResult::Rejected(current));
                };
                if changed { self.edited(); }
                self.ui.dirty = true;
                let next = self.root.editor_ref(Some(target))
                    .and_then(|field| platform_state(&field.editor))
                    .unwrap_or(current);
                TextInputResponse::Applied(TextInputApplyResult::Applied(next))
            }
            TextInputRequest::RectForRange { .. } => TextInputResponse::Rect(None),
            TextInputRequest::IndexForPoint { .. } => TextInputResponse::Index(None),
            _ => TextInputResponse::Unsupported,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/app/mobile_input.rs"]
mod tests;
