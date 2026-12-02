use super::kit::{ButtonHit, ButtonStyle, context_hit, held_hit, key_pair, paint_button, route_buttons};
use super::{Event, Menu, ModalSpec};
use crate::{
    app::App,
    icons::Icon,
    render::{Layer, color},
};
use sanscale::Rect;
use tau_net::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Choice {
    Title,
    Back,
    Attachments,
    Files,
    Abort,
    Resume(Option<String>),
}

struct HeaderLayout {
    title_rect: Rect,
    hits: Vec<(ButtonHit<Choice>, Option<(Icon, f32)>, &'static str, ButtonStyle)>,
}

fn layout_header(app: &App, bounds: Rect) -> Option<(String, HeaderLayout)> {
    let session = app.controller.account.selected.clone()?;
    if !app.controller.chats.contains_key(&session) {
        return None;
    }
    let s = app.ui.scale;
    let wide = app.ui.size.0 as f32 / s >= 760.;
    let header = Rect::new(bounds.x, bounds.y, bounds.width, 56. * s);
    let summary = app.controller.account.sessions.iter().find(|s| s.id == session);
    let running = summary.is_some_and(|s| s.status == SessionStatus::Running);
    let queue = &app.controller.chats[&session].feed.queue;
    let paused = queue.paused;
    let connected = app.controller.epoch.is_some();
    let title_x = bounds.x + if wide { 14. * s } else { 64. * s };
    let title_width = (bounds.x + bounds.width - if running || paused { 152. * s } else { 108. * s } - title_x).max(1.);
    let title_rect = Rect::new(title_x, bounds.y, title_width, header.height);

    let mut hits = vec![(
        ButtonHit::rounded(Choice::Title, key_pair(&"hdr", &Choice::Title), title_rect, bounds, 0., true),
        None,
        "",
        ButtonStyle::Quiet,
    )];
    if !wide {
        let r = Rect::new(bounds.x + 8. * s, header.y + (header.height - 40. * s) / 2., 40. * s, 40. * s);
        hits.push((ButtonHit::pill(Choice::Back, key_pair(&"hdr", &Choice::Back), r, bounds, true), None, "‹", ButtonStyle::Tonal));
    }
    let att_r = Rect::new(
        bounds.x + bounds.width - if running || paused { 96. * s } else { 52. * s },
        header.y + (header.height - 40. * s) / 2.,
        40. * s,
        40. * s,
    );
    hits.push((
        ButtonHit::pill(Choice::Attachments, key_pair(&"hdr", &Choice::Attachments), att_r, bounds, true),
        Some((Icon::Attachments, 22.)),
        "",
        if app.attachments.show { ButtonStyle::Primary } else { ButtonStyle::Tonal },
    ));
    if running || paused {
        let r = Rect::new(bounds.x + bounds.width - 52. * s, header.y + (header.height - 40. * s) / 2., 40. * s, 40. * s);
        let (icon, choice) = if running {
            (Icon::Stop, Choice::Abort)
        } else {
            (Icon::Play, Choice::Resume(queue.run_id.clone()))
        };
        let key = key_pair(&"hdr", &choice);
        hits.push((ButtonHit::pill(choice, key, r, bounds, connected), Some((icon, 20.)), "", ButtonStyle::Tonal));
    }
    let files_r = Rect::new(
        bounds.x + bounds.width - if running || paused { 140. * s } else { 96. * s },
        header.y + (header.height - 40. * s) / 2.,
        40. * s,
        40. * s,
    );
    hits.push((
        ButtonHit::pill(Choice::Files, key_pair(&"hdr", &Choice::Files), files_r, bounds, true),
        Some((Icon::Folder, 22.)),
        "",
        ButtonStyle::Tonal,
    ));
    Some((session, HeaderLayout { title_rect, hits }))
}

impl App {
    pub(super) fn update_header(&mut self, bounds: Rect) {
        if !self.ui.interact.pressed.is_some_and(super::kit::PointerPress::held) { return; }
        let Some((session, layout)) = layout_header(self, bounds) else { return; };
        let title_hits = &layout.hits[..1];
        let hits: Vec<_> = title_hits.iter().map(|(h, ..)| h.clone()).collect();
        if let Some((Choice::Title, point)) = held_hit(&hits, &self.ui.interact) {
            self.ui.interact.pressed = None;
            let menu = Menu::chat_menu(&session, point, &self.controller);
            let _ = self.open_modal(ModalSpec::Menu(menu));
        }
    }
    pub(super) fn paint_header(&mut self, layer: &mut Layer, bounds: Rect) {
        let Some((session, layout)) = layout_header(self, bounds) else { return; };
        let s = self.ui.scale;
        layer.rect(Rect::new(bounds.x, bounds.y, bounds.width, 56. * s), color(0x0e141b));
        layer.rect(Rect::new(bounds.x, bounds.y + 56. * s, bounds.width, s), color(0x2a3541));

        let title_hit = &layout.hits[0].0;
        self.ui.interact.highlight(layer, title_hit.key, title_hit.rect, [0.; 4], bounds, true, false);
        let summary = self.controller.account.sessions.iter().find(|s| s.id == session);
        let running = summary.is_some_and(|s| s.status == SessionStatus::Running);
        let queue = &self.controller.chats[&session].feed.queue;
        let paused = queue.paused;
        let run_hint = match queue.control.as_ref().map(|c| (c.action.as_str(), c.status.as_str())) {
            Some(("prefix", "waiting")) => "Run-through pending",
            Some(("pause", "waiting")) => "Pause pending",
            Some(("prefix", "applied")) => "Finishing run-through",
            _ => "Working",
        };
        let failed = summary.is_some_and(|s| s.status == SessionStatus::Error);
        let sync_failed = self.controller.sync_error.is_some();
        let connected = self.controller.epoch.is_some();
        let title = summary
            .map(|s| {
                if self.controller.is_draft(&session) { "New chat" }
                else if s.title.is_empty() { "Unnamed chat" }
                else { &s.title }
            })
            .unwrap_or("Chat");
        self.services.renderer.label(
            layer,
            title,
            Rect::new(layout.title_rect.x, bounds.y + 8. * s, layout.title_rect.width, 22. * s),
            16. * s,
            color(0xe5eaf0),
            true,
        );
        let subtitle = if !connected {
            "Offline"
        } else if sync_failed {
            "Sync error · open Settings"
        } else if self.controller.quick_start(&session) && !failed && !running && !paused {
            ""
        } else if failed {
            summary.and_then(|s| s.detail.as_deref()).unwrap_or("Error · tap for details")
        } else if running {
            summary.and_then(|s| s.detail.as_deref()).unwrap_or(run_hint)
        } else if paused {
            "Paused · resume needed"
        } else {
            "Ready"
        };
        let sub_color = if !connected {
            self.controller.health.color(std::time::Instant::now())
        } else if sync_failed || failed {
            0xf87171
        } else if paused && !running {
            0xfbbf24
        } else {
            0x4ade80
        };
        self.services.renderer.label(
            layer,
            subtitle,
            Rect::new(layout.title_rect.x, bounds.y + 30. * s, layout.title_rect.width, 18. * s),
            12. * s,
            color(sub_color),
            false,
        );
        for (hit, icon, label, style) in &layout.hits[1..] {
            paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, hit, label, *icon, *style, s);
        }
    }
    pub(super) fn route_header(&mut self, bounds: Rect, event: &Event<'_>) -> bool {
        let Some((session, layout)) = layout_header(self, bounds) else { return false; };
        let title_hit = vec![layout.hits[0].0.clone()];
        if let Some((Choice::Title, point)) = context_hit(&title_hit, event, &self.ui.interact) {
            self.ui.interact.pressed = None;
            let menu = Menu::chat_menu(&session, point, &self.controller);
            let _ = self.open_modal(ModalSpec::Menu(menu));
            return true;
        }
        let all_hits: Vec<_> = layout.hits.into_iter().map(|(h, ..)| h).collect();
        let (handled, clicked, _) = route_buttons(&all_hits, event, self.ui.scale, &mut self.ui.interact);
        if let Some(choice) = clicked {
            match choice {
                Choice::Back => self.go_back(),
                Choice::Attachments => {
                    let show = !self.attachments.show;
                    let result = self.set_attachments(show);
                    self.report(result);
                }
                Choice::Files => {
                    let result = self.open_files();
                    self.report(result);
                }
                Choice::Abort => {
                    let result = self.controller.control(ClientCommand::Abort { session_id: session });
                    self.report(result);
                }
                Choice::Resume(run_id) => {
                    let generation = self.controller.chats[&session].feed.generation.clone();
                    let result = self.controller.control(ClientCommand::QueueControl {
                        session_id: session,
                        generation,
                        operation: QueueOperation::Resume { run_id },
                    });
                    self.report(result);
                }
                Choice::Title => {
                    if let Some(s) = self.controller.account.sessions.iter().find(|s| s.id == session && s.status == SessionStatus::Error) {
                        self.controller.notice = Some(s.detail.as_deref().unwrap_or("The agent stopped without an error detail").into());
                        self.ui.dirty = true;
                    }
                }
            }
            return true;
        }
        handled
    }
}
