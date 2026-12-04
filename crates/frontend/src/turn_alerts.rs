use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tau_net::{PromptDisposition, ServerMessage, SessionStatus};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlertEvent {
    RequestPermission,
    Notify {
        session_id: String,
        title: String,
        body: String,
        is_error: bool,
    },
    Cancel {
        session_id: String,
    },
    ServiceActive(usize),
}

struct WatchedTurn {
    title: String,
    saw_running: bool,
    request_id: Option<String>,
}

struct Inner {
    watched: HashMap<String, WatchedTurn>,
    foreground: bool,
    selected: Option<String>,
    permission_requested: bool,
    sink: Option<Arc<dyn Fn(AlertEvent) + Send + Sync>>,
}

#[derive(Clone)]
pub struct TurnAlerts(Arc<Mutex<Inner>>);

impl Default for TurnAlerts {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Inner {
            watched: HashMap::new(),
            foreground: true,
            selected: None,
            permission_requested: false,
            sink: None,
        })))
    }
}

impl TurnAlerts {
    pub fn set_sink(&self, sink: impl Fn(AlertEvent) + Send + Sync + 'static) {
        if let Ok(mut guard) = self.0.lock() {
            guard.sink = Some(Arc::new(sink));
        }
    }

    pub fn watch(&self, session_id: &str, title: &str, request_id: Option<String>, already_running: bool) {
        let mut events = Vec::new();
        let sink = {
            let Ok(mut guard) = self.0.lock() else { return };
            if !guard.permission_requested {
                guard.permission_requested = true;
                events.push(AlertEvent::RequestPermission);
            }
            let title = clean_line(title, 80).unwrap_or_else(|| "Tau".into());
            match guard.watched.get_mut(session_id) {
                Some(entry) => {
                    entry.title = title;
                    entry.saw_running |= already_running;
                    if request_id.is_some() {
                        entry.request_id = request_id;
                    }
                }
                None => {
                    guard.watched.insert(
                        session_id.to_owned(),
                        WatchedTurn { title, saw_running: already_running, request_id },
                    );
                }
            }
            if !guard.foreground {
                events.push(AlertEvent::ServiceActive(guard.watched.len()));
            }
            guard.sink.clone()
        };
        emit(sink, events);
    }

    pub fn unwatch(&self, session_id: &str) {
        let mut events = Vec::new();
        let sink = {
            let Ok(mut guard) = self.0.lock() else { return };
            if guard.watched.remove(session_id).is_some() && !guard.foreground {
                events.push(AlertEvent::ServiceActive(guard.watched.len()));
            }
            guard.sink.clone()
        };
        emit(sink, events);
    }

    pub fn update_title(&self, session_id: &str, title: &str) {
        if let Ok(mut guard) = self.0.lock()
            && let Some(entry) = guard.watched.get_mut(session_id)
            && let Some(clean) = clean_line(title, 80)
        {
            entry.title = clean;
        }
    }

    pub fn set_selected(&self, selected: Option<String>) {
        let mut events = Vec::new();
        let sink = {
            let Ok(mut guard) = self.0.lock() else { return };
            if guard.foreground
                && let Some(id) = &selected
                && guard.selected.as_deref() != Some(id.as_str())
            {
                events.push(AlertEvent::Cancel { session_id: id.clone() });
            }
            guard.selected = selected;
            guard.sink.clone()
        };
        emit(sink, events);
    }

    /// Update app foreground state and return the active watched-turn count.
    pub fn set_foreground(&self, foreground: bool) -> usize {
        let mut events = Vec::new();
        let (count, sink) = {
            let Ok(mut guard) = self.0.lock() else { return 0 };
            guard.foreground = foreground;
            if foreground {
                events.push(AlertEvent::ServiceActive(0));
                if let Some(id) = guard.selected.clone() {
                    events.push(AlertEvent::Cancel { session_id: id });
                }
            }
            (guard.watched.len(), guard.sink.clone())
        };
        emit(sink, events);
        count
    }

    pub fn on_server_message(&self, message: &ServerMessage) {
        let mut events = Vec::new();
        let sink = {
            let Ok(mut guard) = self.0.lock() else { return };
            if guard.watched.is_empty() {
                return;
            }
            match message {
                ServerMessage::SessionState { session_id, status, detail, .. } => {
                    Self::handle_status(&mut guard, session_id, *status, detail.as_deref(), &mut events);
                }
                ServerMessage::SessionPage { sessions, .. } => {
                    for session in sessions {
                        if let Some(entry) = guard.watched.get_mut(&session.id)
                            && let Some(clean) = clean_line(&session.title, 80)
                        {
                            entry.title = clean;
                        }
                        if guard.watched.contains_key(&session.id) {
                            Self::handle_status(
                                &mut guard,
                                &session.id,
                                session.status,
                                session.detail.as_deref(),
                                &mut events,
                            );
                        }
                    }
                }
                ServerMessage::Response { request_id, ok, disposition, error, .. } => {
                    let matched = guard
                        .watched
                        .iter()
                        .find(|(_, entry)| entry.request_id.as_deref() == Some(request_id.as_str()))
                        .map(|(id, _)| id.clone());
                    if let Some(session_id) = matched {
                        if !ok {
                            if let Some(entry) = guard.watched.remove(&session_id) {
                                if !guard.foreground || guard.selected.as_deref() != Some(session_id.as_str()) {
                                    let body = error
                                        .as_deref()
                                        .and_then(|s| clean_line(s, 180))
                                        .unwrap_or_else(|| "Message failed".into());
                                    events.push(AlertEvent::Notify {
                                        session_id,
                                        title: entry.title,
                                        body,
                                        is_error: true,
                                    });
                                }
                                if !guard.foreground {
                                    events.push(AlertEvent::ServiceActive(guard.watched.len()));
                                }
                            }
                        } else if matches!(disposition, Some(PromptDisposition::Handled)) {
                            guard.watched.remove(&session_id);
                            if !guard.foreground {
                                events.push(AlertEvent::ServiceActive(guard.watched.len()));
                            }
                        }
                    }
                }
                _ => {}
            }
            guard.sink.clone()
        };
        emit(sink, events);
    }

    fn handle_status(
        guard: &mut Inner,
        session_id: &str,
        status: SessionStatus,
        detail: Option<&str>,
        events: &mut Vec<AlertEvent>,
    ) {
        let Some(entry) = guard.watched.get_mut(session_id) else { return };
        match status {
            SessionStatus::Running => {
                entry.saw_running = true;
            }
            SessionStatus::Error => {
                let entry = guard.watched.remove(session_id).unwrap();
                if !guard.foreground || guard.selected.as_deref() != Some(session_id) {
                    let body = detail
                        .and_then(|s| clean_line(s, 180))
                        .unwrap_or_else(|| "Turn failed".into());
                    events.push(AlertEvent::Notify {
                        session_id: session_id.to_owned(),
                        title: entry.title,
                        body,
                        is_error: true,
                    });
                }
                if !guard.foreground {
                    events.push(AlertEvent::ServiceActive(guard.watched.len()));
                }
            }
            SessionStatus::Idle | SessionStatus::Sleeping => {
                if !entry.saw_running {
                    return;
                }
                let entry = guard.watched.remove(session_id).unwrap();
                if !guard.foreground || guard.selected.as_deref() != Some(session_id) {
                    let body = detail
                        .and_then(|s| clean_line(s, 180))
                        .unwrap_or_else(|| "Turn finished".into());
                    events.push(AlertEvent::Notify {
                        session_id: session_id.to_owned(),
                        title: entry.title,
                        body,
                        is_error: false,
                    });
                }
                if !guard.foreground {
                    events.push(AlertEvent::ServiceActive(guard.watched.len()));
                }
            }
        }
    }
}

fn emit(sink: Option<Arc<dyn Fn(AlertEvent) + Send + Sync>>, events: Vec<AlertEvent>) {
    if let Some(sink) = sink {
        for event in events {
            sink(event);
        }
    }
}

fn clean_line(raw: &str, max_chars: usize) -> Option<String> {
    let mut out = String::new();
    let mut prev_space = true;
    for ch in raw.chars() {
        let c = if ch.is_whitespace() { ' ' } else { ch };
        if c == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        out.push(c);
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= max_chars {
        return Some(trimmed.to_owned());
    }
    let prefix: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    Some(format!("{prefix}…"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tau_net::SessionSummary;

    fn capture(alerts: &TurnAlerts) -> Arc<Mutex<Vec<AlertEvent>>> {
        let log = Arc::new(Mutex::new(Vec::new()));
        let copy = log.clone();
        alerts.set_sink(move |ev| copy.lock().unwrap().push(ev));
        log
    }

    fn state(session_id: &str, status: SessionStatus, detail: Option<&str>) -> ServerMessage {
        ServerMessage::SessionState {
            session_id: session_id.into(),
            revision: 1,
            restore_review: None,
            status,
            detail: detail.map(str::to_owned),
            context_usage: None,
        }
    }

    #[test]
    fn phone_started_turn_notifies_on_finish_and_stops_service_when_backgrounded() {
        let alerts = TurnAlerts::default();
        let log = capture(&alerts);
        alerts.set_selected(Some("chat-a".into()));
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![AlertEvent::Cancel { session_id: "chat-a".into() }]
        );

        alerts.watch("chat-a", "Deploy fix", Some("req-1".into()), false);
        assert_eq!(std::mem::take(&mut *log.lock().unwrap()), vec![AlertEvent::RequestPermission]);

        // Initial idle snapshot before run starts must not trigger early notification.
        alerts.on_server_message(&state("chat-a", SessionStatus::Idle, None));
        assert!(log.lock().unwrap().is_empty());

        // Backgrounding reports 1 active turn.
        assert_eq!(alerts.set_foreground(false), 1);

        // Turn started on another device is ignored.
        alerts.on_server_message(&state("desktop-chat", SessionStatus::Running, None));
        alerts.on_server_message(&state("desktop-chat", SessionStatus::Idle, None));
        assert!(log.lock().unwrap().is_empty());

        // Phone-started turn runs and finishes -> notify + stop service.
        alerts.on_server_message(&state("chat-a", SessionStatus::Running, None));
        alerts.on_server_message(&state("chat-a", SessionStatus::Idle, None));
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![
                AlertEvent::Notify {
                    session_id: "chat-a".into(),
                    title: "Deploy fix".into(),
                    body: "Turn finished".into(),
                    is_error: false,
                },
                AlertEvent::ServiceActive(0),
            ]
        );
    }

    #[test]
    fn error_and_rejected_prompt_notify_with_error_detail() {
        let alerts = TurnAlerts::default();
        let log = capture(&alerts);
        alerts.watch("chat-err", "Build", Some("r1".into()), false);
        log.lock().unwrap().clear();
        assert_eq!(alerts.set_foreground(false), 1);

        alerts.on_server_message(&state("chat-err", SessionStatus::Error, Some("Provider timeout\nretrying")));
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![
                AlertEvent::Notify {
                    session_id: "chat-err".into(),
                    title: "Build".into(),
                    body: "Provider timeout retrying".into(),
                    is_error: true,
                },
                AlertEvent::ServiceActive(0),
            ]
        );

        alerts.watch("chat-rej", "Draft", Some("r2".into()), false);
        log.lock().unwrap().clear();
        alerts.on_server_message(&ServerMessage::Response {
            request_id: "r2".into(),
            ok: false,
            session_id: None,
            draft: None,
            disposition: None,
            uncertain: false,
            outcome: None,
            notice: None,
            error: Some("Working directory invalid".into()),
        });
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![
                AlertEvent::Notify {
                    session_id: "chat-rej".into(),
                    title: "Draft".into(),
                    body: "Working directory invalid".into(),
                    is_error: true,
                },
                AlertEvent::ServiceActive(0),
            ]
        );
    }

    #[test]
    fn foreground_same_chat_is_silent_but_other_chat_notifies_and_abort_unwatches() {
        let alerts = TurnAlerts::default();
        let log = capture(&alerts);
        alerts.set_selected(Some("chat-1".into()));

        // Same chat in foreground: no notification.
        alerts.watch("chat-1", "Current", None, false);
        log.lock().unwrap().clear();
        alerts.on_server_message(&state("chat-1", SessionStatus::Running, None));
        alerts.on_server_message(&state("chat-1", SessionStatus::Idle, None));
        assert!(log.lock().unwrap().is_empty());

        // Different chat finishes while viewing chat-2 in foreground: notifies.
        alerts.watch("chat-1", "Background tab", None, false);
        alerts.set_selected(Some("chat-2".into()));
        log.lock().unwrap().clear();
        alerts.on_server_message(&state("chat-1", SessionStatus::Running, None));
        alerts.on_server_message(&state("chat-1", SessionStatus::Idle, None));
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![AlertEvent::Notify {
                session_id: "chat-1".into(),
                title: "Background tab".into(),
                body: "Turn finished".into(),
                is_error: false,
            }]
        );

        // Aborted turn is unwatched and silent.
        alerts.watch("chat-3", "Aborted", None, true);
        alerts.unwatch("chat-3");
        log.lock().unwrap().clear();
        alerts.on_server_message(&state("chat-3", SessionStatus::Idle, None));
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn reconnect_session_page_updates_title_and_completes_finished_turn() {
        let alerts = TurnAlerts::default();
        let log = capture(&alerts);
        alerts.watch("chat-r", "New chat", Some("r".into()), true);
        log.lock().unwrap().clear();
        assert_eq!(alerts.set_foreground(false), 1);

        let summary = SessionSummary {
            id: "chat-r".into(),
            project_id: "general".into(),
            title: "Auto-titled summary".into(),
            status: SessionStatus::Idle,
            detail: None,
            context_usage: None,
            model: None,
            thinking_level: None,
            cwd: None,
            parent_id: None,
            created_at_ms: 0,
            updated_at_ms: 1,
            head_seq: 2,
        };
        alerts.on_server_message(&ServerMessage::SessionPage {
            catalog_id: "c".into(),
            revision: 1,
            after: None,
            next: None,
            sessions: vec![summary],
            states: Default::default(),
        });
        assert_eq!(
            std::mem::take(&mut *log.lock().unwrap()),
            vec![
                AlertEvent::Notify {
                    session_id: "chat-r".into(),
                    title: "Auto-titled summary".into(),
                    body: "Turn finished".into(),
                    is_error: false,
                },
                AlertEvent::ServiceActive(0),
            ]
        );
    }
}
