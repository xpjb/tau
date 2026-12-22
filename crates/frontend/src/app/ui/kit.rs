//! Stateless paint + route helpers, plain Scroll, and centralized ripple/interaction state.
use super::{Services, Ui};
use crate::{
    app::{Info, PlatformAction, Ripple},
    controller::Controller,
    editor::Editor,
    icons::Icon,
    render::{Layer, Renderer, color, contains, contains_rounded, intersect},
    scroll::ScrollMotion,
};
use sanscale::{Rect, Vec2};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::app) enum Field {
    Composer,
    DraftTitle,
    DraftCwd,
    CodeSearch,
    SettingsUrl,
    SettingsModels,
    SettingsModelSearch,
    SettingsCatalogProvider,
    SettingsDaemon(usize),
    ModalField(usize),
}

impl Field {
    pub fn is_session_bound(self) -> bool {
        matches!(self, Self::Composer | Self::DraftTitle | Self::DraftCwd | Self::CodeSearch)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Cursor { Default, Pointer, Text }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ButtonStyle { Primary, Tonal, Quiet, Destructive }

pub(in crate::app) fn key_of<T: Hash>(value: &T) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}

pub(in crate::app) fn key_pair<A: Hash, B: Hash>(a: &A, b: &B) -> u64 {
    let mut h = DefaultHasher::new();
    a.hash(&mut h);
    b.hash(&mut h);
    h.finish()
}

#[derive(Clone, Copy)]
pub(in crate::app) struct PointerPress {
    pub key: u64,
    pub pointer: u64,
    pub start: Vec2,
    pub point: Vec2,
    pub touch: bool,
    pub dragged: bool,
    pub claimed: bool,
    pub started: Instant,
}
impl PointerPress {
    pub const LONG_PRESS_MS: u128 = 450;
    pub fn new(key: u64, pointer: u64, point: Vec2, touch: bool, claimed: bool, started: Instant) -> Self {
        Self { key, pointer, start: point, point, touch, dragged: false, claimed, started }
    }
    pub fn past_drag(&self, point: Vec2, scale: f32) -> bool {
        (point.x - self.start.x).abs() + (point.y - self.start.y).abs() > 7. * scale
    }
    pub fn held(self) -> bool {
        self.touch && !self.dragged && self.started.elapsed().as_millis() >= Self::LONG_PRESS_MS
    }
    pub fn waiting_hold(self) -> bool {
        self.touch && !self.dragged && self.started.elapsed().as_millis() < Self::LONG_PRESS_MS
    }
}

pub(in crate::app) struct ActiveRipple {
    pub key: u64,
    pub ripple: Ripple,
}

#[derive(Default)]
pub(in crate::app) struct MouseClicks {
    pub last: Option<(u64, u64, Instant, Vec2, u8)>,
}
impl MouseClicks {
    pub fn press(&mut self, owner: u64, serial: u64, point: Vec2, scale: f32, now: Instant) -> u8 {
        let count = match self.last {
            Some((id, prev, at, pos, n))
                if id == owner && prev.wrapping_add(1) == serial
                    && now.saturating_duration_since(at).as_millis() < 400
                    && (point.x - pos.x).abs() + (point.y - pos.y).abs() < 6. * scale => n + 1,
            _ => 1,
        };
        self.last = (count < 3).then_some((owner, serial, now, point, count));
        count
    }
}

#[derive(Default)]
pub(in crate::app) struct UiInteract {
    pub hover: Option<Vec2>,
    pub hovered: Option<(u64, Cursor)>,
    pub pressed: Option<PointerPress>,
    pub ripples: Vec<ActiveRipple>,
    pub clicks: MouseClicks,
    pub selection_drag: Option<(u64, Vec2)>,
    pub focus: Option<Field>,
    pub dirty: bool,
}
impl UiInteract {
    pub fn cancel(&mut self) {
        self.hover = None;
        self.hovered = None;
        self.pressed = None;
        self.selection_drag = None;
        self.ripples.clear();
        self.dirty = true;
    }
    pub fn start_ripple(&mut self, key: u64, rect: Rect, point: Vec2) {
        self.ripples.retain(|r| r.key != key);
        self.ripples.push(ActiveRipple { key, ripple: Ripple::new(rect, point) });
        self.dirty = true;
    }
    pub fn release_ripple(&mut self, key: u64) {
        if let Some(a) = self.ripples.iter_mut().find(|r| r.key == key) { a.ripple.release(); }
        self.dirty = true;
    }
    pub fn cancel_ripple(&mut self, key: u64) {
        let before = self.ripples.len();
        self.ripples.retain(|r| r.key != key);
        self.dirty |= self.ripples.len() != before;
    }
    #[allow(clippy::too_many_arguments)]
    pub fn highlight(&mut self, layer: &mut Layer, key: u64, rect: Rect, corners: [f32; 4], clip: Rect, enabled: bool, pinned: bool) {
        let now = Instant::now();
        let held = enabled && self.pressed.is_some_and(|p| p.key == key && !p.dragged);
        let ripple = if !enabled {
            self.ripples.retain(|r| r.key != key);
            None
        } else {
            let mut result = None;
            let mut keep = false;
            for active in &self.ripples {
                if active.key == key {
                    result = active.ripple.paint(rect, now, held);
                    keep = result.is_some();
                    self.dirty |= active.ripple.animating(now);
                    break;
                }
            }
            if !keep { self.ripples.retain(|r| r.key != key); }
            result
        };
        let hovering = enabled
            && self.hovered.is_some_and(|(k, _)| k == key)
            && self.hover.is_some_and(|p| contains(clip, p) && contains_rounded(rect, corners, p))
            && (self.pressed.is_none() || held && self.pressed.is_some_and(|p| contains(clip, p.point) && contains_rounded(rect, corners, p.point)));
        layer.surface_highlight(rect, corners, clip, pinned, hovering, ripple);
    }
    pub fn prune_ripples(&mut self) {
        let now = Instant::now();
        let pressed_key = self.pressed.filter(|p| !p.dragged).map(|p| p.key);
        self.ripples.retain(|r| !r.ripple.finished(now) && (r.ripple.animating(now) || pressed_key == Some(r.key)));
        if self.ripples.iter().any(|r| r.ripple.animating(now)) { self.dirty = true; }
    }
}

pub(in crate::app) struct Scroll {
    pub value: f32,
    pub max: f32,
    pub motion: ScrollMotion,
    pub horizontal: bool,
    candidate: Option<PointerPress>,
    drag: Option<f32>,
}
impl Scroll {
    pub fn new(horizontal: bool) -> Self {
        Self { value: 0., max: 0., motion: ScrollMotion::default(), horizontal, candidate: None, drag: None }
    }
    pub fn update(&mut self, dt: f32, scale: f32) -> bool {
        let old = self.value;
        let active = self.motion.active();
        if self.candidate.is_none() {
            self.value = self.motion.advance(self.value, self.max, dt, scale, Instant::now());
        }
        active || self.value != old
    }
    pub fn stop(&mut self) { self.motion.stop(); self.candidate = None; self.drag = None; }
    pub fn set(&mut self, value: f32) { self.value = value.clamp(0., self.max); }
    pub fn clamp_max(&mut self, max: f32) { self.max = max.max(0.); self.value = self.value.clamp(0., self.max); }
    pub fn shift_wheel(&mut self, delta: f32) {
        if let Some((target, _)) = &mut self.motion.wheel { *target = (*target + delta).clamp(0., self.max); }
    }
    pub fn moving(&self) -> bool {
        self.motion.active() || self.candidate.is_some_and(|c| c.dragged) || self.drag.is_some()
    }
    #[allow(clippy::too_many_arguments)]
    pub fn axes_event(vertical: &mut Self, horizontal: &mut Self, rect: Rect, scale: f32, v_key: u64, h_key: u64, event: &super::Event<'_>, child: bool, interact: &mut UiInteract) -> bool {
        let sideways = match *event {
            super::Event::Wheel { horizontal, .. } => horizontal,
            super::Event::Move { point, .. } => interact.pressed.is_some_and(|p| {
                if p.claimed { p.key == h_key } else { (point.x - p.start.x).abs() > 1.5 * (point.y - p.start.y).abs() }
            }),
            _ => false,
        };
        if sideways {
            let h = horizontal.event(rect, scale, h_key, event, child, interact);
            vertical.event(rect, scale, v_key, event, h, interact)
        } else {
            let v = vertical.event(rect, scale, v_key, event, child, interact);
            if matches!(event, super::Event::Move { .. } | super::Event::Wheel { .. }) { v }
            else { horizontal.event(rect, scale, h_key, event, v, interact) }
        }
    }
    fn coord(&self, p: Vec2) -> f32 { if self.horizontal { p.x } else { p.y } }
    pub fn reveal(&mut self, top: f32, extent: f32, viewport: f32) {
        if top < self.value { self.set(top); }
        else if top + extent > self.value + viewport { self.set(top + extent - viewport); }
    }
    pub fn thumb(&self, rect: Rect, scale: f32) -> Option<(Rect, Rect)> {
        if self.horizontal || self.max <= 0. || rect.height <= 0. { return None; }
        let track = Rect::new(rect.x + rect.width - 12. * scale, rect.y, 12. * scale, rect.height);
        let h = (rect.height * rect.height / (rect.height + self.max)).max(28. * scale).min(rect.height);
        Some((track, Rect::new(track.x, track.y + (track.height - h) * (self.value / self.max).clamp(0., 1.), track.width, h)))
    }
    pub fn paint(&self, layer: &mut Layer, rect: Rect, scale: f32, interact: &UiInteract, key: u64) {
        if let Some((track, thumb)) = self.thumb(rect, scale) {
            layer.above();
            let active = interact.pressed.is_some_and(|p| p.key == key) || interact.hovered.is_some_and(|(k, _)| k == key);
            let w = if active { 8. } else { 6. } * scale;
            layer.rounded_rect(Rect::new(track.x + (track.width - w) / 2., thumb.y, w, thumb.height), w / 2., color(if active { 0xa0aaba } else { 0x596575 }));
        }
    }
    pub fn bar_event(&mut self, rect: Rect, scale: f32, key: u64, event: &super::Event<'_>, interact: &mut UiInteract) -> bool {
        if let super::Event::Hover(point) = *event
            && point.is_some_and(|p| self.thumb(rect, scale).is_some_and(|(track, _)| contains(track, p)))
        {
            interact.hovered = Some((key, Cursor::Default));
            return true;
        }
        if let super::Event::Down { pointer, point, touch } = *event
            && !touch && let Some((track, thumb)) = self.thumb(rect, scale) && contains(track, point)
        {
            self.stop();
            if contains(thumb, point) { self.drag = Some((point.y - thumb.y) / thumb.height); }
            else { self.set(self.value + if point.y < thumb.y { -track.height * 0.9 } else { track.height * 0.9 }); }
            let mut p = PointerPress::new(key, pointer, point, touch, true, Instant::now());
            p.dragged = true;
            interact.pressed = Some(p);
            interact.dirty = true;
            return true;
        }
        false
    }
    pub fn event(&mut self, rect: Rect, scale: f32, key: u64, event: &super::Event<'_>, child_handled: bool, interact: &mut UiInteract) -> bool {
        let now = Instant::now();
        let old = self.value;
        let mut handled = child_handled;
        match *event {
            super::Event::Down { pointer, point, touch }
                if contains(rect, point) && interact.pressed.is_none_or(|p| p.pointer == pointer) =>
            {
                let catching = touch && self.motion.active() && interact.pressed.is_none_or(|p| !p.claimed);
                self.motion.begin_drag(-self.coord(point), now);
                self.candidate = Some(PointerPress::new(key, pointer, point, touch, catching, now));
                if catching || interact.pressed.is_none() {
                    if let Some(prev) = interact.pressed { interact.cancel_ripple(prev.key); }
                    interact.pressed = self.candidate;
                }
                handled = true;
            }
            super::Event::Move { pointer, point }
                if self.candidate.is_some_and(|c| c.pointer == pointer)
                    || interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) =>
            {
                if let Some(grab) = self.drag {
                    if let Some((track, thumb)) = self.thumb(rect, scale) {
                        self.set((point.y - track.y - grab * thumb.height) / (track.height - thumb.height).max(1.) * self.max);
                    }
                    handled = true;
                } else if let Some(mut g) = self.candidate {
                    let delta = self.coord(g.point) - self.coord(point);
                    let dist = (self.coord(g.start) - self.coord(point)).abs();
                    let owned = interact.pressed.is_some_and(|p| p.key == key);
                    let available = interact.pressed.is_none_or(|p| p.pointer == pointer && !p.claimed);
                    if g.touch { self.motion.sample(-self.coord(point), scale, now); }
                    if self.max > 0. && (g.dragged || dist > 7. * scale) && (owned || available) {
                        self.set(self.value + delta);
                        g.dragged = true;
                        g.claimed = true;
                        handled = true;
                        if let Some(prev) = interact.pressed && prev.key != key { interact.cancel_ripple(prev.key); }
                    }
                    g.point = point;
                    if g.claimed { interact.pressed = Some(g); }
                    self.candidate = Some(g);
                }
            }
            super::Event::Up { pointer, .. } => {
                if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) {
                    interact.pressed = None;
                    handled = true;
                }
                if let Some(g) = self.candidate.take().filter(|c| c.pointer == pointer) {
                    if g.touch && g.claimed && g.dragged {
                        self.motion.end_drag(now, scale);
                        interact.dirty |= self.motion.active();
                    } else {
                        self.motion.stop();
                    }
                }
                self.drag = None;
            }
            super::Event::Wheel { amount, horizontal, point, precise }
                if !child_handled && horizontal == self.horizontal && contains(rect, point) =>
            {
                if let Some(c) = self.candidate.take()
                    && interact.pressed.is_some_and(|p| p.pointer == c.pointer && (!p.claimed || p.key == key))
                {
                    interact.pressed = None;
                }
                self.drag = None;
                self.value = self.motion.scroll(self.value, self.max, amount, precise, now);
                interact.dirty |= self.motion.active() || self.value != old;
                handled = true;
            }
            _ => {}
        }
        interact.dirty |= self.value != old;
        handled
    }
}

#[derive(Clone)]
pub(in crate::app) struct ButtonHit<A> {
    pub action: A,
    pub key: u64,
    pub rect: Rect,
    pub clip: Rect,
    pub corners: [f32; 4],
    pub enabled: bool,
    pub info: Option<Info>,
}
impl<A> ButtonHit<A> {
    pub fn pill(action: A, key: u64, rect: Rect, clip: Rect, enabled: bool) -> Self {
        Self { action, key, rect, clip, corners: [rect.height * 0.5; 4], enabled, info: None }
    }
    pub fn rounded(action: A, key: u64, rect: Rect, clip: Rect, radius: f32, enabled: bool) -> Self {
        Self { action, key, rect, clip, corners: [radius; 4], enabled, info: None }
    }
    pub fn contains(&self, point: Vec2) -> bool {
        contains(self.clip, point) && contains_rounded(self.rect, self.corners, point)
    }
}

impl<A> AsRef<ButtonHit<A>> for ButtonHit<A> {
    fn as_ref(&self) -> &ButtonHit<A> { self }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn paint_button<A>(layer: &mut Layer, renderer: &mut Renderer, interact: &mut UiInteract, hit: &ButtonHit<A>, label: &str, icon: Option<(Icon, f32)>, style: ButtonStyle, scale: f32) {
    let rect = hit.rect;
    let clip = intersect(hit.clip, rect);
    if clip.width <= 0. || clip.height <= 0. { return; }
    let (bg, ink) = match style {
        ButtonStyle::Primary => (Some(0x67d4ff), 0x003546),
        ButtonStyle::Tonal => (Some(0x18212b), 0x67d4ff),
        ButtonStyle::Quiet => (None, 0x67d4ff),
        ButtonStyle::Destructive => (Some(0x402b30), 0xffb4ab),
    };
    let ink = if hit.enabled { ink } else { 0x68727e };
    layer.with_clip(hit.clip, |layer| {
        if let Some(bg) = bg {
            layer.clipped_rounded_rect(rect, hit.corners[0], color(if hit.enabled { bg } else { 0x303942 }), hit.clip);
        }
        interact.highlight(layer, hit.key, rect, hit.corners, hit.clip, hit.enabled, false);
        if let Some((icon, size)) = icon {
            let sz = size * scale;
            renderer.clipped_icon(layer, icon, Rect::new(rect.x + (rect.width - sz) / 2., rect.y + (rect.height - sz) / 2., sz, sz), ink, hit.clip);
        } else if !label.is_empty() {
            let st = sanscale::Style { chain: renderer.faces.prose[0], wrap_em: None, align: sanscale::Align::Left, line_spacing: 1. };
            if let Some(block) = renderer.text.shape_transient(label, &st) {
                let m = renderer.text.measure(block);
                let sz = (14. * scale).min((rect.width - 12. * scale).max(1.) / m.width_em().max(0.1));
                let baseline = m.line(0).map_or(m.height_em() * 0.78, |l| l.baseline_em);
                layer.draws.push(sanscale::Draw {
                    block,
                    at: Vec2::new(
                        rect.x + (rect.width - m.width_em() * sz) / 2.,
                        rect.y + rect.height / 2. - (baseline - 0.36) * sz,
                    ),
                    size: sz, color: color(ink), clip: Some(clip), ..Default::default()
                });
            }
        }
    });
}

pub(in crate::app) fn route_buttons<A: Clone, T: AsRef<ButtonHit<A>>>(items: &[T], event: &super::Event<'_>, scale: f32, interact: &mut UiInteract) -> (bool, Option<A>, Option<(Info, Rect)>) {
    match *event {
        super::Event::Hover(Some(point)) => {
            if let Some(item) = items.iter().rev().map(AsRef::as_ref).find(|b| b.contains(point)) {
                if item.enabled { interact.hovered = Some((item.key, Cursor::Pointer)); }
                return (true, None, item.info.clone().map(|info| (info, item.rect)));
            }
        }
        super::Event::Down { pointer, point, touch } => {
            if let Some(item) = items.iter().rev().map(AsRef::as_ref).find(|b| b.contains(point)) {
                if item.enabled && interact.pressed.is_none() {
                    interact.start_ripple(item.key, item.rect, point);
                    interact.pressed = Some(PointerPress::new(item.key, pointer, point, touch, false, Instant::now()));
                }
                interact.dirty = true;
                return (true, None, None);
            }
        }
        super::Event::Move { pointer, point } => {
            if let Some(p) = interact.pressed.as_mut() && p.pointer == pointer && items.iter().any(|b| b.as_ref().key == p.key) {
                p.dragged |= p.past_drag(point, scale);
                p.point = point;
                if p.dragged { let k = p.key; interact.cancel_ripple(k); }
                interact.dirty = true;
                return (true, None, None);
            }
        }
        super::Event::Up { pointer, point } => {
            if let Some(p) = interact.pressed && p.pointer == pointer
                && let Some(item) = items.iter().rev().map(AsRef::as_ref).find(|b| b.key == p.key)
            {
                interact.pressed = None;
                let clicked = item.enabled && !p.dragged && item.contains(point);
                if clicked { interact.release_ripple(item.key); } else { interact.cancel_ripple(item.key); }
                interact.dirty = true;
                if clicked && p.held() && let Some(info) = &item.info {
                    return (true, None, Some((info.clone(), item.rect)));
                }
                return (true, clicked.then(|| item.action.clone()), None);
            }
        }
        _ => {}
    }
    (false, None, None)
}

pub(in crate::app) fn held_hit<A: Clone, T: AsRef<ButtonHit<A>>>(items: &[T], interact: &UiInteract) -> Option<(A, Vec2)> {
    let p = interact.pressed.filter(|p| p.held())?;
    items.iter().rev().map(AsRef::as_ref).find(|b| b.key == p.key && b.contains(p.point)).map(|b| (b.action.clone(), p.point))
}

pub(in crate::app) fn context_hit<A: Clone, T: AsRef<ButtonHit<A>>>(items: &[T], event: &super::Event<'_>, interact: &UiInteract) -> Option<(A, Vec2)> {
    let point = match *event {
        super::Event::Context(point) => point,
        super::Event::Up { .. } => return held_hit(items, interact),
        _ => return None,
    };
    items.iter().rev().map(AsRef::as_ref).find(|b| b.contains(point)).map(|b| (b.action.clone(), point))
}

pub(in crate::app) fn paint_field_box(layer: &mut Layer, rect: Rect, focused: bool, scale: f32) {
    let edge = if focused { 2. * scale } else { scale };
    layer.rounded_rect(rect, 4. * scale, color(if focused { 0x67d4ff } else { 0x526170 }));
    layer.rounded_rect(Rect::new(rect.x + edge, rect.y + edge, rect.width - 2. * edge, rect.height - 2. * edge), 3. * scale, color(0x0e141b));
}

#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn paint_editor(layer: &mut Layer, renderer: &mut Renderer, editor: &mut Editor, rect: Rect, clip: Rect, size: f32, focused: bool, placeholder: &str, decorated: bool, mobile: bool) {
    let visible = intersect(rect, clip);
    if visible.width <= 0. || visible.height <= 0. { editor.offscreen(rect, size, false); return; }
    layer.with_clip(clip, |layer| {
        editor.draw(renderer, layer, rect, size, focused, false, placeholder, decorated);
        if mobile && focused { editor.draw_selection_handles(&renderer.text, layer); }
    });
}

pub(in crate::app) fn update_editor(editor: &mut Editor, field: Field, enabled: bool, dt: f32, model: &Controller, ui: &mut Ui, services: &mut Services) {
    let (interact, renderer) = (&mut ui.interact, &mut services.renderer);
    let key = key_of(&field);
    let press = interact.pressed.filter(|p| p.key == key);
    if interact.pressed.is_none()
        || (press.is_some() && interact.selection_drag.is_some_and(|(id, _)| id != editor.native_id()))
    {
        interact.selection_drag = None;
    }
    let dragging_selection = interact.selection_drag.is_some_and(|(id, _)| id == editor.native_id());
    if let Some(p) = press.filter(|p| ui.mobile && !p.claimed && p.held() && enabled) {
        editor.hit(&mut renderer.text, renderer.faces.prose[0], p.point, false);
        editor.select_word();
        if let Some(caret) = editor.ime_rect(&renderer.text) {
            interact.selection_drag = Some((editor.native_id(), Vec2::new(p.point.x - caret.x, p.point.y - caret.y - caret.height / 2.)));
            interact.focus = Some(field);
            if let Some(pr) = interact.pressed.as_mut() { pr.claimed = true; pr.dragged = true; }
            services.platform.push(PlatformAction::Haptic);
            interact.dirty = true;
            ui.focus_native(model, field, editor.native_id());
            return;
        }
    }
    if let Some(p) = press.filter(|p| p.dragged && (!p.touch || dragging_selection)) {
        let point = interact.selection_drag
            .filter(|(id, _)| *id == editor.native_id())
            .map_or(p.point, |(_, o)| Vec2::new(p.point.x - o.x, p.point.y - o.y));
        interact.dirty |= editor.drag_scroll(&mut renderer.text, renderer.faces.prose[0], point, dt);
    }
    if enabled { interact.dirty |= editor.update_scroll(&mut renderer.text, renderer.faces.prose[0], dt, ui.scale); }
    else { editor.stop_scrolling(); }
}

/// Returns `(handled, edited)`.
#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn route_editor(editor: &mut Editor, field: Field, rect: Rect, clip: Rect, enabled: bool, event: &super::Event<'_>, model: &Controller, ui: &mut Ui, services: &mut Services) -> (bool, bool) {
    let (scale, mobile, pointer_shift, input_serial) = (ui.scale, ui.mobile, ui.pointer_shift, ui.input_serial);
    let (interact, renderer) = (&mut ui.interact, &mut services.renderer);
    let key = key_of(&field);
    let inside = |p: Vec2| contains(clip, p) && contains(rect, p);
    let press = interact.pressed.filter(|p| p.key == key);
    let focused = interact.focus == Some(field);
    if interact.pressed.is_none()
        || (press.is_some() && interact.selection_drag.is_some_and(|(id, _)| id != editor.native_id()))
    {
        interact.selection_drag = None;
    }
    let dragging_selection = interact.selection_drag.is_some_and(|(id, _)| id == editor.native_id());
    let now = Instant::now();
    if let super::Event::Down { point, .. } = *event && enabled && inside(point) { editor.begin_scroll(point, now); }
    if matches!(*event, super::Event::Up { pointer, .. } if press.is_some_and(|p| p.pointer == pointer && p.touch && p.dragged && p.claimed)) && !dragging_selection {
        editor.end_scroll(now, scale);
        interact.dirty = true;
    }
    let before = editor.value.clone();
    match *event {
        super::Event::Hover(Some(point)) if inside(point) => {
            if enabled { interact.hovered = Some((key, Cursor::Text)); }
            return (true, false);
        }
        super::Event::Up { pointer, .. } if press.is_some_and(|p| p.pointer == pointer) && dragging_selection => {
            interact.selection_drag = None;
            interact.pressed = None;
            services.platform.push(PlatformAction::InputMenu);
            interact.dirty = true;
            return (true, false);
        }
        super::Event::Down { pointer, point, touch: true }
            if enabled && mobile && focused && interact.pressed.is_none() && contains(clip, point)
                && let Some(offset) = editor.grab_selection_handle(&renderer.text, point) =>
        {
            interact.selection_drag = Some((editor.native_id(), offset));
            let mut p = PointerPress::new(key, pointer, point, true, true, now);
            p.dragged = true;
            interact.pressed = Some(p);
            interact.dirty = true;
            return (true, false);
        }
        super::Event::Down { pointer, point, touch } if inside(point) => {
            if enabled && interact.pressed.is_none() {
                if !touch {
                    let clicks = if pointer_shift { interact.clicks.last = None; 1 }
                        else { interact.clicks.press(editor.native_id(), input_serial, point, scale, now) };
                    editor.mouse_down(&mut renderer.text, renderer.faces.prose[0], point, clicks, focused && pointer_shift);
                    interact.focus = Some(field);
                }
                interact.pressed = Some(PointerPress::new(key, pointer, point, touch, !touch, now));
            }
            interact.dirty = true;
            return (true, false);
        }
        super::Event::Move { pointer, point } if press.is_some_and(|p| p.pointer == pointer) => {
            let p = press.unwrap();
            if p.touch && let Some((_, o)) = interact.selection_drag.filter(|(id, _)| *id == editor.native_id()) {
                if let Some(pr) = interact.pressed.as_mut() { pr.point = point; }
                editor.hit(&mut renderer.text, renderer.faces.prose[0], Vec2::new(point.x - o.x, point.y - o.y), true);
            } else if p.touch {
                let dx = (point.x - p.start.x).abs();
                let dy = (point.y - p.start.y).abs();
                if !p.claimed && p.past_drag(point, scale) {
                    let wants_editor_scroll = if editor.single_line {
                        dx > dy * 1.25 && editor.can_scroll_axis(&renderer.text, true)
                    } else {
                        dy >= dx && editor.can_scroll_axis(&renderer.text, false)
                    };
                    if !wants_editor_scroll {
                        editor.stop_scrolling();
                        if let Some(pr) = interact.pressed.as_mut() {
                            pr.dragged = true;
                            pr.point = point;
                        }
                        return (false, false);
                    }
                }
                if p.claimed || p.past_drag(point, scale) {
                    interact.clicks.last = None;
                    editor.sample_scroll(point, scale, now);
                    if let Some(pr) = interact.pressed.as_mut() { pr.dragged = true; pr.claimed = true; pr.point = point; }
                    let amount = if editor.single_line { p.point.x - point.x } else { p.point.y - point.y };
                    editor.wheel(&mut renderer.text, renderer.faces.prose[0], amount, false);
                }
            } else {
                if p.dragged || p.past_drag(point, scale) {
                    interact.clicks.last = None;
                    if let Some(pr) = interact.pressed.as_mut() { pr.dragged = true; }
                }
                if let Some(pr) = interact.pressed.as_mut() { pr.point = point; }
                editor.mouse_drag(&mut renderer.text, renderer.faces.prose[0], point);
            }
            interact.dirty = true;
            return (true, false);
        }
        super::Event::Up { pointer, point } if press.is_some_and(|p| p.pointer == pointer) => {
            let p = interact.pressed.take().unwrap();
            let mut focus_native = false;
            if enabled && !p.dragged && inside(point) && (p.touch || mobile) {
                interact.focus = Some(field);
                if p.held() {
                    editor.hit(&mut renderer.text, renderer.faces.prose[0], point, false);
                    editor.select_word();
                    services.platform.push(PlatformAction::InputMenu);
                } else {
                    let clicks = interact.clicks.press(editor.native_id(), input_serial, point, scale * 4., now);
                    editor.mouse_down(&mut renderer.text, renderer.faces.prose[0], point, clicks, false);
                    if clicks >= 2 {
                        services.platform.push(PlatformAction::InputMenu);
                    }
                }
                focus_native = true;
            }
            interact.dirty = true;
            if focus_native { ui.focus_native(model, field, editor.native_id()); }
            return (true, false);
        }
        super::Event::Wheel { amount, horizontal, point, precise } if inside(point) => {
            if !editor.single_line || horizontal {
                let scrolled = editor.scroll_input(&mut renderer.text, renderer.faces.prose[0], amount, horizontal, precise);
                interact.dirty |= scrolled;
                return (scrolled, false);
            }
        }
        super::Event::Preedit(text, cursor) if focused => { editor.preedit(text.into(), cursor); interact.dirty = true; return (true, false); }
        super::Event::Text(text) if focused && enabled => { editor.replace(text); interact.dirty = true; return (true, editor.value != before); }
        super::Event::PasteField { field: owner, text } if owner == field && enabled => { editor.replace(text); interact.dirty = true; return (true, editor.value != before); }
        super::Event::Key { key: k, ctrl, shift } if focused && enabled => {
            let mut want_paste = false;
            if editor.composing() {
                if k == "Escape" { editor.preedit(String::new(), None); }
            } else if ctrl && k.eq_ignore_ascii_case("v") {
                want_paste = true;
            } else if ctrl && (k.eq_ignore_ascii_case("c") || k.eq_ignore_ascii_case("x")) {
                services.platform.push(PlatformAction::Copy(editor.selected().into()));
                if k.eq_ignore_ascii_case("x") { editor.replace(""); }
            } else {
                editor.key(&mut renderer.text, renderer.faces.prose[0], k, ctrl, shift);
            }
            interact.dirty = true;
            if want_paste { ui.request_paste(model, field, &mut services.platform); }
            return (true, editor.value != before);
        }
        _ => {}
    }
    (false, false)
}

pub(in crate::app) fn route_tab(fields: &[Field], shift: bool, composing: bool, interact: &mut UiInteract) -> bool {
    if !composing && !fields.is_empty() {
        let cur = fields.iter().position(|f| Some(*f) == interact.focus);
        let next = if shift { cur.map_or(fields.len() - 1, |i| (i + fields.len() - 1) % fields.len()) }
            else { cur.map_or(0, |i| (i + 1) % fields.len()) };
        interact.focus = Some(fields[next]);
        interact.dirty = true;
    }
    true
}

#[cfg(test)]
#[path = "../../../tests/unit/app/ui/controls.rs"]
mod tests;
