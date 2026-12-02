use super::composer::quick_models_height;
use super::kit::{Cursor, PointerPress, Scroll, key_pair};
use super::message_row::{ItemId, MessageRow, is_detail};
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

fn transcript_columns(viewport: Rect, s: f32) -> (f32, f32) {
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

pub(in crate::app) struct Placed {
    pub key: String,
    item: ItemId,
    stamp: u64,
    exact: bool,
    pub top: f32,
    pub height: f32,
    sender: tau_net::EventRole,
    error: bool,
    text_keys: Vec<String>,
    overflow: f32,
}
enum Reading {
    Position(Position),
    Disclosure(Position),
    Download(String),
}
pub(in crate::app) struct Transcript {
    pub(super) rows: Vec<MessageRow>,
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
            rows: vec![],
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
    pub fn hide(&mut self) {
        self.hints.clear();
        for row in &mut self.rows {
            row.rect = Rect::new(0., 0., 0., 0.);
        }
    }
    pub fn cancel(&mut self) {
        self.scroll.stop();
        self.horizontal.stop();
        self.selecting = false;
        self.minimap.cancel();
        self.autoscroll = None;
    }
    fn anchor<'a>(&self, key: &str, rows: impl IntoIterator<Item = &'a MessageRow>) -> Option<f32> {
        self.placed.iter().find(|p| p.key == key).map(|p| p.top).or_else(|| {
            rows.into_iter().find_map(|row| {
                let offset = row.anchor(key)?;
                self.placed.iter().find(|p| p.key == row.key).map(|p| p.top + offset)
            })
        })
    }
    fn position(&self, follow: bool) -> Option<Position> {
        let scale = f32::from_bits(self.measured?.2);
        let anchor = self.placed.iter().find(|p| p.top + p.height >= self.scroll.value)?;
        Some(Position { key: Some(anchor.key.clone()), offset: (self.scroll.value - anchor.top) / scale, follow })
    }
    pub fn locating_download(&self) -> bool {
        matches!(self.reading, Reading::Download(_))
    }
    fn selection_key() -> u64 {
        key_pair(&"tr-select", &0u8)
    }
    fn vscroll_key() -> u64 {
        key_pair(&"tr-scroll-v", &0u8)
    }
    fn hscroll_key() -> u64 {
        key_pair(&"tr-scroll-h", &0u8)
    }
    fn minimap_key() -> u64 {
        key_pair(&"tr-minimap", &0u8)
    }
}

impl App {
    pub(super) fn checkpoint_transcript(&mut self) -> Option<String> {
        let (identity, lineage, Some(session)) = self.transcript.binding.as_ref()? else { return None; };
        if identity != &self.controller.identity || lineage != &self.controller.account.source_lineage { return None; }
        let position = match &self.transcript.reading {
            Reading::Position(p) if p.follow || p.key.as_ref().is_some_and(|key| self.transcript.placed.iter().any(|row| &row.key == key)) => Some(p.clone()),
            Reading::Position(p) | Reading::Disclosure(p)
                if p.key.as_ref().is_none_or(|key| self.transcript.anchor(key, &self.transcript.rows).is_some()) => self.transcript.position(false),
            _ => None,
        };
        let chat = self.controller.chats.get_mut(session)?;
        if let Some(position) = position { chat.local.position = position; }
        Some(session.clone())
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
                self.services.renderer.retain_messages(&HashSet::new());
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
        if let Some(top) = self.transcript.anchor(&key, &self.transcript.rows) {
            let scale = f32::from_bits(self.transcript.measured.unwrap().2);
            self.transcript.reading = Reading::Disclosure(Position {
                key: Some(key.clone()),
                offset: (self.transcript.scroll.value - top) / scale,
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
        if let (Some(before), Some(epoch)) = (feed.before.clone(), self.controller.epoch) {
            let attempt = (session.to_owned(), feed.generation.clone(), before, epoch);
            if self.transcript.history_attempt.as_ref() == Some(&attempt) { return; }
            self.transcript.history_attempt = Some(attempt);
            let result = self.controller.history();
            self.report(result);
        }
    }
    fn place_reading(&mut self, session: &str, viewport: Rect, quick_models: bool, owners: &HashMap<String, MessageRow>) {
        let s = self.ui.scale;
        let chat = &self.controller.chats[session];
        if let Reading::Disclosure(p) = &self.transcript.reading
            && p.key.as_ref().is_none_or(|key| self.transcript.anchor(key, owners.values()).is_none())
        {
            self.transcript.reading = Reading::Position(chat.local.position.clone());
        }
        match &self.transcript.reading {
            Reading::Download(entry) => {
                if let Some(p) = self.transcript.placed.iter().find(|p| {
                    p.item.root(chat).and_then(|id| chat.feed.event(id)).is_some_and(|e| e.entry_id == *entry && e.attachment.is_some())
                }) {
                    let panel = attachments::control_panel(Rect::new(0., p.top, viewport.width, p.height), s);
                    self.transcript.scroll.set(panel.y + panel.height / 2. - viewport.height / 2.);
                    if p.exact {
                        self.transcript.reading = Reading::Position(Position {
                            key: Some(p.key.clone()),
                            offset: (self.transcript.scroll.value - p.top) / s,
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
                if p.follow && !quick_models {
                    self.transcript.scroll.value = self.transcript.scroll.max;
                } else if let Some(top) = p.key.as_ref().and_then(|key| self.transcript.anchor(key, owners.values())) {
                    self.transcript.scroll.set(top + p.offset * s);
                } else {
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
    fn place_window(&mut self, session: &str, viewport: Rect, start: f32, quick_models: bool, owners: &HashMap<String, MessageRow>) {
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
        self.place_reading(session, viewport, quick_models, owners);
    }
    fn measure_row(&mut self, index: usize, width: f32, session: &str, owners: &mut HashMap<String, MessageRow>) {
        let s = self.ui.scale;
        let p = &mut self.transcript.placed[index];
        let owner = owners.entry(p.key.clone()).or_insert_with(|| MessageRow::new(p.item.clone(), session));
        owner.item = p.item.clone();
        p.height = owner.measure(width, session, &self.controller, &mut self.services.renderer, s);
        p.text_keys = owner.text_keys(session);
        p.overflow = p
            .text_keys
            .iter()
            .filter_map(|k| self.services.renderer.messages.get(k))
            .map(|m| m.view.width - (width - 28. * s - if matches!(p.item, ItemId::Tool(_)) { 16. * s } else { 0. }))
            .fold(0., f32::max);
        p.exact = true;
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
            let speed = if y < viewport.y + margin {
                (y - viewport.y - margin) * 20.
            } else if y > viewport.y + viewport.height - margin {
                (y - viewport.y - viewport.height + margin) * 20.
            } else {
                0.
            };
            self.transcript.scroll.set(self.transcript.scroll.value + speed.clamp(-1800. * s, 1800. * s) * dt.min(0.05));
        }
        self.ui.dirty |= minimap::update(&mut self.transcript, viewport, s, dt);
        self.ui.dirty |= self.transcript.scroll.update(dt, s);
        self.ui.dirty |= self.transcript.horizontal.update(dt, s);
        let rows = self.transcript.rows.clone();
        for row in &rows {
            if self.check_row_long_press(row, viewport) {
                break;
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
        let quick_models = self.controller.quick_start(&session);
        let cwd_focused = self.ui.interact.focus == Some(super::kit::Field::DraftCwd);
        let quick_h = if quick_models { quick_models_height(&self.controller, &self.composer, cwd_focused, s, width) } else { 0. };
        let quick_top = if quick_models && self.controller.chats[&session].feed.order.is_empty() {
            ((viewport.height - quick_h) / 2.).max(12. * s)
        } else {
            12. * s
        };
        let signature = (self.controller.chats[&session].feed.revision, bubble_width.to_bits(), s.to_bits());
        let mut owners: HashMap<String, MessageRow> = std::mem::take(&mut self.transcript.rows).into_iter().map(|r| (r.key.clone(), r)).collect();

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
                    ItemId::Message(_) => {
                        let attach = item
                            .root(chat)
                            .and_then(|id| chat.feed.event(id))
                            .and_then(|e| e.attachment.as_ref())
                            .map_or(0., attachments::card_height);
                        80. + attach
                    }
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
            self.place_window(&session, viewport, quick_top + quick_h, quick_models, &owners);
            let top = self.transcript.scroll.value - 2. * viewport.height;
            let bottom = self.transcript.scroll.value + 3. * viewport.height;
            let follow = matches!(&self.transcript.reading, Reading::Position(p) if p.follow);
            let focus = self.transcript.scroll.value + if follow { viewport.height } else { 0. };
            let anchor = match &self.transcript.reading {
                Reading::Position(p) if !p.follow => p.key.as_ref().and_then(|key| self.transcript.placed.iter().position(|row| &row.key == key)),
                Reading::Disclosure(p) => p.key.as_ref().and_then(|key| self.transcript.placed.iter().position(|row| owners.get(&row.key).is_some_and(|o| o.anchor(key).is_some()))),
                _ => None,
            }
            .filter(|&i| !self.transcript.placed[i].exact);
            let candidate = anchor.or_else(|| {
                self.transcript
                    .placed
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| !p.exact && p.top + p.height >= top && p.top <= bottom)
                    .min_by(|(a, p), (b, q)| {
                        let dist = |p: &Placed| (p.top - focus).max(focus - p.top - p.height).max(0.);
                        dist(p).total_cmp(&dist(q)).then_with(|| if follow { b.cmp(a) } else { a.cmp(b) })
                    })
                    .map(|(i, _)| i)
            });
            let Some(index) = candidate else { break; };
            self.measure_row(index, bubble_width, &session, &mut owners);
        }
        self.transcript.scroll.shift_wheel(self.transcript.scroll.value - old_scroll);
        self.transcript.horizontal.max = self.transcript.placed.iter().map(|p| p.overflow).fold(0., f32::max);
        self.transcript.horizontal.value = self.transcript.horizontal.value.clamp(0., self.transcript.horizontal.max);
        self.services.renderer.order_messages(self.transcript.placed.iter().flat_map(|p| p.text_keys.iter().cloned()));
        let top = self.transcript.scroll.value - 2. * viewport.height;
        let bottom = self.transcript.scroll.value + 3. * viewport.height;
        self.transcript_history_near_edge(&session, self.transcript.locating_download() || self.transcript.scroll.value <= 2. * viewport.height);

        if quick_models {
            self.paint_quick_models(layer, Rect::new(x, viewport.y + quick_top - self.transcript.scroll.value, width, quick_h), viewport);
        }

        let mut hints = vec![];
        let placed_len = self.transcript.placed.len();
        for index in 0..placed_len {
            let p_key = self.transcript.placed[index].key.clone();
            let p_top = self.transcript.placed[index].top;
            let p_height = self.transcript.placed[index].height;
            let p_sender = self.transcript.placed[index].sender;
            let p_item = self.transcript.placed[index].item.clone();
            let reading_anchor = matches!(&self.transcript.reading, Reading::Position(pos) if !pos.follow && pos.key.as_ref() == Some(&p_key));
            let disc_anchor = owners.get(&p_key).is_some_and(|row| {
                matches!(&self.transcript.reading, Reading::Disclosure(pos) if pos.key.as_ref().is_some_and(|k| row.anchor(k).is_some()))
            });
            if !reading_anchor && !disc_anchor && (p_top + p_height < top || p_top > bottom) {
                continue;
            }
            let mut row = if let Some(owner) = owners.remove(&p_key) {
                owner
            } else {
                let mut owner = MessageRow::new(p_item.clone(), &session);
                owner.measure(bubble_width, &session, &self.controller, &mut self.services.renderer, s);
                owner
            };
            row.item = p_item;
            row.horizontal = self.transcript.horizontal.value;
            let upper = if index > 0 && self.transcript.placed[index - 1].sender == p_sender { 0. } else { 12. * s };
            let lower = if self.transcript.placed.get(index + 1).is_some_and(|next| next.sender == p_sender) { 0. } else { 12. * s };
            row.corners = [upper, upper, lower, lower];
            let screen_top = viewport.y + p_top - self.transcript.scroll.value;
            if screen_top + p_height >= viewport.y && screen_top <= viewport.y + viewport.height {
                row.rect = Rect::new(x + if p_sender == tau_net::EventRole::User { width - bubble_width } else { 0. }, screen_top, bubble_width, p_height);
                self.paint_row(&row, layer, viewport, &mut hints);
            } else {
                row.rect = Rect::new(0., 0., 0., 0.);
            }
            self.transcript.rows.push(row);
        }
        self.transcript.hints = hints;
        self.services.renderer.order_messages(self.transcript.placed.iter().flat_map(|p| p.text_keys.iter().cloned()));
        let pinned: HashSet<String> = self.transcript.rows.iter().flat_map(|row| row.text_keys(&session)).collect();
        self.services.renderer.trim_messages(&pinned);

        if self.transcript.selecting
            && let Some(press) = self.ui.interact.pressed.filter(|p| p.key == Transcript::selection_key())
            && let Some(caret) = self.services.renderer.nearest_text(press.point)
        {
            self.ui.dirty |= self.services.renderer.extend_selection(caret);
        }
        minimap::paint(
            &mut self.transcript,
            &session,
            &self.controller,
            &mut self.services.renderer,
            layer,
            viewport,
            s,
            &self.ui.interact,
            &mut self.ui.dirty,
        );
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

        if let Event::Hover(Some(point)) = *event
            && let Some(auto) = &mut self.transcript.autoscroll
        {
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
        if let Event::Down { point, .. } = *event
            && contains(viewport, point)
        {
            if self.cancel_autoscroll() {
                self.ui.interact.pressed = None;
                return true;
            }
            self.transcript.history_attempt = None;
        }
        let (handled_map, scrolled_map) = minimap::route(
            &mut self.transcript,
            viewport,
            s,
            event,
            &mut self.ui.interact,
        );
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
        if let Event::Down { point, .. } = *event
            && contains(viewport, point)
        {
            self.transcript.minimap.jump = None;
        }

        let mut child = false;
        if self.controller.quick_start(&session) {
            let (x, width) = transcript_columns(viewport, s);
            let cwd_focused = self.ui.interact.focus == Some(super::kit::Field::DraftCwd);
            let quick_h = quick_models_height(&self.controller, &self.composer, cwd_focused, s, width);
            let quick_top = if self.controller.chats[&session].feed.order.is_empty() {
                ((viewport.height - quick_h) / 2.).max(12. * s)
            } else {
                12. * s
            };
            child = self.route_quick_models(Rect::new(x, viewport.y + quick_top - self.transcript.scroll.value, width, quick_h), viewport, event);
        }

        let mut toggle = None;
        if !child {
            let rows = self.transcript.rows.clone();
            for row in rows.iter().rev() {
                let (handled, t) = self.route_row(row, viewport, event);
                if t.is_some() { toggle = t; }
                if handled { child = true; break; }
            }
        }
        if let Some((key, open)) = toggle {
            self.toggle_disclosure(key, open);
        }

        let sel_key = Transcript::selection_key();
        match *event {
            Event::Down { pointer, point, touch: false } if !child && contains(viewport, point) => {
                if let Some(caret) = self.services.renderer.nearest_text(point) {
                    self.services.renderer.begin_selection(caret);
                    self.transcript.selecting = true;
                    self.ui.interact.focus = None;
                    self.ui.interact.pressed = Some(PointerPress {
                        key: sel_key,
                        pointer,
                        start: point,
                        point,
                        touch: false,
                        dragged: false,
                        claimed: true,
                        started: Instant::now(),
                    });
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
                if !p.dragged
                    && let Some(link) = self.services.renderer.hit_link(point)
                {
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
        if let Event::Up { pointer, .. } = *event
            && press_before.is_some_and(|p| p.pointer == pointer)
        {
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
        if let Event::Hover(Some(point)) = *event
            && !child
            && contains(viewport, point)
        {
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
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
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
            id: format!("event-{img_order}"),
            order: img_order,
            entry_id: img_entry.clone(),
            phase: EventPhase::Saved,
            origin: Origin::default(),
            role: EventRole::Assistant,
            kind: EventKind::Text,
            text: "Here is a rendered chart preview.".into(),
            body_bytes: None,
            timestamp: None,
            timestamp_ms: None,
            tool_call_id: None,
            tool_name: None,
            tool_state: None,
            stop_reason: None,
            error_message: None,
            is_error: false,
            attachment: Some(ChatAttachment {
                source_path: None,
                kind: AttachmentKind::Image,
                file_name: "chart.png".into(),
                caption: Some("Rendered preview".into()),
                size: Some(4096),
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
                id: format!("event-{base}"),
                order: base,
                entry_id: format!("entry-{base}"),
                phase: EventPhase::Saved,
                origin: Origin::default(),
                role: EventRole::User,
                kind: EventKind::Text,
                text: format!("User question {turn}: verify the minimap does not overlap this right-aligned bubble."),
                body_bytes: None,
                timestamp: None,
                timestamp_ms: None,
                tool_call_id: None,
                tool_name: None,
                tool_state: None,
                stop_reason: None,
                error_message: None,
                is_error: false,
                attachment: None,
            });
            events.push(tau_net::Event {
                id: format!("event-{}", base + 1),
                order: base + 1,
                entry_id: format!("entry-{}", base + 1),
                phase: EventPhase::Saved,
                origin: Origin::default(),
                role: EventRole::Assistant,
                kind: EventKind::Text,
                text: format!("### Section {turn}\n\nAssistant reply explaining layout geometry and markdown rendering.\n\n```rust\nlet width = max_w.min(900. * s);\n```\n- first bullet\n- second bullet"),
                body_bytes: None,
                timestamp: None,
                timestamp_ms: None,
                tool_call_id: None,
                tool_name: None,
                tool_state: None,
                stop_reason: None,
                error_message: None,
                is_error: false,
                attachment: None,
            });
        }
        headless.app.0.controller.preview("demo", events, QueueState::default(), None).expect("preview");
        headless.step(0.016);
        headless.step(0.016);

        // Mobile touch tap on already-focused composer must activate native IME focus.
        let s = headless.app.0.ui.scale;
        let bounds = headless.app.0.ui.bounds();
        let (_, _, editor_h, _, composer_top) = headless.app.0.composer.geometry(
            &headless.app.0.controller,
            &mut headless.app.0.services.renderer,
            true,
            s,
            bounds,
            "demo",
        );
        let tap = Vec2::new(bounds.x + bounds.width * 0.5, composer_top + 32. * s + editor_h * 0.5);
        headless.app.0.ui.interact.focus = Some(crate::app::ui::Field::Composer);
        headless.app.0.ui.native = None;
        headless.app.0.press(1, tap, true);
        headless.app.0.release(1, tap);
        assert!(headless.app.0.ui.native.is_some(), "touch tap on focused composer must set native input");
        assert!(headless.app.0.needs_redraw(), "touch tap must request a redraw");

        // Verify mobile layout has zero overlap between transcript rows and minimap strip.
        let map_left = bounds.x + bounds.width - minimap_strip_width(bounds.width, s);
        assert!(headless.app.0.transcript.scroll.max > 0., "fixture should scroll");
        for row in &headless.app.0.transcript.rows {
            if row.rect.width > 0. {
                assert!(
                    row.rect.x + row.rect.width < map_left,
                    "mobile row right {} overlapped minimap left {}",
                    row.rect.x + row.rect.width,
                    map_left
                );
            }
        }
        if let Ok(dir) = std::env::var("TAU_DUMP_MINIMAP_DIR") {
            let dir = PathBuf::from(dir);
            write_png(&dir.join("mobile-1080.png"), (1080, 2160), &headless.read_rgba8().unwrap());
            headless.app.0.ui.mobile = false;
            headless.set_scale_factor(1.0);
            for (name, w, h) in [("desktop-1280.png", 1280, 900), ("desktop-1920.png", 1920, 1080)] {
                headless.resize(w, h);
                headless.step(0.016);
                headless.step(0.016);
                write_png(&dir.join(name), (w, h), &headless.read_rgba8().unwrap());
            }
        }

        drop(headless);
        let _ = std::fs::remove_dir_all(root);
    }
}
