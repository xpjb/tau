use super::{Placed, Transcript};
use crate::{
    app::{
        attachments,
        ui::{
            Event,
            kit::{Cursor, PointerPress, UiInteract},
            message_row::ItemId,
        },
    },
    controller::{Chat, Controller},
    render::{Layer, MinimapThumb, Renderer, color, contains, intersect},
};
use sanscale::{Color, Rect};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    time::Instant,
};
use tau_net::{AttachmentKind, ChatAttachment, EventRole};

const BASE_SCALE: f32 = 0.10;
const STRIP_WIDTH_DP: f32 = 58.;
const TEX_W: u32 = 84;
const JUMP_TAU_SECS: f32 = 0.035;

pub(super) fn strip_width(viewport_width: f32, scale: f32) -> f32 {
    (STRIP_WIDTH_DP * scale).min(viewport_width * 0.15).max(32. * scale)
}

fn rgba(hex: u32, alpha: f32) -> Color {
    let mut c = color(hex);
    c.0[3] = alpha;
    c
}

fn srgb(hex: u32, alpha: u8) -> [u8; 4] {
    [((hex >> 16) & 0xff) as u8, ((hex >> 8) & 0xff) as u8, (hex & 0xff) as u8, alpha]
}

fn blend_pixel(dst: &mut [u8], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 0 { return; }
    if sa == 255 || dst[3] == 0 { dst.copy_from_slice(&src); return; }
    let (da, inv) = (dst[3] as u32, 255 - sa);
    let out_a = sa + (da * inv + 127) / 255;
    if out_a == 0 { return; }
    for c in 0..3 {
        let num = src[c] as u32 * sa + dst[c] as u32 * da * inv / 255;
        dst[c] = ((num + out_a / 2) / out_a).min(255) as u8;
    }
    dst[3] = out_a.min(255) as u8;
}

fn fill_rect(buf: &mut [u8], w: u32, h: u32, x0: u32, y0: u32, rw: u32, rh: u32, col: [u8; 4]) {
    let (x1, y1) = (x0.saturating_add(rw).min(w), y0.saturating_add(rh).min(h));
    for y in y0.min(h)..y1 {
        let row = (y * w) as usize;
        for x in x0.min(w)..x1 {
            let i = (row + x as usize) * 4;
            blend_pixel(&mut buf[i..i + 4], col);
        }
    }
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
    rows: HashMap<String, CachedRow>,
}

impl State {
    pub fn active(&self) -> bool { self.drag.is_some() || self.jump.is_some() }
    pub fn cancel(&mut self) { self.drag = None; self.jump = None; }
}

struct CachedRow { stamp: u64, height_px: u32, pixels: Vec<u8> }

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
        let track = Rect::new(viewport.x + viewport.width - width, viewport.y, width, viewport.height);
        let scale_y = BASE_SCALE;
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

fn row_attachment<'a>(chat: &'a Chat, p: &Placed) -> Option<(&'a str, &'a ChatAttachment)> {
    let ItemId::Message(id) = &p.item else { return None; };
    let ev = chat.feed.event(chat.feed.messages.get(id)?.event.as_deref()?)?;
    ev.attachment.as_ref().map(|a| (ev.entry_id.as_str(), a))
}

fn bubble_columns(p: &Placed) -> (u32, u32) {
    if p.sender == EventRole::User { (12, 69) }
    else if matches!(p.item, ItemId::Details { .. } | ItemId::Tool(_)) { (3, 50) }
    else if p.sender == EventRole::System { (3, 62) }
    else { (3, 71) }
}

fn image_frame_px(height_px: u32, file: &ChatAttachment) -> Option<(u32, u32)> {
    if file.kind != AttachmentKind::Image { return None; }
    let panel_y = height_px.saturating_sub(8);
    let cap_gap = u32::from(file.caption.as_ref().is_some_and(|s| !s.is_empty())) * 2;
    let img_y = panel_y.saturating_sub(23 + cap_gap);
    let actual_h = 22_u32.min(panel_y.saturating_sub(img_y));
    (actual_h >= 4).then_some((img_y, actual_h))
}

#[derive(Clone, Copy)]
enum LineKind { Blank, Prose, Heading(u8), Code, Quote, List }

struct MiniLine<'a> { kind: LineKind, indent: usize, text: &'a str }

fn collect_lines(text: &str, max_cols: usize, force_code: bool) -> Vec<MiniLine<'_>> {
    let max_cols = max_cols.max(8);
    let mut out = Vec::new();
    let mut in_fence = force_code;
    for raw in text.lines() {
        let trimmed = raw.trim_start();
        if !force_code && (trimmed.starts_with("```") || trimmed.starts_with("~~~")) {
            in_fence = !in_fence;
            out.push(MiniLine { kind: LineKind::Blank, indent: 0, text: "" });
            continue;
        }
        if raw.trim().is_empty() {
            out.push(MiniLine { kind: LineKind::Blank, indent: 0, text: "" });
            continue;
        }
        let leading: usize = raw.bytes().take_while(|b| matches!(b, b' ' | b'\t')).map(|b| if b == b'\t' { 2 } else { 1 }).sum();
        let (kind, body, base_indent) = if in_fence {
            (LineKind::Code, trimmed, (leading / 2).min(max_cols / 3))
        } else if let Some(r) = trimmed.strip_prefix("### ") { (LineKind::Heading(3), r, 0) }
        else if let Some(r) = trimmed.strip_prefix("## ") { (LineKind::Heading(2), r, 0) }
        else if let Some(r) = trimmed.strip_prefix("# ") { (LineKind::Heading(1), r, 0) }
        else if let Some(r) = trimmed.strip_prefix("> ") { (LineKind::Quote, r, 2) }
        else if trimmed.starts_with("- ") || trimmed.starts_with("* ") { (LineKind::List, &trimmed[2..], (leading / 2 + 2).min(max_cols / 3)) }
        else { (LineKind::Prose, trimmed, (leading / 2).min(max_cols / 4)) };
        let cols = max_cols.saturating_sub(base_indent).max(6);
        let (mut start, mut count, mut last_space) = (0, 0, None);
        for (i, ch) in body.char_indices() {
            if ch.is_whitespace() { last_space = Some(i); }
            count += 1;
            if count >= cols {
                let cut = last_space.filter(|&sp| sp > start).unwrap_or(i + ch.len_utf8());
                out.push(MiniLine { kind, indent: base_indent, text: body[start..cut].trim_end() });
                start = cut + body[cut..].bytes().take_while(|b| b.is_ascii_whitespace()).count();
                while let Some(next) = body[start..].chars().next().filter(|c| c.is_whitespace()) { start += next.len_utf8(); }
                count = 0;
                last_space = None;
                if out.len() >= 1024 { return out; }
            }
        }
        if start < body.len() { out.push(MiniLine { kind, indent: base_indent, text: &body[start..] }); }
        if out.len() >= 1024 { return out; }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint(
    transcript: &mut Transcript,
    session: &str,
    controller: &Controller,
    renderer: &mut Renderer,
    layer: &mut Layer,
    viewport: Rect,
    scale: f32,
    interact: &UiInteract,
    dirty: &mut bool,
) {
    let Some(g) = Geometry::compute(viewport, transcript.scroll.value, transcript.scroll.max, scale) else { return; };
    let Some(chat) = controller.chats.get(session) else { return; };
    let key = Transcript::minimap_key();
    let dragging = interact.pressed.is_some_and(|p| p.key == key);
    let hovered = interact.hovered.is_some_and(|(k, _)| k == key);
    let clip = intersect(viewport, g.track);
    if clip.width <= 0. || clip.height <= 0. { return; }

    let tex_h = ((g.track.height / scale).ceil() as u32).clamp(1, 2048);
    let map_scroll_dp = g.map_scroll / scale;
    let map_scroll_px = map_scroll_dp.floor() as i32;
    let subpixel_y = (map_scroll_px as f32 - map_scroll_dp) * scale;

    if transcript.minimap.rows.len() > transcript.placed.len() + 64 {
        let live: std::collections::HashSet<&str> = transcript.placed.iter().map(|p| p.key.as_str()).collect();
        transcript.minimap.rows.retain(|k, _| live.contains(k.as_str()));
    }

    let mut visible_indices = Vec::new();
    let mut hash = DefaultHasher::new();
    (session, tex_h, map_scroll_px).hash(&mut hash);

    for (index, p) in transcript.placed.iter().enumerate() {
        let y0 = ((p.top * g.scale_y) / scale).round() as i32 - map_scroll_px;
        let raw_h = (p.height * g.scale_y) / scale;
        let h_px = (raw_h - if raw_h >= 4. { 1. } else { 0. }).max(2.).round() as u32;
        if y0 + h_px as i32 <= 0 || y0 >= tex_h as i32 { continue; }
        (&p.key, p.stamp, y0, h_px).hash(&mut hash);
        if transcript.minimap.rows.get(&p.key).is_none_or(|c| c.stamp != p.stamp || c.height_px != h_px) {
            let mut buf = vec![0u8; (TEX_W * h_px * 4) as usize];
            let (bx, bw) = bubble_columns(p);
            let is_detail = matches!(p.item, ItemId::Details { .. } | ItemId::Tool(_));
            let (bg, accent, ink) = if p.sender == EventRole::User {
                (srgb(0x164e63, 195), Some((bx + bw - 2, 2, srgb(0x38bdf8, 220))), srgb(0xdcf4ff, 185))
            } else if p.error {
                (srgb(0x3b1c22, 205), Some((bx, 2, srgb(0xff7b72, 230))), srgb(0xffb4ab, 185))
            } else if is_detail {
                (srgb(0x1e2937, 155), Some((bx, 2, srgb(0x64748b, 180))), srgb(0x94a3b8, 150))
            } else if p.sender == EventRole::System {
                (srgb(0x212744, 185), Some((bx, 2, srgb(0xa5b4fc, 215))), srgb(0xc7d2fe, 175))
            } else {
                (srgb(0x18212b, 185), None, srgb(0xcbd5e1, 155))
            };
            fill_rect(&mut buf, TEX_W, h_px, bx, 0, bw, h_px, bg);
            if let Some((ax, aw, acol)) = accent { fill_rect(&mut buf, TEX_W, h_px, ax, 0, aw, h_px, acol); }

            let attachment = row_attachment(chat, p);
            let attach_h = attachment.map_or(0u32, |(_, a)| (attachments::card_height(a) * BASE_SCALE).round() as u32);
            let (inner_x, inner_w) = (bx + 4, bw.saturating_sub(8).max(4));
            if let Some((_, file)) = attachment {
                let panel_y = h_px.saturating_sub(8);
                fill_rect(&mut buf, TEX_W, h_px, inner_x, panel_y, inner_w, 7_u32.min(h_px), srgb(0x223041, 210));
                fill_rect(&mut buf, TEX_W, h_px, inner_x + inner_w.saturating_sub(8), panel_y + 2, 6, 2, srgb(0x67d4ff, 190));
                if let Some((img_y, actual_h)) = image_frame_px(h_px, file) {
                    fill_rect(&mut buf, TEX_W, h_px, inner_x, img_y, inner_w, actual_h, srgb(0x0b1118, 220));
                    fill_rect(&mut buf, TEX_W, h_px, inner_x, img_y, inner_w, 1, srgb(0x38bdf8, 95));
                    fill_rect(&mut buf, TEX_W, h_px, inner_x, img_y + actual_h - 1, inner_w, 1, srgb(0x38bdf8, 95));
                }
            }

            let mut owned_text = String::new();
            let text_source = match &p.item {
                ItemId::Details { .. } => {
                    if h_px >= 3 { fill_rect(&mut buf, TEX_W, h_px, inner_x, h_px / 2, (inner_w / 2).max(6), 1, ink); }
                    None
                }
                ItemId::Tool(id) => chat.feed.event(id).and_then(|ev| {
                    let name = ev.tool_name.as_deref().unwrap_or("tool");
                    if h_px <= 5 {
                        fill_rect(&mut buf, TEX_W, h_px, inner_x, h_px / 2, (name.chars().count() as u32 + 4).min(inner_w), 1, ink);
                        return None;
                    }
                    owned_text.push_str(name);
                    if !ev.text.is_empty() { owned_text.push('\n'); owned_text.push_str(&ev.text); }
                    Some((owned_text.as_str(), true))
                }),
                ItemId::Message(id) => chat.feed.messages.get(id).map(|m| {
                    let text = m.text(&chat.feed, &chat.local);
                    let err = m.event.as_deref().and_then(|eid| chat.feed.event(eid))
                        .and_then(|e| e.error_message.as_deref()).filter(|s| !s.is_empty());
                    if let Some(err) = err {
                        if !text.is_empty() { owned_text.push_str(text); owned_text.push_str("\n\n"); }
                        owned_text.push_str(err);
                        (owned_text.as_str(), false)
                    } else { (text, false) }
                }),
            };

            let (text_top, text_bottom) = (if h_px > 6 { 3 } else { 1 }, h_px.saturating_sub(attach_h + 1));
            if let Some((raw_text, force_code)) = text_source && text_bottom > text_top && !raw_text.is_empty() {
                let avail_h = text_bottom - text_top;
                let lines = collect_lines(raw_text, inner_w as usize, force_code);
                let natural_h = (lines.len() as u32) * 2;
                for (idx, line) in lines.iter().enumerate() {
                    let y = if natural_h <= avail_h { text_top + (idx as u32) * 2 }
                        else { text_top + ((idx as u64 * avail_h as u64) / lines.len() as u64) as u32 };
                    if y >= text_bottom { break; }
                    match line.kind {
                        LineKind::Blank => continue,
                        LineKind::Code => fill_rect(&mut buf, TEX_W, h_px, inner_x, y, inner_w, if y + 1 < text_bottom { 2 } else { 1 }, srgb(0x0b121b, 200)),
                        LineKind::Quote => fill_rect(&mut buf, TEX_W, h_px, inner_x, y, 1, 1, srgb(0x67d4ff, 200)),
                        LineKind::List => fill_rect(&mut buf, TEX_W, h_px, inner_x + (line.indent.saturating_sub(2) as u32).min(inner_w - 1), y, 1, 1, srgb(0x67d4ff, 210)),
                        LineKind::Heading(_) | LineKind::Prose => {}
                    }
                    let (mut x, max_x) = (inner_x + line.indent as u32, inner_x + inner_w);
                    for ch in line.text.chars() {
                        if x >= max_x { break; }
                        if !ch.is_whitespace() {
                            let col = match line.kind {
                                LineKind::Heading(1) => srgb(0x67d4ff, 235),
                                LineKind::Heading(_) => srgb(0xe5eaf0, 220),
                                LineKind::Code if ch.is_ascii_punctuation() => srgb(0x7dd3fc, 170),
                                LineKind::Code if ch.is_ascii_uppercase() || ch.is_ascii_digit() => srgb(0x93c5fd, 185),
                                LineKind::Code => srgb(0xa8c5da, 155),
                                _ if ch.is_ascii_uppercase() || ch.is_ascii_digit() => [ink[0], ink[1], ink[2], ink[3].saturating_add(35)],
                                _ => ink,
                            };
                            let i = (y * TEX_W + x) as usize * 4;
                            blend_pixel(&mut buf[i..i + 4], col);
                            if matches!(line.kind, LineKind::Heading(1 | 2)) && y + 1 < text_bottom {
                                let i2 = ((y + 1) * TEX_W + x) as usize * 4;
                                blend_pixel(&mut buf[i2..i2 + 4], [col[0], col[1], col[2], col[3] / 2]);
                            }
                        }
                        x += 1;
                    }
                }
            }
            transcript.minimap.rows.insert(p.key.clone(), CachedRow { stamp: p.stamp, height_px: h_px, pixels: buf });
        }
        visible_indices.push((index, y0, h_px));
    }

    let tex_rect = Rect::new(g.track.x, g.track.y + subpixel_y, g.track.width, tex_h as f32 * scale);
    layer.above();
    renderer.draw_rgba(layer, "tau-minimap/strip", TEX_W, tex_h, hash.finish(), tex_rect, clip, |buf| {
        let row_bytes = (TEX_W * 4) as usize;
        for &(index, y0, h_px) in &visible_indices {
            let Some(cached) = transcript.minimap.rows.get(&transcript.placed[index].key) else { continue; };
            let (src_start, dst_start) = ((-y0).max(0) as u32, y0.max(0) as u32);
            let copy_rows = h_px.saturating_sub(src_start).min(tex_h.saturating_sub(dst_start));
            for r in 0..copy_rows {
                let (s0, d0) = ((src_start + r) as usize * row_bytes, (dst_start + r) as usize * row_bytes);
                buf[d0..d0 + row_bytes].copy_from_slice(&cached.pixels[s0..s0 + row_bytes]);
            }
        }
    });

    let scrolling = transcript.scroll.moving() || dragging || transcript.minimap.jump.is_some();
    let mut decode_budget = usize::from(!scrolling);
    let mut pending_thumb = false;
    let sx = g.track.width / TEX_W as f32;
    for &(index, y0, h_px) in &visible_indices {
        let p = &transcript.placed[index];
        let Some((entry_id, file)) = row_attachment(chat, p) else { continue; };
        let Some((img_y, actual_h)) = image_frame_px(h_px, file) else { continue; };
        let path = controller.attachment_path(session, entry_id);
        let dl_key = Controller::download_key(session, entry_id);
        if !path.is_file() || !controller.downloads.get(&dl_key).is_none_or(|d| d.status.done && d.status.failure.is_none()) { continue; }
        let (bx, bw) = bubble_columns(p);
        let frame = Rect::new(
            g.track.x + (bx + 4) as f32 * sx,
            g.track.y + subpixel_y + (y0 + img_y as i32) as f32 * scale,
            bw.saturating_sub(8).max(4) as f32 * sx,
            actual_h as f32 * scale,
        );
        let frame_clip = intersect(frame, clip);
        if frame_clip.width <= 0. || frame_clip.height <= 0. { continue; }
        match renderer.minimap_image(&path, decode_budget > 0) {
            MinimapThumb::Ready(thumb_key, tw, th, decoded_now) => {
                if decoded_now { decode_budget = decode_budget.saturating_sub(1); }
                let fit = (frame.width / tw.max(1) as f32).min(frame.height / th.max(1) as f32);
                let (rw, rh) = (tw as f32 * fit, th as f32 * fit);
                layer.images.push((thumb_key, Rect::new(frame.x + (frame.width - rw) / 2., frame.y + (frame.height - rh) / 2., rw, rh), frame_clip));
            }
            MinimapThumb::Pending => pending_thumb = true,
            MinimapThumb::Unavailable => {}
        }
    }
    if pending_thumb && !scrolling { *dirty = true; }

    layer.above();
    let slider_fill = if dragging { rgba(0x67d4ff, 0.24) } else if hovered { rgba(0x94a3b8, 0.22) } else { rgba(0x94a3b8, 0.13) };
    let edge_color = if dragging { rgba(0x67d4ff, 0.92) } else if hovered { rgba(0x67d4ff, 0.68) } else { rgba(0x94a3b8, 0.42) };
    layer.clipped_rect(g.slider, slider_fill, clip);
    layer.clipped_rect(Rect::new(g.slider.x, g.slider.y, (2. * scale).max(1.), g.slider.height), edge_color, clip);
    let hairline = scale.max(1.);
    layer.clipped_rect(Rect::new(g.slider.x, g.slider.y, g.slider.width, hairline), rgba(0x94a3b8, 0.28), clip);
    layer.clipped_rect(Rect::new(g.slider.x, g.slider.y + g.slider.height - hairline, g.slider.width, hairline), rgba(0x94a3b8, 0.28), clip);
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

    #[test]
    fn short_transcript_uses_direct_scale_and_jumps_to_clicked_document_position() {
        let viewport = Rect::new(0., 0., 1000., 800.);
        let g = Geometry::compute(viewport, 0., 1600., 1.).unwrap();
        assert_eq!(g.track.width, 58.);
        assert_eq!(g.map_scroll, 0.);
        assert!((g.slider.height - 80.).abs() < 0.01);
        assert_eq!(g.slider.y, 0.);
        assert!((g.scroll_for_jump(120., viewport.height, 1600.) - 800.).abs() < 0.01);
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
        let jumped = at_bottom.scroll_for_jump(viewport.y + 40., viewport.height, scroll_max);
        assert!((jumped - 12_800.).abs() < 1.0, "got {jumped}");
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
    fn markdown_lines_preserve_headings_code_blocks_and_wrapping() {
        let sample = "# Heading\n\nSome prose that is long enough to wrap cleanly\n\n```rust\n    let x = 1;\n```\n- item";
        let lines = collect_lines(sample, 24, false);
        assert!(matches!(lines[0].kind, LineKind::Heading(1)));
        assert!(matches!(lines[1].kind, LineKind::Blank));
        assert!(lines.iter().any(|l| matches!(l.kind, LineKind::Code) && l.indent == 2));
        assert!(lines.iter().any(|l| matches!(l.kind, LineKind::List)));
    }
}
