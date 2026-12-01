use super::Transcript;
use crate::{
    app::ui::{
        Event,
        kit::{Cursor, PointerPress, UiInteract},
        message_row::ItemId,
    },
    render::{Layer, color, contains, intersect},
};
use sanscale::{Color, Rect};
use std::time::Instant;
use tau_net::EventRole;

const BASE_SCALE: f32 = 0.08;

fn rgba(hex: u32, alpha: f32) -> Color {
    let mut c = color(hex);
    c.0[3] = alpha;
    c
}

pub(super) fn strip_width(viewport_width: f32, scale: f32, mobile: bool) -> f32 {
    if mobile || viewport_width < 520. * scale {
        32. * scale
    } else {
        76. * scale
    }
}

pub(super) struct Geometry {
    pub track: Rect,
    pub slider: Rect,
    pub scale_y: f32,
    pub map_scroll: f32,
    pub content_h: f32,
    pub slim: bool,
}

impl Geometry {
    pub fn compute(viewport: Rect, scroll_value: f32, scroll_max: f32, scale: f32, mobile: bool) -> Option<Self> {
        if scroll_max <= 0. || viewport.height <= 0. || viewport.width <= 0. {
            return None;
        }
        let slim = mobile || viewport.width < 520. * scale;
        let width = strip_width(viewport.width, scale, mobile);
        let track = Rect::new(viewport.x + viewport.width - width, viewport.y, width, viewport.height);
        let total_h = viewport.height + scroll_max;
        let scale_y = BASE_SCALE;
        let content_h = total_h * scale_y;
        let slider_h = (viewport.height * scale_y).clamp(24. * scale, track.height);
        let ratio = (scroll_value / scroll_max).clamp(0., 1.);
        let (slider_y, map_scroll) = if content_h <= track.height {
            let max_slider_travel = (content_h - slider_h).max(0.);
            (track.y + ratio * max_slider_travel, 0.)
        } else {
            (
                track.y + ratio * (track.height - slider_h),
                ratio * (content_h - track.height),
            )
        };
        let slider = Rect::new(track.x, slider_y, track.width, slider_h);
        Some(Self { track, slider, scale_y, map_scroll, content_h, slim })
    }

    pub fn scroll_for_drag(&self, point_y: f32, grab: f32, scroll_max: f32) -> f32 {
        let travel = if self.content_h <= self.track.height {
            (self.content_h - self.slider.height).max(1.)
        } else {
            (self.track.height - self.slider.height).max(1.)
        };
        let ratio = ((point_y - self.track.y - grab * self.slider.height) / travel).clamp(0., 1.);
        ratio * scroll_max
    }

    pub fn scroll_for_jump(&self, point_y: f32, viewport_height: f32, scroll_max: f32) -> f32 {
        if self.content_h <= self.track.height {
            let doc_y = (point_y - self.track.y) / self.scale_y;
            (doc_y - viewport_height * 0.5).clamp(0., scroll_max)
        } else {
            self.scroll_for_drag(point_y, 0.5, scroll_max)
        }
    }
}

pub(super) fn paint(
    transcript: &Transcript,
    layer: &mut Layer,
    viewport: Rect,
    scale: f32,
    mobile: bool,
    interact: &UiInteract,
) {
    let Some(g) = Geometry::compute(viewport, transcript.scroll.value, transcript.scroll.max, scale, mobile) else {
        return;
    };
    let key = Transcript::minimap_key();
    let dragging = interact.pressed.is_some_and(|p| p.key == key);
    let hovered = interact.hovered.is_some_and(|(k, _)| k == key);

    layer.above();
    layer.clipped_rect(g.track, rgba(0x0b1118, 0.72), viewport);
    layer.clipped_rect(
        Rect::new(g.track.x, g.track.y, scale.max(1.), g.track.height),
        rgba(0x283544, 0.7),
        viewport,
    );

    let pad = (if g.slim { 4. } else { 7. }) * scale;
    let inner_w = (g.track.width - 2. * pad).max(4. * scale);
    let clip = intersect(viewport, g.track);

    for (index, p) in transcript.placed.iter().enumerate() {
        let by = g.track.y + p.top * g.scale_y - g.map_scroll;
        let raw_h = p.height * g.scale_y;
        let gap = if raw_h >= 4. * scale { scale } else { 0. };
        let bh = (raw_h - gap).max(2. * scale);
        if by + bh < clip.y || by > clip.y + clip.height {
            continue;
        }
        let radius = (1.5 * scale).min(bh * 0.5);
        let is_detail = matches!(p.item, ItemId::Details { .. } | ItemId::Tool(_));
        if p.sender == EventRole::User {
            let w = inner_w * 0.72;
            let bx = g.track.x + pad + (inner_w - w);
            layer.clipped_rounded_rect(Rect::new(bx, by, w, bh), radius, rgba(0x38bdf8, 0.45), clip);
            let bar = (2. * scale).min(w);
            layer.clipped_rect(Rect::new(bx + w - bar, by, bar, bh), rgba(0x67d4ff, 0.85), clip);
        } else if is_detail {
            let inset = if g.slim { 2. } else { 4. } * scale;
            let w = (inner_w * 0.48).max(4. * scale);
            layer.clipped_rounded_rect(
                Rect::new(g.track.x + pad + inset, by, w, bh),
                radius,
                rgba(0x64748b, 0.30),
                clip,
            );
        } else if p.error {
            let w = inner_w * 0.80;
            layer.clipped_rounded_rect(Rect::new(g.track.x + pad, by, w, bh), radius, rgba(0xff7b72, 0.55), clip);
        } else if p.sender == EventRole::System {
            let w = inner_w * 0.65;
            layer.clipped_rounded_rect(Rect::new(g.track.x + pad, by, w, bh), radius, rgba(0xa5b4fc, 0.42), clip);
        } else {
            let w = inner_w * 0.82;
            let bx = g.track.x + pad;
            if !g.slim && bh >= 9. * scale {
                layer.clipped_rounded_rect(Rect::new(bx, by, w, bh), radius, rgba(0x94a3b8, 0.14), clip);
                let stripe_step = 3. * scale;
                let stripe_h = (1.5 * scale).max(1.);
                let mut sy = by + 2. * scale;
                let mut line = 0u64;
                while sy + stripe_h <= by + bh - 1.5 * scale {
                    let mix = p
                        .stamp
                        .wrapping_add(index as u64)
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(line.wrapping_mul(1442695040888963407));
                    let frac = 0.45 + ((mix >> 56) as f32 / 255.) * 0.48;
                    layer.clipped_rect(
                        Rect::new(bx + 2. * scale, sy, ((w - 4. * scale) * frac).max(2. * scale), stripe_h),
                        rgba(0x94a3b8, 0.28),
                        clip,
                    );
                    sy += stripe_step;
                    line += 1;
                }
            } else {
                layer.clipped_rounded_rect(Rect::new(bx, by, w, bh), radius, rgba(0x94a3b8, 0.32), clip);
            }
        }
    }

    let slider_fill = if dragging {
        rgba(0x67d4ff, 0.24)
    } else if hovered {
        rgba(0x94a3b8, 0.22)
    } else {
        rgba(0x94a3b8, 0.14)
    };
    let edge_color = if dragging {
        rgba(0x67d4ff, 0.90)
    } else if hovered {
        rgba(0x67d4ff, 0.65)
    } else {
        rgba(0x94a3b8, 0.42)
    };
    layer.clipped_rect(g.slider, slider_fill, clip);
    layer.clipped_rect(
        Rect::new(g.slider.x, g.slider.y, (2. * scale).max(1.), g.slider.height),
        edge_color,
        clip,
    );
    let hairline = scale.max(1.);
    layer.clipped_rect(Rect::new(g.slider.x, g.slider.y, g.slider.width, hairline), rgba(0x94a3b8, 0.25), clip);
    layer.clipped_rect(
        Rect::new(g.slider.x, g.slider.y + g.slider.height - hairline, g.slider.width, hairline),
        rgba(0x94a3b8, 0.25),
        clip,
    );
}

pub(super) fn route(
    transcript: &mut Transcript,
    viewport: Rect,
    scale: f32,
    mobile: bool,
    event: &Event<'_>,
    interact: &mut UiInteract,
) -> (bool, bool) {
    let key = Transcript::minimap_key();
    let Some(g) = Geometry::compute(viewport, transcript.scroll.value, transcript.scroll.max, scale, mobile) else {
        if let Event::Up { pointer, .. } = *event
            && interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer)
        {
            interact.pressed = None;
            transcript.minimap_drag = None;
        }
        return (false, false);
    };

    match *event {
        Event::Hover(Some(point)) if contains(g.track, point) => {
            interact.hovered = Some((key, Cursor::Default));
            (true, false)
        }
        Event::Down { pointer, point, touch } if contains(g.track, point) => {
            transcript.scroll.stop();
            transcript.autoscroll = None;
            transcript.history_attempt = None;
            let grab = if contains(g.slider, point) {
                ((point.y - g.slider.y) / g.slider.height).clamp(0., 1.)
            } else {
                let target = g.scroll_for_jump(point.y, viewport.height, transcript.scroll.max);
                transcript.scroll.set(target);
                0.5
            };
            transcript.minimap_drag = Some(grab);
            let mut p = PointerPress::new(key, pointer, point, touch, true, Instant::now());
            p.dragged = true;
            interact.pressed = Some(p);
            interact.dirty = true;
            (true, true)
        }
        Event::Move { pointer, point }
            if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) =>
        {
            if let Some(grab) = transcript.minimap_drag {
                let target = g.scroll_for_drag(point.y, grab, transcript.scroll.max);
                transcript.scroll.set(target);
                if let Some(p) = interact.pressed.as_mut() {
                    p.point = point;
                }
                interact.dirty = true;
            }
            (true, true)
        }
        Event::Up { pointer, .. }
            if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) =>
        {
            interact.pressed = None;
            transcript.minimap_drag = None;
            interact.dirty = true;
            (true, true)
        }
        _ => (false, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_transcript_uses_direct_scale_and_jumps_to_clicked_document_position() {
        let viewport = Rect::new(0., 0., 1000., 800.);
        // Total height = 2400px -> content_h = 192px <= 800px track.
        let g = Geometry::compute(viewport, 0., 1600., 1., false).unwrap();
        assert!(!g.slim);
        assert_eq!(g.track.width, 76.);
        assert_eq!(g.map_scroll, 0.);
        assert!((g.slider.height - 64.).abs() < 0.01);
        assert_eq!(g.slider.y, 0.);
        // Clicking at y = 96px -> doc_y = 1200px -> centered viewport at 1200 - 400 = 800px.
        let jumped = g.scroll_for_jump(96., viewport.height, 1600.);
        assert!((jumped - 800.).abs() < 0.01);
    }

    #[test]
    fn long_transcript_slides_minimap_with_exact_slider_alignment() {
        let viewport = Rect::new(0., 50., 1000., 800.);
        let scroll_max = 20_000.;
        for ratio in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
            let scroll = ratio * scroll_max;
            let g = Geometry::compute(viewport, scroll, scroll_max, 1., false).unwrap();
            let doc_top_screen_y = g.track.y + scroll * g.scale_y - g.map_scroll;
            assert!(
                (doc_top_screen_y - g.slider.y).abs() < 0.05,
                "ratio {ratio}: doc_top={doc_top_screen_y}, slider_y={}",
                g.slider.y
            );
        }
        let mid = Geometry::compute(viewport, 10_000., scroll_max, 1., false).unwrap();
        let dragged = mid.scroll_for_drag(mid.track.y + mid.track.height, 1., scroll_max);
        assert!((dragged - scroll_max).abs() < 0.01);
        let top = mid.scroll_for_drag(mid.track.y, 0., scroll_max);
        assert!(top.abs() < 0.01);
    }

    #[test]
    fn mobile_and_narrow_viewports_use_slim_strip() {
        let mobile_vp = Rect::new(0., 0., 390., 700.);
        let g = Geometry::compute(mobile_vp, 100., 2000., 1., true).unwrap();
        assert!(g.slim);
        assert_eq!(g.track.width, 32.);
        let narrow_desktop = Rect::new(0., 0., 480., 700.);
        let g2 = Geometry::compute(narrow_desktop, 100., 2000., 1., false).unwrap();
        assert!(g2.slim);
        assert_eq!(g2.track.width, 32.);
    }
}
