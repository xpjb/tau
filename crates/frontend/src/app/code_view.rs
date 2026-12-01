//! Directory/code surface, shared by desktop and Android. The renderer owns only
//! visible line paint; the worker owns parsing, and selections use source line IDs.
use super::*;
mod paint;
use sanscale::{Align, BlockKey, Draw, PaintHandle, PaintSpan, ParagraphKey, ParagraphSource, Style};
use std::{borrow::Cow, sync::Arc};
use tau_code_viewer::{Document, Selection};
use tau_net::files::*;
use ui::{
    Event as InputEvent,
    kit::{
        ButtonHit, ButtonStyle, Field, PointerPress, Scroll, key_of, key_pair, paint_button,
        paint_editor, paint_field_box, route_buttons, route_editor, update_editor,
    },
};

pub(super) struct View {
    identity: String,
    lineage: Option<String>,
    session: String,
    generation: u64,
    subscribed: bool,
    seen: Option<Arc<crate::net::files::FileUpdate>>,
    pub(super) path: Option<String>,
    directory: Option<String>,
    parent: Option<String>,
    search_root: Option<String>,
    operation: FileOperation,
    pub(super) search: Option<Editor>,
    index_root: Option<String>,
    index_seen: Option<Arc<crate::net::files::IndexUpdate>>,
    matcher: tau_code_viewer::finder::Matcher,
    matches: Option<Arc<tau_code_viewer::finder::Matches>>,
    match_generation: u64,
    retained_row: Option<(String, f32)>,
    highlighter: tau_code_viewer::finder::Finder,
    show_hidden: bool,
    search_from_chat: bool,
    browse_scroll: Option<(f32, f32)>,
    preview: Option<Arc<Document>>,
    preview_target: Option<String>,
    preview_error: Option<String>,
    preview_loading: bool,
    preview_scroll: Scroll,
    preview_horizontal: Scroll,
    preview_viewport: Rect,
    preview_paints: HashMap<u64, (Vec<PaintSpan>, Option<PaintHandle>)>,
    previews: std::collections::VecDeque<(String, Arc<Document>)>,
    last_click: Option<(String, Instant)>,
    entries: Vec<FileEntry>,
    next: Option<String>,
    pages: Vec<Option<String>>,
    row: usize,
    pub(super) document: Option<Arc<Document>>,
    pub(super) selection: Option<Selection>,
    /// The exact generated reference and its byte position. Never global replace
    /// user prose or other references when a live file moves selected lines.
    pub(super) reference: Option<(usize, String)>,
    reference_sync: Option<bool>,
    pub(super) drag_anchor: Option<u64>,
    pub(super) scroll: Scroll,
    horizontal: Scroll,
    viewport: Rect,
    line_height: f32,
    gutter: f32,
    cursor: usize,
    loading: bool,
    pub(super) error: Option<String>,
    status: String,
    paints: HashMap<u64, (Vec<PaintSpan>, Option<PaintHandle>)>,
}
impl View {
    fn new(model: &Controller, session: String) -> Self {
        Self {
            identity: model.identity.clone(),
            lineage: model.account.source_lineage.clone(),
            session,
            generation: 0, subscribed: false, seen: None,
            path: None, directory: None, parent: None, search_root: None,
            operation: FileOperation::List { after: None },
            search: None, index_root: None, index_seen: None,
            matcher: tau_code_viewer::finder::Matcher::new(model.file_wake()),
            matches: None, match_generation: 0, retained_row: None,
            highlighter: tau_code_viewer::finder::Finder::new(""),
            show_hidden: false, search_from_chat: false, browse_scroll: None,
            preview: None, preview_target: None, preview_error: None, preview_loading: false,
            preview_scroll: Scroll::new(false), preview_horizontal: Scroll::new(true),
            preview_viewport: Rect::new(0., 0., 0., 0.), preview_paints: HashMap::new(),
            previews: Default::default(), last_click: None,
            entries: vec![], next: None, pages: vec![None], row: 0,
            document: None, selection: None, reference: None, reference_sync: None, drag_anchor: None,
            scroll: Scroll::new(false), horizontal: Scroll::new(true),
            viewport: Rect::new(0., 0., 0., 0.), line_height: 24., gutter: 52.,
            cursor: 0, loading: true, error: None, status: String::new(), paints: HashMap::new(),
        }
    }
    fn leave_search(&mut self) -> bool {
        if self.search.take().is_none() { return false; }
        self.path = self.document.as_ref().map(|d| d.path.clone()).or_else(|| self.directory.clone());
        if let Some((v, h)) = self.browse_scroll.take() { self.scroll.value = v; self.horizontal.value = h; }
        self.preview = None;
        self.preview_target = None;
        self.match_generation = self.matcher.cancel();
        true
    }
    fn len(&self) -> usize {
        if self.search.is_some() { self.matches.as_ref().filter(|m| m.generation == self.match_generation).map_or(0, |m| m.rows.len()) }
        else { self.entries.iter().filter(|e| self.show_hidden || !e.name.starts_with('.')).count() }
    }
    fn entry(&self, row: usize) -> Option<FileEntry> {
        if self.search.is_some() {
            let matches = self.matches.as_ref().filter(|m| m.generation == self.match_generation)?;
            let idx = *matches.rows.get(row)?;
            let e = &matches.index.entries[idx];
            Some(FileEntry { path: matches.index.absolute(idx), name: e.path.rsplit('/').next()?.into(), directory: false, symlink: e.symlink })
        } else {
            self.entries.iter().filter(|e| self.show_hidden || !e.name.starts_with('.')).nth(row).cloned()
        }
    }
    fn search_status(&self) -> String {
        let Some(u) = &self.index_seen else { return "Syncing file names…".into(); };
        let Some(index) = &u.index else { return u.error.clone().unwrap_or_else(|| "Syncing file names…".into()); };
        let eligible = if self.show_hidden { index.entries.len() } else { index.visible };
        let matching = self.matches.as_ref().is_none_or(|m| m.generation != self.match_generation);
        let state = if u.error.is_some() { " · cached, sync unavailable" }
            else if u.indexing { " · indexing…" }
            else if u.limited { " · PARTIAL index; narrow with Here" }
            else if matching { " · matching…" }
            else { "" };
        format!("{} / {} files{} · .gitignore{}", self.len(), eligible, state, if self.show_hidden { "" } else { " · hidden off" })
    }
    fn remember_preview(&mut self, path: String, doc: Arc<Document>) {
        self.previews.retain(|(p, _)| p != &path);
        self.previews.push_front((path, doc));
        while self.previews.len() > 8 || self.previews.iter().map(|(_, d)| d.text.len()).sum::<usize>() > 8 * 1024 * 1024 {
            self.previews.pop_back();
        }
    }
    pub(super) fn sent(&mut self) { self.selection = None; self.reference = None; self.reference_sync = None; }
    fn line_at(&self, point: Vec2) -> Option<usize> {
        let doc = self.document.as_ref()?;
        if self.search.is_some() || doc.lines.is_empty() { return None; }
        Some((((point.y - self.viewport.y + self.scroll.value).max(0.) / self.line_height) as usize).min(doc.lines.len() - 1))
    }
    fn clear_paint(&mut self, renderer: &mut Renderer) {
        for (_, (_, paint)) in self.paints.drain().chain(self.preview_paints.drain()) {
            if let Some(p) = paint { renderer.text.drop_paint(p); }
        }
    }
}

fn parent(path: &str) -> Option<String> {
    let path = path.trim_end_matches(['/', '\\']);
    let at = path.rfind(['/', '\\'])?;
    Some(if at == 0 { "/".into() } else { path[..at].into() })
}
fn display_path(path: &str) -> String { path.chars().map(|c| if c.is_control() { '\u{FFFD}' } else { c }).collect() }

struct Source<'a>(&'a str);
impl ParagraphSource for Source<'_> {
    fn paragraph_text(&self, _: usize, _: ParagraphKey) -> Option<Cow<'_, str>> { Some(Cow::Borrowed(self.0)) }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::app) enum Choice {
    Files, FileClose, FileChat, FileHidden, FileSelect(String), FileAccept,
    FileOpen(String, bool), FileUp, FileFindHere, FileFind, FileClear, FileCopy, FilePage(bool),
}

pub(in crate::app) struct CodeBrowser {
    pub view: Option<View>,
    // Small same-source MRU; hidden buffers release paint, picker payloads and interests.
    remembered: std::collections::VecDeque<View>,
    pub pointer: Option<PointerPress>,
    pub composer_bottom: Option<f32>,
}
impl CodeBrowser {
    pub fn new() -> Self { Self { view: None, remembered: Default::default(), pointer: None, composer_bottom: None } }
    fn prune_remembered(&mut self, model: &Controller) {
        self.remembered.retain(|v| v.identity == model.identity && v.lineage == model.account.source_lineage && model.account.sessions.iter().any(|s| s.id == v.session));
    }
}

struct CodeLayout {
    top: f32,
    comments: bool,
    search_rect: Option<Rect>,
    viewport: Rect,
    preview_header_y: Option<f32>,
    preview_viewport: Rect,
    row_height: f32,
    buttons: Vec<(ButtonHit<Choice>, &'static str, Option<(Icon, f32)>, ButtonStyle)>,
    row_hits: Vec<(usize, ButtonHit<Choice>, FileEntry)>,
}

fn layout_code(code: &View, focus: Option<Field>, composer_bottom: Option<f32>, b: Rect, s: f32) -> CodeLayout {
    let comments = code.search.is_none() && code.document.is_some() && (code.selection.is_some() || focus == Some(Field::Composer));
    let bottom = composer_bottom.unwrap_or(b.y + b.height);
    let mut buttons = Vec::new();
    let mut push = |choice: Choice, label: &'static str, icon: Option<(Icon, f32)>, rect: Rect, style: ButtonStyle| {
        buttons.push((ButtonHit::rounded(choice.clone(), key_pair(&"code", &choice), rect, b, 10. * s, true), label, icon, style));
    };
    push(Choice::FileChat, "‹ Chat", None, Rect::new(b.x + 8. * s, b.y + 6. * s, 64. * s, 40. * s), ButtonStyle::Tonal);
    if code.search.is_some() {
        push(Choice::FileFindHere, "Here", None, Rect::new(b.x + 76. * s, b.y + 6. * s, 44. * s, 40. * s), ButtonStyle::Tonal);
    } else if code.parent.is_some() || code.document.is_some() {
        push(Choice::FileUp, "Up", None, Rect::new(b.x + 76. * s, b.y + 6. * s, 44. * s, 40. * s), ButtonStyle::Tonal);
    }
    push(Choice::FileFind, if code.search.is_some() { "Browse" } else { "Find" }, None, Rect::new(b.x + b.width - 104. * s, b.y + 6. * s, 60. * s, 40. * s), if code.search.is_some() { ButtonStyle::Primary } else { ButtonStyle::Tonal });
    push(Choice::FileClose, "", Some((Icon::Close, 18.)), Rect::new(b.x + b.width - 44. * s, b.y + 6. * s, 40. * s, 40. * s), ButtonStyle::Quiet);

    let (search_rect, top) = if code.search.is_some() {
        push(Choice::FileHidden, if code.show_hidden { "✓ Show hidden" } else { "Show hidden" }, None, Rect::new(b.x + 12. * s, b.y + 162. * s, 128. * s, 32. * s), if code.show_hidden { ButtonStyle::Primary } else { ButtonStyle::Tonal });
        (Some(Rect::new(b.x + 12. * s, b.y + 88. * s, b.width - 24. * s, 48. * s)), b.y + 200. * s)
    } else {
        if comments {
            push(Choice::FileCopy, "Copy", None, Rect::new(b.x + b.width - 140. * s, b.y + 84. * s, 62. * s, 40. * s), ButtonStyle::Tonal);
            push(Choice::FileClear, "Clear", None, Rect::new(b.x + b.width - 74. * s, b.y + 84. * s, 62. * s, 40. * s), ButtonStyle::Tonal);
        }
        if code.document.is_none() {
            push(Choice::FileHidden, if code.show_hidden { "✓ Show hidden" } else { "Show hidden" }, None, Rect::new(b.x + b.width - 140. * s, b.y + 84. * s, 128. * s, 32. * s), if code.show_hidden { ButtonStyle::Primary } else { ButtonStyle::Tonal });
        }
        (None, b.y + 124. * s)
    };

    let paging = code.search.is_none() && code.document.is_none() && (code.next.is_some() || code.pages.len() > 1);
    let available = (bottom - top - if paging { 48. * s } else { 0. }).max(1.);
    let row_height = if code.search.is_some() { 36. } else { 44. } * s;
    let list_height = if code.search.is_some() { (available * 0.45).min(8. * row_height).max(1.) } else { available };
    let viewport = Rect::new(b.x, top, b.width, list_height);

    let mut row_hits = Vec::new();
    if code.document.is_none() || code.search.is_some() {
        let scroll_val = code.scroll.value.clamp(0., (code.len() as f32 * row_height - viewport.height).max(0.));
        let first = (scroll_val / row_height) as usize;
        let end = (first + (viewport.height / row_height).ceil() as usize + 1).min(code.len());
        for i in first..end {
            let Some(entry) = code.entry(i) else { continue; };
            let rect = Rect::new(viewport.x + 8. * s, viewport.y + i as f32 * row_height - scroll_val, viewport.width - 20. * s, row_height);
            if crate::render::intersect(rect, viewport).height > 0. {
                let choice = if code.search.is_some() { Choice::FileSelect(entry.path.clone()) } else { Choice::FileOpen(entry.path.clone(), entry.directory) };
                let key = key_pair(&"code_row", &choice);
                row_hits.push((i, ButtonHit::rounded(choice, key, rect, viewport, 0., true), entry));
            }
        }
    }

    let (preview_header_y, preview_viewport) = if code.search.is_some() {
        let hy = viewport.y + viewport.height;
        if code.entry(code.row).is_some() {
            push(Choice::FileAccept, "Open", None, Rect::new(b.x + b.width - 76. * s, hy + 2. * s, 64. * s, 32. * s), ButtonStyle::Tonal);
        }
        (Some(hy), Rect::new(b.x, hy + 36. * s, b.width, (bottom - hy - 36. * s).max(1.)))
    } else {
        (None, Rect::new(0., 0., 0., 0.))
    };
    if paging {
        let y = bottom - 44. * s;
        if code.pages.len() > 1 { push(Choice::FilePage(false), "Previous", None, Rect::new(b.x + 12. * s, y, 88. * s, 40. * s), ButtonStyle::Tonal); }
        if code.next.is_some() { push(Choice::FilePage(true), "Next", None, Rect::new(b.x + b.width - 100. * s, y, 88. * s, 40. * s), ButtonStyle::Tonal); }
    }
    CodeLayout { top, comments, search_rect, viewport, preview_header_y, preview_viewport, row_height, buttons, row_hits }
}

impl App {
    pub(super) fn cancel_code_pointer(&mut self) {
        self.code.pointer = None;
        if self.ui.interact.pressed.is_some_and(|p| p.key == key_of(&"code_surface")) { self.ui.interact.pressed = None; }
        if let Some(c) = &mut self.code.view {
            c.drag_anchor = None;
            c.scroll.stop(); c.horizontal.stop(); c.preview_scroll.stop(); c.preview_horizontal.stop();
            if let Some(ed) = &mut c.search { ed.stop_scrolling(); }
        }
    }

    pub(super) fn close_code(&mut self) {
        if self.code.view.is_some() { self.cancel_code_pointer(); }
        if let Some(mut v) = self.code.view.take() {
            v.clear_paint(&mut self.services.renderer);
            let _ = self.controller.view_files(None);
            if self.ui.interact.focus == Some(Field::CodeSearch) { self.ui.interact.focus = None; }
            if self.ui.native.as_ref().is_some_and(|e| e.field == Field::CodeSearch) { self.ui.native = None; }
            if self.ui.paste.as_ref().is_some_and(|e| e.field == Field::CodeSearch) { self.ui.paste = None; }
            v.leave_search();
            v.subscribed = false; v.seen = None; v.previews.clear(); v.matches = None; v.index_seen = None;
            self.code.remembered.retain(|old| old.session != v.session);
            self.code.remembered.push_front(v);
            self.code.remembered.truncate(4);
        }
        self.code.prune_remembered(&self.controller);
    }

    fn code_request(&mut self) {
        let Some(code) = &mut self.code.view else { return; };
        let preview = code.search.is_some();
        let previous = if preview { code.preview.clone() } else { code.document.clone() };
        let path = if preview { let Some(p) = code.preview_target.clone() else { return; }; Some(p) } else { code.path.clone() };
        let operation = if preview || matches!(code.operation, FileOperation::Open { .. }) {
            FileOperation::Open { revision: previous.as_ref().map(|d| d.revision.clone()) }
        } else { code.operation.clone() };
        code.seen = None;
        if preview { code.preview_loading = true; } else { code.loading = true; }
        match self.controller.view_files_preview(Some(FileRequest { session_id: code.session.clone(), path, operation }), previous, preview) {
            Ok(generation) => {
                code.generation = generation; code.subscribed = true;
                if preview { code.preview_error = None; } else { code.error = None; }
            }
            Err(e) => {
                if preview { code.preview_error = Some(e.to_string()); code.preview_loading = false; }
                else { code.error = Some(e.to_string()); code.loading = false; }
                code.subscribed = false;
            }
        }
        self.ui.dirty = true;
    }

    pub(super) fn code_action(&mut self, action: Choice) -> Result<()> {
        match action {
            Choice::Files => {
                if self.code.view.is_some() { self.close_code(); return Ok(()); }
                let Some(session) = self.controller.account.selected.clone() else { return Ok(()); };
                self.controller.save_chat(&session)?;
                self.cancel_code_pointer();
                self.ui.interact.focus = None;
                self.code.prune_remembered(&self.controller);
                self.code.view = self.code.remembered.iter().position(|v| v.session == session)
                    .and_then(|at| self.code.remembered.remove(at))
                    .or_else(|| Some(View::new(&self.controller, session)));
                self.code_request();
            }
            Choice::FileClose | Choice::FileChat => self.close_code(),
            Choice::FileHidden => {
                if let Some(c) = &mut self.code.view { c.show_hidden = !c.show_hidden; c.scroll.value = 0.; c.row = 0; }
                self.code_query();
            }
            Choice::FileSelect(path) => {
                let Some(c) = &mut self.code.view else { return Ok(()); };
                let double = c.last_click.as_ref().is_some_and(|(p, at)| p == &path && at.elapsed().as_millis() < 350);
                c.last_click = Some((path.clone(), Instant::now()));
                if let Some(m) = &c.matches && m.generation == c.match_generation
                    && let Some(row) = m.rows.iter().position(|&i| m.index.absolute(i) == path)
                { c.row = row; }
                if double { self.code_action(Choice::FileOpen(path, false))?; } else { self.select_preview(); }
            }
            Choice::FileAccept => {
                if let Some(e) = self.code.view.as_ref().and_then(|c| c.entry(c.row)) {
                    self.code_action(Choice::FileOpen(e.path, e.directory))?;
                }
            }
            Choice::FileOpen(path, directory) => {
                self.cancel_code_pointer();
                let Some(c) = &mut self.code.view else { return Ok(()); };
                c.clear_paint(&mut self.services.renderer);
                if self.ui.native.as_ref().is_some_and(|e| e.field == Field::CodeSearch) { self.ui.native = None; }
                if self.ui.paste.as_ref().is_some_and(|e| e.field == Field::CodeSearch) { self.ui.paste = None; }
                let cached = c.previews.iter().find(|(p, _)| p == &path).map(|(_, d)| d.clone());
                c.path = Some(path);
                c.operation = if directory { FileOperation::List { after: None } } else { FileOperation::Open { revision: None } };
                c.search = None; c.browse_scroll = None; c.match_generation = c.matcher.cancel();
                c.document = if directory { None } else { cached };
                c.preview = None; c.preview_target = None; c.selection = None; c.reference = None;
                c.reference_sync = None; c.drag_anchor = None; c.entries.clear(); c.pages = vec![None];
                c.next = None; c.scroll.value = 0.; c.horizontal.value = 0.; c.row = 0; c.cursor = 0;
                self.ui.interact.focus = None;
                self.code_request();
            }
            Choice::FileUp => {
                if let Some(p) = self.code.view.as_ref().and_then(|c| if c.document.is_some() { c.path.as_deref().and_then(parent) } else { c.parent.clone() }) {
                    self.code_action(Choice::FileOpen(p, true))?;
                }
            }
            Choice::FileFindHere => {
                if let Some(c) = &mut self.code.view && c.search.is_some() {
                    c.index_root = c.directory.clone(); c.path = c.index_root.clone();
                    c.index_seen = None; c.matches = None; c.match_generation = c.matcher.cancel();
                    c.retained_row = None; c.row = 0; c.scroll.value = 0.;
                    self.cancel_preview();
                }
            }
            Choice::FileFind => {
                self.cancel_code_pointer();
                let from_chat = self.code.view.is_none();
                if from_chat { self.code_action(Choice::Files)?; }
                let Some(c) = &mut self.code.view else { return Ok(()); };
                if c.search.is_some() { c.search_from_chat = false; self.code_back(); return Ok(()); }
                c.search_from_chat = from_chat;
                c.browse_scroll = Some((c.scroll.value, c.horizontal.value));
                c.clear_paint(&mut self.services.renderer);
                let ed = Editor::line(String::new());
                let native_id = ed.native_id();
                c.search = Some(ed);
                c.path = c.search_root.clone();
                if c.index_root.take().is_some() { c.index_seen = None; c.matches = None; }
                c.loading = false; c.error = None; c.row = 0; c.scroll.value = 0.;
                self.ui.interact.focus = Some(Field::CodeSearch);
                self.cancel_preview();
                self.code_query();
                if self.ui.mobile { self.ui.focus_native(&self.controller, Field::CodeSearch, native_id); }
            }
            Choice::FileClear => {
                if let Some(c) = &mut self.code.view { c.selection = None; c.reference = None; c.reference_sync = None; c.drag_anchor = None; }
                self.ui.interact.focus = None;
            }
            Choice::FileCopy => {
                if let Some(c) = &self.code.view && let (Some(doc), Some(sel)) = (&c.document, &c.selection) && let Some(text) = doc.selected_text(sel) {
                    self.services.platform.push(PlatformAction::Copy(text));
                }
            }
            Choice::FilePage(next) => {
                let Some(c) = &mut self.code.view else { return Ok(()); };
                if next { let Some(n) = c.next.clone() else { return Ok(()); }; c.pages.push(Some(n)); }
                else if c.pages.len() > 1 { c.pages.pop(); }
                else { return Ok(()); }
                c.operation = FileOperation::List { after: c.pages.last().cloned().flatten() };
                c.scroll.value = 0.; c.row = 0; c.entries.clear();
                self.code_request();
            }
        }
        self.ui.dirty = true;
        Ok(())
    }

    pub(super) fn code_back(&mut self) {
        self.cancel_code_pointer();
        if self.code.view.as_ref().is_some_and(|c| c.search.is_some() && c.search_from_chat) { self.close_code(); return; }
        if let Some(c) = &mut self.code.view && c.leave_search() {
            if self.ui.native.as_ref().is_some_and(|e| e.field == Field::CodeSearch) { self.ui.native = None; }
            if self.ui.paste.as_ref().is_some_and(|e| e.field == Field::CodeSearch) { self.ui.paste = None; }
            c.clear_paint(&mut self.services.renderer);
            c.operation = if c.document.is_some() { FileOperation::Open { revision: None } } else { FileOperation::List { after: None } };
            c.entries.clear(); c.pages = vec![None]; c.next = None; c.row = 0;
            self.ui.interact.focus = None;
            self.code_request();
        } else if self.code.view.as_ref().is_some_and(|c| c.document.is_some()) {
            let r = self.code_action(Choice::FileUp);
            self.report(r);
        } else {
            self.close_code();
        }
    }

    fn cancel_preview(&mut self) {
        if let Some(c) = &mut self.code.view {
            if c.subscribed { let _ = self.controller.view_files(None); }
            c.subscribed = false; c.preview = None; c.preview_target = None; c.preview_error = None; c.preview_loading = false;
        }
    }

    fn select_preview(&mut self) {
        let Some(c) = &mut self.code.view else { return; };
        if c.search.is_none() { return; }
        let path = c.entry(c.row).map(|e| e.path);
        if c.preview_target == path { return; }
        c.clear_paint(&mut self.services.renderer);
        c.preview_scroll.value = 0.; c.preview_horizontal.value = 0.;
        if let Some(path) = path {
            c.preview = c.previews.iter().find(|(p, _)| p == &path).map(|(_, d)| d.clone());
            c.preview_target = Some(path);
            if self.ui.window_focused && self.ui.visible && !self.modal_covers_workspace() { self.code_request(); }
        } else {
            self.cancel_preview();
        }
        self.ui.dirty = true;
    }

    pub(super) fn code_query(&mut self) {
        let Some(c) = &mut self.code.view else { return; };
        let Some(search) = &c.search else { return; };
        let q: String = search.value.chars().take(256).collect();
        c.highlighter.query(&q);
        c.match_generation = if let Some(idx) = c.index_seen.as_ref().and_then(|u| u.index.clone()) {
            c.matcher.query(idx, q, c.show_hidden)
        } else { c.matcher.cancel() };
        c.scroll.value = 0.; c.row = 0; c.retained_row = None;
        self.cancel_preview();
        self.ui.dirty = true;
    }

    /// Persist once per completed gesture/live revision. Keep user prose and only replace our own marker.
    pub(super) fn code_reference(&mut self, remove: bool) {
        let Some(c) = &mut self.code.view else { return; };
        if self.controller.account.selected.as_ref() != Some(&c.session) || self.controller.identity != c.identity || (!remove && c.error.is_some()) { return; }
        let next = (!remove).then(|| c.document.as_ref().zip(c.selection.as_ref()).and_then(|(d, s)| s.reference(d)).map(|r| {
            let fence = "`".repeat(r.split(|ch| ch != '`').map(str::len).max().unwrap_or(0) + 1);
            format!("{fence}{r}{fence}\n")
        })).flatten();
        let Some(chat) = self.controller.chats.get(&c.session) else { return; };
        let mut draft = chat.local.draft.clone();
        if let Some((start, old)) = c.reference.take() {
            let at = if draft.get(start..start + old.len()) == Some(old.as_str()) { Some(start) }
                else { let mut m = draft.match_indices(&old); let first = m.next().map(|(a, _)| a); m.next().is_none().then_some(first).flatten() };
            if let Some(start) = at {
                draft.replace_range(start..start + old.len(), next.as_deref().unwrap_or(""));
                c.reference = next.map(|r| (start, r));
            }
        } else if let Some(reference) = next {
            if !draft.is_empty() && !draft.ends_with("\n\n") { draft.push_str(if draft.ends_with('\n') { "\n" } else { "\n\n" }); }
            let start = draft.len();
            draft.push_str(&reference);
            c.reference = Some((start, reference));
        }
        if draft != self.controller.chats[&c.session].local.draft && let Err(e) = self.controller.draft(draft) {
            self.controller.report_error(e);
        }
    }

    pub(super) fn code_tick(&mut self, dt: f32) {
        self.code.prune_remembered(&self.controller);
        let active = self.ui.window_focused && self.ui.visible && !self.modal_covers_workspace();
        let plan = active.then(|| self.controller.account.selected.clone().map(|s| (s, self.code.view.as_ref().and_then(|c| c.index_root.clone())))).flatten();
        if let Err(e) = self.controller.sync_file_index(plan) { self.report(Err(e)); }
        let Some(code) = &self.code.view else { return; };
        if !active && code.subscribed {
            let _ = self.controller.view_files(None);
            self.code.view.as_mut().unwrap().subscribed = false;
        } else if active && (!code.subscribed || code.generation != self.controller.viewer_generation()) && self.controller.epoch.is_some() && (code.search.is_none() || code.preview_target.is_some()) {
            self.code_request();
        }
        if let Some(update) = self.controller.file_index.clone()
            && self.code.view.as_ref().is_some_and(|c| update.session == c.session && update.lineage == c.lineage.as_deref().unwrap_or("") && c.index_seen.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &update)))
        {
            let c = self.code.view.as_mut().unwrap();
            let changed = c.index_seen.as_ref().and_then(|u| u.index.as_ref()).zip(update.index.as_ref()).is_none_or(|(a, b)| !Arc::ptr_eq(a, b));
            if let Some(idx) = &update.index {
                if c.search_root.is_none() && c.index_root.is_none() { c.search_root = Some(idx.root.clone()); }
                if c.directory.is_none() && c.document.is_none() { c.directory = Some(idx.root.clone()); }
                if c.search.is_some() { c.path = Some(idx.root.clone()); }
            }
            c.index_seen = Some(update);
            if changed && c.search.is_some() {
                let selected = c.entry(c.row).map(|e| (e.path, c.scroll.value));
                self.code_query();
                self.code.view.as_mut().unwrap().retained_row = selected;
            }
            self.ui.dirty = true;
        }
        if let Some(c) = &mut self.code.view && let Some(matches) = c.matcher.take() && c.search.is_some() && matches.generation == c.match_generation {
            if let Some((path, scroll)) = c.retained_row.take() && let Some(row) = matches.rows.iter().position(|&i| matches.index.absolute(i) == path) {
                c.row = row; c.scroll.value = scroll;
            }
            c.matches = Some(matches);
            c.row = c.row.min(c.len().saturating_sub(1));
            self.select_preview();
            self.ui.dirty = true;
        }
        if let Some(update) = self.controller.file_update.clone()
            && self.code.view.as_ref().is_some_and(|c| update.generation == c.generation && update.session == c.session && update.lineage == c.lineage.as_deref().unwrap_or("") && c.seen.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &update)))
        {
            let c = self.code.view.as_mut().unwrap();
            c.seen = Some(update.clone());
            c.loading = false;
            let (mut invalidated, mut moved) = (false, false);
            if c.search.is_some() {
                c.preview_loading = false;
                match &update.response {
                    Err(e) => c.preview_error = Some(e.clone()),
                    Ok(FileReply::Text { .. } | FileReply::Unchanged { .. }) => {
                        c.preview_error = None;
                        if let Some(doc) = &update.document {
                            if c.preview.as_ref().is_some_and(|old| old.namespace != doc.namespace) { c.clear_paint(&mut self.services.renderer); }
                            c.preview = Some(doc.clone());
                            if let Some(path) = c.preview_target.clone() { c.remember_preview(path, doc.clone()); }
                        }
                    }
                    _ => {}
                }
            } else {
                match &update.response {
                    Err(e) => { c.error = Some(e.clone()); c.status = "Preview unavailable · retrying".into(); c.drag_anchor = None; }
                    Ok(reply) => {
                        c.error = None;
                        match reply {
                            FileReply::Directory { path, parent, entries, next } => {
                                if c.search_root.is_none() { c.search_root = Some(path.clone()); }
                                c.path = Some(path.clone()); c.directory = Some(path.clone()); c.parent = parent.clone();
                                c.entries = entries.clone(); c.next = next.clone();
                                c.status = "Read only · ignored files remain browsable".into();
                            }
                            FileReply::Index { .. } => {}
                            FileReply::Text { path, .. } | FileReply::Unchanged { path, .. } => {
                                if let Some(doc) = &update.document {
                                    if let Some(id) = c.document.as_ref().and_then(|d| d.lines.get(c.cursor)).map(|l| l.id) && let Some(line) = doc.position(id) { c.cursor = line; }
                                    if let Some(id) = c.document.as_ref().and_then(|d| d.lines.get((c.scroll.value / c.line_height) as usize)).map(|l| l.id) && let Some(line) = doc.position(id) {
                                        c.scroll.value = line as f32 * c.line_height + c.scroll.value % c.line_height;
                                    }
                                    if let Some(sel) = &c.selection {
                                        if sel.range(doc).is_none() { invalidated = true; c.selection = None; c.drag_anchor = None; }
                                        else { moved = true; }
                                    }
                                    if c.document.as_ref().is_some_and(|old| old.namespace != doc.namespace) { c.clear_paint(&mut self.services.renderer); }
                                    c.document = Some(doc.clone());
                                    c.cursor = c.cursor.min(doc.lines.len() - 1);
                                }
                                c.path = Some(path.clone()); c.directory = parent(path);
                                c.status = if invalidated { "Selected text changed · reselect to comment (draft kept)" } else { "Read only · live · select line numbers to comment" }.into();
                            }
                        }
                    }
                }
            }
            c.row = c.row.min(c.len().saturating_sub(1));
            if invalidated { c.reference_sync = Some(true); }
            else if moved && c.reference.is_some() { c.reference_sync = Some(false); }
            self.ui.dirty = true;
        }
        if !self.composing() && let Some(remove) = self.code.view.as_mut().and_then(|c| c.reference_sync.take()) {
            self.code_reference(remove);
            self.ui.dirty = true;
        }
        if active && let Some(p) = self.code.pointer && p.held()
            && self.code.view.as_ref().is_some_and(|c| c.error.is_none() && c.search.is_none() && c.document.is_some() && contains(c.viewport, p.start) && c.drag_anchor.is_none())
        {
            self.code_begin(p.start);
            self.services.platform.push(PlatformAction::Haptic);
        }
        if let Some(c) = &mut self.code.view && c.drag_anchor.is_some() && let Some(p) = self.code.pointer {
            let margin = 16. * self.ui.scale;
            let delta = if p.point.y < c.viewport.y + margin { p.point.y - c.viewport.y - margin }
                else { (p.point.y - c.viewport.y - c.viewport.height + margin).max(0.) };
            let next = (c.scroll.value + delta.clamp(-90. * self.ui.scale, 90. * self.ui.scale) * 12. * dt.min(0.05)).clamp(0., c.scroll.max);
            if next != c.scroll.value {
                c.scroll.value = next;
                self.code_extend(p.point);
                self.ui.dirty = true;
            }
        }
    }

    pub(super) fn update_code(&mut self, dt: f32) {
        let Self { controller, ui, services, code, .. } = self;
        if let Some(v) = &mut code.view {
            ui.dirty |= v.scroll.update(dt, ui.scale) | v.horizontal.update(dt, ui.scale)
                | v.preview_scroll.update(dt, ui.scale) | v.preview_horizontal.update(dt, ui.scale);
            if let Some(search) = &mut v.search { update_editor(search, Field::CodeSearch, true, dt, controller, ui, services); }
        }
    }

    fn code_begin(&mut self, point: Vec2) {
        let Some(c) = &mut self.code.view else { return; };
        let Some(line) = c.line_at(point) else { return; };
        let doc = c.document.as_ref().unwrap();
        c.cursor = line;
        c.selection = Some(Selection::new(doc, line, line));
        c.drag_anchor = Some(doc.lines[line].id);
        c.scroll.stop(); c.horizontal.stop();
        if let Some(p) = &mut self.ui.interact.pressed { p.key = key_of(&"code_surface"); p.claimed = true; }
        self.ui.interact.focus = None;
        self.ui.dirty = true;
    }

    fn code_extend(&mut self, point: Vec2) {
        let Some(c) = &mut self.code.view else { return; };
        let Some(end) = c.line_at(point) else { return; };
        let doc = c.document.as_ref().unwrap();
        let Some(anchor) = c.drag_anchor.and_then(|id| doc.position(id)) else { return; };
        c.selection = Some(Selection::new(doc, anchor, end));
        c.cursor = end;
        self.ui.dirty = true;
    }

    fn code_press(&mut self, id: u64, point: Vec2, touch: bool) -> bool {
        let Some(c) = &self.code.view else { return false; };
        if self.modal_covers_workspace() || c.error.is_some() || c.document.is_none() || c.search.is_some()
            || !contains(c.viewport, point) || touch && point.x > c.viewport.x + c.gutter
        { return false; }
        let press = PointerPress::new(key_of(&"code_surface"), id, point, touch, true, Instant::now());
        self.code.pointer = Some(press);
        self.ui.interact.pressed = Some(press);
        self.code_begin(point);
        true
    }

    fn code_motion(&mut self, id: u64, point: Vec2) -> bool {
        if self.modal_covers_workspace() { return false; }
        let (Some(c), Some(p)) = (&mut self.code.view, &mut self.code.pointer) else { return false; };
        if p.pointer != id || !contains(c.viewport, p.start) { return false; }
        let selecting = c.drag_anchor.is_some();
        p.dragged |= p.past_drag(point, self.ui.scale);
        p.point = point;
        if selecting { self.code_extend(point); }
        self.ui.dirty = true;
        true
    }

    fn code_release(&mut self, id: u64, point: Vec2) -> bool {
        if self.code.view.as_ref().is_none_or(|c| c.drag_anchor.is_none()) || self.code.pointer.is_none_or(|p| p.pointer != id) { return false; }
        self.code_extend(point);
        self.code.view.as_mut().unwrap().drag_anchor = None;
        self.code.pointer = None;
        self.ui.interact.pressed = None;
        self.code_reference(false);
        if !self.ui.mobile { self.ui.interact.focus = Some(Field::Composer); }
        self.ui.dirty = true;
        true
    }

    fn code_key(&mut self, key: &str, ctrl: bool, shift: bool) -> bool {
        if ctrl && matches!(key, "Space" | " ") { let r = self.code_action(Choice::FileFind); self.report(r); return true; }
        let Some(c) = &mut self.code.view else { return false; };
        if key == "Escape" {
            if c.search.is_some() || c.selection.is_none() { self.code_back(); }
            else { let r = self.code_action(Choice::FileClear); self.report(r); }
            self.ui.dirty = true;
            return true;
        }
        if self.ui.interact.focus == Some(Field::Composer) { return false; }
        if ctrl && key.eq_ignore_ascii_case("c") && c.search.is_none() { let r = self.code_action(Choice::FileCopy); self.report(r); return true; }
        if c.document.is_none() || c.search.is_some() {
            let key = if c.search.is_some() {
                if ctrl && matches!(key, "n" | "N" | "j" | "J") || key == "Tab" && !shift { "ArrowDown" }
                else if ctrl && matches!(key, "p" | "P" | "k" | "K") || key == "Tab" && shift { "ArrowUp" }
                else { key }
            } else { key };
            let rh = if c.search.is_some() { 36. } else { 44. } * self.ui.scale;
            let page = (c.viewport.height / rh).floor().max(1.) as usize;
            match key {
                "ArrowUp" | "k" if c.search.is_none() || key == "ArrowUp" => c.row = c.row.saturating_sub(1),
                "ArrowDown" | "j" if c.search.is_none() || key == "ArrowDown" => c.row = (c.row + 1).min(c.len().saturating_sub(1)),
                "PageUp" => c.row = c.row.saturating_sub(page),
                "PageDown" => c.row = (c.row + page).min(c.len().saturating_sub(1)),
                "Home" if c.search.is_none() || ctrl => c.row = 0,
                "End" if c.search.is_none() || ctrl => c.row = c.len().saturating_sub(1),
                "Enter" | "l" if c.search.is_none() || key == "Enter" => {
                    if let Some(e) = c.entry(c.row) { let r = self.code_action(Choice::FileOpen(e.path, e.directory)); self.report(r); }
                    return true;
                }
                "Backspace" | "h" if c.search.is_none() => { let r = self.code_action(Choice::FileUp); self.report(r); return true; }
                _ => return false,
            }
            let top = c.row as f32 * rh;
            if top < c.scroll.value { c.scroll.value = top; }
            else if top + rh > c.scroll.value + c.viewport.height { c.scroll.value = (top + rh - c.viewport.height).min(c.scroll.max); }
            self.select_preview();
        } else {
            if c.error.is_some() && (shift || key == "v") { return true; }
            let doc = c.document.as_ref().unwrap();
            let old = c.cursor;
            let page = (c.viewport.height / c.line_height).floor().max(1.) as usize;
            match key {
                "ArrowUp" | "k" => c.cursor = old.saturating_sub(1),
                "ArrowDown" | "j" => c.cursor = (old + 1).min(doc.lines.len() - 1),
                "PageUp" => c.cursor = old.saturating_sub(page),
                "PageDown" => c.cursor = (old + page).min(doc.lines.len() - 1),
                "Home" => c.cursor = 0,
                "End" => c.cursor = doc.lines.len() - 1,
                "ArrowLeft" => { c.horizontal.value = (c.horizontal.value - 48. * self.ui.scale).max(0.); self.ui.dirty = true; return true; }
                "ArrowRight" => { c.horizontal.value = (c.horizontal.value + 48. * self.ui.scale).min(c.horizontal.max); self.ui.dirty = true; return true; }
                "Backspace" | "h" => { let r = self.code_action(Choice::FileUp); self.report(r); return true; }
                "v" => { c.selection = Some(Selection::new(doc, old, old)); self.code_reference(false); self.ui.dirty = true; return true; }
                _ => return false,
            }
            if shift {
                let anchor = c.selection.as_ref().and_then(|s| doc.position(s.anchor)).unwrap_or(old);
                c.selection = Some(Selection::new(doc, anchor, c.cursor));
            }
            let top = c.cursor as f32 * c.line_height;
            if top < c.scroll.value { c.scroll.value = top; }
            else if top + c.line_height > c.scroll.value + c.viewport.height { c.scroll.value = (top + c.line_height - c.viewport.height).min(c.scroll.max); }
            if shift { self.code_reference(false); }
        }
        self.ui.dirty = true;
        true
    }

    pub(super) fn paint_code(&mut self, layer: &mut Layer, b: Rect) {
        let Some(mut code) = self.code.view.take() else { return; };
        let s = self.ui.scale;
        let layout = layout_code(&code, self.ui.interact.focus, self.code.composer_bottom, b, s);

        layer.rect(Rect::new(b.x, b.y, b.width, 124. * s), color(0x0e141b));
        self.services.renderer.label(layer, if code.search.is_some() { "Find files" } else { "Files" }, Rect::new(b.x + 130. * s, b.y + 15. * s, (b.width - 240. * s).max(1.), 24. * s), 16. * s, color(0xe5eaf0), true);
        self.services.renderer.label(layer, &display_path(code.path.as_deref().unwrap_or("Chat working directory")), Rect::new(b.x + 14. * s, b.y + 54. * s, b.width - 28. * s, 28. * s), 13. * s, color(0xb7c2ce), false);

        if let Some(sr) = layout.search_rect {
            let focused = self.ui.interact.focus == Some(Field::CodeSearch);
            paint_field_box(layer, sr, focused, s);
            let inner = Rect::new(sr.x + 12. * s, sr.y + 10. * s, (sr.width - 24. * s).max(1.), (sr.height - 20. * s).max(1.));
            if let Some(search) = &mut code.search {
                paint_editor(layer, &mut self.services.renderer, search, inner, b, 16. * s, focused, false, "Find files…", false, self.ui.mobile);
            }
            self.services.renderer.label(layer, &code.search_status(), Rect::new(b.x + 14. * s, b.y + 139. * s, b.width - 28. * s, 18. * s), 11. * s, color(0x82909f), false);
            self.services.renderer.label(layer, if self.ui.mobile { "Tap to preview · Open" } else { "↑↓ / Ctrl-N/P · Enter open · Esc back" }, Rect::new(b.x + 150. * s, b.y + 170. * s, (b.width - 164. * s).max(1.), 20. * s), 11. * s, color(0x82909f), false);
        } else {
            let status = code.error.as_deref().unwrap_or(if code.loading { "Loading…" } else { &code.status });
            let range = code.error.is_none().then(|| code.selection.as_ref().zip(code.document.as_ref()).and_then(|(sel, d)| sel.range(d)).map(|r| format!("Lines {}–{}", r.start + 1, r.end))).flatten();
            let sw = (b.width - if layout.comments || code.document.is_none() { 158. * s } else { 28. * s }).max(1.);
            self.services.renderer.label(layer, range.as_deref().unwrap_or(status), Rect::new(b.x + 14. * s, b.y + 94. * s, sw, 24. * s), 12. * s, color(if code.error.is_some() { 0xf2a6a6 } else { 0x82909f }), false);
        }

        code.viewport = layout.viewport;
        let vp = layout.viewport;
        layer.rect(vp, color(0x0b1118));
        layer.rect(Rect::new(b.x, layout.top - s, b.width, s), color(0x2a3541));
        if let Some(doc) = &code.document && code.search.is_none() {
            let sel = code.selection.as_ref().and_then(|s| s.range(doc));
            (code.line_height, code.gutter) = paint::document(doc, sel, &mut code.paints, &mut code.scroll, &mut code.horizontal, vp, layer, &mut self.services.renderer, s, self.ui.mobile);
        } else {
            code.scroll.clamp_max((code.len() as f32 * layout.row_height - vp.height).max(0.));
            let mut visible_rows = HashSet::new();
            for (i, hit, entry) in &layout.row_hits {
                visible_rows.insert(*i);
                if *i == code.row { layer.clipped_rect(hit.rect, color(0x172330), vp); }
                if code.search.is_some() {
                    let name = entry.path.strip_prefix(code.path.as_deref().unwrap_or("")).unwrap_or(&entry.path).trim_start_matches('/').to_owned();
                    paint::matched_label(&mut code, *i, &name, Rect::new(hit.rect.x + 10. * s, hit.rect.y + 9. * s, hit.rect.width - 20. * s, layout.row_height), vp, layer, &mut self.services.renderer, s);
                } else {
                    paint::entry_label(&entry.name, entry.directory, Rect::new(hit.rect.x + 10. * s, hit.rect.y + 11. * s, hit.rect.width - 20. * s, 24. * s), vp, layer, &mut self.services.renderer, s);
                }
                self.ui.interact.highlight(layer, hit.key, hit.rect, hit.corners, hit.clip, hit.enabled, false);
            }
            code.paints.retain(|id, (_, paint)| {
                let keep = visible_rows.contains(&(*id as usize));
                if !keep && let Some(p) = paint.take() { self.services.renderer.text.drop_paint(p); }
                keep
            });
            if code.len() == 0 {
                let text = code.error.as_deref().unwrap_or(if code.loading { "Loading remote files…" }
                    else if code.search.is_some() && code.index_seen.as_ref().is_none_or(|u| u.index.is_none() || u.indexing) { "Syncing file names…" }
                    else if code.search.is_some() && code.matches.as_ref().is_none_or(|m| m.generation != code.match_generation) { "Matching…" }
                    else if code.search.is_some() { "No matching files" }
                    else { "No visible entries on this page" });
                self.services.renderer.label(layer, text, Rect::new(vp.x + 24. * s, vp.y + 32. * s, vp.width - 48. * s, 100. * s), 14. * s, color(0x82909f), false);
            }
        }

        code.preview_viewport = layout.preview_viewport;
        if let Some(hy) = layout.preview_header_y {
            layer.rect(Rect::new(b.x, hy, b.width, 36. * s), color(0x111923));
            let selected = code.entry(code.row);
            let title = selected.as_ref().map(|e| e.path.strip_prefix(code.path.as_deref().unwrap_or("")).unwrap_or(&e.path).trim_start_matches('/')).unwrap_or("Preview");
            self.services.renderer.label(layer, title, Rect::new(b.x + 14. * s, hy + 9. * s, (b.width - 100. * s).max(1.), 24. * s), 12. * s, color(0xb7c2ce), false);
            let preview = layout.preview_viewport;
            layer.rect(preview, color(0x0b1118));
            if let Some(doc) = &code.preview {
                paint::document(doc, None, &mut code.preview_paints, &mut code.preview_scroll, &mut code.preview_horizontal, preview, layer, &mut self.services.renderer, s, self.ui.mobile);
            }
            if code.preview.is_none() || code.preview_error.is_some() {
                let text = code.preview_error.as_deref().unwrap_or(if code.preview_loading { "Loading preview…" } else { "Select a file to preview" });
                layer.rect(Rect::new(preview.x, preview.y, preview.width, 50. * s), color(0x0b1118));
                self.services.renderer.clipped_label(layer, text, Rect::new(preview.x + 14. * s, preview.y + 14. * s, (preview.width - 28. * s).max(1.), 36. * s), 13. * s, color(0x82909f), false, preview);
            }
            code.preview_scroll.paint(layer, preview, s, &self.ui.interact, key_of(&"code_preview_v"));
        }

        for (hit, label, icon, style) in &layout.buttons {
            paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, hit, label, *icon, *style, s);
        }
        code.scroll.paint(layer, vp, s, &self.ui.interact, key_of(&"code_v"));
        self.code.view = Some(code);
    }

    pub(super) fn route_code(&mut self, b: Rect, event: &InputEvent<'_>) -> bool {
        if let InputEvent::Text(text) = event && self.ui.interact.focus.is_none() && self.code_key(text, false, false) { return true; }
        if let InputEvent::Key { key, ctrl, shift } = *event && !self.composing() && self.code_key(key, ctrl, shift) { return true; }
        let Some(code) = &self.code.view else { return false; };
        if matches!(event, InputEvent::Back) { self.code_back(); return true; }

        let s = self.ui.scale;
        let layout = layout_code(code, self.ui.interact.focus, self.code.composer_bottom, b, s);

        if let Some(sr) = layout.search_rect && self.code.view.as_ref().is_some_and(|v| v.search.is_some()) {
            let inner = Rect::new(sr.x + 12. * s, sr.y + 10. * s, (sr.width - 24. * s).max(1.), (sr.height - 20. * s).max(1.));
            let Self { controller, ui, services, code, .. } = self;
            let search = code.view.as_mut().unwrap().search.as_mut().unwrap();
            let (handled, edited) = route_editor(search, Field::CodeSearch, sr, inner, true, event, controller, ui, services);
            if edited { self.code_query(); }
            if handled { return true; }
        }
        if let Some(c) = &mut self.code.view {
            if c.search.is_some() && c.preview_scroll.bar_event(layout.preview_viewport, s, key_of(&"code_preview_v"), event, &mut self.ui.interact) { return true; }
            if c.scroll.bar_event(layout.viewport, s, key_of(&"code_v"), event, &mut self.ui.interact) { return true; }
        }
        let mut all_hits: Vec<ButtonHit<Choice>> = layout.buttons.into_iter().map(|(h, ..)| h).collect();
        all_hits.extend(layout.row_hits.into_iter().map(|(_, h, _)| h));
        let (child, clicked, _) = route_buttons(&all_hits, event, s, &mut self.ui.interact);
        if let Some(choice) = clicked { let r = self.code_action(choice); self.report(r); return true; }

        match *event {
            InputEvent::Down { pointer, point, touch } => {
                if !child && self.code_press(pointer, point, touch) { return true; }
                if contains(layout.viewport, point) {
                    self.code.pointer = Some(PointerPress::new(key_of(&"code_surface"), pointer, point, touch, false, Instant::now()));
                }
            }
            InputEvent::Move { pointer, point } => {
                if self.code.view.as_ref().is_some_and(|v| v.drag_anchor.is_some()) && self.code_motion(pointer, point) { return true; }
                if let Some(p) = &mut self.code.pointer && p.pointer == pointer {
                    p.dragged |= p.past_drag(point, s);
                    p.point = point;
                }
            }
            InputEvent::Up { pointer, point } => {
                if self.code_release(pointer, point) { return true; }
                if self.code.pointer.is_some_and(|p| p.pointer == pointer) { self.code.pointer = None; }
            }
            InputEvent::Wheel { horizontal, point, .. } => {
                let Some(c) = &mut self.code.view else { return false; };
                return if c.search.is_some() && contains(layout.preview_viewport, point) {
                    let (sc, key) = if horizontal { (&mut c.preview_horizontal, "code_preview_h") } else { (&mut c.preview_scroll, "code_preview_v") };
                    sc.event(layout.preview_viewport, s, key_of(&key), event, false, &mut self.ui.interact)
                } else if contains(layout.viewport, point) {
                    let (sc, key) = if horizontal { (&mut c.horizontal, "code_h") } else { (&mut c.scroll, "code_v") };
                    sc.event(layout.viewport, s, key_of(&key), event, false, &mut self.ui.interact)
                } else { false };
            }
            _ => {}
        }
        let Some(c) = &mut self.code.view else { return child; };
        if c.search.is_some() && Scroll::axes_event(&mut c.preview_scroll, &mut c.preview_horizontal, layout.preview_viewport, s, key_of(&"code_preview_v"), key_of(&"code_preview_h"), event, child, &mut self.ui.interact) {
            return true;
        }
        Scroll::axes_event(&mut c.scroll, &mut c.horizontal, layout.viewport, s, key_of(&"code_v"), key_of(&"code_h"), event, child, &mut self.ui.interact)
    }
}
