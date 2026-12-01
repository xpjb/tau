//! Same-window IME adapter for Android.
use super::*;
use chad::android::{PhysicalRect, TextInputConfig};
use chad::winit::text_input::{
    TextInputApplyResult, TextInputEdit, TextInputRequest, TextInputResponse,
    TextInputSessionId, TextInputState as PlatformTextInputState, TextSelection, TextSnapshot,
};

impl App {
    fn native_editor(&self) -> Option<&Editor> {
        if !self.ui.mobile {
            return None;
        }
        let edit = self.ui.native.as_ref()?;
        if !edit.matches(edit.token, &self.controller) || self.ui.interact.focus != Some(edit.field) {
            return None;
        }
        let editor = self.editor_ref(edit.field)?;
        (editor.native_id() == edit.token).then_some(editor)
    }

    pub fn native_input(&self) -> Option<(TextInputConfig, u64)> {
        let editor = self.native_editor()?;
        let mut input = editor.native_input()?;
        let bounds = self.ui.bounds();
        if bounds.width <= 0. || bounds.height <= 0. {
            return None;
        }
        let selection = crate::render::intersect(
            editor.selection_rect(&self.services.renderer.text).unwrap_or(bounds),
            bounds,
        );
        input.caret_rect = PhysicalRect::new(selection.x, selection.y, selection.width, selection.height);
        Some((input, self.ui.input_request))
    }

    pub fn has_native_selection(&self) -> bool {
        self.native_editor().is_some_and(|editor| !editor.selected().is_empty())
    }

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
                let field = self.ui.native.as_ref().unwrap().field;
                let applied = self.editor_for(field).and_then(|ed| {
                    let rep = replacement.as_ref().map(|r| (r.range.clone(), r.text.as_str()));
                    ed.apply_utf16(rep, (selection.anchor, selection.focus), composition)
                });
                let Some(changed) = applied else {
                    return TextInputResponse::Applied(TextInputApplyResult::Rejected(current));
                };
                if changed {
                    match field {
                        ui::Field::Composer => self.composer_edited(),
                        ui::Field::DraftTitle => self.draft_title_edited(),
                        ui::Field::DraftCwd => self.draft_cwd_edited(),
                        ui::Field::CodeSearch => self.code_query(),
                        _ => {}
                    }
                }
                self.ui.dirty = true;
                let next = self.native_editor().and_then(platform_state).unwrap_or(current);
                TextInputResponse::Applied(TextInputApplyResult::Applied(next))
            }
            TextInputRequest::RectForRange { .. } => TextInputResponse::Rect(None),
            TextInputRequest::IndexForPoint { .. } => TextInputResponse::Index(None),
            _ => TextInputResponse::Unsupported,
        }
    }
}
