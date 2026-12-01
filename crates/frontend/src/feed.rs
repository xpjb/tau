//! Retained remote history. Nothing in this module is persisted or optimistically
//! invented: generations, ordering, queues and delivery receipts belong to taud.
use anyhow::{Result, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use tau_net::*;

/// Logical identities and body ownership, not UI descriptions. Ordered entries
/// refer to the durable outbox or verified feed; they never duplicate authored bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MessageId { Event(String), Request(String), Intent(String) }
impl MessageId {
    pub fn key(&self, scope: &str) -> String {
        match self {
            Self::Event(id) => format!("{scope}/{id}"),
            Self::Request(id) => format!("message:{scope}:{id}"),
            Self::Intent(id) => format!("pending:{id}"),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MessageBody { Remote(String), Queue(String), Local(String) }
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub event: Option<String>,
    pub queue: Option<String>,
    pub intent: Option<String>,
    pub body: MessageBody,
}
impl Message {
    pub fn text<'a>(&self, feed: &'a Feed, local: &'a crate::store::LocalChat) -> &'a str {
        match &self.body {
            MessageBody::Remote(id) => feed.event(id).map(|e| e.text.as_str()),
            MessageBody::Queue(id) => feed.queue.requests.iter().find(|q| &q.request_id == id).map(|q| q.text.as_str()),
            MessageBody::Local(id) => local.pending.iter().find(|p| &p.request.id == id).map(|p| p.text.as_str()),
        }.unwrap_or("")
    }
}

#[derive(Default)]
pub struct Feed {
    pub order: Vec<MessageId>,
    pub messages: HashMap<MessageId, Message>,
    pub generation: String,
    pub sequence: u64,
    pub events: BTreeMap<u64, Event>,
    by_id: HashMap<String, u64>,
    pub queue: QueueState,
    pub block_states: HashMap<String, ToolState>,
    pub parents: HashMap<String, String>,
    pub children: HashMap<String, Vec<String>>,
    pub before: Option<u64>,
    pub synchronized: bool,
    pub loading: bool,
    pub opening: bool,
    pub revision: u64,
}

impl Feed {
    /// Install display ownership at the model boundary, without retiring intent
    /// or executing anything. Receipt/content evidence remains in LocalChat.
    pub fn reconcile(&mut self, local: &crate::store::LocalChat) {
        use crate::store::Delivery;
        let mut order = Vec::new();
        let mut messages = HashMap::new();
        let mut requests = HashSet::new();
        let mut insert = |id: MessageId, message: Message| { order.push(id); messages.insert(order.last().unwrap().clone(), message); };
        for e in self.events.values() {
            if e.attachment.is_none() && e.error_message.is_none() && !e.is_error
                && (e.kind == EventKind::Hidden || matches!(e.kind, EventKind::Thinking | EventKind::Text)
                    && e.text.is_empty() && e.body_bytes.is_none()) { continue; }
            if e.attachment.is_none() && e.role == EventRole::Tool && self.parents.contains_key(&e.id) { continue; }
            let request = e.origin.request_id.as_deref()
                .filter(|_| e.role == EventRole::User && e.kind == EventKind::Text && e.attachment.is_none());
            if request.is_some_and(|id| !requests.insert(id.to_owned())) { continue; }
            insert(request.map_or_else(|| MessageId::Event(e.id.clone()), |id| MessageId::Request(id.into())), Message {
                event: Some(e.id.clone()), queue: None, intent: None,
                body: MessageBody::Remote(e.id.clone()),
            });
        }
        let represented = |id: &str| requests.contains(id) || self.queue.requests.iter().any(|q| q.request_id == id);
        let targets = |p: &crate::store::Pending, q: &QueuedRequest| match &p.request.command {
            ClientCommand::QueueControl { operation: QueueOperation::Edit { request_id, revision, .. }
                | QueueOperation::Delete { request_id, revision }, .. } => request_id == &q.request_id && q.revision <= revision.saturating_add(1),
            _ => false,
        };
        for p in &local.pending {
            let prompt = matches!(p.request.command, ClientCommand::Prompt { .. });
            if p.status != Delivery::Rejected && (prompt && represented(&p.request.id)
                || self.queue.requests.iter().any(|q| targets(p, q))) { continue; }
            let id = if prompt && !represented(&p.request.id) { MessageId::Request(p.request.id.clone()) }
                else { MessageId::Intent(p.request.id.clone()) };
            insert(id, Message { event: None, queue: None, intent: Some(p.request.id.clone()), body: MessageBody::Local(p.request.id.clone()) });
        }
        for q in &self.queue.requests {
            if requests.contains(&q.request_id) { continue; }
            let pending = local.pending.iter().rev().find(|p| targets(p, q)
                && matches!(p.status, Delivery::Sending | Delivery::Unconfirmed | Delivery::Accepted));
            let editing = pending.filter(|p| matches!(p.request.command, ClientCommand::QueueControl { operation: QueueOperation::Edit { .. }, .. }));
            insert(MessageId::Request(q.request_id.clone()), Message {
                event: None, queue: Some(q.request_id.clone()), intent: pending.map(|p| p.request.id.clone()),
                body: editing.map_or_else(|| MessageBody::Queue(q.request_id.clone()), |p| MessageBody::Local(p.request.id.clone())),
            });
        }
        self.children.clear();
        for e in self.events.values() {
            if let Some(parent) = self.parents.get(&e.id) { self.children.entry(parent.clone()).or_default().push(e.id.clone()); }
        }
        self.order = order;
        self.messages = messages;
        self.revision += 1;
    }

    pub(crate) fn resident_bytes(&self) -> usize {
        self.events.len() * 512
            + self.events.values().map(|event| event.text.len() + event.error_message.as_ref().map_or(0, String::len)
                + event.tool_name.as_ref().map_or(0, String::len) + event.stop_reason.as_ref().map_or(0, String::len)
                + event.attachment.as_ref().and_then(|file| file.caption.as_ref()).map_or(0, String::len)).sum::<usize>()
            + self.queue.requests.iter().map(|q| q.text.len() + 1024).sum::<usize>()
    }

    pub fn event(&self, id: &str) -> Option<&Event> {
        self.by_id.get(id).and_then(|n| self.events.get(n))
    }

    pub fn copy_ready(&self, ids: &[String]) -> Result<std::result::Result<String, Vec<String>>> {
        ensure!(ids.len() <= 4096, "Copy fewer than 4097 sections at a time");
        let mut seen = HashSet::new();
        let ids: Vec<&str> = ids.iter().map(String::as_str).filter(|id| seen.insert(*id)).collect();
        let mut missing = Vec::new();
        for &id in &ids {
            let Some(e) = self.event(id) else { continue; };
            if e.body_bytes.is_some() { missing.push(e.id.clone()); }
            for child_id in self.children.get(id).into_iter().flatten() {
                if let Some(child) = self.event(child_id) && child.body_bytes.is_some() {
                    missing.push(child.id.clone());
                }
            }
        }
        if !missing.is_empty() { return Ok(Err(missing)); }
        let mut parts = Vec::new();
        for &id in &ids {
            let Some(e) = self.event(id) else { continue; };
            if e.kind == EventKind::Text && e.role != EventRole::Tool {
                parts.push(message_text(e));
            } else if e.kind == EventKind::Thinking && e.role != EventRole::Tool {
                if !e.text.is_empty() { parts.push(format!("Thinking\n{}", e.text)); }
            } else {
                let mut tool = format!("Tool · {}", e.tool_name.as_deref().unwrap_or("tool"));
                if e.role != EventRole::Tool && !e.text.is_empty() { tool.push_str(&format!("\nInput\n{}", e.text)); }
                let orphan = [e];
                let child_events: Vec<&Event> = self.children.get(id).into_iter().flatten().filter_map(|c| self.event(c)).collect();
                let results: &[&Event] = if !child_events.is_empty() { child_events.as_slice() } else if e.role == EventRole::Tool { &orphan } else { &[] };
                for result in results {
                    if result.kind == EventKind::Text && !result.text.is_empty() {
                        tool.push_str(&format!("\n{}\n{}", if result.is_error { "Error" } else { "Output" }, result.text));
                    }
                }
                parts.push(tool);
            }
        }
        let text = parts.join("\n\n");
        ensure!(text.len() <= 64 * 1024 * 1024, "Clipboard output exceeds 64 MiB; copy fewer sections");
        Ok(Ok(text))
    }

    pub(crate) fn native_view(&mut self, view: crate::replica::View) -> Result<Vec<String>> {
        let mut ids = HashSet::new();
        let mut orders = HashSet::new();
        ensure!(
            view.events.iter().all(|e| !e.id.is_empty() && ids.insert(e.id.as_str()) && orders.insert(e.order)),
            "Duplicate native event identity/order"
        );
        let delivered: Vec<String> = view.events.iter()
            .filter(|e| e.role == EventRole::User && e.phase == EventPhase::Saved)
            .filter_map(|e| e.origin.request_id.clone())
            .collect();
        self.events.clear();
        self.by_id.clear();
        self.loading = false;
        self.synchronized = true;
        self.block_states = view.states;
        self.parents = view.parents;
        for event in view.events {
            self.by_id.insert(event.id.clone(), event.order);
            self.events.insert(event.order, event);
        }
        self.generation = view.generation;
        self.sequence = view.sequence;
        self.before = view.before;
        self.queue = view.queue;
        self.revision += 1;
        Ok(delivered)
    }
}

use crate::store::LocalChat;


pub(crate) fn is_detail_event(event: &Event) -> bool {
    event.attachment.is_none()
        && (matches!(event.kind, EventKind::Thinking | EventKind::Tool)
            || event.role == EventRole::Tool)
}

pub(crate) fn detail_group_state(group: &[&Event], local: &LocalChat) -> (String,bool) {
    let key = group.iter().map(|e|format!("details:{}",e.id)).find(|key|local.expansion.contains_key(key))
        .unwrap_or_else(||format!("details:{}",group[0].id));
    let open = local.expansion.get(&key).copied().unwrap_or_else(||group.iter().any(|e|local.expanded.contains(&e.id)));
    (key,open)
}

/// The same disclosure grouping used by rendering, operating on root headers only.
pub(crate) fn expanded_details(events: &[Event], local: &LocalChat) -> HashSet<String> {
    let visible = events.iter().filter(|e| {
        let empty = e.attachment.is_none() && e.error_message.is_none() && !e.is_error &&
            (e.kind == EventKind::Hidden || matches!(e.kind,EventKind::Thinking|EventKind::Text) && e.text.is_empty());
        !empty
    }).collect::<Vec<_>>();
    let mut open = HashSet::new(); let mut i=0;
    while i < visible.len() {
        if !is_detail_event(visible[i]) {i+=1;continue;}
        let start=i; while i<visible.len() && is_detail_event(visible[i]) {i+=1;}
        let group=&visible[start..i];
        if detail_group_state(group,local).1 {open.extend(group.iter().map(|e|e.id.clone()));}
    }
    open
}

pub(crate) fn message_text(event: &Event) -> String {
    match event.error_message.as_deref().filter(|e| !e.is_empty()) {
        Some(error) if event.text.is_empty() => error.into(),
        Some(error) => format!("{}\n\n{error}", event.text),
        None => event.text.clone(),
    }
}
pub(crate) fn codex_sign_in_error(error: &str) -> bool {
    error == tau_net::CODEX_SIGN_IN_REQUIRED || error.starts_with("Shared Codex access needs its primary owner's refresh")
}
