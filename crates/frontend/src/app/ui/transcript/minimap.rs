use super::{Transcript, transcript_columns};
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
use sanscale::{Color, Rect, Vec2};
use std::{path::PathBuf, time::Instant};
use tau_net::EventRole;

const MOBILE_STRIP_WIDTH_DP: f32 = 64.;
const DESKTOP_STRIP_WIDTH_DP: f32 = 88.;
const MAX_SLICE_H: u32 = 1024;
const JUMP_TAU_SECS: f32 = 0.035;

pub(super) fn strip_width(viewport_width: f32, scale: f32) -> f32 {
    let dp = if viewport_width / scale < 760. { MOBILE_STRIP_WIDTH_DP } else { DESKTOP_STRIP_WIDTH_DP };
    (dp * scale).min(viewport_width * 0.22).max(32. * scale)
}

fn rgba(hex: u32, alpha: f32) -> Color {
    let mut c = color(hex);
    c.0[3] = alpha;
    c
}

pub(super) enum Drag {
    Slider { grab: f32, start: Vec2, moved: bool, pending: Option<Jump> },
    Offset { start: Vec2, moved: bool, pending: Option<Jump> },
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
    let target_measured = transcript.placed.iter()
        .filter(|p| p.top + p.height >= target - viewport.height && p.top <= target + viewport.height)
        .all(|p| p.exact);
    if diff.abs() <= 0.75 * scale {
        transcript.scroll.set(target);
        if target_measured {
            transcript.minimap.jump = None;
        }
    } else {
        let alpha = 1. - (-dt.clamp(0.001, 0.05) / JUMP_TAU_SECS).exp();
        transcript.scroll.set(transcript.scroll.value + diff * alpha);
    }
    transcript.minimap.jump.is_some()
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
        let tex_w = (g.track.width * 1.5).round().clamp(96., 320.) as u32;
        let tex_scale = tex_w as f32 / col_w.max(1.);
        let scrolling = self.transcript.scroll.moving() || dragging || self.transcript.minimap.jump.is_some();
        let mut bake_budget: usize = if scrolling { 1 } else { 4 };
        let mut pending_bake = false;

        layer.above();
        layer.clipped_rect(g.track, color(0x0b1016), clip);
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
            let image_path = self.controller.chats.get(session)
                .and_then(|chat| row_attachment(chat, &self.transcript.placed[index].item))
                .filter(|(_, file)| file.kind == tau_net::AttachmentKind::Image)
                .and_then(|(entry, _)| {
                    let key = Controller::download_key(session, entry);
                    let done = self.controller.downloads.get(&key).is_none_or(|d| d.status.done && d.status.failure.is_none());
                    done.then(|| self.controller.attachment_path(session, entry))
                })
                .filter(|path| self.services.renderer.has_image(path) || path.is_file());
            let attach_ready = image_path.is_some() as u8;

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

            let image_pending = image_path.as_ref().is_some_and(|path| !self.services.renderer.image_settled(path));
            if image_pending && !scrolling && let Some(path) = &image_path {
                let _ = self.services.renderer.image_size(path);
            }
            if bake_budget > 0 && !image_pending {
                if !p_exact {
                    self.measure_row(index, col_w, session);
                    if (self.transcript.placed[index].height - p_height).abs() > 0.5 {
                        self.ui.dirty = true;
                    }
                }
                let exact_h = self.transcript.placed[index].height;
                let row_tex_h = ((exact_h * tex_scale).ceil() as u32).max(2);
                let tiles = row_tex_h.div_ceil(MAX_SLICE_H);
                let item = self.transcript.placed[index].item.clone();
                for t in 0..tiles {
                    let tile_tex_h = (row_tex_h - t * MAX_SLICE_H).min(MAX_SLICE_H);
                    let slice_top = (t * MAX_SLICE_H) as f32 / tex_scale;
                    let slice_h = (exact_h - slice_top).min(tile_tex_h as f32 / tex_scale).max(1.);
                    let mut tile_layer = Layer::default();
                    self.paint_placed(
                        &item, &p_key, session,
                        Rect::new(0., -slice_top, col_w, exact_h),
                        Rect::new(0., 0., col_w, slice_h),
                        0., true, &mut tile_layer, None,
                    );
                    let k = tile_key(t);
                    self.services.renderer.render_to_minimap(k.clone(), col_w, slice_h, tex_w, tile_tex_h, &tile_layer);
                    let rect = Rect::new(g.track.x, y0 + slice_top * g.scale_y, g.track.width, (slice_h * g.scale_y).max(1.));
                    layer.images.push((k, rect, intersect(rect, clip)));
                }
                bake_budget -= 1;
            } else {
                let fill = if p_error { rgba(0x2b1820, 0.9) }
                    else if p_sender == EventRole::User { rgba(0x1b2b3f, 0.9) }
                    else { rgba(0x131b24, 0.85) };
                layer.clipped_rect(Rect::new(g.track.x, y0, g.track.width, h.max(2.)), fill, clip);
                pending_bake |= !image_pending;
            }
        }
        if pending_bake { self.ui.dirty = true; }

        layer.above();
        layer.clipped_rect(Rect::new(g.track.x, clip.y, s.max(1.), clip.height), color(0x24303d), clip);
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
            if !touch {
                transcript.scroll.stop();
                transcript.autoscroll = None;
                transcript.history_attempt = None;
            }
            let doc_y = g.doc_y_at(point.y);
            let fallback = g.scroll_for_jump(point.y, viewport.height, transcript.scroll.max);
            let anchor = transcript.placed.iter().find(|p| p.top + p.height >= doc_y).or_else(|| transcript.placed.last());
            let jump = Jump {
                key: anchor.map(|p| p.key.clone()),
                frac: anchor.map_or(0., |p| ((doc_y - p.top) / p.height.max(1.)).clamp(0., 1.)),
                fallback,
            };
            let drag = if contains(g.slider, point) {
                if !touch { transcript.minimap.jump = None; }
                Drag::Slider { grab: ((point.y - g.slider.y) / g.slider.height).clamp(0., 1.), start: point, moved: false, pending: Some(jump) }
            } else {
                // Defer touch jumps until release/vertical drag so right-edge Android back swipes never move scroll.
                let pending = if touch { Some(jump) } else { transcript.minimap.jump = Some(jump); None };
                Drag::Offset { start: point, moved: false, pending }
            };
            transcript.minimap.drag = Some(drag);
            let mut p = PointerPress::new(key, pointer, point, touch, true, Instant::now());
            p.dragged = !touch;
            interact.pressed = Some(p);
            interact.dirty = true;
            (true, false)
        }
        Event::Move { pointer, point } if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) => {
            let touch = interact.pressed.is_some_and(|p| p.touch);
            let threshold = if touch { 8. * scale } else { 4. * scale };
            let mut scrolled = false;
            let mut cancelled = false;
            if let Some(drag) = transcript.minimap.drag.as_mut() {
                match drag {
                    Drag::Slider { grab, start, moved, pending } => {
                        let dx = (point.x - start.x).abs();
                        let dy = (point.y - start.y).abs();
                        if !*moved && touch && dx > 7. * scale && dx > dy {
                            cancelled = true;
                        } else if *moved || (dy > threshold && (!touch || dy >= dx)) {
                            if !*moved {
                                *moved = true;
                                *pending = None;
                                transcript.scroll.stop();
                                transcript.autoscroll = None;
                                transcript.history_attempt = None;
                                transcript.minimap.jump = None;
                            }
                            transcript.scroll.set(g.scroll_for_drag(point.y, *grab, transcript.scroll.max));
                            scrolled = true;
                        }
                    }
                    Drag::Offset { start, moved, pending } => {
                        let dx = (point.x - start.x).abs();
                        let dy = (point.y - start.y).abs();
                        if !*moved && touch && dx > 7. * scale && dx > dy {
                            cancelled = true;
                        } else if *moved || (dy > threshold && (!touch || dy >= dx)) {
                            if !*moved {
                                *moved = true;
                                *pending = None;
                                transcript.scroll.stop();
                                transcript.autoscroll = None;
                                transcript.history_attempt = None;
                                transcript.minimap.jump = None;
                            }
                            transcript.scroll.set(g.scroll_for_drag(point.y, 0.5, transcript.scroll.max));
                            scrolled = true;
                        }
                    }
                }
                if cancelled {
                    transcript.minimap.drag = None;
                    interact.pressed = None;
                    interact.dirty = true;
                    return (false, false);
                }
                if let Some(p) = interact.pressed.as_mut() {
                    p.point = point;
                    p.dragged |= scrolled;
                }
                interact.dirty = true;
            }
            (true, scrolled)
        }
        Event::Up { pointer, .. } if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) => {
            interact.pressed = None;
            let dragged = match transcript.minimap.drag.take() {
                Some(Drag::Slider { moved: true, .. } | Drag::Offset { moved: true, .. }) => true,
                Some(Drag::Slider { moved: false, pending: Some(jump), .. } | Drag::Offset { moved: false, pending: Some(jump), .. }) => {
                    transcript.scroll.stop();
                    transcript.autoscroll = None;
                    transcript.history_attempt = None;
                    transcript.minimap.jump = Some(jump);
                    false
                }
                _ => false,
            };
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
        assert_eq!(g.track.width, DESKTOP_STRIP_WIDTH_DP);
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

    #[test]
    fn touch_right_edge_back_swipe_does_not_jump_or_move_scroll_while_tap_still_jumps() {
        let viewport = Rect::new(0., 0., 360., 700.);
        let mut t = Transcript::new();
        t.scroll.max = 5_000.;
        t.scroll.value = 5_000.;
        let mut interact = UiInteract::default();
        let edge = Vec2::new(350., 420.);

        // Touch down + horizontal swipe left (Android back gesture) leaves scroll & jump untouched.
        assert_eq!(route(&mut t, viewport, 1., &Event::Down { pointer: 1, point: edge, touch: true }, &mut interact), (true, false));
        assert!(t.minimap.jump.is_none(), "touch down must not start jump before gesture commits");
        assert!(!update(&mut t, viewport, 1., 0.016));
        assert_eq!(t.scroll.value, 5_000.);
        assert_eq!(route(&mut t, viewport, 1., &Event::Move { pointer: 1, point: Vec2::new(330., 422.) }, &mut interact), (false, false));
        assert!(t.minimap.jump.is_none());
        assert!(t.minimap.drag.is_none());
        assert_eq!(t.scroll.value, 5_000.);

        // Clean touch tap (Down -> Up) commits the deferred jump.
        assert_eq!(route(&mut t, viewport, 1., &Event::Down { pointer: 2, point: edge, touch: true }, &mut interact), (true, false));
        assert!(t.minimap.jump.is_none());
        assert_eq!(route(&mut t, viewport, 1., &Event::Up { pointer: 2, point: edge }, &mut interact), (true, false));
        assert!(t.minimap.jump.is_some());
    }

    #[test]
    fn jump_waits_for_unmeasured_rows_in_target_viewport_and_lands_centered_in_slider() {
        let viewport = Rect::new(0., 0., 1000., 800.);
        let mut t = Transcript::new();
        t.scroll.max = 20_000.;
        t.scroll.value = 18_000.;
        t.placed.push(Placed {
            key: "above".into(), item: ItemId::Details { key: "above".into(), first: "1".into() },
            stamp: 1, exact: false, top: 9_600., height: 80., sender: EventRole::Assistant,
            error: false, text_keys: vec![], overflow: 0.,
        });
        t.placed.push(Placed {
            key: "target".into(), item: ItemId::Details { key: "target".into(), first: "2".into() },
            stamp: 1, exact: true, top: 10_000., height: 400., sender: EventRole::Assistant,
            error: false, text_keys: vec![], overflow: 0.,
        });
        t.minimap.jump = Some(Jump { key: Some("target".into()), frac: 0.5, fallback: 9_800. });
        for _ in 0..40 { update(&mut t, viewport, 1., 0.016); }
        // Must still hold jump while "above" in the target viewport is unmeasured.
        assert!(t.minimap.jump.is_some());
        assert!((t.scroll.value - 9_800.).abs() < 1.0);

        // Simulate paint_transcript measuring "above" (+420 px), pushing "target" down.
        t.placed[0].height = 500.;
        t.placed[0].exact = true;
        t.placed[1].top = 10_420.;
        for _ in 0..40 { if !update(&mut t, viewport, 1., 0.016) { break; } }
        assert!(t.minimap.jump.is_none());
        let expected_scroll = 10_420. + 200. - 400.;
        assert!((t.scroll.value - expected_scroll).abs() < 1.0, "got {}, expected {expected_scroll}", t.scroll.value);
        let g = Geometry::compute(viewport, t.scroll.value, t.scroll.max, 1.).unwrap();
        let target_center_y = g.track.y + (10_420. + 200.) * g.scale_y - g.map_scroll;
        let slider_center_y = g.slider.y + g.slider.height * 0.5;
        assert!((target_center_y - slider_center_y).abs() < 1.0, "target_y={target_center_y}, slider_center={slider_center_y}");
    }
}
