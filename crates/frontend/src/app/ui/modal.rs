//! All modal overlays (Unified Settings, Topic, Operation, ImageViewer, Context Menu).
//! Each modal owns plain state plus pure layout -> paint and route procedures.
use super::kit::{
    ButtonHit, ButtonStyle, Field, Scroll, UiInteract, key_pair, paint_button, paint_editor,
    route_buttons, route_editor, route_tab, update_editor,
};
use super::settings::{SettingsModal, SettingsTab, paint_settings, route_settings};
use super::Event;
use crate::{
    app::PlatformAction,
    controller::Controller,
    editor::Editor,
    notice::DownloadTarget,
    render::{Layer, Renderer, color, contains, intersect},
};
use anyhow::Result;
use sanscale::{Rect, Vec2};
use std::path::PathBuf;
use tau_net::*;

#[derive(Clone)]
pub(in crate::app) enum TopicEdit {
    New,
    Rename(String),
    Prompt(String),
    Delete(String),
}

#[derive(Clone)]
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

pub(in crate::app) struct ImageSpec {
    pub path: PathBuf,
    pub name: String,
    pub target: DownloadTarget,
}

#[derive(Clone)]
pub(in crate::app) enum MenuChoice {
    RenameProject(String),
    ProjectPrompt(String),
    DeleteProject(String),
    AgentSetting(String, String),
    MoveMenu(String),
    ContextBack,
    MoveChat(String, String),
    Noop,
    Rename(String),
    ReviewRestore(String),
    Clone(String),
    Sleep(String),
    Delete(String),
    CopyRecoveredDraft(String),
    ForgetRecovered(String),
    Copy(String),
    CopyDetails(String, Vec<String>),
    CodexLogin(String),
    CopySelection,
    Fork(String),
    EditQueue(String, u64, String),
    Queue(QueueOperation),
    Restore(String),
    RetryPending(String),
    Dismiss(String),
}

pub(in crate::app) enum ModalSpec {
    Settings(SettingsTab),
    CodexLogin(Option<String>),
    Topic(TopicEdit),
    Operation(Operation),
    Image(ImageSpec),
    Menu(Menu),
}

pub(in crate::app) enum ModalAction {
    None,
    Close,
    Open(ModalSpec),
    OpenOperation(Operation),
    FocusNative(Field, u64),
    RequestPaste(Field),
    SaveImage { session: String, entry: String, path: PathBuf, name: String },
}

pub(in crate::app) enum Modal {
    Settings(Box<SettingsModal>),
    Topic(TopicModal),
    Operation(OperationModal),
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
            ModalSpec::Topic(edit) => Self::Topic(TopicModal::new(edit, model, interact)?),
            ModalSpec::Operation(Operation::Link(url)) if url == "tau:codex-login" => {
                let session = model.account.selected.clone();
                Self::Settings(Box::new(SettingsModal::new(SettingsTab::Connection, Some(session), model, interact)))
            }
            ModalSpec::Operation(op) => Self::Operation(OperationModal::new(op, model, interact)?),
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
    pub fn is_menu(&self) -> bool {
        matches!(self, Self::Menu(_))
    }
    pub fn covers_workspace(&self) -> bool {
        !self.is_menu()
    }
    pub fn codex_active(&self) -> bool {
        matches!(self, Self::Settings(s) if s.codex_active())
    }
    pub fn menu_chat(&self) -> Option<&str> {
        match self {
            Self::Menu(m) => m.chat.as_deref(),
            _ => None,
        }
    }
    pub fn menu_section(&self) -> Option<&str> {
        match self {
            Self::Menu(m) => m.section.as_deref(),
            _ => None,
        }
    }
    pub fn editor(&mut self, field: Field) -> Option<&mut Editor> {
        match self {
            Self::Settings(s) => s.editor(field),
            Self::Topic(t) => match field {
                Field::TopicName => t.name.as_mut(),
                Field::TopicPrompt => t.prompt.as_mut(),
                _ => None,
            },
            Self::Operation(o) => (field == Field::OperationValue).then_some(o.value.as_mut()).flatten(),
            Self::Image(_) | Self::Menu(_) => None,
        }
    }
    pub fn editor_ref(&self, field: Field) -> Option<&Editor> {
        match self {
            Self::Settings(s) => s.editor_ref(field),
            Self::Topic(t) => match field {
                Field::TopicName => t.name.as_ref(),
                Field::TopicPrompt => t.prompt.as_ref(),
                _ => None,
            },
            Self::Operation(o) => (field == Field::OperationValue).then_some(o.value.as_ref()).flatten(),
            Self::Image(_) | Self::Menu(_) => None,
        }
    }
    pub fn cancel_pointer(&mut self) {
        match self {
            Self::Settings(s) => {
                s.scroll.stop();
                s.for_each_editor(Editor::stop_scrolling);
            }
            Self::Topic(t) => {
                t.scroll.stop();
                if let Some(e) = &mut t.name { e.stop_scrolling(); }
                if let Some(e) = &mut t.prompt { e.stop_scrolling(); }
            }
            Self::Operation(o) => {
                o.scroll.stop();
                if let Some(e) = &mut o.value { e.stop_scrolling(); }
            }
            Self::Image(v) => v.cancel_pointer(),
            Self::Menu(m) => {
                m.scroll.stop();
                if let Some(p) = &mut m.parent { p.scroll.stop(); }
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        dt: f32,
        scale: f32,
        mobile: bool,
        model: &mut Controller,
        interact: &mut UiInteract,
        renderer: &mut Renderer,
        platform: &mut Vec<PlatformAction>,
    ) -> ModalAction {
        match self {
            Self::Settings(s) => s.update(dt, scale, mobile, model, interact, renderer, platform),
            Self::Topic(t) => t.update(dt, scale, mobile, model, interact, renderer, platform),
            Self::Operation(o) => o.update(dt, scale, mobile, model, interact, renderer, platform),
            Self::Image(v) => {
                if !v.spec.target.matches_source(&model.identity, model.account.source_lineage.as_deref()) {
                    return ModalAction::Close;
                }
                ModalAction::None
            }
            Self::Menu(m) => {
                if m.identity != model.identity
                    || m.lineage != model.account.source_lineage
                    || m.session != model.account.selected
                {
                    return ModalAction::Close;
                }
                interact.dirty |= m.scroll.update(dt, scale);
                if let Some(p) = &mut m.parent {
                    interact.dirty |= p.scroll.update(dt, scale);
                }
                ModalAction::None
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        model: &Controller,
        renderer: &mut Renderer,
        interact: &mut UiInteract,
        layer: &mut Layer,
        bounds: Rect,
        scale: f32,
        mobile: bool,
    ) {
        match self {
            Self::Settings(s) => paint_settings(s, model, renderer, interact, layer, bounds, scale, mobile),
            Self::Topic(t) => paint_topic(t, model, renderer, interact, layer, bounds, scale, mobile),
            Self::Operation(o) => paint_operation(o, model, renderer, interact, layer, bounds, scale, mobile),
            Self::Image(v) => paint_viewer(v, renderer, interact, layer, bounds, scale),
            Self::Menu(m) => paint_menu(m, renderer, interact, layer, bounds, scale),
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn route(
        &mut self,
        model: &mut Controller,
        renderer: &mut Renderer,
        interact: &mut UiInteract,
        platform: &mut Vec<PlatformAction>,
        bounds: Rect,
        scale: f32,
        mobile: bool,
        pointer_shift: bool,
        input_serial: u64,
        event: &Event<'_>,
    ) -> ModalAction {
        match self {
            Self::Settings(s) => {
                route_settings(s, model, renderer, interact, platform, bounds, scale, mobile, pointer_shift, input_serial, event)
            }
            Self::Topic(t) => {
                route_topic(t, model, renderer, interact, platform, bounds, scale, mobile, pointer_shift, input_serial, event)
            }
            Self::Operation(o) => {
                route_operation(o, model, renderer, interact, platform, bounds, scale, mobile, pointer_shift, input_serial, event)
            }
            Self::Image(v) => route_viewer(v, model, renderer, interact, bounds, scale, event),
            Self::Menu(m) => route_menu(m, model, renderer, interact, platform, bounds, scale, event),
        }
    }
}

// ---------------------------------------------------------------------------
// Topic modal
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TopicChoice {
    Save,
    Cancel,
    Continue,
    Move,
    Delete,
}
enum TopicKind {
    New(String),
    Rename(Project),
    Prompt(Project),
    Delete(Project),
    Choice(Project),
}
pub(in crate::app) struct TopicModal {
    kind: TopicKind,
    name: Option<Editor>,
    prompt: Option<Editor>,
    scroll: Scroll,
    identity: String,
    lineage: Option<String>,
    request: Option<String>,
}
impl TopicModal {
    fn new(edit: TopicEdit, model: &mut Controller, interact: &mut UiInteract) -> Result<Self> {
        if model.notice.as_ref().is_none_or(|n| n.download.is_none()) {
            model.notice = None;
        }
        let project = |id: &str| {
            model
                .account
                .projects
                .iter()
                .find(|p| p.id == id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Topic no longer exists"))
        };
        let (kind, name, prompt) = match edit {
            TopicEdit::New => (TopicKind::New(uuid::Uuid::new_v4().to_string()), Some(String::new()), Some(String::new())),
            TopicEdit::Rename(id) => {
                let p = project(&id)?;
                let v = p.name.clone();
                (TopicKind::Rename(p), Some(v), None)
            }
            TopicEdit::Prompt(id) => {
                let p = project(&id)?;
                let v = p.prompt.clone();
                (TopicKind::Prompt(p), None, Some(v))
            }
            TopicEdit::Delete(id) => (TopicKind::Delete(project(&id)?), None, None),
        };
        let name = name.map(Editor::line);
        let prompt = prompt.map(Editor::new);
        interact.focus = name
            .as_ref()
            .map(|_| Field::TopicName)
            .or_else(|| prompt.as_ref().map(|_| Field::TopicPrompt));
        Ok(Self {
            kind,
            name,
            prompt,
            scroll: Scroll::new(false),
            identity: model.identity.clone(),
            lineage: model.account.source_lineage.clone(),
            request: None,
        })
    }
    fn title(&self) -> String {
        match &self.kind {
            TopicKind::New(_) => "New topic".into(),
            TopicKind::Rename(_) => "Rename topic".into(),
            TopicKind::Prompt(p) => format!("{} — topic prompt", p.name),
            TopicKind::Delete(p) => format!("Delete topic “{}”?", p.name),
            TopicKind::Choice(p) => format!("Delete “{}” — what happens to its chats?", p.name),
        }
    }
    fn help(&self) -> &'static str {
        if self.prompt.is_some() {
            "New chats capture this prompt. Edits do not change existing chats. Moving a chat here replaces its topic prompt."
        } else if matches!(self.kind, TopicKind::Choice(_)) {
            "Moving keeps the chats and their history. Deleting chats permanently removes them and cannot be undone."
        } else if matches!(self.kind, TopicKind::Delete(_)) {
            "Next, choose whether to keep its chats in General or permanently delete them."
        } else {
            "Changes appear on all connected devices."
        }
    }
    fn choices(&self) -> &'static [(TopicChoice, &'static str, ButtonStyle)] {
        match self.kind {
            TopicKind::Delete(_) => &[
                (TopicChoice::Continue, "Continue", ButtonStyle::Primary),
                (TopicChoice::Cancel, "Cancel", ButtonStyle::Tonal),
            ],
            TopicKind::Choice(_) => &[
                (TopicChoice::Move, "Move chats to General", ButtonStyle::Tonal),
                (TopicChoice::Delete, "Delete chats permanently", ButtonStyle::Destructive),
                (TopicChoice::Cancel, "Cancel", ButtonStyle::Tonal),
            ],
            _ => &[
                (TopicChoice::Save, "Save", ButtonStyle::Primary),
                (TopicChoice::Cancel, "Cancel", ButtonStyle::Tonal),
            ],
        }
    }
    fn submit(&mut self, mode: Option<DeleteProjectMode>, model: &mut Controller, interact: &mut UiInteract) -> Result<()> {
        if self.request.is_some() {
            return Ok(());
        }
        let command = match &self.kind {
            TopicKind::New(project_id) => ClientCommand::CreateProject {
                project_id: project_id.clone(),
                name: self.name.as_ref().unwrap().value.clone(),
                prompt: self.prompt.as_ref().unwrap().value.clone(),
            },
            TopicKind::Rename(project) => ClientCommand::UpdateProject {
                project_id: project.id.clone(),
                revision: project.revision,
                name: self.name.as_ref().unwrap().value.clone(),
                prompt: project.prompt.clone(),
            },
            TopicKind::Prompt(project) => ClientCommand::UpdateProject {
                project_id: project.id.clone(),
                revision: project.revision,
                name: project.name.clone(),
                prompt: self.prompt.as_ref().unwrap().value.clone(),
            },
            TopicKind::Delete(project) => {
                self.kind = TopicKind::Choice(project.clone());
                interact.dirty = true;
                return Ok(());
            }
            TopicKind::Choice(project) => ClientCommand::DeleteProject {
                project_id: project.id.clone(),
                revision: project.revision,
                mode: mode.unwrap(),
            },
        };
        if let ClientCommand::CreateProject { name, prompt, .. }
        | ClientCommand::UpdateProject { name, prompt, .. } = &command
        {
            anyhow::ensure!(
                !name.trim().is_empty()
                    && name.chars().count() <= MAX_PROJECT_NAME_CHARS
                    && !name.chars().any(char::is_control),
                "Use a topic name of 1–{MAX_PROJECT_NAME_CHARS} characters on one line"
            );
            anyhow::ensure!(prompt.chars().count() <= MAX_PROJECT_PROMPT_CHARS, "Topic prompt is too long");
        }
        model.project_result = None;
        self.request = Some(model.request(command)?);
        interact.focus = None;
        Ok(())
    }
    fn update(
        &mut self,
        dt: f32,
        scale: f32,
        mobile: bool,
        model: &mut Controller,
        interact: &mut UiInteract,
        renderer: &mut Renderer,
        platform: &mut Vec<PlatformAction>,
    ) -> ModalAction {
        if self.identity != model.identity || self.lineage != model.account.source_lineage {
            return ModalAction::Close;
        }
        interact.dirty |= self.scroll.update(dt, scale);
        if let Some(request) = &self.request {
            if model.project_result.as_ref().is_some_and(|(id, _)| id == request) {
                let ok = model.project_result.take().unwrap().1;
                self.request = None;
                interact.dirty = true;
                if ok {
                    return ModalAction::Close;
                }
            } else if model.epoch.is_none() {
                self.request = None;
                model.notice = Some(
                    "Topic change unconfirmed. Reconnect and check before trying again; it was not resent.".into(),
                );
                interact.dirty = true;
            }
        }
        let enabled = self.request.is_none();
        if let Some(ed) = &mut self.name
            && update_editor(ed, Field::TopicName, enabled, dt, scale, mobile, interact, renderer, platform)
        {
            return ModalAction::FocusNative(Field::TopicName, ed.native_id());
        }
        if let Some(ed) = &mut self.prompt
            && update_editor(ed, Field::TopicPrompt, enabled, dt, scale, mobile, interact, renderer, platform)
        {
            return ModalAction::FocusNative(Field::TopicPrompt, ed.native_id());
        }
        ModalAction::None
    }
}

struct TopicLayout {
    card: Rect,
    body: Rect,
    content_height: f32,
    title: (String, Rect),
    help: (&'static str, Rect),
    feedback: Option<(String, bool, Rect)>,
    fields: Vec<(Field, &'static str, Rect, Rect)>, // field, label, label_rect, editor_rect
    buttons: Vec<(ButtonHit<TopicChoice>, &'static str, ButtonStyle)>,
}

fn layout_topic(modal: &TopicModal, model: &Controller, renderer: &mut Renderer, bounds: Rect, scale: f32) -> TopicLayout {
    let s = scale;
    let busy = modal.request.is_some();
    let w = (bounds.width - 24. * s).min(620. * s).max(200. * s);
    let inner_w = (w - 36. * s).max(1.);
    let title_str = modal.title();
    let title_h = renderer.label_height(&title_str, inner_w, 17. * s, true).max(24. * s);
    let help_str = modal.help();
    let help_h = renderer.label_height(help_str, inner_w, 12. * s, false).max(18. * s);
    let notice: Option<&str> = model.notice.as_ref().filter(|n| n.download.is_none()).map(|n| &**n);
    let feedback_text = notice.map(|t| (t.to_owned(), true)).or_else(|| busy.then(|| ("Saving…".into(), false)));
    let feedback_h = feedback_text
        .as_ref()
        .map_or(0., |(t, _)| (renderer.label_height(t, inner_w, 12. * s, false) + 8. * s).min(72. * s));
    let choices = modal.choices();
    let btns_h = choices.len() as f32 * 42. * s;
    let fields_content_h = (if modal.name.is_some() { 68. * s } else { 0. })
        + (if modal.prompt.is_some() { 200. * s } else { 0. });
    let total_body = help_h + 12. * s + fields_content_h + 8. * s;
    let desired_h = 16. * s + title_h + 10. * s + total_body + feedback_h + btns_h + 14. * s;
    let h = desired_h.min((bounds.height - 20. * s).max(120. * s));
    let card = Rect::new(bounds.x + (bounds.width - w) / 2., bounds.y + (bounds.height - h) / 2., w, h);
    let x = card.x + 18. * s;
    let title_rect = Rect::new(x, card.y + 14. * s, inner_w, title_h);
    let footer_y = card.y + card.height - 10. * s - btns_h;
    let feedback = feedback_text.map(|(text, err)| {
        (text, err, Rect::new(x, footer_y - feedback_h, inner_w, (feedback_h - 4. * s).max(1.)))
    });
    let body_top = title_rect.y + title_rect.height + 8. * s;
    let body = Rect::new(x, body_top, inner_w, (footer_y - feedback_h - body_top - 4. * s).max(1.));

    let mut y = body.y - modal.scroll.value;
    let content_start = y;
    let help_rect = Rect::new(x, y, inner_w, help_h);
    y += help_h + 12. * s;
    let mut fields = vec![];
    if modal.name.is_some() {
        fields.push((
            Field::TopicName,
            "Topic name",
            Rect::new(x, y, inner_w, 18. * s),
            Rect::new(x, y + 20. * s, inner_w, 40. * s),
        ));
        y += 68. * s;
    }
    if modal.prompt.is_some() {
        fields.push((
            Field::TopicPrompt,
            "Topic prompt (optional)",
            Rect::new(x, y, inner_w, 18. * s),
            Rect::new(x, y + 20. * s, inner_w, 170. * s),
        ));
        y += 198. * s;
    }
    let buttons = choices
        .iter()
        .enumerate()
        .map(|(i, (choice, label, style))| {
            let r = Rect::new(x, footer_y + i as f32 * 42. * s, inner_w, 36. * s);
            let enabled = !busy || *choice == TopicChoice::Cancel;
            (ButtonHit::pill(*choice, key_pair(&"topic-btn", choice), r, card, enabled), *label, *style)
        })
        .collect();
    TopicLayout {
        card,
        body,
        content_height: (y - content_start).max(0.) + 8. * s,
        title: (title_str, title_rect),
        help: (help_str, help_rect),
        feedback,
        fields,
        buttons,
    }
}

fn paint_topic(
    modal: &mut TopicModal,
    model: &Controller,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    layer: &mut Layer,
    bounds: Rect,
    scale: f32,
    mobile: bool,
) {
    layer.above();
    layer.rect(bounds, sanscale::Color([0., 0., 0., 0.8]));
    let mut layout = layout_topic(modal, model, renderer, bounds, scale);
    let max_scroll = (layout.content_height - layout.body.height).max(0.);
    if (modal.scroll.max - max_scroll).abs() > 0.5 || modal.scroll.value > max_scroll {
        modal.scroll.clamp_max(max_scroll);
        layout = layout_topic(modal, model, renderer, bounds, scale);
    }
    layer.rounded_rect(layout.card, 16. * scale, color(0x111b25));
    renderer.clipped_label(layer, &layout.title.0, layout.title.1, 17. * scale, color(0xe5eaf0), true, layout.card);
    renderer.clipped_label(layer, layout.help.0, layout.help.1, 12. * scale, color(0xb7c2ce), false, layout.body);
    let enabled = modal.request.is_none();
    for (field, label, label_rect, editor_rect) in &layout.fields {
        renderer.clipped_label(layer, label, *label_rect, 11. * scale, color(0xb7c2ce), false, layout.body);
        let editor = match field {
            Field::TopicName => modal.name.as_mut(),
            Field::TopicPrompt => modal.prompt.as_mut(),
            _ => None,
        };
        if let Some(ed) = editor {
            paint_editor(
                layer,
                renderer,
                ed,
                *editor_rect,
                layout.body,
                15. * scale,
                enabled && interact.focus == Some(*field),
                false,
                "",
                true,
                mobile,
            );
        }
    }
    if let Some((text, err, rect)) = &layout.feedback {
        renderer.clipped_label(
            layer,
            text,
            *rect,
            12. * scale,
            color(if *err { 0xffb4ab } else { 0xb7c2ce }),
            false,
            layout.card,
        );
    }
    for (hit, label, style) in &layout.buttons {
        paint_button(layer, renderer, interact, hit, label, None, *style, scale);
    }
    modal.scroll.paint(layer, layout.body, scale, interact, key_pair(&"topic-scroll", &0u8));
}

#[allow(clippy::too_many_arguments)]
fn route_topic(
    modal: &mut TopicModal,
    model: &mut Controller,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    platform: &mut Vec<PlatformAction>,
    bounds: Rect,
    scale: f32,
    mobile: bool,
    pointer_shift: bool,
    input_serial: u64,
    event: &Event<'_>,
) -> ModalAction {
    if modal.identity != model.identity || modal.lineage != model.account.source_lineage {
        return ModalAction::Close;
    }
    let composing = modal.name.as_ref().is_some_and(Editor::composing)
        || modal.prompt.as_ref().is_some_and(Editor::composing);
    if matches!(event, Event::Back) && composing {
        if let Some(e) = &mut modal.name { e.preedit(String::new(), None); }
        if let Some(e) = &mut modal.prompt { e.preedit(String::new(), None); }
        interact.dirty = true;
        return ModalAction::None;
    }
    if matches!(event, Event::Back | Event::Key { key: "Escape", .. }) && !composing {
        return ModalAction::Close;
    }
    let layout = layout_topic(modal, model, renderer, bounds, scale);
    modal.scroll.clamp_max((layout.content_height - layout.body.height).max(0.));
    let scroll_key = key_pair(&"topic-scroll", &0u8);
    let enabled = modal.request.is_none();

    if let Event::Key { key: "Tab", ctrl: false, shift } = *event {
        let fields: Vec<Field> = if enabled { layout.fields.iter().map(|(f, ..)| *f).collect() } else { vec![] };
        route_tab(&fields, shift, composing, interact);
        return ModalAction::None;
    }
    if modal.scroll.bar_event(layout.body, scale, scroll_key, event, interact) {
        return ModalAction::None;
    }
    let hits: Vec<ButtonHit<TopicChoice>> = layout.buttons.into_iter().map(|(h, _, _)| h).collect();
    let (btn_handled, clicked, _) = route_buttons(&hits, event, scale, interact);
    if let Some(choice) = clicked {
        if choice == TopicChoice::Cancel {
            return ModalAction::Close;
        }
        let mode = match choice {
            TopicChoice::Move => Some(DeleteProjectMode::MoveToGeneral),
            TopicChoice::Delete => Some(DeleteProjectMode::DeleteChats),
            _ => None,
        };
        if let Err(error) = modal.submit(mode, model, interact) {
            model.notice = Some(error.to_string().into());
        }
        interact.dirty = true;
        return ModalAction::None;
    }
    if btn_handled {
        return ModalAction::None;
    }
    let mut ed_handled = false;
    let mut ed_action = ModalAction::None;
    for (field, _, _, editor_rect) in &layout.fields {
        let editor = match field {
            Field::TopicName => modal.name.as_mut(),
            Field::TopicPrompt => modal.prompt.as_mut(),
            _ => None,
        };
        if let Some(ed) = editor {
            let out = route_editor(
                ed,
                *field,
                *editor_rect,
                layout.body,
                enabled,
                event,
                scale,
                mobile,
                pointer_shift,
                input_serial,
                interact,
                renderer,
                platform,
            );
            if let Some((f, id)) = out.focus_native {
                ed_action = ModalAction::FocusNative(f, id);
            } else if let Some(f) = out.request_paste {
                ed_action = ModalAction::RequestPaste(f);
            }
            if out.handled {
                ed_handled = true;
                break;
            }
        }
    }
    modal.scroll.event(layout.body, scale, scroll_key, event, ed_handled, interact);
    ed_action
}

// ---------------------------------------------------------------------------
// Operation modal (short confirmations, rename, agent command, queue edit, outbox)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Eq, Hash)]
enum OpChoice {
    Submit,
    Close,
    Page(usize),
    Inspect(String),
    Copy(String),
    Check(String),
    Retry(String),
    Forget(String),
}

pub(in crate::app) struct OperationModal {
    title: String,
    field_label: &'static str,
    value: Option<Editor>,
    buttons: Vec<(OpChoice, String)>,
    operation: Operation,
    scroll: Scroll,
    identity: String,
    lineage: Option<String>,
}
impl OperationModal {
    fn new(operation: Operation, model: &mut Controller, interact: &mut UiInteract) -> Result<Self> {
        if model.notice.as_ref().is_none_or(|n| n.download.is_none()) {
            model.notice = None;
        }
        let (title, field, submit) = match &operation {
            Operation::Rename(session) => (
                "Rename chat".into(),
                Some((
                    "Title",
                    Editor::line(
                        model
                            .account
                            .sessions
                            .iter()
                            .find(|s| &s.id == session)
                            .map(|s| s.title.clone())
                            .unwrap_or_default(),
                    ),
                )),
                "Save",
            ),
            Operation::Delete(id) => {
                if model.is_draft(id) {
                    ("Discard this draft chat and its files?".into(), None, "Discard")
                } else {
                    ("Permanently delete this chat and its files?".into(), None, "Delete permanently")
                }
            }
            Operation::Agent(session, command) => {
                let chat = model.account.sessions.iter().find(|s| &s.id == session);
                let (label, value) = match command.as_str() {
                    "model" => (
                        "provider/model",
                        chat.and_then(|s| s.model.as_ref())
                            .map(|m| format!("{}/{}", m.provider, m.model_id))
                            .unwrap_or_default(),
                    ),
                    "thinking" => (
                        "off / minimal / low / medium / high / xhigh / max",
                        chat.and_then(|s| s.thinking_level.clone()).unwrap_or_default(),
                    ),
                    "fast" => ("on / off / status", String::new()),
                    _ => ("Optional compaction instructions", String::new()),
                };
                (format!("Chat {command}"), Some((label, Editor::line(value))), "Apply")
            }
            Operation::Queue { text, .. } => ("Edit queued message".into(), Some(("Message", Editor::new(text.clone()))), "Save"),
            Operation::Link(url) => {
                let parsed = url::Url::parse(url)?;
                anyhow::ensure!(
                    matches!(parsed.scheme(), "https" | "http" | "mailto"),
                    "Only web and mail links can be opened"
                );
                (format!("Open link?\n{url}"), None, "Open")
            }
            Operation::Outbox(_) => ("Saved immutable actions".into(), None, ""),
            Operation::Inspect(key) => (format!("Saved intent {key}"), None, ""),
            Operation::ForgetControl(_) => (
                "Forget this saved intent? This does NOT undo or cancel a daemon action.".into(),
                None,
                "Forget locally",
            ),
            Operation::ForgetRecovered(_) => (
                "Forget this local chat, its drafts and files? This does not undo or cancel source work. Saved daemon actions remain in Settings."
                    .into(),
                None,
                "Forget local chat",
            ),
            Operation::Review(_) => (
                "Restored history may omit external effects or paid work. Inspect those outcomes first. This acknowledgment only permits future explicit execution; it does not resume or resend anything."
                    .into(),
                None,
                "Allow future explicit execution",
            ),
        };
        let mut buttons = vec![];
        match &operation {
            Operation::Outbox(page) => {
                for (key, saved) in model.account.pending_controls.iter().skip(page * 5).take(5) {
                    let kind = serde_json::to_value(&saved.request.command)?
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    buttons.push((
                        OpChoice::Inspect(key.clone()),
                        format!(
                            "{kind} · {}",
                            if saved.blocked {
                                "needs reconciliation"
                            } else if saved.accepted {
                                "accepted"
                            } else {
                                "unconfirmed"
                            }
                        ),
                    ));
                }
                if *page > 0 {
                    buttons.push((OpChoice::Page(page - 1), "Previous".into()));
                }
                if (page + 1) * 5 < model.account.pending_controls.len() {
                    buttons.push((OpChoice::Page(page + 1), "Next".into()));
                }
            }
            Operation::Inspect(key) => {
                let saved = model
                    .account
                    .pending_controls
                    .get(key)
                    .ok_or_else(|| anyhow::anyhow!("Saved intent already reconciled"))?;
                buttons.extend([
                    (OpChoice::Copy(serde_json::to_string_pretty(&saved.request)?), "Copy complete saved intent".into()),
                    (OpChoice::Check(key.clone()), "Check daemon receipt (no execution)".into()),
                    (OpChoice::Retry(key.clone()), "Explicitly retry original ID".into()),
                    (OpChoice::Forget(key.clone()), "Forget local intent…".into()),
                    (OpChoice::Page(0), "Back".into()),
                ]);
            }
            _ => buttons.push((OpChoice::Submit, submit.into())),
        }
        buttons.push((
            OpChoice::Close,
            if matches!(operation, Operation::Outbox(_) | Operation::Inspect(_)) { "Close" } else { "Cancel" }.into(),
        ));
        let (field_label, value) = match field {
            Some((l, e)) => (l, Some(e)),
            None => ("", None),
        };
        interact.focus = value.as_ref().map(|_| Field::OperationValue);
        Ok(Self {
            title,
            field_label,
            value,
            buttons,
            operation,
            scroll: Scroll::new(false),
            identity: model.identity.clone(),
            lineage: model.account.source_lineage.clone(),
        })
    }
    fn submit(&mut self, model: &mut Controller, platform: &mut Vec<PlatformAction>) -> Result<()> {
        let value = self.value.as_ref().map(|e| e.value.clone()).unwrap_or_default();
        match &self.operation {
            Operation::Rename(id) => {
                model.request(ClientCommand::RenameSession { session_id: id.clone(), title: value })?;
            }
            Operation::Delete(id) => {
                if model.is_draft(id) {
                    model.delete_draft(id)?;
                } else {
                    model.request(ClientCommand::DeleteSession { session_id: id.clone() })?;
                }
            }
            Operation::Agent(session, command) => {
                model.ensure_chat(session)?;
                if command == "model" && model.quick_start(session) {
                    model.choose_model(session, value.trim())?;
                } else {
                    model.control(ClientCommand::Prompt {
                        session_id: session.clone(),
                        text: format!("/{command} {value}"),
                        create: None,
                    })?;
                }
            }
            Operation::Queue { session, id, revision, .. } => {
                let generation = model
                    .chats
                    .get(session)
                    .ok_or_else(|| anyhow::anyhow!("Chat no longer available"))?
                    .feed
                    .generation
                    .clone();
                model.control(ClientCommand::QueueControl {
                    session_id: session.clone(),
                    generation,
                    operation: QueueOperation::Edit { request_id: id.clone(), revision: *revision, text: value },
                })?;
            }
            Operation::Link(url) => platform.push(PlatformAction::OpenUrl(url.clone())),
            Operation::ForgetControl(id) => model.forget_control(id)?,
            Operation::ForgetRecovered(id) => model.forget_missing_chat(id)?,
            Operation::Review(id) => {
                model.request(ClientCommand::ReviewRestore { session_id: id.clone() })?;
            }
            Operation::Outbox(_) | Operation::Inspect(_) => {}
        }
        Ok(())
    }
    fn update(
        &mut self,
        dt: f32,
        scale: f32,
        mobile: bool,
        model: &mut Controller,
        interact: &mut UiInteract,
        renderer: &mut Renderer,
        platform: &mut Vec<PlatformAction>,
    ) -> ModalAction {
        if self.identity != model.identity || self.lineage != model.account.source_lineage {
            return ModalAction::Close;
        }
        interact.dirty |= self.scroll.update(dt, scale);
        if let Some(ed) = &mut self.value
            && update_editor(ed, Field::OperationValue, true, dt, scale, mobile, interact, renderer, platform)
        {
            return ModalAction::FocusNative(Field::OperationValue, ed.native_id());
        }
        ModalAction::None
    }
}

struct OpLayout {
    card: Rect,
    title_rect: Rect,
    field: Option<(Rect, Rect)>,
    feedback: Option<(String, Rect)>,
    buttons: Vec<(ButtonHit<OpChoice>, String, ButtonStyle)>,
}

fn layout_operation(modal: &OperationModal, model: &Controller, renderer: &mut Renderer, bounds: Rect, scale: f32) -> OpLayout {
    let s = scale;
    let w = (bounds.width - 24. * s).min(620. * s).max(200. * s);
    let inner_w = (w - 40. * s).max(1.);
    let title_h = renderer.label_height(&modal.title, inner_w, 17. * s, true).max(30. * s);
    let count = modal.buttons.len().max(1);
    let feedback_text = model.notice.as_ref().filter(|n| n.download.is_none()).map(|n| n.to_string());
    let feedback_h = feedback_text
        .as_ref()
        .map_or(0., |t| (renderer.label_height(t, inner_w, 13. * s, false) + 12. * s).min(90. * s));
    let button_h = (36. * s).min(((bounds.height - title_h - 60. * s) / count as f32).max(24. * s));
    let field_h = if modal.value.is_some() {
        (if matches!(modal.operation, Operation::Queue { .. }) { 180. } else { 44. }) * s
    } else {
        0.
    };
    let field_total = if modal.value.is_some() { field_h + 28. * s } else { 0. };
    let height = (title_h + 36. * s + field_total + feedback_h + count as f32 * (button_h + 6. * s))
        .min((bounds.height - 16. * s).max(120. * s));
    let card = Rect::new(bounds.x + (bounds.width - w) / 2., bounds.y + (bounds.height - height) / 2., w, height);
    let x = card.x + 20. * s;
    let title_rect = Rect::new(x, card.y + 14. * s, inner_w, title_h);
    let footer = card.y + card.height - 10. * s - count as f32 * (button_h + 6. * s);
    let field = modal.value.as_ref().map(|_| {
        let top = title_rect.y + title_rect.height + 10. * s;
        let avail = (footer - feedback_h - top - 6. * s).max(24. * s);
        (Rect::new(x, top, inner_w, 18. * s), Rect::new(x, top + 20. * s, inner_w, (avail - 20. * s).max(24. * s)))
    });
    let feedback = feedback_text.map(|text| (text, Rect::new(x, footer - feedback_h, inner_w, feedback_h)));
    let buttons = modal
        .buttons
        .iter()
        .enumerate()
        .map(|(i, (choice, label))| {
            let r = Rect::new(x, footer + i as f32 * (button_h + 6. * s), inner_w, button_h);
            let style = if *choice == OpChoice::Submit { ButtonStyle::Primary } else { ButtonStyle::Tonal };
            (ButtonHit::pill(choice.clone(), key_pair(&"op-btn", choice), r, card, true), label.clone(), style)
        })
        .collect();
    OpLayout { card, title_rect, field, feedback, buttons }
}

fn paint_operation(
    modal: &mut OperationModal,
    model: &Controller,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    layer: &mut Layer,
    bounds: Rect,
    scale: f32,
    mobile: bool,
) {
    layer.above();
    layer.rect(bounds, sanscale::Color([0., 0., 0., 0.8]));
    let layout = layout_operation(modal, model, renderer, bounds, scale);
    layer.rounded_rect(layout.card, 16. * scale, color(0x111b25));
    renderer.clipped_label(layer, &modal.title, layout.title_rect, 17. * scale, color(0xe5eaf0), true, layout.card);
    if let (Some((label_rect, editor_rect)), Some(ed)) = (layout.field, modal.value.as_mut()) {
        renderer.clipped_label(layer, modal.field_label, label_rect, 11. * scale, color(0xb7c2ce), false, layout.card);
        paint_editor(
            layer,
            renderer,
            ed,
            editor_rect,
            layout.card,
            15. * scale,
            interact.focus == Some(Field::OperationValue),
            false,
            "",
            true,
            mobile,
        );
    }
    if let Some((text, rect)) = &layout.feedback {
        renderer.clipped_label(layer, text, *rect, 12. * scale, color(0xffb4ab), false, layout.card);
    }
    for (hit, label, style) in &layout.buttons {
        paint_button(layer, renderer, interact, hit, label, None, *style, scale);
    }
}

#[allow(clippy::too_many_arguments)]
fn route_operation(
    modal: &mut OperationModal,
    model: &mut Controller,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    platform: &mut Vec<PlatformAction>,
    bounds: Rect,
    scale: f32,
    mobile: bool,
    pointer_shift: bool,
    input_serial: u64,
    event: &Event<'_>,
) -> ModalAction {
    if modal.identity != model.identity || modal.lineage != model.account.source_lineage {
        return ModalAction::Close;
    }
    let composing = modal.value.as_ref().is_some_and(Editor::composing);
    if matches!(event, Event::Back | Event::Key { key: "Escape", .. }) && !composing {
        return ModalAction::Close;
    }
    if matches!(event, Event::Key { key: "Enter", shift: false, .. })
        && !composing
        && !mobile
        && matches!(modal.operation, Operation::Rename(_))
    {
        match modal.submit(model, platform) {
            Ok(()) => return ModalAction::Close,
            Err(error) => {
                model.notice = Some(error.to_string().into());
                interact.dirty = true;
                return ModalAction::None;
            }
        }
    }
    let layout = layout_operation(modal, model, renderer, bounds, scale);
    let hits: Vec<ButtonHit<OpChoice>> = layout.buttons.into_iter().map(|(h, _, _)| h).collect();
    let (btn_handled, clicked, _) = route_buttons(&hits, event, scale, interact);
    if let Some(choice) = clicked {
        let result = match choice {
            OpChoice::Close => return ModalAction::Close,
            OpChoice::Submit => {
                let r = modal.submit(model, platform);
                if r.is_ok() {
                    return ModalAction::Close;
                }
                r
            }
            OpChoice::Page(page) => return ModalAction::OpenOperation(Operation::Outbox(page)),
            OpChoice::Inspect(key) => return ModalAction::OpenOperation(Operation::Inspect(key)),
            OpChoice::Forget(key) => return ModalAction::OpenOperation(Operation::ForgetControl(key)),
            OpChoice::Copy(text) => {
                platform.push(PlatformAction::Copy(text));
                Ok(())
            }
            OpChoice::Check(key) => model.check_control(&key).map(|()| {
                model.notice = Some("Checking the original operation; nothing is being reexecuted".into());
            }),
            OpChoice::Retry(key) => model.retry_control(&key).map(|()| {
                model.notice = Some(
                    "Submitted the original immutable ID; uncertain effects are not automatically repeated".into(),
                );
            }),
        };
        if let Err(error) = result {
            model.notice = Some(error.to_string().into());
        }
        interact.dirty = true;
        return ModalAction::None;
    }
    if btn_handled {
        return ModalAction::None;
    }
    if let (Some((_, editor_rect)), Some(ed)) = (layout.field, modal.value.as_mut()) {
        let out = route_editor(
            ed,
            Field::OperationValue,
            editor_rect,
            layout.card,
            true,
            event,
            scale,
            mobile,
            pointer_shift,
            input_serial,
            interact,
            renderer,
            platform,
        );
        if let Some((f, id)) = out.focus_native {
            return ModalAction::FocusNative(f, id);
        }
        if let Some(f) = out.request_paste {
            return ModalAction::RequestPaste(f);
        }
    }
    ModalAction::None
}

// ---------------------------------------------------------------------------
// Image viewer modal
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ViewerChoice {
    Back,
    Smaller,
    Fit,
    Larger,
    Save,
}
pub(in crate::app) struct ImageViewer {
    spec: ImageSpec,
    zoom: f32,
    pan: Vec2,
    pointer: Option<(u64, Vec2, Vec2, bool)>,
    second: Option<(u64, Vec2)>,
}
impl ImageViewer {
    fn new(spec: ImageSpec) -> Self {
        Self { spec, zoom: 1., pan: Vec2::new(0., 0.), pointer: None, second: None }
    }
    fn cancel_pointer(&mut self) {
        self.pointer = None;
        self.second = None;
    }
}

fn viewer_buttons(bounds: Rect, scale: f32) -> Vec<(ButtonHit<ViewerChoice>, &'static str)> {
    [
        (ViewerChoice::Back, "Back"),
        (ViewerChoice::Smaller, "−"),
        (ViewerChoice::Fit, "Fit"),
        (ViewerChoice::Larger, "+"),
        (ViewerChoice::Save, "↓"),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (choice, label))| {
        let r = Rect::new(bounds.x + (12. + i as f32 * 66.) * scale, bounds.y + 8. * scale, 60. * scale, 38. * scale);
        (ButtonHit::pill(choice, key_pair(&"viewer-btn", &choice), r, bounds, true), label)
    })
    .collect()
}

fn paint_viewer(
    viewer: &mut ImageViewer,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    layer: &mut Layer,
    bounds: Rect,
    scale: f32,
) {
    layer.above();
    layer.rect(bounds, color(0x06090d));
    match renderer.image_size(&viewer.spec.path) {
        Ok((w, h)) => {
            let fit = (bounds.width / w as f32).min((bounds.height - 100. * scale) / h as f32);
            let width = w as f32 * fit * viewer.zoom;
            let height = h as f32 * fit * viewer.zoom;
            let rect = Rect::new(
                bounds.x + (bounds.width - width) / 2. + viewer.pan.x,
                bounds.y + 60. * scale + (bounds.height - 100. * scale - height) / 2. + viewer.pan.y,
                width,
                height,
            );
            let clip = Rect::new(bounds.x, bounds.y + 56. * scale, bounds.width, (bounds.height - 100. * scale).max(0.));
            layer.images.push((viewer.spec.path.clone(), rect, clip));
        }
        Err(error) => {
            renderer.label(
                layer,
                &error,
                Rect::new(bounds.x + 20. * scale, bounds.y + 80. * scale, bounds.width - 40. * scale, 100. * scale),
                15. * scale,
                color(0xffb4ab),
                false,
            );
        }
    }
    layer.above();
    for (hit, label) in viewer_buttons(bounds, scale) {
        paint_button(layer, renderer, interact, &hit, label, None, ButtonStyle::Tonal, scale);
    }
}

fn route_viewer(
    viewer: &mut ImageViewer,
    model: &Controller,
    _renderer: &mut Renderer,
    interact: &mut UiInteract,
    bounds: Rect,
    scale: f32,
    event: &Event<'_>,
) -> ModalAction {
    if !viewer.spec.target.matches_source(&model.identity, model.account.source_lineage.as_deref()) {
        return ModalAction::Close;
    }
    if matches!(event, Event::Back | Event::Key { key: "Escape", .. }) {
        return ModalAction::Close;
    }
    if viewer.pointer.is_none() {
        let hits: Vec<ButtonHit<ViewerChoice>> = viewer_buttons(bounds, scale).into_iter().map(|(h, _)| h).collect();
        let (handled, clicked, _) = route_buttons(&hits, event, scale, interact);
        if let Some(choice) = clicked {
            match choice {
                ViewerChoice::Back => return ModalAction::Close,
                ViewerChoice::Smaller => viewer.zoom = (viewer.zoom * 0.8).max(1.),
                ViewerChoice::Larger => viewer.zoom = (viewer.zoom * 1.25).min(16.),
                ViewerChoice::Fit => {
                    viewer.zoom = 1.;
                    viewer.pan = Vec2::new(0., 0.);
                }
                ViewerChoice::Save => {
                    return ModalAction::SaveImage {
                        session: viewer.spec.target.session.clone(),
                        entry: viewer.spec.target.entry.clone(),
                        path: viewer.spec.path.clone(),
                        name: viewer.spec.name.clone(),
                    };
                }
            }
            interact.dirty = true;
            return ModalAction::None;
        }
        if handled {
            return ModalAction::None;
        }
    }
    match *event {
        Event::Down { pointer, point, .. } if interact.pressed.is_none() => {
            if let Some((id, _, _, _)) = viewer.pointer {
                if id != pointer && viewer.second.is_none() {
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
                        *dragged = true;
                        interact.dirty = true;
                    }
                } else if pointer == *id {
                    if (point.x - start.x).abs() + (point.y - start.y).abs() > 7. * scale {
                        *dragged = true;
                    }
                    if *dragged && viewer.zoom > 1. {
                        viewer.pan.x += point.x - last.x;
                        viewer.pan.y += point.y - last.y;
                        interact.dirty = true;
                    }
                    *last = point;
                }
            }
        }
        Event::Up { pointer, .. } => {
            if viewer.second.is_some_and(|(id, _)| id == pointer) {
                viewer.second = None;
            } else if viewer.pointer.is_some_and(|(id, ..)| id == pointer) {
                viewer.pointer = None;
                viewer.second = None;
            }
        }
        Event::Wheel { amount, .. } => {
            viewer.zoom = (viewer.zoom * if amount < 0. { 1.12 } else { 0.89 }).clamp(1., 16.);
            if viewer.zoom <= 1. {
                viewer.pan = Vec2::new(0., 0.);
            }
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
    identity: String,
    lineage: Option<String>,
    session: Option<String>,
}
impl Menu {
    pub fn new(
        at: Vec2,
        section: Option<String>,
        chat: Option<String>,
        options: Vec<(String, MenuChoice)>,
        model: &Controller,
    ) -> Self {
        Self {
            at,
            section,
            chat,
            options,
            selected: 0,
            scroll: Scroll::new(false),
            parent: None,
            identity: model.identity.clone(),
            lineage: model.account.source_lineage.clone(),
            session: model.account.selected.clone(),
        }
    }
    pub fn project_menu(id: &str, point: Vec2, model: &Controller) -> Self {
        let mut options = vec![];
        if id != GENERAL_PROJECT_ID {
            options.push(("Rename…".into(), MenuChoice::RenameProject(id.into())));
        }
        options.push(("Edit topic prompt…".into(), MenuChoice::ProjectPrompt(id.into())));
        if id != GENERAL_PROJECT_ID {
            options.push(("Delete topic…".into(), MenuChoice::DeleteProject(id.into())));
        }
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
    fn move_submenu(mut parent: Box<Self>, session: String, model: &Controller) -> Self {
        if let Some(original) = parent.parent.take() {
            parent = original;
        }
        let current = model.account.sessions.iter().find(|s| s.id == session).map(|s| &s.project_id);
        let mut options = vec![("‹  Move to topic".into(), MenuChoice::ContextBack)];
        options.extend(model.account.projects.iter().map(|p| {
            if current == Some(&p.id) {
                (format!("✓  {}", p.name), MenuChoice::Noop)
            } else {
                (p.name.clone(), MenuChoice::MoveChat(session.clone(), p.id.clone()))
            }
        }));
        let mut menu = Self::new(parent.at, None, Some(session), options, model);
        menu.selected = 1.min(menu.options.len().saturating_sub(1));
        menu.parent = Some(parent);
        menu
    }
}

fn menu_rects(menu: &Menu, bounds: Rect, scale: f32) -> (Rect, Option<Rect>) {
    let s = scale;
    let w = (240. * s).min(bounds.width - 16. * s).max(1.);
    let rect_for = |m: &Menu, x: f32| {
        let h = ((m.options.len() as f32 * 36. + 8.) * s).min((bounds.height - 16. * s).max(1.));
        Rect::new(
            x.clamp(bounds.x + 8. * s, (bounds.x + bounds.width - w - 8. * s).max(bounds.x + 8. * s)),
            m.at.y.clamp(bounds.y + 8. * s, (bounds.y + bounds.height - h - 8. * s).max(bounds.y + 8. * s)),
            w,
            h,
        )
    };
    let mut rect = rect_for(menu, menu.at.x);
    if let Some(parent) = &menu.parent
        && bounds.width >= w * 2. + 24. * s
    {
        let mut pr = rect_for(parent, parent.at.x);
        let x = if pr.x + 2. * w + 8. * s <= bounds.x + bounds.width {
            pr.x + w
        } else if pr.x - w >= bounds.x {
            pr.x - w
        } else {
            pr.x = bounds.x + 8. * s;
            pr.x + w
        };
        rect.x = x;
        rect.y = rect.y.clamp(bounds.y + 8. * s, (bounds.y + bounds.height - rect.height - 8. * s).max(bounds.y + 8. * s));
        (rect, Some(pr))
    } else {
        (rect, None)
    }
}

fn menu_item_hits(menu: &Menu, rect: Rect, bounds: Rect, scale: f32, tag: u8) -> (Rect, Vec<ButtonHit<usize>>) {
    let s = scale;
    let clip = intersect(Rect::new(rect.x + 4. * s, rect.y + 4. * s, rect.width - 8. * s, (rect.height - 8. * s).max(0.)), bounds);
    let hits = menu
        .options
        .iter()
        .enumerate()
        .map(|(i, (_, choice))| {
            let r = Rect::new(clip.x, clip.y + i as f32 * 36. * s - menu.scroll.value, clip.width, 36. * s);
            ButtonHit::rounded(i, key_pair(&("menu", tag), &i), r, clip, 4. * s, !matches!(choice, MenuChoice::Noop))
        })
        .collect();
    (clip, hits)
}

fn paint_one_menu(
    menu: &mut Menu,
    rect: Rect,
    bounds: Rect,
    scale: f32,
    tag: u8,
    active: bool,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    layer: &mut Layer,
) {
    let s = scale;
    layer.above();
    layer.rounded_rect(rect, 8. * s, color(0x36343b));
    let clip = intersect(Rect::new(rect.x + 4. * s, rect.y + 4. * s, rect.width - 8. * s, (rect.height - 8. * s).max(0.)), bounds);
    menu.scroll.clamp_max((menu.options.len() as f32 * 36. * s - clip.height).max(0.));
    let (_, hits) = menu_item_hits(menu, rect, bounds, scale, tag);
    for (i, ((label, choice), hit)) in menu.options.iter().zip(&hits).enumerate() {
        if intersect(hit.rect, clip).height <= 0. {
            continue;
        }
        if interact.hovered.is_some_and(|(k, _)| k == hit.key)
            || active && interact.hover.is_none() && menu.selected == i
            || !active && matches!(choice, MenuChoice::MoveMenu(_))
        {
            layer.clipped_rounded_rect(hit.rect, 4. * s, color(0x494750), clip);
        }
        interact.highlight(layer, hit.key, hit.rect, hit.corners, clip, hit.enabled, false);
        renderer.clipped_label(
            layer,
            label,
            Rect::new(hit.rect.x + 12. * s, hit.rect.y + 9. * s, hit.rect.width - 24. * s, 22. * s),
            14. * s,
            color(if !hit.enabled {
                0x82909f
            } else if matches!(choice, MenuChoice::Delete(_) | MenuChoice::DeleteProject(_)) {
                0xffb4ab
            } else {
                0xe5eaf0
            }),
            false,
            clip,
        );
    }
    menu.scroll.paint(layer, clip, scale, interact, key_pair(&"menu-scroll", &tag));
}

fn paint_menu(
    menu: &mut Menu,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    layer: &mut Layer,
    bounds: Rect,
    scale: f32,
) {
    let (rect, parent_rect) = menu_rects(menu, bounds, scale);
    if let (Some(parent), Some(pr)) = (&mut menu.parent, parent_rect) {
        paint_one_menu(parent, pr, bounds, scale, 1, false, renderer, interact, layer);
    }
    paint_one_menu(menu, rect, bounds, scale, 0, true, renderer, interact, layer);
}

#[allow(clippy::too_many_arguments)]
fn route_menu(
    menu: &mut Menu,
    model: &mut Controller,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    platform: &mut Vec<PlatformAction>,
    bounds: Rect,
    scale: f32,
    event: &Event<'_>,
) -> ModalAction {
    if menu.identity != model.identity
        || menu.lineage != model.account.source_lineage
        || menu.session != model.account.selected
    {
        return ModalAction::Close;
    }
    let (rect, parent_rect) = menu_rects(menu, bounds, scale);
    let contains_any = |p: Vec2| contains(rect, p) || parent_rect.is_some_and(|pr| contains(pr, p));
    let choice = match *event {
        Event::Back | Event::Key { key: "Escape" | "ArrowLeft", .. } => {
            if let Some(parent) = menu.parent.take() {
                return ModalAction::Open(ModalSpec::Menu(*parent));
            }
            return ModalAction::Close;
        }
        Event::Key { key: "ArrowUp" | "ArrowDown" | "Home" | "End", .. } => {
            if !menu.options.is_empty() {
                if let Event::Key { key, .. } = *event {
                    menu.selected = match key {
                        "ArrowUp" => (menu.selected + menu.options.len() - 1) % menu.options.len(),
                        "ArrowDown" => (menu.selected + 1) % menu.options.len(),
                        "Home" => 0,
                        _ => menu.options.len() - 1,
                    };
                }
                interact.hover = None;
                let clip_h = (rect.height - 8. * scale).max(0.);
                let top = menu.selected as f32 * 36. * scale;
                if top < menu.scroll.value {
                    menu.scroll.set(top);
                } else if top + 36. * scale > menu.scroll.value + clip_h {
                    menu.scroll.set(top + 36. * scale - clip_h);
                }
                interact.dirty = true;
            }
            return ModalAction::None;
        }
        Event::Key { key: "Enter" | "ArrowRight", .. } => menu.options.get(menu.selected).map(|(_, c)| c.clone()),
        Event::Down { point, .. } if !contains_any(point) => return ModalAction::Close,
        _ => {
            let (clip, hits) = menu_item_hits(menu, rect, bounds, scale, 0);
            menu.scroll.clamp_max((menu.options.len() as f32 * 36. * scale - clip.height).max(0.));
            let scroll_key = key_pair(&"menu-scroll", &0u8);
            if menu.scroll.bar_event(clip, scale, scroll_key, event, interact) {
                return ModalAction::None;
            }
            let (mut handled, clicked_idx, _) = route_buttons(&hits, event, scale, interact);
            let mut chosen = clicked_idx.map(|i| menu.options[i].1.clone());
            if handled && let Event::Hover(Some(point)) = *event {
                if let Some(hit) = hits.iter().rev().find(|h| h.contains(point)) {
                    menu.selected = hit.action;
                    if menu.parent.is_none() && matches!(menu.options[hit.action].1, MenuChoice::MoveMenu(_)) {
                        chosen = Some(menu.options[hit.action].1.clone());
                    }
                }
            }
            if !handled
                && let (Some(parent), Some(pr)) = (&mut menu.parent, parent_rect)
            {
                let (_, phits) = menu_item_hits(parent, pr, bounds, scale, 1);
                let (phandled, pclicked, _) = route_buttons(&phits, event, scale, interact);
                if phandled {
                    handled = true;
                    chosen = pclicked.map(|i| parent.options[i].1.clone());
                }
            }
            menu.scroll.event(clip, scale, scroll_key, event, handled, interact);
            chosen
        }
    };
    let Some(choice) = choice else { return ModalAction::None; };
    match execute_menu_choice(menu, choice, model, renderer, platform) {
        Ok(action) => action,
        Err(error) => {
            model.report_error(error);
            interact.dirty = true;
            ModalAction::Close
        }
    }
}

fn execute_menu_choice(
    menu: &mut Menu,
    choice: MenuChoice,
    model: &mut Controller,
    renderer: &mut Renderer,
    platform: &mut Vec<PlatformAction>,
) -> Result<ModalAction> {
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
        MenuChoice::EditQueue(id, revision, text) => menu
            .session
            .clone()
            .map(|session| ModalSpec::Operation(Operation::Queue { session, id, revision, text })),
        MenuChoice::MoveMenu(session) => {
            let parent = Box::new(Menu::new(
                menu.at,
                menu.section.clone(),
                menu.chat.clone(),
                menu.options.clone(),
                model,
            ));
            let sub = Menu::move_submenu(parent, session, model);
            return Ok(ModalAction::Open(ModalSpec::Menu(sub)));
        }
        MenuChoice::ContextBack => {
            if let Some(parent) = menu.parent.take() {
                return Ok(ModalAction::Open(ModalSpec::Menu(*parent)));
            }
            return Ok(ModalAction::Close);
        }
        MenuChoice::Noop => return Ok(ModalAction::None),
        MenuChoice::MoveChat(session_id, project_id) => {
            if model.is_draft(&session_id) {
                model.move_draft(&session_id, project_id)?;
            } else {
                model.request(ClientCommand::MoveSession { session_id, project_id })?;
            }
            None
        }
        MenuChoice::Clone(session_id) => {
            model.request(ClientCommand::CloneSession { session_id })?;
            None
        }
        MenuChoice::Sleep(session_id) => {
            model.request(ClientCommand::CloseSession { session_id })?;
            None
        }
        MenuChoice::CopyRecoveredDraft(id) => {
            model.copy_missing_draft(&id)?;
            None
        }
        MenuChoice::Copy(text) => {
            model.cancel_copy();
            platform.push(PlatformAction::Copy(text));
            None
        }
        MenuChoice::CopyDetails(session, ids) => {
            model.copy_details(&session, ids)?;
            None
        }
        MenuChoice::CopySelection => {
            model.cancel_copy();
            if let Some(text) = renderer.selected_text() {
                platform.push(PlatformAction::Copy(text));
            }
            None
        }
        MenuChoice::Fork(entry_id) => {
            if let Some(session_id) = &menu.session {
                model.request(ClientCommand::ForkSession { session_id: session_id.clone(), entry_id })?;
            }
            None
        }
        MenuChoice::Queue(operation) => {
            if let Some(session_id) = &menu.session {
                let generation = model
                    .chats
                    .get(session_id)
                    .ok_or_else(|| anyhow::anyhow!("Chat no longer available"))?
                    .feed
                    .generation
                    .clone();
                model.control(ClientCommand::QueueControl { session_id: session_id.clone(), generation, operation })?;
            }
            None
        }
        MenuChoice::Restore(id) => {
            model.restore_pending(&id)?;
            None
        }
        MenuChoice::RetryPending(id) => {
            model.retry_pending(&id)?;
            None
        }
        MenuChoice::Dismiss(id) => {
            model.dismiss_pending(&id)?;
            None
        }
    };
    Ok(match next {
        Some(spec) => ModalAction::Open(spec),
        None => ModalAction::Close,
    })
}
