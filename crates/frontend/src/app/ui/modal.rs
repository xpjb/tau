//! Active modal layer: Settings, Form (topics + operations + outbox), ImageViewer, and Context Menu.
//! No retained widgets; each modal pairs geometry helpers with plain paint and route procedures.
use super::kit::{
    ButtonHit, ButtonStyle, Field, Scroll, UiInteract, key_pair, paint_button, paint_editor,
    route_buttons, route_editor, route_tab, update_editor,
};
use super::settings::{SettingsModal, SettingsTab, paint_settings, route_settings};
use super::{Event, Services, Ui};
use crate::{
    app::PlatformAction,
    controller::Controller,
    editor::Editor,
    icons::Icon,
    notice::DownloadTarget,
    render::{Layer, Renderer, color, contains, intersect},
};
use anyhow::Result;
use sanscale::{Rect, Vec2};
use std::path::PathBuf;
use tau_net::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum TopicEdit {
    New,
    Rename(String),
    Prompt(String),
    Delete(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum Operation {
    Rename(String),
    Delete(String),
    Agent(String, String),
    Queue { session: String, id: String, revision: u64, text: String },
    Link(String),
    Outbox(usize),
    Inspect(String),
    ForgetControl(String),
    ForgetRecovered(String),
    Review(String),
}

#[derive(Clone, Debug)]
pub(in crate::app) struct ImageSpec {
    pub target: DownloadTarget,
    pub path: PathBuf,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum MenuChoice {
    Noop,
    CodexLogin(String),
    MoveMenu(String),
    ContextBack,
    MoveChat(String, String),
    RenameProject(String),
    ProjectPrompt(String),
    DeleteProject(String),
    AgentSetting(String, String),
    Rename(String),
    Clone(String),
    Sleep(String),
    Delete(String),
    ReviewRestore(String),
    CopyRecoveredDraft(String),
    ForgetRecovered(String),
    Copy(String),
    CopyDetails(String, Vec<String>),
    CopySelection,
    Fork(String),
    Queue(QueueOperation),
    EditQueue(String, u64, String),
    Restore(String),
    RetryPending(String),
    Dismiss(String),
}

pub(in crate::app) enum ModalSpec {
    Settings(SettingsTab),
    CodexLogin(Option<String>),
    Topic(TopicEdit),
    Operation(Operation),
    Feedback,
    Image(ImageSpec),
    Menu(Menu),
}

pub(in crate::app) enum ModalAction {
    None,
    Close,
    Open(ModalSpec),
    SaveImage { session: String, entry: String, path: PathBuf, name: String },
}

pub(in crate::app) enum Modal {
    Settings(Box<SettingsModal>),
    Form(Box<FormModal>),
    Feedback(Box<FeedbackModal>),
    Image(ImageViewer),
    Menu(Box<Menu>),
}

impl Modal {
    pub fn open(spec: ModalSpec, model: &mut Controller, interact: &mut UiInteract) -> Result<Self> {
        Ok(match spec {
            ModalSpec::Settings(tab) => Self::Settings(Box::new(SettingsModal::new(tab, None, model, interact))),
            ModalSpec::CodexLogin(session) => {
                Self::Settings(Box::new(SettingsModal::new(SettingsTab::Connection, Some(session), model, interact)))
            }
            ModalSpec::Topic(edit) => Self::Form(Box::new(FormModal::topic(edit, model, interact)?)),
            ModalSpec::Operation(Operation::Link(url)) if url == "tau:codex-login" => {
                let session = model.account.selected.clone();
                Self::Settings(Box::new(SettingsModal::new(SettingsTab::Connection, Some(session), model, interact)))
            }
            ModalSpec::Operation(op) => Self::Form(Box::new(FormModal::operation(op, model, interact)?)),
            ModalSpec::Feedback => Self::Feedback(Box::new(FeedbackModal::new(interact))),
            ModalSpec::Image(spec) => {
                interact.focus = None;
                Self::Image(ImageViewer::new(spec))
            }
            ModalSpec::Menu(menu) => {
                interact.focus = None;
                Self::Menu(Box::new(menu))
            }
        })
    }
    pub fn is_menu(&self) -> bool { matches!(self, Self::Menu(_)) }
    pub fn covers_workspace(&self) -> bool { !self.is_menu() }
    pub fn codex_active(&self) -> bool { matches!(self, Self::Settings(s) if s.codex_active()) }
    pub fn menu_chat(&self) -> Option<&str> {
        match self { Self::Menu(m) => m.chat.as_deref(), _ => None }
    }
    pub fn menu_section(&self) -> Option<&str> {
        match self { Self::Menu(m) => m.section.as_deref(), _ => None }
    }
    pub fn editor(&mut self, field: Field) -> Option<&mut Editor> {
        match self {
            Self::Settings(s) => s.editor(field),
            Self::Form(f) => match field { Field::ModalField(i) => f.fields.get_mut(i).map(|x| &mut x.editor), _ => None },
            Self::Feedback(fb) => (field == Field::ModalField(0)).then_some(&mut fb.editor),
            Self::Image(_) | Self::Menu(_) => None,
        }
    }
    pub fn editor_ref(&self, field: Field) -> Option<&Editor> {
        match self {
            Self::Settings(s) => s.editor_ref(field),
            Self::Form(f) => match field { Field::ModalField(i) => f.fields.get(i).map(|x| &x.editor), _ => None },
            Self::Feedback(fb) => (field == Field::ModalField(0)).then_some(&fb.editor),
            Self::Image(_) | Self::Menu(_) => None,
        }
    }
    pub fn cancel_pointer(&mut self) {
        match self {
            Self::Settings(s) => { s.scroll.stop(); s.for_each_editor(Editor::stop_scrolling); }
            Self::Form(f) => { f.scroll.stop(); for x in &mut f.fields { x.editor.stop_scrolling(); } }
            Self::Feedback(fb) => { fb.editor.stop_scrolling(); }
            Self::Image(v) => { v.pointer = None; v.second = None; }
            Self::Menu(m) => { m.scroll.stop(); if let Some(p) = &mut m.parent { p.scroll.stop(); } }
        }
    }
    pub fn update(&mut self, dt: f32, model: &mut Controller, ui: &mut Ui, services: &mut Services) -> ModalAction {
        match self {
            Self::Settings(s) => s.update(dt, model, ui, services),
            Self::Form(f) => f.update(dt, model, ui, services),
            Self::Feedback(fb) => {
                update_editor(
                    &mut fb.editor,
                    Field::ModalField(0),
                    !services.feedback.is_busy(),
                    dt,
                    model,
                    ui,
                    services,
                );
                ModalAction::None
            }
            Self::Image(_) => ModalAction::None,
            Self::Menu(m) => {
                ui.interact.dirty |= m.scroll.update(dt, ui.scale);
                if let Some(p) = &mut m.parent { ui.interact.dirty |= p.scroll.update(dt, ui.scale); }
                ModalAction::None
            }
        }
    }
    pub fn paint(&mut self, model: &Controller, ui: &mut Ui, services: &mut Services, layer: &mut Layer, bounds: Rect) {
        match self {
            Self::Settings(s) => paint_settings(s, model, ui, services, layer, bounds),
            Self::Form(f) => paint_form(f, model, ui, services, layer, bounds),
            Self::Feedback(fb) => paint_feedback(fb, ui, services, layer, bounds),
            Self::Image(v) => paint_viewer(v, ui, services, layer, bounds),
            Self::Menu(m) => paint_menu(m, ui, services, layer, bounds),
        }
    }
    pub fn route(&mut self, model: &mut Controller, ui: &mut Ui, services: &mut Services, bounds: Rect, event: &Event<'_>) -> ModalAction {
        match self {
            Self::Settings(s) => route_settings(s, model, ui, services, bounds, event),
            Self::Form(f) => route_form(f, model, ui, services, bounds, event),
            Self::Feedback(fb) => route_feedback(fb, model, ui, services, bounds, event),
            Self::Image(v) => route_viewer(v, ui, bounds, event),
            Self::Menu(m) => route_menu(m, model, ui, services, bounds, event),
        }
    }
}

// ---------------------------------------------------------------------------
// Unified FormModal (topics, rename/delete/agent/queue/link/review/outbox)
// ---------------------------------------------------------------------------

struct FormField {
    label: &'static str,
    editor: Editor,
    height_dp: f32,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum FormChoice {
    Submit,
    Close,
    TopicMode(bool),
    Page(usize),
    Inspect(String),
    Copy(String),
    Check(String),
    Retry(String),
    Forget(String),
}

enum FormKind {
    TopicNew(String),
    TopicRename(Project),
    TopicPrompt(Project),
    TopicDelete(Project),
    TopicDeleteChoice(Project),
    Operation(Operation),
}

pub(in crate::app) struct FormModal {
    kind: FormKind,
    title: String,
    help: Option<&'static str>,
    fields: Vec<FormField>,
    buttons: Vec<(FormChoice, String, ButtonStyle)>,
    scroll: Scroll,
    request: Option<String>,
}

impl FormModal {
    pub(super) fn clear_notice(model: &mut Controller) {
        if model.notice.as_ref().is_none_or(|n| n.download.is_none()) {
            model.notice = None;
        }
    }

    fn topic(edit: TopicEdit, model: &mut Controller, interact: &mut UiInteract) -> Result<Self> {
        Self::clear_notice(model);
        let project = |id: &str| {
            model.account.projects.iter().find(|p| p.id == id).cloned()
                .ok_or_else(|| anyhow::anyhow!("Topic no longer exists"))
        };
        let (kind, title, help, fields, buttons) = match edit {
            TopicEdit::New => (
                FormKind::TopicNew(uuid::Uuid::new_v4().to_string()),
                "New topic".into(),
                Some("New chats capture this prompt. Edits do not change existing chats. Moving a chat here replaces its topic prompt."),
                vec![
                    FormField { label: "Name", editor: Editor::line(String::new()), height_dp: 44. },
                    FormField { label: "Topic prompt (optional)", editor: Editor::new(String::new()), height_dp: 150. },
                ],
                vec![(FormChoice::Submit, "Save".into(), ButtonStyle::Primary), (FormChoice::Close, "Cancel".into(), ButtonStyle::Tonal)],
            ),
            TopicEdit::Rename(id) => {
                let p = project(&id)?;
                let name = p.name.clone();
                (
                    FormKind::TopicRename(p),
                    "Rename topic".into(),
                    Some("Changes appear on all connected devices."),
                    vec![FormField { label: "Name", editor: Editor::line(name), height_dp: 44. }],
                    vec![(FormChoice::Submit, "Save".into(), ButtonStyle::Primary), (FormChoice::Close, "Cancel".into(), ButtonStyle::Tonal)],
                )
            }
            TopicEdit::Prompt(id) => {
                let p = project(&id)?;
                let title = format!("{} — topic prompt", p.name);
                let prompt = p.prompt.clone();
                (
                    FormKind::TopicPrompt(p),
                    title,
                    Some("New chats capture this prompt. Edits do not change existing chats. Moving a chat here replaces its topic prompt."),
                    vec![FormField { label: "Topic prompt (optional)", editor: Editor::new(prompt), height_dp: 150. }],
                    vec![(FormChoice::Submit, "Save".into(), ButtonStyle::Primary), (FormChoice::Close, "Cancel".into(), ButtonStyle::Tonal)],
                )
            }
            TopicEdit::Delete(id) => {
                let p = project(&id)?;
                let title = format!("Delete topic “{}”?", p.name);
                (
                    FormKind::TopicDelete(p),
                    title,
                    Some("Next, choose whether to keep its chats in General or permanently delete them."),
                    vec![],
                    vec![(FormChoice::Submit, "Continue".into(), ButtonStyle::Primary), (FormChoice::Close, "Cancel".into(), ButtonStyle::Tonal)],
                )
            }
        };
        interact.focus = (!fields.is_empty()).then_some(Field::ModalField(0));
        Ok(Self { kind, title, help, fields, buttons, scroll: Scroll::new(false), request: None })
    }

    fn operation(operation: Operation, model: &mut Controller, interact: &mut UiInteract) -> Result<Self> {
        Self::clear_notice(model);
        let (title, fields, submit) = match &operation {
            Operation::Rename(session) => {
                let cur = model.account.sessions.iter().find(|s| &s.id == session).map(|s| s.title.clone()).unwrap_or_default();
                ("Rename chat".into(), vec![FormField { label: "Title", editor: Editor::line(cur), height_dp: 44. }], "Save")
            }
            Operation::Delete(id) => if model.is_draft(id) {
                ("Discard this draft chat and its files?".into(), vec![], "Discard")
            } else {
                ("Permanently delete this chat and its files?".into(), vec![], "Delete permanently")
            },
            Operation::Agent(session, command) => {
                let chat = model.account.sessions.iter().find(|s| &s.id == session);
                let (label, value) = match command.as_str() {
                    "model" => ("provider/model", chat.and_then(|s| s.model.as_ref()).map(|m| format!("{}/{}", m.provider, m.model_id)).unwrap_or_default()),
                    "thinking" => ("off / minimal / low / medium / high / xhigh / max", chat.and_then(|s| s.thinking_level.clone()).unwrap_or_default()),
                    "fast" => ("on / off / status", String::new()),
                    _ => ("Optional compaction instructions", String::new()),
                };
                (format!("Chat {command}"), vec![FormField { label, editor: Editor::line(value), height_dp: 44. }], "Apply")
            }
            Operation::Queue { text, .. } => (
                "Edit queued message".into(),
                vec![FormField { label: "Message", editor: Editor::new(text.clone()), height_dp: 180. }],
                "Save",
            ),
            Operation::Link(url) => {
                let parsed = url::Url::parse(url)?;
                anyhow::ensure!(matches!(parsed.scheme(), "https" | "http" | "mailto"), "Only web and mail links can be opened");
                (format!("Open link?\n{url}"), vec![], "Open")
            }
            Operation::Outbox(_) => ("Saved immutable actions".into(), vec![], ""),
            Operation::Inspect(key) => (format!("Saved intent {key}"), vec![], ""),
            Operation::ForgetControl(_) => ("Forget this saved intent? This does NOT undo or cancel a daemon action.".into(), vec![], "Forget locally"),
            Operation::ForgetRecovered(_) => ("Forget this local chat, its drafts and files? This does not undo or cancel source work. Saved daemon actions remain in Settings.".into(), vec![], "Forget local chat"),
            Operation::Review(_) => ("Restored history may omit external effects or paid work. Inspect those outcomes first. This acknowledgment only permits future explicit execution; it does not resume or resend anything.".into(), vec![], "Allow future explicit execution"),
        };
        let mut buttons = vec![];
        match &operation {
            Operation::Outbox(page) => {
                for (key, saved) in model.account.pending_controls.iter().skip(page * 5).take(5) {
                    let kind = serde_json::to_value(&saved.request.command)?.get("type").and_then(|v| v.as_str()).unwrap_or("").to_owned();
                    let status = if saved.blocked { "needs reconciliation" } else if saved.accepted { "accepted" } else { "unconfirmed" };
                    buttons.push((FormChoice::Inspect(key.clone()), format!("{kind} · {status}"), ButtonStyle::Tonal));
                }
                if *page > 0 { buttons.push((FormChoice::Page(page - 1), "Previous".into(), ButtonStyle::Tonal)); }
                if (page + 1) * 5 < model.account.pending_controls.len() {
                    buttons.push((FormChoice::Page(page + 1), "Next".into(), ButtonStyle::Tonal));
                }
            }
            Operation::Inspect(key) => {
                let saved = model.account.pending_controls.get(key)
                    .ok_or_else(|| anyhow::anyhow!("Saved intent already reconciled"))?;
                buttons.extend([
                    (FormChoice::Copy(serde_json::to_string_pretty(&saved.request)?), "Copy complete saved intent".into(), ButtonStyle::Tonal),
                    (FormChoice::Check(key.clone()), "Check daemon receipt (no execution)".into(), ButtonStyle::Tonal),
                    (FormChoice::Retry(key.clone()), "Explicitly retry original ID".into(), ButtonStyle::Tonal),
                    (FormChoice::Forget(key.clone()), "Forget local intent…".into(), ButtonStyle::Tonal),
                    (FormChoice::Page(0), "Back".into(), ButtonStyle::Tonal),
                ]);
            }
            _ => buttons.push((FormChoice::Submit, submit.into(), ButtonStyle::Primary)),
        }
        let close_label = if matches!(operation, Operation::Outbox(_) | Operation::Inspect(_)) { "Close" } else { "Cancel" };
        buttons.push((FormChoice::Close, close_label.into(), ButtonStyle::Tonal));
        interact.focus = (!fields.is_empty()).then_some(Field::ModalField(0));
        Ok(Self { kind: FormKind::Operation(operation), title, help: None, fields, buttons, scroll: Scroll::new(false), request: None })
    }

    fn composing(&self) -> bool {
        self.fields.iter().any(|f| f.editor.composing())
    }

    fn submit(&mut self, mode: Option<DeleteProjectMode>, model: &mut Controller, interact: &mut UiInteract, platform: &mut Vec<PlatformAction>) -> Result<bool> {
        if self.request.is_some() { return Ok(false); }
        let val = |i: usize| self.fields.get(i).map(|f| f.editor.text.clone()).unwrap_or_default();
        match &self.kind {
            FormKind::TopicDelete(project) => {
                let p = project.clone();
                self.title = format!("Delete “{}” — what happens to its chats?", p.name);
                self.help = Some("Moving keeps the chats and their history. Deleting chats permanently removes them and cannot be undone.");
                self.buttons = vec![
                    (FormChoice::TopicMode(false), "Move chats to General".into(), ButtonStyle::Tonal),
                    (FormChoice::TopicMode(true), "Delete chats permanently".into(), ButtonStyle::Destructive),
                    (FormChoice::Close, "Cancel".into(), ButtonStyle::Tonal),
                ];
                self.kind = FormKind::TopicDeleteChoice(p);
                interact.dirty = true;
                return Ok(false);
            }
            FormKind::TopicNew(_) | FormKind::TopicRename(_) | FormKind::TopicPrompt(_) | FormKind::TopicDeleteChoice(_) => {
                let command = match &self.kind {
                    FormKind::TopicNew(project_id) => ClientCommand::CreateProject { project_id: project_id.clone(), name: val(0), prompt: val(1) },
                    FormKind::TopicRename(p) => ClientCommand::UpdateProject { project_id: p.id.clone(), revision: p.revision, name: val(0), prompt: p.prompt.clone() },
                    FormKind::TopicPrompt(p) => ClientCommand::UpdateProject { project_id: p.id.clone(), revision: p.revision, name: p.name.clone(), prompt: val(0) },
                    FormKind::TopicDeleteChoice(p) => ClientCommand::DeleteProject { project_id: p.id.clone(), revision: p.revision, mode: mode.unwrap() },
                    _ => unreachable!(),
                };
                if let ClientCommand::CreateProject { name, prompt, .. } | ClientCommand::UpdateProject { name, prompt, .. } = &command {
                    anyhow::ensure!(
                        !name.trim().is_empty() && name.chars().count() <= MAX_PROJECT_NAME_CHARS && !name.chars().any(char::is_control),
                        "Use a topic name of 1–{MAX_PROJECT_NAME_CHARS} characters on one line"
                    );
                    anyhow::ensure!(prompt.chars().count() <= MAX_PROJECT_PROMPT_CHARS, "Topic prompt is too long");
                }
                model.project_result = None;
                self.request = Some(model.request(command)?);
                interact.focus = None;
                return Ok(false);
            }
            FormKind::Operation(op) => {
                let value = val(0);
                match op {
                    Operation::Rename(id) => { model.request(ClientCommand::RenameSession { session_id: id.clone(), title: value })?; }
                    Operation::Delete(id) => {
                        if model.is_draft(id) { model.delete_draft(id)?; }
                        else { model.request(ClientCommand::DeleteSession { session_id: id.clone() })?; }
                    }
                    Operation::Agent(session, command) => {
                        model.ensure_chat(session)?;
                        if command == "model" && model.quick_start(session) {
                            model.choose_model(session, value.trim())?;
                        } else {
                            model.control(ClientCommand::Prompt { session_id: session.clone(), text: format!("/{command} {value}"), create: None })?;
                        }
                    }
                    Operation::Queue { session, id, revision, .. } => {
                        let generation = model.chats.get(session).ok_or_else(|| anyhow::anyhow!("Chat no longer available"))?.feed.generation.clone();
                        model.control(ClientCommand::QueueControl {
                            session_id: session.clone(), generation,
                            operation: QueueOperation::Edit { request_id: id.clone(), revision: *revision, text: value },
                        })?;
                    }
                    Operation::Link(url) => platform.push(PlatformAction::OpenUrl(url.clone())),
                    Operation::ForgetControl(id) => model.forget_control(id)?,
                    Operation::ForgetRecovered(id) => model.forget_missing_chat(id)?,
                    Operation::Review(id) => { model.request(ClientCommand::ReviewRestore { session_id: id.clone() })?; }
                    Operation::Outbox(_) | Operation::Inspect(_) => {}
                }
                return Ok(true);
            }
        }
    }

    fn update(&mut self, dt: f32, model: &mut Controller, ui: &mut Ui, services: &mut Services) -> ModalAction {
        ui.interact.dirty |= self.scroll.update(dt, ui.scale);
        if let Some(request) = &self.request {
            if model.project_result.as_ref().is_some_and(|(id, _)| id == request) {
                let ok = model.project_result.take().unwrap().1;
                self.request = None;
                ui.interact.dirty = true;
                if ok { return ModalAction::Close; }
            } else if model.epoch.is_none() {
                self.request = None;
                model.notice = Some("Topic change unconfirmed. Reconnect and check before trying again; it was not resent.".into());
                ui.interact.dirty = true;
            }
        }
        let enabled = self.request.is_none();
        for (i, field) in self.fields.iter_mut().enumerate() {
            update_editor(&mut field.editor, Field::ModalField(i), enabled, dt, model, ui, services);
        }
        ModalAction::None
    }
}

struct FormGeometry {
    card: Rect,
    body: Rect,
    content_height: f32,
    title_rect: Rect,
    help_rect: Option<Rect>,
    feedback: Option<(String, bool, Rect)>,
    fields: Vec<(Rect, Rect)>, // label_rect, editor_rect
    buttons: Vec<ButtonHit<FormChoice>>,
}

fn form_geometry(modal: &FormModal, model: &Controller, renderer: &mut Renderer, bounds: Rect, s: f32) -> FormGeometry {
    let busy = modal.request.is_some();
    let w = (bounds.width - 24. * s).min(620. * s).max(200. * s);
    let inner_w = (w - 36. * s).max(1.);
    let title_h = renderer.label_height(&modal.title, inner_w, 17. * s, true).max(26. * s);
    let help_h = modal.help.map_or(0., |h| renderer.label_height(h, inner_w, 12. * s, false) + 10. * s);
    let fields_h: f32 = modal.fields.iter().map(|f| (f.height_dp + 30.) * s).sum();
    let content_height = help_h + fields_h + 6. * s;

    let feedback_text: Option<(String, bool)> = if let Some(n) = model.notice.as_ref().filter(|n| n.download.is_none()) {
        Some((n.to_string(), true))
    } else if busy {
        Some(("Saving…".into(), false))
    } else {
        None
    };
    let feedback_h = feedback_text.as_ref().map_or(0., |(t, _)| (renderer.label_height(t, inner_w, 12. * s, false) + 10. * s).min(84. * s));
    let count = modal.buttons.len().max(1);
    let btn_h = (36. * s).min(((bounds.height - title_h - 70. * s) / count as f32).max(24. * s));
    let buttons_h = count as f32 * (btn_h + 6. * s);
    let chrome = title_h + 36. * s + feedback_h + buttons_h + 10. * s;
    let max_card_h = (bounds.height - 20. * s).max(140. * s);
    let body_h = content_height.min((max_card_h - chrome).max(0.));
    let card_h = (chrome + body_h).min(max_card_h);
    let card = Rect::new(bounds.x + (bounds.width - w) / 2., bounds.y + (bounds.height - card_h) / 2., w, card_h);
    let x = card.x + 18. * s;
    let title_rect = Rect::new(x, card.y + 14. * s, inner_w, title_h);
    let body = Rect::new(x, title_rect.y + title_rect.height + 10. * s, inner_w, body_h);
    let mut y = body.y - modal.scroll.value;

    let help_rect = modal.help.map(|_| {
        let r = Rect::new(x, y, inner_w, (help_h - 6. * s).max(1.));
        y += help_h;
        r
    });
    let mut fields = Vec::with_capacity(modal.fields.len());
    for f in &modal.fields {
        let lr = Rect::new(x, y, inner_w, 18. * s);
        let er = Rect::new(x, y + 20. * s, inner_w, f.height_dp * s);
        fields.push((lr, er));
        y += (f.height_dp + 30.) * s;
    }

    let footer = card.y + card.height - 10. * s - buttons_h;
    let feedback = feedback_text.map(|(t, err)| (t, err, Rect::new(x, footer - feedback_h, inner_w, feedback_h)));
    let buttons = modal.buttons.iter().enumerate().map(|(i, (choice, _, _))| {
        let r = Rect::new(x, footer + i as f32 * (btn_h + 6. * s), inner_w, btn_h);
        ButtonHit::pill(choice.clone(), key_pair(&"form-btn", choice), r, card, !busy || *choice == FormChoice::Close)
    }).collect();

    FormGeometry { card, body, content_height, title_rect, help_rect, feedback, fields, buttons }
}

fn paint_form(modal: &mut FormModal, model: &Controller, ui: &mut Ui, services: &mut Services, layer: &mut Layer, bounds: Rect) {
    let (s, renderer, interact) = (ui.scale, &mut services.renderer, &mut ui.interact);
    layer.above();
    layer.rect(bounds, sanscale::Color([0., 0., 0., 0.8]));
    let mut g = form_geometry(modal, model, renderer, bounds, s);
    let max_scroll = (g.content_height - g.body.height).max(0.);
    if (modal.scroll.max - max_scroll).abs() > 0.5 || modal.scroll.value > max_scroll {
        modal.scroll.clamp_max(max_scroll);
        g = form_geometry(modal, model, renderer, bounds, s);
    }
    layer.rounded_rect(g.card, 16. * s, color(0x111b25));
    renderer.clipped_label(layer, &modal.title, g.title_rect, 17. * s, color(0xe5eaf0), true, g.card);
    if let (Some(help), Some(r)) = (modal.help, g.help_rect) {
        renderer.clipped_label(layer, help, r, 12. * s, color(0xb7c2ce), false, g.body);
    }
    let enabled = modal.request.is_none();
    for (i, (field, (lr, er))) in modal.fields.iter_mut().zip(&g.fields).enumerate() {
        renderer.clipped_label(layer, field.label, *lr, 11. * s, color(0xb7c2ce), false, g.body);
        paint_editor(layer, renderer, &mut field.editor, *er, g.body, 15. * s, enabled && interact.focus == Some(Field::ModalField(i)), "", true, ui.mobile);
    }
    if let Some((text, err, r)) = &g.feedback {
        renderer.clipped_label(layer, text, *r, 12. * s, color(if *err { 0xffb4ab } else { 0xb7c2ce }), false, g.card);
    }
    for (hit, (_, label, style)) in g.buttons.iter().zip(&modal.buttons) {
        paint_button(layer, renderer, interact, hit, label, None, *style, s);
    }
    modal.scroll.paint(layer, g.body, s, interact, super::kit::key_of(&"form-scroll"));
}

fn route_form(modal: &mut FormModal, model: &mut Controller, ui: &mut Ui, services: &mut Services, bounds: Rect, event: &Event<'_>) -> ModalAction {
    let composing = modal.composing();
    if matches!(event, Event::Back) && composing {
        for f in &mut modal.fields { f.editor.preedit(String::new(), None); }
        ui.interact.dirty = true;
        return ModalAction::None;
    }
    if matches!(event, Event::Back | Event::Key { key: "Escape", .. }) && !composing {
        return ModalAction::Close;
    }
    if matches!(event, Event::Key { key: "Enter", shift: false, .. })
        && !composing && !ui.mobile
        && matches!(modal.kind, FormKind::Operation(Operation::Rename(_)))
    {
        return match modal.submit(None, model, &mut ui.interact, &mut services.platform) {
            Ok(true) => ModalAction::Close,
            Ok(false) => ModalAction::None,
            Err(error) => { model.notice = Some(error.to_string().into()); ui.interact.dirty = true; ModalAction::None }
        };
    }

    let s = ui.scale;
    let g = form_geometry(modal, model, &mut services.renderer, bounds, s);
    modal.scroll.clamp_max((g.content_height - g.body.height).max(0.));
    let scroll_key = super::kit::key_of(&"form-scroll");
    let enabled = modal.request.is_none();

    if let Event::Key { key: "Tab", ctrl: false, shift } = *event {
        let fields: Vec<Field> = if enabled { (0..modal.fields.len()).map(Field::ModalField).collect() } else { vec![] };
        route_tab(&fields, shift, composing, &mut ui.interact);
        return ModalAction::None;
    }
    if modal.scroll.bar_event(g.body, s, scroll_key, event, &mut ui.interact) {
        return ModalAction::None;
    }
    let (btn_handled, clicked, _) = route_buttons(&g.buttons, event, s, &mut ui.interact);
    if let Some(choice) = clicked {
        let result: Result<Option<ModalAction>> = match choice {
            FormChoice::Close => return ModalAction::Close,
            FormChoice::Submit => modal.submit(None, model, &mut ui.interact, &mut services.platform).map(|done| done.then_some(ModalAction::Close)),
            FormChoice::TopicMode(delete_chats) => {
                let mode = if delete_chats { DeleteProjectMode::DeleteChats } else { DeleteProjectMode::MoveToGeneral };
                modal.submit(Some(mode), model, &mut ui.interact, &mut services.platform).map(|done| done.then_some(ModalAction::Close))
            }
            FormChoice::Page(page) => return ModalAction::Open(ModalSpec::Operation(Operation::Outbox(page))),
            FormChoice::Inspect(key) => return ModalAction::Open(ModalSpec::Operation(Operation::Inspect(key))),
            FormChoice::Forget(key) => return ModalAction::Open(ModalSpec::Operation(Operation::ForgetControl(key))),
            FormChoice::Copy(text) => { services.platform.push(PlatformAction::Copy(text)); Ok(None) }
            FormChoice::Check(key) => model.check_control(&key).map(|()| {
                model.notice = Some("Checking the original operation; nothing is being reexecuted".into());
                None
            }),
            FormChoice::Retry(key) => model.retry_control(&key).map(|()| {
                model.notice = Some("Submitted the original immutable ID; uncertain effects are not automatically repeated".into());
                None
            }),
        };
        match result {
            Ok(Some(action)) => return action,
            Ok(None) => {}
            Err(error) => model.notice = Some(error.to_string().into()),
        }
        ui.interact.dirty = true;
        return ModalAction::None;
    }
    if btn_handled { return ModalAction::None; }
    let mut ed_handled = false;
    for (i, (field, (_, er))) in modal.fields.iter_mut().zip(&g.fields).enumerate() {
        if route_editor(&mut field.editor, Field::ModalField(i), *er, g.body, enabled, event, model, ui, services).0 {
            ed_handled = true;
            break;
        }
    }
    modal.scroll.event(g.body, s, scroll_key, event, ed_handled, &mut ui.interact);
    ModalAction::None
}

// ---------------------------------------------------------------------------
// Image viewer modal
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ViewerChoice { Close, Smaller, Fit, Larger, Save }

pub(in crate::app) struct ImageViewer {
    pub spec: ImageSpec,
    zoom: f32,
    pan: Vec2,
    image_rect: Option<Rect>,
    pointer: Option<(u64, Vec2, Vec2, bool)>,
    second: Option<(u64, Vec2)>,
}
impl ImageViewer {
    fn new(spec: ImageSpec) -> Self {
        Self { spec, zoom: 1., pan: Vec2::new(0., 0.), image_rect: None, pointer: None, second: None }
    }
    fn transformed(&self) -> bool {
        self.zoom > 1.001 || self.pan.x.abs() > 0.5 || self.pan.y.abs() > 0.5
    }
}

fn viewer_buttons(bounds: Rect, scale: f32, viewer: &ImageViewer) -> Vec<(ButtonHit<ViewerChoice>, Icon)> {
    let s = scale;
    let size = 40. * s;
    let gap = 8. * s;
    let y = bounds.y + 8. * s;
    let zoomed = viewer.transformed();
    let left_x = bounds.x + 12. * s;
    let right_x = bounds.x + bounds.width - 12. * s - size;
    [
        (ViewerChoice::Smaller, Icon::Minus, left_x, zoomed),
        (ViewerChoice::Fit, Icon::Fit, left_x + size + gap, zoomed),
        (ViewerChoice::Larger, Icon::Plus, left_x + 2. * (size + gap), viewer.zoom < 16.),
        (ViewerChoice::Save, Icon::Download, right_x - size - gap, true),
        (ViewerChoice::Close, Icon::Close, right_x, true),
    ].into_iter().map(|(choice, icon, x, enabled)| {
        let r = Rect::new(x, y, size, size);
        (ButtonHit::pill(choice, key_pair(&"viewer-btn", &choice), r, bounds, enabled), icon)
    }).collect()
}

fn paint_viewer(viewer: &mut ImageViewer, ui: &mut Ui, services: &mut Services, layer: &mut Layer, bounds: Rect) {
    let (scale, renderer, interact) = (ui.scale, &mut services.renderer, &mut ui.interact);
    layer.above();
    layer.rect(bounds, color(0x06090d));
    let bar_h = 56. * scale;
    let clip = Rect::new(bounds.x, bounds.y + bar_h, bounds.width, (bounds.height - bar_h).max(0.));
    let pad = 12. * scale;
    let avail_w = (clip.width - 2. * pad).max(1.);
    let avail_h = (clip.height - 2. * pad).max(1.);
    match renderer.image_size(&viewer.spec.path) {
        Ok(Some((w, h))) => {
            let fit = (avail_w / w as f32).min(avail_h / h as f32);
            let width = w as f32 * fit * viewer.zoom;
            let height = h as f32 * fit * viewer.zoom;
            let rect = Rect::new(
                clip.x + (clip.width - width) / 2. + viewer.pan.x,
                clip.y + (clip.height - height) / 2. + viewer.pan.y,
                width,
                height,
            );
            let visible = intersect(rect, clip);
            viewer.image_rect = (visible.width > 0. && visible.height > 0.).then_some(visible);
            layer.images.push((viewer.spec.path.clone(), rect, clip));
        }
        Ok(None) => {
            viewer.image_rect = None;
            renderer.label(layer, "Loading image…", Rect::new(bounds.x + 20. * scale, bounds.y + 80. * scale, bounds.width - 40. * scale, 100. * scale), 15. * scale, color(0x9eaebd), false);
        }
        Err(error) => {
            viewer.image_rect = None;
            renderer.label(layer, &error, Rect::new(bounds.x + 20. * scale, bounds.y + 80. * scale, bounds.width - 40. * scale, 100. * scale), 15. * scale, color(0xffb4ab), false);
        }
    }
    layer.above();
    for (hit, icon) in viewer_buttons(bounds, scale, viewer) {
        paint_button(layer, renderer, interact, &hit, "", Some((icon, 20.)), ButtonStyle::Tonal, scale);
    }
}

fn route_viewer(viewer: &mut ImageViewer, ui: &mut Ui, bounds: Rect, event: &Event<'_>) -> ModalAction {
    let (scale, interact) = (ui.scale, &mut ui.interact);
    if matches!(event, Event::Back | Event::Key { key: "Escape", .. }) {
        return ModalAction::Close;
    }
    if viewer.pointer.is_none() {
        let hits: Vec<ButtonHit<ViewerChoice>> = viewer_buttons(bounds, scale, viewer).into_iter().map(|(h, _)| h).collect();
        let (handled, clicked, _) = route_buttons(&hits, event, scale, interact);
        if let Some(choice) = clicked {
            match choice {
                ViewerChoice::Close => return ModalAction::Close,
                ViewerChoice::Smaller => {
                    viewer.zoom = (viewer.zoom * 0.8).max(1.);
                    if viewer.zoom <= 1. { viewer.pan = Vec2::new(0., 0.); }
                }
                ViewerChoice::Larger => viewer.zoom = (viewer.zoom * 1.25).min(16.),
                ViewerChoice::Fit => { viewer.zoom = 1.; viewer.pan = Vec2::new(0., 0.); }
                ViewerChoice::Save => return ModalAction::SaveImage {
                    session: viewer.spec.target.session.clone(), entry: viewer.spec.target.entry.clone(),
                    path: viewer.spec.path.clone(), name: viewer.spec.name.clone(),
                },
            }
            interact.dirty = true;
            return ModalAction::None;
        }
        if handled { return ModalAction::None; }
    }
    match *event {
        Event::Down { pointer, point, .. } if interact.pressed.is_none() => {
            if let Some((id, _, _, dragged)) = &mut viewer.pointer {
                if *id != pointer && viewer.second.is_none() {
                    *dragged = true;
                    viewer.second = Some((pointer, point));
                }
            } else {
                viewer.pointer = Some((pointer, point, point, false));
            }
        }
        Event::Move { pointer, point } => {
            if let Some((id, start, last, dragged)) = &mut viewer.pointer {
                if let Some((second, other)) = &mut viewer.second {
                    let dist = |a: Vec2, b: Vec2| ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt();
                    let old = dist(*last, *other);
                    if pointer == *id { *last = point; } else if pointer == *second { *other = point; }
                    if old > 8. {
                        viewer.zoom = (viewer.zoom * dist(*last, *other) / old).clamp(1., 16.);
                        if viewer.zoom <= 1. { viewer.pan = Vec2::new(0., 0.); }
                        *dragged = true;
                        interact.dirty = true;
                    }
                } else if pointer == *id {
                    if (point.x - start.x).abs() + (point.y - start.y).abs() > 7. * scale { *dragged = true; }
                    if *dragged && viewer.zoom > 1. {
                        viewer.pan.x += point.x - last.x;
                        viewer.pan.y += point.y - last.y;
                        interact.dirty = true;
                    }
                    *last = point;
                }
            }
        }
        Event::Up { pointer, point } => {
            if viewer.second.is_some_and(|(id, _)| id == pointer) {
                viewer.second = None;
            } else if let Some((id, start, _, dragged)) = viewer.pointer
                && id == pointer
            {
                let single = viewer.second.is_none();
                viewer.pointer = None;
                viewer.second = None;
                if single
                    && !dragged
                    && viewer.image_rect.is_none_or(|r| !contains(r, start) && !contains(r, point))
                {
                    return ModalAction::Close;
                }
            }
        }
        Event::Wheel { amount, .. } => {
            viewer.zoom = (viewer.zoom * if amount < 0. { 1.12 } else { 0.89 }).clamp(1., 16.);
            if viewer.zoom <= 1. { viewer.pan = Vec2::new(0., 0.); }
            interact.dirty = true;
        }
        _ => {}
    }
    ModalAction::None
}

// ---------------------------------------------------------------------------
// Context Menu modal (with optional parent submenu)
// ---------------------------------------------------------------------------

pub(in crate::app) struct Menu {
    pub at: Vec2,
    pub section: Option<String>,
    pub chat: Option<String>,
    pub options: Vec<(String, MenuChoice)>,
    pub selected: usize,
    pub scroll: Scroll,
    pub parent: Option<Box<Menu>>,
    session: Option<String>,
}
impl Menu {
    pub fn new(at: Vec2, section: Option<String>, chat: Option<String>, options: Vec<(String, MenuChoice)>, model: &Controller) -> Self {
        Self { at, section, chat, options, selected: 0, scroll: Scroll::new(false), parent: None, session: model.account.selected.clone() }
    }
    pub fn project_menu(id: &str, point: Vec2, model: &Controller) -> Self {
        let mut options = vec![];
        if id != GENERAL_PROJECT_ID { options.push(("Rename…".into(), MenuChoice::RenameProject(id.into()))); }
        options.push(("Edit topic prompt…".into(), MenuChoice::ProjectPrompt(id.into())));
        if id != GENERAL_PROJECT_ID { options.push(("Delete topic…".into(), MenuChoice::DeleteProject(id.into()))); }
        Self::new(point, None, None, options, model)
    }
    pub fn chat_menu(id: &str, point: Vec2, model: &Controller) -> Self {
        let id = id.to_owned();
        let options = if model.account.missing_chats.contains(&id) {
            vec![
                ("Copy draft to a new chat (not sent)".into(), MenuChoice::CopyRecoveredDraft(id.clone())),
                ("Forget this local recovery…".into(), MenuChoice::ForgetRecovered(id.clone())),
            ]
        } else if model.is_draft(&id) {
            vec![
                ("Model…".into(), MenuChoice::AgentSetting(id.clone(), "model".into())),
                ("Move to topic  ›".into(), MenuChoice::MoveMenu(id.clone())),
                ("Discard draft…".into(), MenuChoice::Delete(id.clone())),
            ]
        } else {
            vec![
                ("Model…".into(), MenuChoice::AgentSetting(id.clone(), "model".into())),
                ("Thinking…".into(), MenuChoice::AgentSetting(id.clone(), "thinking".into())),
                ("Compact context…".into(), MenuChoice::AgentSetting(id.clone(), "compact".into())),
                ("Codex priority…".into(), MenuChoice::AgentSetting(id.clone(), "fast".into())),
                ("Move to topic  ›".into(), MenuChoice::MoveMenu(id.clone())),
                ("Rename…".into(), MenuChoice::Rename(id.clone())),
                ("Review restored history…".into(), MenuChoice::ReviewRestore(id.clone())),
                ("Clone chat".into(), MenuChoice::Clone(id.clone())),
                ("Release idle runtime".into(), MenuChoice::Sleep(id.clone())),
                ("Delete chat…".into(), MenuChoice::Delete(id.clone())),
            ]
        };
        Self::new(point, None, Some(id), options, model)
    }
    fn move_submenu(parent: Box<Self>, session: String, model: &Controller) -> Self {
        let current = model.account.sessions.iter().find(|s| s.id == session).map(|s| &s.project_id);
        let mut options = vec![("‹  Move to topic".into(), MenuChoice::ContextBack)];
        options.extend(model.account.projects.iter().map(|p| {
            if current == Some(&p.id) { (format!("✓  {}", p.name), MenuChoice::Noop) }
            else { (p.name.clone(), MenuChoice::MoveChat(session.clone(), p.id.clone())) }
        }));
        let mut menu = Self::new(parent.at, None, Some(session), options, model);
        menu.selected = 1.min(menu.options.len().saturating_sub(1));
        menu.parent = Some(parent);
        menu
    }
}

fn menu_rects(menu: &Menu, bounds: Rect, s: f32) -> (Rect, Option<Rect>) {
    let w = (240. * s).min(bounds.width - 16. * s).max(1.);
    let rect_for = |m: &Menu, x: f32| {
        let h = ((m.options.len() as f32 * 36. + 8.) * s).min((bounds.height - 16. * s).max(1.));
        Rect::new(
            x.clamp(bounds.x + 8. * s, (bounds.x + bounds.width - w - 8. * s).max(bounds.x + 8. * s)),
            m.at.y.clamp(bounds.y + 8. * s, (bounds.y + bounds.height - h - 8. * s).max(bounds.y + 8. * s)),
            w, h,
        )
    };
    let mut rect = rect_for(menu, menu.at.x);
    if let Some(parent) = &menu.parent && bounds.width >= w * 2. + 24. * s {
        let mut pr = rect_for(parent, parent.at.x);
        rect.x = if pr.x + 2. * w + 8. * s <= bounds.x + bounds.width { pr.x + w }
            else if pr.x - w >= bounds.x { pr.x - w }
            else { pr.x = bounds.x + 8. * s; pr.x + w };
        rect.y = rect.y.clamp(bounds.y + 8. * s, (bounds.y + bounds.height - rect.height - 8. * s).max(bounds.y + 8. * s));
        (rect, Some(pr))
    } else {
        (rect, None)
    }
}

fn menu_item_hits(menu: &Menu, rect: Rect, bounds: Rect, s: f32, tag: u8) -> (Rect, Vec<ButtonHit<usize>>) {
    let clip = intersect(Rect::new(rect.x + 4. * s, rect.y + 4. * s, rect.width - 8. * s, (rect.height - 8. * s).max(0.)), bounds);
    let hits = menu.options.iter().enumerate().map(|(i, (_, choice))| {
        let r = Rect::new(clip.x, clip.y + i as f32 * 36. * s - menu.scroll.value, clip.width, 36. * s);
        ButtonHit::rounded(i, key_pair(&("menu", tag), &i), r, clip, 4. * s, !matches!(choice, MenuChoice::Noop))
    }).collect();
    (clip, hits)
}

#[allow(clippy::too_many_arguments)]
fn paint_one_menu(menu: &mut Menu, rect: Rect, bounds: Rect, s: f32, tag: u8, active: bool, renderer: &mut Renderer, interact: &mut UiInteract, layer: &mut Layer) {
    layer.above();
    layer.rounded_rect(rect, 8. * s, color(0x36343b));
    let (clip, hits) = menu_item_hits(menu, rect, bounds, s, tag);
    menu.scroll.clamp_max((menu.options.len() as f32 * 36. * s - clip.height).max(0.));
    for (i, ((label, choice), hit)) in menu.options.iter().zip(&hits).enumerate() {
        if intersect(hit.rect, clip).height <= 0. { continue; }
        if interact.hovered.is_some_and(|(k, _)| k == hit.key)
            || active && interact.hover.is_none() && menu.selected == i
            || !active && matches!(choice, MenuChoice::MoveMenu(_))
        {
            layer.clipped_rounded_rect(hit.rect, 4. * s, color(0x494750), clip);
        }
        interact.highlight(layer, hit.key, hit.rect, hit.corners, clip, hit.enabled, false);
        let ink = if !hit.enabled { 0x82909f } else if matches!(choice, MenuChoice::Delete(_) | MenuChoice::DeleteProject(_)) { 0xffb4ab } else { 0xe5eaf0 };
        renderer.clipped_label(layer, label, Rect::new(hit.rect.x + 12. * s, hit.rect.y + 9. * s, hit.rect.width - 24. * s, 22. * s), 14. * s, color(ink), false, clip);
    }
    menu.scroll.paint(layer, clip, s, interact, key_pair(&"menu-scroll", &tag));
}

fn paint_menu(menu: &mut Menu, ui: &mut Ui, services: &mut Services, layer: &mut Layer, bounds: Rect) {
    let (s, interact, renderer) = (ui.scale, &mut ui.interact, &mut services.renderer);
    let (rect, parent_rect) = menu_rects(menu, bounds, s);
    if let (Some(parent), Some(pr)) = (&mut menu.parent, parent_rect) {
        paint_one_menu(parent, pr, bounds, s, 1, false, renderer, interact, layer);
    }
    paint_one_menu(menu, rect, bounds, s, 0, true, renderer, interact, layer);
}

fn route_menu(menu: &mut Menu, model: &mut Controller, ui: &mut Ui, services: &mut Services, bounds: Rect, event: &Event<'_>) -> ModalAction {
    let (s, interact, renderer, platform) = (ui.scale, &mut ui.interact, &mut services.renderer, &mut services.platform);
    let (rect, parent_rect) = menu_rects(menu, bounds, s);
    let contains_any = |p: Vec2| contains(rect, p) || parent_rect.is_some_and(|pr| contains(pr, p));
    let choice = match *event {
        Event::Back | Event::Key { key: "Escape" | "ArrowLeft", .. } => {
            return menu.parent.take().map_or(ModalAction::Close, |p| ModalAction::Open(ModalSpec::Menu(*p)));
        }
        Event::Key { key: k @ ("ArrowUp" | "ArrowDown" | "Home" | "End"), .. } => {
            if !menu.options.is_empty() {
                menu.selected = match k {
                    "ArrowUp" => (menu.selected + menu.options.len() - 1) % menu.options.len(),
                    "ArrowDown" => (menu.selected + 1) % menu.options.len(),
                    "Home" => 0,
                    _ => menu.options.len() - 1,
                };
                interact.hover = None;
                let clip_h = (rect.height - 8. * s).max(0.);
                menu.scroll.reveal(menu.selected as f32 * 36. * s, 36. * s, clip_h);
                interact.dirty = true;
            }
            return ModalAction::None;
        }
        Event::Key { key: "Enter" | "ArrowRight", .. } => menu.options.get(menu.selected).map(|(_, c)| c.clone()),
        Event::Down { point, .. } if !contains_any(point) => return ModalAction::Close,
        _ => {
            let (clip, hits) = menu_item_hits(menu, rect, bounds, s, 0);
            menu.scroll.clamp_max((menu.options.len() as f32 * 36. * s - clip.height).max(0.));
            let scroll_key = key_pair(&"menu-scroll", &0u8);
            if menu.scroll.bar_event(clip, s, scroll_key, event, interact) { return ModalAction::None; }
            let (mut handled, clicked_idx, _) = route_buttons(&hits, event, s, interact);
            let mut chosen = clicked_idx.map(|i| menu.options[i].1.clone());
            if handled && let Event::Hover(Some(point)) = *event
                && let Some(hit) = hits.iter().rev().find(|h| h.contains(point))
            {
                menu.selected = hit.action;
                if menu.parent.is_none() && matches!(menu.options[hit.action].1, MenuChoice::MoveMenu(_)) {
                    chosen = Some(menu.options[hit.action].1.clone());
                }
            }
            if !handled && let (Some(parent), Some(pr)) = (&mut menu.parent, parent_rect) {
                let (_, phits) = menu_item_hits(parent, pr, bounds, s, 1);
                let (phandled, pclicked, _) = route_buttons(&phits, event, s, interact);
                if phandled { handled = true; chosen = pclicked.map(|i| parent.options[i].1.clone()); }
            }
            menu.scroll.event(clip, s, scroll_key, event, handled, interact);
            chosen
        }
    };
    let Some(choice) = choice else { return ModalAction::None; };
    match execute_menu_choice(menu, choice, model, renderer, platform) {
        Ok(action) => action,
        Err(error) => { model.report_error(error); interact.dirty = true; ModalAction::Close }
    }
}

fn execute_menu_choice(menu: &mut Menu, choice: MenuChoice, model: &mut Controller, renderer: &mut Renderer, platform: &mut Vec<PlatformAction>) -> Result<ModalAction> {
    let next = match choice {
        MenuChoice::CodexLogin(session) => Some(ModalSpec::CodexLogin(Some(session))),
        MenuChoice::RenameProject(key) => Some(ModalSpec::Topic(TopicEdit::Rename(key))),
        MenuChoice::ProjectPrompt(key) => Some(ModalSpec::Topic(TopicEdit::Prompt(key))),
        MenuChoice::DeleteProject(key) => Some(ModalSpec::Topic(TopicEdit::Delete(key))),
        MenuChoice::AgentSetting(id, command) => Some(ModalSpec::Operation(Operation::Agent(id, command))),
        MenuChoice::Rename(id) => Some(ModalSpec::Operation(Operation::Rename(id))),
        MenuChoice::Delete(id) => Some(ModalSpec::Operation(Operation::Delete(id))),
        MenuChoice::ReviewRestore(id) => Some(ModalSpec::Operation(Operation::Review(id))),
        MenuChoice::ForgetRecovered(id) => Some(ModalSpec::Operation(Operation::ForgetRecovered(id))),
        MenuChoice::EditQueue(id, revision, text) => menu.session.clone().map(|session| ModalSpec::Operation(Operation::Queue { session, id, revision, text })),
        MenuChoice::MoveMenu(session) => {
            let parent = Box::new(Menu::new(menu.at, menu.section.clone(), menu.chat.clone(), menu.options.clone(), model));
            return Ok(ModalAction::Open(ModalSpec::Menu(Menu::move_submenu(parent, session, model))));
        }
        MenuChoice::ContextBack => return Ok(menu.parent.take().map_or(ModalAction::Close, |p| ModalAction::Open(ModalSpec::Menu(*p)))),
        MenuChoice::Noop => return Ok(ModalAction::None),
        MenuChoice::MoveChat(session_id, project_id) => {
            if model.is_draft(&session_id) { model.move_draft(&session_id, project_id)?; }
            else { model.request(ClientCommand::MoveSession { session_id, project_id })?; }
            None
        }
        MenuChoice::Clone(session_id) => { model.request(ClientCommand::CloneSession { session_id })?; None }
        MenuChoice::Sleep(session_id) => { model.request(ClientCommand::CloseSession { session_id })?; None }
        MenuChoice::CopyRecoveredDraft(id) => { model.copy_missing_draft(&id)?; None }
        MenuChoice::Copy(text) => { model.cancel_copy(); platform.push(PlatformAction::Copy(text)); None }
        MenuChoice::CopyDetails(session, ids) => { model.copy_details(&session, ids)?; None }
        MenuChoice::CopySelection => {
            model.cancel_copy();
            if let Some(text) = renderer.selected_text() { platform.push(PlatformAction::Copy(text)); }
            None
        }
        MenuChoice::Fork(entry_id) => {
            if let Some(session_id) = &menu.session { model.request(ClientCommand::ForkSession { session_id: session_id.clone(), entry_id })?; }
            None
        }
        MenuChoice::Queue(operation) => {
            if let Some(session_id) = &menu.session {
                let generation = model.chats.get(session_id).ok_or_else(|| anyhow::anyhow!("Chat no longer available"))?.feed.generation.clone();
                model.control(ClientCommand::QueueControl { session_id: session_id.clone(), generation, operation })?;
            }
            None
        }
        MenuChoice::Restore(id) => { model.restore_pending(&id)?; None }
        MenuChoice::RetryPending(id) => { model.retry_pending(&id)?; None }
        MenuChoice::Dismiss(id) => { model.dismiss_pending(&id)?; None }
    };
    Ok(next.map_or(ModalAction::Close, ModalAction::Open))
}

// ---------------------------------------------------------------------------
// Feedback modal (KCP+FEC via chad-ops)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, Hash)]
enum FeedbackChoice {
    Submit,
    Close,
    RemoveAttachment(usize),
}

pub(in crate::app) struct FeedbackModal {
    pub editor: Editor,
    pub attachments: Vec<chad_ops::feedback::FeedbackAttachment>,
    pub error: Option<String>,
}

impl FeedbackModal {
    fn new(interact: &mut UiInteract) -> Self {
        interact.focus = Some(Field::ModalField(0));
        Self {
            editor: Editor::new(String::new()),
            attachments: Vec::new(),
            error: None,
        }
    }

    #[cfg(not(target_os = "android"))]
    pub fn attach_png(&mut self, png: Vec<u8>, width: u32, height: u32) {
        if self.attachments.len() >= chad_ops::protocol::MAX_ATTACHMENTS {
            self.error = Some(format!(
                "At most {} screenshots allowed.",
                chad_ops::protocol::MAX_ATTACHMENTS
            ));
            return;
        }
        let idx = self.attachments.len() + 1;
        self.attachments.push(chad_ops::feedback::FeedbackAttachment {
            filename: format!("screenshot-{idx}.png"),
            png,
            width,
            height,
        });
        self.error = None;
    }

    fn submit(&mut self, services: &mut Services) {
        if services.feedback.is_busy() {
            return;
        }
        let body = self.editor.text.clone();
        if body.trim().is_empty() && self.attachments.is_empty() {
            self.error = Some("Write feedback or paste a screenshot first.".into());
            return;
        }
        if services.ops_server.is_empty() {
            self.error = Some("No ops server configured.".into());
            return;
        }
        self.error = None;
        services.feedback.submit(
            services.ops_server.clone(),
            "tau".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
            body,
            self.attachments.clone(),
            services.wake_cb.clone(),
        );
    }
}

struct FeedbackGeometry {
    card: Rect,
    title_rect: Rect,
    hint_rect: Rect,
    editor_rect: Rect,
    chips: Vec<(Rect, String, ButtonHit<FeedbackChoice>)>,
    error_rect: Option<Rect>,
    buttons: Vec<(ButtonHit<FeedbackChoice>, &'static str, ButtonStyle)>,
}

fn feedback_geometry(
    modal: &FeedbackModal,
    renderer: &mut Renderer,
    bounds: Rect,
    s: f32,
    busy: bool,
) -> FeedbackGeometry {
    let pad = 18. * s;
    let w = (bounds.width - 28. * s).clamp(260. * s, 500. * s);
    let inner_w = (w - pad * 2.).max(40. * s);
    let title_h = 24. * s;
    let hint_h = 18. * s;
    let editor_h = 148. * s;
    let chip_h = 26. * s;
    let chip_gap = 6. * s;

    let mut chip_rows = 0usize;
    if !modal.attachments.is_empty() {
        chip_rows = 1;
        let mut cx = 0.0f32;
        for att in &modal.attachments {
            let label = format!("{} ({}×{})", att.filename, att.width, att.height);
            let cw = (renderer.label_width(&label, 12. * s, false) + 34. * s).min(inner_w);
            if cx > 0. && cx + cw > inner_w + 0.5 {
                chip_rows += 1;
                cx = cw + chip_gap;
            } else {
                cx += cw + chip_gap;
            }
        }
    }
    let chips_h = if chip_rows == 0 {
        0.
    } else {
        chip_rows as f32 * chip_h + (chip_rows - 1) as f32 * chip_gap + 10. * s
    };
    let error_h = if modal.error.is_some() { 22. * s } else { 0. };
    let btn_h = 36. * s;
    let card_h = pad + title_h + 4. * s + hint_h + 10. * s + editor_h + 10. * s + chips_h + error_h + btn_h + pad;
    let card = Rect::new(
        bounds.x + (bounds.width - w) / 2.,
        bounds.y + (bounds.height - card_h).max(20. * s) / 2.,
        w,
        card_h.min((bounds.height - 20. * s).max(160. * s)),
    );
    let x = card.x + pad;
    let title_rect = Rect::new(x, card.y + pad, inner_w, title_h);
    let hint_rect = Rect::new(x, title_rect.y + title_rect.height + 4. * s, inner_w, hint_h);
    let editor_rect = Rect::new(x, hint_rect.y + hint_rect.height + 10. * s, inner_w, editor_h);

    let mut chips = Vec::with_capacity(modal.attachments.len());
    if !modal.attachments.is_empty() {
        let mut cx = x;
        let mut cy = editor_rect.y + editor_rect.height + 10. * s;
        let x_sz = 20. * s;
        for (i, att) in modal.attachments.iter().enumerate() {
            let label = format!("{} ({}×{})", att.filename, att.width, att.height);
            let cw = (renderer.label_width(&label, 12. * s, false) + 34. * s).min(inner_w);
            if cx > x && cx + cw > x + inner_w + 0.5 {
                cx = x;
                cy += chip_h + chip_gap;
            }
            let r = Rect::new(cx, cy, cw, chip_h);
            let xr = Rect::new(r.x + r.width - x_sz - 3. * s, r.y + (r.height - x_sz) / 2., x_sz, x_sz);
            let choice = FeedbackChoice::RemoveAttachment(i);
            let hit = ButtonHit::pill(choice.clone(), key_pair(&"fb-chip", &choice), xr, card, !busy);
            chips.push((r, label, hit));
            cx += cw + chip_gap;
        }
    }

    let btn_y = card.y + card.height - pad - btn_h;
    let error_rect = modal.error.as_ref().map(|_| Rect::new(x, btn_y - error_h, inner_w, error_h));
    let submit_w = 104. * s;
    let cancel_w = 92. * s;
    let submit_r = Rect::new(x + inner_w - submit_w, btn_y, submit_w, btn_h);
    let cancel_r = Rect::new(submit_r.x - 8. * s - cancel_w, btn_y, cancel_w, btn_h);
    let buttons = vec![
        (
            ButtonHit::pill(FeedbackChoice::Submit, key_pair(&"fb-btn", &FeedbackChoice::Submit), submit_r, card, !busy),
            if busy { "Sending…" } else { "Send" },
            ButtonStyle::Primary,
        ),
        (
            ButtonHit::pill(FeedbackChoice::Close, key_pair(&"fb-btn", &FeedbackChoice::Close), cancel_r, card, !busy),
            "Cancel",
            ButtonStyle::Tonal,
        ),
    ];

    FeedbackGeometry {
        card,
        title_rect,
        hint_rect,
        editor_rect,
        chips,
        error_rect,
        buttons,
    }
}

fn paint_feedback(
    modal: &mut FeedbackModal,
    ui: &mut Ui,
    services: &mut Services,
    layer: &mut Layer,
    bounds: Rect,
) {
    let s = ui.scale;
    let busy = services.feedback.is_busy();
    layer.above();
    layer.rect(bounds, sanscale::Color([0., 0., 0., 0.8]));
    let g = feedback_geometry(modal, &mut services.renderer, bounds, s, busy);
    layer.rounded_rect(g.card, 16. * s, color(0x111b25));
    services.renderer.clipped_label(layer, "Send Feedback", g.title_rect, 17. * s, color(0xe5eaf0), true, g.card);
    services.renderer.clipped_label(
        layer,
        "Ctrl+V pastes a screenshot · Ctrl+Enter sends",
        g.hint_rect,
        12. * s,
        color(0x8c9cb3),
        false,
        g.card,
    );
    paint_editor(
        layer,
        &mut services.renderer,
        &mut modal.editor,
        g.editor_rect,
        g.card,
        15. * s,
        !busy && ui.interact.focus == Some(Field::ModalField(0)),
        "Write feedback…",
        true,
        ui.mobile,
    );
    for (chip_rect, label, x_hit) in &g.chips {
        layer.rounded_rect(*chip_rect, 13. * s, color(0x1b2735));
        let label_r = Rect::new(
            chip_rect.x + 10. * s,
            chip_rect.y + (chip_rect.height - 15. * s) / 2.,
            (x_hit.rect.x - chip_rect.x - 12. * s).max(1.),
            16. * s,
        );
        services.renderer.clipped_label(layer, label, label_r, 12. * s, color(0xcfe4fa), false, *chip_rect);
        paint_button(layer, &mut services.renderer, &mut ui.interact, x_hit, "", Some((Icon::Close, 12.)), ButtonStyle::Quiet, s);
    }
    if let (Some(err), Some(r)) = (&modal.error, g.error_rect) {
        services.renderer.clipped_label(layer, err, r, 12. * s, color(0xffb4ab), false, g.card);
    }
    for (hit, label, style) in &g.buttons {
        paint_button(layer, &mut services.renderer, &mut ui.interact, hit, label, None, *style, s);
    }
}

fn route_feedback(
    modal: &mut FeedbackModal,
    model: &mut Controller,
    ui: &mut Ui,
    services: &mut Services,
    bounds: Rect,
    event: &Event<'_>,
) -> ModalAction {
    let busy = services.feedback.is_busy();
    let composing = modal.editor.composing();
    if matches!(event, Event::Back) && composing {
        modal.editor.preedit(String::new(), None);
        ui.interact.dirty = true;
        return ModalAction::None;
    }
    if matches!(event, Event::Back | Event::Key { key: "Escape", .. }) && !composing && !busy {
        return ModalAction::Close;
    }
    if matches!(event, Event::Key { key: "Enter", ctrl: true, .. }) && !composing && !busy {
        modal.submit(services);
        ui.interact.dirty = true;
        return ModalAction::None;
    }
    let s = ui.scale;
    let g = feedback_geometry(modal, &mut services.renderer, bounds, s, busy);

    let mut all_hits: Vec<ButtonHit<FeedbackChoice>> = g.buttons.iter().map(|(h, ..)| h.clone()).collect();
    for (_, _, x_hit) in &g.chips {
        all_hits.push(x_hit.clone());
    }
    let (btn_handled, clicked, _) = route_buttons(&all_hits, event, s, &mut ui.interact);
    if let Some(choice) = clicked {
        match choice {
            FeedbackChoice::Close if !busy => return ModalAction::Close,
            FeedbackChoice::Submit => modal.submit(services),
            FeedbackChoice::RemoveAttachment(i) if !busy && i < modal.attachments.len() => {
                modal.attachments.remove(i);
            }
            _ => {}
        }
        ui.interact.dirty = true;
        return ModalAction::None;
    }
    if btn_handled {
        return ModalAction::None;
    }
    if route_editor(&mut modal.editor, Field::ModalField(0), g.editor_rect, g.card, !busy, event, model, ui, services).0 {
        return ModalAction::None;
    }
    if let Event::Down { point, .. } = *event
        && !contains(g.card, point)
        && !busy
    {
        return ModalAction::Close;
    }
    ModalAction::None
}
