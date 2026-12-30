//! Shared composer/settings/dialog editor: thin paint-walk + scroll wrapper
//! over `sanscale::edit::Field`.

use crate::render::{Layer, Renderer, color};
use crate::scroll::ScrollMotion;
use sanscale::edit::{Field, FieldView};
use sanscale::{Draw, FontChainHandle, Rect, TextService, Vec2};
use std::ops::{Deref, DerefMut};
use std::time::Instant;

pub(crate) mod mobile;
mod touch;

#[cfg(test)]
use sanscale::{Layout, ShapedHandle};
#[cfg(test)]
type View = FieldView;

pub struct Editor {
    pub field: Field,
    native_id: u64,
    visible: bool,
    mounted: bool,
    motion: [ScrollMotion; 2],
}

impl Deref for Editor {
    type Target = Field;
    fn deref(&self) -> &Field {
        &self.field
    }
}

impl DerefMut for Editor {
    fn deref_mut(&mut self) -> &mut Field {
        &mut self.field
    }
}

impl Editor {
    fn wrap(mut field: Field) -> Self {
        field.max_bytes = tau_net::MAX_REQUEST_BYTES;
        Self {
            field,
            native_id: mobile::next_id(),
            visible: false,
            mounted: false,
            motion: [ScrollMotion::default(), ScrollMotion::default()],
        }
    }

    pub fn new(value: String) -> Self {
        Self::wrap(Field::multi(value))
    }

    pub fn line(value: String) -> Self {
        Self::wrap(Field::single(value))
    }

    pub fn composer(value: String) -> Self {
        Self::wrap(Field::composer(value))
    }

    pub fn at_top(mut self) -> Self {
        self.field = self.field.at_top();
        self
    }

    pub fn selected(&self) -> &str {
        self.field.selected_text()
    }

    pub fn composing(&self) -> bool {
        self.field.composing()
    }

    pub fn select_word(&mut self) {
        self.stop_scrolling();
        self.field.select_word_at_caret();
    }

    pub fn replace(&mut self, value: &str) -> bool {
        self.stop_scrolling();
        self.field.replace(value)
    }

    pub fn preedit(&mut self, text: String, cursor: Option<(usize, usize)>) {
        self.stop_scrolling();
        self.field.preedit(text, cursor);
    }

    pub fn key(&mut self, text: &mut TextService, chain: FontChainHandle, key: &str, ctrl: bool, shift: bool) -> bool {
        if self.field.composing() {
            return false;
        }
        self.stop_scrolling();
        if self.field.view.is_none()
            && !matches!(key, "a" | "A" | "z" | "Z" | "y" | "Y" | "Space" | "Enter" | "Tab")
        {
            return false;
        }
        self.field.key(text, chain, key, ctrl, shift)
    }

    pub fn hit(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2, extend: bool) {
        self.stop_scrolling();
        self.field.hit(text, chain, point, extend);
    }

    pub(crate) fn mouse_down(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2, clicks: u8, shift: bool) {
        self.stop_scrolling();
        self.field.mouse_down(text, chain, point, clicks, shift);
    }

    pub(crate) fn mouse_drag(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2) {
        self.stop_scrolling();
        self.field.mouse_drag(text, chain, point);
    }

    pub fn hide(&mut self) {
        self.visible = false;
        self.mounted = false;
    }

    #[cfg(test)]
    pub(crate) fn is_mounted(&self) -> bool {
        self.mounted
    }

    pub fn offscreen(&mut self, rect: Rect, size: f32, secret: bool) {
        self.field.view = Some(FieldView { rect, size, secret });
        self.visible = false;
        self.mounted = true;
    }

    pub(crate) fn stop_scrolling(&mut self) {
        for m in &mut self.motion {
            m.stop();
        }
    }

    pub(crate) fn begin_scroll(&mut self, point: Vec2, now: Instant) {
        self.motion[0].begin_drag(-point.x, now);
        self.motion[1].begin_drag(-point.y, now);
    }

    pub(crate) fn sample_scroll(&mut self, point: Vec2, scale: f32, now: Instant) {
        self.motion[0].sample(-point.x, scale, now);
        self.motion[1].sample(-point.y, scale, now);
    }

    pub(crate) fn end_scroll(&mut self, now: Instant, scale: f32) {
        let axis = usize::from(!self.field.single_line);
        self.motion[1 - axis].stop();
        self.motion[axis].end_drag(now, scale);
    }

    pub(crate) fn can_scroll_axis(&self, text: &TextService, horizontal: bool) -> bool {
        let Some(view) = self.field.view else { return false; };
        let Some(block) = self.field.cached_block() else { return false; };
        let extent = Field::scroll_extent(text.measure(block), view);
        if horizontal { extent.x > 0.5 } else { extent.y > 0.5 }
    }

    pub(crate) fn scroll_input(&mut self, text: &mut TextService, chain: FontChainHandle, amount: f32, horizontal: bool, precise: bool) -> bool {
        let Some(view) = self.field.view else { return false; };
        let Some(block) = self.field.prepare_view(text, chain, false) else { return false; };
        let max = Field::scroll_extent(text.measure(block), view);
        let horizontal = horizontal || self.field.single_line;
        let axis = usize::from(!horizontal);
        self.motion[1 - axis].stop();
        let before = self.field.scroll;
        let (value, max) = if horizontal { (&mut self.field.scroll.x, max.x) } else { (&mut self.field.scroll.y, max.y) };
        *value = self.motion[axis].scroll(*value * view.size, max, amount, precise, Instant::now()) / view.size;
        self.field.follow_caret = false;
        self.field.scroll != before || self.motion[axis].active()
    }

    pub(crate) fn update_scroll(&mut self, text: &mut TextService, chain: FontChainHandle, dt: f32, scale: f32) -> bool {
        if !self.motion.iter().any(ScrollMotion::active) { return false; }
        if !self.visible || self.field.follow_caret { self.stop_scrolling(); return false; }
        let Some(view) = self.field.view else { self.stop_scrolling(); return false; };
        let Some(block) = self.field.prepare_view(text, chain, false) else { self.stop_scrolling(); return false; };
        if self.field.follow_caret { self.stop_scrolling(); return false; }
        let max = Field::scroll_extent(text.measure(block), view);
        let now = Instant::now();
        self.field.scroll.x = self.motion[0].advance(self.field.scroll.x * view.size, max.x, dt, scale, now) / view.size;
        self.field.scroll.y = self.motion[1].advance(self.field.scroll.y * view.size, max.y, dt, scale, now) / view.size;
        self.motion.iter().any(ScrollMotion::active)
    }

    pub fn drag_scroll(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2, dt: f32) -> bool {
        let Some(view) = self.field.view else { return false; };
        let inner = view.inner();
        let speed = |p: f32, start: f32, extent: f32| {
            let distance = if p < start { p - start } else { (p - start - extent).max(0.) };
            (distance * 12.).clamp(-1200. * view.size / 16., 1200. * view.size / 16.) * dt.min(0.05)
        };
        let changed = self.field.wheel(text, chain, speed(point.x, inner.x, inner.width), true)
            | self.field.wheel(text, chain, speed(point.y, inner.y, inner.height), false);
        if changed {
            self.field.mouse_drag(text, chain, point);
        }
        changed
    }

    pub fn height(&mut self, renderer: &mut Renderer, width: f32, size: f32) -> f32 {
        let inner = FieldView { rect: Rect::new(0., 0., width, 56.), size, secret: false }.inner();
        let height = self.field.block(&mut renderer.text, renderer.faces.prose[0], inner.width, size, false)
            .map_or(0., |b| renderer.text.measure(b).height_em() * size);
        (height + size * 1.5).clamp(size * 3.5, size * 10.)
    }

    pub fn ime_rect(&self, text: &TextService) -> Option<Rect> {
        if !self.visible { return None; }
        self.field.ime_rect(text)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        renderer: &mut Renderer,
        layer: &mut Layer,
        rect: Rect,
        size: f32,
        focused: bool,
        secret: bool,
        placeholder: &str,
        framed: bool,
    ) {
        let edge = if focused { size / 8. } else { size / 16. };
        let radius = size / 4.;
        if framed {
            layer.rounded_rect(rect, radius, color(if focused { 0x67d4ff } else { 0x526170 }));
            layer.rounded_rect(
                Rect::new(rect.x + edge, rect.y + edge, rect.width - 2. * edge, rect.height - 2. * edge),
                (radius - edge).max(0.),
                color(if self.field.single_line { 0x36343b } else { 0x0e141b }),
            );
        }
        let view = FieldView { rect, size, secret };
        self.field.set_view(view);
        self.visible = true;
        self.mounted = true;
        let inner = view.inner();
        if self.field.text.is_empty() && !self.field.has_preedit() {
            let h = size * 1.3;
            let placeholder_rect = if self.field.single_line || self.field.center_one_line {
                Rect::new(inner.x, inner.y + (inner.height - h) / 2., inner.width, h)
            } else {
                inner
            };
            renderer.label(layer, placeholder, placeholder_rect, size, color(0xb7c2ce), false);
        }
        if let Some(block) = self.field.prepare_view(&mut renderer.text, renderer.faces.prose[0], true) {
            let layout = renderer.text.measure(block);
            let caret = layout.caret_rect(self.field.placed(layout, secret));
            let origin = self.field.origin(layout, view);
            if focused {
                for span in layout.selection(self.field.selection_display_range(secret)) {
                    layer.clipped_rect(
                        Rect::new(origin.x + span.x_em * size, origin.y + span.y_em * size,
                            span.width_em * size, span.height_em * size),
                        color(0x245773),
                        inner,
                    );
                }
            }
            if let Some(comp) = self.field.composition_display_range(secret) {
                for span in layout.selection(comp) {
                    layer.clipped_rect(
                        Rect::new(origin.x + span.x_em * size,
                            origin.y + (span.y_em + span.height_em) * size - 2.,
                            span.width_em * size, 1.),
                        color(0x67d4ff),
                        inner,
                    );
                }
            }
            layer.draws.push(Draw {
                block,
                at: origin,
                size,
                color: color(0xe5eaf0),
                clip: Some(inner),
                ..Default::default()
            });
            if focused && !self.field.preedit_hides_caret() {
                layer.clipped_rect(
                    Rect::new(origin.x + caret.x_em * size, origin.y + caret.y_em * size,
                        1.5, caret.height_em * size),
                    color(0x67d4ff),
                    inner,
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/editor.rs"]
mod tests;
