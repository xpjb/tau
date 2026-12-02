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
    if sa == 0 {
        return;
    }
    if sa == 255 || dst[3] == 0 {
        dst.copy_from_slice(&src);
        return;
    }
    let da = dst[3] as u32;
    let inv = 255 - sa;
    let out_a = sa + (da * inv + 127) / 255;
    if out_a == 0 {
        return;
    }
    for c in 0..3 {
        let num = src[c] as u32 * sa + dst[c] as u32 * da * inv / 255;
        dst[c] = ((num + out_a / 2) / out_a).min(255) as u8;
    }
    dst[3] = out_a.min(255) as u8;
}

fn fill_rect(buf: &mut [u8], w: u32, h: u32, x0: u32, y0: u32, rw: u32, rh: u32, col: [u8; 4]) {
    let x1 = x0.saturating_add(rw).min(w);
    let y1 = y0.saturating_add(rh).min(h);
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

pub(super) struct Jump {
    key: Option<String>,
    frac: f32,
    fallback: f32,
}

#[derive(Default)]
pub(super) struct State {
    pub drag: Option<Drag>,
    pub jump: Option<Jump>,
    rows: HashMap<String, CachedRow>,
}

impl State {
    pub fn active(&self) -> bool {
        self.drag.is_some() || self.jump.is_some()
    }
    pub fn cancel(&mut self) {
        self.drag = None;
        self.jump = None;
    }
}

struct CachedRow {
    stamp: u64,
    height_px: u32,
    pixels: Vec<u8>,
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
        if scroll_max <= 0. || viewport.height <= 0. || viewport.width <= 0. {
            return None;
        }
        let width = strip_width(viewport.width, scale);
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
        Some(Self { track, slider, scale_y, map_scroll, content_h })
    }

    pub fn drag_travel(&self) -> f32 {
        if self.content_h <= self.track.height {
            (self.content_h - self.slider.height).max(1.)
        } else {
            (self.track.height - self.slider.height).max(1.)
        }
    }

    pub fn scroll_for_drag(&self, point_y: f32, grab: f32, scroll_max: f32) -> f32 {
        let ratio = ((point_y - self.track.y - grab * self.slider.height) / self.drag_travel()).clamp(0., 1.);
        ratio * scroll_max
    }

    pub fn doc_y_at(&self, point_y: f32) -> f32 {
        ((point_y - self.track.y + self.map_scroll) / self.scale_y).max(0.)
    }

    pub fn scroll_for_jump(&self, point_y: f32, viewport_height: f32, scroll_max: f32) -> f32 {
        (self.doc_y_at(point_y) - viewport_height * 0.5).clamp(0., scroll_max)
    }
}

pub(super) fn update(transcript: &mut Transcript, viewport: Rect, scale: f32, dt: f32) -> bool {
    let Some(jump) = &transcript.minimap.jump else {
        return false;
    };
    let target = jump
        .key
        .as_deref()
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
    let ItemId::Message(id) = &p.item else {
        return None;
    };
    let eid = chat.feed.messages.get(id)?.event.as_deref()?;
    let ev = chat.feed.event(eid)?;
    ev.attachment.as_ref().map(|a| (ev.entry_id.as_str(), a))
}

fn bubble_columns(p: &Placed) -> (u32, u32) {
    let is_detail = matches!(p.item, ItemId::Details { .. } | ItemId::Tool(_));
    if p.sender == EventRole::User {
        (12, 69)
    } else if is_detail {
        (3, 50)
    } else if p.sender == EventRole::System {
        (3, 62)
    } else {
        (3, 71)
    }
}

#[derive(Clone, Copy)]
enum LineKind {
    Blank,
    Prose,
    Heading(u8),
    Code,
    Quote,
    List,
}

struct MiniLine<'a> {
    kind: LineKind,
    indent: usize,
    text: &'a str,
}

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
        let leading = raw.bytes().take_while(|b| *b == b' ' || *b == b'\t').map(|b| if b == b'\t' { 2 } else { 1 }).sum::<usize>();
        let (kind, body, base_indent) = if in_fence {
            (LineKind::Code, trimmed, (leading / 2).min(max_cols / 3))
        } else if let Some(rest) = trimmed.strip_prefix("### ") {
            (LineKind::Heading(3), rest, 0)
        } else if let Some(rest) = trimmed.strip_prefix("## ") {
            (LineKind::Heading(2), rest, 0)
        } else if let Some(rest) = trimmed.strip_prefix("# ") {
            (LineKind::Heading(1), rest, 0)
        } else if let Some(rest) = trimmed.strip_prefix("> ") {
            (LineKind::Quote, rest, 2)
        } else if trimmed.starts_with("- ") || trimmed.starts_with("* ") {
            (LineKind::List, &trimmed[2..], (leading / 2 + 2).min(max_cols / 3))
        } else {
            (LineKind::Prose, trimmed, (leading / 2).min(max_cols / 4))
        };
        let cols = max_cols.saturating_sub(base_indent).max(6);
        let mut start = 0usize;
        let mut count = 0usize;
        let mut last_space = None;
        for (i, ch) in body.char_indices() {
            if ch.is_whitespace() {
                last_space = Some(i);
            }
            count += 1;
            if count >= cols {
                let cut = last_space.filter(|&sp| sp > start).unwrap_or(i + ch.len_utf8());
                out.push(MiniLine { kind, indent: base_indent, text: body[start..cut].trim_end() });
                start = cut;
                while let Some(next) = body[start..].chars().next() {
                    if next.is_whitespace() {
                        start += next.len_utf8();
                    } else {
                        break;
                    }
                }
                count = 0;
                last_space = None;
                if out.len() >= 1024 {
                    return out;
                }
            }
        }
        if start < body.len() {
            out.push(MiniLine { kind, indent: base_indent, text: &body[start..] });
        }
        if out.len() >= 1024 {
            return out;
        }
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
    let Some(g) = Geometry::compute(viewport, transcript.scroll.value, transcript.scroll.max, scale) else {
        return;
    };
    let Some(chat) = controller.chats.get(session) else {
        return;
    };
    let key = Transcript::minimap_key();
    let dragging = interact.pressed.is_some_and(|p| p.key == key);
    let hovered = interact.hovered.is_some_and(|(k, _)| k == key);
    let clip = intersect(viewport, g.track);
    if clip.width <= 0. || clip.height <= 0. {
        return;
    }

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
    session.hash(&mut hash);
    tex_h.hash(&mut hash);
    map_scroll_px.hash(&mut hash);

    for (index, p) in transcript.placed.iter().enumerate() {
        let y0 = ((p.top * g.scale_y) / scale).round() as i32 - map_scroll_px;
        let raw_h = (p.height * g.scale_y) / scale;
        let gap = if raw_h >= 4. { 1. } else { 0. };
        let h_px = ((raw_h - gap).max(2.)).round() as u32;
        if y0 + h_px as i32 <= 0 || y0 >= tex_h as i32 {
            continue;
        }
        p.key.hash(&mut hash);
        p.stamp.hash(&mut hash);
        y0.hash(&mut hash);
        h_px.hash(&mut hash);
        let needs_raster = transcript
            .minimap
            .rows
            .get(&p.key)
            .is_none_or(|c| c.stamp != p.stamp || c.height_px != h_px);
        if needs_raster {
            let height_px = h_px;
            let mut buf = vec![0u8; (TEX_W * height_px * 4) as usize];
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

            fill_rect(&mut buf, TEX_W, height_px, bx, 0, bw, height_px, bg);
            if let Some((ax, aw, acol)) = accent {
                fill_rect(&mut buf, TEX_W, height_px, ax, 0, aw, height_px, acol);
            }

            let attachment = row_attachment(chat, p);
            let attach_h = attachment.map_or(0u32, |(_, a)| (attachments::card_height(a) * BASE_SCALE).round() as u32);
            let inner_x = bx + 4;
            let inner_w = bw.saturating_sub(8).max(4);

            if let Some((_, file)) = attachment {
                let panel_h = (6.8_f32).round() as u32;
                let panel_y = height_px.saturating_sub(panel_h + 1);
                fill_rect(&mut buf, TEX_W, height_px, inner_x, panel_y, inner_w, panel_h.min(height_px), srgb(0x223041, 210));
                fill_rect(&mut buf, TEX_W, height_px, inner_x + inner_w.saturating_sub(8), panel_y + 2, 6, 2, srgb(0x67d4ff, 190));
                if file.kind == AttachmentKind::Image {
                    let cap_gap = if file.caption.as_ref().is_some_and(|s| !s.is_empty()) { 2 } else { 0 };
                    let img_h = (21.6_f32).round() as u32;
                    let img_y = panel_y.saturating_sub(img_h + 1 + cap_gap);
                    let actual_h = img_h.min(panel_y.saturating_sub(img_y));
                    if actual_h >= 4 {
                        fill_rect(&mut buf, TEX_W, height_px, inner_x, img_y, inner_w, actual_h, srgb(0x0b1118, 220));
                        fill_rect(&mut buf, TEX_W, height_px, inner_x, img_y, inner_w, 1, srgb(0x38bdf8, 95));
                        fill_rect(&mut buf, TEX_W, height_px, inner_x, img_y + actual_h - 1, inner_w, 1, srgb(0x38bdf8, 95));
                    }
                }
            }

            let mut owned_text = String::new();
            let text_source = match &p.item {
                ItemId::Details { .. } => {
                    if height_px >= 3 {
                        fill_rect(&mut buf, TEX_W, height_px, inner_x, height_px / 2, (inner_w / 2).max(6), 1, ink);
                    }
                    None
                }
                ItemId::Tool(id) => chat.feed.event(id).and_then(|ev| {
                    let name = ev.tool_name.as_deref().unwrap_or("tool");
                    if height_px <= 5 {
                        let w = (name.chars().count() as u32 + 4).min(inner_w);
                        fill_rect(&mut buf, TEX_W, height_px, inner_x, height_px / 2, w, 1, ink);
                        return None;
                    }
                    owned_text.push_str(name);
                    if !ev.text.is_empty() {
                        owned_text.push('\n');
                        owned_text.push_str(&ev.text);
                    }
                    Some((owned_text.as_str(), true))
                }),
                ItemId::Message(id) => chat.feed.messages.get(id).map(|m| {
                    let text = m.text(&chat.feed, &chat.local);
                    let err = m
                        .event
                        .as_deref()
                        .and_then(|eid| chat.feed.event(eid))
                        .and_then(|e| e.error_message.as_deref())
                        .filter(|s| !s.is_empty());
                    if let Some(err) = err {
                        if !text.is_empty() {
                            owned_text.push_str(text);
                            owned_text.push_str("\n\n");
                        }
                        owned_text.push_str(err);
                        (owned_text.as_str(), false)
                    } else {
                        (text, false)
                    }
                }),
            };

            let text_top = if height_px > 6 { 3 } else { 1 };
            let text_bottom = height_px.saturating_sub(attach_h + 1);
            if let Some((raw_text, force_code)) = text_source
                && text_bottom > text_top
                && !raw_text.is_empty()
            {
                let avail_h = text_bottom - text_top;
                let lines = collect_lines(raw_text, inner_w as usize, force_code);
                if !lines.is_empty() {
                    let natural_h = (lines.len() as u32) * 2;
                    for (idx, line) in lines.iter().enumerate() {
                        let y = if natural_h <= avail_h {
                            text_top + (idx as u32) * 2
                        } else {
                            text_top + ((idx as u64 * avail_h as u64) / lines.len() as u64) as u32
                        };
                        if y >= text_bottom {
                            break;
                        }
                        match line.kind {
                            LineKind::Blank => continue,
                            LineKind::Code => {
                                let row_h = if y + 1 < text_bottom { 2 } else { 1 };
                                fill_rect(&mut buf, TEX_W, height_px, inner_x, y, inner_w, row_h, srgb(0x0b121b, 200));
                            }
                            LineKind::Quote => {
                                fill_rect(&mut buf, TEX_W, height_px, inner_x, y, 1, 1, srgb(0x67d4ff, 200));
                            }
                            LineKind::List => {
                                let dot_x = inner_x + (line.indent.saturating_sub(2) as u32).min(inner_w - 1);
                                fill_rect(&mut buf, TEX_W, height_px, dot_x, y, 1, 1, srgb(0x67d4ff, 210));
                            }
                            LineKind::Heading(_) | LineKind::Prose => {}
                        }
                        let mut x = inner_x + (line.indent as u32);
                        let max_x = inner_x + inner_w;
                        for ch in line.text.chars() {
                            if x >= max_x {
                                break;
                            }
                            if !ch.is_whitespace() {
                                let col = match line.kind {
                                    LineKind::Heading(1) => srgb(0x67d4ff, 235),
                                    LineKind::Heading(_) => srgb(0xe5eaf0, 220),
                                    LineKind::Code => {
                                        if ch.is_ascii_punctuation() {
                                            srgb(0x7dd3fc, 170)
                                        } else if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
                                            srgb(0x93c5fd, 185)
                                        } else {
                                            srgb(0xa8c5da, 155)
                                        }
                                    }
                                    _ => {
                                        if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
                                            [ink[0], ink[1], ink[2], ink[3].saturating_add(35)]
                                        } else {
                                            ink
                                        }
                                    }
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
            }
            transcript.minimap.rows.insert(p.key.clone(), CachedRow { stamp: p.stamp, height_px: h_px, pixels: buf });
        }
        visible_indices.push((index, y0, h_px));
    }
    let strip_stamp = hash.finish();

    let tex_rect = Rect::new(g.track.x, g.track.y + subpixel_y, g.track.width, tex_h as f32 * scale);
    layer.above();
    renderer.draw_rgba(layer, "tau-minimap/strip", TEX_W, tex_h, strip_stamp, tex_rect, clip, |buf| {
        for &(index, y0, h_px) in &visible_indices {
            let p = &transcript.placed[index];
            let Some(cached) = transcript.minimap.rows.get(&p.key) else {
                continue;
            };
            let src_start = (-y0).max(0) as u32;
            let dst_start = y0.max(0) as u32;
            let copy_rows = h_px.saturating_sub(src_start).min(tex_h.saturating_sub(dst_start));
            let row_bytes = (TEX_W * 4) as usize;
            for r in 0..copy_rows {
                let s0 = (src_start + r) as usize * row_bytes;
                let d0 = (dst_start + r) as usize * row_bytes;
                buf[d0..d0 + row_bytes].copy_from_slice(&cached.pixels[s0..s0 + row_bytes]);
            }
        }
    });

    // Draw real image thumbnails over their minimap bubble frames (at most 1 fresh decode per idle frame).
    let scrolling = transcript.scroll.moving() || dragging || transcript.minimap.jump.is_some();
    let mut decode_budget = usize::from(!scrolling);
    let mut pending_thumb = false;
    let sx = g.track.width / TEX_W as f32;
    for &(index, y0, h_px) in &visible_indices {
        let p = &transcript.placed[index];
        let Some((entry_id, file)) = row_attachment(chat, p) else {
            continue;
        };
        if file.kind != AttachmentKind::Image {
            continue;
        }
        let path = controller.attachment_path(session, entry_id);
        let dl_key = Controller::download_key(session, entry_id);
        let cached_on_disk = path.is_file()
            && controller.downloads.get(&dl_key).is_none_or(|d| d.status.done && d.status.failure.is_none());
        if !cached_on_disk {
            continue;
        }
        let (bx, bw) = bubble_columns(p);
        let inner_x = (bx + 4) as f32;
        let inner_w = bw.saturating_sub(8).max(4) as f32;
        let panel_h = 7_u32;
        let panel_y = h_px.saturating_sub(panel_h + 1);
        let cap_gap = if file.caption.as_ref().is_some_and(|s| !s.is_empty()) { 2 } else { 0 };
        let img_h = 22_u32;
        let img_y = panel_y.saturating_sub(img_h + 1 + cap_gap);
        let actual_h = img_h.min(panel_y.saturating_sub(img_y));
        if actual_h < 4 {
            continue;
        }
        let frame = Rect::new(
            g.track.x + inner_x * sx,
            g.track.y + subpixel_y + (y0 + img_y as i32) as f32 * scale,
            inner_w * sx,
            actual_h as f32 * scale,
        );
        let frame_clip = intersect(frame, clip);
        if frame_clip.width <= 0. || frame_clip.height <= 0. {
            continue;
        }
        match renderer.minimap_image(&path, decode_budget > 0) {
            MinimapThumb::Ready(thumb_key, tw, th, decoded_now) => {
                if decoded_now {
                    decode_budget = decode_budget.saturating_sub(1);
                }
                let fit = (frame.width / tw.max(1) as f32).min(frame.height / th.max(1) as f32);
                let rw = tw as f32 * fit;
                let rh = th as f32 * fit;
                let fit_rect = Rect::new(
                    frame.x + (frame.width - rw) / 2.,
                    frame.y + (frame.height - rh) / 2.,
                    rw,
                    rh,
                );
                layer.images.push((thumb_key, fit_rect, frame_clip));
            }
            MinimapThumb::Pending => {
                pending_thumb = true;
            }
            MinimapThumb::Unavailable => {}
        }
    }
    if pending_thumb && !scrolling {
        *dirty = true;
    }

    layer.above();
    let slider_fill = if dragging {
        rgba(0x67d4ff, 0.24)
    } else if hovered {
        rgba(0x94a3b8, 0.22)
    } else {
        rgba(0x94a3b8, 0.13)
    };
    let edge_color = if dragging {
        rgba(0x67d4ff, 0.92)
    } else if hovered {
        rgba(0x67d4ff, 0.68)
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
    layer.clipped_rect(Rect::new(g.slider.x, g.slider.y, g.slider.width, hairline), rgba(0x94a3b8, 0.28), clip);
    layer.clipped_rect(
        Rect::new(g.slider.x, g.slider.y + g.slider.height - hairline, g.slider.width, hairline),
        rgba(0x94a3b8, 0.28),
        clip,
    );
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
        if let Event::Up { pointer, .. } = *event
            && interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer)
        {
            interact.pressed = None;
            transcript.minimap.drag = None;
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
            let (drag, jumped) = if contains(g.slider, point) {
                transcript.minimap.jump = None;
                let grab = ((point.y - g.slider.y) / g.slider.height).clamp(0., 1.);
                (Drag::Slider { grab }, true)
            } else {
                let doc_y = g.doc_y_at(point.y);
                let fallback = g.scroll_for_jump(point.y, viewport.height, transcript.scroll.max);
                let anchor = transcript
                    .placed
                    .iter()
                    .find(|p| p.top + p.height >= doc_y)
                    .or_else(|| transcript.placed.last());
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
        Event::Move { pointer, point }
            if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) =>
        {
            let mut scrolled = false;
            if let Some(drag) = transcript.minimap.drag.as_mut() {
                match drag {
                    Drag::Slider { grab } => {
                        let target = g.scroll_for_drag(point.y, *grab, transcript.scroll.max);
                        transcript.scroll.set(target);
                        scrolled = true;
                    }
                    Drag::Offset { start_y, start_scroll, moved } => {
                        if *moved || (point.y - *start_y).abs() > 4. * scale {
                            *moved = true;
                            transcript.minimap.jump = None;
                            let target = (*start_scroll
                                + ((point.y - *start_y) / g.drag_travel()) * transcript.scroll.max)
                                .clamp(0., transcript.scroll.max);
                            transcript.scroll.set(target);
                            scrolled = true;
                        }
                    }
                }
                if let Some(p) = interact.pressed.as_mut() {
                    p.point = point;
                }
                interact.dirty = true;
            }
            (true, scrolled)
        }
        Event::Up { pointer, .. }
            if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) =>
        {
            interact.pressed = None;
            let dragged = matches!(
                transcript.minimap.drag.take(),
                Some(Drag::Slider { .. } | Drag::Offset { moved: true, .. })
            );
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
        // Total height = 2400px -> content_h = 240px <= 800px track.
        let g = Geometry::compute(viewport, 0., 1600., 1.).unwrap();
        assert_eq!(g.track.width, 58.);
        assert_eq!(g.map_scroll, 0.);
        assert!((g.slider.height - 80.).abs() < 0.01);
        assert_eq!(g.slider.y, 0.);
        // Clicking at y = 120px -> doc_y = 1200px -> centered viewport at 1200 - 400 = 800px.
        let jumped = g.scroll_for_jump(120., viewport.height, 1600.);
        assert!((jumped - 800.).abs() < 0.01);
    }

    #[test]
    fn long_transcript_slides_minimap_with_exact_slider_alignment() {
        let viewport = Rect::new(0., 50., 1000., 800.);
        let scroll_max = 20_000.;
        for ratio in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
            let scroll = ratio * scroll_max;
            let g = Geometry::compute(viewport, scroll, scroll_max, 1.).unwrap();
            let doc_top_screen_y = g.track.y + scroll * g.scale_y - g.map_scroll;
            assert!(
                (doc_top_screen_y - g.slider.y).abs() < 0.05,
                "ratio {ratio}: doc_top={doc_top_screen_y}, slider_y={}",
                g.slider.y
            );
            let dragged = g.scroll_for_drag(g.slider.y + 0.3 * g.slider.height, 0.3, scroll_max);
            assert!(
                (dragged - scroll).abs() < 0.5,
                "ratio {ratio}: dragged={dragged}, scroll={scroll}"
            );
        }
        // At bottom of a 20,800px transcript (map_scroll = 1280), clicking 40px from top of
        // minimap must target the visual content painted there (doc_y = 13,200), not scroll 0.
        let at_bottom = Geometry::compute(viewport, scroll_max, scroll_max, 1.).unwrap();
        let jumped = at_bottom.scroll_for_jump(viewport.y + 40., viewport.height, scroll_max);
        assert!(
            (jumped - 12_800.).abs() < 1.0,
            "expected jump to visual doc position 12800, got {jumped}"
        );
    }

    #[test]
    fn one_pole_jump_filter_converges_onto_repositioned_row_anchor() {
        let viewport = Rect::new(0., 0., 1000., 800.);
        let mut t = Transcript::new();
        t.scroll.max = 20_000.;
        t.scroll.value = 18_000.;
        t.placed.push(Placed {
            key: "target".into(),
            item: ItemId::Details { key: "target".into(), first: "1".into() },
            stamp: 1,
            exact: true,
            top: 10_000.,
            height: 400.,
            sender: EventRole::Assistant,
            error: false,
            text_keys: vec![],
            overflow: 0.,
        });
        t.minimap.jump = Some(Jump { key: Some("target".into()), frac: 0.75, fallback: 9_900. });
        assert!(update(&mut t, viewport, 1., 0.016));
        assert!(t.scroll.value < 18_000. && t.scroll.value > 9_900.);
        // Simulate rows above expanding by +1000px while gliding.
        t.placed[0].top = 11_000.;
        for _ in 0..40 {
            if !update(&mut t, viewport, 1., 0.016) {
                break;
            }
        }
        assert!(t.minimap.jump.is_none());
        // Target center: 11000 + 0.75 * 400 - 400 = 10900.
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
