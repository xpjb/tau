use super::{Transcript, row_corners, transcript_columns};
use super::super::message_row::row_attachment;
use crate::{
    app::{
        App,
        ui::{
            Event,
            kit::{Cursor, PointerPress, UiInteract},
        },
    },
    controller::Controller,
    render::{Layer, color, contains, intersect},
};
use sanscale::{Color, Rect};
use std::{path::PathBuf, time::Instant};
use tau_net::EventRole;

const STRIP_WIDTH_DP: f32 = 58.;
const MAX_SLICE_H: u32 = 1024;
const JUMP_TAU_SECS: f32 = 0.035;

pub(super) fn strip_width(viewport_width: f32, scale: f32) -> f32 {
    (STRIP_WIDTH_DP * scale).min(viewport_width * 0.15).max(32. * scale)
}

fn rgba(hex: u32, alpha: f32) -> Color {
    let mut c = color(hex);
    c.0[3] = alpha;
    c
}

#[derive(Clone, Copy)]
pub(super) enum Drag {
    Slider { grab: f32 },
    Offset { start_y: f32, start_scroll: f32, moved: bool },
}

pub(super) struct Jump { key: Option<String>, frac: f32, fallback: f32 }

#[derive(Default)]
pub(super) struct State {
    pub drag: Option<Drag>,
    pub jump: Option<Jump>,
}

impl State {
    pub fn active(&self) -> bool { self.drag.is_some() || self.jump.is_some() }
    pub fn cancel(&mut self) { self.drag = None; self.jump = None; }
}

pub(super) struct Geometry {
    pub track: Rect,
    pub slider: Rect,
    pub scale_y: f32,
    pub map_scroll: f32,
    pub content_h: f32,
}

impl Geometry {
    pub fn compute(viewport: Rect, scroll_value: f32, scroll_max: f32, scale: f32) -> Option<Self> {
        if scroll_max <= 0. || viewport.height <= 0. || viewport.width <= 0. { return None; }
        let width = strip_width(viewport.width, scale);
        let (_, col_w) = transcript_columns(viewport, scale);
        let scale_y = (width / col_w.max(1.)).clamp(0.06, 0.18);
        let track = Rect::new(viewport.x + viewport.width - width, viewport.y, width, viewport.height);
        let content_h = (viewport.height + scroll_max) * scale_y;
        let slider_h = (viewport.height * scale_y).clamp(24. * scale, track.height);
        let ratio = (scroll_value / scroll_max).clamp(0., 1.);
        let (slider_y, map_scroll) = if content_h <= track.height {
            (track.y + ratio * (content_h - slider_h).max(0.), 0.)
        } else {
            (track.y + ratio * (track.height - slider_h), ratio * (content_h - track.height))
        };
        Some(Self { track, slider: Rect::new(track.x, slider_y, track.width, slider_h), scale_y, map_scroll, content_h })
    }

    pub fn drag_travel(&self) -> f32 { (self.content_h.min(self.track.height) - self.slider.height).max(1.) }

    pub fn scroll_for_drag(&self, point_y: f32, grab: f32, scroll_max: f32) -> f32 {
        ((point_y - self.track.y - grab * self.slider.height) / self.drag_travel()).clamp(0., 1.) * scroll_max
    }

    pub fn doc_y_at(&self, point_y: f32) -> f32 { ((point_y - self.track.y + self.map_scroll) / self.scale_y).max(0.) }

    pub fn scroll_for_jump(&self, point_y: f32, viewport_height: f32, scroll_max: f32) -> f32 {
        (self.doc_y_at(point_y) - viewport_height * 0.5).clamp(0., scroll_max)
    }
}

pub(super) fn update(transcript: &mut Transcript, viewport: Rect, scale: f32, dt: f32) -> bool {
    let Some(jump) = &transcript.minimap.jump else { return false; };
    let target = jump.key.as_deref()
        .and_then(|key| transcript.placed.iter().find(|p| p.key == key))
        .map(|p| p.top + jump.frac * p.height - viewport.height * 0.5)
        .unwrap_or(jump.fallback)
        .clamp(0., transcript.scroll.max);
    let diff = target - transcript.scroll.value;
    if diff.abs() <= 0.75 * scale {
        transcript.scroll.set(target);
        transcript.minimap.jump = None;
    } else {
        let alpha = 1. - (-dt.clamp(0.001, 0.05) / JUMP_TAU_SECS).exp();
        transcript.scroll.set(transcript.scroll.value + diff * alpha);
    }
    true
}

impl App {
    pub(super) fn paint_minimap(&mut self, session: &str, layer: &mut Layer, viewport: Rect) {
        let s = self.ui.scale;
        let Some(g) = Geometry::compute(viewport, self.transcript.scroll.value, self.transcript.scroll.max, s) else { return; };
        if !self.controller.chats.contains_key(session) { return; }
        let key = Transcript::minimap_key();
        let dragging = self.ui.interact.pressed.is_some_and(|p| p.key == key);
        let hovered = self.ui.interact.hovered.is_some_and(|(k, _)| k == key);
        let clip = intersect(viewport, g.track);
        if clip.width <= 0. || clip.height <= 0. { return; }

        let (_, col_w) = transcript_columns(viewport, s);
        let bubble_w = col_w * 0.9;
        let tex_w = (g.track.width * 1.5).round().clamp(96., 320.) as u32;
        let tex_scale = tex_w as f32 / col_w.max(1.);
        let scrolling = self.transcript.scroll.moving() || dragging || self.transcript.minimap.jump.is_some();
        let mut bake_budget: usize = if scrolling { 1 } else { 4 };
        let mut pending_bake = false;

        layer.above();
        for index in 0..self.transcript.placed.len() {
            let p_top = self.transcript.placed[index].top;
            let p_height = self.transcript.placed[index].height;
            let y0 = g.track.y + p_top * g.scale_y - g.map_scroll;
            let h = p_height * g.scale_y;
            if y0 + h <= clip.y || y0 >= clip.y + clip.height { continue; }

            let p_key = self.transcript.placed[index].key.clone();
            let p_stamp = self.transcript.placed[index].stamp;
            let p_exact = self.transcript.placed[index].exact;
            let p_sender = self.transcript.placed[index].sender;
            let p_error = self.transcript.placed[index].error;
            let attach_ready = self.controller.chats.get(session)
                .and_then(|chat| row_attachment(chat, &self.transcript.placed[index].item))
                .is_some_and(|(entry, _)| {
                    let key = Controller::download_key(session, entry);
                    self.controller.attachment_path(session, entry).is_file()
                        && self.controller.downloads.get(&key).is_none_or(|d| d.status.done && d.status.failure.is_none())
                }) as u8;

            let row_tex_h = ((p_height * tex_scale).ceil() as u32).max(2);
            let tiles = row_tex_h.div_ceil(MAX_SLICE_H);
            let tile_key = |t: u32| PathBuf::from(format!("tau-mini/{session}/{p_key}/{p_stamp}/{attach_ready}/{}/{}/{tex_w}/{t}", col_w.to_bits(), s.to_bits()));

            let all_cached = p_exact && (0..tiles).all(|t| self.services.renderer.touch_minimap(&tile_key(t)));
            if all_cached {
                for t in 0..tiles {
                    let tile_tex_h = (row_tex_h - t * MAX_SLICE_H).min(MAX_SLICE_H);
                    let slice_top = (t * MAX_SLICE_H) as f32 / tex_scale;
                    let slice_h = (p_height - slice_top).min(tile_tex_h as f32 / tex_scale).max(0.);
                    let rect = Rect::new(g.track.x, y0 + slice_top * g.scale_y, g.track.width, (slice_h * g.scale_y).max(1.));
                    layer.images.push((tile_key(t), rect, intersect(rect, clip)));
                }
                continue;
            }

            if bake_budget > 0 {
                if !p_exact {
                    self.measure_row(index, bubble_w, session);
                    if (self.transcript.placed[index].height - p_height).abs() > 0.5 {
                        self.ui.dirty = true;
                    }
                }
                let exact_h = self.transcript.placed[index].height;
                let row_tex_h = ((exact_h * tex_scale).ceil() as u32).max(2);
                let tiles = row_tex_h.div_ceil(MAX_SLICE_H);
                let item = self.transcript.placed[index].item.clone();
                let corners = row_corners(&self.transcript.placed, index, s);
                let bx = if p_sender == EventRole::User { col_w - bubble_w } else { 0. };
                for t in 0..tiles {
                    let tile_tex_h = (row_tex_h - t * MAX_SLICE_H).min(MAX_SLICE_H);
                    let slice_top = (t * MAX_SLICE_H) as f32 / tex_scale;
                    let slice_h = (exact_h - slice_top).min(tile_tex_h as f32 / tex_scale).max(1.);
                    let mut tile_layer = Layer::default();
                    self.paint_placed(
                        &item, &p_key, session,
                        Rect::new(bx, -slice_top, bubble_w, exact_h),
                        corners, Rect::new(0., 0., col_w, slice_h),
                        0., true, &mut tile_layer, None,
                    );
                    let k = tile_key(t);
                    self.services.renderer.render_to_minimap(k.clone(), col_w, slice_h, tex_w, tile_tex_h, &tile_layer);
                    let rect = Rect::new(g.track.x, y0 + slice_top * g.scale_y, g.track.width, (slice_h * g.scale_y).max(1.));
                    layer.images.push((k, rect, intersect(rect, clip)));
                }
                bake_budget -= 1;
            } else {
                let bx = g.track.x + if p_sender == EventRole::User { g.track.width * 0.1 } else { 0. };
                let fill = if p_sender == EventRole::User { rgba(0x164e63, 0.75) }
                    else if p_error { rgba(0x3b1c22, 0.8) }
                    else { rgba(0x18212b, 0.75) };
                layer.clipped_rounded_rect(Rect::new(bx, y0, g.track.width * 0.9, h.max(2.)), 2. * s, fill, clip);
                pending_bake = true;
            }
        }
        if pending_bake { self.ui.dirty = true; }

        layer.above();
        let slider_fill = if dragging { rgba(0x67d4ff, 0.24) } else if hovered { rgba(0x94a3b8, 0.22) } else { rgba(0x94a3b8, 0.13) };
        let edge_color = if dragging { rgba(0x67d4ff, 0.92) } else if hovered { rgba(0x67d4ff, 0.68) } else { rgba(0x94a3b8, 0.42) };
        layer.clipped_rect(g.slider, slider_fill, clip);
        layer.clipped_rect(Rect::new(g.slider.x, g.slider.y, (2. * s).max(1.), g.slider.height), edge_color, clip);
        let hairline = s.max(1.);
        layer.clipped_rect(Rect::new(g.slider.x, g.slider.y, g.slider.width, hairline), rgba(0x94a3b8, 0.28), clip);
        layer.clipped_rect(Rect::new(g.slider.x, g.slider.y + g.slider.height - hairline, g.slider.width, hairline), rgba(0x94a3b8, 0.28), clip);
    }
}

pub(super) fn route(
    transcript: &mut Transcript,
    viewport: Rect,
    scale: f32,
    event: &Event<'_>,
    interact: &mut UiInteract,
) -> (bool, bool) {
    let key = Transcript::minimap_key();
    let Some(g) = Geometry::compute(viewport, transcript.scroll.value, transcript.scroll.max, scale) else {
        if let Event::Up { pointer, .. } = *event && interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) {
            interact.pressed = None;
            transcript.minimap.drag = None;
        }
        return (false, false);
    };

    match *event {
        Event::Hover(Some(point)) if contains(g.track, point) => { interact.hovered = Some((key, Cursor::Default)); (true, false) }
        Event::Down { pointer, point, touch } if contains(g.track, point) => {
            transcript.scroll.stop();
            transcript.autoscroll = None;
            transcript.history_attempt = None;
            let (drag, jumped) = if contains(g.slider, point) {
                transcript.minimap.jump = None;
                (Drag::Slider { grab: ((point.y - g.slider.y) / g.slider.height).clamp(0., 1.) }, true)
            } else {
                let doc_y = g.doc_y_at(point.y);
                let fallback = g.scroll_for_jump(point.y, viewport.height, transcript.scroll.max);
                let anchor = transcript.placed.iter().find(|p| p.top + p.height >= doc_y).or_else(|| transcript.placed.last());
                transcript.minimap.jump = Some(Jump {
                    key: anchor.map(|p| p.key.clone()),
                    frac: anchor.map_or(0., |p| ((doc_y - p.top) / p.height.max(1.)).clamp(0., 1.)),
                    fallback,
                });
                (Drag::Offset { start_y: point.y, start_scroll: fallback, moved: false }, false)
            };
            transcript.minimap.drag = Some(drag);
            let mut p = PointerPress::new(key, pointer, point, touch, true, Instant::now());
            p.dragged = true;
            interact.pressed = Some(p);
            interact.dirty = true;
            (true, jumped)
        }
        Event::Move { pointer, point } if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) => {
            let mut scrolled = false;
            if let Some(drag) = transcript.minimap.drag.as_mut() {
                match drag {
                    Drag::Slider { grab } => {
                        transcript.scroll.set(g.scroll_for_drag(point.y, *grab, transcript.scroll.max));
                        scrolled = true;
                    }
                    Drag::Offset { start_y, start_scroll, moved } => {
                        if *moved || (point.y - *start_y).abs() > 4. * scale {
                            *moved = true;
                            transcript.minimap.jump = None;
                            transcript.scroll.set((*start_scroll + ((point.y - *start_y) / g.drag_travel()) * transcript.scroll.max).clamp(0., transcript.scroll.max));
                            scrolled = true;
                        }
                    }
                }
                if let Some(p) = interact.pressed.as_mut() { p.point = point; }
                interact.dirty = true;
            }
            (true, scrolled)
        }
        Event::Up { pointer, .. } if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) => {
            interact.pressed = None;
            let dragged = matches!(transcript.minimap.drag.take(), Some(Drag::Slider { .. } | Drag::Offset { moved: true, .. }));
            interact.dirty = true;
            (true, dragged)
        }
        _ => (false, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{ItemId, Placed};

    #[test]
    fn short_transcript_uses_direct_scale_and_jumps_to_clicked_document_position() {
        let viewport = Rect::new(0., 0., 1000., 800.);
        let g = Geometry::compute(viewport, 0., 1600., 1.).unwrap();
        assert_eq!(g.track.width, 58.);
        assert_eq!(g.map_scroll, 0.);
        assert!((g.slider.height - viewport.height * g.scale_y).abs() < 0.01);
        assert_eq!(g.slider.y, 0.);
        let expected = (120. / g.scale_y - viewport.height * 0.5).clamp(0., 1600.);
        assert!((g.scroll_for_jump(120., viewport.height, 1600.) - expected).abs() < 0.01);
    }

    #[test]
    fn long_transcript_slides_minimap_with_exact_slider_alignment() {
        let viewport = Rect::new(0., 50., 1000., 800.);
        let scroll_max = 20_000.;
        for ratio in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
            let scroll = ratio * scroll_max;
            let g = Geometry::compute(viewport, scroll, scroll_max, 1.).unwrap();
            let doc_top_screen_y = g.track.y + scroll * g.scale_y - g.map_scroll;
            assert!((doc_top_screen_y - g.slider.y).abs() < 0.05);
            let dragged = g.scroll_for_drag(g.slider.y + 0.3 * g.slider.height, 0.3, scroll_max);
            assert!((dragged - scroll).abs() < 0.5);
        }
        let at_bottom = Geometry::compute(viewport, scroll_max, scroll_max, 1.).unwrap();
        let expected = ((40. + at_bottom.map_scroll) / at_bottom.scale_y - viewport.height * 0.5).clamp(0., scroll_max);
        let jumped = at_bottom.scroll_for_jump(viewport.y + 40., viewport.height, scroll_max);
        assert!((jumped - expected).abs() < 1.0, "got {jumped}, expected {expected}");
    }

    #[test]
    fn one_pole_jump_filter_converges_onto_repositioned_row_anchor() {
        let viewport = Rect::new(0., 0., 1000., 800.);
        let mut t = Transcript::new();
        t.scroll.max = 20_000.;
        t.scroll.value = 18_000.;
        t.placed.push(Placed {
            key: "target".into(), item: ItemId::Details { key: "target".into(), first: "1".into() },
            stamp: 1, exact: true, top: 10_000., height: 400., sender: EventRole::Assistant,
            error: false, text_keys: vec![], overflow: 0.,
        });
        t.minimap.jump = Some(Jump { key: Some("target".into()), frac: 0.75, fallback: 9_900. });
        assert!(update(&mut t, viewport, 1., 0.016));
        assert!(t.scroll.value < 18_000. && t.scroll.value > 9_900.);
        t.placed[0].top = 11_000.;
        for _ in 0..40 { if !update(&mut t, viewport, 1., 0.016) { break; } }
        assert!(t.minimap.jump.is_none());
        assert!((t.scroll.value - 10_900.).abs() < 1.0, "got {}", t.scroll.value);
    }
}
