use super::kit::{ButtonHit, Cursor, held_hit, key_pair, route_buttons};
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
                &p.request.id == id && matches!(p.request.command, ClientCommand::QueueControl { .. } | ClientCommand::Abort { .. })
            })
        }) {
            EventRole::System
        } else {
            EventRole::User
        }
    }
    pub fn stamp(&self, chat: &Chat) -> u64 {
        let mut hash = std::hash::DefaultHasher::new();
        let feed = &chat.feed;
        if let Some(id) = self.root(chat) {
            for id in std::iter::once(id).chain(feed.children.get(id).into_iter().flatten().map(String::as_str)) {
                feed.event(id).hash(&mut hash);
                feed.bodies.get(id).hash(&mut hash);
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

#[derive(Clone)]
pub(super) struct Disclosure {
    pub key: String,
    pub open: Option<bool>,
    pub label: String,
    pub error: bool,
    pub top: f32,
}
impl Disclosure {
    fn new(key: String) -> Self {
        Self { key, open: None, label: String::new(), error: false, top: 0. }
    }
    fn height(&self, s: f32) -> f32 {
        if self.open.is_some() { 28. * s } else { 18. * s }
    }
    fn rect(&self, x: f32, top: f32, width: f32, s: f32) -> Rect {
        Rect::new(x - 4. * s, top + self.top, width + 8. * s, self.height(s))
    }
    fn hit(&self, row_key: &str, x: f32, top: f32, width: f32, clip: Rect, s: f32) -> Option<ButtonHit<(String, bool)>> {
        let open = self.open?;
        let r = self.rect(x, top, width, s);
        Some(ButtonHit::rounded((self.key.clone(), !open), key_pair(&("disc", row_key), &self.key), r, clip, 4. * s, true))
    }
    fn paint(&self, row_key: &str, layer: &mut Layer, renderer: &mut Renderer, interact: &mut super::UiInteract, x: f32, top: f32, width: f32, clip: Rect, s: f32) {
        let r = self.rect(x, top, width, s);
        let ink = if self.error { 0xffb4ab } else { 0xb7c2ce };
        let inset = if let Some(open) = self.open {
            renderer.clipped_icon(layer, if open { Icon::ChevronDown } else { Icon::ChevronRight }, Rect::new(x, r.y + 6. * s, 14. * s, 14. * s), ink, clip);
            18. * s
        } else {
            0.
        };
        renderer.clipped_label(layer, &self.label, Rect::new(x + inset, r.y + 5. * s, width - inset, 20. * s), if self.open.is_some() { 12. * s } else { 11. * s }, color(ink), false, clip);
        if self.open.is_some() {
            interact.highlight(layer, key_pair(&("disc", row_key), &self.key), r, [4. * s; 4], clip, true, false);
        }
    }
}

#[derive(Clone)]
pub(super) struct Section {
    pub heading: Disclosure,
    pub key: String,
    pub top: f32,
    pub height: f32,
    pub visible: bool,
}
impl Section {
    fn new(key: String) -> Self {
        Self { key: format!("{key}:text"), heading: Disclosure::new(key), top: 0., height: 0., visible: false }
    }
    fn measure(&mut self, source: &str, length: u64, missing: bool, limited: bool, width: f32, top: f32, session: &str, model: &Controller, renderer: &mut Renderer, s: f32) -> f32 {
        self.visible = length > 0 || !source.is_empty() || missing;
        if !self.visible { return top; }
        let large = length > 1200 || source.bytes().filter(|b| *b == b'\n').count() >= 16;
        let open = !large || model.chats[session].local.expansion.get(&self.heading.key).copied().unwrap_or(false);
        self.heading.open = large.then_some(open);
        self.heading.top = top;
        self.top = top + self.heading.height(s);
        self.height = 0.;
        if open {
            let mut text = if missing && source.is_empty() { "Loading…".into() } else { code(source) };
            if missing && !source.is_empty() { text.push_str("\n\n[More output is loading.]"); }
            if limited { text.push_str("\n\n[Preview limited. Fetch the complete message with Copy.]"); }
            self.height = renderer.message_height(&format!("{session}/{}", self.key), &text, width, 12. / 0.9 * s) + 6. * s;
        }
        self.top + self.height
    }
    fn paint(&self, row_key: &str, layer: &mut Layer, renderer: &mut Renderer, interact: &mut super::UiInteract, x: f32, top: f32, width: f32, session: &str, horizontal: f32, clip: Rect, s: f32) {
        if !self.visible { return; }
        self.heading.paint(row_key, layer, renderer, interact, x, top, width, clip, s);
        if self.height > 0. {
            let r = Rect::new(x, top + self.top, width, self.height);
            renderer.message(layer, &format!("{session}/{}", self.key), Vec2::new(x, r.y), intersect(clip, Rect::new(x, clip.y, width, clip.height)), horizontal);
        }
    }
}

#[derive(Clone)]
pub(super) struct ToolView {
    pub heading: Disclosure,
    pub input: Section,
    pub output: Section,
    pub open: bool,
}
impl ToolView {
    fn new(id: &str) -> Self {
        Self {
            heading: Disclosure::new(format!("tool:{id}")),
            input: Section::new(format!("tool:{id}:Input")),
            output: Section::new(format!("tool:{id}:Output")),
            open: false,
        }
    }
    fn measure(&mut self, id: &str, width: f32, session: &str, model: &Controller, renderer: &mut Renderer, s: f32) -> f32 {
        let chat = &model.chats[session];
        let feed = &chat.feed;
        let e = feed.event(id).unwrap();
        self.open = chat.local.expansion.get(&self.heading.key).copied().unwrap_or(false);
        self.heading.open = Some(self.open);
        self.heading.label = format!("Tool · {}{}", e.tool_name.as_deref().unwrap_or("tool"), feed.block_states.get(id).map(|s| format!(" · {}", s.as_str())).unwrap_or_default());
        let results: Vec<_> = if e.role == EventRole::Tool {
            vec![e]
        } else {
            feed.children.get(id).into_iter().flatten().filter_map(|id| feed.event(id)).filter(|e| e.kind == EventKind::Text && e.attachment.is_none()).collect()
        };
        let error = e.is_error || results.last().is_some_and(|e| e.is_error);
        self.heading.error = error;
        let mut top = 28. * s;
        if self.open {
            let output = results.iter().map(|e| e.text.as_str()).collect::<Vec<_>>().join("\n\n");
            let length = results.iter().map(|e| feed.bodies.get(&e.id).map_or(e.text.len() as u64, |b| b.length())).sum();
            let missing = results.iter().any(|e| feed.bodies.get(&e.id).is_some_and(|b| b.missing()));
            let limited = results.iter().any(|e| feed.bodies.get(&e.id).is_some_and(|b| b.limited));
            let input = if e.role == EventRole::Tool { String::new() } else { e.text.clone() };
            let input_body = (e.role != EventRole::Tool).then(|| feed.bodies.get(id)).flatten();
            let input_length = input_body.map_or(input.len() as u64, |b| b.length());
            let input_missing = input_body.is_some_and(|b| b.missing());
            let input_limited = input_body.is_some_and(|b| b.limited);
            self.input.heading.label = "Input".into();
            let label = if error { "Error" } else { "Output" };
            let key = format!("tool:{id}:{label}");
            if self.output.heading.key != key {
                self.output = Section::new(key);
            }
            self.output.heading.label = label.into();
            self.output.heading.error = error;
            top = self.input.measure(&input, input_length, input_missing, input_limited, width, top, session, model, renderer, s);
            top = self.output.measure(&output, length, missing, limited, width, top, session, model, renderer, s);
        }
        top + 8. * s
    }
}

/// Measured presentation metadata for one visible transcript row.
/// Zero retained controls, IDs, or hitboxes.
#[derive(Clone)]
pub(super) struct MessageRow {
    pub item: ItemId,
    pub key: String,
    pub disclosure: Option<Disclosure>,
    pub tool: Option<ToolView>,
    pub attachment: Option<(String, ChatAttachment)>,
    pub corners: [f32; 4],
    pub horizontal: f32,
    pub rect: Rect,
    timestamp: String,
}
impl MessageRow {
    pub fn new(item: ItemId, session: &str) -> Self {
        let disclosure = if let ItemId::Details { key, .. } = &item { Some(Disclosure::new(key.clone())) } else { None };
        let tool = if let ItemId::Tool(id) = &item { Some(ToolView::new(id)) } else { None };
        Self {
            key: item.key(session),
            item,
            disclosure,
            tool,
            attachment: None,
            corners: [0.; 4],
            horizontal: 0.,
            rect: Rect::new(0., 0., 0., 0.),
            timestamp: String::new(),
        }
    }
    pub fn text_keys(&self, session: &str) -> Vec<String> {
        if let Some(tool) = &self.tool {
            if !tool.open { return vec![]; }
            [&tool.input, &tool.output].into_iter().filter(|s| s.visible && s.height > 0.).map(|s| format!("{session}/{}", s.key)).collect()
        } else if self.disclosure.is_some() {
            vec![]
        } else {
            vec![self.key.clone()]
        }
    }
    pub fn anchor(&self, key: &str) -> Option<f32> {
        if let Some(d) = &self.disclosure {
            return (d.key == key).then_some(d.top);
        }
        let t = self.tool.as_ref()?;
        if t.heading.key == key { return Some(0.); }
        [&t.input, &t.output]
            .into_iter()
            .find(|s| t.open && s.visible && s.heading.open.is_some() && s.heading.key == key)
            .map(|s| s.heading.top)
    }
    pub fn interest(&self, chat: &Chat) -> Option<String> {
        if matches!(self.item, ItemId::Details { .. }) { None } else { self.item.root(chat).map(str::to_owned) }
    }
    pub fn measure(&mut self, width: f32, session: &str, model: &Controller, renderer: &mut Renderer, s: f32) -> f32 {
        let text_width = width - 28. * s;
        if let ItemId::Tool(id) = &self.item {
            return self.tool.as_mut().unwrap().measure(id, text_width - 16. * s, session, model, renderer, s);
        }
        if let Some(d) = &mut self.disclosure {
            let ItemId::Details { first, .. } = &self.item else { unreachable!() };
            let chat = &model.chats[session];
            let group = detail_group(chat, first);
            self.timestamp = clock::label(group.iter().find_map(|e| clock::event_ms(e)));
            d.open = Some(crate::feed::detail_group_state(&group, &chat.local).1);
            d.label = "Details".into();
            d.top = 26. * s;
            return 62. * s;
        }
        let chat = &model.chats[session];
        let ItemId::Message(id) = &self.item else { unreachable!() };
        let m = &chat.feed.messages[id];
        let event = m.event.as_deref().and_then(|id| chat.feed.event(id));
        let thinking = self.item.thinking(chat);
        let header = event.is_none_or(|e| e.role == EventRole::System || e.is_error || e.error_message.is_some());
        let mut source = match &m.body {
            MessageBody::Remote(id) => display_body(chat, id, self.item.sender(chat) == EventRole::User),
            MessageBody::Queue(id) if chat.feed.bodies.get(&format!("queued:{id}")).is_some_and(|b| b.missing()) => "Loading…".into(),
            _ => literal(m.text(&chat.feed, &chat.local)),
        };
        if m.event.is_none()
            && m.queue.is_none()
            && let Some(p) = m.intent.as_ref().and_then(|id| chat.local.pending.iter().find(|p| &p.request.id == id))
            && let Some(detail) = &p.detail
        {
            source = literal(&format!("{}\n{detail}", m.text(&chat.feed, &chat.local)));
        }
        self.attachment = event.and_then(|e| e.attachment.as_ref().map(|a| (e.entry_id.clone(), a.clone())));
        let height = renderer.message_height(&self.key, &source, text_width, if thinking { 12. * s } else { 16. * s });
        (if thinking { 6. } else if header { 62. } else { 40. }) * s
            + if source.is_empty() { 0. } else { height }
            + self.attachment.as_ref().map_or(0., |(_, f)| attachments::card_height(f) * s)
    }
    fn row_hit(&self, clip: Rect) -> ButtonHit<()> {
        ButtonHit {
            action: (),
            key: key_pair(&"row", &self.key),
            rect: self.rect,
            clip,
            corners: self.corners,
            enabled: true,
            info: None,
        }
    }
    fn disclosure_hits(&self, clip: Rect, s: f32) -> Vec<ButtonHit<(String, bool)>> {
        let x = self.rect.x + 14. * s;
        let width = self.rect.width - 28. * s;
        let mut hits = vec![];
        if let Some(d) = &self.disclosure
            && let Some(h) = d.hit(&self.key, x, self.rect.y, width, clip, s)
        {
            hits.push(h);
        }
        if let Some(t) = &self.tool {
            if let Some(h) = t.heading.hit(&self.key, x + 8. * s, self.rect.y, width - 8. * s, clip, s) {
                hits.push(h);
            }
            if t.open {
                for sec in [&t.input, &t.output] {
                    if sec.visible && let Some(h) = sec.heading.hit(&self.key, x + 16. * s, self.rect.y, width - 16. * s, clip, s) {
                        hits.push(h);
                    }
                }
            }
        }
        hits
    }
}

impl App {
    pub(super) fn open_row_menu(&mut self, row: &MessageRow, point: Vec2) {
        let Some(session) = self.controller.account.selected.as_deref() else { return; };
        let chat = &self.controller.chats[session];
        let mut options = if self.services.renderer.selected_text().is_some_and(|s| !s.is_empty()) {
            vec![("Copy selection".into(), MenuChoice::CopySelection)]
        } else {
            vec![]
        };
        if let ItemId::Message(id) = &row.item {
            options.extend(message_actions(chat, id, session));
        } else if let Some(id) = row.item.root(chat) {
            options.push((
                "Copy message".into(),
                MenuChoice::CopyDetails(session.into(), detail_group(chat, id).iter().map(|e| e.id.clone()).collect()),
            ));
        }
        let menu = Menu::new(point, Some(row.key.clone()), None, options, &self.controller);
        let _ = self.open_modal(ModalSpec::Menu(menu));
    }

    pub(super) fn check_row_long_press(&mut self, row: &MessageRow, clip: Rect) -> bool {
        let hits = [row.row_hit(clip)];
        if let Some(((), point)) = held_hit(&hits, &self.ui.interact) {
            self.ui.interact.pressed = None;
            self.open_row_menu(row, point);
            return true;
        }
        false
    }

    pub(super) fn paint_row(&mut self, row: &MessageRow, layer: &mut Layer, clip: Rect, hints: &mut Vec<(Rect, Info)>) {
        let Some(session) = self.controller.account.selected.clone() else { return; };
        let s = self.ui.scale;
        let r = row.rect;
        let user = row.item.sender(&self.controller.chats[&session]) == EventRole::User;
        layer.clipped_corners(r, row.corners, color(if user { 0x164e63 } else { 0x18212b }), clip);
        let pinned = self.modal.as_ref().and_then(super::Modal::menu_section) == Some(row.key.as_str());
        self.ui.interact.highlight(layer, key_pair(&"row", &row.key), r, row.corners, clip, true, pinned);
        let x = r.x + 14. * s;
        let width = r.width - 28. * s;
        if let Some(t) = &row.tool {
            layer.clipped_rect(Rect::new(x + 4. * s, r.y, width - 4. * s, r.height), color(0x111922), clip);
            t.heading.paint(&row.key, layer, &mut self.services.renderer, &mut self.ui.interact, x + 8. * s, r.y, width - 8. * s, clip, s);
            if t.open {
                t.input.paint(&row.key, layer, &mut self.services.renderer, &mut self.ui.interact, x + 16. * s, r.y, width - 16. * s, &session, row.horizontal, clip, s);
                t.output.paint(&row.key, layer, &mut self.services.renderer, &mut self.ui.interact, x + 16. * s, r.y, width - 16. * s, &session, row.horizontal, clip, s);
            }
            return;
        }
        let chat = &self.controller.chats[&session];
        let thinking = row.item.thinking(chat);
        let (timestamp, title, error) = match &row.item {
            ItemId::Message(id) => message_heading(chat, id),
            ItemId::Details { .. } => (row.timestamp.clone(), None, false),
            ItemId::Tool(_) => unreachable!(),
        };
        if !thinking {
            self.services.renderer.clipped_label(layer, &timestamp, Rect::new(x, r.y + 8. * s, width, 16. * s), 11. * s, color(if user { 0xa7bdc9 } else { 0x82909f }), false, clip);
        }
        if let Some(d) = &row.disclosure {
            d.paint(&row.key, layer, &mut self.services.renderer, &mut self.ui.interact, x, r.y, width, clip, s);
            return;
        }
        let text_top = r.y + if thinking { 0. } else if title.is_some() { 50. * s } else { 28. * s };
        if let Some(title) = title {
            self.services.renderer.clipped_label(layer, &title, Rect::new(x, r.y + 28. * s, width, 20. * s), 12. * s, color(if error { 0xffb4ab } else if user { 0x67d4ff } else { 0xa5b4fc }), true, clip);
        }
        self.services.renderer.message(layer, &row.key, Vec2::new(x, text_top), intersect(clip, Rect::new(x, clip.y, width, clip.height)), row.horizontal);
        if let Some((entry, file)) = &row.attachment {
            self.paint_attachment_card(layer, &session, entry, file, "chat", r, clip, hints);
        }
    }

    pub(super) fn route_row(&mut self, row: &MessageRow, clip: Rect, event: &Event<'_>) -> (bool, Option<(String, bool)>) {
        if row.rect.width <= 0. || row.rect.height <= 0. {
            return (false, None);
        }
        let Some(session) = self.controller.account.selected.clone() else { return (false, None); };
        if let Some((entry, file)) = &row.attachment
            && self.route_attachment_card(&session, entry, file, "chat", row.rect, clip, event)
        {
            return (true, None);
        }
        let s = self.ui.scale;
        // Hover over tool text sections gives Text cursor
        if let Event::Hover(Some(point)) = *event
            && let Some(t) = &row.tool
            && t.open
        {
            let x = row.rect.x + 14. * s + 16. * s;
            let width = row.rect.width - 28. * s - 16. * s;
            for sec in [&t.output, &t.input] {
                if sec.visible && sec.height > 0. {
                    let r = Rect::new(x, row.rect.y + sec.top, width, sec.height);
                    if contains(clip, point) && contains(r, point) {
                        self.ui.interact.hovered = Some((key_pair(&("sec", &row.key), &sec.key), Cursor::Text));
                        return (true, None);
                    }
                }
            }
        }
        let disc_hits = row.disclosure_hits(clip, s);
        if !disc_hits.is_empty() {
            let (handled, toggled, _) = route_buttons(&disc_hits, event, s, &mut self.ui.interact);
            if toggled.is_some() || handled {
                return (true, toggled);
            }
        }
        let row_hit = row.row_hit(clip);
        if let Event::Context(point) = *event
            && row_hit.contains(point)
        {
            self.open_row_menu(row, point);
            return (true, None);
        }
        if matches!(event, Event::Up { .. })
            && self.ui.interact.pressed.is_some_and(|p| p.key == row_hit.key && p.touch && !p.dragged && p.started.elapsed().as_millis() >= 450)
        {
            let p = self.ui.interact.pressed.take().unwrap().point;
            self.open_row_menu(row, p);
            return (true, None);
        }
        if let Event::Hover(Some(point)) = *event
            && row_hit.contains(point)
        {
            let text = row.disclosure.is_none() && row.tool.is_none() && self.services.renderer.hit_link(point).is_none();
            self.ui.interact.hovered = Some((row_hit.key, if text { Cursor::Text } else { Cursor::Pointer }));
            return (true, None);
        }
        if matches!(event, Event::Down { touch: false, .. }) {
            return (false, None);
        }
        let (handled, clicked, _) = route_buttons(&[row_hit], event, s, &mut self.ui.interact);
        if clicked.is_some()
            && let Event::Up { point, .. } = *event
            && let Some(link) = self.services.renderer.hit_link(point)
        {
            let result = self.open_modal(ModalSpec::Operation(Operation::Link(link)));
            self.report(result);
        }
        (handled, None)
    }
}

fn display_body(chat: &Chat, id: &str, user: bool) -> String {
    let e = chat.feed.event(id).unwrap();
    let body = chat.feed.bodies.get(id);
    let mut source = if e.attachment.is_none() && body.is_some_and(|b| b.missing()) {
        "Loading…".into()
    } else if user {
        literal(&e.text)
    } else {
        e.text.clone()
    };
    if let Some(error) = e.error_message.as_deref().filter(|s| !s.is_empty()) {
        if !source.is_empty() { source.push_str("\n\n"); }
        source.push_str(&literal(error));
        if crate::feed::codex_sign_in_error(error) {
            source.push_str("\n\n[Sign in to Codex](tau:codex-login)");
        }
    }
    if body.is_some_and(|b| b.limited) {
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
        ClientCommand::QueueControl { .. } | ClientCommand::Abort { .. } => "Queue action · ",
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
        if matches!(m.body, MessageBody::Remote(_)) && feed.incomplete.contains(&e.id) {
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
        let complete = !feed.incomplete.contains(&format!("queued:{qid}"));
        if !complete { actions.clear(); }
        if state.available {
            if complete { actions.push(("Edit".into(), MenuChoice::EditQueue(qid.clone(), q.revision, q.text.clone()))); }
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
