//! Stateless AttachmentCard paint/route functions + AttachmentBrowser side/full pane.
use super::kit::{ButtonHit, ButtonStyle, Scroll, key_pair, paint_button, route_buttons};
use super::Event;
use crate::{
    app::{
        App, Info, PlatformAction, SavedAction,
        attachments::{AttachmentDisplay, Control, Progress, card_height, control_panel, format_bytes},
    },
    controller::Controller,
    icons::Icon,
    render::{Layer, color, contains, intersect},
};
use sanscale::Rect;
use tau_net::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CardChoice {
    Acquire,
    Save,
    UseSaved(SavedAction),
    Cancel,
    Noop,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BrowserChoice {
    Close,
    History,
}

struct CardLayout {
    preview: Option<(Rect, Rect, bool, bool, Option<Rect>)>, // preview_rect, clip, cached_ok, loading, image_rect
    panel: Rect,
    display: AttachmentDisplay,
    exported: bool,
    actions: Vec<(ButtonHit<CardChoice>, &'static str)>,
}

fn layout_card(
    app: &mut App,
    session: &str,
    entry: &str,
    file: &ChatAttachment,
    surface: &'static str,
    rect: Rect,
    viewport: Rect,
    #[cfg_attr(target_os = "android", allow(unused_variables))]
    verify_export: bool,
) -> CardLayout {
    let s = app.ui.scale;
    let image = file.kind == AttachmentKind::Image;
    let path = app.controller.attachment_path(session, entry);
    let key = Controller::download_key(session, entry);
    let download_done = app.controller.downloads.get(&key).is_none_or(|d| d.status.done && d.status.failure.is_none());
    let cached = download_done && ((image && app.services.renderer.has_image(&path)) || path.is_file());
    let exported = app.controller.saved_download(session, entry);
    #[cfg(not(target_os = "android"))]
    let exported = if verify_export && exported.as_ref().is_some_and(|saved| !std::path::Path::new(&saved.reference).is_file()) {
        if let Err(error) = app.controller.forget_download(session, entry) {
            app.controller.notice = Some(error.to_string().into());
        }
        None
    } else {
        exported
    };
    let info_key = format!("{surface}:{key}");
    let x = rect.x + 14. * s;
    let width = (rect.width - 28. * s).max(1.);
    let panel = control_panel(rect, s);
    let caption = file.caption.as_deref().filter(|t| !t.is_empty());

    let mut preview_available = false;
    let mut preview_loading = false;
    let mut preview = None;
    let mut actions_hits = vec![];
    if image {
        let pr = Rect::new(x, panel.y - (224. + if caption.is_some() { 24. } else { 0. }) * s, width, 216. * s);
        let pclip = intersect(pr, viewport);
        let img_rect = if cached {
            match app.services.renderer.image_size(&path) {
                Ok(Some((w, h))) => {
                    preview_available = true;
                    let fit = (width / w as f32).min(pr.height / h as f32);
                    let ir = Rect::new(x + (width - w as f32 * fit) / 2., pr.y + (pr.height - h as f32 * fit) / 2., w as f32 * fit, h as f32 * fit);
                    if pclip.width > 0. && pclip.height > 0. {
                        actions_hits.push((
                            ButtonHit::rounded(CardChoice::Acquire, key_pair(&(&info_key, "preview"), &0u8), pr, viewport, 0., true),
                            "",
                        ));
                    }
                    Some(ir)
                }
                Ok(None) => {
                    preview_loading = true;
                    None
                }
                Err(_) => None,
            }
        } else {
            None
        };
        preview = Some((pr, pclip, cached, preview_loading, img_rect));
    }

    let mut display = AttachmentDisplay::new(
        file,
        cached,
        app.controller.downloads.get(&key),
        exported.is_some(),
        app.services.transfers.saving_downloads.contains(&key),
        app.services.transfers.export_errors.get(&key).map(String::as_str),
    );
    if display.control == Control::View && !preview_available && !preview_loading {
        display.status = format!("{}Preview unavailable", file.size.map(|n| format!("{} · ", format_bytes(n))).unwrap_or_default());
        display.failed = true;
    }
    let control = if display.control == Control::View && !preview_available && !preview_loading { Control::Save } else { display.control };
    let primary = match control {
        Control::Download | Control::Retry if image && app.services.transfers.export_errors.contains_key(&key) => Some(CardChoice::Save),
        Control::Download | Control::Retry | Control::View => Some(CardChoice::Acquire),
        Control::Save => Some(CardChoice::Save),
        Control::Open => Some(CardChoice::UseSaved(SavedAction::Open)),
        Control::Cancel => Some(CardChoice::Cancel),
        Control::Busy => None,
    };
    let mut specs = vec![(control.label(), Some(control.description()), primary)];
    if exported.is_some() {
        if image && preview_available {
            specs.push(("View", Some("View image"), Some(CardChoice::Acquire)));
        }
        #[cfg(not(target_os = "android"))]
        if !app.ui.mobile {
            specs.push(("Show", Some("Show in folder"), Some(CardChoice::UseSaved(SavedAction::Show))));
            if file.file_name.to_ascii_lowercase().ends_with(".zip") {
                let target = app.export_target(session, entry);
                let extracting = app.services.transfers.extracting_downloads.contains(&target);
                specs.push((
                    if extracting { "Extracting…" } else { "Extract" },
                    None,
                    (!extracting).then_some(CardChoice::UseSaved(SavedAction::Extract)),
                ));
            }
        }
    } else if image && preview_available && control == Control::View {
        specs.push(("Save", Some("Save to Downloads"), Some(CardChoice::Save)));
    } else if image && preview_available && control == Control::Retry {
        specs.push(("View", Some("View image"), Some(CardChoice::Acquire)));
    }

    let target_h = if app.ui.mobile { 44. } else { 40. } * s;
    let widths: Vec<f32> = specs
        .iter()
        .map(|(label, _, _)| (app.services.renderer.label_width(label, 14. * s, false).ceil() + 16. * s).max(target_h))
        .collect();
    let total_w: f32 = widths.iter().sum();
    let mut left = panel.x + panel.width - total_w - 4. * s;
    for (index, ((label, description, action), w)) in specs.into_iter().zip(widths).enumerate() {
        let r = Rect::new(left, panel.y + (60. * s - target_h) / 2., w, target_h);
        left += w;
        if intersect(r, viewport).width <= 0. || intersect(r, viewport).height <= 0. {
            continue;
        }
        let mut hit = ButtonHit::pill(
            action.unwrap_or(CardChoice::Noop),
            key_pair(&(&info_key, index), &action.unwrap_or(CardChoice::Noop)),
            r,
            viewport,
            action.is_some(),
        );
        hit.info = description.map(|desc| Info::Attachment(format!("{info_key}:action:{index}"), desc.into(), file.file_name.clone()));
        actions_hits.push((hit, label));
    }
    CardLayout { preview, panel, display, exported: exported.is_some(), actions: actions_hits }
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_attachment_card(
        &mut self,
        layer: &mut Layer,
        session: &str,
        entry: &str,
        file: &ChatAttachment,
        surface: &'static str,
        rect: Rect,
        viewport: Rect,
        mut hints: Option<&mut Vec<(Rect, Info)>>,
    ) {
        let offscreen = hints.is_none();
        let s = self.ui.scale;
        let layout = layout_card(self, session, entry, file, surface, rect, viewport, !offscreen);
        let x = rect.x + 14. * s;
        let width = (rect.width - 28. * s).max(1.);
        let path = self.controller.attachment_path(session, entry);
        let key = Controller::download_key(session, entry);

        if let Some((pr, pclip, cached, loading, img_rect)) = layout.preview {
            layer.clipped_rounded_rect(pr, 8. * s, color(0x101820), viewport);
            if let Some(ir) = img_rect {
                layer.images.push((path, ir, pclip));
            } else {
                let download = self.controller.downloads.get(&key);
                let label = if loading || download.is_some_and(|d| !d.status.done) {
                    "Loading preview…"
                } else if cached {
                    "Preview unavailable · save original"
                } else if download.is_some_and(|d| d.status.failure.is_some()) {
                    "Preview unavailable"
                } else {
                    "Download to preview"
                };
                self.services.renderer.clipped_icon(layer, Icon::Image, Rect::new(x + width / 2. - 16. * s, pr.y + 74. * s, 32. * s, 32. * s), 0x687e8f, pclip);
                let lw = self.services.renderer.label_width(label, 12. * s, false).min(width - 16. * s);
                self.services.renderer.ellipsized_label(layer, label, Rect::new(x + (width - lw) / 2., pr.y + 118. * s, lw, 20. * s), 12. * s, color(0x9eaebd), false, false, pclip);
                if !offscreen
                    && !cached
                    && self.controller.epoch.is_some()
                    && !self.controller.downloads.contains_key(&key)
                    && let Err(error) = self.controller.download(session, entry, 10_000_000)
                {
                    self.controller.notice = Some(error.to_string().into());
                }
            }
        }

        layer.clipped_rounded_rect(layout.panel, 10. * s, color(0x101820), viewport);
        let btn_total_w: f32 = layout.actions.iter().filter(|(_, l)| !l.is_empty()).map(|(h, _)| h.rect.width).sum();
        let text_r = Rect::new(layout.panel.x + 12. * s, layout.panel.y + 12. * s, (layout.panel.width - btn_total_w - 20. * s).max(1.), 20. * s);
        self.services.renderer.ellipsized_label(layer, &file.file_name, text_r, 13. * s, color(0xe5eaf0), true, true, viewport);
        self.services.renderer.ellipsized_label(
            layer,
            &layout.display.status,
            Rect::new(text_r.x, layout.panel.y + 34. * s, text_r.width, 18. * s),
            11. * s,
            color(if layout.display.failed { 0xffb4ab } else if layout.exported { 0x93cbb4 } else { 0x9eaebd }),
            false,
            false,
            viewport,
        );
        if let Some(caption) = file.caption.as_deref().filter(|t| !t.is_empty()) {
            self.services.renderer.ellipsized_label(layer, caption, Rect::new(x, layout.panel.y - 24. * s, width, 20. * s), 12. * s, color(0xb7c2ce), false, false, viewport);
        }
        if let Some(progress) = layout.display.progress {
            let track = Rect::new(layout.panel.x + 12. * s, layout.panel.y + layout.panel.height - 7. * s, layout.panel.width - 24. * s, 3. * s);
            layer.clipped_rounded_rect(track, 1.5 * s, color(0x263947), viewport);
            let fill = match progress {
                Progress::Known(f) => Rect::new(track.x, track.y, track.width * f, track.height),
                Progress::Unknown => Rect::new(
                    track.x + track.width * (self.services.transfers.progress_clock.elapsed().as_secs_f32() * 0.45).fract() * 0.75,
                    track.y,
                    track.width * 0.25,
                    track.height,
                ),
            };
            layer.clipped_rounded_rect(fill, 1.5 * s, color(0x67d4ff), viewport);
        }
        for (hit, label) in &layout.actions {
            if !label.is_empty() {
                paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, hit, label, None, ButtonStyle::Quiet, s);
            }
            if let Some(hints) = hints.as_deref_mut()
                && let Some(info) = &hit.info
            {
                let r = intersect(hit.rect, viewport);
                if r.width > 0. && r.height > 0. {
                    hints.push((r, info.clone()));
                }
            }
        }
    }

    pub(super) fn route_attachment_card(
        &mut self,
        session: &str,
        entry: &str,
        file: &ChatAttachment,
        surface: &'static str,
        rect: Rect,
        viewport: Rect,
        event: &Event<'_>,
    ) -> bool {
        let layout = layout_card(self, session, entry, file, surface, rect, viewport, false);
        let hits: Vec<_> = layout.actions.into_iter().map(|(h, _)| h).collect();
        if let Event::Context(point) = *event
            && let Some(hit) = hits.iter().rev().find(|h| h.contains(point))
        {
            if let Some(info) = &hit.info {
                self.tooltips.pin(info.clone(), hit.rect);
                self.ui.dirty = true;
            }
            return true;
        }
        let (handled, clicked, tip) = route_buttons(&hits, event, self.ui.scale, &mut self.ui.interact);
        self.apply_tip(event, tip);
        if let Some(choice) = clicked {
            let result = match choice {
                CardChoice::Acquire | CardChoice::Save => self.download_attachment(
                    session,
                    entry,
                    &file.file_name,
                    file.kind == AttachmentKind::Image,
                    choice == CardChoice::Save,
                ),
                CardChoice::UseSaved(action) => {
                    if let Some(saved) = self.controller.saved_download(session, entry) {
                        let target = self.export_target(session, entry);
                        #[cfg(not(target_os = "android"))]
                        if matches!(action, SavedAction::Extract)
                            && !self.services.transfers.extracting_downloads.insert(target.clone())
                        {
                            return handled;
                        }
                        self.services.platform.push(PlatformAction::UseDownload(saved, action, target));
                    }
                    Ok(())
                }
                CardChoice::Cancel => {
                    let key = Controller::download_key(session, entry);
                    self.services.transfers.pending_exports.remove(&key);
                    self.services.transfers.export_targets.remove(&key);
                    self.controller.cancel_download(&key)
                }
                CardChoice::Noop => Ok(()),
            };
            self.report(result);
        }
        handled
    }
}

pub(in crate::app) struct AttachmentBrowser {
    pub show: bool,
    pub scroll: Scroll,
    pub history_attempt: Option<(String, String, u64, u64)>,
    pub hints: Vec<(Rect, Info)>,
}
impl AttachmentBrowser {
    pub fn new() -> Self {
        Self { show: false, scroll: Scroll::new(false), history_attempt: None, hints: vec![] }
    }
    pub fn reset(&mut self) {
        self.scroll.stop();
        self.scroll.value = 0.;
        self.scroll.max = 0.;
        self.history_attempt = None;
        self.hints.clear();
    }
}

struct BrowserLayout {
    side: bool,
    viewport: Rect,
    close_hit: ButtonHit<BrowserChoice>,
    history_hit: Option<ButtonHit<BrowserChoice>>,
    older: bool,
    synchronized: bool,
    files: Vec<(String, String, ChatAttachment, Rect)>, // event_id, entry_id, file, rect
    history_y: f32,
}

fn layout_browser(app: &mut App, bounds: Rect, session: &str) -> BrowserLayout {
    let s = app.ui.scale;
    let side = bounds.width < app.ui.bounds().width;
    let chat = &app.controller.chats[session];
    let files_raw: Vec<(String, String, ChatAttachment)> = chat
        .feed
        .events
        .values()
        .rev()
        .filter_map(|e| e.attachment.clone().map(|f| (e.id.clone(), e.entry_id.clone(), f)))
        .collect();
    let older = chat.feed.before.is_some();
    let loading = chat.feed.loading;
    let synchronized = chat.feed.synchronized;

    let close_r = Rect::new(
        if side { bounds.x + bounds.width - 48. * s } else { bounds.x + 8. * s },
        bounds.y + 8. * s,
        40. * s,
        40. * s,
    );
    let close_hit = ButtonHit::pill(BrowserChoice::Close, key_pair(&"att", &BrowserChoice::Close), close_r, bounds, true);
    let viewport = Rect::new(bounds.x + s, bounds.y + 57. * s, bounds.width - s, (bounds.height - 57. * s).max(0.));
    let heights: Vec<f32> = files_raw.iter().map(|(_, _, f)| card_height(f) * s).collect();
    let content: f32 = 12. * s + heights.iter().map(|h| h + 12. * s).sum::<f32>();
    app.attachments.scroll.clamp_max((content + if older { 52. * s } else { 0. } - viewport.height).max(0.));

    let mut y = viewport.y + 12. * s - app.attachments.scroll.value;
    let mut files = vec![];
    for ((id, entry, file), h) in files_raw.into_iter().zip(heights) {
        let rect = Rect::new(bounds.x + 12. * s, y, bounds.width - 28. * s, h);
        files.push((id, entry, file, rect));
        y += h + 12. * s;
    }
    let history_hit = (older && !loading && synchronized && app.controller.epoch.is_some()).then(|| {
        let r = Rect::new(bounds.x + 16. * s, y, bounds.width - 44. * s, 36. * s);
        ButtonHit::pill(BrowserChoice::History, key_pair(&"att", &BrowserChoice::History), r, viewport, true)
    });
    BrowserLayout { side, viewport, close_hit, history_hit, older, synchronized, files, history_y: y }
}

impl App {
    fn browser_history(&mut self, session: &str) {
        let Some(feed) = self.controller.chats.get(session).map(|c| &c.feed) else { return; };
        if feed.synchronized
            && !feed.loading
            && let (Some(before), Some(epoch)) = (feed.before.clone(), self.controller.epoch)
        {
            let attempt = (session.to_owned(), feed.generation.clone(), before, epoch);
            if self.attachments.history_attempt.as_ref() != Some(&attempt) {
                self.attachments.history_attempt = Some(attempt);
                let result = self.controller.history();
                self.report(result);
            }
        }
    }
    pub(super) fn update_attachments(&mut self, dt: f32) {
        if self.attachments.show {
            self.ui.dirty |= self.attachments.scroll.update(dt, self.ui.scale);
        }
    }
    pub(super) fn paint_attachments(&mut self, layer: &mut Layer, bounds: Rect) {
        self.attachments.hints.clear();
        let Some(session) = self.controller.account.selected.clone().filter(|id| self.controller.chats.contains_key(id)) else {
            return;
        };
        let layout = layout_browser(self, bounds, &session);
        let s = self.ui.scale;
        layer.rect(bounds, color(0x0e141b));
        if layout.side {
            layer.rect(Rect::new(bounds.x, bounds.y, s, bounds.height), color(0x2a3541));
        }
        layer.rect(Rect::new(bounds.x, bounds.y + 56. * s, bounds.width, s), color(0x2a3541));
        let tx = bounds.x + if layout.side { 14. * s } else { 58. * s };
        let tw = bounds.width - if layout.side { 70. * s } else { 72. * s };
        self.services.renderer.label(layer, "Attachments", Rect::new(tx, bounds.y + 8. * s, tw, 22. * s), 16. * s, color(0xe5eaf0), true);
        self.services.renderer.label(layer, &format!("{} loaded · newest first", layout.files.len()), Rect::new(tx, bounds.y + 30. * s, tw, 18. * s), 12. * s, color(0x82909f), false);
        let close_icon = if layout.side { Icon::Close } else { Icon::ChevronLeft };
        paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, &layout.close_hit, "", Some((close_icon, 20.)), ButtonStyle::Tonal, s);

        let mut card_hints = vec![];
        for (_, entry, file, rect) in &layout.files {
            if rect.y + rect.height >= layout.viewport.y && rect.y <= layout.viewport.y + layout.viewport.height {
                layer.clipped_corners(*rect, [12. * s; 4], color(0x18212b), layout.viewport);
                self.paint_attachment_card(layer, &session, entry, file, "attachments", *rect, layout.viewport, Some(&mut card_hints));
            }
        }
        self.attachments.hints = card_hints;

        if layout.files.is_empty() {
            let text = if self.controller.epoch.is_none() {
                "No cached attachments.\nConnect to load sent files."
            } else if layout.older || !layout.synchronized {
                "Loading attachments…"
            } else {
                "No attachments yet.\nFiles sent in this chat appear here."
            };
            self.services.renderer.label(layer, text, Rect::new(bounds.x + 24. * s, layout.viewport.y + 80. * s, bounds.width - 48. * s, 100. * s), 14. * s, color(0xb7c2ce), false);
        }
        if layout.older {
            if let Some(hit) = &layout.history_hit {
                paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, hit, "Load older files", None, ButtonStyle::Tonal, s);
            } else {
                let r = Rect::new(bounds.x + 16. * s, layout.history_y, bounds.width - 44. * s, 36. * s);
                self.services.renderer.clipped_label(
                    layer,
                    if self.controller.epoch.is_none() { "Connect to load older files" } else { "Loading older files…" },
                    r,
                    12. * s,
                    color(0x82909f),
                    false,
                    layout.viewport,
                );
            }
            if self.attachments.scroll.max - self.attachments.scroll.value <= 2. * layout.viewport.height {
                self.browser_history(&session);
            }
        }
        self.attachments.scroll.paint(layer, layout.viewport, s, &self.ui.interact, key_pair(&"att-scroll", &0u8));
    }
    pub(super) fn route_attachments(&mut self, bounds: Rect, event: &Event<'_>) -> bool {
        let Some(session) = self.controller.account.selected.clone().filter(|id| self.controller.chats.contains_key(id)) else {
            return false;
        };
        if matches!(event, Event::Back) {
            let result = self.set_attachments(false);
            self.report(result);
            return true;
        }
        let layout = layout_browser(self, bounds, &session);
        let s = self.ui.scale;
        let scroll_key = key_pair(&"att-scroll", &0u8);
        if self.attachments.scroll.bar_event(layout.viewport, s, scroll_key, event, &mut self.ui.interact) {
            return true;
        }
        let mut hits = vec![layout.close_hit];
        if let Some(h) = layout.history_hit {
            hits.push(h);
        }
        let (btn_handled, clicked, _) = route_buttons(&hits, event, s, &mut self.ui.interact);
        if let Some(choice) = clicked {
            match choice {
                BrowserChoice::Close => {
                    let result = self.set_attachments(false);
                    self.report(result);
                }
                BrowserChoice::History => {
                    self.attachments.history_attempt = None;
                    self.browser_history(&session);
                }
            }
            return true;
        }
        if btn_handled {
            return true;
        }
        let mut child = false;
        for (_, entry, file, rect) in &layout.files {
            if rect.y + rect.height >= layout.viewport.y && rect.y <= layout.viewport.y + layout.viewport.height
                && self.route_attachment_card(&session, entry, file, "attachments", *rect, layout.viewport, event)
            {
                child = true;
                break;
            }
        }
        let handled = self.attachments.scroll.event(layout.viewport, s, scroll_key, event, child, &mut self.ui.interact);
        handled
            || match *event {
                Event::Down { point, .. } | Event::Up { point, .. } | Event::Context(point) => contains(bounds, point),
                _ => false,
            }
    }
}
