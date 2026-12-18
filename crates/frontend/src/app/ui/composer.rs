use super::kit::{
    ButtonHit, ButtonStyle, Field, key_pair, paint_button, paint_editor, paint_field_box,
    route_buttons, route_editor, update_editor,
};
use super::{Event, ModalSpec, SettingsTab};
use crate::{
    app::{App, context_usage_display, PlatformAction},
    editor::Editor,
    icons::Icon,
    render::{Layer, Renderer, color, intersect},
    tooltip::Content,
};
use sanscale::Rect;
use tau_net::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Choice {
    Attach,
    Usage,
    Send,
    Tail,
    CancelQueue(String),
    RemoveFile(String),
    Suggest(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ModelChoice {
    Select(String, String),
    CompleteCwd(String),
    Configure,
}

pub(in crate::app) struct Composer {
    pub editor: Editor,
    pub draft_title: Editor,
    pub draft_cwd: Editor,
    cwd_dir: Option<Option<String>>,
    cwd_entries: Vec<tau_net::files::FileEntry>,
    cwd_selected: usize,
    cwd_generation: Option<u64>,
    binding: Option<(String, Option<String>, Option<String>)>,
    pub usage_rect: Rect,
    pub usage: Content,
}
impl Composer {
    pub fn new() -> Self {
        Self {
            editor: Editor::composer(String::new()),
            draft_title: Editor::line(String::new()),
            draft_cwd: Editor::line(String::new()),
            cwd_dir: None,
            cwd_entries: vec![],
            cwd_selected: 0,
            cwd_generation: None,
            binding: None,
            usage_rect: Rect::new(0., 0., 0., 0.),
            usage: Content::default(),
        }
    }
    pub fn hide(&mut self) {
        self.editor.hide();
        self.draft_title.hide();
        self.draft_cwd.hide();
        self.usage_rect = Rect::new(0., 0., 0., 0.);
    }
    pub fn bound(&self, model: &crate::controller::Controller) -> bool {
        self.binding.as_ref().is_some_and(|(identity, lineage, session)| {
            identity == &model.identity
                && lineage == &model.account.source_lineage
                && session == &model.account.selected
        })
    }
    pub fn bind(&mut self, model: &crate::controller::Controller, ui: &mut super::Ui) {
        let binding = (model.identity.clone(), model.account.source_lineage.clone(), model.account.selected.clone());
        let value = model.selected().map(|c| c.local.draft.clone()).unwrap_or_default();
        let summary = model
            .account
            .selected
            .as_deref()
            .and_then(|id| model.account.sessions.iter().find(|s| s.id == id));
        let title_value = summary
            .map(|s| if s.title == "New chat" { String::new() } else { s.title.clone() })
            .unwrap_or_default();
        let cwd_value = summary
            .and_then(|s| s.cwd.clone())
            .or_else(|| model.account.default_cwd.clone())
            .unwrap_or_default();
        if self.binding.as_ref() != Some(&binding) {
            let focused = ui.interact.focus == Some(Field::Composer);
            self.editor = Editor::composer(value);
            self.draft_title = Editor::line(title_value);
            self.draft_cwd = Editor::line(cwd_value);
            self.cwd_dir = None;
            self.cwd_entries.clear();
            self.cwd_selected = 0;
            self.cwd_generation = None;
            self.binding = Some(binding);
            if focused {
                ui.interact.focus = Some(Field::Composer);
            }
            ui.dirty = true;
        } else {
            if self.editor.value != value {
                self.replace(value, ui);
            }
            if ui.interact.focus != Some(Field::DraftCwd)
                && self.draft_cwd.value.is_empty()
                && !cwd_value.is_empty()
                && model.account.selected.as_deref().is_some_and(|id| model.quick_start(id))
            {
                self.draft_cwd = Editor::line(cwd_value);
                ui.dirty = true;
            }
        }
    }
    pub fn replace(&mut self, value: String, ui: &mut super::Ui) {
        let old = self.editor.native_id();
        self.editor = Editor::composer(value);
        if let Some(native) = &mut ui.native
            && native.token == old
            && native.field == Field::Composer
        {
            native.token = self.editor.native_id();
        }
        ui.dirty = true;
    }
    pub fn geometry(&mut self, model: &crate::controller::Controller, renderer: &mut Renderer, mobile: bool, scale: f32, b: Rect, session: &str) -> (f32, f32, f32, f32, f32) {
        let s = scale;
        let chat = &model.chats[session];
        let files = &chat.local.files;
        let desktop_map = b.width / s >= 760. && !chat.feed.order.is_empty();
        let avail_w = if desktop_map {
            (b.width - super::transcript::minimap_strip_width(b.width, s)).max(160. * s)
        } else {
            b.width
        };
        let pad = if b.width / s < 760. { 12. * s } else { 24. * s };
        let width = (avail_w - pad * 2.).min(960. * s).max(160. * s);
        let x = b.x + (avail_w - width) * 0.5;
        let editor_h = self.editor.height(renderer, width - 132. * s, 16. * s);
        let queue = &model.chats[session].feed.queue;
        let controls = queue.control.as_ref().is_some_and(|c| matches!(c.status.as_str(), "waiting" | "applying"));
        let chrome = (44. + if files.is_empty() { 0. } else { 40. } + if controls { 40. } else { 0. }) * s;
        let editor_h = if mobile { editor_h.min((b.height - 80. * s - chrome).max(16. * s)) } else { editor_h };
        let composer_h = editor_h + chrome;
        let bottom = b.y + b.height;
        let composer_top = (bottom - composer_h).max(b.y + 80. * s);
        (x, width, editor_h, composer_h, composer_top)
    }
}

struct ComposerLayout {
    x: f32,
    width: f32,
    composer_h: f32,
    composer_top: f32,
    field_box: Rect,
    editor_rect: Rect,
    usage_rect: Rect,
    buttons: Vec<(ButtonHit<Choice>, String, Option<(Icon, f32)>, ButtonStyle)>,
}

fn layout_composer(app: &mut App, bounds: Rect, session: &str) -> ComposerLayout {
    let s = app.ui.scale;
    let (x, width, editor_h, composer_h, composer_top) = app.composer.geometry(
        &app.controller,
        &mut app.services.renderer,
        app.ui.mobile,
        s,
        bounds,
        session,
    );
    let field_box = Rect::new(x, composer_top + 32. * s, width, editor_h);
    let editor_rect = Rect::new(field_box.x + 40. * s, field_box.y, field_box.width - 132. * s, field_box.height);
    let iy = field_box.y + (field_box.height - 40. * s) / 2.;
    let usage_rect = Rect::new(field_box.x + field_box.width - 84. * s, iy, 40. * s, 40. * s);

    let in_code = app.code.view.is_some();
    let code_ready = app.code.view.as_ref().is_some_and(|v| v.selection.is_some() && v.error.is_none());
    let away_from_tail = app.transcript.scroll.value + 24. * s < app.transcript.scroll.max;
    let files = &app.controller.chats[session].local.files;
    let queue_ctrl = app.controller.chats[session]
        .feed
        .queue
        .control
        .as_ref()
        .filter(|c| matches!(c.status.as_str(), "waiting" | "applying"));
    let summary = app.controller.account.sessions.iter().find(|s| s.id == session);
    let ratio = context_usage_display(summary.and_then(|s| s.context_usage)).0;
    let can_send = (!app.composer.editor.value.trim().is_empty() || !files.is_empty()) && (!in_code || code_ready);

    let mut buttons = vec![];
    let mut push = |choice: Choice, label: String, icon: Option<(Icon, f32)>, rect: Rect, style: ButtonStyle, enabled: bool| {
        let key = key_pair(&"cmp", &choice);
        buttons.push((ButtonHit::pill(choice, key, rect, bounds, enabled), label, icon, style));
    };

    push(Choice::Attach, String::new(), Some((Icon::Attach, 22.)), Rect::new(field_box.x + 4. * s, iy, 36. * s, 40. * s), ButtonStyle::Quiet, true);
    push(Choice::Usage, String::new(), Some((Icon::Context(ratio), 20.)), usage_rect, ButtonStyle::Quiet, true);
    push(Choice::Send, String::new(), Some((Icon::Send, 20.)), Rect::new(field_box.x + field_box.width - 44. * s, iy, 40. * s, 40. * s), ButtonStyle::Primary, can_send);
    if !in_code && away_from_tail {
        let tail_right = (x + width).min(bounds.x + bounds.width - super::transcript::minimap_strip_width(bounds.width, s) - 8. * s);
        push(Choice::Tail, String::new(), Some((Icon::ChevronDown, 20.)), Rect::new(tail_right - 40. * s, composer_top - 48. * s, 40. * s, 40. * s), ButtonStyle::Primary, true);
    }
    let controls_y = field_box.y + field_box.height + 4. * s;
    if let Some(ctrl) = queue_ctrl {
        let label = if ctrl.action == "prefix" { "Cancel run limit" } else { "Cancel pause" };
        push(Choice::CancelQueue(ctrl.command_id.clone()), label.into(), None, Rect::new(x, controls_y, 140. * s, 30. * s), ButtonStyle::Tonal, true);
    }
    let mut fx = x;
    let row_y = controls_y + if queue_ctrl.is_some() { 40. * s } else { 0. };
    for file in files {
        let label = format!("{} ×", file.name);
        let fw = ((label.chars().count() as f32 * 7. + 20.) * s).min(width);
        if fx + fw > x + width {
            break;
        }
        push(Choice::RemoveFile(file.id.clone()), label, None, Rect::new(fx, row_y, fw, 30. * s), ButtonStyle::Tonal, true);
        fx += fw + 6. * s;
    }
    if app.composer.editor.value.starts_with('/')
        && !app.composer.editor.value.contains('\n')
        && app.ui.interact.focus == Some(Field::Composer)
    {
        for (i, text) in slash_suggestions(&app.composer.editor.value[1..], &app.controller.model_catalog).into_iter().take(5).enumerate() {
            let label = text.trim().to_owned();
            push(Choice::Suggest(text), label, None, Rect::new(x, composer_top - (i + 1) as f32 * 36. * s, width, 34. * s), ButtonStyle::Tonal, true);
        }
    }
    ComposerLayout { x, width, composer_h, composer_top, field_box, editor_rect, usage_rect, buttons }
}

impl App {
    pub(in crate::app) fn composer_edited(&mut self) {
        if self.composer.bound(&self.controller) {
            let result = self.controller.draft(self.composer.editor.value.clone());
            self.report(result);
        }
    }
    pub(in crate::app) fn draft_title_edited(&mut self) {
        if let Some(session) = self.controller.account.selected.clone()
            && self.controller.quick_start(&session)
        {
            let result = self.controller.set_draft_title(&session, &self.composer.draft_title.value);
            self.report(result);
        }
    }
    pub(in crate::app) fn draft_cwd_edited(&mut self) {
        if let Some(session) = self.controller.account.selected.clone()
            && self.controller.quick_start(&session)
        {
            self.composer.cwd_selected = 0;
            let result = self.controller.set_draft_cwd(&session, &self.composer.draft_cwd.value);
            self.report(result);
            self.request_cwd_completions(&session);
        }
    }
    fn request_cwd_completions(&mut self, session: &str) {
        if self.code.view.is_some() || self.controller.epoch.is_none() {
            return;
        }
        let (dir_req, _) = split_cwd_input(&self.composer.draft_cwd.value);
        if self.composer.cwd_dir.as_ref() == Some(&dir_req) {
            return;
        }
        let req = tau_net::files::FileRequest {
            session_id: session.into(),
            path: dir_req.clone(),
            operation: tau_net::files::FileOperation::List { after: None },
        };
        if let Ok(generation) = self.controller.view_files(Some(req)) {
            self.composer.cwd_dir = Some(dir_req);
            self.composer.cwd_generation = Some(generation);
        }
    }
    pub(super) fn update_composer(&mut self, dt: f32) {
        let quick = self.code.view.is_none()
            && self.controller.account.selected.as_deref().is_some_and(|s| self.controller.quick_start(s));
        if quick
            && let Some(generation) = self.composer.cwd_generation
            && let Some(update) = self.controller.file_update.clone()
            && update.generation == generation
        {
            match &update.response {
                Ok(tau_net::files::FileReply::Directory { entries, .. }) => {
                    self.composer.cwd_entries = entries.iter().filter(|e| e.directory).cloned().collect();
                    let count = cwd_suggestions(&self.composer.draft_cwd.value, &self.composer.cwd_entries).len();
                    if count == 0 {
                        self.composer.cwd_selected = 0;
                    } else {
                        self.composer.cwd_selected = self.composer.cwd_selected.min(count - 1);
                    }
                    self.ui.dirty = true;
                }
                Err(_) => {
                    if !self.composer.cwd_entries.is_empty() {
                        self.composer.cwd_entries.clear();
                        self.composer.cwd_selected = 0;
                        self.ui.dirty = true;
                    }
                }
                _ => {}
            }
            self.composer.cwd_generation = None;
        }
        if quick && self.ui.interact.focus == Some(Field::DraftCwd)
            && let Some(session) = self.controller.account.selected.clone()
        {
            self.request_cwd_completions(&session);
        }
        let Self { controller, ui, services, composer, .. } = self;
        update_editor(&mut composer.editor, Field::Composer, true, dt, controller, ui, services);
        if quick {
            update_editor(&mut composer.draft_title, Field::DraftTitle, true, dt, controller, ui, services);
            update_editor(&mut composer.draft_cwd, Field::DraftCwd, true, dt, controller, ui, services);
        }
    }
    pub(super) fn paint_composer(&mut self, layer: &mut Layer, bounds: Rect) {
        let Some(session) = self.controller.account.selected.clone().filter(|id| self.controller.chats.contains_key(id)) else {
            return;
        };
        let layout = layout_composer(self, bounds, &session);
        let s = self.ui.scale;
        layer.above();
        layer.rect(Rect::new(bounds.x, layout.composer_top, bounds.width, layout.composer_h), color(0x0e141b));
        let summary = self.controller.account.sessions.iter().find(|s| s.id == session).cloned();
        if summary.as_ref().is_some_and(|s| s.model.is_some()) {
            paint_model_status(&mut self.services.renderer, layer, summary.as_ref(), Rect::new(layout.x, layout.composer_top + 10. * s, layout.width.max(1.), 20. * s), s);
        }
        layer.rect(Rect::new(bounds.x, layout.composer_top, bounds.width, s), color(0x2a3541));
        let focused = self.ui.interact.focus == Some(Field::Composer);
        paint_field_box(layer, layout.field_box, focused, s);
        paint_editor(
            layer, &mut self.services.renderer, &mut self.composer.editor,
            layout.editor_rect, bounds, 16. * s, focused, "Message Tau", false, self.ui.mobile,
        );

        let connected = self.controller.epoch.is_some();
        let usage = summary.as_ref().and_then(|s| s.context_usage);
        let (_, mut usage_text) = context_usage_display(usage);
        if usage.is_some()
            && (!connected
                || !self.controller.chats[&session].feed.synchronized
                || summary.as_ref().is_none_or(|s| !matches!(s.status, SessionStatus::Idle | SessionStatus::Running)))
        {
            usage_text.line().dim("Last known value");
        }
        match summary.as_ref().and_then(|s| s.model.as_ref()).map(|m| m.provider.as_str()) {
            Some(provider) => match self.controller.usage_for_provider(provider) {
                Some(view) => {
                    usage_text.line().line();
                    usage_text.append(view.content(connected));
                }
                None => {
                    usage_text.line().line().dim("Account quota unavailable for this provider");
                }
            },
            None => {
                usage_text.line().line().dim("Account quota unavailable (model unknown)");
            }
        }
        self.composer.usage_rect = layout.usage_rect;
        self.composer.usage = usage_text;

        for (hit, label, icon, style) in &layout.buttons {
            paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, hit, label, *icon, *style, s);
        }
    }
    pub(super) fn route_composer(&mut self, bounds: Rect, event: &Event<'_>) -> bool {
        let Some(session) = self.controller.account.selected.clone().filter(|id| self.controller.chats.contains_key(id)) else {
            return false;
        };
        if !self.composer.bound(&self.controller) {
            return false;
        }
        if matches!(event, Event::Key { key: "Enter", ctrl: false, shift: false })
            && !self.ui.mobile
            && self.ui.interact.focus == Some(Field::Composer)
            && !self.composer.editor.composing()
        {
            let result = self.send_prompt();
            self.report(result);
            return true;
        }
        let layout = layout_composer(self, bounds, &session);
        let global = matches!(event, Event::Key { key: "Escape", .. } | Event::Key { key: "Space" | " ", ctrl: true, .. })
            && !self.composer.editor.composing();
        if !global {
            let Self { controller, ui, services, composer, .. } = self;
            let (handled, edited) = route_editor(&mut composer.editor, Field::Composer, layout.editor_rect, bounds, true, event, controller, ui, services);
            if edited { self.composer_edited(); }
            if handled { return true; }
        }
        let hits: Vec<_> = layout.buttons.into_iter().map(|(h, ..)| h).collect();
        let (handled, clicked, _) = route_buttons(&hits, event, self.ui.scale, &mut self.ui.interact);
        if let Some(choice) = clicked {
            let result = match choice {
                Choice::Attach => {
                    self.services.platform.push(PlatformAction::PickFile {
                        identity: self.controller.identity.clone(),
                        session,
                    });
                    Ok(())
                }
                Choice::Usage => {
                    self.tooltips.info.dismiss();
                    self.tooltips.usage.pinned = !self.tooltips.usage.pinned;
                    self.tooltips.usage.suppressed = !self.tooltips.usage.pinned;
                    self.ui.dirty = true;
                    Ok(())
                }
                Choice::Send => self.send_prompt(),
                Choice::Tail => {
                    self.tail_transcript();
                    Ok(())
                }
                Choice::CancelQueue(control_id) => {
                    let generation = self.controller.chats[&session].feed.generation.clone();
                    self.controller.control(ClientCommand::QueueControl {
                        session_id: session,
                        generation,
                        operation: QueueOperation::Cancel { control_id },
                    })
                }
                Choice::RemoveFile(id) => self.controller.remove_file(&id),
                Choice::Suggest(text) => {
                    self.composer.replace(text, &mut self.ui);
                    self.ui.interact.focus = Some(Field::Composer);
                    self.composer_edited();
                    Ok(())
                }
            };
            self.report(result);
        }
        handled
    }
}

fn paint_model_status(renderer: &mut Renderer, layer: &mut Layer, summary: Option<&SessionSummary>, rect: Rect, scale: f32) {
    let model = summary
        .and_then(|s| s.model.as_ref())
        .map(|m| format!("{}/{}", m.provider, m.model_id))
        .unwrap_or_else(|| "Model: unknown".into());
    let thinking = summary
        .and_then(|s| s.thinking_level.as_deref())
        .filter(|level| !level.is_empty())
        .map(|level| format!("Thinking: {level}"))
        .unwrap_or_default();
    let size = 12. * scale;
    let gap = if thinking.is_empty() { 0. } else { 12. * scale };
    let thinking_width = renderer.label_width(&thinking, size, false).ceil();
    let model_width = renderer.label_width(&model, size, false).ceil().min((rect.width - thinking_width - gap).max(0.));
    renderer.ellipsized_label(layer, &model, Rect::new(rect.x, rect.y, model_width, rect.height), size, color(0x82909f), false, false, rect);
    renderer.label(layer, &thinking, Rect::new(rect.x + model_width + gap, rect.y, thinking_width, rect.height), size, color(0xb7c2ce), false);
}

// ---------------------------------------------------------------------------
// Quick start: title, working directory (with autocomplete), and model picker
// ---------------------------------------------------------------------------

fn split_cwd_input(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim_start();
    if trimmed.is_empty() {
        return (None, String::new());
    }
    if let Some((dir, leaf)) = trimmed.rsplit_once('/') {
        let req = if dir.is_empty() { Some("/".to_owned()) } else { Some(dir.to_owned()) };
        (req, leaf.to_owned())
    } else {
        (None, trimmed.to_owned())
    }
}

fn cwd_suggestions(raw: &str, entries: &[tau_net::files::FileEntry]) -> Vec<(String, String)> {
    let (_, leaf) = split_cwd_input(raw);
    let needle = leaf.to_lowercase();
    let show_hidden = leaf.starts_with('.');
    let mut prefix = Vec::new();
    let mut contains = Vec::new();
    for entry in entries {
        if !entry.directory || (!show_hidden && entry.name.starts_with('.')) {
            continue;
        }
        let lower = entry.name.to_lowercase();
        let completed = format!("{}/", entry.path.trim_end_matches('/'));
        if needle.is_empty() || lower.starts_with(&needle) {
            prefix.push((lower, entry.path.clone(), completed));
        } else if lower.contains(&needle) {
            contains.push((lower, entry.path.clone(), completed));
        }
    }
    prefix.sort_by(|a, b| a.0.cmp(&b.0));
    contains.sort_by(|a, b| a.0.cmp(&b.0));
    prefix
        .into_iter()
        .chain(contains)
        .take(6)
        .map(|(_, _, completed)| (completed.clone(), completed))
        .collect()
}

struct DraftSetupLayout {
    title_label: Rect,
    title_box: Rect,
    cwd_label: Rect,
    cwd_box: Rect,
    suggestions_box: Option<Rect>,
    suggestion_rects: Vec<Rect>,
    model_top: f32,
}

fn draft_setup_layout(
    composer: &Composer,
    cwd_focused: bool,
    bounds: Rect,
    scale: f32,
) -> (DraftSetupLayout, Vec<(String, String)>) {
    let s = scale;
    let mut y = bounds.y;
    let title_label = Rect::new(bounds.x, y, bounds.width, 18. * s);
    let title_box = Rect::new(bounds.x, y + 22. * s, bounds.width, 40. * s);
    y += 74. * s;
    let cwd_label = Rect::new(bounds.x, y, bounds.width, 18. * s);
    let cwd_box = Rect::new(bounds.x, y + 22. * s, bounds.width, 40. * s);
    y += 66. * s;
    let suggestions = if cwd_focused {
        cwd_suggestions(&composer.draft_cwd.value, &composer.cwd_entries)
    } else {
        vec![]
    };
    let mut suggestion_rects = Vec::with_capacity(suggestions.len());
    let suggestions_box = if !suggestions.is_empty() {
        let box_top = y;
        let pad = 4. * s;
        let row_h = 30. * s;
        let gap = 2. * s;
        let box_h = pad * 2. + suggestions.len() as f32 * row_h + (suggestions.len().saturating_sub(1)) as f32 * gap;
        for i in 0..suggestions.len() {
            suggestion_rects.push(Rect::new(
                bounds.x + pad,
                box_top + pad + i as f32 * (row_h + gap),
                (bounds.width - pad * 2.).max(1.),
                row_h,
            ));
        }
        y += box_h + 6. * s;
        Some(Rect::new(bounds.x, box_top, bounds.width, box_h))
    } else {
        None
    };
    let model_top = y + 12. * s;
    (
        DraftSetupLayout { title_label, title_box, cwd_label, cwd_box, suggestions_box, suggestion_rects, model_top },
        suggestions,
    )
}

pub(super) fn quick_models_height(
    model: &crate::controller::Controller,
    composer: &Composer,
    cwd_focused: bool,
    scale: f32,
    width: f32,
) -> f32 {
    let columns = if width / scale >= 520. { 2 } else { 1 };
    let (setup, _) = draft_setup_layout(composer, cwd_focused, Rect::new(0., 0., width, 0.), scale);
    setup.model_top + (38. + model.model_preferences.slugs.len().div_ceil(columns) as f32 * 84. + 48.) * scale
}

fn quick_model_hits(
    model: &crate::controller::Controller,
    session: &str,
    bounds: Rect,
    model_top: f32,
    clip: Rect,
    scale: f32,
) -> Vec<(ButtonHit<ModelChoice>, String, bool, bool)> {
    let s = scale;
    let ready = model.quick_start(session);
    let columns = if bounds.width / s >= 520. { 2 } else { 1 };
    let w = (bounds.width - (columns - 1) as f32 * 8. * s) / columns as f32;
    let current = model
        .account
        .sessions
        .iter()
        .find(|s| s.id == session)
        .and_then(|s| s.model.as_ref())
        .map(|m| format!("{}/{}", m.provider, m.model_id));
    let mut items = vec![];
    for (i, selector) in model.model_preferences.slugs.iter().enumerate() {
        let r = Rect::new(
            bounds.x + (i % columns) as f32 * (w + 8. * s),
            model_top + (38. + (i / columns) as f32 * 84.) * s,
            w,
            76. * s,
        );
        let valid = selector.parse::<tau_net::SessionModel>().is_ok();
        let selected = current.as_deref() == Some(selector.as_str());
        let enabled = ready && valid;
        let choice = ModelChoice::Select(session.into(), selector.clone());
        let key = key_pair(&"qm", &choice);
        items.push((ButtonHit::rounded(choice, key, r, clip, 12. * s, enabled), selector.clone(), valid, selected));
    }
    let cfg_r = Rect::new(bounds.x, bounds.y + bounds.height - 40. * s, bounds.width, 32. * s);
    items.push((
        ButtonHit::pill(ModelChoice::Configure, key_pair(&"qm", &ModelChoice::Configure), cfg_r, clip, true),
        "Configure quick models…".into(),
        true,
        false,
    ));
    items
}

impl App {
    pub(super) fn paint_quick_models(&mut self, layer: &mut Layer, bounds: Rect, clip: Rect) {
        let Some(session) = self.controller.account.selected.clone() else { return; };
        let s = self.ui.scale;
        let title_focused = self.ui.interact.focus == Some(Field::DraftTitle);
        let cwd_focused = self.ui.interact.focus == Some(Field::DraftCwd);
        let (setup, suggestions) = draft_setup_layout(&self.composer, cwd_focused, bounds, s);

        self.services.renderer.clipped_label(layer, "Title", setup.title_label, 12. * s, color(0xb7c2ce), true, clip);
        paint_editor(layer, &mut self.services.renderer, &mut self.composer.draft_title, setup.title_box, clip, 15. * s, title_focused, "Chat title (auto if blank)", true, self.ui.mobile);

        self.services.renderer.clipped_label(layer, "Working directory", setup.cwd_label, 12. * s, color(0xb7c2ce), true, clip);
        if cwd_focused && !suggestions.is_empty() && !self.ui.mobile {
            let hint = "Tab to complete";
            let hw = self.services.renderer.label_width(hint, 11. * s, false);
            self.services.renderer.clipped_label(
                layer, hint,
                Rect::new((setup.cwd_label.x + setup.cwd_label.width - hw).max(setup.cwd_label.x), setup.cwd_label.y + s, hw, 16. * s),
                11. * s, color(0x82909f), false, clip,
            );
        }
        let cwd_placeholder = self.controller.account.default_cwd.as_deref().unwrap_or("/path/to/directory");
        paint_editor(layer, &mut self.services.renderer, &mut self.composer.draft_cwd, setup.cwd_box, clip, 14. * s, cwd_focused, cwd_placeholder, true, self.ui.mobile);

        if let Some(box_rect) = setup.suggestions_box {
            layer.clipped_rounded_rect(box_rect, 8. * s, color(0x111922), clip);
            for (i, ((label, completed), rect)) in suggestions.iter().zip(&setup.suggestion_rects).enumerate() {
                let selected = i == self.composer.cwd_selected;
                let choice = ModelChoice::CompleteCwd(completed.clone());
                let key = key_pair(&"qm-cwd", &choice);
                if selected {
                    layer.clipped_rounded_rect(*rect, 6. * s, color(0x223042), clip);
                }
                self.ui.interact.highlight(layer, key, *rect, [6. * s; 4], clip, true, false);
                self.services.renderer.clipped_label(
                    layer,
                    label,
                    Rect::new(rect.x + 10. * s, rect.y + 6. * s, (rect.width - 20. * s).max(1.), 18. * s),
                    13. * s,
                    color(if selected { 0x67d4ff } else { 0xe5eaf0 }),
                    false,
                    intersect(*rect, clip),
                );
            }
        }

        self.services.renderer.clipped_label(
            layer,
            "Choose a model",
            Rect::new(bounds.x, setup.model_top, bounds.width, 28. * s),
            20. * s,
            color(0xe5eaf0),
            true,
            clip,
        );
        let items = quick_model_hits(&self.controller, &session, bounds, setup.model_top, clip, s);
        for (hit, label, valid, selected) in items {
            if matches!(hit.action, ModelChoice::Configure) {
                layer.clipped_rounded_rect(hit.rect, 16. * s, color(0x18212b), clip);
                self.ui.interact.highlight(layer, hit.key, hit.rect, hit.corners, clip, true, false);
                self.services.renderer.clipped_label(
                    layer,
                    &label,
                    Rect::new(hit.rect.x + 12. * s, hit.rect.y + 7. * s, hit.rect.width - 24. * s, 20. * s),
                    12. * s,
                    color(0x67d4ff),
                    false,
                    intersect(hit.rect, clip),
                );
            } else {
                layer.clipped_rounded_rect(hit.rect, 12. * s, color(if selected { 0x303a66 } else { 0x18212b }), clip);
                self.ui.interact.highlight(layer, hit.key, hit.rect, hit.corners, clip, hit.enabled, false);
                self.services.renderer.clipped_label(
                    layer,
                    &label,
                    Rect::new(hit.rect.x + 12. * s, hit.rect.y + 10. * s, hit.rect.width - 24. * s, 32. * s),
                    12. * s,
                    color(if hit.enabled || selected { 0xe5eaf0 } else { 0x82909f }),
                    false,
                    intersect(hit.rect, clip),
                );
                let status = if !valid { "Invalid provider/model ID" } else if selected { "Selected" } else { "Select" };
                self.services.renderer.clipped_label(
                    layer,
                    status,
                    Rect::new(hit.rect.x + 12. * s, hit.rect.y + 54. * s, hit.rect.width - 24. * s, 16. * s),
                    11. * s,
                    color(if selected { 0x67d4ff } else { 0xb7c2ce }),
                    false,
                    intersect(hit.rect, clip),
                );
            }
        }
    }
    pub(super) fn route_quick_models(&mut self, bounds: Rect, clip: Rect, event: &Event<'_>) -> bool {
        let Some(session) = self.controller.account.selected.clone() else { return false; };
        let s = self.ui.scale;
        let cwd_focused = self.ui.interact.focus == Some(Field::DraftCwd);
        let (setup, suggestions) = draft_setup_layout(&self.composer, cwd_focused, bounds, s);

        if !self.composing() && let Event::Key { key, ctrl: false, shift } = *event {
            if self.ui.interact.focus == Some(Field::DraftTitle) {
                if matches!(key, "Tab" | "Enter") {
                    self.ui.interact.focus = Some(Field::DraftCwd);
                    self.request_cwd_completions(&session);
                    self.ui.dirty = true;
                    return true;
                }
                if key == "Escape" {
                    self.ui.interact.focus = Some(Field::Composer);
                    self.ui.dirty = true;
                    return true;
                }
            } else if cwd_focused {
                match key {
                    "ArrowDown" if !suggestions.is_empty() => {
                        self.composer.cwd_selected = (self.composer.cwd_selected + 1) % suggestions.len();
                        self.ui.dirty = true;
                        return true;
                    }
                    "ArrowUp" if !suggestions.is_empty() => {
                        self.composer.cwd_selected = (self.composer.cwd_selected + suggestions.len() - 1) % suggestions.len();
                        self.ui.dirty = true;
                        return true;
                    }
                    "Tab" if shift => {
                        self.ui.interact.focus = Some(Field::DraftTitle);
                        self.ui.dirty = true;
                        return true;
                    }
                    "Tab" => {
                        if suggestions.is_empty() {
                            self.request_cwd_completions(&session);
                        } else {
                            let mut common = suggestions[0].1.as_str();
                            for (_, next) in &suggestions[1..] {
                                let shared = common
                                    .char_indices()
                                    .zip(next.chars())
                                    .take_while(|((_, a), b)| a == b)
                                    .last()
                                    .map(|((i, a), _)| i + a.len_utf8())
                                    .unwrap_or(0);
                                common = &common[..shared];
                            }
                            let current = self.composer.draft_cwd.value.trim_start();
                            let next = if suggestions.len() > 1
                                && common.len() > current.len()
                                && common.starts_with(current)
                            {
                                common.to_owned()
                            } else {
                                suggestions[self.composer.cwd_selected.min(suggestions.len() - 1)].1.clone()
                            };
                            self.composer.draft_cwd = Editor::line(next);
                            self.draft_cwd_edited();
                        }
                        self.ui.dirty = true;
                        return true;
                    }
                    "Enter" => {
                        let picked = suggestions.get(self.composer.cwd_selected).map(|(_, p)| p.clone());
                        let cur = self.composer.draft_cwd.value.trim();
                        if let Some(path) = picked
                            && !cur.ends_with('/')
                            && cur != path.trim_end_matches('/')
                        {
                            self.composer.draft_cwd = Editor::line(path);
                            self.draft_cwd_edited();
                        } else {
                            self.ui.interact.focus = Some(Field::Composer);
                        }
                        self.ui.dirty = true;
                        return true;
                    }
                    "Escape" => {
                        self.ui.interact.focus = Some(Field::Composer);
                        self.ui.dirty = true;
                        return true;
                    }
                    _ => {}
                }
            }
        }

        let was_title_focused = self.ui.interact.focus == Some(Field::DraftTitle);
        let (title_handled, title_edited) = {
            let Self { controller, ui, services, composer, .. } = self;
            route_editor(&mut composer.draft_title, Field::DraftTitle, setup.title_box, clip, true, event, controller, ui, services)
        };
        if title_edited {
            self.draft_title_edited();
        }
        if (!was_title_focused && self.ui.interact.focus == Some(Field::DraftTitle)) || title_edited {
            let top = setup.title_label.y - clip.y + self.transcript.scroll.value;
            self.transcript.scroll.reveal((top - 12. * s).max(0.), setup.title_box.y + setup.title_box.height - setup.title_label.y + 24. * s, clip.height);
        }
        if title_handled {
            return true;
        }

        let was_cwd_focused = self.ui.interact.focus == Some(Field::DraftCwd);
        let (cwd_handled, cwd_edited) = {
            let Self { controller, ui, services, composer, .. } = self;
            route_editor(&mut composer.draft_cwd, Field::DraftCwd, setup.cwd_box, clip, true, event, controller, ui, services)
        };
        if cwd_edited {
            self.draft_cwd_edited();
        } else if !was_cwd_focused && self.ui.interact.focus == Some(Field::DraftCwd) {
            self.request_cwd_completions(&session);
        }
        if (!was_cwd_focused && self.ui.interact.focus == Some(Field::DraftCwd)) || cwd_edited {
            let top = setup.cwd_label.y - clip.y + self.transcript.scroll.value;
            self.transcript.scroll.reveal((top - 12. * s).max(0.), setup.cwd_box.y + setup.cwd_box.height - setup.cwd_label.y + 24. * s, clip.height);
        }
        if cwd_handled {
            return true;
        }

        let mut hits: Vec<_> = suggestions
            .iter()
            .zip(&setup.suggestion_rects)
            .map(|((_, completed), rect)| {
                let choice = ModelChoice::CompleteCwd(completed.clone());
                let key = key_pair(&"qm-cwd", &choice);
                ButtonHit::rounded(choice, key, *rect, clip, 6. * s, true)
            })
            .collect();
        hits.extend(
            quick_model_hits(&self.controller, &session, bounds, setup.model_top, clip, s)
                .into_iter()
                .map(|(h, ..)| h),
        );
        let (handled, clicked, _) = route_buttons(&hits, event, s, &mut self.ui.interact);
        match clicked {
            Some(ModelChoice::CompleteCwd(completed)) => {
                self.composer.draft_cwd = Editor::line(completed);
                self.ui.interact.focus = Some(Field::DraftCwd);
                self.draft_cwd_edited();
                self.ui.dirty = true;
            }
            Some(ModelChoice::Select(s, slug)) if Some(&s) == self.controller.account.selected.as_ref() => {
                if matches!(self.ui.interact.focus, Some(Field::DraftTitle | Field::DraftCwd)) {
                    self.ui.clear_focus();
                }
                let result = self.controller.choose_model(&s, &slug);
                self.report(result);
            }
            Some(ModelChoice::Configure) => {
                let result = self.open_modal(ModalSpec::Settings(SettingsTab::Models));
                self.report(result);
            }
            _ => {}
        }
        handled
    }
}

fn slash_suggestions(query: &str, catalog: &tau_net::ModelCatalog) -> Vec<String> {
    if let Some((name, arg)) = query.split_once(' ') {
        let values: Box<dyn Iterator<Item = &str> + '_> = match name {
            "model" => Box::new(catalog.models.iter().map(|m| m.value.as_str())),
            "thinking" => Box::new(tau_net::settings::LEVELS.iter().copied()),
            "fast" => Box::new(tau_net::FAST_OPTIONS.iter().copied()),
            _ => return vec![],
        };
        values.filter(|value| value.starts_with(arg)).take(5).map(|value| format!("/{name} {value}")).collect()
    } else {
        tau_net::BUILTIN_COMMANDS.iter().filter(|name| name.starts_with(query)).take(5).map(|name| format!("/{name} ")).collect()
    }
}
#[cfg(test)]
#[path = "../../../tests/unit/app/ui/composer.rs"]
mod tests;
