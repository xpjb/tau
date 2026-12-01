use super::kit::{ButtonHit, key_pair, route_buttons};
use super::Event;
use crate::{
    app::App,
    icons::Icon,
    render::{Layer, Renderer, color, contains},
};
use sanscale::Rect;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum NoticeChoice {
    Body,
    Close,
}

struct NoticeLayout {
    rect: Rect,
    text_rect: Rect,
    close_rect: Rect,
    size: f32,
    hits: [ButtonHit<NoticeChoice>; 2],
}

fn layout_notice(notice: &str, renderer: &mut Renderer, bounds: Rect, scale: f32) -> NoticeLayout {
    let s = scale;
    let size = 16. * s;
    let max_width = (bounds.width - 32. * s).max(1.).min(560. * s);
    let style = sanscale::Style {
        chain: renderer.faces.prose[0],
        wrap_em: None,
        align: sanscale::Align::Left,
        line_spacing: 1.15,
    };
    let natural = renderer
        .text
        .shape_transient(notice, &style)
        .map(|key| renderer.text.measure(key).width_em() * size)
        .unwrap_or(max_width);
    let width = (natural + 72. * s).max(240. * s).min(max_width);
    let text_width = (width - 72. * s).max(1.);
    let text_height = renderer.label_height(notice, text_width, size, false);
    let height = (text_height + 24. * s).max(48. * s).min((bounds.height - 32. * s).max(1.));
    let rect = Rect::new(bounds.x + (bounds.width - width) / 2., bounds.y + 16. * s, width, height);
    let text_rect = Rect::new(rect.x + 16. * s, rect.y + ((height - text_height) / 2.).max(12. * s), text_width, text_height);
    let close_rect = Rect::new(rect.x + width - 44. * s, rect.y + (height - 40. * s) / 2., 40. * s, 40. * s);
    // Body first, Close second (route_buttons checks reverse order, so Close wins).
    let hits = [
        ButtonHit::rounded(NoticeChoice::Body, key_pair(&"notice", &NoticeChoice::Body), rect, bounds, 12. * s, true),
        ButtonHit::pill(NoticeChoice::Close, key_pair(&"notice", &NoticeChoice::Close), close_rect, bounds, true),
    ];
    NoticeLayout { rect, text_rect, close_rect, size, hits }
}

impl App {
    pub(in crate::app) fn sync_notice(&mut self) {
        if self.notice.observe(self.controller.notice.as_ref(), Instant::now()) {
            self.ui.dirty = true;
        }
    }
    pub(in crate::app) fn paint_notice(&mut self, layer: &mut Layer, bounds: Rect) {
        self.sync_notice();
        if !self.notice.visible() {
            return;
        }
        let Some(text) = self.controller.notice.as_deref().map(str::to_owned) else {
            return;
        };
        let s = self.ui.scale;
        let layout = layout_notice(&text, &mut self.services.renderer, bounds, s);
        layer.above();
        layer.rounded_rect(layout.rect, 12. * s, color(0x263340));
        self.ui.interact.highlight(layer, layout.hits[0].key, layout.rect, [12. * s; 4], bounds, true, false);
        self.services.renderer.clipped_label(layer, &text, layout.text_rect, layout.size, color(0xe5eaf0), false, layout.rect);
        self.ui.interact.highlight(layer, layout.hits[1].key, layout.close_rect, [layout.close_rect.height * 0.5; 4], bounds, true, false);
        self.services.renderer.icon(
            layer,
            Icon::Close,
            Rect::new(layout.close_rect.x + 10. * s, layout.close_rect.y + 10. * s, 20. * s, 20. * s),
            0xe5eaf0,
        );
    }
    pub(in crate::app) fn route_notice(&mut self, bounds: Rect, event: &Event<'_>) -> bool {
        self.sync_notice();
        if !self.notice.visible() {
            return false;
        }
        let Some(text) = self.controller.notice.as_deref().map(str::to_owned) else {
            return false;
        };
        let layout = layout_notice(&text, &mut self.services.renderer, bounds, self.ui.scale);
        let (handled, clicked, _) = route_buttons(&layout.hits, event, self.ui.scale, &mut self.ui.interact);
        if let Some(choice) = clicked {
            match choice {
                NoticeChoice::Close => {
                    self.controller.notice = None;
                    self.ui.dirty = true;
                }
                NoticeChoice::Body => {
                    if let Some(target) = self.controller.notice.as_ref().and_then(|n| n.download.clone()) {
                        self.controller.notice = None;
                        let result = self.open_download_notice(target);
                        self.report(result);
                    } else {
                        self.controller.notice = None;
                        self.ui.dirty = true;
                    }
                }
            }
            return true;
        }
        if handled {
            return true;
        }
        match *event {
            Event::Context(point) | Event::Wheel { point, .. } | Event::Middle { point, .. } => {
                contains(layout.rect, point)
            }
            _ => false,
        }
    }
}
