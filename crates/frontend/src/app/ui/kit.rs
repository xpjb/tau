//! Stateless paint + route helpers, plain Scroll, and centralized ripple/interaction state.
use crate::{
    app::{Info, PlatformAction, Ripple},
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
    CodeSearch,
    SettingsUrl,
    SettingsModels,
    SettingsModelSearch,
    SettingsCatalogProvider,
    SettingsDaemon(usize),
    TopicName,
    TopicPrompt,
    OperationValue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum Cursor {
    Default,
    Pointer,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum ButtonStyle {
    Primary,
    Tonal,
    Quiet,
    Destructive,
}

pub(in crate::app) fn key_of<T: Hash>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

pub(in crate::app) fn key_pair<A: Hash, B: Hash>(a: &A, b: &B) -> u64 {
    let mut hasher = DefaultHasher::new();
    a.hash(&mut hasher);
    b.hash(&mut hasher);
    hasher.finish()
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
            Some((id, previous, at, pos, count))
                if id == owner
                    && previous.wrapping_add(1) == serial
                    && now.saturating_duration_since(at).as_millis() < 400
                    && (point.x - pos.x).abs() + (point.y - pos.y).abs() < 6. * scale =>
            {
                count + 1
            }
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
        if let Some(active) = self.ripples.iter_mut().find(|r| r.key == key) {
            active.ripple.release();
        }
        self.dirty = true;
    }
    pub fn cancel_ripple(&mut self, key: u64) {
        let before = self.ripples.len();
        self.ripples.retain(|r| r.key != key);
        self.dirty |= self.ripples.len() != before;
    }
    pub fn highlight(
        &mut self,
        layer: &mut Layer,
        key: u64,
        rect: Rect,
        corners: [f32; 4],
        clip: Rect,
        enabled: bool,
        pinned: bool,
    ) {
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
            if !keep {
                self.ripples.retain(|r| r.key != key);
            }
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
        if self.ripples.iter().any(|r| r.ripple.animating(now)) {
            self.dirty = true;
        }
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
        Self {
            value: 0.,
            max: 0.,
            motion: ScrollMotion::default(),
            horizontal,
            candidate: None,
            drag: None,
        }
    }
    pub fn update(&mut self, dt: f32, scale: f32) -> bool {
        let old = self.value;
        let active = self.motion.active();
        if self.candidate.is_none() {
            self.value = self.motion.advance(self.value, self.max, dt, scale, Instant::now());
        }
        active || self.value != old
    }
    pub fn stop(&mut self) {
        self.motion.stop();
        self.candidate = None;
        self.drag = None;
    }
    pub fn set(&mut self, value: f32) {
        self.value = value.clamp(0., self.max);
    }
    pub fn clamp_max(&mut self, max: f32) {
        self.max = max.max(0.);
        self.value = self.value.clamp(0., self.max);
    }
    pub fn shift_wheel(&mut self, delta: f32) {
        if let Some((target, _)) = &mut self.motion.wheel {
            *target = (*target + delta).clamp(0., self.max);
        }
    }
    pub fn moving(&self) -> bool {
        self.motion.active() || self.candidate.is_some_and(|c| c.dragged) || self.drag.is_some()
    }
    #[allow(clippy::too_many_arguments)]
    pub fn axes_event(
        vertical: &mut Self,
        horizontal: &mut Self,
        rect: Rect,
        scale: f32,
        v_key: u64,
        h_key: u64,
        event: &super::Event<'_>,
        child: bool,
        interact: &mut UiInteract,
    ) -> bool {
        let sideways = match *event {
            super::Event::Wheel { horizontal, .. } => horizontal,
            super::Event::Move { point, .. } => interact.pressed.is_some_and(|p| {
                if p.claimed {
                    p.key == h_key
                } else {
                    (point.x - p.start.x).abs() > 1.5 * (point.y - p.start.y).abs()
                }
            }),
            _ => false,
        };
        if sideways {
            let handled = horizontal.event(rect, scale, h_key, event, child, interact);
            vertical.event(rect, scale, v_key, event, handled, interact)
        } else {
            let handled = vertical.event(rect, scale, v_key, event, child, interact);
            if matches!(event, super::Event::Move { .. } | super::Event::Wheel { .. }) {
                handled
            } else {
                horizontal.event(rect, scale, h_key, event, handled, interact)
            }
        }
    }
    fn coord(&self, p: Vec2) -> f32 {
        if self.horizontal { p.x } else { p.y }
    }
    pub fn thumb(&self, rect: Rect, scale: f32) -> Option<(Rect, Rect)> {
        if self.horizontal || self.max <= 0. || rect.height <= 0. {
            return None;
        }
        let track = Rect::new(rect.x + rect.width - 12. * scale, rect.y, 12. * scale, rect.height);
        let h = (rect.height * rect.height / (rect.height + self.max)).max(28. * scale).min(rect.height);
        Some((
            track,
            Rect::new(track.x, track.y + (track.height - h) * (self.value / self.max).clamp(0., 1.), track.width, h),
        ))
    }
    pub fn paint(&self, layer: &mut Layer, rect: Rect, scale: f32, interact: &UiInteract, key: u64) {
        if let Some((track, thumb)) = self.thumb(rect, scale) {
            layer.above();
            let active = interact.pressed.is_some_and(|p| p.key == key)
                || interact.hovered.is_some_and(|(k, _)| k == key);
            let w = if active { 8. } else { 6. } * scale;
            layer.rounded_rect(
                Rect::new(track.x + (track.width - w) / 2., thumb.y, w, thumb.height),
                w / 2.,
                color(if active { 0xa0aaba } else { 0x596575 }),
            );
        }
    }
    pub fn bar_event(
        &mut self,
        rect: Rect,
        scale: f32,
        key: u64,
        event: &super::Event<'_>,
        interact: &mut UiInteract,
    ) -> bool {
        if let super::Event::Hover(point) = *event {
            if point.is_some_and(|p| self.thumb(rect, scale).is_some_and(|(track, _)| contains(track, p))) {
                interact.hovered = Some((key, Cursor::Default));
                return true;
            }
        }
        if let super::Event::Down { pointer, point, touch } = *event
            && !touch
            && let Some((track, thumb)) = self.thumb(rect, scale)
            && contains(track, point)
        {
            self.stop();
            if contains(thumb, point) {
                self.drag = Some((point.y - thumb.y) / thumb.height);
            } else {
                self.set(self.value + if point.y < thumb.y { -track.height * 0.9 } else { track.height * 0.9 });
            }
            interact.pressed = Some(PointerPress {
                key,
                pointer,
                start: point,
                point,
                touch,
                dragged: true,
                claimed: true,
                started: Instant::now(),
            });
            interact.dirty = true;
            return true;
        }
        false
    }
    pub fn event(
        &mut self,
        rect: Rect,
        scale: f32,
        key: u64,
        event: &super::Event<'_>,
        child_handled: bool,
        interact: &mut UiInteract,
    ) -> bool {
        let now = Instant::now();
        let old = self.value;
        let mut handled = child_handled;
        match *event {
            super::Event::Down { pointer, point, touch }
                if contains(rect, point) && interact.pressed.is_none_or(|p| p.pointer == pointer) =>
            {
                let catching = touch && self.motion.active() && interact.pressed.is_none_or(|p| !p.claimed);
                self.motion.begin_drag(-self.coord(point), now);
                self.candidate = Some(PointerPress {
                    key,
                    pointer,
                    start: point,
                    point,
                    touch,
                    dragged: false,
                    claimed: catching,
                    started: now,
                });
                if catching || interact.pressed.is_none() {
                    if let Some(prev) = interact.pressed {
                        interact.cancel_ripple(prev.key);
                    }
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
                        self.set(
                            (point.y - track.y - grab * thumb.height)
                                / (track.height - thumb.height).max(1.)
                                * self.max,
                        );
                    }
                    handled = true;
                } else if let Some(mut gesture) = self.candidate {
                    let delta = self.coord(gesture.point) - self.coord(point);
                    let distance = (self.coord(gesture.start) - self.coord(point)).abs();
                    let owned = interact.pressed.is_some_and(|p| p.key == key);
                    let available = interact.pressed.is_none_or(|p| p.pointer == pointer && !p.claimed);
                    if gesture.touch {
                        self.motion.sample(-self.coord(point), scale, now);
                    }
                    if self.max > 0. && (gesture.dragged || distance > 7. * scale) && (owned || available) {
                        self.set(self.value + delta);
                        gesture.dragged = true;
                        gesture.claimed = true;
                        handled = true;
                        if let Some(prev) = interact.pressed
                            && prev.key != key
                        {
                            interact.cancel_ripple(prev.key);
                        }
                    }
                    gesture.point = point;
                    if gesture.claimed {
                        interact.pressed = Some(gesture);
                    }
                    self.candidate = Some(gesture);
                }
            }
            super::Event::Up { pointer, .. } => {
                if interact.pressed.is_some_and(|p| p.key == key && p.pointer == pointer) {
                    interact.pressed = None;
                    handled = true;
                }
                if let Some(gesture) = self.candidate.filter(|c| c.pointer == pointer) {
                    if gesture.touch && gesture.claimed && gesture.dragged {
                        self.motion.end_drag(now, scale);
                        interact.dirty |= self.motion.active();
                    } else {
                        self.motion.stop();
                    }
                    self.candidate = None;
                }
                self.drag = None;
            }
            super::Event::Wheel { amount, horizontal, point, precise }
                if !child_handled && horizontal == self.horizontal && contains(rect, point) =>
            {
                if let Some(candidate) = self.candidate.take()
                    && interact.pressed.is_some_and(|p| p.pointer == candidate.pointer && (!p.claimed || p.key == key))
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

#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn paint_button<A>(
    layer: &mut Layer,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    hit: &ButtonHit<A>,
    label: &str,
    icon: Option<(Icon, f32)>,
    style: ButtonStyle,
    scale: f32,
) {
    let rect = hit.rect;
    let clip = intersect(hit.clip, rect);
    if clip.width <= 0. || clip.height <= 0. {
        return;
    }
    let (background, ink) = match style {
        ButtonStyle::Primary => (Some(0x67d4ff), 0x003546),
        ButtonStyle::Tonal => (Some(0x18212b), 0x67d4ff),
        ButtonStyle::Quiet => (None, 0x67d4ff),
        ButtonStyle::Destructive => (Some(0x402b30), 0xffb4ab),
    };
    let enabled = hit.enabled;
    layer.with_clip(hit.clip, |layer| {
        if let Some(bg) = background {
            layer.clipped_rounded_rect(rect, hit.corners[0], color(if enabled { bg } else { 0x303942 }), hit.clip);
        }
        interact.highlight(layer, hit.key, rect, hit.corners, hit.clip, enabled, false);
        if let Some((icon, size)) = icon {
            let size = size * scale;
            renderer.clipped_icon(
                layer,
                icon,
                Rect::new(rect.x + (rect.width - size) / 2., rect.y + (rect.height - size) / 2., size, size),
                if enabled { ink } else { 0x68727e },
                hit.clip,
            );
        } else {
            let style = sanscale::Style {
                chain: renderer.faces.prose[0],
                wrap_em: None,
                align: sanscale::Align::Left,
                line_spacing: 1.,
            };
            if let Some(block) = renderer.text.shape_transient(label, &style) {
                let layout = renderer.text.measure(block);
                let size = (if label.chars().count() == 1 { 20. } else { 14. } * scale)
                    .min((rect.width - 12. * scale).max(1.) / layout.width_em().max(1.));
                layer.draws.push(sanscale::Draw {
                    block,
                    at: Vec2::new(
                        rect.x + (rect.width - layout.width_em() * size) / 2.,
                        rect.y + (rect.height - layout.height_em() * size) / 2.,
                    ),
                    size,
                    color: color(if enabled { ink } else { 0x68727e }),
                    clip: Some(clip),
                    ..Default::default()
                });
            }
        }
    });
}

pub(in crate::app) fn route_buttons<A: Clone>(
    items: &[ButtonHit<A>],
    event: &super::Event<'_>,
    scale: f32,
    interact: &mut UiInteract,
) -> (bool, Option<A>, Option<(Info, Rect)>) {
    match *event {
        super::Event::Hover(Some(point)) => {
            if let Some(item) = items.iter().rev().find(|b| b.contains(point)) {
                if item.enabled {
                    interact.hovered = Some((item.key, Cursor::Pointer));
                }
                return (true, None, item.info.clone().map(|info| (info, item.rect)));
            }
            (false, None, None)
        }
        super::Event::Down { pointer, point, touch } => {
            if let Some(item) = items.iter().rev().find(|b| b.contains(point)) {
                if item.enabled && interact.pressed.is_none() {
                    interact.start_ripple(item.key, item.rect, point);
                    interact.pressed = Some(PointerPress {
                        key: item.key,
                        pointer,
                        start: point,
                        point,
                        touch,
                        dragged: false,
                        claimed: false,
                        started: Instant::now(),
                    });
                }
                interact.dirty = true;
                return (true, None, None);
            }
            (false, None, None)
        }
        super::Event::Move { pointer, point } => {
            if let Some(press) = interact.pressed.as_mut()
                && press.pointer == pointer
                && items.iter().any(|b| b.key == press.key)
            {
                press.dragged |= (point.x - press.start.x).abs() + (point.y - press.start.y).abs() > 7. * scale;
                press.point = point;
                if press.dragged {
                    let k = press.key;
                    interact.cancel_ripple(k);
                }
                interact.dirty = true;
                return (true, None, None);
            }
            (false, None, None)
        }
        super::Event::Up { pointer, point } => {
            if let Some(press) = interact.pressed
                && press.pointer == pointer
                && let Some(item) = items.iter().rev().find(|b| b.key == press.key)
            {
                interact.pressed = None;
                let clicked = item.enabled && !press.dragged && item.contains(point);
                if clicked {
                    interact.release_ripple(item.key);
                } else {
                    interact.cancel_ripple(item.key);
                }
                interact.dirty = true;
                if clicked
                    && press.touch
                    && press.started.elapsed().as_millis() >= 450
                    && let Some(info) = &item.info
                {
                    return (true, None, Some((info.clone(), item.rect)));
                }
                return (true, clicked.then(|| item.action.clone()), None);
            }
            (false, None, None)
        }
        _ => (false, None, None),
    }
}

pub(in crate::app) fn held_hit<A: Clone>(items: &[ButtonHit<A>], interact: &UiInteract) -> Option<(A, Vec2)> {
    let press = interact.pressed.filter(|p| p.touch && !p.dragged && p.started.elapsed().as_millis() >= 450)?;
    items.iter().rev().find(|b| b.key == press.key && b.contains(press.point)).map(|b| (b.action.clone(), press.point))
}

pub(in crate::app) fn context_hit<A: Clone>(
    items: &[ButtonHit<A>],
    event: &super::Event<'_>,
    interact: &UiInteract,
) -> Option<(A, Vec2)> {
    let point = match *event {
        super::Event::Context(point) => point,
        super::Event::Up { .. } => return held_hit(items, interact),
        _ => return None,
    };
    items.iter().rev().find(|b| b.contains(point)).map(|b| (b.action.clone(), point))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn paint_editor(
    layer: &mut Layer,
    renderer: &mut Renderer,
    editor: &mut Editor,
    rect: Rect,
    clip: Rect,
    size: f32,
    focused: bool,
    secret: bool,
    placeholder: &str,
    decorated: bool,
    mobile: bool,
) {
    let visible = intersect(rect, clip);
    if visible.width <= 0. || visible.height <= 0. {
        editor.hide();
        return;
    }
    layer.with_clip(clip, |layer| {
        editor.draw(renderer, layer, rect, size, focused, secret, placeholder, decorated);
        if mobile && focused {
            editor.draw_selection_handles(&renderer.text, layer);
        }
    });
}

pub(in crate::app) fn update_editor(
    editor: &mut Editor,
    field: Field,
    enabled: bool,
    dt: f32,
    scale: f32,
    mobile: bool,
    interact: &mut UiInteract,
    renderer: &mut Renderer,
    platform: &mut Vec<PlatformAction>,
) -> bool {
    let mut native_focus = false;
    let key = key_of(&field);
    let press = interact.pressed.filter(|p| p.key == key);
    if press.is_none() || interact.selection_drag.is_some_and(|(id, _)| id != editor.native_id()) {
        interact.selection_drag = None;
    }
    if let Some(p) = press.filter(|p| mobile && p.touch && !p.dragged && !p.claimed && p.started.elapsed().as_millis() >= 450 && enabled) {
        editor.hit(&mut renderer.text, renderer.faces.prose[0], p.point, false);
        editor.select_word();
        if let Some(caret) = editor.ime_rect(&renderer.text) {
            interact.selection_drag = Some((editor.native_id(), Vec2::new(p.point.x - caret.x, p.point.y - caret.y - caret.height / 2.)));
            interact.focus = Some(field);
            native_focus = true;
            if let Some(pr) = interact.pressed.as_mut() {
                pr.claimed = true;
                pr.dragged = true;
            }
            platform.push(PlatformAction::Haptic);
            interact.dirty = true;
            return native_focus;
        }
    }
    if let Some(p) = press.filter(|p| p.dragged && (!p.touch || interact.selection_drag.is_some())) {
        let point = interact.selection_drag.map_or(p.point, |(_, offset)| Vec2::new(p.point.x - offset.x, p.point.y - offset.y));
        interact.dirty |= editor.drag_scroll(&mut renderer.text, renderer.faces.prose[0], point, dt);
    }
    if enabled {
        interact.dirty |= editor.update_scroll(&mut renderer.text, renderer.faces.prose[0], dt, scale);
    } else {
        editor.stop_scrolling();
    }
    native_focus
}

pub(in crate::app) struct EditorOutcome {
    pub handled: bool,
    pub edited: bool,
    pub focus_native: Option<(Field, u64)>,
    pub request_paste: Option<Field>,
}

#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn route_editor(
    editor: &mut Editor,
    field: Field,
    rect: Rect,
    clip: Rect,
    enabled: bool,
    event: &super::Event<'_>,
    scale: f32,
    mobile: bool,
    pointer_shift: bool,
    input_serial: u64,
    interact: &mut UiInteract,
    renderer: &mut Renderer,
    platform: &mut Vec<PlatformAction>,
) -> EditorOutcome {
    let mut out = EditorOutcome { handled: false, edited: false, focus_native: None, request_paste: None };
    let key = key_of(&field);
    let inside = |p: Vec2| contains(clip, p) && contains(rect, p);
    let press = interact.pressed.filter(|p| p.key == key);
    let focused = interact.focus == Some(field);
    if press.is_none() || interact.selection_drag.is_some_and(|(id, _)| id != editor.native_id()) {
        interact.selection_drag = None;
    }
    let now = Instant::now();
    if let super::Event::Down { point, .. } = *event
        && enabled
        && inside(point)
    {
        editor.begin_scroll(point, now);
    }
    if matches!(*event, super::Event::Up { pointer, .. } if press.is_some_and(|p| p.pointer == pointer && p.touch && p.dragged))
        && interact.selection_drag.is_none()
    {
        editor.end_scroll(now, scale);
        interact.dirty = true;
    }
    let before = editor.value.clone();
    match *event {
        super::Event::Hover(Some(point)) if inside(point) => {
            if enabled {
                interact.hovered = Some((key, Cursor::Text));
            }
            out.handled = true;
            return out;
        }
        super::Event::Down { pointer, point, touch: true }
            if mobile && focused && enabled && inside(point) && interact.pressed.is_none() =>
        {
            if let Some(offset) = editor.grab_selection_handle(&renderer.text, point) {
                interact.selection_drag = Some((editor.native_id(), offset));
                interact.pressed = Some(PointerPress {
                    key,
                    pointer,
                    start: point,
                    point,
                    touch: true,
                    dragged: true,
                    claimed: true,
                    started: now,
                });
                interact.dirty = true;
                out.handled = true;
                return out;
            }
        }
        super::Event::Up { pointer, .. } if press.is_some_and(|p| p.pointer == pointer) && interact.selection_drag.is_some() => {
            interact.selection_drag = None;
            interact.pressed = None;
            platform.push(PlatformAction::InputMenu);
            interact.dirty = true;
            out.handled = true;
            return out;
        }
        super::Event::Down { pointer, point, touch } if inside(point) => {
            if enabled && interact.pressed.is_none() {
                if !touch {
                    let clicks = if pointer_shift {
                        interact.clicks.last = None;
                        1
                    } else {
                        interact.clicks.press(editor.native_id(), input_serial, point, scale, now)
                    };
                    editor.mouse_down(&mut renderer.text, renderer.faces.prose[0], point, clicks, focused && pointer_shift);
                    interact.focus = Some(field);
                }
                interact.pressed = Some(PointerPress {
                    key,
                    pointer,
                    start: point,
                    point,
                    touch,
                    dragged: false,
                    claimed: !touch,
                    started: now,
                });
            }
            interact.dirty = true;
            out.handled = true;
            return out;
        }
        super::Event::Move { pointer, point } if press.is_some_and(|p| p.pointer == pointer) => {
            let p = press.unwrap();
            if p.touch && let Some((_, offset)) = interact.selection_drag {
                editor.hit(&mut renderer.text, renderer.faces.prose[0], Vec2::new(point.x - offset.x, point.y - offset.y), true);
            } else if p.touch {
                editor.sample_scroll(point, scale, now);
                let moved = (point.x - p.start.x).abs() + (point.y - p.start.y).abs() > 7. * scale;
                if p.dragged || moved {
                    if let Some(pr) = interact.pressed.as_mut() {
                        pr.dragged = true;
                        pr.claimed = true;
                        pr.point = point;
                    }
                    let amount = if editor.single_line { p.point.x - point.x } else { p.point.y - point.y };
                    editor.wheel(&mut renderer.text, renderer.faces.prose[0], amount, false);
                }
            } else {
                let moved = (point.x - p.start.x).abs() + (point.y - p.start.y).abs() > 7. * scale;
                if p.dragged || moved {
                    interact.clicks.last = None;
                    if let Some(pr) = interact.pressed.as_mut() {
                        pr.dragged = true;
                    }
                }
                if let Some(pr) = interact.pressed.as_mut() {
                    pr.point = point;
                }
                editor.mouse_drag(&mut renderer.text, renderer.faces.prose[0], point);
            }
            interact.dirty = true;
            out.handled = true;
            return out;
        }
        super::Event::Up { pointer, point } if press.is_some_and(|p| p.pointer == pointer) => {
            let p = interact.pressed.take().unwrap();
            if enabled && !p.dragged && inside(point) && mobile {
                interact.focus = Some(field);
                editor.hit(&mut renderer.text, renderer.faces.prose[0], point, false);
                if p.started.elapsed().as_millis() >= 450 {
                    editor.select_word();
                    platform.push(PlatformAction::InputMenu);
                }
                out.focus_native = Some((field, editor.native_id()));
            }
            interact.dirty = true;
            out.handled = true;
            return out;
        }
        super::Event::Wheel { amount, horizontal, point, precise } if inside(point) => {
            if !editor.single_line || horizontal {
                let scrolled = editor.scroll_input(&mut renderer.text, renderer.faces.prose[0], amount, horizontal, precise);
                interact.dirty |= scrolled;
                out.handled = scrolled;
                return out;
            }
            return out;
        }
        super::Event::Preedit(text, cursor) if focused => {
            editor.preedit(text.into(), cursor);
            interact.dirty = true;
            out.handled = true;
            return out;
        }
        super::Event::Text(text) if focused && enabled => {
            editor.replace(text);
            interact.dirty = true;
            out.handled = true;
            out.edited = editor.value != before;
            return out;
        }
        super::Event::PasteField { field: owner, text } if owner == field && enabled => {
            editor.replace(text);
            interact.dirty = true;
            out.handled = true;
            out.edited = editor.value != before;
            return out;
        }
        super::Event::Key { key: k, ctrl, shift } if focused && enabled => {
            if editor.composing() {
                if k == "Escape" {
                    editor.preedit(String::new(), None);
                }
            } else if ctrl && k.eq_ignore_ascii_case("v") {
                out.request_paste = Some(field);
            } else if ctrl && (k.eq_ignore_ascii_case("c") || k.eq_ignore_ascii_case("x")) {
                platform.push(PlatformAction::Copy(editor.selected().into()));
                if k.eq_ignore_ascii_case("x") {
                    editor.replace("");
                }
            } else {
                editor.key(&mut renderer.text, renderer.faces.prose[0], k, ctrl, shift);
            }
            interact.dirty = true;
            out.handled = true;
            out.edited = editor.value != before;
            return out;
        }
        _ => {}
    }
    out
}

pub(in crate::app) fn route_tab(fields: &[Field], shift: bool, composing: bool, interact: &mut UiInteract) -> bool {
    if composing {
        return true;
    }
    if !fields.is_empty() {
        let current = fields.iter().position(|f| Some(*f) == interact.focus);
        let next = if shift {
            current.map_or(fields.len() - 1, |i| (i + fields.len() - 1) % fields.len())
        } else {
            current.map_or(0, |i| (i + 1) % fields.len())
        };
        interact.focus = Some(fields[next]);
        interact.dirty = true;
    }
    true
}

#[cfg(test)]
#[path = "../../../tests/unit/app/ui/controls.rs"]
mod tests;
