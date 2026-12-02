use super::Event;
use crate::{
    app::{Controller, Info},
    render::{Layer, Renderer},
    tooltip::{Content, Tooltip},
};
use sanscale::Rect;
use std::time::Instant;

pub(in crate::app) struct TooltipHost {
    pub usage: Tooltip,
    pub info: Tooltip,
    pub target: Info,
}
impl Default for TooltipHost {
    fn default() -> Self {
        Self { usage: Tooltip::default(), info: Tooltip::default(), target: Info::Connection }
    }
}
impl TooltipHost {
    pub fn hint(&mut self, hint: Option<&(Rect, Info)>) {
        if let Some((rect, target)) = hint {
            if !self.target.same_anchor(target) {
                self.info = Tooltip::default();
            }
            self.target = target.clone();
            self.info.region = *rect;
            self.info.hover(true);
            self.usage.dismiss();
        }
    }
    pub fn pin(&mut self, target: Info, rect: Rect) {
        self.usage.dismiss();
        if !self.target.same_anchor(&target) {
            self.info = Tooltip::default();
        }
        self.target = target;
        self.info.region = rect;
        self.info.pinned = true;
        self.info.suppressed = false;
    }
    pub fn dismiss(&mut self) {
        self.usage.dismiss();
        self.info.dismiss();
    }
    pub fn update(&mut self) -> bool {
        self.usage.tick() | self.info.tick()
    }
    pub fn route(&mut self, event: &Event<'_>) -> bool {
        match *event {
            Event::Back | Event::Key { key: "Escape", .. }
                if self.info.pinned || self.info.progress > 0. || self.usage.pinned || self.usage.progress > 0. =>
            {
                self.dismiss();
                true
            }
            Event::Hover(Some(point)) if self.info.contains_card(point) || self.usage.contains_card(point) => {
                self.info.hover(self.info.contains(point));
                self.usage.hover(self.usage.contains(point));
                true
            }
            Event::Down { point, .. } | Event::Context(point) | Event::Middle { point, .. }
                if self.info.contains_card(point) || self.usage.contains_card(point) =>
            {
                true
            }
            _ => false,
        }
    }
    pub fn paint(&mut self, model: &Controller, renderer: &mut Renderer, layer: &mut Layer, bounds: Rect, scale: f32) {
        if self.usage.progress > 0. && self.usage.region.width > 0. {
            self.usage.frame(renderer, layer, "usage", bounds, scale, 320., true);
        }
        if self.info.progress <= 0. || self.info.region.width <= 0. {
            return;
        }
        self.info.content = match &self.target {
            Info::Attachment(_, title, detail) => {
                let mut content = Content::default();
                content.strong(title, crate::tooltip::INK).line().dim(detail);
                content
            }
            Info::Connection => {
                let mut content = model.health.tooltip(&model.connection, &model.native_metrics, Instant::now());
                if let Some(detail) = &model.sync_error {
                    content.line().dim("Content sync failed: ").push(detail, false, crate::tooltip::WARNING);
                }
                if let Some(detail) = &model.transport_error {
                    content.line().dim("Last transport issue: ").push(detail, false, crate::tooltip::WARNING);
                }
                content
            }
            Info::CacheTtl(id) => {
                let Some(session) = model.account.sessions.iter().find(|s| &s.id == id) else { return; };
                model.cache_ttl(session).details()
            }
        };
        let width = if self.target == Info::Connection {
            if bounds.width / scale < 760. { bounds.width / scale - 16. } else { 300. }
        } else if matches!(self.target, Info::Attachment(..)) {
            300.
        } else {
            180.
        };
        self.info.frame(renderer, layer, "info", bounds, scale, width, false);
    }
}
