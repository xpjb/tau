use super::*;
use sanscale::edit::Handle;

#[derive(Clone, Copy)]
pub(crate) struct SelectionHandle {
    pub start: bool,
    pub caret: Rect,
    pub knob: Rect,
}

impl SelectionHandle {
    pub fn center(self) -> Vec2 {
        Vec2::new(self.knob.x + self.knob.width / 2., self.knob.y + self.knob.height / 2.)
    }
}

impl Editor {
    pub(crate) fn selection_handles(&self, text: &TextService) -> Vec<SelectionHandle> {
        if !self.visible { return vec![]; }
        let Some(view) = self.field.view else { return vec![]; };
        let diameter = (view.size * 0.9).min(view.rect.height);
        let max_y = if self.field.single_line {
            view.rect.y + view.rect.height - diameter * 0.25
        } else {
            view.rect.y + view.rect.height - diameter
        };
        self.field.selection_handles(text).into_iter().flatten().map(|h| {
            let start = h.handle == Handle::Start;
            let caret = Rect::new(h.stem.x + h.stem.width * 0.5, h.stem.y, h.stem.width, h.stem.height);
            let x = (caret.x - if start { diameter } else { 0. })
                .clamp(view.rect.x, (view.rect.x + view.rect.width - diameter).max(view.rect.x));
            let y = (caret.y + caret.height).min(max_y).max(view.rect.y);
            SelectionHandle { start, caret, knob: Rect::new(x, y, diameter, diameter) }
        }).collect()
    }

    pub(crate) fn draw_selection_handles(&self, text: &TextService, layer: &mut Layer) {
        for handle in self.selection_handles(text) {
            layer.rounded_rect(handle.knob, handle.knob.width / 2., color(0x67d4ff));
            let top = handle.knob.y.min(handle.caret.y + handle.caret.height);
            layer.rect(
                Rect::new(handle.caret.x, top, 1.5, (handle.knob.y + handle.knob.height / 2. - top).max(1.)),
                color(0x67d4ff),
            );
        }
    }

    pub(crate) fn grab_selection_handle(&mut self, text: &TextService, point: Vec2) -> Option<Vec2> {
        if !self.visible { return None; }
        let radius = self.field.view?.size * 1.8;
        let handle = self.selection_handles(text).into_iter().filter_map(|h| {
            let c = h.center();
            let d2 = (c.x - point.x).powi(2) + (c.y - point.y).powi(2);
            (d2 <= radius * radius).then_some((h, d2))
        }).min_by(|a, b| a.1.total_cmp(&b.1))?.0;
        let range = self.field.range();
        self.stop_scrolling();
        self.field.state.composing = None;
        self.field.state.anchor = Some(if handle.start { range.end } else { range.start });
        self.field.state.caret.byte_index = if handle.start { range.start } else { range.end };
        self.field.state.goal = None;
        self.field.state.bump_ime_rev();
        self.field.follow_caret = false;
        Some(Vec2::new(point.x - handle.caret.x, point.y - handle.caret.y - handle.caret.height / 2.))
    }

    #[cfg(target_os = "android")]
    pub(crate) fn selection_rect(&self, text: &TextService) -> Option<Rect> {
        let caret = self.ime_rect(text)?;
        let mut bounds = caret;
        for handle in self.selection_handles(text) {
            let right = (bounds.x + bounds.width).max(handle.caret.x + handle.caret.width);
            let bottom = (bounds.y + bounds.height).max(handle.caret.y + handle.caret.height);
            bounds.x = bounds.x.min(handle.caret.x);
            bounds.y = bounds.y.min(handle.caret.y);
            bounds.width = right - bounds.x;
            bounds.height = bottom - bounds.y;
        }
        Some(crate::render::intersect(bounds, self.field.view?.inner()))
    }
}
