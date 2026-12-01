//! Unified Settings modal (Connection + Codex Sign-in + Tools, Quick Models, Daemon Settings).
//! One layout function drives both paint and event routing; no retained widgets.
use super::kit::{
    ButtonHit, ButtonStyle, Field, Scroll, UiInteract, key_pair, paint_button, paint_editor,
    route_buttons, route_editor, route_tab, update_editor,
};
use super::{Event, ModalAction};
use crate::{
    app::PlatformAction,
    controller::Controller,
    daemon_settings::{Draft, Kind, SECTIONS, fields},
    editor::Editor,
    render::{Layer, Renderer, color, intersect},
    store::Settings,
};
use anyhow::Result;
use sanscale::Rect;
use std::time::{Duration, Instant};
use tau_net::{CODEX_LOGIN_URL, ClientCommand, CodexLogin, QueueOperation};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SettingsTab {
    Connection,
    Models,
    Daemon,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Action {
    Tab(SettingsTab),
    Close,
    Connect,
    CodexStart,
    CodexOpen,
    CodexCopy,
    CodexCancel,
    CodexRetry,
    CodexResume,
    Outbox,
    Diagnostics,
    ClearCache,
    ModelsSave,
    ModelsPresets,
    CatalogRefresh,
    ToggleSuggestion(String),
    DaemonSection(usize),
    DaemonToggle(usize),
    DaemonReset(usize),
    DaemonSave,
    DaemonReload,
}

pub(in crate::app) struct CodexFlow {
    pub active: bool,
    pub state: Option<CodexLogin>,
    pub request: Option<(String, Instant)>,
    pub login_id: Option<String>,
    pub next_poll: Instant,
    pub session: Option<String>,
}
impl Default for CodexFlow {
    fn default() -> Self {
        Self {
            active: false,
            state: None,
            request: None,
            login_id: None,
            next_poll: Instant::now(),
            session: None,
        }
    }
}

pub(in crate::app) struct SettingsModal {
    pub tab: SettingsTab,
    pub scroll: Scroll,
    pub url: Editor,
    pub connect_attempt: Option<String>,
    pub codex: CodexFlow,
    pub models: Editor,
    pub model_search: Editor,
    pub catalog_provider: Editor,
    pub daemon_draft: Option<Draft>,
    pub daemon_editors: Vec<Editor>,
    pub daemon_waiting: bool,
    pub daemon_saving: Option<String>,
    pub identity: String,
    pub lineage: Option<String>,
}

impl SettingsModal {
    pub fn new(
        tab: SettingsTab,
        start_codex: Option<Option<String>>,
        model: &mut Controller,
        interact: &mut UiInteract,
    ) -> Self {
        if model.notice.as_ref().is_none_or(|n| n.download.is_none()) {
            model.notice = None;
        }
        let provider = model
            .daemon_settings
            .as_ref()
            .map(|s| s.agent.model.provider.clone())
            .or_else(|| {
                model
                    .account
                    .sessions
                    .iter()
                    .find(|s| Some(&s.id) == model.account.selected.as_ref())
                    .and_then(|s| s.model.as_ref().map(|m| m.provider.clone()))
            })
            .unwrap_or_else(|| "openai-codex".into());
        let mut modal = Self {
            tab,
            scroll: Scroll::new(false),
            url: Editor::line(model.settings.server_url.clone()),
            connect_attempt: None,
            codex: CodexFlow::default(),
            models: Editor::new(model.model_preferences.text()),
            model_search: Editor::line(String::new()),
            catalog_provider: Editor::line(provider),
            daemon_draft: None,
            daemon_editors: vec![],
            daemon_waiting: false,
            daemon_saving: None,
            identity: model.identity.clone(),
            lineage: model.account.source_lineage.clone(),
        };
        if tab == SettingsTab::Models {
            model.warm_model_catalog();
            interact.focus = Some(Field::SettingsModels);
        } else if tab == SettingsTab::Daemon {
            modal.reload_daemon(model, interact);
        } else if start_codex.is_none() {
            interact.focus = Some(Field::SettingsUrl);
        } else {
            interact.focus = None;
        }
        if let Some(session) = start_codex {
            modal.start_codex_login(session, model, interact);
        }
        modal
    }

    pub fn codex_active(&self) -> bool {
        self.codex.active
    }

    pub fn start_codex_login(
        &mut self,
        session: Option<String>,
        model: &mut Controller,
        interact: &mut UiInteract,
    ) {
        self.tab = SettingsTab::Connection;
        self.codex.active = true;
        self.codex.session = session;
        self.codex.state = None;
        self.codex.login_id = None;
        model.codex_login_required = None;
        self.send_codex(ClientCommand::StartCodexLogin, model, interact);
    }

    fn send_codex(&mut self, command: ClientCommand, model: &mut Controller, interact: &mut UiInteract) {
        match model.request(command) {
            Ok(id) => self.codex.request = Some((id, Instant::now())),
            Err(error) => {
                self.codex.state = Some(CodexLogin::Failed { message: error.to_string() });
                self.codex.request = None;
            }
        }
        interact.dirty = true;
    }

    fn codex_text(&self, connected: bool) -> String {
        match &self.codex.state {
            None => "Getting your Codex sign-in link…".into(),
            Some(CodexLogin::Pending { user_code, .. }) => format!(
                "1. Open the sign-in page:\n{CODEX_LOGIN_URL}\n\n2. Enter this code:\n{user_code}\n\n{}\n\nThis signs this beta into your Codex account separately. Stable's login is not changed.",
                if connected {
                    "Waiting for browser approval. The code expires within 15 minutes."
                } else {
                    "Disconnected. Approval can finish in your browser; Tau will check when it reconnects."
                }
            ),
            Some(CodexLogin::Complete) => {
                "Signed in to Codex.\n\nStable's login is unchanged. No message or tool operation has been replayed."
                    .into()
            }
            Some(CodexLogin::Failed { message }) => {
                format!("{message}\n\nTry again to get a sign-in code. No terminal command is needed.")
            }
            Some(CodexLogin::Cancelled) => "Sign-in cancelled. Your existing credentials were not replaced.".into(),
        }
    }

    pub fn reload_daemon(&mut self, model: &mut Controller, interact: &mut UiInteract) {
        model.daemon_settings = None;
        self.daemon_draft = None;
        self.daemon_editors.clear();
        self.daemon_saving = None;
        if let Err(error) = model.request(ClientCommand::GetSettings) {
            self.daemon_waiting = false;
            model.notice = Some(error.to_string().into());
        } else {
            self.daemon_waiting = true;
        }
        if matches!(interact.focus, Some(Field::SettingsDaemon(_))) {
            interact.focus = None;
        }
        interact.dirty = true;
    }

    fn load_daemon_section(&mut self) -> Result<()> {
        self.daemon_editors.clear();
        let Some(draft) = &mut self.daemon_draft else {
            return Ok(());
        };
        let defs = fields(draft.section);
        for (i, def) in defs.iter().enumerate() {
            draft.field = i;
            let text = draft.text()?;
            let mut editor = if matches!(
                def.kind,
                Kind::Line | Kind::Number | Kind::Bool | Kind::Model | Kind::OptionalModel | Kind::PromptModel
            ) {
                Editor::line(text)
            } else {
                Editor::new(text)
            };
            editor.follow_caret = false;
            self.daemon_editors.push(editor);
        }
        draft.field = 0;
        Ok(())
    }

    fn apply_daemon_section(&mut self) -> Result<()> {
        let Some(draft) = &mut self.daemon_draft else {
            return Ok(());
        };
        let defs = fields(draft.section);
        // Apply PromptModel before PromptOverride if both exist in this section.
        for (i, def) in defs.iter().enumerate() {
            if def.kind == Kind::PromptModel
                && let Some(editor) = self.daemon_editors.get(i)
            {
                draft.field = i;
                draft.apply(&editor.value)?;
            }
        }
        for (i, def) in defs.iter().enumerate() {
            if def.kind == Kind::PromptModel {
                continue;
            }
            if let Some(editor) = self.daemon_editors.get(i) {
                draft.field = i;
                draft.apply(&editor.value)?;
            }
        }
        Ok(())
    }

    pub fn editor(&mut self, field: Field) -> Option<&mut Editor> {
        match (self.tab, field) {
            (SettingsTab::Connection, Field::SettingsUrl) => Some(&mut self.url),
            (SettingsTab::Models, Field::SettingsModels) => Some(&mut self.models),
            (SettingsTab::Models, Field::SettingsModelSearch) => Some(&mut self.model_search),
            (SettingsTab::Models, Field::SettingsCatalogProvider) => Some(&mut self.catalog_provider),
            (SettingsTab::Daemon, Field::SettingsDaemon(i)) => self.daemon_editors.get_mut(i),
            _ => None,
        }
    }

    pub fn editor_ref(&self, field: Field) -> Option<&Editor> {
        match (self.tab, field) {
            (SettingsTab::Connection, Field::SettingsUrl) => Some(&self.url),
            (SettingsTab::Models, Field::SettingsModels) => Some(&self.models),
            (SettingsTab::Models, Field::SettingsModelSearch) => Some(&self.model_search),
            (SettingsTab::Models, Field::SettingsCatalogProvider) => Some(&self.catalog_provider),
            (SettingsTab::Daemon, Field::SettingsDaemon(i)) => self.daemon_editors.get(i),
            _ => None,
        }
    }

    pub fn for_each_editor(&mut self, mut f: impl FnMut(&mut Editor)) {
        f(&mut self.url);
        f(&mut self.models);
        f(&mut self.model_search);
        f(&mut self.catalog_provider);
        for ed in &mut self.daemon_editors {
            f(ed);
        }
    }

    pub fn composing(&self) -> bool {
        self.url.composing()
            || self.models.composing()
            || self.model_search.composing()
            || self.catalog_provider.composing()
            || self.daemon_editors.iter().any(Editor::composing)
    }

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
        interact.dirty |= self.scroll.update(dt, scale);
        // Track connection attempt completion.
        if let Some(identity) = &self.connect_attempt {
            if identity != &model.identity {
                self.connect_attempt = None;
                self.identity = model.identity.clone();
                self.lineage = model.account.source_lineage.clone();
            } else if model.epoch.is_some() {
                self.connect_attempt = None;
                if self.tab == SettingsTab::Connection && !self.codex.active {
                    return ModalAction::Close;
                }
            } else if model.connection != "Connecting…" {
                self.connect_attempt = None;
            }
            if self.connect_attempt.is_none() {
                interact.dirty = true;
            }
        }
        // Reset source-bound Codex / Daemon state if identity or lineage changed.
        if self.identity != model.identity || self.lineage != model.account.source_lineage {
            self.identity = model.identity.clone();
            self.lineage = model.account.source_lineage.clone();
            self.codex = CodexFlow::default();
            self.daemon_draft = None;
            self.daemon_editors.clear();
            self.daemon_waiting = false;
            self.daemon_saving = None;
            self.models = Editor::new(model.model_preferences.text());
            interact.dirty = true;
        }
        // Poll Codex login state.
        if self.codex.active {
            if let Some((id, _)) = &self.codex.request
                && model.codex_login_result.as_ref().is_some_and(|(got, _)| got == id)
            {
                let (_, result) = model.codex_login_result.take().unwrap();
                self.codex.request = None;
                self.codex.state = Some(match result {
                    Ok(state) => state,
                    Err(message) => CodexLogin::Failed { message },
                });
                if let Some(CodexLogin::Pending { login_id, .. }) = &self.codex.state {
                    self.codex.login_id = Some(login_id.clone());
                }
                self.codex.next_poll = Instant::now() + Duration::from_secs(2);
                interact.dirty = true;
            }
            if self.codex.request.as_ref().is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(35)) {
                self.codex.request = None;
                self.codex.state = Some(CodexLogin::Failed {
                    message: "The sign-in request timed out. Check your connection and try again.".into(),
                });
                interact.dirty = true;
            }
            if model.epoch.is_none() {
                if self.codex.request.take().is_some() && self.codex.state.is_none() {
                    self.codex.state = Some(CodexLogin::Failed {
                        message: "Connect to Tau, then try again.".into(),
                    });
                    interact.dirty = true;
                }
            } else if self.codex.request.is_none()
                && matches!(self.codex.state, Some(CodexLogin::Pending { .. }))
                && Instant::now() >= self.codex.next_poll
            {
                let login_id = self.codex.login_id.clone().unwrap();
                self.send_codex(ClientCommand::GetCodexLogin { login_id }, model, interact);
            }
        }
        // Poll Daemon settings load & save results.
        if self.daemon_waiting
            && let Some(doc) = model.daemon_settings.clone()
        {
            self.daemon_waiting = false;
            let result = Draft::new(&doc).and_then(|draft| {
                self.daemon_draft = Some(draft);
                self.load_daemon_section()
            });
            if let Err(error) = result {
                model.notice = Some(error.to_string().into());
            }
            interact.dirty = true;
        }
        if let Some(request) = &self.daemon_saving {
            if model.settings_result.as_ref().is_some_and(|(id, _)| id == request) {
                let ok = model.settings_result.take().unwrap().1;
                self.daemon_saving = None;
                if ok && let (Some(d), Some(doc)) = (&mut self.daemon_draft, &model.daemon_settings) {
                    d.revision = doc.revision;
                    model.notice = Some("Settings saved".into());
                }
                interact.dirty = true;
            } else if model.epoch.is_none() {
                self.daemon_saving = None;
                model.notice = Some("Save unconfirmed. Reload before saving again; it was not resent.".into());
                interact.dirty = true;
            }
        }
        // Update active tab's editors (scroll inertia & mobile long-press).
        let busy_connect = self.connect_attempt.is_some();
        let busy_daemon = self.daemon_saving.is_some();
        let mut focus_native = None;
        match self.tab {
            SettingsTab::Connection => {
                if update_editor(&mut self.url, Field::SettingsUrl, !busy_connect, dt, scale, mobile, interact, renderer, platform) {
                    focus_native = Some((Field::SettingsUrl, self.url.native_id()));
                }
            }
            SettingsTab::Models => {
                for (field, ed) in [
                    (Field::SettingsModels, &mut self.models),
                    (Field::SettingsModelSearch, &mut self.model_search),
                    (Field::SettingsCatalogProvider, &mut self.catalog_provider),
                ] {
                    if update_editor(ed, field, true, dt, scale, mobile, interact, renderer, platform) {
                        focus_native = Some((field, ed.native_id()));
                    }
                }
            }
            SettingsTab::Daemon => {
                if let Some(draft) = &self.daemon_draft {
                    let defs = fields(draft.section);
                    for (i, (def, ed)) in defs.iter().zip(&mut self.daemon_editors).enumerate() {
                        let enabled = !busy_daemon
                            && def.kind != Kind::Bool
                            && !(def.kind == Kind::PromptOverride && draft.inherit);
                        if update_editor(ed, Field::SettingsDaemon(i), enabled, dt, scale, mobile, interact, renderer, platform) {
                            focus_native = Some((Field::SettingsDaemon(i), ed.native_id()));
                        }
                    }
                }
            }
        }
        if let Some((field, id)) = focus_native {
            return ModalAction::FocusNative(field, id);
        }
        ModalAction::None
    }
}

struct EditorSlot {
    field: Field,
    rect: Rect,
    clip: Rect,
    enabled: bool,
    size: f32,
    placeholder: &'static str,
}

struct LabelDraw {
    text: String,
    rect: Rect,
    clip: Rect,
    size: f32,
    color: u32,
    bold: bool,
}

struct CardDraw {
    rect: Rect,
    clip: Rect,
    radius: f32,
    color: u32,
}

struct SettingsLayout {
    x: f32,
    w: f32,
    body: Rect,
    footer_y: f32,
    show_footer_divider: bool,
    content_height: f32,
    cards: Vec<CardDraw>,
    labels: Vec<LabelDraw>,
    buttons: Vec<(ButtonHit<Action>, String, ButtonStyle)>,
    editors: Vec<EditorSlot>,
}

fn layout_settings(
    modal: &SettingsModal,
    model: &Controller,
    renderer: &mut Renderer,
    bounds: Rect,
    scale: f32,
) -> SettingsLayout {
    let s = scale;
    let w = (bounds.width - 32. * s).min(820. * s).max(200. * s);
    let x = bounds.x + (bounds.width - w) / 2.;
    let mut cards = vec![];
    let mut labels = vec![];
    let mut buttons = vec![];
    let mut editors = vec![];

    let mut push_btn = |action: Action, label: String, rect: Rect, clip: Rect, style: ButtonStyle, enabled: bool| {
        let key = key_pair(&"settings-btn", &action);
        buttons.push((ButtonHit::pill(action, key, rect, clip, enabled), label, style));
    };

    // Header
    let header_y = bounds.y + 10. * s;
    labels.push(LabelDraw {
        text: "Settings".into(),
        rect: Rect::new(x, header_y + 2. * s, w - 180. * s, 28. * s),
        clip: bounds,
        size: 20. * s,
        color: 0xe5eaf0,
        bold: true,
    });
    labels.push(LabelDraw {
        text: concat!("v", env!("CARGO_PKG_VERSION"), " · Beta").into(),
        rect: Rect::new(x + 92. * s, header_y + 9. * s, 140. * s, 18. * s),
        clip: bounds,
        size: 12. * s,
        color: 0x82909f,
        bold: false,
    });
    push_btn(
        Action::Close,
        "Close".into(),
        Rect::new(x + w - 76. * s, header_y, 76. * s, 32. * s),
        bounds,
        ButtonStyle::Tonal,
        true,
    );

    // Top-level tabs
    let tab_y = bounds.y + 52. * s;
    let gap = 8. * s;
    let tab_w = (w - 2. * gap) / 3.;
    for (i, (tab, title)) in [
        (SettingsTab::Connection, "Connection"),
        (SettingsTab::Models, "Quick models"),
        (SettingsTab::Daemon, "Daemon"),
    ]
    .into_iter()
    .enumerate()
    {
        push_btn(
            Action::Tab(tab),
            title.into(),
            Rect::new(x + i as f32 * (tab_w + gap), tab_y, tab_w, 34. * s),
            bounds,
            if modal.tab == tab { ButtonStyle::Primary } else { ButtonStyle::Tonal },
            true,
        );
    }

    // Footer feedback + action row
    let connection_error = (!matches!(model.connection.as_str(), "Connected" | "Connecting…" | "Not connected"))
        .then_some(model.connection.as_str());
    let notice: Option<&str> = model.notice.as_ref().filter(|n| n.download.is_none()).map(|n| &**n);
    let feedback_text: Option<(String, bool)> = if let Some(text) = notice {
        Some((text.into(), true))
    } else if modal.tab == SettingsTab::Connection
        && let Some(err) = model.sync_error.as_deref().or(connection_error)
    {
        Some((err.into(), true))
    } else if modal.tab == SettingsTab::Connection && modal.connect_attempt.is_some() {
        Some(("Connecting…".into(), false))
    } else if modal.tab == SettingsTab::Daemon && modal.daemon_saving.is_some() {
        Some(("Saving daemon settings…".into(), false))
    } else {
        None
    };
    let feedback_h = feedback_text.as_ref().map_or(0., |(text, _)| {
        (renderer.label_height(text, w, 12. * s, false) + 10. * s).min(72. * s)
    });
    let has_footer_buttons = modal.tab == SettingsTab::Daemon;
    let show_footer_divider = has_footer_buttons || feedback_text.is_some();
    let footer_btn_h = if has_footer_buttons { 48. * s } else { 8. * s };
    let footer_h = feedback_h + footer_btn_h + 8. * s;
    let footer_y = (bounds.y + bounds.height - footer_h).max(tab_y + 64. * s);
    if let Some((text, is_error)) = feedback_text {
        labels.push(LabelDraw {
            text,
            rect: Rect::new(x, footer_y + 6. * s, w, (feedback_h - 6. * s).max(1.)),
            clip: bounds,
            size: 12. * s,
            color: if is_error { 0xffb4ab } else { 0xb7c2ce },
            bold: false,
        });
    }
    if has_footer_buttons {
        let by = footer_y + feedback_h + 6. * s;
        let busy = modal.daemon_saving.is_some();
        let bw = (w - 2. * gap) / 3.;
        push_btn(
            Action::DaemonSave,
            "Save".into(),
            Rect::new(x, by, bw, 38. * s),
            bounds,
            ButtonStyle::Primary,
            !busy && modal.daemon_draft.is_some(),
        );
        push_btn(
            Action::DaemonReload,
            "Reload".into(),
            Rect::new(x + bw + gap, by, bw, 38. * s),
            bounds,
            ButtonStyle::Tonal,
            !busy,
        );
        push_btn(
            Action::Close,
            "Close".into(),
            Rect::new(x + 2. * (bw + gap), by, bw, 38. * s),
            bounds,
            ButtonStyle::Tonal,
            true,
        );
    }

    // Scrollable body
    let body_top = tab_y + 44. * s;
    let body = Rect::new(x, body_top, w, (footer_y - body_top - 4. * s).max(1.));
    let inner_w = (w - 16. * s).max(1.); // room for scrollbar on right
    let pad = 16. * s;
    let mut y = body.y + 8. * s - modal.scroll.value;
    let content_start = y;

    match modal.tab {
        SettingsTab::Connection => {
            let connected = model.epoch.is_some();
            // Card 1: Server connection
            let card_y = y;
            let cx = x + pad;
            let cw = (inner_w - 2. * pad).max(1.);
            let intro = "Connect directly to the Tau daemon over your Tailnet.";
            let intro_h = renderer.label_height(intro, cw, 13. * s, false).max(20. * s);
            let card_h = pad + 26. * s + intro_h + 12. * s + 18. * s + 44. * s + 14. * s + 38. * s + pad;
            cards.push(CardDraw { rect: Rect::new(x, card_y, inner_w, card_h), clip: body, radius: 12. * s, color: 0x141d26 });
            let mut cy = card_y + pad;
            labels.push(LabelDraw {
                text: "Server".into(),
                rect: Rect::new(cx, cy, cw - 130. * s, 22. * s),
                clip: body,
                size: 16. * s,
                color: 0xe5eaf0,
                bold: true,
            });
            let (status_label, status_color) = if connected {
                ("Connected", 0x93cbb4)
            } else if modal.connect_attempt.is_some() {
                ("Connecting…", 0x67d4ff)
            } else {
                ("Not connected", 0x82909f)
            };
            labels.push(LabelDraw {
                text: status_label.into(),
                rect: Rect::new(cx + cw - 124. * s, cy + 2. * s, 124. * s, 18. * s),
                clip: body,
                size: 12. * s,
                color: status_color,
                bold: true,
            });
            cy += 26. * s;
            labels.push(LabelDraw {
                text: intro.into(),
                rect: Rect::new(cx, cy, cw, intro_h),
                clip: body,
                size: 13. * s,
                color: 0xb7c2ce,
                bold: false,
            });
            cy += intro_h + 12. * s;
            labels.push(LabelDraw {
                text: "Server URL".into(),
                rect: Rect::new(cx, cy, cw, 16. * s),
                clip: body,
                size: 11. * s,
                color: 0xb7c2ce,
                bold: false,
            });
            cy += 18. * s;
            editors.push(EditorSlot {
                field: Field::SettingsUrl,
                rect: Rect::new(cx, cy, cw, 44. * s),
                clip: body,
                enabled: modal.connect_attempt.is_none(),
                size: 15. * s,
                placeholder: "http://vibe:8789",
            });
            cy += 44. * s + 14. * s;
            push_btn(
                Action::Connect,
                if modal.connect_attempt.is_some() { "Connecting…".into() } else { "Connect".into() },
                Rect::new(cx, cy, 132. * s, 38. * s),
                body,
                ButtonStyle::Primary,
                modal.connect_attempt.is_none(),
            );
            y = card_y + card_h + 14. * s;

            // Card 2: Codex Sign-in
            let card_y = y;
            let mut cy = card_y + pad;
            let codex_body_text = if modal.codex.active {
                modal.codex_text(connected)
            } else {
                "Sign this Tau client into Codex on the connected daemon. Tokens remain on the daemon.".into()
            };
            let codex_text_h = renderer.label_height(&codex_body_text, cw, 13. * s, false).max(20. * s);
            let codex_btns: Vec<(Action, &str, ButtonStyle, bool)> = if !modal.codex.active {
                vec![(Action::CodexStart, "Sign in to Codex", ButtonStyle::Primary, connected)]
            } else if matches!(modal.codex.state, Some(CodexLogin::Pending { .. })) {
                vec![
                    (Action::CodexOpen, "Open Codex sign-in", ButtonStyle::Primary, true),
                    (Action::CodexCopy, "Copy code", ButtonStyle::Tonal, true),
                    (Action::CodexCancel, "Cancel sign-in", ButtonStyle::Tonal, connected),
                ]
            } else if matches!(modal.codex.state, Some(CodexLogin::Complete)) && modal.codex.session.is_some() {
                vec![(Action::CodexResume, "Resume chat", ButtonStyle::Primary, connected && modal.codex.request.is_none())]
            } else if !matches!(modal.codex.state, Some(CodexLogin::Complete)) && modal.codex.request.is_none() {
                vec![(Action::CodexRetry, "Try again", ButtonStyle::Primary, connected)]
            } else {
                vec![]
            };
            let btns_h = if codex_btns.is_empty() { 0. } else { 12. * s + codex_btns.len() as f32 * 42. * s - 6. * s };
            let card_h = pad + 26. * s + codex_text_h + btns_h + pad;
            cards.push(CardDraw { rect: Rect::new(x, card_y, inner_w, card_h), clip: body, radius: 12. * s, color: 0x141d26 });
            labels.push(LabelDraw {
                text: "Codex sign-in".into(),
                rect: Rect::new(cx, cy, cw, 22. * s),
                clip: body,
                size: 16. * s,
                color: 0xe5eaf0,
                bold: true,
            });
            cy += 26. * s;
            labels.push(LabelDraw {
                text: codex_body_text,
                rect: Rect::new(cx, cy, cw, codex_text_h),
                clip: body,
                size: 13. * s,
                color: 0xb7c2ce,
                bold: false,
            });
            cy += codex_text_h + 12. * s;
            for (action, label, style, enabled) in codex_btns {
                push_btn(action, label.into(), Rect::new(cx, cy, cw, 36. * s), body, style, enabled);
                cy += 42. * s;
            }
            y = card_y + card_h + 14. * s;

            // Card 3: Maintenance & tools
            let card_y = y;
            let pending_n = model.account.pending_controls.len();
            let outbox_label = if pending_n > 0 {
                format!("Saved actions ({pending_n})")
            } else {
                "Saved actions".into()
            };
            let card_h = pad + 28. * s + 3. * 42. * s - 6. * s + pad;
            cards.push(CardDraw { rect: Rect::new(x, card_y, inner_w, card_h), clip: body, radius: 12. * s, color: 0x141d26 });
            let mut cy = card_y + pad;
            labels.push(LabelDraw {
                text: "Tools & diagnostics".into(),
                rect: Rect::new(cx, cy, cw, 22. * s),
                clip: body,
                size: 16. * s,
                color: 0xe5eaf0,
                bold: true,
            });
            cy += 28. * s;
            for (action, label) in [
                (Action::Outbox, outbox_label),
                (Action::Diagnostics, "Copy connection diagnostics".into()),
                (Action::ClearCache, "Clear replica cache (keep local work)".into()),
            ] {
                push_btn(action, label, Rect::new(cx, cy, cw, 36. * s), body, ButtonStyle::Tonal, true);
                cy += 42. * s;
            }
            y = card_y + card_h + 12. * s;
        }
        SettingsTab::Models => {
            let cx = x + pad;
            let cw = (inner_w - 2. * pad).max(1.);
            // Card 1: Quick model list
            let card_y = y;
            let card_h = pad + 24. * s + 22. * s + 150. * s + 12. * s + 38. * s + pad;
            cards.push(CardDraw { rect: Rect::new(x, card_y, inner_w, card_h), clip: body, radius: 12. * s, color: 0x141d26 });
            let mut cy = card_y + pad;
            labels.push(LabelDraw {
                text: "Quick models".into(),
                rect: Rect::new(cx, cy, cw, 22. * s),
                clip: body,
                size: 16. * s,
                color: 0xe5eaf0,
                bold: true,
            });
            cy += 24. * s;
            labels.push(LabelDraw {
                text: "One provider/model per line (max 12).".into(),
                rect: Rect::new(cx, cy, cw, 18. * s),
                clip: body,
                size: 12. * s,
                color: 0xb7c2ce,
                bold: false,
            });
            cy += 22. * s;
            editors.push(EditorSlot {
                field: Field::SettingsModels,
                rect: Rect::new(cx, cy, cw, 150. * s),
                clip: body,
                enabled: true,
                size: 15. * s,
                placeholder: "provider/model",
            });
            cy += 150. * s + 12. * s;
            let bw = (cw - gap) / 2.;
            push_btn(Action::ModelsSave, "Save quick models".into(), Rect::new(cx, cy, bw, 38. * s), body, ButtonStyle::Primary, true);
            push_btn(Action::ModelsPresets, "Reset presets".into(), Rect::new(cx + bw + gap, cy, bw, 38. * s), body, ButtonStyle::Tonal, true);
            y = card_y + card_h + 14. * s;

            // Card 2: Refresh & browse model catalog
            let query = modal.model_search.value.to_lowercase();
            let slugs: Vec<String> = model
                .model_catalog
                .models
                .iter()
                .filter(|m| m.value.to_lowercase().contains(&query))
                .map(|m| m.value.clone())
                .collect();
            let preferences = crate::models::Preferences::parse(&modal.models.value).ok();
            let card_y = y;
            let list_h = if slugs.is_empty() { 28. * s } else { slugs.len() as f32 * 36. * s };
            let card_h = pad + 26. * s + 40. * s + 12. * s + 38. * s + 12. * s + list_h + pad;
            cards.push(CardDraw { rect: Rect::new(x, card_y, inner_w, card_h), clip: body, radius: 12. * s, color: 0x141d26 });
            let mut cy = card_y + pad;
            labels.push(LabelDraw {
                text: "Model catalog suggestions".into(),
                rect: Rect::new(cx, cy, cw, 22. * s),
                clip: body,
                size: 16. * s,
                color: 0xe5eaf0,
                bold: true,
            });
            cy += 26. * s;
            let refresh_w = 128. * s;
            editors.push(EditorSlot {
                field: Field::SettingsCatalogProvider,
                rect: Rect::new(cx, cy, (cw - refresh_w - gap).max(80. * s), 38. * s),
                clip: body,
                enabled: true,
                size: 14. * s,
                placeholder: "provider name",
            });
            push_btn(
                Action::CatalogRefresh,
                "Refresh catalog".into(),
                Rect::new(cx + cw - refresh_w, cy, refresh_w, 38. * s),
                body,
                ButtonStyle::Tonal,
                model.epoch.is_some(),
            );
            cy += 40. * s + 12. * s;
            editors.push(EditorSlot {
                field: Field::SettingsModelSearch,
                rect: Rect::new(cx, cy, cw, 38. * s),
                clip: body,
                enabled: true,
                size: 14. * s,
                placeholder: "Filter model suggestions…",
            });
            cy += 38. * s + 12. * s;
            if slugs.is_empty() {
                labels.push(LabelDraw {
                    text: "No matching catalog models. Enter any provider/model ID above.".into(),
                    rect: Rect::new(cx, cy + 4. * s, cw, 22. * s),
                    clip: body,
                    size: 12. * s,
                    color: 0x82909f,
                    bold: false,
                });
            } else {
                for slug in slugs {
                    let chosen = preferences.as_ref().is_some_and(|p| p.slugs.contains(&slug));
                    let label = format!("{} {slug}", if chosen { "−" } else { "+" });
                    push_btn(
                        Action::ToggleSuggestion(slug),
                        label,
                        Rect::new(cx, cy, cw, 32. * s),
                        body,
                        if chosen { ButtonStyle::Primary } else { ButtonStyle::Tonal },
                        true,
                    );
                    cy += 36. * s;
                }
            }
            y = card_y + card_h + 12. * s;
        }
        SettingsTab::Daemon => {
            let busy = modal.daemon_saving.is_some();
            if let Some(draft) = &modal.daemon_draft {
                // Section selector strip
                let columns = if inner_w / s >= 560. { SECTIONS.len() } else { 3 };
                let sw = (inner_w - gap * (columns - 1) as f32) / columns as f32;
                for (i, label) in SECTIONS.iter().enumerate() {
                    let r = Rect::new(
                        x + (i % columns) as f32 * (sw + gap),
                        y + (i / columns) as f32 * 38. * s,
                        sw,
                        32. * s,
                    );
                    push_btn(
                        Action::DaemonSection(i),
                        (*label).into(),
                        r,
                        body,
                        if i == draft.section { ButtonStyle::Primary } else { ButtonStyle::Tonal },
                        !busy,
                    );
                }
                y += SECTIONS.len().div_ceil(columns) as f32 * 38. * s + 6. * s;
                let rev_text = format!(
                    "Revision {} · Edits are staged until Save. Reload discards them. Credentials stay on the daemon.",
                    draft.revision
                );
                let rev_h = renderer.label_height(&rev_text, inner_w, 12. * s, false).max(18. * s);
                labels.push(LabelDraw {
                    text: rev_text,
                    rect: Rect::new(x, y, inner_w, rev_h),
                    clip: body,
                    size: 12. * s,
                    color: 0x82909f,
                    bold: false,
                });
                y += rev_h + 10. * s;

                let defs = fields(draft.section);
                let single_big = defs.len() == 1;
                let cx = x + pad;
                let cw = (inner_w - 2. * pad).max(1.);
                for (i, def) in defs.iter().enumerate() {
                    let help = if def.kind == Kind::PromptOverride {
                        format!("Model: {}\n{}", draft.prompt_model, def.help)
                    } else {
                        def.help.into()
                    };
                    let help_h = renderer.label_height(&help, cw, 12. * s, false).max(18. * s);
                    let toggle_h = if matches!(def.kind, Kind::Bool | Kind::PromptOverride) { 36. * s } else { 0. };
                    let editor_h = match def.kind {
                        Kind::Bool => 0.,
                        Kind::Line | Kind::Number | Kind::Model | Kind::OptionalModel | Kind::PromptModel => 42. * s,
                        Kind::Text | Kind::Json | Kind::PromptOverride => {
                            if single_big { 260. * s } else { 140. * s }
                        }
                    };
                    let between = if toggle_h > 0. && editor_h > 0. { 10. * s } else { 0. };
                    let card_h = pad + 28. * s + help_h + 10. * s + toggle_h + between + editor_h + pad;
                    let card_y = y;
                    cards.push(CardDraw {
                        rect: Rect::new(x, card_y, inner_w, card_h),
                        clip: body,
                        radius: 10. * s,
                        color: 0x141d26,
                    });
                    let mut cy = card_y + pad;
                    labels.push(LabelDraw {
                        text: def.name.into(),
                        rect: Rect::new(cx, cy + 2. * s, (cw - 76. * s).max(1.), 22. * s),
                        clip: body,
                        size: 14. * s,
                        color: 0xe5eaf0,
                        bold: true,
                    });
                    push_btn(
                        Action::DaemonReset(i),
                        "Reset".into(),
                        Rect::new(cx + cw - 68. * s, cy, 68. * s, 26. * s),
                        body,
                        ButtonStyle::Tonal,
                        !busy,
                    );
                    cy += 28. * s;
                    labels.push(LabelDraw {
                        text: help,
                        rect: Rect::new(cx, cy, cw, help_h),
                        clip: body,
                        size: 12. * s,
                        color: 0x9eaebd,
                        bold: false,
                    });
                    cy += help_h + 10. * s;
                    if matches!(def.kind, Kind::Bool | Kind::PromptOverride) {
                        let enabled_val = if def.kind == Kind::Bool {
                            modal.daemon_editors.get(i).is_some_and(|e| e.value == "true")
                        } else {
                            draft.inherit
                        };
                        let toggle_label = if def.kind == Kind::Bool {
                            if enabled_val { "✓ Enabled — click to disable" } else { "Disabled — click to enable" }
                        } else if draft.inherit {
                            "✓ Inherit default — switch to custom override"
                        } else {
                            "Custom override — switch to inherited default"
                        };
                        push_btn(
                            Action::DaemonToggle(i),
                            toggle_label.into(),
                            Rect::new(cx, cy, cw, 34. * s),
                            body,
                            if enabled_val { ButtonStyle::Primary } else { ButtonStyle::Tonal },
                            !busy,
                        );
                        cy += toggle_h + between;
                    }
                    if editor_h > 0. {
                        let readonly = def.kind == Kind::PromptOverride && draft.inherit;
                        editors.push(EditorSlot {
                            field: Field::SettingsDaemon(i),
                            rect: Rect::new(cx, cy, cw, editor_h),
                            clip: body,
                            enabled: !busy && !readonly,
                            size: 14. * s,
                            placeholder: "",
                        });
                    }
                    y = card_y + card_h + 12. * s;
                }
            } else {
                let msg = if modal.daemon_waiting {
                    "Loading the daemon's settings…"
                } else {
                    "Connect and click Reload to edit daemon settings."
                };
                cards.push(CardDraw {
                    rect: Rect::new(x, y, inner_w, 72. * s),
                    clip: body,
                    radius: 12. * s,
                    color: 0x141d26,
                });
                labels.push(LabelDraw {
                    text: msg.into(),
                    rect: Rect::new(x + pad, y + 24. * s, (inner_w - 2. * pad).max(1.), 28. * s),
                    clip: body,
                    size: 14. * s,
                    color: 0xb7c2ce,
                    bold: false,
                });
                y += 84. * s;
            }
        }
    }

    let content_height = (y - content_start).max(0.) + 16. * s;
    SettingsLayout { x, w, body, footer_y, show_footer_divider, content_height, cards, labels, buttons, editors }
}

pub(in crate::app) fn paint_settings(
    modal: &mut SettingsModal,
    model: &Controller,
    renderer: &mut Renderer,
    interact: &mut UiInteract,
    layer: &mut Layer,
    bounds: Rect,
    scale: f32,
    mobile: bool,
) {
    layer.above();
    layer.rect(bounds, color(0x0e141b));
    let mut layout = layout_settings(modal, model, renderer, bounds, scale);
    let max_scroll = (layout.content_height - layout.body.height).max(0.);
    if (modal.scroll.max - max_scroll).abs() > 0.5 || modal.scroll.value > max_scroll {
        modal.scroll.clamp_max(max_scroll);
        layout = layout_settings(modal, model, renderer, bounds, scale);
    }

    // Dividers around body
    layer.rect(Rect::new(layout.x, layout.body.y - 2. * scale, layout.w, scale), color(0x2a3541));
    if layout.show_footer_divider {
        layer.rect(Rect::new(layout.x, layout.footer_y, layout.w, scale), color(0x2a3541));
    }

    for card in &layout.cards {
        if intersect(card.rect, card.clip).height > 0. {
            layer.clipped_rounded_rect(card.rect, card.radius, color(card.color), card.clip);
        }
    }
    for label in &layout.labels {
        if intersect(label.rect, label.clip).height > 0. {
            renderer.clipped_label(layer, &label.text, label.rect, label.size, color(label.color), label.bold, label.clip);
        }
    }
    for (hit, label, style) in &layout.buttons {
        paint_button(layer, renderer, interact, hit, label, None, *style, scale);
    }
    // Hide editors not currently visible on this tab, then paint visible ones.
    modal.for_each_editor(Editor::hide);
    for slot in &layout.editors {
        if let Some(editor) = modal.editor(slot.field) {
            paint_editor(
                layer,
                renderer,
                editor,
                slot.rect,
                slot.clip,
                slot.size,
                slot.enabled && interact.focus == Some(slot.field),
                false,
                slot.placeholder,
                true,
                mobile,
            );
        }
    }
    modal.scroll.paint(layer, layout.body, scale, interact, key_pair(&"settings-scroll", &modal.tab));
}

#[allow(clippy::too_many_arguments)]
pub(in crate::app) fn route_settings(
    modal: &mut SettingsModal,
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
    let composing = modal.composing();
    if matches!(event, Event::Back) && composing {
        modal.for_each_editor(|e| e.preedit(String::new(), None));
        interact.dirty = true;
        return ModalAction::None;
    }
    if matches!(event, Event::Back | Event::Key { key: "Escape", .. }) && !composing {
        return ModalAction::Close;
    }
    if matches!(event, Event::Key { key: "Enter", shift: false, .. })
        && !composing
        && modal.tab == SettingsTab::Connection
        && interact.focus == Some(Field::SettingsUrl)
    {
        let result = submit_connect(modal, model, interact);
        report_inline(result, model, interact);
        return ModalAction::None;
    }

    let layout = layout_settings(modal, model, renderer, bounds, scale);
    modal.scroll.clamp_max((layout.content_height - layout.body.height).max(0.));
    let scroll_key = key_pair(&"settings-scroll", &modal.tab);

    if let Event::Key { key: "Tab", ctrl: false, shift } = *event {
        let fields: Vec<Field> = layout.editors.iter().filter(|e| e.enabled).map(|e| e.field).collect();
        route_tab(&fields, shift, composing, interact);
        return ModalAction::None;
    }

    if modal.scroll.bar_event(layout.body, scale, scroll_key, event, interact) {
        return ModalAction::None;
    }

    // Route editors first when focused for key/text/paste/preedit, or on pointer hit.
    let mut editor_handled = false;
    let mut editor_action = ModalAction::None;
    for slot in &layout.editors {
        if let Some(editor) = modal.editor(slot.field) {
            let out = route_editor(
                editor,
                slot.field,
                slot.rect,
                slot.clip,
                slot.enabled,
                event,
                scale,
                mobile,
                pointer_shift,
                input_serial,
                interact,
                renderer,
                platform,
            );
            if let Some((field, id)) = out.focus_native {
                editor_action = ModalAction::FocusNative(field, id);
            } else if let Some(field) = out.request_paste {
                editor_action = ModalAction::RequestPaste(field);
            }
            if out.handled {
                editor_handled = true;
                break;
            }
        }
    }
    if editor_handled {
        modal.scroll.event(layout.body, scale, scroll_key, event, true, interact);
        return editor_action;
    }

    let hits: Vec<ButtonHit<Action>> = layout.buttons.into_iter().map(|(h, _, _)| h).collect();
    let (btn_handled, clicked, _) = route_buttons(&hits, event, scale, interact);
    modal.scroll.event(layout.body, scale, scroll_key, event, btn_handled, interact);

    if let Some(action) = clicked {
        return handle_settings_action(modal, action, model, interact, platform);
    }
    ModalAction::None
}

fn submit_connect(modal: &mut SettingsModal, model: &mut Controller, interact: &mut UiInteract) -> Result<()> {
    if modal.connect_attempt.is_some() && model.connection == "Connecting…" {
        return Ok(());
    }
    model.configure(Settings { server_url: modal.url.value.clone() })?;
    modal.connect_attempt = Some(model.identity.clone());
    interact.focus = None;
    interact.dirty = true;
    Ok(())
}

fn report_inline(result: Result<()>, model: &mut Controller, interact: &mut UiInteract) {
    if let Err(error) = result {
        model.notice = Some(error.to_string().into());
    }
    interact.dirty = true;
}

fn handle_settings_action(
    modal: &mut SettingsModal,
    action: Action,
    model: &mut Controller,
    interact: &mut UiInteract,
    platform: &mut Vec<PlatformAction>,
) -> ModalAction {
    match action {
        Action::Close => return ModalAction::Close,
        Action::Tab(tab) => {
            if modal.tab != tab {
                if modal.tab == SettingsTab::Daemon {
                    let _ = modal.apply_daemon_section();
                }
                modal.tab = tab;
                modal.scroll.stop();
                modal.scroll.value = 0.;
                interact.focus = None;
                if tab == SettingsTab::Models {
                    model.warm_model_catalog();
                } else if tab == SettingsTab::Daemon && modal.daemon_draft.is_none() && !modal.daemon_waiting && model.epoch.is_some() {
                    modal.reload_daemon(model, interact);
                }
                interact.dirty = true;
            }
        }
        Action::Connect => {
            let result = submit_connect(modal, model, interact);
            report_inline(result, model, interact);
        }
        Action::CodexStart => {
            modal.start_codex_login(None, model, interact);
        }
        Action::CodexOpen => {
            if matches!(modal.codex.state, Some(CodexLogin::Pending { .. })) {
                platform.push(PlatformAction::OpenUrl(CODEX_LOGIN_URL.into()));
            }
        }
        Action::CodexCopy => {
            if let Some(CodexLogin::Pending { user_code, .. }) = &modal.codex.state {
                platform.push(PlatformAction::Copy(user_code.clone()));
            }
        }
        Action::CodexRetry => {
            if modal.codex.request.is_none() {
                modal.codex.state = None;
                modal.send_codex(ClientCommand::StartCodexLogin, model, interact);
            }
        }
        Action::CodexCancel => {
            if let Some(login_id) = modal.codex.login_id.clone() {
                modal.send_codex(ClientCommand::CancelCodexLogin { login_id }, model, interact);
            }
        }
        Action::CodexResume => {
            if matches!(modal.codex.state, Some(CodexLogin::Complete)) {
                let result = (|| -> Result<()> {
                    let session_id = modal
                        .codex
                        .session
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("Select a chat to resume"))?;
                    let chat = model
                        .chats
                        .get(session_id)
                        .ok_or_else(|| anyhow::anyhow!("Chat no longer available"))?;
                    model.control(ClientCommand::QueueControl {
                        session_id: session_id.clone(),
                        generation: chat.feed.generation.clone(),
                        operation: QueueOperation::Resume { run_id: chat.feed.queue.run_id.clone() },
                    })?;
                    Ok(())
                })();
                if result.is_ok() {
                    return ModalAction::Close;
                }
                report_inline(result, model, interact);
            }
        }
        Action::Outbox => return ModalAction::OpenOperation(super::modal::Operation::Outbox(0)),
        Action::Diagnostics => {
            platform.push(PlatformAction::Copy(model.diagnostics()));
            model.notice = Some("Connection diagnostics copied".into());
            interact.dirty = true;
        }
        Action::ClearCache => {
            let result = model.clear_replica();
            if result.is_ok() {
                model.notice = Some("Replica cache cleared. Drafts, attachments and saved intents were preserved.".into());
                return ModalAction::Close;
            }
            report_inline(result, model, interact);
        }
        Action::ModelsSave => {
            let result = crate::models::Preferences::parse(&modal.models.value)
                .and_then(|prefs| model.save_model_preferences(prefs));
            if result.is_ok() {
                model.notice = Some("Quick models saved".into());
            }
            report_inline(result, model, interact);
        }
        Action::ModelsPresets => {
            modal.models = Editor::new(crate::models::Preferences::default().text());
            interact.dirty = true;
        }
        Action::CatalogRefresh => {
            let result = (|| -> Result<()> {
                let provider = modal.catalog_provider.value.trim();
                anyhow::ensure!(
                    !provider.is_empty() && provider.len() <= 120 && !provider.chars().any(char::is_whitespace),
                    "Enter a configured provider name"
                );
                model.request(ClientCommand::RefreshModelCatalog { provider: provider.into() })?;
                model.notice = Some(format!("Refreshing {provider} model catalog…").into());
                Ok(())
            })();
            report_inline(result, model, interact);
        }
        Action::ToggleSuggestion(slug) => {
            let result = (|| -> Result<()> {
                let mut prefs = crate::models::Preferences::parse(&modal.models.value)?;
                if prefs.slugs.contains(&slug) {
                    prefs.slugs.retain(|s| s != &slug);
                } else {
                    anyhow::ensure!(prefs.slugs.len() < 12, "Choose at most 12 quick models");
                    prefs.slugs.push(slug);
                }
                modal.models = Editor::new(prefs.text());
                Ok(())
            })();
            report_inline(result, model, interact);
        }
        Action::DaemonSection(section) => {
            let result = modal.apply_daemon_section().and_then(|()| {
                if let Some(d) = &mut modal.daemon_draft {
                    d.section = section;
                    d.field = 0;
                }
                modal.scroll.stop();
                modal.scroll.value = 0.;
                interact.focus = None;
                modal.load_daemon_section()
            });
            report_inline(result, model, interact);
        }
        Action::DaemonToggle(idx) => {
            let result = (|| -> Result<()> {
                let Some(draft) = &mut modal.daemon_draft else { return Ok(()); };
                let def = &fields(draft.section)[idx];
                if def.kind == Kind::PromptOverride {
                    // Sync PromptModel first so the override targets the current model.
                    for (j, d) in fields(draft.section).iter().enumerate() {
                        if d.kind == Kind::PromptModel
                            && let Some(ed) = modal.daemon_editors.get(j)
                        {
                            draft.field = j;
                            draft.apply(&ed.value)?;
                        }
                    }
                    draft.inherit = !draft.inherit;
                    if draft.inherit
                        && let Some(ed) = modal.daemon_editors.get_mut(idx)
                    {
                        *ed = Editor::new(draft.default_prompt().into());
                    }
                } else if let Some(ed) = modal.daemon_editors.get_mut(idx) {
                    *ed = Editor::line((ed.value != "true").to_string());
                }
                interact.focus = None;
                Ok(())
            })();
            report_inline(result, model, interact);
        }
        Action::DaemonReset(idx) => {
            let result = (|| -> Result<()> {
                let Some(draft) = &mut modal.daemon_draft else { return Ok(()); };
                draft.field = idx;
                let text = draft.reset()?;
                let def = &fields(draft.section)[idx];
                if let Some(ed) = modal.daemon_editors.get_mut(idx) {
                    *ed = if matches!(
                        def.kind,
                        Kind::Line | Kind::Number | Kind::Bool | Kind::Model | Kind::OptionalModel | Kind::PromptModel
                    ) {
                        Editor::line(text)
                    } else {
                        Editor::new(text)
                    };
                }
                interact.focus = None;
                Ok(())
            })();
            report_inline(result, model, interact);
        }
        Action::DaemonReload => {
            modal.reload_daemon(model, interact);
        }
        Action::DaemonSave => {
            let result = (|| -> Result<()> {
                modal.apply_daemon_section()?;
                let draft = modal.daemon_draft.as_ref().ok_or_else(|| anyhow::anyhow!("Load settings first"))?;
                model.notice = None;
                model.settings_result = None;
                modal.daemon_saving = Some(model.request(ClientCommand::SetSettings {
                    revision: draft.revision,
                    settings: Box::new(draft.document()?),
                })?);
                interact.focus = None;
                Ok(())
            })();
            report_inline(result, model, interact);
        }
    }
    ModalAction::None
}
