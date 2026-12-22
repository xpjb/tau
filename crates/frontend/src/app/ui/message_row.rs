//! Immediate-mode transcript row measurement, painting, and event routing directly over Feed + Placed.
use super::kit::{ButtonHit, Cursor, context_hit, held_hit, key_pair, route_buttons};
use super::{Event, Menu, MenuChoice, ModalSpec, Operation};
use crate::{
    app::{App, Info, attachments, code, literal},
    clock,
    controller::{Chat, Controller},
    feed::{MessageBody, MessageId},
    icons::Icon,
    render::{Layer, Renderer, color, contains, intersect},
};
use sanscale::{Rect, Vec2};
use std::hash::{Hash, Hasher};
use tau_net::{ChatAttachment, ClientCommand, EventKind, EventPhase, EventRole, QueueOperation, QueueRef};

#[derive(Clone, Debug)]
pub(in crate::app) enum ItemId {
    Message(MessageId),
    Details { key: String, first: String },
    Tool(String),
}
impl ItemId {
    pub fn key(&self, session: &str) -> String {
        match self {
            Self::Message(id) => id.key(session),
            Self::Details { key, .. } => format!("{session}/{key}"),
            Self::Tool(id) => format!("{session}/tool:{id}"),
        }
    }
    pub fn root<'a>(&'a self, chat: &'a Chat) -> Option<&'a str> {
        match self {
            Self::Message(id) => chat.feed.messages.get(id)?.event.as_deref(),
            Self::Details { first, .. } => Some(first),
            Self::Tool(id) => Some(id),
        }
    }
    fn thinking(&self, chat: &Chat) -> bool {
        let Self::Message(id) = self else { return false; };
        chat.feed.messages[id].event.as_deref().and_then(|id| chat.feed.event(id)).is_some_and(|e| e.kind == EventKind::Thinking)
    }
    pub fn sender(&self, chat: &Chat) -> EventRole {
        let Self::Message(id) = self else { return EventRole::Assistant; };
        let m = &chat.feed.messages[id];
        if let Some(e) = m.event.as_deref().and_then(|id| chat.feed.event(id)) {
            return if e.role == EventRole::Tool { EventRole::Assistant } else { e.role };
        }
        if m.queue.is_some() { return EventRole::User; }
        if m.intent.as_ref().is_some_and(|id| {
            chat.local.pending.iter().any(|p| {
                &p.request.id == id && matches!(p.request.command, ClientCommand::QueueControl { .. })
            })
        }) { EventRole::System } else { EventRole::User }
    }
    pub fn stamp(&self, chat: &Chat) -> u64 {
        let mut hash = std::hash::DefaultHasher::new();
        let feed = &chat.feed;
        if let Some(id) = self.root(chat) {
            for id in std::iter::once(id).chain(feed.children.get(id).into_iter().flatten().map(String::as_str)) {
                feed.event(id).hash(&mut hash);
                feed.block_states.get(id).map(|s| s.as_str()).hash(&mut hash);
            }
        }
        if let Self::Message(id) = self {
            let m = &feed.messages[id];
            m.body.hash(&mut hash);
            if let Some(q) = m.queue.as_ref().and_then(|id| feed.queue.requests.iter().find(|q| &q.request_id == id)) {
                q.hash(&mut hash);
                feed.queue.paused.hash(&mut hash);
            }
            if let Some(p) = m.intent.as_ref().and_then(|id| chat.local.pending.iter().find(|p| &p.request.id == id)) {
                (&p.text, &p.detail, p.status.label(), p.started_at_ms).hash(&mut hash);
            }
        }
        match self {
            Self::Details { first, .. } => {
                let group = detail_group(chat, first);
                crate::feed::detail_group_state(&group, &chat.local).1.hash(&mut hash);
                group.iter().find_map(|e| clock::event_ms(e)).hash(&mut hash);
            }
            Self::Tool(id) => {
                for key in [format!("tool:{id}"), format!("tool:{id}:Input"), format!("tool:{id}:Output"), format!("tool:{id}:Error")] {
                    chat.local.expansion.get(&key).hash(&mut hash);
                }
            }
            _ => {}
        }
        hash.finish()
    }
}

pub(in crate::app) fn is_detail(chat: &Chat, id: &MessageId) -> bool {
    chat.feed.messages[id].event.as_deref().and_then(|id| chat.feed.event(id)).is_some_and(crate::feed::is_detail_event)
}

pub(super) fn row_attachment<'a>(chat: &'a Chat, item: &ItemId) -> Option<(&'a str, &'a ChatAttachment)> {
    let ItemId::Message(id) = item else { return None; };
    let ev = chat.feed.event(chat.feed.messages.get(id)?.event.as_deref()?)?;
    ev.attachment.as_ref().map(|a| (ev.entry_id.as_str(), a))
}

fn disclosure_rect(x: f32, top: f32, y_off: f32, width: f32, open: Option<bool>, s: f32) -> Rect {
    Rect::new(x - 4. * s, top + y_off, width + 8. * s, if open.is_some() { 28. } else { 18. } * s)
}

#[allow(clippy::too_many_arguments)]
fn paint_disclosure(
    row_key: &str,
    key: &str,
    label: &str,
    open: Option<bool>,
    error: bool,
    x: f32,
    top: f32,
    y_off: f32,
    width: f32,
    clip: Rect,
    s: f32,
    offscreen: bool,
    layer: &mut Layer,
    renderer: &mut Renderer,
    interact: &mut super::UiInteract,
) {
    let r = disclosure_rect(x, top, y_off, width, open, s);
    let ink = if error { 0xffb4ab } else { 0xb7c2ce };
    let inset = if let Some(open) = open {
        renderer.clipped_icon(layer, if open { Icon::ChevronDown } else { Icon::ChevronRight }, Rect::new(x, r.y + 6. * s, 14. * s, 14. * s), ink, clip);
        18. * s
    } else { 0. };
    renderer.clipped_label(layer, label, Rect::new(x + inset, r.y + 5. * s, width - inset, 20. * s), if open.is_some() { 12. * s } else { 11. * s }, color(ink), false, clip);
    if !offscreen && open.is_some() {
        interact.highlight(layer, key_pair(&("disc", row_key), &key), r, [4. * s; 4], clip, true, false);
    }
}

struct ToolSection {
    key: String,
    label: &'static str,
    error: bool,
    open: Option<bool>,
    heading_top: f32,
    text_key: String,
    text_top: f32,
    text_height: f32,
}

struct ToolLayout {
    heading_key: String,
    heading_label: String,
    open: bool,
    error: bool,
    sections: Vec<ToolSection>,
    height: f32,
}

fn tool_layout(id: &str, width: f32, session: &str, model: &Controller, renderer: &mut Renderer, s: f32, force_measure: bool) -> ToolLayout {
    let chat = &model.chats[session];
    let feed = &chat.feed;
    let e = feed.event(id).unwrap();
    let heading_key = format!("tool:{id}");
    let open = chat.local.expansion.get(&heading_key).copied().unwrap_or(false);
    let heading_label = format!("Tool · {}{}", e.tool_name.as_deref().unwrap_or("tool"), feed.block_states.get(id).map(|st| format!(" · {}", st.as_str())).unwrap_or_default());
    let results: Vec<_> = if e.role == EventRole::Tool { vec![e] } else {
        feed.children.get(id).into_iter().flatten().filter_map(|c| feed.event(c)).filter(|c| c.kind == EventKind::Text && c.attachment.is_none()).collect()
    };
    let error = e.is_error || results.last().is_some_and(|c| c.is_error);
    let mut top = 28. * s;
    let mut sections = Vec::new();
    if open {
        let input = if e.role == EventRole::Tool { String::new() } else { e.text.clone() };
        let input_len = if e.role == EventRole::Tool { 0 } else { e.body_bytes.unwrap_or(input.len() as u64) };
        let input_lim = e.role != EventRole::Tool && e.body_bytes.is_some();
        let output = results.iter().map(|c| c.text.as_str()).collect::<Vec<_>>().join("\n\n");
        let output_len: u64 = results.iter().map(|c| c.body_bytes.unwrap_or(c.text.len() as u64)).sum();
        let output_lim = results.iter().any(|c| c.body_bytes.is_some());
        let out_label = if error { "Error" } else { "Output" };
        for (label, sec_err, source, len, lim) in [
            ("Input", false, input.as_str(), input_len, input_lim),
            (out_label, error, output.as_str(), output_len, output_lim),
        ] {
            if len == 0 && source.is_empty() { continue; }
            let key = format!("tool:{id}:{label}");
            let large = len > 1200 || source.bytes().filter(|&b| b == b'\n').count() >= 16;
            let sec_open = !large || chat.local.expansion.get(&key).copied().unwrap_or(false);
            let heading_open = large.then_some(sec_open);
            let heading_top = top;
            let text_top = top + if heading_open.is_some() { 28. } else { 18. } * s;
            let text_key = format!("{session}/{key}:text");
            let text_height = if sec_open {
                let h = if !force_measure && let Some(m) = renderer.messages.get(&text_key) {
                    m.view.height
                } else {
                    let mut text = code(source);
                    if lim { text.push_str("\n\n[Preview limited. Fetch the complete message with Copy.]"); }
                    renderer.message_height(&text_key, &text, width, 12. / 0.9 * s)
                };
                h + 6. * s
            } else { 0. };
            top = text_top + text_height;
            sections.push(ToolSection { key, label, error: sec_err, open: heading_open, heading_top, text_key, text_top, text_height });
        }
    }
    ToolLayout { heading_key, heading_label, open, error, sections, height: top + 8. * s }
}

fn message_source(chat: &Chat, id: &MessageId, user: bool) -> String {
    let m = &chat.feed.messages[id];
    let mut source = match &m.body {
        MessageBody::Remote(eid) => display_body(chat, eid, user),
        _ => literal(m.text(&chat.feed, &chat.local)),
    };
    if m.event.is_none() && m.queue.is_none()
        && let Some(p) = m.intent.as_ref().and_then(|pid| chat.local.pending.iter().find(|p| &p.request.id == pid))
        && let Some(detail) = &p.detail
    {
        source = literal(&format!("{}\n{detail}", m.text(&chat.feed, &chat.local)));
    }
    source
}

pub(super) fn inner_span(rect_x: f32, band_w: f32, s: f32) -> (f32, f32) {
    let pad = if band_w / s < 700. { 12. * s } else { 24. * s };
    let w = (band_w - pad * 2.).max(120. * s).min(960. * s);
    (rect_x + (band_w - w) * 0.5, w)
}

pub(super) fn measure_item(
    item: &ItemId,
    row_key: &str,
    width: f32,
    session: &str,
    model: &Controller,
    renderer: &mut Renderer,
    s: f32,
) -> (f32, Vec<String>, f32) {
    let (_, text_width) = inner_span(0., width, s);
    match item {
        ItemId::Tool(id) => {
            let tool_w = text_width - 16. * s;
            let tl = tool_layout(id, tool_w, session, model, renderer, s, true);
            let mut keys = Vec::new();
            let mut overflow = 0.0f32;
            for sec in &tl.sections {
                if sec.text_height > 0. {
                    if let Some(m) = renderer.messages.get(&sec.text_key) {
                        overflow = overflow.max(m.view.width - tool_w);
                    }
                    keys.push(sec.text_key.clone());
                }
            }
            (tl.height, keys, overflow)
        }
        ItemId::Details { .. } => (62. * s, vec![], 0.),
        ItemId::Message(id) => {
            let chat = &model.chats[session];
            let m = &chat.feed.messages[id];
            let event = m.event.as_deref().and_then(|eid| chat.feed.event(eid));
            let thinking = item.thinking(chat);
            let header = event.is_none_or(|e| e.role == EventRole::System || e.is_error || e.error_message.is_some());
            let source = message_source(chat, id, item.sender(chat) == EventRole::User);
            let height = renderer.message_height(row_key, &source, text_width, if thinking { 12. * s } else { 16. * s });
            let overflow = renderer.messages.get(row_key).map_or(0., |mv| (mv.view.width - text_width).max(0.));
            let total = (if thinking { 6. } else if header { 62. } else { 40. }) * s
                + if source.is_empty() { 0. } else { height }
                + event.and_then(|e| e.attachment.as_ref()).map_or(0., |f| attachments::card_height(f) * s);
            (total, vec![row_key.to_owned()], overflow)
        }
    }
}

pub(super) fn item_anchor(
    item: &ItemId,
    key: &str,
    width: f32,
    session: &str,
    model: &Controller,
    renderer: &mut Renderer,
    s: f32,
) -> Option<f32> {
    match item {
        ItemId::Details { key: k, .. } => (k == key).then_some(26. * s),
        ItemId::Tool(id) => {
            if key == format!("tool:{id}") { return Some(0.); }
            let (_, text_width) = inner_span(0., width, s);
            let tl = tool_layout(id, text_width - 16. * s, session, model, renderer, s, false);
            tl.sections.iter().find(|sec| sec.open.is_some() && sec.key == key).map(|sec| sec.heading_top)
        }
        ItemId::Message(_) => None,
    }
}

fn row_hit(row_key: &str, rect: Rect, corners: [f32; 4], clip: Rect) -> ButtonHit<()> {
    ButtonHit { action: (), key: key_pair(&"row", &row_key), rect, clip, corners, enabled: true, info: None }
}

impl App {
    pub(super) fn open_row_menu(&mut self, item: &ItemId, row_key: &str, point: Vec2) {
        let Some(session) = self.controller.account.selected.as_deref() else { return; };
        let chat = &self.controller.chats[session];
        let mut options = if self.services.renderer.selected_text().is_some_and(|s| !s.is_empty()) {
            vec![("Copy selection".into(), MenuChoice::CopySelection)]
        } else { vec![] };
        if let ItemId::Message(id) = item {
            options.extend(message_actions(chat, id, session));
        } else if let Some(id) = item.root(chat) {
            options.push(("Copy message".into(), MenuChoice::CopyDetails(session.into(), detail_group(chat, id).iter().map(|e| e.id.clone()).collect())));
        }
        let menu = Menu::new(point, Some(row_key.to_owned()), None, options, &self.controller);
        let _ = self.open_modal(ModalSpec::Menu(menu));
    }

    pub(super) fn check_placed_long_press(&mut self, item: &ItemId, row_key: &str, rect: Rect, clip: Rect) -> bool {
        let hits = [row_hit(row_key, rect, [0.; 4], clip)];
        if let Some(((), point)) = held_hit(&hits, &self.ui.interact) {
            self.ui.interact.pressed = None;
            self.open_row_menu(item, row_key, point);
            return true;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_placed(
        &mut self,
        item: &ItemId,
        row_key: &str,
        session: &str,
        rect: Rect,
        clip: Rect,
        horizontal: f32,
        offscreen: bool,
        layer: &mut Layer,
        hints: Option<&mut Vec<(Rect, Info)>>,
    ) {
        let s = self.ui.scale;
        let chat = &self.controller.chats[session];
        let user = item.sender(chat) == EventRole::User;
        let is_err = match item {
            ItemId::Message(id) => message_heading(chat, id).2,
            _ => false,
        };
        let (bg, accent, divider) = match item {
            ItemId::Details { .. } | ItemId::Tool(_) => (0x101720, None, 0x1d2733),
            ItemId::Message(_) if is_err => (0x2b1820, Some(0xe07078), 0x452430),
            ItemId::Message(_) if user => (0x1b2b3f, Some(0x4ca6d6), 0x25374c),
            ItemId::Message(_) => (0x131b24, None, 0x1d2733),
        };
        layer.clipped_rect(rect, color(bg), clip);
        if let Some(bar) = accent {
            layer.clipped_rect(Rect::new(rect.x, rect.y, (2.5 * s).max(2.), rect.height), color(bar), clip);
        }
        if !offscreen {
            let hairline = s.max(1.);
            layer.clipped_rect(Rect::new(rect.x, rect.y + rect.height - hairline, rect.width, hairline), color(divider), clip);
            let pinned = self.modal.as_ref().and_then(super::Modal::menu_section) == Some(row_key);
            if !pinned
                && self.ui.interact.hovered.is_some_and(|(k, _)| k == key_pair(&"row-hover", &row_key))
                && self.ui.interact.pressed.is_none()
                && self.ui.interact.hover.is_some_and(|p| contains(clip, p) && contains(rect, p))
            {
                layer.clipped_rect(rect, sanscale::Color([1., 1., 1., 0.003]), clip);
            }
            self.ui.interact.highlight(layer, key_pair(&"row", &row_key), rect, [0.; 4], clip, true, pinned);
        }
        let (x, width) = inner_span(rect.x, rect.width, s);
        match item {
            ItemId::Tool(id) => {
                let tl = tool_layout(id, width - 16. * s, session, &self.controller, &mut self.services.renderer, s, false);
                layer.clipped_rect(Rect::new(x + 4. * s, rect.y, width - 4. * s, rect.height), color(0x0d131a), clip);
                paint_disclosure(row_key, &tl.heading_key, &tl.heading_label, Some(tl.open), tl.error, x + 8. * s, rect.y, 0., width - 8. * s, clip, s, offscreen, layer, &mut self.services.renderer, &mut self.ui.interact);
                for sec in &tl.sections {
                    paint_disclosure(row_key, &sec.key, sec.label, sec.open, sec.error, x + 16. * s, rect.y, sec.heading_top, width - 16. * s, clip, s, offscreen, layer, &mut self.services.renderer, &mut self.ui.interact);
                    if sec.text_height > 0. {
                        let sx = x + 16. * s;
                        let sw = width - 16. * s;
                        self.services.renderer.message(layer, &sec.text_key, Vec2::new(sx, rect.y + sec.text_top), intersect(clip, Rect::new(sx, clip.y, sw, clip.height)), horizontal, offscreen);
                    }
                }
            }
            ItemId::Details { key, first } => {
                let chat = &self.controller.chats[session];
                let group = detail_group(chat, first);
                let timestamp = clock::label(group.iter().find_map(|e| clock::event_ms(e)));
                let open = crate::feed::detail_group_state(&group, &chat.local).1;
                self.services.renderer.clipped_label(layer, &timestamp, Rect::new(x, rect.y + 8. * s, width, 16. * s), 11. * s, color(0x82909f), false, clip);
                paint_disclosure(row_key, key, "Details", Some(open), false, x, rect.y, 26. * s, width, clip, s, offscreen, layer, &mut self.services.renderer, &mut self.ui.interact);
            }
            ItemId::Message(id) => {
                if !self.services.renderer.messages.contains_key(row_key) {
                    let chat = &self.controller.chats[session];
                    let thinking = item.thinking(chat);
                    let source = message_source(chat, id, user);
                    self.services.renderer.message_height(row_key, &source, width, if thinking { 12. * s } else { 16. * s });
                }
                let chat = &self.controller.chats[session];
                let thinking = item.thinking(chat);
                let (timestamp, title, error) = message_heading(chat, id);
                let attachment = row_attachment(chat, item).map(|(e, f)| (e.to_owned(), f.clone()));
                if !thinking {
                    self.services.renderer.clipped_label(layer, &timestamp, Rect::new(x, rect.y + 8. * s, width, 16. * s), 11. * s, color(if user { 0x9bb5cc } else { 0x82909f }), false, clip);
                }
                let text_top = rect.y + if thinking { 0. } else if title.is_some() { 50. * s } else { 28. * s };
                if let Some(title) = title {
                    self.services.renderer.clipped_label(layer, &title, Rect::new(x, rect.y + 28. * s, width, 20. * s), 12. * s, color(if error { 0xffb4ab } else if user { 0x67d4ff } else { 0xa5b4fc }), true, clip);
                }
                self.services.renderer.message(layer, row_key, Vec2::new(x, text_top), intersect(clip, Rect::new(x, clip.y, width, clip.height)), horizontal, offscreen);
                if let Some((entry, file)) = attachment {
                    let card_rect = Rect::new(x - 14. * s, rect.y, width + 28. * s, rect.height);
                    self.paint_attachment_card(layer, session, &entry, &file, "chat", card_rect, clip, hints);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn route_placed(
        &mut self,
        item: &ItemId,
        row_key: &str,
        session: &str,
        rect: Rect,
        clip: Rect,
        event: &Event<'_>,
    ) -> (bool, Option<(String, bool)>) {
        if rect.width <= 0. || rect.height <= 0. { return (false, None); }
        let s = self.ui.scale;
        let (x, width) = inner_span(rect.x, rect.width, s);
        let attachment = row_attachment(&self.controller.chats[session], item).map(|(e, f)| (e.to_owned(), f.clone()));
        if let Some((entry, file)) = attachment {
            let card_rect = Rect::new(x - 14. * s, rect.y, width + 28. * s, rect.height);
            if self.route_attachment_card(session, &entry, &file, "chat", card_rect, clip, event) {
                return (true, None);
            }
        }
        let mut disc_hits = Vec::new();
        match item {
            ItemId::Details { key, first } => {
                let chat = &self.controller.chats[session];
                let open = crate::feed::detail_group_state(&detail_group(chat, first), &chat.local).1;
                let r = disclosure_rect(x, rect.y, 26. * s, width, Some(open), s);
                disc_hits.push(ButtonHit::rounded((key.clone(), !open), key_pair(&("disc", row_key), key), r, clip, 4. * s, true));
            }
            ItemId::Tool(id) => {
                let tl = tool_layout(id, width - 16. * s, session, &self.controller, &mut self.services.renderer, s, false);
                if let Event::Hover(Some(point)) = *event && tl.open {
                    let (sx, sw) = (x + 16. * s, width - 16. * s);
                    for sec in tl.sections.iter().rev() {
                        if sec.text_height > 0. && contains(clip, point) && contains(Rect::new(sx, rect.y + sec.text_top, sw, sec.text_height), point) {
                            self.ui.interact.hovered = Some((key_pair(&("sec", row_key), &sec.text_key), Cursor::Text));
                            return (true, None);
                        }
                    }
                }
                let hr = disclosure_rect(x + 8. * s, rect.y, 0., width - 8. * s, Some(tl.open), s);
                disc_hits.push(ButtonHit::rounded((tl.heading_key.clone(), !tl.open), key_pair(&("disc", row_key), &tl.heading_key), hr, clip, 4. * s, true));
                for sec in &tl.sections {
                    if let Some(open) = sec.open {
                        let sr = disclosure_rect(x + 16. * s, rect.y, sec.heading_top, width - 16. * s, Some(open), s);
                        disc_hits.push(ButtonHit::rounded((sec.key.clone(), !open), key_pair(&("disc", row_key), &sec.key), sr, clip, 4. * s, true));
                    }
                }
            }
            ItemId::Message(_) => {}
        }
        if !disc_hits.is_empty() {
            let (handled, toggled, _) = route_buttons(&disc_hits, event, s, &mut self.ui.interact);
            if toggled.is_some() || handled { return (true, toggled); }
        }
        let hit = row_hit(row_key, rect, [0.; 4], clip);
        if let Some((_, point)) = context_hit(&[hit.clone()], event, &self.ui.interact) {
            if matches!(event, Event::Up { .. }) { self.ui.interact.pressed = None; }
            self.open_row_menu(item, row_key, point);
            return (true, None);
        }
        if let Event::Hover(Some(point)) = *event && hit.contains(point) {
            let text = matches!(item, ItemId::Message(_)) && self.services.renderer.hit_link(point).is_none();
            self.ui.interact.hovered = Some((key_pair(&"row-hover", &row_key), if text { Cursor::Text } else { Cursor::Pointer }));
            return (true, None);
        }
        if matches!(event, Event::Down { touch: false, .. }) { return (false, None); }
        let (handled, clicked, _) = route_buttons(&[hit], event, s, &mut self.ui.interact);
        if clicked.is_some()
            && let Event::Up { point, .. } = *event
        {
            let clicks = self.ui.interact.clicks.press(key_pair(&"row", &row_key), self.ui.input_serial, point, s * 4., std::time::Instant::now());
            if clicks == 2 && let Some(caret) = self.services.renderer.text_at(point, 10. * s, 16. * s) {
                self.services.renderer.select_word_at(&caret);
                self.open_row_menu(item, row_key, point);
            } else if clicks >= 3 && let Some(caret) = self.services.renderer.text_at(point, 10. * s, 16. * s) {
                self.services.renderer.select_message(&caret.key);
                self.open_row_menu(item, row_key, point);
            } else if let Some(link) = self.services.renderer.hit_link(point) {
                let result = self.open_modal(ModalSpec::Operation(Operation::Link(link)));
                self.report(result);
            }
        }
        (handled, None)
    }
}

fn display_body(chat: &Chat, id: &str, user: bool) -> String {
    let e = chat.feed.event(id).unwrap();
    let mut source = if user { literal(&e.text) } else { e.text.clone() };
    if let Some(error) = e.error_message.as_deref().filter(|s| !s.is_empty()) {
        if !source.is_empty() { source.push_str("\n\n"); }
        source.push_str(&literal(error));
        if crate::feed::codex_sign_in_error(error) {
            source.push_str("\n\n[Sign in to Codex](tau:codex-login)");
        }
    }
    if e.body_bytes.is_some() {
        source.push_str("\n\n[Preview limited. Fetch the complete message with Copy.]");
    }
    source
}

fn detail_group<'a>(chat: &'a Chat, root: &str) -> Vec<&'a tau_net::Event> {
    let order = &chat.feed.order;
    let Some(index) = order.iter().position(|id| chat.feed.messages[id].event.as_deref() == Some(root)) else { return vec![]; };
    let start = order[..index].iter().rposition(|id| !is_detail(chat, id)).map_or(0, |i| i + 1);
    order[start..].iter().take_while(|id| is_detail(chat, id)).filter_map(|id| chat.feed.messages[id].event.as_deref().and_then(|id| chat.feed.event(id))).collect()
}

fn message_heading(chat: &Chat, id: &MessageId) -> (String, Option<String>, bool) {
    let m = &chat.feed.messages[id];
    let pending = m.intent.as_ref().and_then(|id| chat.local.pending.iter().find(|p| &p.request.id == id));
    if let Some(e) = m.event.as_deref().and_then(|id| chat.feed.event(id)) {
        let error = e.is_error || e.error_message.is_some();
        let title = (e.role == EventRole::System || error).then(|| {
            if e.role == EventRole::User {
                if pending.is_some() { "You · synchronizing" } else { "You" }.into()
            } else if e.error_message.is_some() {
                "Assistant · Error".into()
            } else {
                format!(
                    "{}{}",
                    if e.role == EventRole::Assistant { "Tau" } else { "System" },
                    if e.phase == EventPhase::Live { " · writing" } else if e.phase == EventPhase::Interrupted { " · interrupted" } else { "" }
                )
            }
        });
        return (clock::label(clock::event_ms(e)), title, error);
    }
    if let Some(qid) = &m.queue {
        let q = chat.feed.queue.requests.iter().find(|q| &q.request_id == qid).unwrap();
        let title = if let Some(p) = pending.filter(|p| matches!(p.request.command, ClientCommand::QueueControl { .. })) {
            format!(
                "{} · {}",
                if matches!(p.request.command, ClientCommand::QueueControl { operation: QueueOperation::Edit { .. }, .. }) { "Queue edit" } else { "Queue delete" },
                if p.status == crate::store::Delivery::Unconfirmed { "unconfirmed · not resent" } else if p.status == crate::store::Delivery::Accepted { "accepted · synchronizing…" } else { "saving…" }
            )
        } else {
            format!("Queued{}", if chat.feed.queue.paused { " · held" } else { "" })
        };
        return (clock::label(q.timestamp_ms), Some(title), false);
    }
    let p = pending.unwrap();
    let prefix = match p.request.command {
        ClientCommand::QueueControl { operation: QueueOperation::Edit { .. }, .. } => "Queue edit · ",
        ClientCommand::QueueControl { operation: QueueOperation::Delete { .. }, .. } => "Queue delete · ",
        ClientCommand::QueueControl { .. } => "Queue action · ",
        _ => "",
    };
    (clock::label(p.started_at_ms), Some(format!("{prefix}{}", p.status.label())), matches!(p.status, crate::store::Delivery::Rejected | crate::store::Delivery::Unconfirmed))
}

fn message_actions(chat: &Chat, id: &MessageId, session: &str) -> Vec<(String, MenuChoice)> {
    let feed = &chat.feed;
    let m = &feed.messages[id];
    let text = m.text(feed, &chat.local);
    let mut copied = m.event.as_deref().and_then(|id| feed.event(id)).filter(|_| matches!(m.body, MessageBody::Remote(_))).map(crate::feed::message_text).unwrap_or_else(|| text.into());
    if m.event.is_none()
        && m.queue.is_none()
        && let Some(detail) = m.intent.as_ref().and_then(|id| chat.local.pending.iter().find(|p| &p.request.id == id)).and_then(|p| p.detail.as_deref())
    {
        copied.push_str(&format!("\n{detail}"));
    }
    let mut actions = vec![("Copy text".into(), MenuChoice::Copy(copied))];
    if let Some(e) = m.event.as_deref().and_then(|id| feed.event(id)) {
        if matches!(m.body, MessageBody::Remote(_)) && e.body_bytes.is_some() {
            actions = vec![("Fetch complete message to copy".into(), MenuChoice::CopyDetails(session.into(), vec![e.id.clone()]))];
        }
        if e.error_message.as_deref().is_some_and(crate::feed::codex_sign_in_error) {
            actions.push(("Sign in to Codex".into(), MenuChoice::CodexLogin(session.into())));
        }
        if e.phase == EventPhase::Saved {
            actions.push(("Fork here".into(), MenuChoice::Fork(e.entry_id.clone())));
        }
    } else if let Some(qid) = &m.queue {
        if m.intent.is_some() { return actions; }
        let state = &feed.queue;
        let (index, q) = state.requests.iter().enumerate().find(|(_, q)| &q.request_id == qid).unwrap();
        if state.available {
            actions.push(("Edit".into(), MenuChoice::EditQueue(qid.clone(), q.revision, q.text.clone())));
            actions.push(("Delete".into(), MenuChoice::Queue(QueueOperation::Delete { request_id: qid.clone(), revision: q.revision })));
            actions.push(("Run through here, then pause".into(), MenuChoice::Queue(QueueOperation::Prefix { run_id: state.run_id.clone(), requests: state.requests[..=index].iter().map(|q| QueueRef { request_id: q.request_id.clone(), revision: q.revision }).collect(), boundary: "turn".into() })));
        }
    } else if let Some(p) = m.intent.as_ref().and_then(|id| chat.local.pending.iter().find(|p| &p.request.id == id)) {
        if matches!(p.status, crate::store::Delivery::Rejected | crate::store::Delivery::Unconfirmed) && matches!(p.request.command, ClientCommand::Prompt { .. }) {
            actions.push(("Restore draft".into(), MenuChoice::Restore(p.request.id.clone())));
            actions.push(("Retry saved message".into(), MenuChoice::RetryPending(p.request.id.clone())));
        }
        actions.push(("Dismiss".into(), MenuChoice::Dismiss(p.request.id.clone())));
    }
    actions
}
