//! Top-level workspace layout, navigation, update, paint, and routing.
use super::{Event, Field};
use crate::{
    app::{App, PlatformAction, code_view::Choice as CodeChoice},
    notice::DownloadTarget,
    render::{Layer, color, intersect},
};
use sanscale::Rect;
use std::collections::BTreeSet;

pub(in crate::app) struct Navigation {
    pub identity: String,
    pub lineage: Option<String>,
    pub session: Option<String>,
}
impl Navigation {
    pub fn from_model(model: &crate::controller::Controller) -> Self {
        Self {
            identity: model.identity.clone(),
            lineage: model.account.source_lineage.clone(),
            session: model.account.selected.clone(),
        }
    }
}

pub(super) struct WorkspaceLayout {
    pub sidebar: Option<Rect>,
    pub chat: Option<Rect>,
    pub attachments: Option<Rect>,
}

impl App {
    pub(super) fn workspace_layout(&self, b: Rect) -> WorkspaceLayout {
        let s = self.ui.scale;
        let wide = b.width / s >= 760.;
        let sidebar_w = if wide { 300. * s } else { b.width };
        let side = self.attachments.show && !self.ui.mobile && b.width / s >= 1000.;
        let screen = self.attachments.show && !side;
        let files_w = if side { 320. * s } else { 0. };
        WorkspaceLayout {
            sidebar: (!screen && (wide || self.show_chats)).then_some(Rect::new(b.x, b.y, sidebar_w, b.height)),
            chat: (!screen && (wide || !self.show_chats)).then_some(if wide {
                Rect::new(b.x + sidebar_w, b.y, b.width - sidebar_w - files_w, b.height)
            } else {
                b
            }),
            attachments: self.attachments.show.then_some(if side {
                Rect::new(b.x + b.width - files_w, b.y, files_w, b.height)
            } else {
                b
            }),
        }
    }

    pub(in crate::app) fn chat_visible(&self) -> bool {
        self.ui.window_focused
            && !self.modal.as_ref().is_some_and(super::Modal::covers_workspace)
            && self.workspace_layout(self.ui.bounds()).chat.is_some()
            && self.code.view.is_none()
    }

    fn show_composer_in_code(&self) -> bool {
        self.code.view.as_ref().is_none_or(|v| {
            v.search.is_none()
                && v.document.is_some()
                && (v.selection.is_some() || self.ui.interact.focus == Some(Field::Composer))
        })
    }

    fn chat_rects(&mut self, chat_bounds: Rect) -> (Rect, Rect, f32) {
        let s = self.ui.scale;
        let header_h = 57. * s;
        let bottom = if let Some(session) = self.controller.account.selected.clone().filter(|id| self.controller.chats.contains_key(id)) {
            self.composer.geometry(&self.controller, &mut self.services.renderer, self.ui.mobile, s, chat_bounds, &session).4
        } else {
            chat_bounds.y + chat_bounds.height
        };
        let header = Rect::new(chat_bounds.x, chat_bounds.y, chat_bounds.width, header_h);
        let transcript = Rect::new(chat_bounds.x, chat_bounds.y + header_h, chat_bounds.width, (bottom - chat_bounds.y - header_h).max(1.));
        (header, transcript, bottom)
    }

    pub(super) fn navigate_chat(&mut self, id: &str) -> anyhow::Result<()> {
        self.save_transcript()?;
        let same = self.controller.account.selected.as_deref() == Some(id);
        let topic = self
            .controller
            .account
            .sessions
            .iter()
            .find(|s| s.id == id)
            .is_none_or(|s| s.project_id == self.controller.account.selected_project);
        if !same || !topic {
            self.controller.select(id)?;
        }
        self.close_code();
        self.sync_navigation();
        self.show_chats = false;
        self.ui.interact.focus = Some(Field::Composer);
        Ok(())
    }

    pub(super) fn navigate_project(&mut self, id: &str) -> anyhow::Result<()> {
        if self.controller.account.selected_project == id
            && self
                .controller
                .account
                .selected
                .as_ref()
                .is_some_and(|chat| self.controller.account.sessions.iter().any(|s| &s.id == chat && s.project_id == id))
        {
            return Ok(());
        }
        self.save_transcript()?;
        self.controller.select_project(id, self.ui.size.0 as f32 / self.ui.scale >= 760.)?;
        self.sync_navigation();
        self.sidebar.scroll.value = 0.;
        self.show_chats = self.controller.account.selected.is_none();
        self.ui.interact.focus = None;
        Ok(())
    }

    pub(super) fn new_chat(&mut self) -> anyhow::Result<()> {
        self.save_transcript()?;
        self.controller.new_chat()?;
        self.sync_navigation();
        self.show_chats = false;
        self.ui.interact.focus = Some(Field::Composer);
        Ok(())
    }

    pub(super) fn open_download_notice(&mut self, target: DownloadTarget) -> anyhow::Result<()> {
        anyhow::ensure!(
            target.matches_source(&self.controller.identity, self.controller.account.source_lineage.as_deref()),
            "This download belongs to a different account or source history."
        );
        anyhow::ensure!(
            self.controller.account.sessions.iter().any(|s| s.id == target.session)
                && !self.controller.account.missing_chats.contains(&target.session),
            "The chat for this download is no longer available."
        );
        self.navigate_chat(&target.session)?;
        self.cancel_workspace();
        self.ui.interact.focus = None;
        self.show_chats = false;
        self.attachments.show = false;
        self.sidebar.scroll.value = 0.;
        self.jump_to_download(target.entry);
        self.close_modal();
        Ok(())
    }

    pub(super) fn open_files(&mut self) -> anyhow::Result<()> {
        self.save_transcript()?;
        self.cancel_workspace();
        self.code_action(CodeChoice::Files)?;
        self.show_chats = false;
        self.attachments.show = false;
        Ok(())
    }

    pub(super) fn set_attachments(&mut self, show: bool) -> anyhow::Result<()> {
        self.save_transcript()?;
        self.cancel_workspace();
        self.close_code();
        self.ui.interact.focus = None;
        self.ui.native = None;
        self.ui.paste = None;
        self.attachments.show = show;
        self.show_chats = false;
        if !show {
            self.attachments.interests.clear();
            self.attachments.hints.clear();
        }
        Ok(())
    }

    pub(super) fn go_back(&mut self) {
        self.cancel_download_jump();
        self.ui.interact.focus = None;
        self.ui.native = None;
        self.ui.paste = None;
        if self.code.view.is_some() {
            self.code_back();
        } else if self.attachments.show {
            self.attachments.show = false;
            self.cancel_workspace();
        } else if !self.show_chats && self.ui.size.0 as f32 / self.ui.scale < 760. {
            self.show_chats = true;
            self.cancel_workspace();
        } else {
            self.services.platform.push(PlatformAction::Background);
        }
        self.ui.dirty = true;
    }

    pub(in crate::app) fn cancel_workspace(&mut self) {
        self.transcript.cancel();
        self.composer.editor.stop_scrolling();
        self.sidebar.scroll.stop();
        self.sidebar.projects_scroll.stop();
        self.attachments.scroll.stop();
        self.cancel_code_pointer();
        self.ui.cancel();
    }

    pub(super) fn send_prompt(&mut self) -> anyhow::Result<()> {
        if let Some(code) = &self.code.view {
            anyhow::ensure!(
                code.selection.is_some() && code.error.is_none(),
                "Select current lines again before sending this code comment"
            );
        }
        if self.composer.editor.composing() {
            self.composer.editor.preedit(String::new(), None);
        }
        if self.code.view.is_some() {
            self.code_reference(false);
            self.composer.bind(&self.controller, &mut self.ui);
        }
        self.controller.send_prompt()?;
        let draft = self.controller.selected().map(|c| c.local.draft.clone()).unwrap_or_default();
        self.composer.replace(draft, &mut self.ui);
        self.tail_transcript();
        if let Some(code) = &mut self.code.view {
            code.sent();
        }
        Ok(())
    }

    pub(in crate::app) fn update_workspace(&mut self, dt: f32) {
        let bounds = self.ui.bounds();
        let layout = self.workspace_layout(bounds);
        if let Some(sb) = layout.sidebar {
            self.update_sidebar(dt, sb);
        }
        if let Some(chat_b) = layout.chat {
            if self.code.view.is_some() {
                self.update_code(dt);
                if self.show_composer_in_code() {
                    self.update_composer(dt);
                }
            } else {
                let (header_b, tr_b, _) = self.chat_rects(chat_b);
                self.update_header(header_b);
                self.update_transcript(dt, tr_b);
                self.update_composer(dt);
            }
        }
        if layout.attachments.is_some() {
            self.update_attachments(dt);
        }
    }

    pub(in crate::app) fn paint_workspace(&mut self, layer: &mut Layer, bounds: Rect) {
        self.sync_navigation();
        self.composer.hide();
        self.transcript.hide();
        self.attachments.interests.clear();
        self.attachments.hints.clear();
        let layout = self.workspace_layout(bounds);

        if let Some(sb) = layout.sidebar {
            let clip = intersect(bounds, sb);
            layer.with_clip(clip, |layer| self.paint_sidebar(layer, sb));
        }
        if let Some(chat_b) = layout.chat {
            let clip = intersect(bounds, chat_b);
            layer.with_clip(clip, |layer| {
                if self.controller.account.selected.as_ref().is_none_or(|s| !self.controller.chats.contains_key(s)) {
                    let s = self.ui.scale;
                    self.services.renderer.label(
                        layer,
                        "Select a chat",
                        Rect::new(chat_b.x + 32. * s, chat_b.y + 40. * s, chat_b.width - 64. * s, 50. * s),
                        24. * s,
                        color(0x82909f),
                        false,
                    );
                    return;
                }
                let (header_b, tr_b, bottom) = self.chat_rects(chat_b);
                let show_composer = self.show_composer_in_code();
                self.code.composer_bottom = show_composer.then_some(bottom);
                if self.code.view.is_some() {
                    self.paint_code(layer, chat_b);
                    if show_composer {
                        self.paint_composer(layer, chat_b);
                    }
                } else {
                    layer.with_clip(intersect(clip, tr_b), |layer| self.paint_transcript(layer, tr_b));
                    layer.with_clip(intersect(clip, header_b), |layer| self.paint_header(layer, header_b));
                    self.paint_composer(layer, chat_b);
                }
            });
        }
        if let Some(att_b) = layout.attachments {
            let clip = intersect(bounds, att_b);
            layer.with_clip(clip, |layer| self.paint_attachments(layer, att_b));
        }

        // Sync viewport hydration with controller
        let mut visible = self.transcript.interests.clone();
        visible.extend(self.attachments.interests.iter().cloned());
        let window = if layout.chat.is_some() { self.transcript.window.clone() } else { self.attachments.interests.clone() };
        let revision = self.controller.selected().map(|chat| chat.feed.revision);
        if (layout.chat.is_some() || layout.attachments.is_some()) && self.code.view.is_none() {
            if let Some(session) = self.controller.account.selected.clone() {
                self.controller.viewport(&session, window, visible);
            }
        } else if let Some(session) = self.controller.account.selected.clone() {
            self.controller.viewport(&session, BTreeSet::new(), BTreeSet::new());
        }
        self.ui.dirty |= revision != self.controller.selected().map(|chat| chat.feed.revision);
    }

    pub(in crate::app) fn route_workspace(&mut self, bounds: Rect, event: &Event<'_>) -> bool {
        let layout = self.workspace_layout(bounds);
        let mut handled = false;
        // Front-to-back order: attachments -> chat -> sidebar
        if let Some(att_b) = layout.attachments {
            handled = self.route_attachments(att_b, event);
        }
        if !handled && let Some(chat_b) = layout.chat {
            if !self.composing() && matches!(event, Event::Key { key: "Space" | " ", ctrl: true, .. }) {
                handled = self.route_code(chat_b, event);
            } else if self.controller.selected().is_some() {
                let (header_b, tr_b, _) = self.chat_rects(chat_b);
                let show_composer = self.show_composer_in_code();
                if show_composer {
                    handled = self.route_composer(chat_b, event);
                }
                if !handled {
                    if self.code.view.is_some() {
                        handled = self.route_code(chat_b, event);
                    } else {
                        handled = self.route_header(header_b, event) || self.route_transcript(tr_b, event);
                    }
                }
            }
        }
        if !handled && let Some(sb) = layout.sidebar {
            handled = self.route_sidebar(sb, event);
        }
        if self.code.view.is_some() {
            self.show_chats = false;
            self.attachments.show = false;
        }
        if handled {
            return true;
        }
        match *event {
            Event::Back => {
                self.go_back();
                true
            }
            Event::Key { key: "Escape", .. } => {
                if self.attachments.show {
                    self.go_back();
                } else if let Some(session_id) = self.controller.account.selected.clone() {
                    let result = self.controller.control(tau_net::ClientCommand::Abort { session_id });
                    self.report(result);
                }
                true
            }
            Event::Key { key: "v" | "V", ctrl: true, .. }
                if layout.chat.is_some() && self.controller.selected().is_some() && self.show_composer_in_code() =>
            {
                self.ui.interact.focus = Some(Field::Composer);
                self.route_composer(layout.chat.unwrap(), event)
            }
            _ => false,
        }
    }
}
