//! The shared composer/settings/dialog editor. Sanscale owns visual caret
//! geometry; this component owns text, selection, undo, composition and viewport.
use crate::render::{Layer, Renderer, color};
use sanscale::{Align, WordBoundaries, Caret, Draw, FontChainHandle, Layout, Motion, Rect, ShapedHandle, Style, TextService, Vec2};
use std::{borrow::Cow, ops::Range, time::Instant};
use crate::scroll::ScrollMotion;
use unicode_segmentation::UnicodeSegmentation;
pub(crate) mod mobile;
mod touch;

#[derive(Clone)]
struct Snapshot {
    value: String,
    caret: Caret,
    anchor: usize,
}
struct Composition {
    text: String,
    cursor: Option<Range<usize>>,
    replace: Range<usize>,
}
#[derive(Clone, Copy)]
struct View {
    rect: Rect,
    size: f32,
    secret: bool,
}
impl View {
    fn inner(self) -> Rect {
        let horizontal = self.size * 0.75;
        // A compact single-line field (e.g. a 40px topic name) cannot spare
        // 0.75em on *both* vertical sides: the font line box and descenders
        // would be clipped. Keep the normal padding on taller editors, but
        // reserve at least 2em of height for text and the caret when possible.
        let vertical = horizontal.min(((self.rect.height - 2. * self.size) / 2.).max(0.));
        Rect::new(self.rect.x + horizontal, self.rect.y + vertical,
            (self.rect.width - horizontal * 2.).max(1.), (self.rect.height - vertical * 2.).max(1.))
    }
}
#[derive(Clone, Copy)]
enum SelectionUnit { Word, Paragraph }
struct SelectedWord(Range<usize>);
impl WordBoundaries for SelectedWord {
    fn prev_word(&self, _: usize) -> Option<usize> { Some(self.0.start) }
    fn next_word(&self, _: usize) -> Option<usize> { Some(self.0.end) }
}
struct CachedLayout {
    style: Style,
    secret: bool,
    block: ShapedHandle,
}
pub struct Editor {
    // Mutate through the editor operations, not by assigning text behind its cache.
    pub value: String,
    pub single_line: bool,
    center_one_line: bool,
    native_id: u64,
    native_revision: u64,
    native_composition: Option<Range<usize>>,
    caret: Caret,
    anchor: usize,
    goal: Option<f32>,
    mouse_selection: Option<(Range<usize>, SelectionUnit)>,
    after_edit: bool,
    composition: Option<Composition>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    layout: Option<CachedLayout>,
    view: Option<View>,
    visible: bool,
    mounted: bool,
    scroll: Vec2, // em-space, independent of transcript scrolling and caret position
    pub(crate) follow_caret: bool,
    motion: [ScrollMotion; 2],
}
impl Editor {
    pub fn new(value: String) -> Self {
        let value = normalize(&value, false);
        let end = value.len();
        Self {
            native_id: mobile::next_id(),
            native_revision: 0,
            native_composition: None,
            value, caret: Caret { byte_index: end, line_index: 0 }, anchor: end,
            single_line: false, center_one_line: false, goal: None, mouse_selection: None, after_edit: true, follow_caret: true,
            composition: None, undo: Vec::new(), redo: Vec::new(), layout: None,
            view: None, visible: false, mounted: false, scroll: Vec2::new(0., 0.),
            motion: [ScrollMotion::default(), ScrollMotion::default()],
        }
    }
    pub fn line(value: String) -> Self {
        Self { single_line: true, ..Self::new(normalize(&value, true)) }
    }
    /// A multiline composer centers its text only while it occupies one visual
    /// line. Other multiline fields (such as large settings editors) stay top-aligned.
    pub fn composer(value: String) -> Self {
        Self { center_one_line: true, ..Self::new(value) }
    }
    pub fn at_top(mut self) -> Self {
        self.caret = Caret { byte_index: 0, line_index: 0 };
        self.anchor = 0;
        self.after_edit = false;
        self.follow_caret = false;
        self
    }
    pub fn range(&self) -> Range<usize> {
        self.caret.byte_index.min(self.anchor)..self.caret.byte_index.max(self.anchor)
    }
    pub fn selected(&self) -> &str { &self.value[self.range()] }
    pub fn select_word(&mut self) {
        let byte = self.caret.byte_index;
        let range = self.value.unicode_word_indices().find(|(at, word)| *at <= byte && byte < at + word.len())
            .or_else(|| self.value.grapheme_indices(true).find(|(at, g)| *at <= byte && byte < at + g.len()))
            .map(|(at, word)| at..at + word.len()).unwrap_or(byte..byte);
        self.native_changed();
        self.anchor = range.start;
        self.caret.byte_index = range.end;
        self.after_edit = true;
        self.follow_caret = true;
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot { value: self.value.clone(), caret: self.caret, anchor: self.anchor }
    }
    /// Returns true only for a content change, not selection/preedit changes.
    pub fn replace(&mut self, value: &str) -> bool {
        let range = self.composition.as_ref().map_or_else(|| self.range(), |c| c.replace.clone());
        self.replace_range(range, value)
    }
    fn replace_range(&mut self, range: Range<usize>, value: &str) -> bool {
        self.native_changed();
        let value = normalize(value, self.single_line);
        if self.value.len() - range.len() + value.len() > tau_net::MAX_REQUEST_BYTES {
            return false;
        }
        let changed = self.value[range.clone()] != value;
        if changed {
            self.undo.push(self.snapshot());
            if self.undo.len() > 64 { self.undo.remove(0); }
            self.redo.clear();
            self.value.replace_range(range.clone(), &value);
        }
        let inserted_end = range.start + value.len();
        // An insertion can join the following combining mark/ZWJ sequence.
        self.caret.byte_index = self.value.grapheme_indices(true).map(|(at, _)| at)
            .find(|&at| at >= inserted_end).unwrap_or(self.value.len());
        self.anchor = self.caret.byte_index;
        self.composition = None;
        self.layout = None;
        self.after_edit = true;
        self.goal = None;
        self.follow_caret = true;
        changed
    }
    fn undo(&mut self, redo: bool) -> bool {
        let previous = if redo { self.redo.pop() } else { self.undo.pop() };
        let Some(previous) = previous else { return false; };
        let current = self.snapshot();
        if redo { self.undo.push(current); } else { self.redo.push(current); }
        self.value = previous.value;
        self.caret = previous.caret;
        self.anchor = previous.anchor;
        self.composition = None;
        self.layout = None;
        self.after_edit = false;
        self.goal = None;
        self.follow_caret = true;
        true
    }
    fn native_changed(&mut self) {
        self.mouse_selection = None;
        self.stop_scrolling();
        { self.native_revision += 1; self.native_composition = None; }
    }
    pub fn composing(&self) -> bool {
        if self.native_composition.is_some() { return true; }
        self.composition.is_some()
    }
    pub fn preedit(&mut self, text: String, cursor: Option<(usize, usize)>) {
        self.native_changed();
        if text.is_empty() {
            self.composition = None;
        } else {
            let replace = self.composition.as_ref().map_or_else(|| self.range(), |c| c.replace.clone());
            let cursor = cursor.map(|(a, b)| {
                // Winit offsets address the preedit's UTF-8 bytes, before line normalization.
                let map = |at| normalize(&text[..char_boundary(&text, at)], self.single_line).len();
                map(a)..map(b)
            });
            self.composition = Some(Composition {
                text: normalize(&text, self.single_line), cursor, replace,
            });
        }
        self.layout = None;
        self.goal = None;
        self.follow_caret = true;
    }
    fn display(&self) -> (Cow<'_, str>, usize) {
        match &self.composition {
            Some(c) => (Cow::Owned(format!("{}{}{}", &self.value[..c.replace.start], c.text,
                &self.value[c.replace.end..])), c.replace.start + c.cursor.as_ref().map_or(c.text.len(), |r| r.end)),
            None => (Cow::Borrowed(&self.value), self.caret.byte_index),
        }
    }
    fn display_byte(&self, byte: usize, secret: bool) -> usize {
        if secret { self.value[..byte].graphemes(true).count() * "•".len() } else { byte }
    }
    fn source_byte(&self, byte: usize, secret: bool) -> usize {
        if secret {
            self.value.grapheme_indices(true).nth(byte / "•".len()).map_or(self.value.len(), |(at, _)| at)
        } else { char_boundary(&self.value, byte) }
    }
    fn placed(&self, layout: &Layout, secret: bool) -> Caret {
        if self.composition.is_some() {
            let (display, byte) = self.display();
            let byte = if secret { display[..byte].graphemes(true).count() * "•".len() } else { byte };
            layout.caret_after_edit(byte)
        } else {
            let caret = Caret { byte_index: self.display_byte(self.caret.byte_index, secret), ..self.caret };
            if self.after_edit { layout.caret_after_edit(caret.byte_index) } else { layout.clamp_caret(caret) }
        }
    }
    fn block(&mut self, text: &mut TextService, chain: FontChainHandle, width: f32, size: f32, secret: bool) -> Option<ShapedHandle> {
        let style = Style { chain, wrap_em: (!self.single_line).then_some(width / size), align: Align::Left, line_spacing: 1.2 };
        if let Some(cached) = &self.layout
            && cached.style == style && cached.secret == secret
            && text.measure(cached.block).line_count() > 0
        { return Some(cached.block); }
        let (display, _) = self.display();
        let display = if secret { Cow::Owned("•".repeat(display.graphemes(true).count())) } else { display };
        let block = text.shape_transient(&display, &style)?;
        drop(display);
        self.layout = Some(CachedLayout { style, secret, block });
        if self.composition.is_none() {
            self.caret.line_index = self.placed(text.measure(block), secret).line_index;
            self.after_edit = false;
        }
        self.follow_caret = true;
        Some(block)
    }
    fn prepare_view(&mut self, text: &mut TextService, chain: FontChainHandle, follow: bool) -> Option<ShapedHandle> {
        let view = self.view?;
        let block = self.block(text, chain, view.inner().width, view.size, view.secret)?;
        let layout = text.measure(block);
        self.clamp_scroll(layout, view);
        if follow && self.follow_caret {
            let caret = layout.caret_rect(self.placed(layout, view.secret));
            self.scroll.x = reveal(self.scroll.x, caret.x_em, 1.5 / view.size, view.inner().width / view.size);
            self.scroll.y = reveal(self.scroll.y, caret.y_em, caret.height_em, view.inner().height / view.size);
            self.clamp_scroll(layout, view);
            self.follow_caret = false;
        }
        Some(block)
    }
    fn clamp_scroll(&mut self, layout: &Layout, view: View) {
        self.scroll.x = self.scroll.x.clamp(0., (layout.width_em() + 1.5 / view.size - view.inner().width / view.size).max(0.));
        self.scroll.y = self.scroll.y.clamp(0., (layout.height_em() - view.inner().height / view.size).max(0.));
    }
    fn origin(&self, layout: &Layout, view: View) -> Vec2 {
        let inner = view.inner();
        let center = if self.single_line || (self.center_one_line && layout.line_count() == 1) {
            ((inner.height - layout.height_em() * view.size) * 0.5).max(0.)
        } else { 0. };
        Vec2::new(inner.x - self.scroll.x * view.size, inner.y + center - self.scroll.y * view.size)
    }
    pub fn hide(&mut self) { self.visible = false; self.mounted = false; }
    #[cfg(test)]
    pub(crate) fn is_mounted(&self) -> bool { self.mounted }
    pub fn offscreen(&mut self, rect: Rect, size: f32, secret: bool) {
        self.view = Some(View { rect, size, secret });
        self.visible = false;
        self.mounted = true;
    }
    fn place(&mut self, caret: Caret, secret: bool, extend: bool) {
        self.caret = Caret { byte_index: self.source_byte(caret.byte_index, secret), ..caret };
        if !extend { self.anchor = self.caret.byte_index; }
        self.after_edit = false;
        self.follow_caret = true;
    }
    /// One input adapter for all fields. App owns send/confirm/focus/clipboard policy.
    /// Return true only when draft persistence is needed.
    pub fn key(&mut self, text: &mut TextService, chain: FontChainHandle, key: &str, ctrl: bool, shift: bool) -> bool {
        if self.composing() { return false; }
        self.native_changed();
        match key {
            "a" | "A" if ctrl => {
                self.anchor = 0;
                self.caret.byte_index = self.value.len();
                self.after_edit = true;
                self.goal = None;
                self.follow_caret = true;
                return false;
            }
            "z" | "Z" if ctrl => return self.undo(shift),
            "y" | "Y" if ctrl => return self.undo(true),
            "Space" if !ctrl => return self.replace(" "),
            "Enter" => return self.replace("\n"),
            "Tab" => return self.replace("    "),
            _ => {}
        }
        let Some(view) = self.view else { return false; };
        let Some(block) = self.prepare_view(text, chain, false) else { return false; };
        let layout = text.measure(block);
        let caret = self.placed(layout, view.secret);
        let page = (view.inner().height / view.size / layout.caret_rect(caret).height_em.max(0.01)).floor().max(1.) as usize;
        let motion = match key {
            "ArrowLeft" | "Backspace" => if ctrl { Motion::WordLeft } else { Motion::Left },
            "ArrowRight" | "Delete" => if ctrl { Motion::WordRight } else { Motion::Right },
            "ArrowUp" => Motion::Up,
            "ArrowDown" => Motion::Down,
            "Home" => if ctrl { Motion::DocStart } else { Motion::Home },
            "End" => if ctrl { Motion::DocEnd } else { Motion::End },
            "PageUp" => Motion::PageUp(page),
            "PageDown" => Motion::PageDown(page),
            _ => return false,
        };
        let selection = self.range();
        let deleting = matches!(key, "Backspace" | "Delete");
        if deleting && !selection.is_empty() { return self.replace(""); }
        if deleting && !ctrl {
            // Editing is grapheme-based, not glyph-based: a font's fi ligature
            // must never turn Backspace into deleting two letters. Geometry and
            // visual motion still use the engine's caret stops.
            let byte = self.caret.byte_index;
            let range = if key == "Backspace" {
                self.value[..byte].grapheme_indices(true).next_back().map_or(byte, |(at, _)| at)..byte
            } else {
                byte..self.value[byte..].graphemes(true).next().map_or(byte, |g| byte + g.len())
            };
            return self.replace_range(range, "");
        }
        if !deleting && !shift && !selection.is_empty() && matches!(key, "ArrowLeft" | "ArrowRight") {
            let byte = if key == "ArrowLeft" { selection.start } else { selection.end };
            let caret = layout.caret_at(self.display_byte(byte, view.secret));
            self.goal = None;
            self.place(caret, view.secret, false);
            return false;
        }
        let words = Words { text: &self.value, secret_len: view.secret.then_some(layout.len_bytes()) };
        let next = layout.caret_move(caret, motion, &mut self.goal, &words);
        if deleting {
            let byte = self.source_byte(next.byte_index, view.secret);
            self.replace_range(byte.min(self.caret.byte_index)..byte.max(self.caret.byte_index), "")
        } else {
            self.place(next, view.secret, shift);
            false
        }
    }
    // Mouse/wheel operate on the displayed viewport, not a pending keyboard
    // reveal. Repainting is the point where that reveal becomes visible.
    pub fn hit(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2, extend: bool) {
        self.native_changed();
        if self.composing() { self.preedit(String::new(), None); }
        let Some(view) = self.view else { return; };
        let Some(block) = self.prepare_view(text, chain, false) else { return; };
        let layout = text.measure(block);
        let origin = self.origin(layout, view);
        if let Some(caret) = layout.hit_test(Vec2::new((point.x - origin.x) / view.size, (point.y - origin.y) / view.size)) {
            self.goal = None;
            self.place(caret, view.secret, extend);
        }
    }
    /// Desktop multi-click selection uses the same measured layout as caret
    /// placement. Keep the original unit for word/paragraph-granularity drags.
    pub(crate) fn mouse_down(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2, clicks: u8, shift: bool) {
        self.hit(text, chain, point, shift);
        let unit = match clicks { 2 => SelectionUnit::Word, 3 => SelectionUnit::Paragraph, _ => return };
        let Some(view) = self.view else { return; };
        let Some(cached) = &self.layout else { return; };
        let layout = text.measure(cached.block);
        let range = self.unit_range(layout, view.secret, unit);
        self.anchor = range.start;
        self.place(layout.caret_at(self.display_byte(range.end, view.secret)), view.secret, true);
        self.mouse_selection = Some((range, unit));
    }
    fn unit_range(&self, layout: &Layout, secret: bool, unit: SelectionUnit) -> Range<usize> {
        let byte = self.display_byte(self.caret.byte_index, secret);
        let range = match unit {
            SelectionUnit::Paragraph => layout.select_paragraph_at(byte),
            SelectionUnit::Word => {
                // Motion skips whitespace; selection must not swallow the
                // previous word when a click lands exactly at a word's start.
                let word = if secret { 0..layout.len_bytes() } else {
                    self.value.split_word_bound_indices().find(|(at, word)| *at <= byte && byte < at + word.len())
                        .or_else(|| self.value.split_word_bound_indices().next_back())
                        .map_or(byte..byte, |(at, word)| at..at + word.len())
                };
                layout.select_word_at(byte, &SelectedWord(word))
            }
        };
        self.source_byte(range.start, secret)..self.source_byte(range.end, secret)
    }
    pub(crate) fn mouse_drag(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2) {
        let selection = self.mouse_selection.clone();
        self.hit(text, chain, point, true);
        let Some((origin, unit)) = selection else { return; };
        let Some(view) = self.view else { return; };
        let Some(cached) = &self.layout else { return; };
        let layout = text.measure(cached.block);
        let range = self.unit_range(layout, view.secret, unit);
        let end = if range.start < origin.start { self.anchor = origin.end; range.start }
            else { self.anchor = origin.start; range.end.max(origin.end) };
        self.place(layout.caret_at(self.display_byte(end, view.secret)), view.secret, true);
        self.mouse_selection = Some((origin, unit));
    }
    pub(crate) fn stop_scrolling(&mut self) {
        for motion in &mut self.motion { motion.stop(); }
    }
    pub(crate) fn begin_scroll(&mut self, point: Vec2, now: Instant) {
        self.motion[0].begin_drag(-point.x, now);
        self.motion[1].begin_drag(-point.y, now);
    }
    pub(crate) fn sample_scroll(&mut self, point: Vec2, scale: f32, now: Instant) {
        self.motion[0].sample(-point.x, scale, now);
        self.motion[1].sample(-point.y, scale, now);
    }
    pub(crate) fn end_scroll(&mut self, now: Instant, scale: f32) {
        let axis = usize::from(!self.single_line);
        self.motion[1 - axis].stop();
        self.motion[axis].end_drag(now, scale);
    }
    fn scroll_extent(layout: &Layout, view: View) -> Vec2 {
        Vec2::new((layout.width_em() + 1.5 / view.size - view.inner().width / view.size).max(0.) * view.size,
            (layout.height_em() - view.inner().height / view.size).max(0.) * view.size)
    }
    pub(crate) fn can_scroll_axis(&self, text: &TextService, horizontal: bool) -> bool {
        let Some(view) = self.view else { return false; };
        let Some(cached) = &self.layout else { return false; };
        let extent = Self::scroll_extent(text.measure(cached.block), view);
        if horizontal { extent.x > 0.5 } else { extent.y > 0.5 }
    }
    pub(crate) fn scroll_input(&mut self, text: &mut TextService, chain: FontChainHandle,
        amount: f32, horizontal: bool, precise: bool) -> bool {
        let Some(view) = self.view else { return false; };
        let Some(block) = self.prepare_view(text, chain, false) else { return false; };
        let max = Self::scroll_extent(text.measure(block), view);
        let horizontal = horizontal || self.single_line;
        let axis = usize::from(!horizontal);
        self.motion[1 - axis].stop();
        let before = self.scroll;
        let (value, max) = if horizontal { (&mut self.scroll.x, max.x) } else { (&mut self.scroll.y, max.y) };
        *value = self.motion[axis].scroll(*value * view.size, max, amount, precise, Instant::now()) / view.size;
        self.follow_caret = false;
        self.scroll != before || self.motion[axis].active()
    }
    pub(crate) fn update_scroll(&mut self, text: &mut TextService, chain: FontChainHandle, dt: f32, scale: f32) -> bool {
        if !self.motion.iter().any(ScrollMotion::active) { return false; }
        if !self.visible || self.follow_caret { self.stop_scrolling(); return false; }
        let Some(view) = self.view else { self.stop_scrolling(); return false; };
        let Some(block) = self.prepare_view(text, chain, false) else { self.stop_scrolling(); return false; };
        if self.follow_caret { self.stop_scrolling(); return false; }
        let max = Self::scroll_extent(text.measure(block), view);
        let now = Instant::now();
        self.scroll.x = self.motion[0].advance(self.scroll.x * view.size, max.x, dt, scale, now) / view.size;
        self.scroll.y = self.motion[1].advance(self.scroll.y * view.size, max.y, dt, scale, now) / view.size;
        true // Includes the terminal frame; the next idle update returns false.
    }
    pub fn wheel(&mut self, text: &mut TextService, chain: FontChainHandle, amount: f32, horizontal: bool) -> bool {
        let Some(view) = self.view else { return false; };
        let Some(block) = self.prepare_view(text, chain, false) else { return false; };
        let before = self.scroll;
        if horizontal || self.single_line { self.scroll.x += amount / view.size; }
        else { self.scroll.y += amount / view.size; }
        self.clamp_scroll(text.measure(block), view);
        self.follow_caret = false;
        self.scroll != before
    }
    pub fn drag_scroll(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2, dt: f32) -> bool {
        let Some(view) = self.view else { return false; };
        let inner = view.inner();
        let speed = |p: f32, start: f32, extent: f32| {
            let distance = if p < start { p - start } else { (p - start - extent).max(0.) };
            (distance * 12.).clamp(-1200. * view.size / 16., 1200. * view.size / 16.) * dt.min(0.05)
        };
        let x = speed(point.x, inner.x, inner.width);
        let y = speed(point.y, inner.y, inner.height);
        let changed = self.wheel(text, chain, x, true) | self.wheel(text, chain, y, false);
        if changed { self.mouse_drag(text, chain, point); }
        changed
    }
    pub fn height(&mut self, renderer: &mut Renderer, width: f32, size: f32) -> f32 {
        let inner = View { rect: Rect::new(0., 0., width, 56.), size, secret: false }.inner();
        let height = self.block(&mut renderer.text, renderer.faces.prose[0], inner.width, size, false)
            .map_or(0., |b| renderer.text.measure(b).height_em() * size);
        (height + size * 1.5).clamp(size * 3.5, size * 10.)
    }
    pub fn ime_rect(&self, text: &TextService) -> Option<Rect> {
        if !self.visible { return None; }
        let view = self.view?;
        let layout = text.measure(self.layout.as_ref()?.block);
        let caret = layout.caret_rect(self.placed(layout, view.secret));
        let origin = self.origin(layout, view);
        let inner = view.inner();
        Some(Rect::new((origin.x + caret.x_em * view.size).clamp(inner.x, inner.x + inner.width),
            (origin.y + caret.y_em * view.size).clamp(inner.y, inner.y + inner.height),
            1.5, (caret.height_em * view.size).min(inner.height)))
    }
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        renderer: &mut Renderer,
        layer: &mut Layer,
        rect: Rect,
        size: f32,
        focused: bool,
        secret: bool,
        placeholder: &str,
        framed: bool,
    ) {
        let edge = if focused { size / 8. } else { size / 16. };
        let radius = size / 4.;
        if framed {
            layer.rounded_rect(
                rect,
                radius,
                color(if focused { 0x67d4ff } else { 0x526170 }),
            );
            layer.rounded_rect(
                Rect::new(
                    rect.x + edge,
                    rect.y + edge,
                    rect.width - 2. * edge,
                    rect.height - 2. * edge,
                ),
                (radius - edge).max(0.),
                color(if self.single_line { 0x36343b } else { 0x0e141b }),
            );
        }
        let view = View { rect, size, secret };
        if self.view.is_none_or(|old| old.rect.width != rect.width || old.rect.height != rect.height || old.size != size || old.secret != secret) {
            self.follow_caret = true;
        }
        self.view = Some(view);
        self.visible = true;
        self.mounted = true;
        let inner = view.inner();
        if self.value.is_empty() && self.composition.is_none() {
            let h = size * 1.3;
            let placeholder_rect = if self.single_line || self.center_one_line {
                Rect::new(inner.x, inner.y + (inner.height - h) / 2., inner.width, h)
            } else {
                inner
            };
            renderer.label(
                layer,
                placeholder,
                placeholder_rect,
                size,
                color(0xb7c2ce),
                false,
            );
        }
        if let Some(block) = self.prepare_view(&mut renderer.text, renderer.faces.prose[0], true) {
            let layout = renderer.text.measure(block);
            let caret = layout.caret_rect(self.placed(layout, secret));
            let origin = self.origin(layout, view);
            if focused {
                let selection = if let Some(c) = &self.composition {
                    // Underline composition separately; committed selection is being replaced.
                    c.replace.start..c.replace.start
                } else { self.range() };
                for span in layout.selection(self.display_byte(selection.start, secret)..self.display_byte(selection.end, secret)) {
                    layer.clipped_rect(
                        Rect::new(
                            origin.x + span.x_em * size,
                            origin.y + span.y_em * size,
                            span.width_em * size,
                            span.height_em * size,
                        ),
                        color(0x245773),
                        inner,
                    );
                }
            }
            if let Some(c) = &self.composition {
                let (display, _) = self.display();
                let map = |byte| if secret { display[..byte].graphemes(true).count() * "•".len() } else { byte };
                for span in layout.selection(map(c.replace.start)..map(c.replace.start + c.text.len())) {
                    layer.clipped_rect(Rect::new(origin.x + span.x_em * size,
                        origin.y + (span.y_em + span.height_em) * size - 2.,
                        span.width_em * size, 1.), color(0x67d4ff), inner);
                }
            }
            if let Some(range) = &self.native_composition {
                for span in layout.selection(self.display_byte(range.start, secret)..self.display_byte(range.end, secret)) {
                    layer.clipped_rect(Rect::new(origin.x + span.x_em * size,
                        origin.y + (span.y_em + span.height_em) * size - 2.,
                        span.width_em * size, 1.), color(0x67d4ff), inner);
                }
            }
            layer.draws.push(Draw {
                block,
                at: origin,
                size,
                color: color(0xe5eaf0),
                clip: Some(inner),
                ..Default::default()
            });
            if focused && self.composition.as_ref().is_none_or(|c| c.cursor.is_some()) {
                layer.clipped_rect(
                    Rect::new(
                        origin.x + caret.x_em * size,
                        origin.y + caret.y_em * size,
                        1.5,
                        caret.height_em * size,
                    ),
                    color(0x67d4ff),
                    inner,
                );
            }
        }
    }
}

fn normalize(value: &str, single_line: bool) -> String {
    if single_line { value.replace(['\r', '\n'], "") }
    else { value.replace("\r\n", "\n").replace('\r', "\n") }
}
fn char_boundary(value: &str, byte: usize) -> usize {
    let mut byte = byte.min(value.len());
    while !value.is_char_boundary(byte) { byte -= 1; }
    byte
}
fn reveal(offset: f32, at: f32, extent: f32, visible: f32) -> f32 {
    if at < offset || extent >= visible { at }
    else if at + extent > offset + visible { at + extent - visible }
    else { offset }
}

// Word policy belongs to Tau, not shaping. Skip whitespace, then cross a run of
// Unicode alphanumeric/underscore graphemes or punctuation/emoji graphemes.
// Masked fields act as one word rather than exposing the secret's word structure.
struct Words<'a> { text: &'a str, secret_len: Option<usize> }
fn word_kind(grapheme: &str) -> u8 {
    if grapheme.chars().all(char::is_whitespace) { 0 }
    else if grapheme.chars().any(|c| c.is_alphanumeric() || c == '_') { 1 }
    else { 2 }
}
impl WordBoundaries for Words<'_> {
    fn prev_word(&self, byte: usize) -> Option<usize> {
        if self.secret_len.is_some() { return Some(0); }
        let mut result = byte;
        let mut kind = 0;
        for (at, g) in self.text[..byte].grapheme_indices(true).rev() {
            let next = word_kind(g);
            if kind != 0 && next != kind { break; }
            result = at;
            kind = next;
        }
        Some(result)
    }
    fn next_word(&self, byte: usize) -> Option<usize> {
        if let Some(len) = self.secret_len { return Some(len); }
        let mut result = byte;
        let mut kind = 0;
        for (at, g) in self.text[byte..].grapheme_indices(true) {
            let next = word_kind(g);
            if kind != 0 && next != kind { break; }
            result = byte + at + g.len();
            kind = next;
        }
        Some(result)
    }
}

#[cfg(test)]
#[path = "../tests/unit/editor.rs"]
mod tests;
