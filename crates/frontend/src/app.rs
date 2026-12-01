use crate::{
    controller::Controller,
    editor::Editor,
    icons::Icon,
    net::{
        Wake,
        health::{COUNTER_REFRESH, CounterTicker},
    },
    render::{Layer, Renderer, color, contains},
    scroll::Autoscroll,
    store::Store,
    tooltip::Content,
};
use anyhow::Result;
use chad::{Ctx, wgpu};
use sanscale::{Rect, Vec2};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::{Duration, Instant},
};
mod ripple;
use ripple::Ripple;
use tau_net::*;

mod attachments;
mod code_view;
#[cfg(target_os = "android")]
mod mobile_input;
mod notices;
mod ui;
pub(crate) use ui::SettingsTab;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Info {
    Connection,
    CacheTtl(String),
    Attachment(String, String, String), // stable key, accessible action/title, unabridged detail
}
impl Info {
    fn same_anchor(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Attachment(a, ..), Self::Attachment(b, ..)) => a == b,
            _ => self == other,
        }
    }
}

struct Pointer {
    id: u64,
    start: Vec2,
    last: Vec2,
    at: Instant,
    started: Instant,
    dragged: bool,
    touch: bool,
}

pub enum PlatformAction {
    Haptic,
    Copy(String),
    Paste { token: u64 },
    PickFile { identity: String, session: String },
    OpenUrl(String),
    SaveDownload { key: String, source: PathBuf, name: String },
    UseDownload(crate::store::SavedDownload, SavedAction, crate::notice::DownloadTarget),
    InputMenu,
    Background,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SavedAction {
    Open,
    #[cfg(not(target_os = "android"))]
    Show,
    #[cfg(not(target_os = "android"))]
    Extract,
}

#[cfg(not(target_os = "android"))]
#[derive(Clone, Copy)]
pub enum ConnectionPreview {
    Received,
    Waiting,
    Disconnected,
    Unconfigured,
}

pub struct App {
    pub controller: Controller,
    pub(crate) ui: ui::Ui,
    services: ui::Services,
    modal: Option<ui::Modal>,
    nav: ui::workspace::Navigation,
    sidebar: ui::Sidebar,
    composer: ui::Composer,
    transcript: ui::Transcript,
    attachments: ui::AttachmentBrowser,
    code: code_view::CodeBrowser,
    notice: notices::NoticePopup,
    tooltips: ui::TooltipHost,
    show_chats: bool,
}

impl App {
    pub fn new(ctx: &Ctx, store: Store, wake: Wake, mobile: bool) -> Result<Self> {
        let controller = Controller::new(store, wake.clone())?;
        #[cfg(target_os = "android")]
        log::info!("tau-startup stage=controller-ready");
        let needs_setup = controller.settings.url().is_err();
        let nav = ui::workspace::Navigation::from_model(&controller);
        let show_chats = controller.account.selected.is_none();
        let services = ui::Services {
            renderer: Renderer::new(ctx).map_err(anyhow::Error::msg)?,
            platform: vec![],
            wake: CounterTicker::new(wake),
            counter_bucket: None,
            dot_color: controller.health.color(Instant::now()),
            transfers: attachments::Transfers {
                pending_exports: HashMap::new(),
                export_targets: HashMap::new(),
                saving_downloads: HashSet::new(),
                #[cfg(not(target_os = "android"))]
                extracting_downloads: HashSet::new(),
                export_errors: HashMap::new(),
                download_identity: controller.identity.clone(),
                progress_clock: Instant::now(),
                progress_bucket: None,
            },
        };
        let mut app = Self {
            controller,
            ui: ui::Ui::new(ctx.size(), mobile),
            services,
            modal: None,
            nav,
            sidebar: ui::Sidebar::new(),
            composer: ui::Composer::new(),
            transcript: ui::Transcript::new(),
            attachments: ui::AttachmentBrowser::new(),
            code: code_view::CodeBrowser::new(),
            notice: notices::NoticePopup::default(),
            tooltips: ui::TooltipHost::default(),
            show_chats,
        };
        app.sync_navigation();
        if needs_setup {
            app.open_modal(ui::ModalSpec::Settings(ui::SettingsTab::Connection))?;
        }
        Ok(app)
    }

    pub(super) fn modal_covers_workspace(&self) -> bool {
        self.modal.as_ref().is_some_and(ui::Modal::covers_workspace)
    }

    pub fn sync_navigation(&mut self) {
        let source_changed = self.nav.identity != self.controller.identity
            || self.nav.lineage != self.controller.account.source_lineage;
        let session_changed = self.nav.session != self.controller.account.selected;
        if source_changed || session_changed {
            self.ui.navigation_changed();
            self.tooltips.dismiss();
            if self.modal.as_ref().is_some_and(ui::Modal::is_menu) {
                self.modal = None;
            }
            if source_changed {
                self.sidebar.reset();
                self.attachments.show = false;
                self.attachments.reset();
                self.show_chats = self.controller.account.selected.is_none();
            }
            self.nav = ui::workspace::Navigation::from_model(&self.controller);
            self.code_tick(0.);
        }
        self.bind_transcript();
        self.composer.bind(&self.controller, &mut self.ui);
    }

    pub(in crate::app) fn open_modal(&mut self, spec: ui::ModalSpec) -> Result<()> {
        let was_covering = self.modal_covers_workspace();
        let return_to = self.ui.return_to.clone().or_else(|| {
            (!was_covering
                && !matches!(spec, ui::ModalSpec::Menu(_))
                && self.ui.interact.focus == Some(ui::Field::Composer))
            .then(|| {
                (
                    self.controller.identity.clone(),
                    self.controller.account.source_lineage.clone(),
                    self.controller.account.selected.clone(),
                )
            })
        });
        self.cancel_preedit();
        self.cancel_workspace();
        self.ui.native = None;
        self.ui.paste = None;
        self.ui.interact.focus = None;
        let modal = ui::Modal::open(spec, &mut self.controller, &mut self.ui.interact)?;
        self.ui.return_to = if modal.is_menu() { None } else { return_to };
        if modal.is_menu() {
            self.tooltips.dismiss();
        }
        self.modal = Some(modal);
        self.ui.dirty = true;
        Ok(())
    }

    pub(super) fn close_modal(&mut self) {
        let was_covering = self.modal_covers_workspace();
        if self.modal.take().is_some() {
            self.ui.interact.cancel();
            self.ui.interact.focus = None;
            self.ui.native = None;
            self.ui.paste = None;
            if was_covering {
                if let Some((identity, lineage, session)) = self.ui.return_to.take()
                    && identity == self.controller.identity
                    && lineage == self.controller.account.source_lineage
                    && session == self.controller.account.selected
                {
                    self.ui.interact.focus = Some(ui::Field::Composer);
                }
                if self.controller.account.selected.is_none() {
                    self.show_chats = true;
                }
            }
            self.ui.dirty = true;
        }
    }

    fn apply_modal_action(&mut self, action: ui::ModalAction) {
        match action {
            ui::ModalAction::None => {}
            ui::ModalAction::Close => self.close_modal(),
            ui::ModalAction::Open(spec) => {
                let result = self.open_modal(spec);
                self.report(result);
            }
            ui::ModalAction::OpenOperation(op) => {
                let result = self.open_modal(ui::ModalSpec::Operation(op));
                self.report(result);
            }
            ui::ModalAction::FocusNative(field, id) => {
                self.ui.focus_native(&self.controller, field, id);
            }
            ui::ModalAction::RequestPaste(field) => {
                self.ui.request_paste(&self.controller, field, &mut self.services.platform);
            }
            ui::ModalAction::SaveImage { session, entry, path, name } => {
                self.begin_save(&session, &entry, path, name);
            }
        }
    }

    pub fn save(&mut self) -> Result<()> {
        self.sync_navigation();
        self.save_transcript()
    }

    pub fn tick(&mut self, dt: f32) -> bool {
        #[cfg(not(target_os = "android"))]
        let _scope = living_telemetry::scope!("ui", "app_tick");
        let started = self.trace_started();
        let visible = self.chat_visible();
        if let Err(error) = self.controller.viewing(visible) {
            self.controller.report_error(error);
        }
        let poll_started = self.trace_started();
        {
            #[cfg(not(target_os = "android"))]
            let _scope = living_telemetry::scope!("app_tick", "controller_poll");
            self.ui.dirty |= self.controller.poll();
        }
        let poll_us = poll_started.map_or(0, |s| s.elapsed().as_micros() as u64);
        if self.services.transfers.download_identity != self.controller.identity {
            self.services.transfers.download_identity = self.controller.identity.clone();
            self.services.transfers.export_errors.clear();
        }
        self.finish_exports();
        if let Some(text) = self.controller.copied.take().filter(|t| !t.is_empty()) {
            self.services.platform.push(PlatformAction::Copy(text));
            self.ui.dirty = true;
        }
        self.sync_navigation();
        if self.modal.is_none()
            && let Some(session) = self.controller.codex_login_required.take()
            && self.controller.account.selected.as_ref() == Some(&session)
        {
            let _ = self.open_modal(ui::ModalSpec::CodexLogin(Some(session)));
        }

        // Update workspace, code viewer, tooltips, notices, and active modal.
        self.code_tick(dt);
        self.update_workspace(dt);
        self.ui.dirty |= self.tooltips.update();
        self.sync_notice();
        if let Some(mut modal) = self.modal.take() {
            let action = modal.update(
                dt,
                self.ui.scale,
                self.ui.mobile,
                &mut self.controller,
                &mut self.ui.interact,
                &mut self.services.renderer,
                &mut self.services.platform,
            );
            self.modal = Some(modal);
            self.apply_modal_action(action);
        }

        self.update_timers();
        self.ui.interact.prune_ripples();
        let waiting = self
            .ui
            .interact
            .pressed
            .is_some_and(|p| p.touch && !p.dragged && p.started.elapsed().as_millis() < 450);
        let wants_redraw =
            std::mem::take(&mut self.ui.dirty) || std::mem::take(&mut self.ui.interact.dirty) || waiting;
        if let (Some(trace), Some(started)) = (&mut self.services.renderer.trace, started) {
            trace.tick(wants_redraw, self.ui.window_focused, self.ui.visible, poll_us, started);
        }
        wants_redraw
    }

    fn update_timers(&mut self) {
        let modal_open = self.modal_covers_workspace();
        let menu_open = self.modal.as_ref().is_some_and(ui::Modal::is_menu);
        let codex_active = self.modal.as_ref().is_some_and(ui::Modal::codex_active);
        let visible = self.chat_visible();

        // Refresh the selected Codex account periodically, even with its card closed.
        // The account view bounds requests to five minutes (30s after failure).
        if visible && self.ui.visible {
            match self.controller.refresh_codex_usage() {
                Ok(sent) => self.ui.dirty |= sent,
                Err(error) => self.controller.report_error(error),
            }
        }
        if visible
            && self.tooltips.usage.region.width > 0.
            && (self.tooltips.usage.progress > 0. || self.tooltips.usage.pinned)
            && let Some(view) = self
                .controller
                .account
                .selected
                .as_ref()
                .and_then(|id| self.controller.account.sessions.iter().find(|s| &s.id == id))
                .and_then(|s| s.model.as_ref())
                .and_then(|m| self.controller.usage_for_provider(&m.provider))
        {
            let quota = view.content(self.controller.epoch.is_some());
            if !self.tooltips.usage.content.text.ends_with(&quota.text) {
                self.ui.dirty = true;
            }
        }
        if self.ui.visible
            && self.tooltips.info.progress > 0.
            && self.tooltips.info.region.width > 0.
            && let Info::CacheTtl(id) = &self.tooltips.target
            && let Some(session) = self.controller.account.sessions.iter().find(|s| &s.id == id)
        {
            self.ui.dirty |= self.tooltips.info.content != self.controller.cache_ttl(session).details();
        }
        if modal_open {
            self.tooltips.dismiss();
        }
        let now = Instant::now();
        let dot_color = self.controller.health.color(now);
        self.ui.dirty |= self.services.dot_color != dot_color;
        self.services.dot_color = dot_color;
        let card_visible = self.ui.visible
            && self.tooltips.target == Info::Connection
            && self.tooltips.info.progress > 0.
            && self.tooltips.info.region.width > 0.
            && !modal_open
            && !menu_open;
        let counter_bucket = card_visible
            .then(|| self.controller.health.counter(now))
            .flatten()
            .map(|(_, ms)| ms / COUNTER_REFRESH.as_millis());
        let next_wake = if !self.ui.visible || modal_open {
            None
        } else if card_visible && counter_bucket.is_some() {
            Some(COUNTER_REFRESH)
        } else {
            self.controller.health.next_color_wake(now)
        };
        let indeterminate = self.ui.visible
            && !modal_open
            && (!self.ui.mobile || !self.show_chats || self.attachments.show)
            && (self.controller.downloads.values().any(|d| !d.status.done && d.status.total == 0)
                || !self.services.transfers.saving_downloads.is_empty());
        let progress_bucket = indeterminate
            .then(|| now.duration_since(self.services.transfers.progress_clock).as_millis() / 80);
        self.ui.dirty |= self.services.transfers.progress_bucket != progress_bucket;
        self.services.transfers.progress_bucket = progress_bucket;
        let next_wake = if indeterminate {
            Some(next_wake.map_or(Duration::from_millis(80), |d| d.min(Duration::from_millis(80))))
        } else {
            next_wake
        };
        let timed_tooltip = self.ui.visible
            && !modal_open
            && !menu_open
            && (self.tooltips.usage.progress > 0. && self.tooltips.usage.region.width > 0.
                || self.tooltips.info.progress > 0.
                    && self.tooltips.info.region.width > 0.
                    && matches!(self.tooltips.target, Info::CacheTtl(_)));
        let next_wake = if timed_tooltip {
            Some(next_wake.map_or(Duration::from_secs(1), |d| d.min(Duration::from_secs(1))))
        } else {
            next_wake
        };
        let next_wake = match (next_wake, self.notice.remaining(now)) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let next_wake = if self.ui.visible && codex_active {
            Some(next_wake.map_or(Duration::from_secs(1), |d| d.min(Duration::from_secs(1))))
        } else {
            next_wake
        };
        self.services.wake.sync(next_wake);
        self.ui.dirty |= self.services.counter_bucket != counter_bucket;
        self.services.counter_bucket = counter_bucket;
    }

    #[cfg(windows)]
    pub fn enable_desktop_diagnostics(&mut self, ctx: &Ctx) {
        if self.services.renderer.trace.is_none()
            && std::env::var_os("TAU_RENDER_TRACE").is_none_or(|value| value != "off")
        {
            self.services.renderer.trace = Some(crate::render::trace::Trace::normal(
                self.controller.store.root.join("diagnostics"),
                &ctx.device,
                ctx.surface_format,
            ));
        }
    }
    pub(crate) fn trace_started(&self) -> Option<crate::render::trace::Stamp> {
        self.services.renderer.trace.as_ref().map(|_| crate::render::trace::Stamp::now())
    }
    #[cfg(not(target_os = "android"))]
    pub(crate) fn trace_stage(
        &mut self,
        stage: crate::render::trace::Stage,
        frame: u64,
        started: Option<crate::render::trace::Stamp>,
    ) {
        if let (Some(trace), Some(started)) = (&mut self.services.renderer.trace, started) {
            trace.stage(stage, frame, started, (self.ui.dirty, self.ui.window_focused, self.ui.visible));
        }
    }
    #[cfg(not(target_os = "android"))]
    pub(crate) fn trace_wakes(&mut self, received: u64, posted: u64) {
        if let Some(trace) = &mut self.services.renderer.trace {
            trace.wakes(received, posted);
        }
    }
    #[cfg(not(target_os = "android"))]
    pub fn save_render_trace(&mut self) -> bool {
        let Some(trace) = &self.services.renderer.trace else { return false; };
        match trace.save() {
            Ok(path) => {
                self.controller.notice = Some(format!("Rendering diagnostics saved to {}", path.display()).into())
            }
            Err(error) => {
                self.controller.report_error(anyhow::anyhow!("Could not save rendering diagnostics: {error}"))
            }
        }
        self.ui.dirty = true;
        true
    }

    pub fn frame(&mut self, ctx: &Ctx, view: &wgpu::TextureView) {
        #[cfg(not(target_os = "android"))]
        let scene_scope = living_telemetry::scope!("frame", "scene");
        self.sync_navigation();
        self.services.renderer.clear_scenes();
        let bounds = self.ui.bounds();
        let mut layer = Layer::default();
        layer.rect(bounds, color(0x0e141b));

        // 1. Workspace
        self.paint_workspace(&mut layer, bounds);

        // 2. Sync tooltip anchor regions from freshly painted workspace geometry, then paint tooltips
        self.tooltips.usage.region = self.composer.usage_rect;
        self.tooltips.usage.content = self.composer.usage.clone();
        if self.tooltips.info.progress > 0. || self.tooltips.info.pinned {
            let anchor = self
                .sidebar
                .hints
                .iter()
                .chain(&self.transcript.hints)
                .chain(&self.attachments.hints)
                .find(|(_, info)| self.tooltips.target.same_anchor(info))
                .cloned();
            if let Some((rect, info)) = anchor {
                self.tooltips.target = info;
                self.tooltips.info.region = rect;
            } else {
                self.tooltips.info.region = Rect::new(0., 0., 0., 0.);
            }
        }
        self.tooltips.paint(&self.controller, &mut self.services.renderer, &mut layer, bounds, self.ui.scale);

        // 3. Notice banner
        self.paint_notice(&mut layer, bounds);

        // 4. Active modal or context menu
        if let Some(modal) = &mut self.modal {
            modal.paint(
                &self.controller,
                &mut self.services.renderer,
                &mut self.ui.interact,
                &mut layer,
                bounds,
                self.ui.scale,
                self.ui.mobile,
            );
        }
        if self.ui.interact.dirty {
            self.ui.dirty = true;
        }

        #[cfg(not(target_os = "android"))]
        drop(scene_scope);
        #[cfg(not(target_os = "android"))]
        let render_scope = living_telemetry::scope!("frame", "renderer");
        self.services.renderer.draw(ctx, view, &[layer]);
        #[cfg(not(target_os = "android"))]
        drop(render_scope);
        if let Some(point) = self.ui.interact.hover {
            self.ui_event(ui::Event::Hover(Some(point)));
        }
    }

    fn ui_event(&mut self, event: ui::Event<'_>) -> bool {
        self.sync_navigation();
        if !matches!(event, ui::Event::Hover(_) | ui::Event::Move { .. } | ui::Event::Up { .. }) {
            self.ui.input_serial = self.ui.input_serial.wrapping_add(1);
        }
        if let ui::Event::Down { pointer, .. } | ui::Event::Move { pointer, .. } | ui::Event::Up { pointer, .. } = event
            && self.ui.interact.pressed.is_some_and(|p| p.pointer != pointer)
        {
            return true;
        }

        let old_focus = self.ui.interact.focus;
        let old_hovered = self.ui.interact.hovered;
        if let ui::Event::Hover(point) = event {
            self.ui.interact.hover = point;
            self.ui.interact.hovered = None;
            self.ui.hint = None;
        }
        let bounds = self.ui.bounds();

        // 1. Opaque modal gate: when a modal or menu is open, workspace never sees the event.
        if let Some(mut modal) = self.modal.take() {
            let action = modal.route(
                &mut self.controller,
                &mut self.services.renderer,
                &mut self.ui.interact,
                &mut self.services.platform,
                bounds,
                self.ui.scale,
                self.ui.mobile,
                self.ui.pointer_shift,
                self.ui.input_serial,
                &event,
            );
            self.modal = Some(modal);
            if old_focus != self.ui.interact.focus {
                if let Some(old) = old_focus
                    && let Some(ed) = self.editor_for(old)
                {
                    ed.preedit(String::new(), None);
                }
                if !self.ui.native.as_ref().is_some_and(|e| Some(e.field) == self.ui.interact.focus) {
                    self.ui.native = None;
                }
                self.ui.paste = None;
            }
            if let ui::Event::Up { pointer, .. } = event
                && self.ui.interact.pressed.is_some_and(|p| p.pointer == pointer)
            {
                self.ui.interact.pressed = None;
            }
            self.ui.dirty |= self.ui.interact.hovered != old_hovered || std::mem::take(&mut self.ui.interact.dirty);
            self.apply_modal_action(action);
            self.sync_navigation();
            return true;
        }

        // 2. Notice banner, tooltips, workspace (front-to-back)
        let mut handled = self.route_notice(bounds, &event);
        if !handled {
            handled = self.tooltips.route(&event);
        }
        if !handled {
            if let ui::Event::Down { point, .. } = event {
                let on_usage = contains(self.composer.usage_rect, point);
                let on_info = contains(self.tooltips.info.region, point);
                if self.tooltips.usage.pinned && !on_usage {
                    self.tooltips.usage.dismiss();
                    self.ui.dirty = true;
                }
                if self.tooltips.info.pinned && !on_info {
                    self.tooltips.info.dismiss();
                    self.ui.dirty = true;
                }
            }
            handled = self.route_workspace(bounds, &event);
        }

        if let ui::Event::Hover(point) = event {
            let over_usage = point.is_some_and(|p| contains(self.composer.usage_rect, p));
            self.tooltips.usage.hover(over_usage);
            if let Some(hint) = self.ui.hint.clone() {
                self.tooltips.hint(Some(&hint));
            } else if !point.is_some_and(|p| self.tooltips.info.contains(p)) {
                self.tooltips.info.hover(false);
            }
        }

        if old_focus != self.ui.interact.focus {
            if let Some(old) = old_focus
                && let Some(ed) = self.editor_for(old)
            {
                ed.preedit(String::new(), None);
            }
            if !self.ui.native.as_ref().is_some_and(|e| Some(e.field) == self.ui.interact.focus) {
                self.ui.native = None;
            }
            self.ui.paste = None;
        }
        if let ui::Event::Up { pointer, .. } = event
            && self.ui.interact.pressed.is_some_and(|p| p.pointer == pointer)
        {
            self.ui.interact.pressed = None;
        }
        self.ui.dirty |= self.ui.interact.hovered != old_hovered || std::mem::take(&mut self.ui.interact.dirty);
        if handled {
            self.sync_navigation();
        }
        handled
    }

    pub fn press(&mut self, id: u64, point: Vec2, touch: bool) {
        self.ui_event(ui::Event::Down { pointer: id, point, touch });
    }
    pub fn motion(&mut self, id: u64, point: Vec2) {
        self.ui_event(ui::Event::Move { pointer: id, point });
    }
    pub fn release(&mut self, id: u64, point: Vec2) {
        self.ui_event(ui::Event::Up { pointer: id, point });
    }
    pub fn key(&mut self, key: &str, ctrl: bool, shift: bool) {
        self.ui_event(ui::Event::Key { key, ctrl, shift });
    }
    pub fn input(&mut self, text: &str) {
        self.ui_event(ui::Event::Text(text));
    }
    pub fn back(&mut self) {
        self.ui_event(ui::Event::Back);
    }
    pub fn context_at(&mut self, point: Vec2) {
        self.ui_event(ui::Event::Context(point));
    }
    #[cfg(not(target_os = "android"))]
    pub fn hover(&mut self, point: Option<Vec2>) {
        self.ui_event(ui::Event::Hover(point));
    }
    #[cfg(not(target_os = "android"))]
    pub(crate) fn scroll(&mut self, amount: f32, horizontal: bool, point: Vec2, precise: bool) {
        self.ui_event(ui::Event::Wheel { amount, horizontal, point, precise });
    }
    #[cfg(not(target_os = "android"))]
    pub fn middle(&mut self, pressed: bool, point: Vec2) {
        self.ui_event(ui::Event::Middle { pressed, point });
    }
    #[cfg(not(target_os = "android"))]
    pub fn preedit(&mut self, text: String, cursor: Option<(usize, usize)>) {
        self.ui_event(ui::Event::Preedit(&text, cursor));
    }

    pub fn cancel_autoscroll(&mut self) -> bool {
        if self.transcript.autoscroll.take().is_some() {
            self.ui.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn cancel_pointer(&mut self) {
        if self.ui.native.is_none() {
            self.cancel_preedit();
        }
        self.cancel_workspace();
        self.tooltips.dismiss();
        if let Some(modal) = &mut self.modal {
            if modal.is_menu() {
                self.modal = None;
            } else {
                modal.cancel_pointer();
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    pub fn cursor(&self) -> chad::winit::cursor::CursorIcon {
        use chad::winit::cursor::CursorIcon as C;
        if self.modal.is_none()
            && let Some(auto) = &self.transcript.autoscroll
        {
            return if auto.speed(self.ui.scale) < 0. {
                C::NResize
            } else if auto.speed(self.ui.scale) > 0. {
                C::SResize
            } else {
                C::NsResize
            };
        }
        self.ui.interact.hovered.map_or(C::Default, |(_, cursor)| match cursor {
            ui::Cursor::Default => C::Default,
            ui::Cursor::Pointer => C::Pointer,
            ui::Cursor::Text => C::Text,
        })
    }

    pub(crate) fn preview_attachments(&mut self) {
        self.attachments.show = true;
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) fn preview_settings(&mut self, tab: ui::SettingsTab) {
        if tab == ui::SettingsTab::Daemon {
            self.controller.daemon_settings = Some(tau_net::settings::Settings::default());
        }
        let _ = self.open_modal(ui::ModalSpec::Settings(tab));
        if let Some(ui::Modal::Settings(s)) = &mut self.modal
            && tab == ui::SettingsTab::Daemon
        {
            s.daemon_waiting = true;
            self.controller.daemon_settings = Some(tau_net::settings::Settings::default());
        }
    }

    #[cfg(not(target_os = "android"))]
    pub fn preview_connection(&mut self, preview: ConnectionPreview) {
        let now = Instant::now();
        self.controller.health = crate::net::health::Health::default();
        if !matches!(preview, ConnectionPreview::Unconfigured) {
            self.controller.health.connected();
            for (ms, ago) in [(420, 8000), (123, 6000)] {
                self.controller.health.sent(now - Duration::from_millis(ago + ms));
                self.controller.health.reply(Duration::from_millis(ms), now - Duration::from_millis(ago));
            }
        }
        match preview {
            ConnectionPreview::Received => {
                self.controller.epoch = Some(1);
                self.controller.connection = "Connected".into();
                self.controller.health.sent(now - Duration::from_millis(1357));
                self.controller.health.reply(Duration::from_millis(123), now - Duration::from_millis(1234));
            }
            ConnectionPreview::Waiting => {
                self.controller.epoch = Some(1);
                self.controller.connection = "Connected".into();
                self.controller.health.sent(now - Duration::from_millis(4321));
            }
            ConnectionPreview::Disconnected => {
                self.controller.epoch = None;
                self.controller.connection = "Ping timed out".into();
                self.controller.health.attempt(2, now - Duration::from_millis(1234));
                self.controller.health.disconnected(false);
                self.controller.health.retry_scheduled(now + Duration::from_millis(766));
            }
            ConnectionPreview::Unconfigured => {
                self.controller.epoch = None;
                self.controller.connection = "Not connected".into();
            }
        }
        self.tooltips.target = Info::Connection;
        self.tooltips.info.pinned = true;
        self.tooltips.info.suppressed = false;
        self.tooltips.info.progress = 1.;
    }

    pub fn set_connection_visible(&mut self, visible: bool) {
        self.ui.visible = visible;
        if !visible {
            self.services.wake.sync(None);
            self.services.counter_bucket = None;
            self.code_tick(0.);
        }
    }

    pub fn resize(&mut self, size: (u32, u32), scale: f32, origin: Vec2) {
        if self.ui.size != size || self.ui.scale != scale || self.ui.origin != origin {
            if self.ui.size.0 != size.0 || self.ui.scale != scale || !self.ui.mobile {
                self.cancel_pointer();
            }
            if self.attachments.show && (self.ui.mobile || size.0 as f32 / scale < 1000.) {
                self.cancel_preedit();
                self.ui.interact.focus = None;
            }
            self.sidebar.revealed.clear();
            self.ui.size = size;
            self.ui.scale = scale;
            self.ui.origin = origin;
            self.ui.dirty = true;
        }
    }

    #[cfg(not(target_os = "android"))]
    pub fn needs_redraw(&self) -> bool {
        self.ui.dirty || self.ui.interact.dirty
    }

    pub fn actions(&mut self) -> Vec<PlatformAction> {
        std::mem::take(&mut self.services.platform)
    }

    pub fn report(&mut self, result: Result<()>) {
        if let Err(e) = result {
            self.controller.report_error(e);
        }
        self.ui.dirty = true;
    }

    pub(in crate::app) fn editor_ref(&self, field: ui::Field) -> Option<&Editor> {
        if let Some(modal) = &self.modal {
            return modal.editor_ref(field);
        }
        match field {
            ui::Field::Composer => Some(&self.composer.editor),
            ui::Field::CodeSearch => self.code.view.as_ref().and_then(|v| v.search.as_ref()),
            _ => None,
        }
    }

    pub(in crate::app) fn editor_for(&mut self, field: ui::Field) -> Option<&mut Editor> {
        if let Some(modal) = &mut self.modal {
            return modal.editor(field);
        }
        match field {
            ui::Field::Composer => Some(&mut self.composer.editor),
            ui::Field::CodeSearch => self.code.view.as_mut().and_then(|v| v.search.as_mut()),
            _ => None,
        }
    }

    pub fn cancel_preedit(&mut self) {
        if let Some(field) = self.ui.interact.focus
            && let Some(e) = self.editor_for(field)
            && e.composing()
        {
            e.preedit(String::new(), None);
            self.ui.dirty = true;
        }
    }

    pub fn ime_rect(&self) -> Option<Rect> {
        self.editor_ref(self.ui.interact.focus?)?.ime_rect(&self.services.renderer.text)
    }

    pub fn composing(&self) -> bool {
        self.ui.interact.focus.and_then(|f| self.editor_ref(f)).is_some_and(Editor::composing)
    }

    #[cfg(not(target_os = "android"))]
    pub fn can_paste_files(&mut self, token: u64) -> bool {
        let allowed = self.modal.is_none()
            && self.ui.paste.as_ref().is_some_and(|edit| {
                edit.matches(token, &self.controller) && edit.field == ui::Field::Composer
            });
        if allowed {
            self.ui.paste = None;
        }
        allowed
    }

    pub fn paste(&mut self, token: u64, value: String) {
        let Some(edit) = self.ui.paste.as_ref().filter(|edit| edit.matches(token, &self.controller)) else {
            return;
        };
        let field = edit.field;
        self.ui.paste = None;
        self.ui_event(ui::Event::PasteField { field, text: &value });
    }
}

pub(crate) fn literal(text: &str) -> String {
    use std::fmt::Write;
    let mut encoded = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii_punctuation() {
            write!(&mut encoded, "&#{};", c as u32).unwrap();
        } else {
            encoded.push(c);
        }
    }
    encoded
}

pub(crate) fn code(text: &str) -> String {
    let n = text.split(|c| c != '`').map(str::len).max().unwrap_or(0).max(2) + 1;
    let fence = "`".repeat(n);
    format!("{fence}\n{text}\n{fence}")
}

fn context_usage_display(usage: Option<ContextUsage>) -> (Option<f32>, Content) {
    use crate::tooltip::{ACCENT, DANGER, INK, WARNING};
    let mut content = Content::default();
    content.strong("Context", INK);
    let mut ratio = None;
    match usage {
        Some(ContextUsage { tokens: Some(used), context_window: Some(capacity), .. }) if capacity > 0 => {
            let used_ratio = used as f32 / capacity as f32;
            ratio = Some(used_ratio);
            let tint = if used_ratio >= 0.95 {
                DANGER
            } else if used_ratio >= 0.8 {
                WARNING
            } else {
                ACCENT
            };
            content
                .dim(" · ")
                .strong(format!("~{:.0}%", used_ratio * 100.), tint)
                .dim(" used")
                .line()
                .dim(format!("{} of {} tokens", count(used), count(capacity)));
        }
        Some(ContextUsage { tokens: Some(used), .. }) => {
            content
                .dim(" · ")
                .strong(format!("~{}", count(used)), ACCENT)
                .dim(" tokens used")
                .line()
                .dim("Capacity unknown");
        }
        Some(ContextUsage { context_window: Some(capacity), .. }) if capacity > 0 => {
            content.dim(" · usage unknown").line().dim(format!("Capacity: {} tokens", count(capacity)));
        }
        Some(_) => {
            content.dim(" · usage unknown").line().dim("Capacity unknown");
        }
        None => {
            content.dim(" · usage unavailable");
        }
    }
    (ratio, content)
}

fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/app_usage.rs"]
mod usage_tests;
