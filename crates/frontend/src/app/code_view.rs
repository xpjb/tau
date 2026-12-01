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
        paint_editor, route_buttons, route_editor, update_editor,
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
            generation: 0,
            subscribed: false,
            seen: None,
            path: None,
            directory: None,
            parent: None,
            search_root: None,
            operation: FileOperation::List { after: None },
            search: None,
            index_root: None,
            index_seen: None,
            matcher: tau_code_viewer::finder::Matcher::new(model.file_wake()),
            matches: None,
            match_generation: 0,
            retained_row: None,
            highlighter: tau_code_viewer::finder::Finder::new(""),
            show_hidden: false,
            search_from_chat: false,
            browse_scroll: None,
            preview: None,
            preview_target: None,
            preview_error: None,
            preview_loading: false,
            preview_scroll: Scroll::new(false),
            preview_horizontal: Scroll::new(true),
            preview_viewport: Rect::new(0., 0., 0., 0.),
            preview_paints: HashMap::new(),
            previews: Default::default(),
            last_click: None,
            entries: vec![],
            next: None,
            pages: vec![None],
            row: 0,
            document: None,
            selection: None,
            reference: None,
            reference_sync: None,
            drag_anchor: None,
            scroll: Scroll::new(false),
            horizontal: Scroll::new(true),
            viewport: Rect::new(0., 0., 0., 0.),
            line_height: 24.,
            gutter: 52.,
            cursor: 0,
            loading: true,
            error: None,
            status: String::new(),
            paints: HashMap::new(),
        }
    }
    fn leave_search(&mut self) -> bool {
        if self.search.take().is_none() {
            return false;
        }
        self.path = self.document.as_ref().map(|d| d.path.clone()).or_else(|| self.directory.clone());
        if let Some((vertical, horizontal)) = self.browse_scroll.take() {
            self.scroll.value = vertical;
            self.horizontal.value = horizontal;
        }
        self.preview = None;
        self.preview_target = None;
        self.match_generation = self.matcher.cancel();
        true
    }
    fn len(&self) -> usize {
        if self.search.is_some() {
            self.matches.as_ref().filter(|m| m.generation == self.match_generation).map_or(0, |m| m.rows.len())
        } else {
            self.entries.iter().filter(|e| self.show_hidden || !e.name.starts_with('.')).count()
        }
    }
    fn entry(&self, row: usize) -> Option<FileEntry> {
        if self.search.is_some() {
            let matches = self.matches.as_ref().filter(|m| m.generation == self.match_generation)?;
            let index = *matches.rows.get(row)?;
            let entry = &matches.index.entries[index];
            Some(FileEntry {
                path: matches.index.absolute(index),
                name: entry.path.rsplit('/').next()?.into(),
                directory: false,
                symlink: entry.symlink,
            })
        } else {
            self.entries.iter().filter(|e| self.show_hidden || !e.name.starts_with('.')).nth(row).cloned()
        }
    }
    fn search_status(&self) -> String {
        let Some(update) = &self.index_seen else {
            return "Syncing file names…".into();
        };
        let Some(index) = &update.index else {
            return update.error.clone().unwrap_or_else(|| "Syncing file names…".into());
        };
        let eligible = if self.show_hidden { index.entries.len() } else { index.visible };
        let matching = self.matches.as_ref().is_none_or(|m| m.generation != self.match_generation);
        let state = if update.error.is_some() {
            " · cached, sync unavailable"
        } else if update.indexing {
            " · indexing…"
        } else if update.limited {
            " · PARTIAL index; narrow with Here"
        } else if matching {
            " · matching…"
        } else {
            ""
        };
        format!(
            "{} / {} files{} · .gitignore{}",
            self.len(),
            eligible,
            state,
            if self.show_hidden { "" } else { " · hidden off" }
        )
    }
    fn remember_preview(&mut self, path: String, doc: Arc<Document>) {
        self.previews.retain(|(p, _)| p != &path);
        self.previews.push_front((path, doc));
        while self.previews.len() > 8
            || self.previews.iter().map(|(_, d)| d.text.len()).sum::<usize>() > 8 * 1024 * 1024
        {
            self.previews.pop_back();
        }
    }
    pub(super) fn sent(&mut self) {
        self.selection = None;
        self.reference = None;
        self.reference_sync = None;
    }
    fn line_at(&self, point: Vec2) -> Option<usize> {
        let doc = self.document.as_ref()?;
        if self.search.is_some() || doc.lines.is_empty() {
            return None;
        }
        Some(((point.y - self.viewport.y + self.scroll.value).max(0.) / self.line_height) as usize)
            .map(|n| n.min(doc.lines.len() - 1))
    }
    fn clear_paint(&mut self, renderer: &mut Renderer) {
        for (_, (_, paint)) in self.paints.drain().chain(self.preview_paints.drain()) {
            if let Some(paint) = paint {
                renderer.text.drop_paint(paint);
            }
        }
    }
}

fn parent(path: &str) -> Option<String> {
    let path = path.trim_end_matches(['/', '\\']);
    let at = path.rfind(['/', '\\'])?;
    Some(if at == 0 { "/".into() } else { path[..at].into() })
}

fn display_path(path: &str) -> String {
    path.chars().map(|c| if c.is_control() { '\u{FFFD}' } else { c }).collect()
}

struct Source<'a>(&'a str);
impl ParagraphSource for Source<'_> {
    fn paragraph_text(&self, _: usize, _: ParagraphKey) -> Option<Cow<'_, str>> {
        Some(Cow::Borrowed(self.0))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::app) enum Choice {
    Files,
    FileClose,
    FileChat,
    FileHidden,
    FileSelect(String),
    FileAccept,
    FileOpen(String, bool),
    FileUp,
    FileFindHere,
    FileFind,
    FileClear,
    FileCopy,
    FilePage(bool),
}

pub(in crate::app) struct CodeBrowser {
    pub view: Option<View>,
    // A small same-source MRU, not live background viewers. Hidden buffers keep
    // reading/selection state but release paint, picker payloads and interests.
    remembered: std::collections::VecDeque<View>,
    pub pointer: Option<Pointer>,
    pub composer_bottom: Option<f32>,
}
impl CodeBrowser {
    pub fn new() -> Self {
        Self {
            view: None,
            remembered: Default::default(),
            pointer: None,
            composer_bottom: None,
        }
    }
    fn prune_remembered(&mut self, model: &Controller) {
        self.remembered.retain(|view| {
            view.identity == model.identity
                && view.lineage == model.account.source_lineage
                && model.account.sessions.iter().any(|s| s.id == view.session)
        });
    }
}

struct CodeLayout {
    top: f32,
    bottom: f32,
    paging: bool,
    comments: bool,
    search_rect: Option<Rect>,
    viewport: Rect,
    preview_header_y: Option<f32>,
    preview_viewport: Rect,
    row_height: f32,
    buttons: Vec<(ButtonHit<Choice>, String, Option<(Icon, f32)>, ButtonStyle)>,
    row_hits: Vec<(usize, ButtonHit<Choice>, FileEntry)>,
}

fn layout_code(code: &View, focus: Option<Field>, composer_bottom: Option<f32>, b: Rect, s: f32) -> CodeLayout {
    let comments = code.search.is_none()
        && code.document.is_some()
        && (code.selection.is_some() || focus == Some(Field::Composer));
    let bottom = composer_bottom.unwrap_or(b.y + b.height);
    let mut buttons = Vec::new();
    let mut push = |choice: Choice, label: &str, icon: Option<(Icon, f32)>, rect: Rect, style: ButtonStyle| {
        let key = key_pair(&"code", &choice);
        let hit = ButtonHit::rounded(choice, key, rect, b, 10. * s, true);
        buttons.push((hit, label.to_owned(), icon, style));
    };

    push(Choice::FileChat, "‹ Chat", None, Rect::new(b.x + 8. * s, b.y + 6. * s, 64. * s, 40. * s), ButtonStyle::Tonal);
    if code.search.is_some() {
        push(Choice::FileFindHere, "Here", None, Rect::new(b.x + 76. * s, b.y + 6. * s, 44. * s, 40. * s), ButtonStyle::Tonal);
    } else if code.parent.is_some() || code.document.is_some() {
        push(Choice::FileUp, "Up", None, Rect::new(b.x + 76. * s, b.y + 6. * s, 44. * s, 40. * s), ButtonStyle::Tonal);
    }
    push(
        Choice::FileFind,
        if code.search.is_some() { "Browse" } else { "Find" },
        None,
        Rect::new(b.x + b.width - 104. * s, b.y + 6. * s, 60. * s, 40. * s),
        if code.search.is_some() { ButtonStyle::Primary } else { ButtonStyle::Tonal },
    );
    push(
        Choice::FileClose,
        "",
        Some((Icon::Close, 18.)),
        Rect::new(b.x + b.width - 44. * s, b.y + 6. * s, 40. * s, 40. * s),
        ButtonStyle::Quiet,
    );

    let (search_rect, top) = if code.search.is_some() {
        push(
            Choice::FileHidden,
            if code.show_hidden { "✓ Show hidden" } else { "Show hidden" },
            None,
            Rect::new(b.x + 12. * s, b.y + 162. * s, 128. * s, 32. * s),
            if code.show_hidden { ButtonStyle::Primary } else { ButtonStyle::Tonal },
        );
        (Some(Rect::new(b.x + 12. * s, b.y + 88. * s, b.width - 24. * s, 48. * s)), b.y + 200. * s)
    } else {
        if comments {
            push(Choice::FileCopy, "Copy", None, Rect::new(b.x + b.width - 140. * s, b.y + 84. * s, 62. * s, 40. * s), ButtonStyle::Tonal);
            push(Choice::FileClear, "Clear", None, Rect::new(b.x + b.width - 74. * s, b.y + 84. * s, 62. * s, 40. * s), ButtonStyle::Tonal);
        }
        if code.document.is_none() {
            push(
                Choice::FileHidden,
                if code.show_hidden { "✓ Show hidden" } else { "Show hidden" },
                None,
                Rect::new(b.x + b.width - 140. * s, b.y + 84. * s, 128. * s, 32. * s),
                if code.show_hidden { ButtonStyle::Primary } else { ButtonStyle::Tonal },
            );
        }
        (None, b.y + 124. * s)
    };

    let paging = code.search.is_none() && code.document.is_none() && (code.next.is_some() || code.pages.len() > 1);
    let available = (bottom - top - if paging { 48. * s } else { 0. }).max(1.);
    let row_height = if code.search.is_some() { 36. * s } else { 44. * s };
    let list_height = if code.search.is_some() { (available * 0.45).min(8. * row_height).max(1.) } else { available };
    let viewport = Rect::new(b.x, top, b.width, list_height);

    let mut row_hits = Vec::new();
    if code.document.is_none() || code.search.is_some() {
        let scroll_max = (code.len() as f32 * row_height - viewport.height).max(0.);
        let scroll_val = code.scroll.value.clamp(0., scroll_max);
        let first = (scroll_val / row_height) as usize;
        let end = (first + (viewport.height / row_height).ceil() as usize + 1).min(code.len());
        for i in first..end {
            let Some(entry) = code.entry(i) else { continue; };
            let y = viewport.y + i as f32 * row_height - scroll_val;
            let rect = Rect::new(viewport.x + 8. * s, y, viewport.width - 20. * s, row_height);
            let hit_rect = crate::render::intersect(rect, viewport);
            if hit_rect.height > 0. {
                let choice = if code.search.is_some() {
                    Choice::FileSelect(entry.path.clone())
                } else {
                    Choice::FileOpen(entry.path.clone(), entry.directory)
                };
                let key = key_pair(&"code_row", &choice);
                row_hits.push((i, ButtonHit::rounded(choice, key, rect, viewport, 0., true), entry));
            }
        }
    }

    let (preview_header_y, preview_viewport) = if code.search.is_some() {
        let header_y = viewport.y + viewport.height;
        if code.entry(code.row).is_some() {
            push(Choice::FileAccept, "Open", None, Rect::new(b.x + b.width - 76. * s, header_y + 2. * s, 64. * s, 32. * s), ButtonStyle::Tonal);
        }
        (Some(header_y), Rect::new(b.x, header_y + 36. * s, b.width, (bottom - header_y - 36. * s).max(1.)))
    } else {
        (None, Rect::new(0., 0., 0., 0.))
    };

    if paging {
        let y = bottom - 44. * s;
        if code.pages.len() > 1 {
            push(Choice::FilePage(false), "Previous", None, Rect::new(b.x + 12. * s, y, 88. * s, 40. * s), ButtonStyle::Tonal);
        }
        if code.next.is_some() {
            push(Choice::FilePage(true), "Next", None, Rect::new(b.x + b.width - 100. * s, y, 88. * s, 40. * s), ButtonStyle::Tonal);
        }
    }

    CodeLayout {
        top,
        bottom,
        paging,
        comments,
        search_rect,
        viewport,
        preview_header_y,
        preview_viewport,
        row_height,
        buttons,
        row_hits,
    }
}

impl App {
    pub(super) fn cancel_code_pointer(&mut self) {
        self.code.pointer = None;
        let surface_key = key_of(&"code_surface");
        if self.ui.interact.pressed.is_some_and(|p| p.key == surface_key) {
            self.ui.interact.pressed = None;
        }
        if let Some(code) = &mut self.code.view {
            code.drag_anchor = None;
            code.scroll.stop();
            code.horizontal.stop();
            code.preview_scroll.stop();
            code.preview_horizontal.stop();
            if let Some(ed) = &mut code.search {
                ed.stop_scrolling();
            }
        }
    }

    pub(super) fn close_code(&mut self) {
        if self.code.view.is_some() {
            self.cancel_code_pointer();
        }
        if let Some(mut view) = self.code.view.take() {
            view.clear_paint(&mut self.services.renderer);
            let _ = self.controller.view_files(None);
            if self.ui.interact.focus == Some(Field::CodeSearch) {
                self.ui.interact.focus = None;
            }
            if self.ui.native.as_ref().is_some_and(|e| e.field == Field::CodeSearch) {
                self.ui.native = None;
            }
            if self.ui.paste.as_ref().is_some_and(|e| e.field == Field::CodeSearch) {
                self.ui.paste = None;
            }
            view.leave_search();
            view.subscribed = false;
            view.seen = None;
            view.previews.clear();
            view.matches = None;
            view.index_seen = None;
            self.code.remembered.retain(|old| old.session != view.session);
            self.code.remembered.push_front(view);
            self.code.remembered.truncate(4);
        }
        self.code.prune_remembered(&self.controller);
    }

    fn code_request(&mut self) {
        let Some(code) = &mut self.code.view else {
            return;
        };
        let preview = code.search.is_some();
        let previous = if preview { code.preview.clone() } else { code.document.clone() };
        let path = if preview {
            let Some(path) = code.preview_target.clone() else {
                return;
            };
            Some(path)
        } else {
            code.path.clone()
        };
        let operation = if preview || matches!(code.operation, FileOperation::Open { .. }) {
            FileOperation::Open { revision: previous.as_ref().map(|d| d.revision.clone()) }
        } else {
            code.operation.clone()
        };
        let request = FileRequest { session_id: code.session.clone(), path, operation };
        code.seen = None;
        if preview {
            code.preview_loading = true;
        } else {
            code.loading = true;
        }
        match self.controller.view_files_preview(Some(request), previous, preview) {
            Ok(generation) => {
                code.generation = generation;
                code.subscribed = true;
                if preview {
                    code.preview_error = None;
                } else {
                    code.error = None;
                }
            }
            Err(error) => {
                if preview {
                    code.preview_error = Some(error.to_string());
                    code.preview_loading = false;
                } else {
                    code.error = Some(error.to_string());
                    code.loading = false;
                }
                code.subscribed = false;
            }
        }
        self.ui.dirty = true;
    }

    pub(super) fn code_action(&mut self, action: Choice) -> Result<()> {
        match action {
            Choice::Files => {
                if self.code.view.is_some() {
                    self.close_code();
                    return Ok(());
                }
                let Some(session) = self.controller.account.selected.clone() else {
                    return Ok(());
                };
                self.controller.save_chat(&session)?;
                self.cancel_code_pointer();
                self.ui.interact.focus = None;
                self.code.prune_remembered(&self.controller);
                self.code.view = self
                    .code
                    .remembered
                    .iter()
                    .position(|view| view.session == session)
                    .and_then(|at| self.code.remembered.remove(at))
                    .or_else(|| Some(View::new(&self.controller, session)));
                self.code_request();
            }
            Choice::FileClose | Choice::FileChat => {
                self.close_code();
            }
            Choice::FileHidden => {
                if let Some(code) = &mut self.code.view {
                    code.show_hidden = !code.show_hidden;
                    code.scroll.value = 0.;
                    code.row = 0;
                }
                self.code_query();
            }
            Choice::FileSelect(path) => {
                let Some(code) = &mut self.code.view else {
                    return Ok(());
                };
                let double = code
                    .last_click
                    .as_ref()
                    .is_some_and(|(p, at)| p == &path && at.elapsed().as_millis() < 350);
                code.last_click = Some((path.clone(), Instant::now()));
                if let Some(matches) = &code.matches
                    && matches.generation == code.match_generation
                    && let Some(row) = matches.rows.iter().position(|&i| matches.index.absolute(i) == path)
                {
                    code.row = row;
                }
                if double {
                    self.code_action(Choice::FileOpen(path, false))?;
                } else {
                    self.select_preview();
                }
            }
            Choice::FileAccept => {
                if let Some(entry) = self.code.view.as_ref().and_then(|c| c.entry(c.row)) {
                    self.code_action(Choice::FileOpen(entry.path, entry.directory))?;
                }
            }
            Choice::FileOpen(path, directory) => {
                self.cancel_code_pointer();
                let Some(code) = &mut self.code.view else {
                    return Ok(());
                };
                code.clear_paint(&mut self.services.renderer);
                if self.ui.native.as_ref().is_some_and(|e| e.field == Field::CodeSearch) {
                    self.ui.native = None;
                }
                if self.ui.paste.as_ref().is_some_and(|e| e.field == Field::CodeSearch) {
                    self.ui.paste = None;
                }
                let cached = code.previews.iter().find(|(p, _)| p == &path).map(|(_, doc)| doc.clone());
                code.path = Some(path);
                code.operation = if directory {
                    FileOperation::List { after: None }
                } else {
                    FileOperation::Open { revision: None }
                };
                code.search = None;
                code.browse_scroll = None;
                code.match_generation = code.matcher.cancel();
                code.document = if directory { None } else { cached };
                code.preview = None;
                code.preview_target = None;
                code.selection = None;
                code.reference = None;
                code.reference_sync = None;
                code.drag_anchor = None;
                code.entries.clear();
                code.pages = vec![None];
                code.next = None;
                code.scroll.value = 0.;
                code.horizontal.value = 0.;
                code.row = 0;
                code.cursor = 0;
                self.ui.interact.focus = None;
                self.code_request();
            }
            Choice::FileUp => {
                if let Some(path) = self.code.view.as_ref().and_then(|c| {
                    if c.document.is_some() {
                        c.path.as_deref().and_then(parent)
                    } else {
                        c.parent.clone()
                    }
                }) {
                    self.code_action(Choice::FileOpen(path, true))?;
                }
            }
            Choice::FileFindHere => {
                if let Some(code) = &mut self.code.view
                    && code.search.is_some()
                {
                    code.index_root = code.directory.clone();
                    code.path = code.index_root.clone();
                    code.index_seen = None;
                    code.matches = None;
                    code.match_generation = code.matcher.cancel();
                    code.retained_row = None;
                    code.row = 0;
                    code.scroll.value = 0.;
                    self.cancel_preview();
                }
            }
            Choice::FileFind => {
                self.cancel_code_pointer();
                let from_chat = self.code.view.is_none();
                if from_chat {
                    self.code_action(Choice::Files)?;
                }
                let Some(code) = &mut self.code.view else {
                    return Ok(());
                };
                if code.search.is_some() {
                    code.search_from_chat = false;
                    self.code_back();
                    return Ok(());
                }
                code.search_from_chat = from_chat;
                code.browse_scroll = Some((code.scroll.value, code.horizontal.value));
                code.clear_paint(&mut self.services.renderer);
                let editor = Editor::line(String::new());
                let native_id = editor.native_id();
                code.search = Some(editor);
                code.path = code.search_root.clone();
                if code.index_root.take().is_some() {
                    code.index_seen = None;
                    code.matches = None;
                }
                code.loading = false;
                code.error = None;
                code.row = 0;
                code.scroll.value = 0.;
                self.ui.interact.focus = Some(Field::CodeSearch);
                self.cancel_preview();
                self.code_query();
                if self.ui.mobile {
                    self.ui.focus_native(&self.controller, Field::CodeSearch, native_id);
                }
            }
            Choice::FileClear => {
                if let Some(code) = &mut self.code.view {
                    code.selection = None;
                    code.reference = None;
                    code.reference_sync = None;
                    code.drag_anchor = None;
                }
                self.ui.interact.focus = None;
            }
            Choice::FileCopy => {
                if let Some(code) = &self.code.view
                    && let (Some(doc), Some(selection)) = (&code.document, &code.selection)
                    && let Some(text) = doc.selected_text(selection)
                {
                    self.services.platform.push(PlatformAction::Copy(text));
                }
            }
            Choice::FilePage(next) => {
                let Some(code) = &mut self.code.view else {
                    return Ok(());
                };
                if next {
                    if let Some(next) = code.next.clone() {
                        code.pages.push(Some(next));
                    } else {
                        return Ok(());
                    }
                } else if code.pages.len() > 1 {
                    code.pages.pop();
                } else {
                    return Ok(());
                }
                code.operation = FileOperation::List { after: code.pages.last().cloned().flatten() };
                code.scroll.value = 0.;
                code.row = 0;
                code.entries.clear();
                self.code_request();
            }
        }
        self.ui.dirty = true;
        Ok(())
    }

    pub(super) fn code_back(&mut self) {
        self.cancel_code_pointer();
        if self.code.view.as_ref().is_some_and(|c| c.search.is_some() && c.search_from_chat) {
            self.close_code();
            return;
        }
        if let Some(code) = &mut self.code.view
            && code.leave_search()
        {
            if self.ui.native.as_ref().is_some_and(|e| e.field == Field::CodeSearch) {
                self.ui.native = None;
            }
            if self.ui.paste.as_ref().is_some_and(|e| e.field == Field::CodeSearch) {
                self.ui.paste = None;
            }
            code.clear_paint(&mut self.services.renderer);
            code.operation = if code.document.is_some() {
                FileOperation::Open { revision: None }
            } else {
                FileOperation::List { after: None }
            };
            code.entries.clear();
            code.pages = vec![None];
            code.next = None;
            code.row = 0;
            self.ui.interact.focus = None;
            self.code_request();
        } else if self.code.view.as_ref().is_some_and(|c| c.document.is_some()) {
            let result = self.code_action(Choice::FileUp);
            self.report(result);
        } else {
            self.close_code();
        }
    }

    fn cancel_preview(&mut self) {
        if let Some(code) = &mut self.code.view {
            if code.subscribed {
                let _ = self.controller.view_files(None);
            }
            code.subscribed = false;
            code.preview = None;
            code.preview_target = None;
            code.preview_error = None;
            code.preview_loading = false;
        }
    }

    fn select_preview(&mut self) {
        let Some(code) = &mut self.code.view else {
            return;
        };
        if code.search.is_none() {
            return;
        }
        let path = code.entry(code.row).map(|e| e.path);
        if code.preview_target == path {
            return;
        }
        code.clear_paint(&mut self.services.renderer);
        code.preview_scroll.value = 0.;
        code.preview_horizontal.value = 0.;
        if let Some(path) = path {
            code.preview = code.previews.iter().find(|(p, _)| p == &path).map(|(_, d)| d.clone());
            code.preview_target = Some(path);
            if self.ui.window_focused && self.ui.visible && !self.modal_covers_workspace() {
                self.code_request();
            }
        } else {
            self.cancel_preview();
        }
        self.ui.dirty = true;
    }

    pub(super) fn code_query(&mut self) {
        let Some(code) = &mut self.code.view else {
            return;
        };
        let Some(search) = &code.search else {
            return;
        };
        let query: String = search.value.chars().take(256).collect();
        code.highlighter.query(&query);
        let index = code.index_seen.as_ref().and_then(|u| u.index.clone());
        code.match_generation = if let Some(index) = index {
            code.matcher.query(index, query, code.show_hidden)
        } else {
            code.matcher.cancel()
        };
        code.scroll.value = 0.;
        code.row = 0;
        code.retained_row = None;
        self.cancel_preview();
        self.ui.dirty = true;
    }

    /// Persist once per completed gesture/live revision, not on every pointer
    /// motion. Keep a user's draft and only replace our own still-intact marker.
    pub(super) fn code_reference(&mut self, remove: bool) {
        let Some(code) = &mut self.code.view else {
            return;
        };
        if self.controller.account.selected.as_ref() != Some(&code.session)
            || self.controller.identity != code.identity
        {
            return;
        }
        if !remove && code.error.is_some() {
            return;
        }
        let next = if remove {
            None
        } else {
            code.document.as_ref().zip(code.selection.as_ref()).and_then(|(d, s)| s.reference(d)).map(|r| {
                let fence = "`".repeat(r.split(|c| c != '`').map(str::len).max().unwrap_or(0) + 1);
                format!("{fence}{r}{fence}\n")
            })
        };
        let Some(chat) = self.controller.chats.get(&code.session) else {
            return;
        };
        let mut draft = chat.local.draft.clone();
        let old = code.reference.take();
        if let Some((start, old)) = old {
            let start = if draft.get(start..start + old.len()) == Some(old.as_str()) {
                Some(start)
            } else {
                let mut matches = draft.match_indices(&old);
                let first = matches.next().map(|(at, _)| at);
                if matches.next().is_none() {
                    first
                } else {
                    None
                }
            };
            if let Some(start) = start {
                let replacement = next.as_deref().unwrap_or("");
                draft.replace_range(start..start + old.len(), replacement);
                code.reference = next.map(|r| (start, r));
            }
            // A marker the user edited/removed is no longer ours to rewrite.
        } else if let Some(reference) = next {
            if !draft.is_empty() && !draft.ends_with("\n\n") {
                draft.push_str(if draft.ends_with('\n') { "\n" } else { "\n\n" });
            }
            let start = draft.len();
            draft.push_str(&reference);
            code.reference = Some((start, reference));
        }
        // Rebinding the inline editor fences all native snapshots of older markers.
        if draft != self.controller.chats[&code.session].local.draft {
            if let Err(error) = self.controller.draft(draft) {
                self.controller.report_error(error);
            }
        }
    }

    pub(super) fn code_tick(&mut self, dt: f32) {
        self.code.prune_remembered(&self.controller);
        let active = self.ui.window_focused && self.ui.visible && !self.modal_covers_workspace();
        let plan = if active {
            self.controller
                .account
                .selected
                .clone()
                .map(|session| (session, self.code.view.as_ref().and_then(|c| c.index_root.clone())))
        } else {
            None
        };
        if let Err(error) = self.controller.sync_file_index(plan) {
            self.report(Err(error));
        }
        let Some(code) = &self.code.view else {
            return;
        };
        if code.identity != self.controller.identity
            || code.session != self.controller.account.selected.as_deref().unwrap_or("")
            || code.lineage != self.controller.account.source_lineage
        {
            self.close_code();
            self.ui.dirty = true;
            return;
        }
        if !active && code.subscribed {
            let _ = self.controller.view_files(None);
            self.code.view.as_mut().unwrap().subscribed = false;
        } else if active
            && (!code.subscribed || code.generation != self.controller.viewer_generation())
            && self.controller.epoch.is_some()
            && (code.search.is_none() || code.preview_target.is_some())
        {
            self.code_request();
        }
        if let Some(update) = self.controller.file_index.clone()
            && self.code.view.as_ref().is_some_and(|c| {
                update.session == c.session
                    && update.lineage == c.lineage.as_deref().unwrap_or("")
                    && c.index_seen.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &update))
            })
        {
            let code = self.code.view.as_mut().unwrap();
            let changed = code
                .index_seen
                .as_ref()
                .and_then(|u| u.index.as_ref())
                .zip(update.index.as_ref())
                .is_none_or(|(a, b)| !Arc::ptr_eq(a, b));
            if let Some(index) = &update.index {
                if code.search_root.is_none() && code.index_root.is_none() {
                    code.search_root = Some(index.root.clone());
                }
                if code.directory.is_none() && code.document.is_none() {
                    code.directory = Some(index.root.clone());
                }
                if code.search.is_some() {
                    code.path = Some(index.root.clone());
                }
            }
            code.index_seen = Some(update);
            if changed && code.search.is_some() {
                let selected = code.entry(code.row).map(|e| (e.path, code.scroll.value));
                self.code_query();
                self.code.view.as_mut().unwrap().retained_row = selected;
            }
            self.ui.dirty = true;
        }
        if let Some(code) = &mut self.code.view
            && let Some(matches) = code.matcher.take()
            && code.search.is_some()
            && matches.generation == code.match_generation
        {
            if let Some((path, scroll)) = code.retained_row.take()
                && let Some(row) = matches.rows.iter().position(|&i| matches.index.absolute(i) == path)
            {
                code.row = row;
                code.scroll.value = scroll;
            }
            code.matches = Some(matches);
            code.row = code.row.min(code.len().saturating_sub(1));
            self.select_preview();
            self.ui.dirty = true;
        }
        let update = self.controller.file_update.clone();
        if let Some(update) = update
            && self.code.view.as_ref().is_some_and(|c| {
                update.generation == c.generation
                    && update.session == c.session
                    && update.lineage == c.lineage.as_deref().unwrap_or("")
                    && c.seen.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &update))
            })
        {
            let code = self.code.view.as_mut().unwrap();
            code.seen = Some(update.clone());
            code.loading = false;
            let previewing = code.search.is_some();
            if previewing {
                code.preview_loading = false;
                match &update.response {
                    Err(error) => code.preview_error = Some(error.clone()),
                    Ok(FileReply::Text { .. } | FileReply::Unchanged { .. }) => {
                        code.preview_error = None;
                        if let Some(doc) = &update.document {
                            if code.preview.as_ref().is_some_and(|old| old.namespace != doc.namespace) {
                                code.clear_paint(&mut self.services.renderer);
                            }
                            code.preview = Some(doc.clone());
                            if let Some(path) = code.preview_target.clone() {
                                code.remember_preview(path, doc.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
            let mut invalidated = false;
            let mut moved = false;
            if !previewing {
                match &update.response {
                    Err(error) => {
                        code.error = Some(error.clone());
                        code.status = "Preview unavailable · retrying".into();
                        code.drag_anchor = None;
                    }
                    Ok(reply) => {
                        code.error = None;
                        match reply {
                            FileReply::Directory { path, parent, entries, next } => {
                                if code.search_root.is_none() {
                                    code.search_root = Some(path.clone());
                                }
                                code.path = Some(path.clone());
                                code.directory = Some(path.clone());
                                code.parent = parent.clone();
                                code.entries = entries.clone();
                                code.next = next.clone();
                                code.status = "Read only · ignored files remain browsable".into();
                            }
                            FileReply::Index { .. } => {}
                            FileReply::Text { path, .. } | FileReply::Unchanged { path, .. } => {
                                if let Some(doc) = &update.document {
                                    let cursor = code
                                        .document
                                        .as_ref()
                                        .and_then(|d| d.lines.get(code.cursor))
                                        .map(|l| l.id);
                                    if let Some(cursor) = cursor
                                        && let Some(line) = doc.position(cursor)
                                    {
                                        code.cursor = line;
                                    }
                                    let top = code
                                        .document
                                        .as_ref()
                                        .and_then(|d| d.lines.get((code.scroll.value / code.line_height) as usize))
                                        .map(|l| l.id);
                                    if let Some(top) = top
                                        && let Some(line) = doc.position(top)
                                    {
                                        code.scroll.value =
                                            line as f32 * code.line_height + code.scroll.value % code.line_height;
                                    }
                                    if let Some(selection) = &code.selection {
                                        if selection.range(doc).is_none() {
                                            invalidated = true;
                                            code.selection = None;
                                            code.drag_anchor = None;
                                        } else {
                                            moved = true;
                                        }
                                    }
                                    if code.document.as_ref().is_some_and(|old| old.namespace != doc.namespace) {
                                        code.clear_paint(&mut self.services.renderer);
                                    }
                                    code.document = Some(doc.clone());
                                    code.cursor = code.cursor.min(doc.lines.len() - 1);
                                }
                                code.path = Some(path.clone());
                                code.directory = parent(path);
                                code.status = if invalidated {
                                    "Selected text changed · reselect to comment (draft kept)"
                                } else {
                                    "Read only · live · select line numbers to comment"
                                }
                                .into();
                            }
                        }
                    }
                }
            }
            code.row = code.row.min(code.len().saturating_sub(1));
            if invalidated {
                self.code.view.as_mut().unwrap().reference_sync = Some(true);
            } else if moved && self.code.view.as_ref().is_some_and(|c| c.reference.is_some()) {
                self.code.view.as_mut().unwrap().reference_sync = Some(false);
            }
            self.ui.dirty = true;
        }
        if !self.composing()
            && let Some(remove) = self.code.view.as_mut().and_then(|c| c.reference_sync.take())
        {
            self.code_reference(remove);
            self.ui.dirty = true;
        }
        // Hold in the code body promotes scrolling to line-range selection. A
        // gutter press selects immediately, and dragging back shrinks the range.
        if active
            && let Some(p) = &self.code.pointer
            && p.touch
            && !p.dragged
            && p.started.elapsed().as_millis() >= 450
            && self.code.view.as_ref().is_some_and(|c| {
                c.error.is_none()
                    && c.search.is_none()
                    && c.document.is_some()
                    && contains(c.viewport, p.start)
                    && c.drag_anchor.is_none()
            })
        {
            let point = p.start;
            self.code_begin(point);
            self.services.platform.push(PlatformAction::Haptic);
        }
        if let Some(code) = &mut self.code.view
            && code.drag_anchor.is_some()
            && let Some(p) = &self.code.pointer
        {
            let margin = 16. * self.ui.scale;
            let delta = if p.last.y < code.viewport.y + margin {
                p.last.y - code.viewport.y - margin
            } else {
                (p.last.y - code.viewport.y - code.viewport.height + margin).max(0.)
            };
            let next = (code.scroll.value + delta.clamp(-90. * self.ui.scale, 90. * self.ui.scale) * 12. * dt.min(0.05))
                .clamp(0., code.scroll.max);
            if next != code.scroll.value {
                code.scroll.value = next;
                let point = p.last;
                self.code_extend(point);
                self.ui.dirty = true;
            }
        }
    }

    pub(super) fn update_code(&mut self, dt: f32) {
        let Self { controller, ui, services, code, .. } = self;
        if let Some(v) = &mut code.view {
            ui.dirty |= v.scroll.update(dt, ui.scale);
            ui.dirty |= v.horizontal.update(dt, ui.scale);
            ui.dirty |= v.preview_scroll.update(dt, ui.scale);
            ui.dirty |= v.preview_horizontal.update(dt, ui.scale);
            if let Some(search) = &mut v.search {
                if update_editor(
                    search,
                    Field::CodeSearch,
                    true,
                    dt,
                    ui.scale,
                    ui.mobile,
                    &mut ui.interact,
                    &mut services.renderer,
                    &mut services.platform,
                ) {
                    let id = search.native_id();
                    ui.focus_native(controller, Field::CodeSearch, id);
                }
            }
        }
    }

    fn code_begin(&mut self, point: Vec2) {
        let Some(code) = &mut self.code.view else {
            return;
        };
        let Some(line) = code.line_at(point) else {
            return;
        };
        let doc = code.document.as_ref().unwrap();
        code.cursor = line;
        code.selection = Some(Selection::new(doc, line, line));
        code.drag_anchor = Some(doc.lines[line].id);
        code.scroll.stop();
        code.horizontal.stop();
        if let Some(p) = &mut self.ui.interact.pressed {
            p.key = key_of(&"code_surface");
            p.claimed = true;
        }
        self.ui.interact.focus = None;
        self.ui.dirty = true;
    }

    fn code_extend(&mut self, point: Vec2) {
        let Some(code) = &mut self.code.view else {
            return;
        };
        let Some(end) = code.line_at(point) else {
            return;
        };
        let doc = code.document.as_ref().unwrap();
        let Some(anchor) = code.drag_anchor.and_then(|id| doc.position(id)) else {
            return;
        };
        code.selection = Some(Selection::new(doc, anchor, end));
        code.cursor = end;
        self.ui.dirty = true;
    }

    fn code_press(&mut self, id: u64, point: Vec2, touch: bool) -> bool {
        if self.modal_covers_workspace() {
            return false;
        }
        let Some(code) = &self.code.view else {
            return false;
        };
        if code.error.is_some()
            || code.document.is_none()
            || code.search.is_some()
            || !contains(code.viewport, point)
            || touch && point.x > code.viewport.x + code.gutter
        {
            return false;
        }
        let now = Instant::now();
        self.code.pointer = Some(Pointer {
            id,
            start: point,
            last: point,
            at: now,
            started: now,
            dragged: false,
            touch,
        });
        self.ui.interact.pressed = Some(PointerPress {
            key: key_of(&"code_surface"),
            pointer: id,
            start: point,
            point,
            touch,
            dragged: false,
            claimed: true,
            started: now,
        });
        self.code_begin(point);
        true
    }

    fn code_motion(&mut self, id: u64, point: Vec2) -> bool {
        if self.modal_covers_workspace() {
            return false;
        }
        let (Some(code), Some(p)) = (&mut self.code.view, &mut self.code.pointer) else {
            return false;
        };
        if p.id != id || !contains(code.viewport, p.start) {
            return false;
        }
        let selecting = code.drag_anchor.is_some();
        p.dragged |= (point.x - p.start.x).abs() + (point.y - p.start.y).abs() > 7. * self.ui.scale;
        p.last = point;
        p.at = Instant::now();
        if selecting {
            self.code_extend(point);
        }
        self.ui.dirty = true;
        true
    }

    fn code_release(&mut self, id: u64, point: Vec2) -> bool {
        if self.code.view.as_ref().is_none_or(|c| c.drag_anchor.is_none())
            || self.code.pointer.as_ref().is_none_or(|p| p.id != id)
        {
            return false;
        }
        self.code_extend(point);
        self.code.view.as_mut().unwrap().drag_anchor = None;
        self.code.pointer = None;
        self.ui.interact.pressed = None;
        self.code_reference(false);
        if !self.ui.mobile {
            self.ui.interact.focus = Some(Field::Composer);
        }
        self.ui.dirty = true;
        true
    }

    fn code_key(&mut self, key: &str, ctrl: bool, shift: bool) -> bool {
        if ctrl && matches!(key, "Space" | " ") {
            let result = self.code_action(Choice::FileFind);
            self.report(result);
            return true;
        }
        let Some(code) = &mut self.code.view else {
            return false;
        };
        if key == "Escape" {
            if code.search.is_some() {
                self.code_back();
            } else if code.selection.is_some() {
                let result = self.code_action(Choice::FileClear);
                self.report(result);
            } else {
                self.code_back();
            }
            self.ui.dirty = true;
            return true;
        }
        if self.ui.interact.focus == Some(Field::Composer) {
            return false;
        }
        if ctrl && key.eq_ignore_ascii_case("c") && code.search.is_none() {
            let result = self.code_action(Choice::FileCopy);
            self.report(result);
            return true;
        }
        if code.document.is_none() || code.search.is_some() {
            let key = if code.search.is_some() {
                if ctrl && matches!(key, "n" | "N" | "j" | "J") || key == "Tab" && !shift {
                    "ArrowDown"
                } else if ctrl && matches!(key, "p" | "P" | "k" | "K") || key == "Tab" && shift {
                    "ArrowUp"
                } else {
                    key
                }
            } else {
                key
            };
            let row_height = if code.search.is_some() { 36. } else { 44. } * self.ui.scale;
            let page = (code.viewport.height / row_height).floor().max(1.) as usize;
            match key {
                "ArrowUp" | "k" if code.search.is_none() || key == "ArrowUp" => {
                    code.row = code.row.saturating_sub(1);
                }
                "ArrowDown" | "j" if code.search.is_none() || key == "ArrowDown" => {
                    code.row = (code.row + 1).min(code.len().saturating_sub(1));
                }
                "PageUp" => code.row = code.row.saturating_sub(page),
                "PageDown" => code.row = (code.row + page).min(code.len().saturating_sub(1)),
                "Home" if code.search.is_none() || ctrl => code.row = 0,
                "End" if code.search.is_none() || ctrl => code.row = code.len().saturating_sub(1),
                "Enter" | "l" if code.search.is_none() || key == "Enter" => {
                    if let Some(entry) = code.entry(code.row) {
                        let result = self.code_action(Choice::FileOpen(entry.path, entry.directory));
                        self.report(result);
                    }
                    return true;
                }
                "Backspace" | "h" if code.search.is_none() => {
                    let result = self.code_action(Choice::FileUp);
                    self.report(result);
                    return true;
                }
                _ => return false,
            }
            let top = code.row as f32 * row_height;
            if top < code.scroll.value {
                code.scroll.value = top;
            } else if top + row_height > code.scroll.value + code.viewport.height {
                code.scroll.value = (top + row_height - code.viewport.height).min(code.scroll.max);
            }
            self.select_preview();
        } else {
            if code.error.is_some() && (shift || key == "v") {
                return true;
            }
            let doc = code.document.as_ref().unwrap();
            let old = code.cursor;
            let page = (code.viewport.height / code.line_height).floor().max(1.) as usize;
            match key {
                "ArrowUp" | "k" => code.cursor = old.saturating_sub(1),
                "ArrowDown" | "j" => code.cursor = (old + 1).min(doc.lines.len() - 1),
                "PageUp" => code.cursor = old.saturating_sub(page),
                "PageDown" => code.cursor = (old + page).min(doc.lines.len() - 1),
                "Home" => code.cursor = 0,
                "End" => code.cursor = doc.lines.len() - 1,
                "ArrowLeft" => {
                    code.horizontal.value = (code.horizontal.value - 48. * self.ui.scale).max(0.);
                    self.ui.dirty = true;
                    return true;
                }
                "ArrowRight" => {
                    code.horizontal.value = (code.horizontal.value + 48. * self.ui.scale).min(code.horizontal.max);
                    self.ui.dirty = true;
                    return true;
                }
                "Backspace" | "h" => {
                    let result = self.code_action(Choice::FileUp);
                    self.report(result);
                    return true;
                }
                "v" => {
                    code.selection = Some(Selection::new(doc, old, old));
                    self.code_reference(false);
                    self.ui.dirty = true;
                    return true;
                }
                _ => return false,
            }
            if shift {
                let anchor = code.selection.as_ref().and_then(|s| doc.position(s.anchor)).unwrap_or(old);
                code.selection = Some(Selection::new(doc, anchor, code.cursor));
            }
            let top = code.cursor as f32 * code.line_height;
            if top < code.scroll.value {
                code.scroll.value = top;
            } else if top + code.line_height > code.scroll.value + code.viewport.height {
                code.scroll.value = (top + code.line_height - code.viewport.height).min(code.scroll.max);
            }
            if shift {
                self.code_reference(false);
            }
        }
        self.ui.dirty = true;
        true
    }

    pub(super) fn paint_code(&mut self, layer: &mut Layer, b: Rect) {
        let Some(mut code) = self.code.view.take() else {
            return;
        };
        let s = self.ui.scale;
        let layout = layout_code(&code, self.ui.interact.focus, self.code.composer_bottom, b, s);

        layer.rect(Rect::new(b.x, b.y, b.width, 124. * s), color(0x0e141b));
        self.services.renderer.label(
            layer,
            if code.search.is_some() { "Find files" } else { "Files" },
            Rect::new(b.x + 130. * s, b.y + 15. * s, (b.width - 240. * s).max(1.), 24. * s),
            16. * s,
            color(0xe5eaf0),
            true,
        );
        self.services.renderer.label(
            layer,
            &display_path(code.path.as_deref().unwrap_or("Chat working directory")),
            Rect::new(b.x + 14. * s, b.y + 54. * s, b.width - 28. * s, 28. * s),
            13. * s,
            color(0xb7c2ce),
            false,
        );

        if let Some(search_rect) = layout.search_rect {
            let focused = self.ui.interact.focus == Some(Field::CodeSearch);
            let edge = if focused { 2. * s } else { s };
            layer.rounded_rect(search_rect, 4. * s, color(if focused { 0x67d4ff } else { 0x526170 }));
            layer.rounded_rect(
                Rect::new(
                    search_rect.x + edge,
                    search_rect.y + edge,
                    search_rect.width - 2. * edge,
                    search_rect.height - 2. * edge,
                ),
                3. * s,
                color(0x0e141b),
            );
            let inner = Rect::new(
                search_rect.x + 12. * s,
                search_rect.y + 10. * s,
                (search_rect.width - 24. * s).max(1.),
                (search_rect.height - 20. * s).max(1.),
            );
            if let Some(search) = &mut code.search {
                paint_editor(
                    layer,
                    &mut self.services.renderer,
                    search,
                    inner,
                    b,
                    16. * s,
                    focused,
                    false,
                    "Find files…",
                    false,
                    self.ui.mobile,
                );
            }
            self.services.renderer.label(
                layer,
                &code.search_status(),
                Rect::new(b.x + 14. * s, b.y + 139. * s, b.width - 28. * s, 18. * s),
                11. * s,
                color(0x82909f),
                false,
            );
            self.services.renderer.label(
                layer,
                if self.ui.mobile { "Tap to preview · Open" } else { "↑↓ / Ctrl-N/P · Enter open · Esc back" },
                Rect::new(b.x + 150. * s, b.y + 170. * s, (b.width - 164. * s).max(1.), 20. * s),
                11. * s,
                color(0x82909f),
                false,
            );
        } else {
            let status = code.error.as_deref().unwrap_or(if code.loading { "Loading…" } else { &code.status });
            let label = code
                .error
                .is_none()
                .then(|| {
                    code.selection
                        .as_ref()
                        .zip(code.document.as_ref())
                        .and_then(|(selection, doc)| selection.range(doc))
                        .map(|r| format!("Lines {}–{}", r.start + 1, r.end))
                })
                .flatten();
            self.services.renderer.label(
                layer,
                label.as_deref().unwrap_or(status),
                Rect::new(
                    b.x + 14. * s,
                    b.y + 94. * s,
                    (b.width - if layout.comments || code.document.is_none() { 158. * s } else { 28. * s }).max(1.),
                    24. * s,
                ),
                12. * s,
                color(if code.error.is_some() { 0xf2a6a6 } else { 0x82909f }),
                false,
            );
        }

        code.viewport = layout.viewport;
        let viewport = layout.viewport;
        layer.rect(viewport, color(0x0b1118));
        layer.rect(Rect::new(b.x, layout.top - s, b.width, s), color(0x2a3541));
        if let Some(doc) = &code.document
            && code.search.is_none()
        {
            let selection = code.selection.as_ref().and_then(|s| s.range(doc));
            (code.line_height, code.gutter) = paint::document(
                doc,
                selection,
                &mut code.paints,
                &mut code.scroll,
                &mut code.horizontal,
                viewport,
                layer,
                &mut self.services.renderer,
                s,
                self.ui.mobile,
            );
        } else {
            code.scroll.max = (code.len() as f32 * layout.row_height - viewport.height).max(0.);
            code.scroll.value = code.scroll.value.clamp(0., code.scroll.max);
            let mut visible_rows = HashSet::new();
            for (i, hit, entry) in &layout.row_hits {
                visible_rows.insert(*i);
                if *i == code.row {
                    layer.clipped_rect(hit.rect, color(0x172330), viewport);
                }
                let name = if code.search.is_some() {
                    entry
                        .path
                        .strip_prefix(code.path.as_deref().unwrap_or(""))
                        .unwrap_or(&entry.path)
                        .trim_start_matches('/')
                } else {
                    &entry.name
                };
                if code.search.is_some() {
                    let name = name.to_owned();
                    paint::matched_label(
                        &mut code,
                        *i,
                        &name,
                        Rect::new(hit.rect.x + 10. * s, hit.rect.y + 9. * s, hit.rect.width - 20. * s, layout.row_height),
                        viewport,
                        layer,
                        &mut self.services.renderer,
                        s,
                    );
                } else {
                    paint::entry_label(
                        name,
                        entry.directory,
                        Rect::new(hit.rect.x + 10. * s, hit.rect.y + 11. * s, hit.rect.width - 20. * s, 24. * s),
                        viewport,
                        layer,
                        &mut self.services.renderer,
                        s,
                    );
                }
                self.ui.interact.highlight(layer, hit.key, hit.rect, hit.corners, hit.clip, hit.enabled, false);
            }
            code.paints.retain(|id, (_, paint)| {
                let keep = visible_rows.contains(&(*id as usize));
                if !keep && let Some(p) = paint.take() {
                    self.services.renderer.text.drop_paint(p);
                }
                keep
            });
            if code.len() == 0 {
                let text = code.error.as_deref().unwrap_or(if code.loading {
                    "Loading remote files…"
                } else if code.search.is_some()
                    && code.index_seen.as_ref().is_none_or(|u| u.index.is_none() || u.indexing)
                {
                    "Syncing file names…"
                } else if code.search.is_some()
                    && code.matches.as_ref().is_none_or(|m| m.generation != code.match_generation)
                {
                    "Matching…"
                } else if code.search.is_some() {
                    "No matching files"
                } else {
                    "No visible entries on this page"
                });
                self.services.renderer.label(
                    layer,
                    text,
                    Rect::new(viewport.x + 24. * s, viewport.y + 32. * s, viewport.width - 48. * s, 100. * s),
                    14. * s,
                    color(0x82909f),
                    false,
                );
            }
        }

        code.preview_viewport = layout.preview_viewport;
        if let Some(header_y) = layout.preview_header_y {
            layer.rect(Rect::new(b.x, header_y, b.width, 36. * s), color(0x111923));
            let selected = code.entry(code.row);
            let title = selected
                .as_ref()
                .map(|e| {
                    e.path
                        .strip_prefix(code.path.as_deref().unwrap_or(""))
                        .unwrap_or(&e.path)
                        .trim_start_matches('/')
                })
                .unwrap_or("Preview");
            self.services.renderer.label(
                layer,
                title,
                Rect::new(b.x + 14. * s, header_y + 9. * s, (b.width - 100. * s).max(1.), 24. * s),
                12. * s,
                color(0xb7c2ce),
                false,
            );
            let preview = layout.preview_viewport;
            layer.rect(preview, color(0x0b1118));
            if let Some(doc) = &code.preview {
                paint::document(
                    doc,
                    None,
                    &mut code.preview_paints,
                    &mut code.preview_scroll,
                    &mut code.preview_horizontal,
                    preview,
                    layer,
                    &mut self.services.renderer,
                    s,
                    self.ui.mobile,
                );
            }
            if code.preview.is_none() || code.preview_error.is_some() {
                let text = code.preview_error.as_deref().unwrap_or(if code.preview_loading {
                    "Loading preview…"
                } else {
                    "Select a file to preview"
                });
                layer.rect(Rect::new(preview.x, preview.y, preview.width, 50. * s), color(0x0b1118));
                self.services.renderer.clipped_label(
                    layer,
                    text,
                    Rect::new(preview.x + 14. * s, preview.y + 14. * s, (preview.width - 28. * s).max(1.), 36. * s),
                    13. * s,
                    color(0x82909f),
                    false,
                    preview,
                );
            }
            code.preview_scroll.paint(layer, preview, s, &self.ui.interact, key_of(&"code_preview_v"));
        }

        for (hit, label, icon, style) in &layout.buttons {
            paint_button(layer, &mut self.services.renderer, &mut self.ui.interact, hit, label, *icon, *style, s);
        }
        code.scroll.paint(layer, viewport, s, &self.ui.interact, key_of(&"code_v"));
        let _ = (layout.bottom, layout.paging);
        self.code.view = Some(code);
    }

    pub(super) fn route_code(&mut self, b: Rect, event: &InputEvent<'_>) -> bool {
        if let InputEvent::Text(text) = event
            && self.ui.interact.focus.is_none()
            && self.code_key(text, false, false)
        {
            return true;
        }
        if let InputEvent::Key { key, ctrl, shift } = *event
            && !self.composing()
            && self.code_key(key, ctrl, shift)
        {
            return true;
        }
        let Some(code) = &self.code.view else {
            return false;
        };
        if code.identity != self.controller.identity
            || code.lineage != self.controller.account.source_lineage
            || Some(&code.session) != self.controller.account.selected.as_ref()
        {
            self.close_code();
            return false;
        }
        if matches!(event, InputEvent::Back) {
            self.code_back();
            return true;
        }

        let s = self.ui.scale;
        let layout = layout_code(code, self.ui.interact.focus, self.code.composer_bottom, b, s);

        if let Some(search_rect) = layout.search_rect
            && let Some(search) = self.code.view.as_mut().and_then(|v| v.search.as_mut())
        {
            let inner = Rect::new(
                search_rect.x + 12. * s,
                search_rect.y + 10. * s,
                (search_rect.width - 24. * s).max(1.),
                (search_rect.height - 20. * s).max(1.),
            );
            let old = search.value.clone();
            let ev = route_editor(
                search,
                Field::CodeSearch,
                search_rect,
                inner,
                true,
                event,
                16. * s,
                self.ui.mobile,
                self.ui.pointer_shift,
                self.ui.input_serial,
                &mut self.ui.interact,
                &mut self.services.renderer,
                &mut self.services.platform,
            );
            let changed = old != search.value;
            if let Some((field, native_id)) = ev.focus_native {
                self.ui.focus_native(&self.controller, field, native_id);
            }
            if let Some(field) = ev.request_paste {
                self.ui.request_paste(&self.controller, field, &mut self.services.platform);
            }
            if changed {
                self.code_query();
            }
            if ev.handled {
                return true;
            }
        }

        if let Some(code) = &mut self.code.view {
            if code.search.is_some()
                && code.preview_scroll.bar_event(
                    layout.preview_viewport,
                    s,
                    key_of(&"code_preview_v"),
                    event,
                    &mut self.ui.interact,
                )
            {
                return true;
            }
            if code.scroll.bar_event(layout.viewport, s, key_of(&"code_v"), event, &mut self.ui.interact) {
                return true;
            }
        }

        let mut all_hits: Vec<ButtonHit<Choice>> = layout.buttons.into_iter().map(|(h, ..)| h).collect();
        all_hits.extend(layout.row_hits.into_iter().map(|(_, h, _)| h));
        let (child, clicked, _) = route_buttons(&all_hits, event, s, &mut self.ui.interact);
        if let Some(choice) = clicked {
            let result = self.code_action(choice);
            self.report(result);
            return true;
        }

        match *event {
            InputEvent::Down { pointer, point, touch } => {
                if !child && self.code_press(pointer, point, touch) {
                    return true;
                }
                if contains(layout.viewport, point) {
                    let now = Instant::now();
                    self.code.pointer = Some(Pointer {
                        id: pointer,
                        start: point,
                        last: point,
                        at: now,
                        started: now,
                        dragged: false,
                        touch,
                    });
                }
            }
            InputEvent::Move { pointer, point } => {
                if self.code.view.as_ref().is_some_and(|v| v.drag_anchor.is_some())
                    && self.code_motion(pointer, point)
                {
                    return true;
                }
                if let Some(p) = &mut self.code.pointer
                    && p.id == pointer
                {
                    p.dragged |= (point.x - p.start.x).abs() + (point.y - p.start.y).abs() > 7. * s;
                    p.last = point;
                }
            }
            InputEvent::Up { pointer, point } => {
                if self.code_release(pointer, point) {
                    return true;
                }
                if self.code.pointer.as_ref().is_some_and(|p| p.id == pointer) {
                    self.code.pointer = None;
                }
            }
            InputEvent::Wheel { horizontal, point, .. } => {
                let Some(code) = &mut self.code.view else {
                    return false;
                };
                return if code.search.is_some() && contains(layout.preview_viewport, point) {
                    if horizontal {
                        code.preview_horizontal.event(
                            layout.preview_viewport,
                            s,
                            key_of(&"code_preview_h"),
                            event,
                            false,
                            &mut self.ui.interact,
                        )
                    } else {
                        code.preview_scroll.event(
                            layout.preview_viewport,
                            s,
                            key_of(&"code_preview_v"),
                            event,
                            false,
                            &mut self.ui.interact,
                        )
                    }
                } else if contains(layout.viewport, point) {
                    if horizontal {
                        code.horizontal.event(
                            layout.viewport,
                            s,
                            key_of(&"code_h"),
                            event,
                            false,
                            &mut self.ui.interact,
                        )
                    } else {
                        code.scroll.event(
                            layout.viewport,
                            s,
                            key_of(&"code_v"),
                            event,
                            false,
                            &mut self.ui.interact,
                        )
                    }
                } else {
                    false
                };
            }
            _ => {}
        }

        let Some(code) = &mut self.code.view else {
            return child;
        };
        if code.search.is_some() {
            let handled = Scroll::axes_event(
                &mut code.preview_scroll,
                &mut code.preview_horizontal,
                layout.preview_viewport,
                s,
                key_of(&"code_preview_v"),
                key_of(&"code_preview_h"),
                event,
                child,
                &mut self.ui.interact,
            );
            if handled {
                return true;
            }
        }
        Scroll::axes_event(
            &mut code.scroll,
            &mut code.horizontal,
            layout.viewport,
            s,
            key_of(&"code_v"),
            key_of(&"code_h"),
            event,
            child,
            &mut self.ui.interact,
        )
    }
}
