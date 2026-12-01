//! Transitional owner boundary: modals already run directly via paint + route;
//! workspace requests remain here until workspace panes migrate next.
use super::*;

impl App {
    pub(super) fn with_ui<R>(&mut self, run: impl FnOnce(&mut ui::RootWidget, &mut ui::Context<'_>) -> R) -> R {
        let Self { controller, root, ui, services, .. } = self;
        run(root, &mut ui::Context { model: controller, ui, services })
    }
    pub(super) fn open_modal(&mut self, spec: ui::ModalSpec) -> Result<()> {
        let was_covering = self.modal.as_ref().is_some_and(ui::Modal::covers_workspace);
        let return_to = self.ui.return_to.clone().or_else(|| {
            (!was_covering
                && !matches!(spec, ui::ModalSpec::Menu(_))
                && self.ui.focus == Some(self.root.workspace.chat.composer.field.control.target))
            .then(|| {
                (
                    self.controller.identity.clone(),
                    self.controller.account.source_lineage.clone(),
                    self.controller.account.selected.clone(),
                )
            })
        });
        self.cancel_preedit();
        self.interact.cancel();
        let modal = ui::Modal::open(spec, &mut self.controller, &mut self.interact)?;
        self.cancel_pointer();
        self.ui.native = None;
        self.ui.paste = None;
        self.modal_native = None;
        self.modal_paste = None;
        self.ui.focus = None;
        self.ui.return_to = if modal.is_menu() { None } else { return_to };
        if modal.is_menu() {
            self.root.tooltips.dismiss();
        }
        self.ui.menu_chat = modal.menu_chat().map(str::to_owned);
        self.ui.menu_section = modal.menu_section().map(str::to_owned);
        self.ui.covered = modal.covers_workspace();
        self.modal = Some(modal);
        self.ui.dirty = true;
        Ok(())
    }
    pub(super) fn close_modal(&mut self) {
        let was_covering = self.modal.as_ref().is_some_and(ui::Modal::covers_workspace);
        if self.modal.take().is_some() {
            self.interact.cancel();
            self.interact.focus = None;
            self.modal_native = None;
            self.modal_paste = None;
            self.ui.menu_chat = None;
            self.ui.menu_section = None;
            self.ui.covered = false;
            if was_covering {
                if let Some((identity, lineage, session)) = self.ui.return_to.take()
                    && identity == self.controller.identity
                    && lineage == self.controller.account.source_lineage
                    && session == self.controller.account.selected
                {
                    self.ui.focus = Some(self.root.workspace.chat.composer.field.control.target);
                }
                if self.controller.account.selected.is_none() {
                    self.root.workspace.show_chats = true;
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
                if let Err(error) = self.open_modal(spec) {
                    self.report(Err(error));
                }
            }
            ui::ModalAction::OpenOperation(op) => {
                if let Err(error) = self.open_modal(ui::ModalSpec::Operation(op)) {
                    self.report(Err(error));
                }
            }
            ui::ModalAction::FocusNative(field, id) => {
                self.modal_native = Some((field, id, self.controller.identity.clone(), self.controller.account.source_lineage.clone()));
                self.ui.input_request += 1;
            }
            ui::ModalAction::RequestPaste(field) => {
                self.ui.input_request += 1;
                let token = self.ui.input_request;
                self.modal_paste = Some((field, token, self.controller.identity.clone(), self.controller.account.source_lineage.clone()));
                self.services.platform.push(PlatformAction::Paste { token });
            }
            ui::ModalAction::SaveImage { session, entry, path, name } => {
                self.with_ui(|_, cx| cx.begin_save(&session, &entry, path, name));
            }
        }
    }
    pub(super) fn update_widgets(&mut self, dt: f32) {
        self.sync_navigation();
        if self.modal.is_none()
            && let Some(session) = self.controller.codex_login_required.take()
            && self.controller.account.selected.as_ref() == Some(&session)
        {
            let _ = self.open_modal(ui::ModalSpec::CodexLogin(Some(session)));
        }
        self.reconcile_targets();
        self.ui.covered = self.modal.as_ref().is_some_and(ui::Modal::covers_workspace);
        self.ui.composing = self.composing();
        {
            #[cfg(not(target_os = "android"))]
            let _scope = living_telemetry::scope!("widgets", "root_update");
            self.with_ui(|root, cx| root.update(dt, cx));
        }
        if let Some(modal) = &mut self.modal {
            let action = modal.update(
                dt,
                self.ui.scale,
                self.ui.mobile,
                &mut self.controller,
                &mut self.interact,
                &mut self.services.renderer,
                &mut self.services.platform,
            );
            self.apply_modal_action(action);
        }
        if let Err(error) = self.finish_ui_requests() { self.report(Err(error)); }
        self.reconcile_targets();
    }
    pub(super) fn ui_event(&mut self, event: ui::Event<'_>) -> bool {
        self.sync_navigation();
        if !matches!(event, ui::Event::Hover(_) | ui::Event::Move { .. } | ui::Event::Up { .. }) {
            self.ui.input_serial = self.ui.input_serial.wrapping_add(1);
        }
        // Opaque modal gate: when a modal or menu is open, workspace never sees the event.
        if let Some(modal) = &mut self.modal {
            if let ui::Event::Down { pointer, .. } | ui::Event::Move { pointer, .. } | ui::Event::Up { pointer, .. } = event
                && self.interact.pressed.is_some_and(|p| p.pointer != pointer)
            {
                return true;
            }
            let old_focus = self.interact.focus;
            let old_hovered = self.interact.hovered;
            if let ui::Event::Hover(point) = event {
                self.ui.hover = point;
                self.interact.hover = point;
                self.interact.hovered = None;
            }
            let bounds = self.ui.bounds();
            let action = modal.route(
                &mut self.controller,
                &mut self.services.renderer,
                &mut self.interact,
                &mut self.services.platform,
                bounds,
                self.ui.scale,
                self.ui.mobile,
                self.ui.pointer_shift,
                self.ui.input_serial,
                &event,
            );
            if old_focus != self.interact.focus {
                if let Some(old) = old_focus
                    && let Some(ed) = modal.editor(old)
                {
                    ed.preedit(String::new(), None);
                }
                if !self.modal_native.as_ref().is_some_and(|(f, ..)| Some(*f) == self.interact.focus) {
                    self.modal_native = None;
                }
                self.modal_paste = None;
            }
            if let ui::Event::Up { pointer, .. } = event
                && self.interact.pressed.is_some_and(|p| p.pointer == pointer)
            {
                self.interact.pressed = None;
            }
            self.ui.dirty |= self.interact.hovered != old_hovered || std::mem::take(&mut self.interact.dirty);
            self.apply_modal_action(action);
            self.sync_navigation();
            return true;
        }

        self.reconcile_targets();
        if let ui::Event::Down { pointer, .. } | ui::Event::Move { pointer, .. } | ui::Event::Up { pointer, .. } = event
            && self.ui.capture.is_some_and(|capture| capture.pointer != pointer)
        {
            return true;
        }
        self.ui.covered = false;
        self.ui.composing = self.composing();
        let old_focus = self.ui.focus;
        let old_hot = self.ui.hot;
        if let ui::Event::Hover(point) = event {
            self.ui.hover = point;
            self.ui.hot = None;
            self.ui.hint = None;
        }
        let handled = self.with_ui(|root, cx| root.handle_event(&event, cx));
        if old_focus != self.ui.focus {
            if let Some(field) = self.root.editor(old_focus) {
                field.editor.preedit(String::new(), None);
            }
            if !self.ui.native.as_ref().is_some_and(|input| Some(input.target) == self.ui.focus) {
                self.ui.native = None;
            }
            self.ui.paste = None;
        }
        self.ui.dirty |= self.ui.hot != old_hot;
        if let Err(error) = self.finish_ui_requests() {
            self.report(Err(error));
        }
        if handled {
            self.sync_navigation();
        }
        if let ui::Event::Up { pointer, .. } = event
            && self.ui.capture.is_some_and(|c| c.pointer == pointer)
        {
            self.ui.capture = None;
        }
        self.reconcile_targets();
        handled
    }
    pub(super) fn reconcile_targets(&mut self) {
        let owns = |target| self.root.owns(target, &self.controller, &self.ui);
        let focus = self.ui.focus.filter(|t| owns(*t));
        let capture = self.ui.capture.filter(|c| owns(c.target));
        let hot = self.ui.hot.filter(|(t, _)| owns(*t));
        let native = self.ui.native.as_ref().is_none_or(|e| owns(e.target));
        let paste = self.ui.paste.as_ref().is_none_or(|e| owns(e.target));
        if self.ui.focus != focus {
            self.cancel_preedit();
            self.ui.dirty = true;
        }
        if self.ui.capture.is_some() && capture.is_none() {
            self.with_ui(|root, cx| root.workspace.cancel(cx));
        }
        self.ui.focus = focus;
        self.ui.capture = capture;
        self.ui.hot = hot;
        if !native {
            self.ui.native = None;
        }
        if !paste {
            self.ui.paste = None;
        }
    }
    pub(super) fn finish_ui_requests(&mut self) -> Result<()> {
        let mut failure = None;
        let mut structural = false;
        while let Some(request) = self.ui.requests.pop_front() {
            structural = true;
            let result = match request {
                ui::Request::Modal(spec) => self.open_modal(spec),
                ui::Request::Select(id) => self.with_ui(|root, cx| root.workspace.navigate_chat(&id, cx)),
                ui::Request::Project(id) => self.with_ui(|root, cx| root.workspace.navigate_project(&id, cx)),
                ui::Request::NewChat => self.with_ui(|root, cx| root.workspace.new_chat(cx)),
                ui::Request::Attachments(show) => self.with_ui(|root, cx| root.workspace.attachments(show, cx)),
                ui::Request::Back => {
                    self.with_ui(|root, cx| root.workspace.back(cx));
                    Ok(())
                }
                ui::Request::Files => self.with_ui(|root, cx| root.workspace.files(cx)),
                ui::Request::Tip { info, rect } => {
                    self.root.tooltips.pin(info, rect);
                    Ok(())
                }
                ui::Request::Download(target) => {
                    self.controller.notice = None;
                    self.open_download_notice(target)
                }
            };
            if let Err(error) = result {
                if failure.is_none() {
                    failure = Some(error);
                }
            }
        }
        self.ui.menu_chat = self.modal.as_ref().and_then(|m| m.menu_chat().map(str::to_owned));
        self.ui.menu_section = self.modal.as_ref().and_then(|m| m.menu_section().map(str::to_owned));
        self.ui.covered = self.modal.as_ref().is_some_and(ui::Modal::covers_workspace);
        if structural {
            self.with_ui(|root, cx| {
                root.workspace.chat.code.code_tick(0., cx);
                root.workspace.chat.composer.bind(cx);
            });
        }
        failure.map_or(Ok(()), Err)
    }
}
