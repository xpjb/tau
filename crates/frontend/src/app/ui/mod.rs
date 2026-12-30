//! Flat paint + route UI layer: pure layout functions, centralized interaction/ripple state,
//! and direct App routing. No retained widget tree, IDs, or deferred request queues.
use super::{Controller, PlatformAction, Renderer};
use sanscale::{Rect, Vec2};

pub(super) mod attachments;
pub(super) mod composer;
pub(super) mod header;
pub(super) mod kit;
pub(super) mod message_row;
pub(super) mod modal;
pub(super) mod notice;
pub(super) mod settings;
pub(super) mod sidebar;
pub(super) mod tooltips;
pub(super) mod transcript;
pub(super) mod workspace;

pub(super) use attachments::AttachmentBrowser;
pub(super) use composer::Composer;
#[cfg(not(target_os = "android"))]
pub(super) use kit::Cursor;
pub(super) use kit::{Field, Scroll, UiInteract};
pub(super) use modal::{ImageSpec, Menu, MenuChoice, Modal, ModalAction, ModalSpec, Operation, TopicEdit};
pub(crate) use settings::SettingsTab;
pub(super) use sidebar::Sidebar;
pub(super) use tooltips::TooltipHost;
pub(super) use transcript::Transcript;

#[cfg_attr(target_os = "android", allow(dead_code))]
pub(super) enum Event<'a> {
    Down { pointer: u64, point: Vec2, touch: bool },
    Move { pointer: u64, point: Vec2 },
    Up { pointer: u64, point: Vec2 },
    Hover(Option<Vec2>),
    Wheel { amount: f32, horizontal: bool, point: Vec2, precise: bool },
    Key { key: &'a str, ctrl: bool, shift: bool },
    Text(&'a str),
    Preedit(&'a str, Option<(usize, usize)>),
    PasteField { field: Field, text: &'a str },
    Back,
    Context(Vec2),
    Middle { pressed: bool, point: Vec2 },
}

pub(super) struct NativeEdit {
    pub token: u64,
    pub field: Field,
    identity: String,
    lineage: Option<String>,
    session: Option<String>,
    session_bound: bool,
}
impl NativeEdit {
    pub fn new(token: u64, field: Field, model: &Controller) -> Self {
        Self {
            token, field, identity: model.identity.clone(),
            lineage: model.account.source_lineage.clone(), session: model.account.selected.clone(),
            session_bound: field.is_session_bound(),
        }
    }
    pub fn matches(&self, token: u64, model: &Controller) -> bool {
        self.token == token
            && self.identity == model.identity
            && self.lineage == model.account.source_lineage
            && (!self.session_bound || self.session == model.account.selected)
    }
}

pub(super) struct Services {
    pub(super) renderer: Renderer,
    pub(super) platform: Vec<PlatformAction>,
    pub(super) transfers: super::attachments::Transfers,
    pub(super) wake: super::CounterTicker,
    pub(super) wake_cb: super::Wake,
    pub(super) dot_color: u32,
    pub(super) ops_server: String,
    pub(super) updater: chad_ops::updater::Updater,
    pub(super) feedback: chad_ops::feedback::FeedbackSender,
}

pub(crate) struct Ui {
    pub(crate) size: (u32, u32),
    pub(crate) origin: Vec2,
    pub(crate) scale: f32,
    pub(crate) mobile: bool,
    pub(crate) window_focused: bool,
    pub(crate) pointer_shift: bool,
    pub(super) input_serial: u64,
    pub(crate) visible: bool,
    pub(crate) dirty: bool,
    pub(super) interact: UiInteract,
    pub(super) hint: Option<(Rect, super::Info)>,
    pub(super) return_to: Option<(String, Option<String>, Option<String>)>,
    pub(super) native: Option<NativeEdit>,
    pub(super) paste: Option<NativeEdit>,
    pub(super) input_request: u64,
}
impl Ui {
    pub fn new(size: (u32, u32), mobile: bool) -> Self {
        Self {
            size,
            origin: Vec2::new(0., 0.),
            scale: 1.,
            mobile,
            window_focused: true,
            pointer_shift: false,
            input_serial: 0,
            visible: true,
            dirty: true,
            interact: UiInteract::default(),
            hint: None,
            return_to: None,
            native: None,
            paste: None,
            input_request: 0,
        }
    }
    pub fn bounds(&self) -> Rect {
        Rect::new(self.origin.x, self.origin.y, self.size.0 as f32, self.size.1 as f32)
    }
    pub(in crate::app) fn focus_native(&mut self, model: &Controller, field: Field, native_id: u64) {
        self.input_request += 1;
        self.native = Some(NativeEdit::new(native_id, field, model));
    }
    pub(in crate::app) fn request_paste(&mut self, model: &Controller, field: Field, platform: &mut Vec<PlatformAction>) {
        self.input_request += 1;
        let token = self.input_request;
        self.paste = Some(NativeEdit::new(token, field, model));
        platform.push(PlatformAction::Paste { token });
    }
    pub fn clear_focus(&mut self) {
        self.interact.focus = None;
        self.native = None;
        self.paste = None;
    }
    pub(in crate::app) fn clear_field(&mut self, field: Field) {
        if self.interact.focus == Some(field) { self.interact.focus = None; }
        if self.native.as_ref().is_some_and(|e| e.field == field) { self.native = None; }
        if self.paste.as_ref().is_some_and(|e| e.field == field) { self.paste = None; }
    }
    pub fn cancel(&mut self) {
        self.input_serial = self.input_serial.wrapping_add(1);
        self.interact.cancel();
        self.hint = None;
        self.dirty = true;
    }
    pub fn navigation_changed(&mut self) {
        if self.native.as_ref().is_some_and(|e| e.session_bound) { self.native = None; }
        if self.paste.as_ref().is_some_and(|e| e.session_bound) { self.paste = None; }
        if self.interact.focus.is_some_and(Field::is_session_bound) { self.interact.focus = None; }
    }
}
