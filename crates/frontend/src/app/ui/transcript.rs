use super::composer::quick_models_height;
use super::kit::{Cursor, PointerPress, Scroll, key_of, key_pair};
use super::message_row::{ItemId, is_detail, item_anchor, measure_item};
use super::{Event, Menu, ModalSpec, Operation};
use crate::{
    app::{App, Autoscroll, Info, PlatformAction, attachments},
    feed::MessageId,
    render::{Layer, color, contains},
    store::Position,
};
use sanscale::Rect;
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};
mod cache;
mod minimap;

pub(super) fn minimap_strip_width(viewport_width: f32, scale: f32) -> f32 {
    minimap::strip_width(viewport_width, scale)
}

pub(super) fn transcript_columns(viewport: Rect, s: f32) -> (f32, f32) {
    let map_w = minimap::strip_width(viewport.width, s);
    let gap = 8. * s;
    let left_pad = 12. * s;
    let right_limit = viewport.x + viewport.width - map_w - gap;
    let max_w = (right_limit - (viewport.x + left_pad)).max(160. * s);
    let width = max_w.min(900. * s);
    let centered_x = viewport.x + (viewport.width - width) / 2.;
    let x = centered_x.min(right_limit - width).max(viewport.x + left_pad);
    (x, width)
}

pub(super) fn row_corners(placed: &[Placed], index: usize, s: f32) -> [f32; 4] {
    let sender = placed[index].sender;
    let upper = if index > 0 && placed[index - 1].sender == sender { 0. } else { 12. * s };
    let lower = if placed.get(index + 1).is_some_and(|next| next.sender == sender) { 0. } else { 12. * s };
    [upper, upper, lower, lower]
}

fn row_rect(p: &Placed, viewport: Rect, x: f32, width: f32, bubble_width: f32, scroll: f32) -> Rect {
    let screen_top = viewport.y + p.top - scroll;
    let rx = x + if p.sender == tau_net::EventRole::User { width - bubble_width } else { 0. };
    Rect::new(rx, screen_top, bubble_width, p.height)
}

pub(in crate::app) struct Placed {
    pub key: String,
    pub(super) item: ItemId,
    pub(super) stamp: u64,
    pub(super) exact: bool,
    pub top: f32,
    pub height: f32,
    pub(super) sender: tau_net::EventRole,
    pub(super) error: bool,
    pub(super) text_keys: Vec<String>,
    pub(super) overflow: f32,
}
enum Reading {
    Position(Position),
    Disclosure(Position),
    Download(String),
}
pub(in crate::app) struct Transcript {
    measured: Option<(u64, u32, u32)>,
    cached: cache::Cache,
    reconcile: bool,
    generation: String,
    pub scroll: Scroll,
    pub horizontal: Scroll,
    pub placed: Vec<Placed>,
    reading: Reading,
    pub history_attempt: Option<(String, String, u64, u64)>,
    pub autoscroll: Option<Autoscroll>,
    pub hints: Vec<(Rect, Info)>,
    pub selecting: bool,
    minimap: minimap::State,
    binding: Option<(String, Option<String>, Option<String>)>,
}
impl Transcript {
    pub fn new() -> Self {
        Self {
            measured: None,
            cached: cache::Cache::default(),
            reconcile: true,
            generation: String::new(),
            scroll: Scroll::new(false),
            horizontal: Scroll::new(true),
            placed: vec![],
            reading: Reading::Position(Position { follow: true, ..Position::default() }),
            history_attempt: None,
            autoscroll: None,
            hints: vec![],
            selecting: false,
            minimap: minimap::State::default(),
            binding: None,
        }
    }
    pub fn hide(&mut self) { self.hints.clear(); }
    pub fn cancel(&mut self) {
        self.scroll.stop();
        self.horizontal.stop();
        self.selecting = false;
        self.minimap.cancel();
        self.autoscroll = None;
    }
    fn position(&self, follow: bool) -> Option<Position> {
        let scale = f32::from_bits(self.measured?.2);
        let anchor = self.placed.iter().find(|p| p.top + p.height >= self.scroll.value)?;
        Some(Position { key: Some(anchor.key.clone()), offset: (self.scroll.value - anchor.top) / scale, follow })
    }
    pub fn locating_download(&self) -> bool { matches!(self.reading, Reading::Download(_)) }
    fn selection_key() -> u64 { key_of(&"tr-select") }
    fn vscroll_key() -> u64 { key_of(&"tr-scroll-v") }
    fn hscroll_key() -> u64 { key_of(&"tr-scroll-h") }
    fn minimap_key() -> u64 { key_of(&"tr-minimap") }
}

impl App {
    fn transcript_anchor(&mut self, session: &str, key: &str) -> Option<f32> {
        if let Some(p) = self.transcript.placed.iter().find(|p| p.key == key) {
            return Some(p.top);
        }
        let (_, bubble_width, s) = self.transcript.measured.map(|(_, w, sc)| (0u8, f32::from_bits(w), f32::from_bits(sc)))?;
        for i in 0..self.transcript.placed.len() {
            let item = self.transcript.placed[i].item.clone();
            if let Some(offset) = item_anchor(&item, key, bubble_width, session, &self.controller, &mut self.services.renderer, s) {
                return Some(self.transcript.placed[i].top + offset);
            }
        }
        None
    }

    pub(super) fn checkpoint_transcript(&mut self) -> Option<String> {
        let (identity, lineage, Some(session)) = self.transcript.binding.as_ref().cloned()? else { return None; };
        if identity != self.controller.identity || lineage != self.controller.account.source_lineage { return None; }
        let position = match &self.transcript.reading {
            Reading::Position(p) if p.follow || p.key.as_ref().is_some_and(|key| self.transcript.placed.iter().any(|row| &row.key == key)) => Some(p.clone()),
            Reading::Position(p) | Reading::Disclosure(p) => {
                let key = p.key.clone();
                let valid = match key.as_deref() {
                    None => true,
                    Some(key) => self.transcript_anchor(&session, key).is_some(),
                };
                valid.then(|| self.transcript.position(false)).flatten()
            }
            Reading::Download(_) => None,
        };
        let chat = self.controller.chats.get_mut(&session)?;
        if let Some(position) = position { chat.local.position = position; }
        Some(session)
    }
    pub(in crate::app) fn save_transcript(&mut self) -> anyhow::Result<()> {
        if let Some(session) = self.checkpoint_transcript() {
            self.controller.save_chat(&session)?;
        }
        Ok(())
    }
    pub(in crate::app) fn bind_transcript(&mut self) {
        let next = (self.controller.identity.clone(), self.controller.account.source_lineage.clone(), self.controller.account.selected.clone());
        if self.transcript.binding.as_ref() != Some(&next) {
            #[cfg(not(target_os = "android"))]
            let _scope = living_telemetry::scope!("transcript", "bind");
            let result = self.save_transcript();
            self.report(result);
            self.services.renderer.selection = None;
            self.services.renderer.clear_scenes();
            let same_source = self.transcript.binding.as_ref().is_some_and(|(id, lin, _)| id == &next.0 && lin == &next.1);
            let mut cached = std::mem::take(&mut self.transcript.cached);
            if same_source {
                if let (Some((_, _, Some(session))), Some(measured)) = (&self.transcript.binding, self.transcript.measured) {
                    cached.put(session.clone(), cache::Layout { measured, placed: std::mem::take(&mut self.transcript.placed) });
                }
            } else {
                cached = cache::Cache::default();
                self.services.renderer.clear_messages();
            }
            let restored = next.2.as_deref().and_then(|session| cached.take(session));
            self.transcript = Transcript::new();
            self.transcript.cached = cached;
            if let Some(layout) = restored {
                self.transcript.measured = Some(layout.measured);
                self.transcript.placed = layout.placed;
            }
            self.transcript.cached.trim(self.transcript.placed.len());
            if let Some(chat) = self.controller.selected() {
                self.transcript.reading = Reading::Position(chat.local.position.clone());
            }
            self.transcript.binding = Some(next);
            self.ui.dirty = true;
        }
    }
    pub(super) fn remember_scroll(&mut self) {
        let follow = !self.transcript.scroll.moving()
            && !self.transcript.minimap.active()
            && self.transcript.autoscroll.is_none()
            && self.transcript.scroll.max - self.transcript.scroll.value < self.ui.scale;
        self.transcript.reading = Reading::Position(self.transcript.position(follow).unwrap_or_default());
        self.checkpoint_transcript();
    }
    pub(super) fn tail_transcript(&mut self) {
        self.transcript.cancel();
        self.transcript.reading = Reading::Position(Position { follow: true, ..Position::default() });
        self.transcript.scroll.value = self.transcript.scroll.max;
        self.checkpoint_transcript();
        self.ui.dirty = true;
    }
    pub(super) fn jump_to_download(&mut self, entry: String) {
        self.transcript.cancel();
        self.transcript.reading = Reading::Download(entry);
        self.transcript.horizontal.value = 0.;
        self.transcript.history_attempt = None;
        self.ui.dirty = true;
    }
    pub(super) fn cancel_download_jump(&mut self) {
        if self.transcript.locating_download() {
            self.transcript.reading = Reading::Position(self.controller.selected().map(|c| c.local.position.clone()).unwrap_or_default());
        }
    }
    pub(super) fn toggle_disclosure(&mut self, key: String, open: bool) {
        self.transcript.scroll.stop();
        self.transcript.minimap.jump = None;
        if let Some(session) = self.controller.account.selected.clone()
            && let Some(top) = self.transcript_anchor(&session, &key)
            && let Some((_, _, scale_bits)) = self.transcript.measured
        {
            self.transcript.reading = Reading::Disclosure(Position {
                key: Some(key.clone()),
                offset: (self.transcript.scroll.value - top) / f32::from_bits(scale_bits),
                follow: false,
            });
        }
        if let Some(chat) = self.controller.account.selected.as_ref().and_then(|s| self.controller.chats.get_mut(s)) {
            chat.local.expansion.insert(key, open);
            let result = self.save_transcript();
            self.report(result);
        }
    }
    fn transcript_history_near_edge(&mut self, session: &str, near: bool) {
        if self.modal.as_ref().is_some_and(super::Modal::covers_workspace) || !near { return; }
        let feed = &self.controller.chats[session].feed;
        if !feed.synchronized || feed.loading { return; }
        if let (Some(before), Some(epoch)) = (feed.before, self.controller.epoch) {
            let attempt = (session.to_owned(), feed.generation.clone(), before, epoch);
            if self.transcript.history_attempt.as_ref() == Some(&attempt) { return; }
            self.transcript.history_attempt = Some(attempt);
            let result = self.controller.history();
            self.report(result);
        }
    }
    fn place_reading(&mut self, session: &str, viewport: Rect, quick_models: bool) {
        let s = self.ui.scale;
        if let Reading::Disclosure(p) = &self.transcript.reading {
            let key = p.key.clone();
            let lost = match key.as_deref() {
                None => true,
                Some(key) => self.transcript_anchor(session, key).is_none(),
            };
            if lost {
                self.transcript.reading = Reading::Position(self.controller.chats[session].local.position.clone());
            }
        }
        match &self.transcript.reading {
            Reading::Download(entry) => {
                let entry = entry.clone();
                let chat = &self.controller.chats[session];
                if let Some((key, top, height, exact)) = self.transcript.placed.iter().find(|p| {
                    p.item.root(chat).and_then(|id| chat.feed.event(id)).is_some_and(|e| e.entry_id == entry && e.attachment.is_some())
                }).map(|p| (p.key.clone(), p.top, p.height, p.exact)) {
                    let panel = attachments::control_panel(Rect::new(0., top, viewport.width, height), s);
                    self.transcript.scroll.set(panel.y + panel.height / 2. - viewport.height / 2.);
                    if exact {
                        self.transcript.reading = Reading::Position(Position {
                            key: Some(key),
                            offset: (self.transcript.scroll.value - top) / s,
                            follow: false,
                        });
                        self.checkpoint_transcript();
                    }
                } else {
                    self.transcript.scroll.value = 0.;
                    if self.controller.account.missing_chats.contains(session)
                        || chat.feed.synchronized && !chat.feed.loading && chat.feed.before.is_none()
                    {
                        self.transcript.reading = Reading::Position(self.transcript.position(false).unwrap_or_default());
                        self.controller.notice = Some("The download widget is no longer available in this chat.".into());
                    }
                }
            }
            Reading::Position(p) | Reading::Disclosure(p) => {
                let p = p.clone();
                if p.follow && !quick_models {
                    self.transcript.scroll.value = self.transcript.scroll.max;
                } else if let Some(top) = p.key.as_deref().and_then(|key| self.transcript_anchor(session, key)) {
                    self.transcript.scroll.set(top + p.offset * s);
                } else {
                    let chat = &self.controller.chats[session];
                    self.transcript.scroll.set(if p.key.is_some() && chat.feed.before.is_some() { 0. } else { self.transcript.scroll.value });
                    if chat.feed.synchronized && !chat.feed.loading && chat.feed.before.is_none()
                        && let Some(position) = self.transcript.position(p.follow)
                    {
                        self.transcript.reading = Reading::Position(position);
                    }
                }
            }
        }
    }
    fn place_window(&mut self, session: &str, viewport: Rect, start: f32, quick_models: bool) {
        let s = self.ui.scale;
        let mut y = start;
        for index in 0..self.transcript.placed.len() {
            let joins = self.transcript.placed.get(index + 1).is_some_and(|next| next.sender == self.transcript.placed[index].sender);
            let p = &mut self.transcript.placed[index];
            p.top = y;
            y += p.height + if joins { 0. } else { 12. * s };
        }
        self.transcript.scroll.max = (y - viewport.height).max(0.);
        if y < viewport.height {
            for p in &mut self.transcript.placed { p.top += viewport.height - y; }
        }
        self.place_reading(session, viewport, quick_models);
    }
    pub(super) fn measure_row(&mut self, index: usize, width: f32, session: &str) {
        let s = self.ui.scale;
        let item = self.transcript.placed[index].item.clone();
        let key = self.transcript.placed[index].key.clone();
        let (height, text_keys, overflow) = measure_item(&item, &key, width, session, &self.controller, &mut self.services.renderer, s);
        let p = &mut self.transcript.placed[index];
        p.height = height;
        p.text_keys = text_keys;
        p.overflow = overflow;
        p.exact = true;
    }

    fn quick_models_rect(&self, session: &str, viewport: Rect) -> Option<Rect> {
        if !self.controller.quick_start(session) { return None; }
        let s = self.ui.scale;
        let empty = self.controller.chats[session].feed.order.is_empty();
        let (x, width) = if empty {
            let pad = 12. * s;
            let width = (viewport.width - pad * 2.).max(160. * s).min(900. * s);
            (viewport.x + (viewport.width - width) / 2., width)
        } else {
            transcript_columns(viewport, s)
        };
        let cwd_focused = self.ui.interact.focus == Some(super::kit::Field::DraftCwd);
        let quick_h = quick_models_height(&self.controller, &self.composer, cwd_focused, s, width);
        let quick_top = if empty {
            ((viewport.height - quick_h) / 2.).max(12. * s)
        } else { 12. * s };
        Some(Rect::new(x, quick_top, width, quick_h))
    }

    pub(super) fn update_transcript(&mut self, dt: f32, viewport: Rect) {
        let s = self.ui.scale;
        let old_scroll = self.transcript.scroll.value;
        let was_scrolling = self.transcript.scroll.moving() || self.transcript.minimap.jump.is_some();
        if let Some(auto) = &self.transcript.autoscroll {
            self.transcript.scroll.set(self.transcript.scroll.value + auto.speed(s) * dt.min(0.05));
        }
        if self.transcript.selecting
            && let Some(p) = self.ui.interact.pressed.filter(|p| p.key == Transcript::selection_key() && p.dragged)
        {
            let margin = 16. * s;
            let y = p.point.y;
            let speed = if y < viewport.y + margin { (y - viewport.y - margin) * 20. }
                else if y > viewport.y + viewport.height - margin { (y - viewport.y - viewport.height + margin) * 20. }
                else { 0. };
            self.transcript.scroll.set(self.transcript.scroll.value + speed.clamp(-1800. * s, 1800. * s) * dt.min(0.05));
        }
        self.ui.dirty |= minimap::update(&mut self.transcript, viewport, s, dt);
        self.ui.dirty |= self.transcript.scroll.update(dt, s);
        self.ui.dirty |= self.transcript.horizontal.update(dt, s);
        if let Some(press) = self.ui.interact.pressed.filter(|p| p.held())
            && let Some(index) = self.transcript.placed.iter().position(|p| key_pair(&"row", &p.key) == press.key)
        {
            let (x, width) = transcript_columns(viewport, s);
            let rect = row_rect(&self.transcript.placed[index], viewport, x, width, width * 0.9, self.transcript.scroll.value);
            if rect.y + rect.height >= viewport.y && rect.y <= viewport.y + viewport.height {
                let corners = row_corners(&self.transcript.placed, index, s);
                let item = self.transcript.placed[index].item.clone();
                let key = self.transcript.placed[index].key.clone();
                self.check_placed_long_press(&item, &key, rect, corners, viewport);
            }
        }
        let now_scrolling = self.transcript.scroll.moving() || self.transcript.minimap.jump.is_some();
        if self.transcript.scroll.value != old_scroll || was_scrolling && !now_scrolling {
            self.remember_scroll();
            if was_scrolling && !now_scrolling {
                let result = self.save_transcript();
                self.report(result);
            }
            self.ui.dirty = true;
        }
    }

    pub(super) fn paint_transcript(&mut self, layer: &mut Layer, viewport: Rect) {
        let Some(session) = self.controller.account.selected.clone().filter(|id| self.controller.chats.contains_key(id)) else {
            self.transcript.hide();
            return;
        };
        self.bind_transcript();
        self.transcript.hints.clear();
        let s = self.ui.scale;
        let (x, width) = transcript_columns(viewport, s);
        let bubble_width = width * 0.9;
        let quick = self.quick_models_rect(&session, viewport);
        let quick_models = quick.is_some();
        let quick_end = quick.map_or(12. * s, |q| q.y + q.height + 12. * s);
        let signature = (self.controller.chats[&session].feed.revision, bubble_width.to_bits(), s.to_bits());

        if self.transcript.reconcile || self.transcript.measured != Some(signature) || self.transcript.generation != self.controller.chats[&session].feed.generation {
            let chat = &self.controller.chats[&session];
            let mut items = vec![];
            let mut i = 0;
            while i < chat.feed.order.len() {
                let id = &chat.feed.order[i];
                if !is_detail(chat, id) {
                    items.push(ItemId::Message(id.clone()));
                    i += 1;
                    continue;
                }
                let group: Vec<_> = chat.feed.order[i..]
                    .iter()
                    .take_while(|id| is_detail(chat, id))
                    .filter_map(|id| chat.feed.messages[id].event.as_deref().and_then(|id| chat.feed.event(id)))
                    .collect();
                i += group.len();
                let (key, open) = crate::feed::detail_group_state(&group, &chat.local);
                items.push(ItemId::Details { key, first: group[0].id.clone() });
                if open {
                    for e in group {
                        items.push(if e.kind == tau_net::EventKind::Tool || e.role == tau_net::EventRole::Tool {
                            ItemId::Tool(e.id.clone())
                        } else {
                            ItemId::Message(MessageId::Event(e.id.clone()))
                        });
                    }
                }
            }
            let mut previous: HashMap<String, Placed> = std::mem::take(&mut self.transcript.placed).into_iter().map(|p| (p.key.clone(), p)).collect();
            for item in items {
                let key = item.key(&session);
                let chat = &self.controller.chats[&session];
                let stamp = item.stamp(chat);
                let sender = item.sender(chat);
                let error = item.root(chat).and_then(|id| chat.feed.event(id)).is_some_and(|e| e.is_error || e.error_message.is_some());
                if let Some(mut old) = previous.remove(&key).filter(|p| p.stamp == stamp && self.transcript.measured.is_some_and(|(_, w, sc)| (w, sc) == (signature.1, signature.2))) {
                    old.item = item;
                    old.sender = sender;
                    old.error = error;
                    self.transcript.placed.push(old);
                    continue;
                }
                let height = match &item {
                    ItemId::Details { .. } => 62.,
                    ItemId::Tool(_) => 36.,
                    ItemId::Message(_) => 80. + item.root(chat).and_then(|id| chat.feed.event(id)).and_then(|e| e.attachment.as_ref()).map_or(0., attachments::card_height),
                } * s;
                let text_keys = if matches!(item, ItemId::Message(_)) { vec![key.clone()] } else { vec![] };
                self.transcript.placed.push(Placed { key, item, stamp, exact: false, top: 0., height, sender, error, text_keys, overflow: 0. });
            }
            self.transcript.measured = Some(signature);
            self.transcript.generation = self.controller.chats[&session].feed.generation.clone();
            self.transcript.reconcile = false;
            self.transcript.cached.trim(self.transcript.placed.len());
        }

        let old_scroll = self.transcript.scroll.value;
        loop {
            self.place_window(&session, viewport, quick_end, quick_models);
            let top = self.transcript.scroll.value - 2. * viewport.height;
            let bottom = self.transcript.scroll.value + 3. * viewport.height;
            let follow = matches!(&self.transcript.reading, Reading::Position(p) if p.follow);
            let focus = self.transcript.scroll.value + if follow { viewport.height } else { 0. };
            let anchor = match &self.transcript.reading {
                Reading::Position(p) if !p.follow => p.key.as_ref().and_then(|key| self.transcript.placed.iter().position(|row| &row.key == key)),
                Reading::Disclosure(p) => p.key.as_deref().and_then(|key| {
                    (0..self.transcript.placed.len()).find(|&idx| {
                        let item = self.transcript.placed[idx].item.clone();
                        item_anchor(&item, key, bubble_width, &session, &self.controller, &mut self.services.renderer, s).is_some()
                    })
                }),
                _ => None,
            }
            .filter(|&i| !self.transcript.placed[i].exact);
            let candidate = anchor.or_else(|| {
                self.transcript.placed.iter().enumerate()
                    .filter(|(_, p)| !p.exact && p.top + p.height >= top && p.top <= bottom)
                    .min_by(|(a, p), (b, q)| {
                        let dist = |p: &Placed| (p.top - focus).max(focus - p.top - p.height).max(0.);
                        dist(p).total_cmp(&dist(q)).then_with(|| if follow { b.cmp(a) } else { a.cmp(b) })
                    })
                    .map(|(i, _)| i)
            });
            let Some(index) = candidate else { break; };
            self.measure_row(index, bubble_width, &session);
        }
        self.transcript.scroll.shift_wheel(self.transcript.scroll.value - old_scroll);
        self.transcript.horizontal.max = self.transcript.placed.iter().map(|p| p.overflow).fold(0., f32::max);
        self.transcript.horizontal.value = self.transcript.horizontal.value.clamp(0., self.transcript.horizontal.max);
        self.services.renderer.order_messages(self.transcript.placed.iter().flat_map(|p| p.text_keys.iter().cloned()));
        let top = self.transcript.scroll.value - 2. * viewport.height;
        let bottom = self.transcript.scroll.value + 3. * viewport.height;
        self.transcript_history_near_edge(&session, self.transcript.locating_download() || self.transcript.scroll.value <= 2. * viewport.height);

        if let Some(q) = quick {
            self.paint_quick_models(layer, Rect::new(q.x, viewport.y + q.y - self.transcript.scroll.value, q.width, q.height), viewport);
        }

        let mut hints = vec![];
        let mut pinned = HashSet::new();
        let horizontal = self.transcript.horizontal.value;
        for index in 0..self.transcript.placed.len() {
            let p = &self.transcript.placed[index];
            if p.top + p.height < top || p.top > bottom { continue; }
            for k in &p.text_keys { pinned.insert(k.clone()); }
            let rect = row_rect(p, viewport, x, width, bubble_width, self.transcript.scroll.value);
            if rect.y + rect.height >= viewport.y && rect.y <= viewport.y + viewport.height {
                let corners = row_corners(&self.transcript.placed, index, s);
                let item = p.item.clone();
                let key = p.key.clone();
                self.paint_placed(&item, &key, &session, rect, corners, viewport, horizontal, false, layer, Some(&mut hints));
            }
        }
        self.transcript.hints = hints;
        self.services.renderer.trim_messages(&pinned);

        if self.transcript.selecting
            && let Some(press) = self.ui.interact.pressed.filter(|p| p.key == Transcript::selection_key())
            && let Some(caret) = self.services.renderer.nearest_text(press.point)
        {
            self.ui.dirty |= self.services.renderer.extend_selection(caret);
        }
        if !self.transcript.placed.is_empty() {
            self.paint_minimap(&session, layer, viewport);
        }
        if let Some(auto) = &self.transcript.autoscroll {
            let a = auto.anchor;
            layer.above();
            let radius = 13.5 * s;
            layer.rounded_rect(Rect::new(a.x - radius, a.y - radius, radius * 2., radius * 2.), radius, color(0x67d4ff));
            layer.rounded_rect(Rect::new(a.x - radius + 2. * s, a.y - radius + 2. * s, (radius - 2. * s) * 2., (radius - 2. * s) * 2.), radius - 2. * s, color(0x18212b));
            let size = 24. * s;
            self.services.renderer.icon(layer, crate::icons::Icon::Autoscroll, Rect::new(a.x - size / 2., a.y - size / 2., size, size), 0x67d4ff);
        }
    }

    pub(super) fn route_transcript(&mut self, viewport: Rect, event: &Event<'_>) -> bool {
        let Some(session) = self.controller.account.selected.clone().filter(|id| self.controller.chats.contains_key(id)) else {
            return false;
        };
        if self.transcript.binding.as_ref().is_none_or(|(id, lin, sel)| {
            id != &self.controller.identity || lin != &self.controller.account.source_lineage || sel.as_deref() != Some(session.as_str())
        }) {
            return false;
        }
        let s = self.ui.scale;
        let press_before = self.ui.interact.pressed;
        let old_scroll = self.transcript.scroll.value;

        if let Event::Hover(Some(point)) = *event && let Some(auto) = &mut self.transcript.autoscroll {
            auto.pointer = point;
            self.ui.dirty = true;
        }
        if let Event::Middle { pressed, point } = *event {
            if pressed {
                if self.cancel_autoscroll() { return true; }
                if !contains(viewport, point) || self.transcript.scroll.max <= 0. { return false; }
                self.transcript.cancel();
                self.ui.interact.pressed = None;
                self.transcript.autoscroll = Some(Autoscroll { anchor: point, pointer: point, pressed: Some(Instant::now()) });
            } else if let Some(auto) = &mut self.transcript.autoscroll
                && auto.pressed.take().is_some_and(|t| t.elapsed().as_millis() >= 220)
            {
                self.transcript.autoscroll = None;
            }
            self.remember_scroll();
            self.ui.dirty = true;
            return true;
        }
        if matches!(event, Event::Key { key: "c" | "C" | "x" | "X", ctrl: true, .. }) && self.ui.interact.focus.is_none() {
            if let Some(text) = self.services.renderer.selected_text() {
                self.services.platform.push(PlatformAction::Copy(text));
            }
            return true;
        }
        if self.ui.interact.focus.is_none()
            && let Event::Key { key, ctrl: false, .. } = *event
            && matches!(key, "PageUp" | "PageDown" | "Home" | "End")
        {
            self.transcript.cancel();
            self.transcript.history_attempt = None;
            match key {
                "PageUp" => self.transcript.scroll.set(self.transcript.scroll.value - viewport.height * 0.9),
                "PageDown" => self.transcript.scroll.set(self.transcript.scroll.value + viewport.height * 0.9),
                "Home" => self.transcript.scroll.set(0.),
                "End" => { self.tail_transcript(); return true; }
                _ => unreachable!(),
            }
            self.remember_scroll();
            self.ui.dirty = true;
            return true;
        }
        if let Event::Down { point, .. } = *event && contains(viewport, point) {
            if self.cancel_autoscroll() {
                self.ui.interact.pressed = None;
                return true;
            }
            self.transcript.history_attempt = None;
        }
        if !self.transcript.placed.is_empty() {
            let (handled_map, scrolled_map) = minimap::route(&mut self.transcript, viewport, s, event, &mut self.ui.interact);
            if handled_map {
                if scrolled_map {
                    self.remember_scroll();
                    if matches!(event, Event::Up { .. }) {
                        let result = self.save_transcript();
                        self.report(result);
                    }
                }
                return true;
            }
        }
        if let Event::Down { point, .. } = *event && contains(viewport, point) {
            self.transcript.minimap.jump = None;
        }

        let mut child = false;
        if let Some(q) = self.quick_models_rect(&session, viewport) {
            child = self.route_quick_models(Rect::new(q.x, viewport.y + q.y - self.transcript.scroll.value, q.width, q.height), viewport, event);
        }

        let mut toggle = None;
        if !child {
            let (x, width) = transcript_columns(viewport, s);
            let bubble_width = width * 0.9;
            let scroll = self.transcript.scroll.value;
            for index in (0..self.transcript.placed.len()).rev() {
                let rect = row_rect(&self.transcript.placed[index], viewport, x, width, bubble_width, scroll);
                if rect.y + rect.height < viewport.y || rect.y > viewport.y + viewport.height { continue; }
                let corners = row_corners(&self.transcript.placed, index, s);
                let item = self.transcript.placed[index].item.clone();
                let key = self.transcript.placed[index].key.clone();
                let (handled, t) = self.route_placed(&item, &key, &session, rect, corners, viewport, event);
                if t.is_some() { toggle = t; }
                if handled { child = true; break; }
            }
        }
        if let Some((key, open)) = toggle { self.toggle_disclosure(key, open); }

        let sel_key = Transcript::selection_key();
        match *event {
            Event::Down { pointer, point, touch: false } if !child && contains(viewport, point) => {
                if let Some(caret) = self.services.renderer.nearest_text(point) {
                    self.services.renderer.begin_selection(caret);
                    self.transcript.selecting = true;
                    self.ui.interact.focus = None;
                    self.ui.interact.pressed = Some(PointerPress::new(sel_key, pointer, point, false, true, Instant::now()));
                    child = true;
                }
            }
            Event::Move { pointer, point }
                if self.transcript.selecting && press_before.is_some_and(|p| p.key == sel_key && p.pointer == pointer) =>
            {
                if let Some(caret) = self.services.renderer.nearest_text(point) {
                    self.services.renderer.extend_selection(caret);
                }
                if let Some(p) = self.ui.interact.pressed.as_mut() {
                    p.point = point;
                    p.dragged |= (point.x - p.start.x).abs() + (point.y - p.start.y).abs() > 4. * s;
                }
                self.ui.dirty = true;
                return true;
            }
            Event::Up { pointer, point } if press_before.is_some_and(|p| p.key == sel_key && p.pointer == pointer) => {
                let p = self.ui.interact.pressed.take().unwrap();
                self.transcript.selecting = false;
                if !p.dragged && let Some(link) = self.services.renderer.hit_link(point) {
                    let result = self.open_modal(ModalSpec::Operation(Operation::Link(link)));
                    self.report(result);
                }
                child = true;
            }
            Event::Wheel { horizontal, point, .. } if !child && contains(viewport, point) => {
                self.transcript.autoscroll = None;
                self.transcript.minimap.jump = None;
                self.transcript.history_attempt = None;
                let handled = if horizontal {
                    self.transcript.horizontal.event(viewport, s, Transcript::hscroll_key(), event, false, &mut self.ui.interact)
                } else {
                    self.transcript.scroll.event(viewport, s, Transcript::vscroll_key(), event, false, &mut self.ui.interact)
                };
                self.remember_scroll();
                return handled;
            }
            Event::Context(point) if !child && contains(viewport, point) => {
                let menu = Menu::chat_menu(&session, point, &self.controller);
                let _ = self.open_modal(ModalSpec::Menu(menu));
                return true;
            }
            _ => {}
        }
        let handled = Scroll::axes_event(
            &mut self.transcript.scroll,
            &mut self.transcript.horizontal,
            viewport,
            s,
            Transcript::vscroll_key(),
            Transcript::hscroll_key(),
            event,
            child,
            &mut self.ui.interact,
        );
        if let Event::Up { pointer, .. } = *event && press_before.is_some_and(|p| p.pointer == pointer) {
            if press_before.is_some_and(|p| p.key == Transcript::vscroll_key() || p.key == sel_key && p.dragged) {
                self.remember_scroll();
            }
            let result = self.save_transcript();
            self.report(result);
        }
        if self.transcript.scroll.value != old_scroll {
            self.remember_scroll();
            self.ui.dirty = true;
        }
        if let Event::Hover(Some(point)) = *event && !child && contains(viewport, point) {
            if self.services.renderer.hit_link(point).is_some() {
                self.ui.interact.hovered = Some((sel_key, Cursor::Pointer));
            } else if self.services.renderer.nearest_text(point).is_some() {
                self.ui.interact.hovered = Some((sel_key, Cursor::Text));
            }
        }
        handled
    }
}

#[cfg(all(test, not(target_os = "android")))]
mod headless_layout_tests {
    use super::*;
    use crate::store::Store;
    use chad::{ChadApp, Config, Ctx, wgpu, winit::event::WindowEvent};
    use sanscale::Vec2;
    use std::{path::PathBuf, sync::Arc};
    use tau_net::*;

    struct Harness(App);
    impl ChadApp for Harness {
        fn event(&mut self, _: &mut Ctx, _: &WindowEvent) {}
        fn update(&mut self, ctx: &mut Ctx) {
            self.0.resize(ctx.size(), ctx.scale_factor() as f32, Vec2::new(0., 0.));
            self.0.tick(ctx.dt);
        }
        fn frame(&mut self, ctx: &mut Ctx, view: &wgpu::TextureView) {
            self.0.frame(ctx, view);
        }
    }

    fn write_png(path: &std::path::Path, size: (u32, u32), rgba: &[u8]) {
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent).unwrap(); }
        let file = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(file, size.0, size.1);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(rgba).unwrap();
    }

    #[test]
    fn headless_mobile_composer_tap_and_minimap_clearance() {
        let root = std::env::temp_dir().join(format!("tau-mobile-test-{}", uuid::Uuid::new_v4()));
        let mut headless = chad::Headless::new(
            Config {
                size: (1080, 2160),
                device_limits: wgpu::Limits { max_texture_dimension_2d: 4096, ..wgpu::Limits::downlevel_defaults() },
                ..Default::default()
            },
            |ctx| {
                let store = Store::open(root.clone()).map_err(|e| e.to_string())?;
                Ok(Harness(App::new(ctx, store, Arc::new(|| {}), true).map_err(|e| e.to_string())?))
            },
        )
        .expect("headless mobile init");
        headless.set_scale_factor(2.5);
        headless.app.0.back();
        crate::demo::populate(&mut headless.app.0.controller).expect("populate demo");
        headless.app.0.show_chats = false;

        let mut events = headless.app.0.controller.chats["demo"].feed.events.values().cloned().collect::<Vec<_>>();
        let img_order = events.len() as u64;
        let img_entry = format!("entry-{img_order}");
        events.push(tau_net::Event {
            id: format!("event-{img_order}"), order: img_order, entry_id: img_entry.clone(),
            phase: EventPhase::Saved, origin: Origin::default(), role: EventRole::Assistant, kind: EventKind::Text,
            text: "Here is a rendered chart preview.".into(), body_bytes: None, timestamp: None, timestamp_ms: None,
            tool_call_id: None, tool_name: None, tool_state: None, stop_reason: None, error_message: None, is_error: false,
            attachment: Some(ChatAttachment {
                source_path: None, kind: AttachmentKind::Image, file_name: "chart.png".into(),
                caption: Some("Rendered preview".into()), size: Some(4096),
            }),
        });
        let img_path = headless.app.0.controller.attachment_path("demo", &img_entry);
        let mut img_rgba = vec![0u8; 64 * 40 * 4];
        for y in 0..40usize {
            for x in 0..64usize {
                let i = (y * 64 + x) * 4;
                img_rgba[i] = (40 + x * 3) as u8;
                img_rgba[i + 1] = (120 + y * 3) as u8;
                img_rgba[i + 2] = 220;
                img_rgba[i + 3] = 255;
            }
        }
        write_png(&img_path, (64, 40), &img_rgba);
        for turn in 0..6u64 {
            let base = events.len() as u64;
            events.push(tau_net::Event {
                id: format!("event-{base}"), order: base, entry_id: format!("entry-{base}"),
                phase: EventPhase::Saved, origin: Origin::default(), role: EventRole::User, kind: EventKind::Text,
                text: format!("User question {turn}: verify the minimap does not overlap this right-aligned bubble."),
                body_bytes: None, timestamp: None, timestamp_ms: None, tool_call_id: None, tool_name: None,
                tool_state: None, stop_reason: None, error_message: None, is_error: false, attachment: None,
            });
            events.push(tau_net::Event {
                id: format!("event-{}", base + 1), order: base + 1, entry_id: format!("entry-{}", base + 1),
                phase: EventPhase::Saved, origin: Origin::default(), role: EventRole::Assistant, kind: EventKind::Text,
                text: format!("### Section {turn}\n\nAssistant reply explaining layout geometry and markdown rendering.\n\n```rust\nlet width = max_w.min(900. * s);\n```\n- first bullet\n- second bullet"),
                body_bytes: None, timestamp: None, timestamp_ms: None, tool_call_id: None, tool_name: None,
                tool_state: None, stop_reason: None, error_message: None, is_error: false, attachment: None,
            });
        }
        headless.app.0.controller.preview("demo", events, QueueState::default(), None).expect("preview");
        for _ in 0..6 { headless.step(0.016); }

        let s = headless.app.0.ui.scale;
        let bounds = headless.app.0.ui.bounds();
        let (_, _, editor_h, _, composer_top) = headless.app.0.composer.geometry(
            &headless.app.0.controller, &mut headless.app.0.services.renderer, true, s, bounds, "demo",
        );
        let tap = Vec2::new(bounds.x + bounds.width * 0.5, composer_top + 32. * s + editor_h * 0.5);
        headless.app.0.ui.interact.focus = Some(crate::app::ui::Field::Composer);
        headless.app.0.ui.native = None;
        headless.app.0.press(1, tap, true);
        headless.app.0.release(1, tap);
        assert!(headless.app.0.ui.native.is_some(), "touch tap on focused composer must set native input");
        assert!(headless.app.0.needs_redraw(), "touch tap must request a redraw");

        let viewport = Rect::new(bounds.x, bounds.y + 57. * s, bounds.width, (composer_top - bounds.y - 57. * s).max(1.));
        let (col_x, col_w) = transcript_columns(viewport, s);
        let map_left = bounds.x + bounds.width - minimap_strip_width(bounds.width, s);
        assert!(headless.app.0.transcript.scroll.max > 0., "fixture should scroll");
        for p in &headless.app.0.transcript.placed {
            let rect = row_rect(p, viewport, col_x, col_w, col_w * 0.9, headless.app.0.transcript.scroll.value);
            if rect.y + rect.height >= viewport.y && rect.y <= viewport.y + viewport.height {
                assert!(rect.x + rect.width < map_left, "mobile row right {} overlapped minimap left {}", rect.x + rect.width, map_left);
            }
        }
        if let Ok(dir) = std::env::var("TAU_DUMP_MINIMAP_DIR") {
            let dir = PathBuf::from(dir);
            write_png(&dir.join("mobile-1080.png"), (1080, 2160), &headless.read_rgba8().unwrap());
            headless.app.0.ui.mobile = false;
            headless.set_scale_factor(1.0);
            for (name, w, h) in [("desktop-1280.png", 1280, 900), ("desktop-1920.png", 1920, 1080)] {
                headless.resize(w, h);
                for _ in 0..8 { headless.step(0.016); }
                write_png(&dir.join(name), (w, h), &headless.read_rgba8().unwrap());
            }
        }

        drop(headless);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn headless_mobile_new_chat_scroll_selection_and_input_menu() {
        let root = std::env::temp_dir().join(format!("tau-mobile-newchat-{}", uuid::Uuid::new_v4()));
        let mut headless = chad::Headless::new(
            Config {
                size: (1080, 1200),
                device_limits: wgpu::Limits { max_texture_dimension_2d: 4096, ..wgpu::Limits::downlevel_defaults() },
                ..Default::default()
            },
            |ctx| {
                let store = Store::open(root.clone()).map_err(|e| e.to_string())?;
                Ok(Harness(App::new(ctx, store, Arc::new(|| {}), true).map_err(|e| e.to_string())?))
            },
        )
        .expect("headless mobile init");
        headless.set_scale_factor(2.5);
        headless.app.0.back();
        headless.app.0.controller.model_preferences.slugs = (0..6)
            .map(|i| format!("antigravity/model-{i}"))
            .collect();
        headless.app.0.controller.account.default_cwd = Some("/root/robot/project".into());
        headless.app.0.new_chat().expect("new chat");
        for _ in 0..4 { headless.step(0.016); }

        let s = headless.app.0.ui.scale;
        let bounds = headless.app.0.ui.bounds();
        let session = headless.app.0.controller.account.selected.clone().unwrap();
        let (_, _, _, _, composer_top) = headless.app.0.composer.geometry(
            &headless.app.0.controller, &mut headless.app.0.services.renderer, true, s, bounds, &session,
        );
        let tr_b = Rect::new(bounds.x, bounds.y + 57. * s, bounds.width, (composer_top - bounds.y - 57. * s).max(1.));
        assert!(headless.app.0.transcript.scroll.max > 100. * s, "new chat should scroll on mobile");

        // 1. Vertical touch drag starting on DraftTitle must scroll the New Chat screen.
        let title_pt = Vec2::new(bounds.x + bounds.width * 0.5, tr_b.y + (12. + 22. + 20.) * s);
        headless.app.0.press(1, title_pt, true);
        headless.app.0.motion(1, Vec2::new(title_pt.x, title_pt.y - 40. * s));
        headless.app.0.motion(1, Vec2::new(title_pt.x, title_pt.y - 90. * s));
        headless.app.0.release(1, Vec2::new(title_pt.x, title_pt.y - 90. * s));
        assert!(headless.app.0.transcript.scroll.value > 50. * s, "vertical drag on DraftTitle must scroll");

        // 2. Vertical touch drag on the right edge (no empty minimap) scrolls naturally.
        let before = headless.app.0.transcript.scroll.value;
        let right_pt = Vec2::new(bounds.x + bounds.width - 16. * s, tr_b.y + tr_b.height * 0.5);
        headless.app.0.press(2, right_pt, true);
        headless.app.0.motion(2, Vec2::new(right_pt.x, right_pt.y - 50. * s));
        headless.app.0.release(2, Vec2::new(right_pt.x, right_pt.y - 50. * s));
        assert!(headless.app.0.transcript.scroll.value > before + 20. * s, "right edge drag on empty new chat must scroll down");

        // 3. Focusing DraftTitle and scrolling it offscreen must keep it mounted (no IME drop/keyboard bounce).
        headless.app.0.transcript.scroll.set(0.);
        headless.step(0.016);
        headless.app.0.press(3, title_pt, true);
        headless.app.0.release(3, title_pt);
        assert_eq!(headless.app.0.ui.interact.focus, Some(crate::app::ui::Field::DraftTitle));
        headless.app.0.transcript.scroll.set(headless.app.0.transcript.scroll.max);
        headless.step(0.016);
        assert!(headless.app.0.composer.draft_title.is_mounted(), "scrolled-offscreen focused draft field must stay mounted");

        // 4. Long-press on DraftCwd preserves selection_drag across all 3 editors, extends selection, and opens InputMenu.
        headless.app.0.transcript.scroll.set(0.);
        headless.step(0.016);
        let cwd_pt = Vec2::new(bounds.x + 70. * s, tr_b.y + (12. + 74. + 22. + 20.) * s);
        headless.app.0.actions();
        headless.app.0.press(4, cwd_pt, true);
        if let Some(p) = headless.app.0.ui.interact.pressed.as_mut() {
            p.started = Instant::now() - std::time::Duration::from_millis(500);
        }
        headless.step(0.016);
        assert!(headless.app.0.ui.interact.selection_drag.is_some(), "long-press selection_drag must survive sibling update_editor calls");
        assert!(!headless.app.0.composer.draft_cwd.selected().is_empty(), "long-press must select a word");
        let selected_before = headless.app.0.composer.draft_cwd.selected().to_owned();
        headless.app.0.motion(4, Vec2::new(cwd_pt.x + 90. * s, cwd_pt.y));
        assert!(headless.app.0.ui.interact.selection_drag.is_some(), "selection_drag must survive sibling route_editor calls");
        assert_ne!(headless.app.0.composer.draft_cwd.selected(), selected_before, "dragging after long-press must extend selection");
        headless.app.0.release(4, Vec2::new(cwd_pt.x + 90. * s, cwd_pt.y));
        let acts = headless.app.0.actions();
        assert!(acts.iter().any(|a| matches!(a, PlatformAction::InputMenu)), "release after selection drag must request InputMenu");

        // 5. Grabbing a selection handle slightly below the 40dp DraftCwd box drags selection and opens InputMenu.
        headless.step(0.016);
        let handles = headless.app.0.composer.draft_cwd.selection_handles(&headless.app.0.services.renderer.text);
        assert_eq!(handles.len(), 2, "focused DraftCwd selection must expose two handles");
        let grab_pt = Vec2::new(handles[1].center().x, handles[1].knob.y + handles[1].knob.height + 4. * s);
        headless.app.0.press(5, grab_pt, true);
        assert!(headless.app.0.ui.interact.selection_drag.is_some(), "handle grab slightly below 40dp box must claim selection_drag");
        headless.app.0.motion(5, Vec2::new(grab_pt.x - 80. * s, grab_pt.y));
        headless.app.0.release(5, Vec2::new(grab_pt.x - 80. * s, grab_pt.y));
        let acts = headless.app.0.actions();
        assert!(acts.iter().any(|a| matches!(a, PlatformAction::InputMenu)), "handle drag release must request InputMenu");

        // 6. Long-press on empty DraftTitle must also emit InputMenu (for Paste).
        headless.app.0.actions();
        headless.app.0.press(6, title_pt, true);
        if let Some(p) = headless.app.0.ui.interact.pressed.as_mut() {
            p.started = Instant::now() - std::time::Duration::from_millis(500);
        }
        headless.step(0.016);
        assert!(headless.app.0.ui.interact.selection_drag.is_some(), "long-press on empty DraftTitle must hold selection_drag");
        headless.app.0.release(6, title_pt);
        let acts = headless.app.0.actions();
        assert!(acts.iter().any(|a| matches!(a, PlatformAction::InputMenu)), "long-press release on empty field must request InputMenu for Paste");

        drop(headless);
        let _ = std::fs::remove_dir_all(root);
    }
}
