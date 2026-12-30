use super::kit::{
    ButtonHit, ButtonStyle, Scroll, context_hit, held_hit, key_pair, paint_button, route_buttons,
};
use super::{Event, Menu, ModalSpec, SettingsTab, TopicEdit};
#[cfg(target_os = "android")]
use crate::app::PlatformAction;
use crate::{
    app::{App, Info},
    icons::Icon,
    render::{Layer, color, intersect},
};
use chad_ops::updater::UpdateState;
use sanscale::Rect;
use tau_net::*;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Choice {
    Select(String),
    New,
    Settings,
    Feedback,
    Version,
    ConnectionInfo,
    CacheTtl(String),
    TopicSelect(String),
    TopicNew,
}

pub(in crate::app) struct Sidebar {
    pub scroll: Scroll,
    pub projects_scroll: Scroll,
    pub revealed: String,
    pub revealed_position: Option<usize>,
    pub hints: Vec<(Rect, Info)>,
}
impl Sidebar {
    pub fn new() -> Self {
        Self {
            scroll: Scroll::new(false),
            projects_scroll: Scroll::new(true),
            revealed: String::new(),
            revealed_position: None,
            hints: vec![],
        }
    }
    pub fn reset(&mut self) {
        self.scroll.stop();
        self.scroll.value = 0.;
        self.projects_scroll.stop();
        self.projects_scroll.value = 0.;
        self.revealed.clear();
        self.revealed_position = None;
        self.hints.clear();
    }
}

struct TabItem {
    project_id: String,
    name: String,
    rect: Rect,
    hit: ButtonHit<Choice>,
}
impl AsRef<ButtonHit<Choice>> for TabItem {
    fn as_ref(&self) -> &ButtonHit<Choice> { &self.hit }
}

struct ChatRowItem {
    session: SessionSummary,
    rect: Rect,
    hit: ButtonHit<Choice>,
    ttl_ring: Rect,
    ttl_hit: Option<ButtonHit<Choice>>,
}
impl AsRef<ButtonHit<Choice>> for ChatRowItem {
    fn as_ref(&self) -> &ButtonHit<Choice> { &self.hit }
}

struct SidebarLayout {
    tabs_bounds: Rect,
    tabs: Vec<TabItem>,
    add_tab: Option<(Rect, ButtonHit<Choice>)>,
    list_clip: Rect,
    list_max: f32,
    rows: Vec<ChatRowItem>,
    conn_hit: ButtonHit<Choice>,
    version_hit: Option<(ButtonHit<Choice>, String, ButtonStyle)>,
    feedback_hit: ButtonHit<Choice>,
    settings_hit: ButtonHit<Choice>,
    new_chat_hit: ButtonHit<Choice>,
}

fn layout_sidebar(app: &mut App, bounds: Rect) -> SidebarLayout {
    let s = app.ui.scale;
    let b = bounds;

    let indicator = Rect::new(b.x + 72. * s, b.y + 22. * s, 28. * s, 34. * s);
    let mut conn_hit = ButtonHit::rounded(Choice::ConnectionInfo, key_pair(&"sb", &Choice::ConnectionInfo), indicator, b, 8. * s, true);
    conn_hit.info = Some(Info::Connection);

    let settings_hit = ButtonHit::pill(
        Choice::Settings,
        key_pair(&"sb", &Choice::Settings),
        Rect::new(b.x + b.width - 56. * s, b.y + 16. * s, 40. * s, 40. * s),
        b,
        true,
    );
    let feedback_hit = ButtonHit::pill(
        Choice::Feedback,
        key_pair(&"sb", &Choice::Feedback),
        Rect::new(b.x + b.width - 100. * s, b.y + 16. * s, 40. * s, 40. * s),
        b,
        true,
    );
    let (ver_label, ver_style, ver_enabled) = match app.services.updater.state() {
        UpdateState::Idle => (concat!("v", env!("CARGO_PKG_VERSION")).to_owned(), ButtonStyle::Quiet, true),
        UpdateState::Available(info) => (format!("v{}", info.version), ButtonStyle::Primary, true),
        UpdateState::Downloading { pct, .. } => (format!("{pct}%"), ButtonStyle::Tonal, false),
    };
    let ver_x = b.x + 102. * s;
    let ver_max = (feedback_hit.rect.x - ver_x - 4. * s).max(0.);
    let ver_w = (app.services.renderer.label_width(&ver_label, 12. * s, ver_style == ButtonStyle::Primary) + 16. * s).min(ver_max);
    let version_hit = (ver_w >= 28. * s).then(|| {
        let r = Rect::new(ver_x, b.y + 24. * s, ver_w, 26. * s);
        (ButtonHit::pill(Choice::Version, key_pair(&"sb", &Choice::Version), r, b, ver_enabled), ver_label, ver_style)
    });
    let new_chat_hit = ButtonHit::pill(
        Choice::New,
        key_pair(&"sb", &Choice::New),
        Rect::new(b.x + 16. * s, b.y + 84. * s, b.width - 32. * s, 40. * s),
        b,
        true,
    );

    // Project tabs
    let tabs_bounds = Rect::new(b.x, b.y + 140. * s, b.width - s, 34. * s);
    let widths: Vec<f32> = app.controller.account.projects.iter()
        .map(|p| (app.services.renderer.label_width(&p.name, 13. * s, true) + 24. * s).clamp(56. * s, 220. * s))
        .collect();
    let tabs_max = (widths.iter().sum::<f32>() + 40. * s - tabs_bounds.width).max(0.);
    app.sidebar.projects_scroll.clamp_max(tabs_max);
    let selected_pos = app.controller.account.projects.iter().position(|p| p.id == app.controller.account.selected_project);
    if app.sidebar.revealed != app.controller.account.selected_project || app.sidebar.revealed_position != selected_pos {
        app.sidebar.revealed = app.controller.account.selected_project.clone();
        app.sidebar.revealed_position = selected_pos;
        if let Some(i) = selected_pos {
            app.sidebar.projects_scroll.reveal(widths[..i].iter().sum(), widths[i], tabs_bounds.width);
        }
    }
    let mut x = tabs_bounds.x + 4. * s - app.sidebar.projects_scroll.value;
    let mut tabs = vec![];
    for (p, w) in app.controller.account.projects.iter().zip(widths) {
        let r = Rect::new(x, tabs_bounds.y, w, tabs_bounds.height);
        if intersect(r, tabs_bounds).width > 0. {
            let choice = Choice::TopicSelect(p.id.clone());
            let key = key_pair(&"sb-tab", &p.id);
            tabs.push(TabItem {
                project_id: p.id.clone(),
                name: p.name.clone(),
                rect: r,
                hit: ButtonHit::rounded(choice, key, r, tabs_bounds, 4. * s, true),
            });
        }
        x += w;
    }
    let add_r = Rect::new(x, tabs_bounds.y, 36. * s, tabs_bounds.height);
    let add_tab = (intersect(add_r, tabs_bounds).width > 0.).then(|| {
        (add_r, ButtonHit::rounded(Choice::TopicNew, key_pair(&"sb", &Choice::TopicNew), add_r, tabs_bounds, 8. * s, true))
    });

    // Session list
    let list_clip = Rect::new(b.x, b.y + 182. * s, b.width, (b.height - 190. * s).max(0.));
    let sessions: Vec<SessionSummary> = app
        .controller
        .account
        .sessions
        .iter()
        .filter(|c| c.project_id == app.controller.account.selected_project)
        .cloned()
        .collect();
    let list_max = (sessions.len() as f32 * 90. * s - list_clip.height).max(0.);
    app.sidebar.scroll.clamp_max(list_max);
    let mut rows = vec![];
    for (i, session) in sessions.into_iter().enumerate() {
        let y = list_clip.y + i as f32 * 90. * s - app.sidebar.scroll.value;
        let rect = Rect::new(b.x + 8. * s, y, b.width - 16. * s, 84. * s);
        if y + rect.height < list_clip.y || y > list_clip.y + list_clip.height {
            continue;
        }
        let hit = ButtonHit::rounded(
            Choice::Select(session.id.clone()),
            key_pair(&"sb-chat", &session.id),
            rect,
            list_clip,
            12. * s,
            true,
        );
        let clipped = intersect(rect, list_clip);
        let ttl_ring = Rect::new(clipped.x + clipped.width - 33. * s, y + 11. * s, 18. * s, 18. * s);
        let target = intersect(Rect::new(ttl_ring.x - 7. * s, ttl_ring.y - 7. * s, 32. * s, 32. * s), list_clip);
        let ttl_hit = (target.height > 0.).then(|| {
            let mut h = ButtonHit::pill(
                Choice::CacheTtl(session.id.clone()),
                key_pair(&"sb-ttl", &session.id),
                target,
                list_clip,
                true,
            );
            h.info = Some(Info::CacheTtl(session.id.clone()));
            h
        });
        rows.push(ChatRowItem { session, rect, hit, ttl_ring, ttl_hit });
    }

    SidebarLayout {
        tabs_bounds,
        tabs,
        add_tab,
        list_clip,
        list_max,
        rows,
        conn_hit,
        version_hit,
        feedback_hit,
        settings_hit,
        new_chat_hit,
    }
}

impl App {
    pub(super) fn update_sidebar(&mut self, dt: f32, bounds: Rect) {
        let s = self.ui.scale;
        self.ui.dirty |= self.sidebar.projects_scroll.update(dt, s);
        self.ui.dirty |= self.sidebar.scroll.update(dt, s);
        if !self.ui.interact.pressed.is_some_and(super::kit::PointerPress::held) { return; }
        let layout = layout_sidebar(self, bounds);
        if let Some((Choice::Select(id), point)) = held_hit(&layout.rows, &self.ui.interact) {
            self.sidebar.scroll.stop();
            self.ui.interact.pressed = None;
            let menu = Menu::chat_menu(&id, point, &self.controller);
            let _ = self.open_modal(ModalSpec::Menu(menu));
            return;
        }
        if let Some((Choice::TopicSelect(id), point)) = held_hit(&layout.tabs, &self.ui.interact) {
            self.sidebar.projects_scroll.stop();
            self.ui.interact.pressed = None;
            let menu = Menu::project_menu(&id, point, &self.controller);
            let _ = self.open_modal(ModalSpec::Menu(menu));
        }
    }

    pub(super) fn paint_sidebar(&mut self, layer: &mut Layer, bounds: Rect) {
        let layout = layout_sidebar(self, bounds);
        let s = self.ui.scale;
        let b = bounds;
        self.sidebar.hints.clear();
        self.sidebar.hints.push((layout.conn_hit.rect, Info::Connection));

        layer.rect(b, color(0x0e141b));
        layer.rect(Rect::new(b.x + b.width - s, b.y, s, b.height), color(0x2a3541));
        self.ui.interact.highlight(layer, layout.conn_hit.key, layout.conn_hit.rect, layout.conn_hit.corners, b, true, false);
        layer.rounded_rect(
            Rect::new(b.x + 82. * s, b.y + 35. * s, 8. * s, 8. * s),
            4. * s,
            color(if self.controller.sync_error.is_some() { 0xf87171 } else { self.controller.health.color() }),
        );
        self.services.renderer.label(
            layer,
            "Tau",
            Rect::new(b.x + 16. * s, b.y + 20. * s, 56. * s, 36. * s),
            30. * s,
            color(0xe5eaf0),
            true,
        );
        if let Some((hit, label, style)) = &layout.version_hit {
            paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, hit, label, None, *style, s);
        }
        paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, &layout.feedback_hit, "", Some((Icon::Feedback, 20.)), ButtonStyle::Quiet, s);
        paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, &layout.settings_hit, "", Some((Icon::Gear, 22.)), ButtonStyle::Quiet, s);
        paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, &layout.new_chat_hit, "New chat", None, ButtonStyle::Primary, s);

        // Project tabs
        for tab in &layout.tabs {
            let selected = tab.project_id == self.controller.account.selected_project;
            self.ui.interact.highlight(layer, tab.hit.key, tab.rect, tab.hit.corners, layout.tabs_bounds, true, false);
            let label = Rect::new(tab.rect.x + 8. * s, tab.rect.y + 8. * s, tab.rect.width - 24. * s, 18. * s);
            self.services.renderer.clipped_label(
                layer,
                &tab.name,
                label,
                13. * s,
                color(if selected { 0x67d4ff } else { 0xb7c2ce }),
                selected,
                intersect(label, layout.tabs_bounds),
            );
            if self.controller.project_unread(&tab.project_id) {
                layer.clipped_rounded_rect(
                    Rect::new(tab.rect.x + tab.rect.width - 12. * s, tab.rect.y + 14. * s, 5. * s, 5. * s),
                    3. * s,
                    color(0x67d4ff),
                    layout.tabs_bounds,
                );
            }
            if selected {
                layer.clipped_rounded_rect(
                    Rect::new(tab.rect.x + 8. * s, tab.rect.y + tab.rect.height - 3. * s, tab.rect.width - 16. * s, 3. * s),
                    1.5 * s,
                    color(0x67d4ff),
                    layout.tabs_bounds,
                );
            }
        }
        if let Some((add_r, hit)) = &layout.add_tab {
            self.ui.interact.highlight(layer, hit.key, *add_r, hit.corners, layout.tabs_bounds, true, false);
            let sz = 18. * s;
            self.services.renderer.clipped_icon(
                layer,
                Icon::Plus,
                Rect::new(add_r.x + (add_r.width - sz) / 2., add_r.y + (add_r.height - sz) / 2., sz, sz),
                0x67d4ff,
                layout.tabs_bounds,
            );
        }
        layer.rect(Rect::new(layout.tabs_bounds.x, layout.tabs_bounds.y + layout.tabs_bounds.height, layout.tabs_bounds.width, s), color(0x2a3541));

        // Chat rows
        let menu_chat = self.modal.as_ref().and_then(|m| m.menu_chat().map(str::to_owned));
        for row in &layout.rows {
            let session = &row.session;
            let selected = self.controller.account.selected.as_ref() == Some(&session.id);
            let targeted = menu_chat.as_deref() == Some(session.id.as_str());
            layer.clipped_rounded_rect(
                row.rect,
                12. * s,
                color(if targeted { 0x35415a } else if selected { 0x303a66 } else { 0x0e141b }),
                layout.list_clip,
            );
            self.ui.interact.highlight(layer, row.hit.key, row.rect, row.hit.corners, layout.list_clip, true, false);
            let rect = intersect(row.rect, layout.list_clip);
            let y = row.rect.y;
            let unread = self.controller.unread(session);
            let title = if self.controller.is_draft(&session.id) {
                "New chat"
            } else if session.title.is_empty() {
                "Unnamed chat"
            } else {
                &session.title
            };
            self.services.renderer.clipped_label(
                layer,
                title,
                Rect::new(rect.x + 12. * s, y + 10. * s, rect.width - 56. * s, 22. * s),
                16. * s,
                color(0xe5eaf0),
                unread || selected,
                layout.list_clip,
            );
            if let Some(model) = &session.model {
                self.services.renderer.clipped_label(
                    layer,
                    &format!("{}/{}", model.provider, model.model_id),
                    Rect::new(rect.x + 12. * s, y + 38. * s, rect.width - 24. * s, 18. * s),
                    12. * s,
                    color(0xb7c2ce),
                    false,
                    layout.list_clip,
                );
            }
            let status = format!(
                "{}{}",
                if unread { "●  " } else { "" },
                if self.controller.quick_start(&session.id)
                    && !matches!(session.status, SessionStatus::Running | SessionStatus::Error)
                    && !self.controller.chats.get(&session.id).is_some_and(|c| c.feed.queue.paused)
                {
                    ""
                } else {
                    match session.status {
                        SessionStatus::Running => "Working",
                        SessionStatus::Error => "Error",
                        _ if self.controller.chats.get(&session.id).is_some_and(|c| c.feed.queue.paused) => "Paused",
                        SessionStatus::Idle => "Ready",
                        SessionStatus::Sleeping => "Sleeping",
                    }
                }
            );
            self.services.renderer.clipped_label(
                layer,
                &status,
                Rect::new(rect.x + 12. * s, y + 58. * s, rect.width - 24. * s, 18. * s),
                12. * s,
                color(if session.status == SessionStatus::Running { 0x67d4ff } else { 0x82909f }),
                false,
                layout.list_clip,
            );
            let (ratio, tint) = self.controller.cache_ttl(session).meter();
            self.services.renderer.clipped_icon(layer, Icon::CacheTtl(ratio), row.ttl_ring, tint, layout.list_clip);
            if let Some(ttl_hit) = &row.ttl_hit {
                self.ui.interact.highlight(layer, ttl_hit.key, ttl_hit.rect, ttl_hit.corners, layout.list_clip, true, false);
                if let Some(info) = &ttl_hit.info {
                    self.sidebar.hints.push((ttl_hit.rect, info.clone()));
                }
            }
        }
        if layout.list_max == 0.
            && !self.controller.account.sessions.iter().any(|c| c.project_id == self.controller.account.selected_project)
        {
            self.services.renderer.clipped_label(
                layer,
                "No chats in this topic yet",
                Rect::new(b.x + 20. * s, layout.list_clip.y + 20. * s, b.width - 40. * s, 40. * s),
                13. * s,
                color(0x82909f),
                false,
                layout.list_clip,
            );
        }
        self.sidebar.scroll.paint(layer, layout.list_clip, s, &self.ui.interact, key_pair(&"sb-scroll", &0u8));
    }

    pub(super) fn route_sidebar(&mut self, bounds: Rect, event: &Event<'_>) -> bool {
        let layout = layout_sidebar(self, bounds);
        let s = self.ui.scale;
        let list_scroll_key = key_pair(&"sb-scroll", &0u8);
        let tab_scroll_key = key_pair(&"sb-tab-scroll", &0u8);

        if self.sidebar.scroll.bar_event(layout.list_clip, s, list_scroll_key, event, &mut self.ui.interact) {
            return true;
        }

        // Project tabs
        let mut tab_hits: Vec<ButtonHit<Choice>> = layout.tabs.iter().map(|t| t.hit.clone()).collect();
        if let Some((_, add_hit)) = &layout.add_tab {
            tab_hits.push(add_hit.clone());
        }
        if let Some((Choice::TopicSelect(id), point)) = context_hit(&tab_hits, event, &self.ui.interact) {
            self.sidebar.projects_scroll.stop();
            self.ui.interact.pressed = None;
            let menu = Menu::project_menu(&id, point, &self.controller);
            let _ = self.open_modal(ModalSpec::Menu(menu));
            return true;
        }
        let (tab_handled, tab_clicked, _) = route_buttons(&tab_hits, event, s, &mut self.ui.interact);
        if let Some(choice) = tab_clicked {
            match choice {
                Choice::TopicSelect(id) => {
                    let result = self.navigate_project(&id);
                    self.report(result);
                }
                Choice::TopicNew => {
                    let result = self.open_modal(ModalSpec::Topic(TopicEdit::New));
                    self.report(result);
                }
                _ => {}
            }
            return true;
        }
        if self.sidebar.projects_scroll.event(layout.tabs_bounds, s, tab_scroll_key, event, tab_handled, &mut self.ui.interact) {
            return true;
        }

        // Chat rows & sidebar header buttons (TTL hits after chat rows so TTL wins!)
        let chat_only: Vec<ButtonHit<Choice>> = layout.rows.iter().map(|r| r.hit.clone()).collect();
        if let Some((Choice::Select(id), point)) = context_hit(&chat_only, event, &self.ui.interact) {
            self.sidebar.scroll.stop();
            self.ui.interact.pressed = None;
            let menu = Menu::chat_menu(&id, point, &self.controller);
            let _ = self.open_modal(ModalSpec::Menu(menu));
            return true;
        }
        let mut all_hits = vec![layout.conn_hit, layout.feedback_hit, layout.settings_hit, layout.new_chat_hit];
        if let Some((hit, _, _)) = layout.version_hit {
            all_hits.push(hit);
        }
        for row in layout.rows {
            all_hits.push(row.hit);
            if let Some(ttl) = row.ttl_hit {
                all_hits.push(ttl);
            }
        }
        let (btn_handled, clicked, tip) = route_buttons(&all_hits, event, s, &mut self.ui.interact);
        self.apply_tip(event, tip);
        if let Some(choice) = clicked {
            match choice {
                Choice::Select(id) => {
                    let result = self.navigate_chat(&id);
                    self.report(result);
                }
                Choice::New => {
                    let result = self.new_chat();
                    self.report(result);
                }
                Choice::Settings => {
                    let result = self.open_modal(ModalSpec::Settings(SettingsTab::Connection));
                    self.report(result);
                }
                Choice::Feedback => {
                    let result = self.open_modal(ModalSpec::Feedback);
                    self.report(result);
                }
                Choice::Version => {
                    match self.services.updater.state().clone() {
                        UpdateState::Idle => self.services.updater.check_manual(),
                        UpdateState::Available(info) => {
                            #[cfg(target_os = "android")]
                            {
                                self.services.platform.push(PlatformAction::OpenUrl(info.http_url));
                                self.controller.notice = Some(format!("Downloading Tau Beta v{}…", info.version).into());
                            }
                            #[cfg(not(target_os = "android"))]
                            {
                                let _ = info;
                                if let Some(msg) = self.services.updater.trigger() {
                                    self.controller.notice = Some(msg.into());
                                }
                            }
                            self.ui.dirty = true;
                        }
                        UpdateState::Downloading { .. } => {}
                    }
                }
                Choice::ConnectionInfo => {
                    if let Some((rect, info)) = self.sidebar.hints.iter().find(|(_, i)| *i == Info::Connection).cloned() {
                        self.tooltips.pin(info, rect);
                        self.ui.dirty = true;
                    }
                }
                Choice::CacheTtl(id) => {
                    let target = Info::CacheTtl(id);
                    if let Some((rect, info)) = self.sidebar.hints.iter().find(|(_, i)| *i == target).cloned() {
                        self.tooltips.pin(info, rect);
                        self.ui.dirty = true;
                    }
                }
                _ => {}
            }
        }
        self.sidebar.scroll.event(layout.list_clip, s, list_scroll_key, event, btn_handled, &mut self.ui.interact)
    }
}
