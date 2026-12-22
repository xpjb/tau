use chad::{Ctx, wgpu};
use sanscale::{Align, Color, Draw, Rect, Style, TextService, Vec2};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
use barkdown::{Document, Faces, Preview, Theme};
use wgpu::util::DeviceExt;
pub(crate) mod trace;

pub fn color(hex: u32) -> Color {
    let channel = |n: u32| {
        let x = n as f32 / 255.;
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    };
    Color([
        channel(hex >> 16 & 255),
        channel(hex >> 8 & 255),
        channel(hex & 255),
        1.,
    ])
}
pub fn contains(r: Rect, p: Vec2) -> bool {
    r.width > 0.
        && r.height > 0.
        && p.x >= r.x
        && p.y >= r.y
        && p.x <= r.x + r.width
        && p.y <= r.y + r.height
}
/// Half-open bounds give adjacent sections an unambiguous pointer/copy boundary.
/// Corners are ordered top-left, top-right, bottom-right, bottom-left.
pub fn contains_rounded(rect: Rect, corners: [f32; 4], point: Vec2) -> bool {
    if !contains(rect, point) || point.x >= rect.x + rect.width || point.y >= rect.y + rect.height {
        return false;
    }
    let x = point.x - rect.x - rect.width * 0.5;
    let y = point.y - rect.y - rect.height * 0.5;
    let index = match (x > 0., y > 0.) {
        (false, false) => 0,
        (true, false) => 1,
        (true, true) => 2,
        (false, true) => 3,
    };
    let r = corners[index].clamp(0., rect.width.min(rect.height) * 0.5);
    let qx = x.abs() - rect.width * 0.5 + r;
    let qy = y.abs() - rect.height * 0.5 + r;
    qx.max(0.).hypot(qy.max(0.)) + qx.max(qy).min(0.) <= r
}
pub fn intersect(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    Rect::new(
        x,
        y,
        (a.x + a.width).min(b.x + b.width).max(x) - x,
        (a.y + a.height).min(b.y + b.height).max(y) - y,
    )
}
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Vertex {
    position: [f32; 2],
    color: [f32; 4],
    local: [f32; 2],
    half_size: [f32; 2],
    corners: [f32; 4],
    ripple: [f32; 4],
}
struct Shape {
    rect: Rect,
    clip: Rect,
    color: Color,
    corners: [f32; 4],
    ripple: Option<(Vec2, f32)>,
}
#[derive(Default)]
pub struct Layer {
    rects: Vec<Shape>,
    boundaries: Vec<(usize, usize, usize)>,
    pub draws: Vec<Draw>,
    pub images: Vec<(PathBuf, Rect, Rect)>,
}
struct PaintBatch<'a> {
    rects: &'a [Shape],
    draws: &'a [Draw],
    images: &'a [(PathBuf, Rect, Rect)],
}
impl Layer {
    /// Start a surface above everything already painted. Within a surface,
    /// shapes sit below images/text; batching must never cross this boundary.
    /// Container clipping still applies to every primitive appended by a child.
    pub fn above(&mut self) {
        let end = self.end();
        if end != (0, 0, 0) && self.boundaries.last() != Some(&end) {
            self.boundaries.push(end);
        }
    }
    fn end(&self) -> (usize, usize, usize) {
        (self.rects.len(), self.draws.len(), self.images.len())
    }
    pub fn checkpoint(&self) -> (usize, usize, usize, usize) {
        (self.rects.len(), self.boundaries.len(), self.draws.len(), self.images.len())
    }
    pub fn truncate(&mut self, (rects, boundaries, draws, images): (usize, usize, usize, usize)) {
        self.rects.truncate(rects);
        self.boundaries.truncate(boundaries);
        self.draws.truncate(draws);
        self.images.truncate(images);
    }
    fn batches(&self) -> impl Iterator<Item = PaintBatch<'_>> {
        let mut start = (0, 0, 0);
        self.boundaries.iter().copied().chain(std::iter::once(self.end())).filter_map(move |end| {
            if start == end { return None; }
            let batch = PaintBatch {
                rects: &self.rects[start.0..end.0],
                draws: &self.draws[start.1..end.1],
                images: &self.images[start.2..end.2],
            };
            start = end;
            Some(batch)
        })
    }
    /// Apply a container clip to the shapes, text and images appended by one
    /// child visit without changing its layout coordinates or editor geometry.
    pub fn with_clip<R>(&mut self, clip: Rect, draw: impl FnOnce(&mut Self) -> R) -> R {
        let (shapes, text, images) = (self.rects.len(), self.draws.len(), self.images.len());
        let result = draw(self);
        for shape in &mut self.rects[shapes..] { shape.clip = intersect(shape.clip, clip); }
        for draw in &mut self.draws[text..] { draw.clip = Some(draw.clip.map_or(clip, |r| intersect(r, clip))); }
        for (_, _, image_clip) in &mut self.images[images..] { *image_clip = intersect(*image_clip, clip); }
        result
    }
    pub fn rect(&mut self, rect: Rect, color: Color) {
        self.rounded_rect(rect, 0., color);
    }
    pub fn rounded_rect(&mut self, rect: Rect, radius: f32, color: Color) {
        self.clipped_rounded_rect(rect, radius, color, rect);
    }
    pub fn clipped_rect(&mut self, rect: Rect, color: Color, clip: Rect) {
        self.clipped_rounded_rect(rect, 0., color, clip);
    }
    pub fn clipped_rounded_rect(&mut self, rect: Rect, radius: f32, color: Color, clip: Rect) {
        self.clipped_corners(rect, [radius; 4], color, clip);
    }
    pub fn clipped_corners(&mut self, rect: Rect, corners: [f32; 4], color: Color, clip: Rect) {
        let clip = intersect(rect, clip);
        if clip.width > 0. && clip.height > 0. {
            self.rects.push(Shape {
                rect,
                clip,
                color,
                corners: corners.map(|r| r.clamp(0., rect.width.min(rect.height) * 0.5)),
                ripple: None,
            });
        }
    }
    /// Draws beneath text/images. Hover is quiet; a press is an expanding,
    /// rounded-surface-clipped circle instead of brightening the entire panel.
    pub fn surface_highlight(
        &mut self,
        rect: Rect,
        corners: [f32; 4],
        clip: Rect,
        pinned: bool,
        hovering: bool,
        ripple: Option<(Vec2, f32, f32)>,
    ) {
        let strength = if pinned { 0.035 } else if hovering { 0.018 } else { 0. };
        if strength > 0. {
            self.clipped_corners(rect, corners, Color([1., 1., 1., strength]), clip);
        }
        if let Some((center, radius, opacity)) = ripple.filter(|(_, radius, opacity)| *radius > 0. && *opacity > 0.) {
            let circle = Rect::new(center.x - radius, center.y - radius, radius * 2., radius * 2.);
            let visible = intersect(intersect(rect, clip), circle);
            if visible.width > 0. && visible.height > 0. {
                self.rects.push(Shape {
                    rect,
                    clip: visible,
                    color: Color([1., 1., 1., opacity]),
                    corners: corners.map(|r| r.clamp(0., rect.width.min(rect.height) * 0.5)),
                    ripple: Some((center, radius)),
                });
            }
        }
    }
}

pub struct MessageView {
    pub source: String,
    pub doc: Document,
    pub view: Preview,
    used: u64,
}
impl MessageView {
    pub fn update(&mut self, source: &str) {
        if self.source == source {
            return;
        }
        if let Some(tail) = source.strip_prefix(&self.source) {
            self.doc.append(tail).expect("valid UTF-8 append");
        } else {
            let mut prefix = self
                .source
                .bytes()
                .zip(source.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            while !source.is_char_boundary(prefix) {
                prefix -= 1;
            }
            self.doc
                .edit(prefix..self.source.len(), &source[prefix..])
                .expect("UTF-8 suffix replacement");
        }
        self.source = source.into();
    }
}
struct Image {
    #[allow(dead_code)]
    texture: wgpu::Texture,
    bind: wgpu::BindGroup,
    width: u32,
    height: u32,
    used: u64,
}
#[derive(Clone, PartialEq, Eq)]
pub struct TextPoint {
    pub key: String,
    pub byte: usize,
}
#[derive(Clone)]
pub struct Selection {
    pub anchor: TextPoint,
    pub focus: TextPoint,
}
enum ImageEntry {
    Pending,
    Ready(Image),
    Failed(String),
}
type DecodedImage = (PathBuf, Result<(Vec<u8>, u32, u32), String>);

pub struct Renderer {
    pub(crate) trace: Option<trace::Trace>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_format: wgpu::TextureFormat,
    pub text: TextService,
    pub faces: Faces,
    pub messages: HashMap<String, MessageView>,
    next_namespace: u32,
    message_clock: u64,
    image_clock: u64,
    pipeline: wgpu::RenderPipeline,
    image_pipeline: wgpu::RenderPipeline,
    image_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    images: HashMap<PathBuf, ImageEntry>,
    image_bytes: usize,
    image_tx: std::sync::mpsc::Sender<(PathBuf, u32)>,
    image_rx: std::sync::mpsc::Receiver<DecodedImage>,
    minimap: HashMap<PathBuf, Image>,
    minimap_bytes: usize,
    icons: HashMap<PathBuf, (u64, Image)>,
    scenes: HashMap<String, (barkdown::Scene, Rect)>,
    pub selection: Option<Selection>,
    message_order: Vec<String>,
    tooltip_labels: HashMap<&'static str, crate::tooltip::RichLabel>,
}
impl Renderer {
    pub fn new(ctx: &Ctx, wake: crate::net::Wake) -> Result<Self, String> {
        let mut text = TextService::new();
        let faces = crate::fonts::load(&mut text)?;
        text.set_target(&ctx.device, ctx.surface_format);
        let shader = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Tau shapes"),
                source: wgpu::ShaderSource::Wgsl(SHADER.into()),
            });
        let pipeline = ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Tau shapes"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<Vertex>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x4, 2 => Float32x2, 3 => Float32x2, 4 => Float32x4, 5 => Float32x4],
                    })],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: ctx.surface_format,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
        let image_layout =
            ctx.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("Tau image"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                            count: None,
                        },
                    ],
                });
        let layout = ctx
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(&image_layout)],
                immediate_size: 0,
            });
        let image_shader = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Tau image"),
                source: wgpu::ShaderSource::Wgsl(IMAGE_SHADER.into()),
            });
        let image_pipeline = ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Tau image"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &image_shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: 16,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2],
                    })],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &image_shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: ctx.surface_format,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });
        let sampler = ctx.device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let (image_tx, req_rx) = std::sync::mpsc::channel::<(PathBuf, u32)>();
        let (res_tx, image_rx) = std::sync::mpsc::channel::<DecodedImage>();
        let _ = std::thread::Builder::new().name("tau-image-decode".into()).spawn(move || {
            while let Ok((path, max_dim)) = req_rx.recv() {
                let decoded = Self::decode_image(&path, max_dim);
                if res_tx.send((path, decoded)).is_err() {
                    break;
                }
                wake();
            }
        });
        Ok(Self {
            trace: trace::Trace::from_env(&ctx.device, ctx.surface_format),
            device: ctx.device.clone(),
            queue: ctx.queue.clone(),
            surface_format: ctx.surface_format,
            text,
            faces,
            messages: HashMap::new(),
            message_clock: 0,
            image_clock: 0,
            next_namespace: 1,
            pipeline,
            image_pipeline,
            image_layout,
            sampler,
            images: HashMap::new(),
            image_bytes: 0,
            image_tx,
            image_rx,
            minimap: HashMap::new(),
            minimap_bytes: 0,
            icons: HashMap::new(),
            scenes: HashMap::new(),
            selection: None,
            message_order: vec![],
            tooltip_labels: HashMap::new(),
        })
    }
    pub fn label(
        &mut self,
        layer: &mut Layer,
        value: &str,
        rect: Rect,
        size: f32,
        color: Color,
        bold: bool,
    ) -> f32 {
        self.clipped_label(layer, value, rect, size, color, bold, rect)
    }
    fn prose_style(&self, bold: bool, wrap_em: Option<f32>) -> Style {
        Style { chain: self.faces.prose[usize::from(bold)], wrap_em, align: Align::Left, line_spacing: 1.15 }
    }
    pub fn label_width(&mut self, value: &str, size: f32, bold: bool) -> f32 {
        let style = self.prose_style(bold, None);
        self.text.shape_transient(value, &style)
            .map(|block| self.text.measure(block).width_em() * size).unwrap_or(0.)
    }
    pub fn label_height(&mut self, value: &str, width: f32, size: f32, bold: bool) -> f32 {
        let style = self.prose_style(bold, Some(width.max(1.) / size));
        self.text.shape_transient(value, &style)
            .map(|block| self.text.measure(block).height_em() * size).unwrap_or(0.)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn clipped_label(
        &mut self,
        layer: &mut Layer,
        value: &str,
        rect: Rect,
        size: f32,
        color: Color,
        bold: bool,
        clip: Rect,
    ) -> f32 {
        let style = self.prose_style(bold, Some(rect.width.max(1.) / size));
        if let Some(block) = self.text.shape_transient(value, &style) {
            let height = self.text.measure(block).height_em() * size;
            layer.draws.push(Draw {
                block, at: Vec2::new(rect.x, rect.y), size, color,
                clip: Some(intersect(rect, clip)), ..Default::default()
            });
            height
        } else {
            0.
        }
    }
    /// Single-line labels must end in an ellipsis, not a clipped second line.
    /// Filenames retain a short extension so narrow cards still identify file type.
    #[allow(clippy::too_many_arguments)]
    pub fn ellipsized_label(&mut self, layer: &mut Layer, value: &str, rect: Rect,
        size: f32, tint: Color, bold: bool, filename: bool, clip: Rect) {
        use unicode_segmentation::UnicodeSegmentation;
        let value = value.replace(['\n', '\r', '\t'], " ");
        let suffix = if filename {
            value.rsplit_once('.')
                .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty() && ext.graphemes(true).count() <= 10)
                .map(|(_, ext)| format!(".{ext}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let style = self.prose_style(bold, None);
        self.ellipsized_styled(layer, &value, &suffix, style, rect, size, tint, clip);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn ellipsized_styled(&mut self, layer: &mut Layer, value: &str, suffix: &str, style: Style,
        rect: Rect, size: f32, tint: Color, clip: Rect) {
        use unicode_segmentation::UnicodeSegmentation;
        let Some(mut block) = self.text.shape_transient(value, &style) else { return; };
        if self.text.measure(block).width_em() * size > rect.width {
            let tail = format!("…{suffix}");
            let Some(tail_block) = self.text.shape_transient(&tail, &style) else { return; };
            let tail = if self.text.measure(tail_block).width_em() * size <= rect.width { tail } else { "…".into() };
            let end = value.len() - if tail.len() > "…".len() { suffix.len() } else { 0 };
            let mut cuts: Vec<_> = value[..end].grapheme_indices(true).map(|(i, _)| i).collect();
            cuts.push(end);
            let (mut lo, mut hi) = (0, cuts.len());
            block = self.text.shape_transient(&tail, &style).unwrap();
            while lo < hi {
                let mid = (lo + hi) / 2;
                let candidate = self.text.shape_transient(&format!("{}{tail}", &value[..cuts[mid]]), &style).unwrap();
                if self.text.measure(candidate).width_em() * size <= rect.width {
                    block = candidate; lo = mid + 1;
                } else { hi = mid; }
            }
        }
        layer.draws.push(Draw { block, at: Vec2::new(rect.x, rect.y), size, color: tint,
            clip: Some(intersect(rect, clip)), ..Default::default() });
    }
    pub fn tooltip_height(&mut self, key: &'static str, content: &crate::tooltip::Content, width: f32, size: f32) -> f32 {
        let label = self.tooltip_labels.entry(key).or_insert_with(|| {
            let namespace = self.next_namespace;
            self.next_namespace += 1;
            crate::tooltip::RichLabel::new(namespace)
        });
        label.layout(&mut self.text, self.faces, content, width, size)
    }
    pub fn tooltip(&mut self, layer: &mut Layer, key: &'static str, rect: Rect, size: f32, clip: Rect) {
        let Some(label) = self.tooltip_labels.get(key) else { return; };
        layer.draws.push(Draw { block: label.block, at: Vec2::new(rect.x, rect.y), size,
            color: color(crate::tooltip::INK), paint: label.paint, clip: Some(intersect(rect, clip)) });
    }
    pub fn message_height(&mut self, key: &str, source: &str, width: f32, size: f32) -> f32 {
        self.message_clock += 1;
        let message = self.messages.entry(key.into()).or_insert_with(|| {
            let namespace = self.next_namespace;
            self.next_namespace += 1;
            MessageView {
                source: String::new(),
                doc: Document::new(""),
                view: Preview::new(namespace),
                used: 0,
            }
        });
        message.used = self.message_clock;
        message.update(source);
        message.view.sync(
            &message.doc,
            &mut self.text,
            self.faces,
            Theme::default(),
            width.max(1.),
            size,
        );
        message.view.height
    }
    #[allow(clippy::too_many_arguments)]
    pub fn message(
        &mut self,
        layer: &mut Layer,
        key: &str,
        at: Vec2,
        viewport: Rect,
        horizontal: f32,
        offscreen: bool,
    ) {
        let selection = (!offscreen).then(|| self.selection_range(key)).flatten();
        let Some(message) = self.messages.get_mut(key) else {
            return;
        };
        self.message_clock += 1;
        message.used = self.message_clock;
        let mut scene = message.view.scene(
            &mut self.text,
            &message.doc,
            viewport,
            Vec2::new(horizontal, viewport.y - at.y),
        );
        for decoration in scene.under.drain(..).chain(scene.over.drain(..)) {
            layer.clipped_rect(decoration.rect, decoration.color, viewport);
        }
        if let Some(range) = selection {
            for decoration in message
                .view
                .selection(&scene, &self.text, &message.doc, range)
            {
                layer.clipped_rect(decoration.rect, decoration.color, viewport);
            }
        }
        layer.draws.append(&mut scene.draws);
        if !offscreen {
            self.scenes.insert(key.into(), (scene, viewport));
        }
    }
    pub fn clear_scenes(&mut self) {
        self.scenes.clear();
        self.message_order.clear();
    }
    pub fn hit_link(&self, point: Vec2) -> Option<String> {
        for (key, (scene, viewport)) in &self.scenes {
            if contains(*viewport, point)
                && let Some(link) = self.messages[key].view.hit_link(scene, point, &self.text)
            {
                return Some(link);
            }
        }
        None
    }
    pub fn nearest_text(&self, point: Vec2) -> Option<TextPoint> {
        let mut nearest: Option<(TextPoint, f32, f32)> = None;
        for key in &self.message_order {
            let Some((scene, _)) = self.scenes.get(key) else {
                continue;
            };
            let m = &self.messages[key];
            if let Some((byte, dy, dx)) = m.view.nearest_source(scene, point, &self.text, &m.doc)
                && nearest
                    .as_ref()
                    .is_none_or(|(_, y, x)| dy < *y || dy == *y && dx < *x)
            {
                nearest = Some((
                    TextPoint {
                        key: key.clone(),
                        byte,
                    },
                    dy,
                    dx,
                ));
            }
        }
        nearest.map(|(point, _, _)| point)
    }
    pub fn text_at(&self, point: Vec2, max_dy: f32, max_dx: f32) -> Option<TextPoint> {
        let mut best: Option<(TextPoint, f32, f32)> = None;
        for key in &self.message_order {
            let Some((scene, clip)) = self.scenes.get(key) else {
                continue;
            };
            if !contains(*clip, point) {
                continue;
            }
            let m = &self.messages[key];
            if let Some((byte, dy, dx)) = m.view.nearest_source(scene, point, &self.text, &m.doc)
                && dy <= max_dy
                && dx <= max_dx
                && best
                    .as_ref()
                    .is_none_or(|(_, y, x)| dy < *y || dy == *y && dx < *x)
            {
                best = Some((
                    TextPoint {
                        key: key.clone(),
                        byte,
                    },
                    dy,
                    dx,
                ));
            }
        }
        best.map(|(point, _, _)| point)
    }
    pub fn select_word_at(&mut self, point: &TextPoint) {
        use unicode_segmentation::UnicodeSegmentation;
        let Some(entry) = self.messages.get(&point.key) else {
            return;
        };
        let byte = point.byte.min(entry.source.len());
        let range = entry
            .source
            .split_word_bound_indices()
            .find(|(at, word)| *at <= byte && byte < at + word.len())
            .or_else(|| entry.source.split_word_bound_indices().next_back())
            .map_or(byte..byte, |(at, word)| at..at + word.len());
        self.selection = Some(Selection {
            anchor: TextPoint {
                key: point.key.clone(),
                byte: range.start,
            },
            focus: TextPoint {
                key: point.key.clone(),
                byte: range.end,
            },
        });
    }
    pub fn select_message(&mut self, key: &str) {
        let Some(entry) = self.messages.get(key) else {
            return;
        };
        self.selection = Some(Selection {
            anchor: TextPoint {
                key: key.to_owned(),
                byte: 0,
            },
            focus: TextPoint {
                key: key.to_owned(),
                byte: entry.source.len(),
            },
        });
    }
    pub fn begin_selection(&mut self, point: TextPoint) {
        self.selection = Some(Selection {
            anchor: point.clone(),
            focus: point,
        });
    }
    pub fn extend_selection(&mut self, point: TextPoint) -> bool {
        if let Some(selection) = &mut self.selection
            && selection.focus != point
        {
            selection.focus = point;
            return true;
        }
        false
    }
    fn selection_range(&self, key: &str) -> Option<std::ops::Range<usize>> {
        let s = self.selection.as_ref()?;
        let a = self.message_order.iter().position(|k| k == &s.anchor.key)?;
        let b = self.message_order.iter().position(|k| k == &s.focus.key)?;
        let i = self.message_order.iter().position(|k| k == key)?;
        let (start, end) = if (a, s.anchor.byte) <= (b, s.focus.byte) {
            (&s.anchor, &s.focus)
        } else {
            (&s.focus, &s.anchor)
        };
        if i < a.min(b) || i > a.max(b) {
            return None;
        }
        let len = self.messages.get(key)?.source.len();
        let lo = if start.key == key {
            start.byte.min(len)
        } else {
            0
        };
        let hi = if end.key == key {
            end.byte.min(len)
        } else {
            len
        };
        (lo < hi).then_some(lo..hi)
    }
    pub fn selected_text(&self) -> Option<String> {
        self.selection.as_ref()?;
        let parts = self
            .message_order
            .iter()
            .filter_map(|key| {
                let range = self.selection_range(key)?;
                let m = &self.messages[key];
                Some(m.view.copy_selection(&m.doc, range))
            })
            .collect::<Vec<_>>();
        Some(parts.join("\n\n"))
    }
    pub(crate) fn order_messages(&mut self, keys: impl Iterator<Item = String>) {
        self.message_order = keys.collect();
        if self.selection.as_ref().is_some_and(|s|
            !self.message_order.contains(&s.anchor.key) || !self.message_order.contains(&s.focus.key)) {
            self.selection = None;
        }
    }
    /// Navigation/collapsing a disclosure is not cache pressure. Only retire
    /// least-recently-used documents when a bound is exceeded, never documents
    /// backing this frame's draws or an in-progress selection.
    pub(crate) fn trim_messages(&mut self, pinned: &std::collections::HashSet<String>) {
        let mut bytes: usize = self.messages.values().map(|m| m.source.len()).sum();
        let (max_bytes, max_documents) = (8 * 1024 * 1024, 4096);
        if bytes <= max_bytes && self.messages.len() <= max_documents { return; }
        let selected = self.selection.as_ref().and_then(|s| {
            let a = self.message_order.iter().position(|k| k == &s.anchor.key)?;
            let b = self.message_order.iter().position(|k| k == &s.focus.key)?;
            Some(self.message_order[a.min(b)..=a.max(b)].iter().collect::<std::collections::HashSet<_>>())
        }).unwrap_or_default();
        let mut cold = self.messages.iter().filter(|(key, _)| !pinned.contains(*key) && !selected.contains(*key))
            .map(|(key, m)| (m.used, key.clone())).collect::<Vec<_>>();
        cold.sort_unstable();
        for (_, key) in cold {
            if bytes <= max_bytes && self.messages.len() <= max_documents { break; }
            let mut message = self.messages.remove(&key).unwrap();
            bytes -= message.source.len();
            message.view.release(&mut self.text);
        }
        // A visible message/selection may itself exceed the limit; keep its
        // draw handles alive. The next viewport/navigation can reclaim it.
    }
    pub fn clear_messages(&mut self) {
        self.selection = None;
        for (_, mut m) in self.messages.drain() {
            m.view.release(&mut self.text);
        }
        self.minimap.clear();
        self.minimap_bytes = 0;
    }
    fn decode_image(path: &Path, max_dim: u32) -> Result<(Vec<u8>, u32, u32), String> {
        let mut reader = image::ImageReader::open(path)
            .map_err(|e| e.to_string())?
            .with_guessed_format()
            .map_err(|e| e.to_string())?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(64 * 1024 * 1024);
        limits.max_image_width = Some(16384);
        limits.max_image_height = Some(16384);
        reader.limits(limits);
        let decoded = reader.decode().map_err(|e| e.to_string())?;
        let decoded = if decoded.width() > max_dim || decoded.height() > max_dim {
            decoded.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
        } else {
            decoded
        };
        let rgba = decoded.to_rgba8();
        let (width, height) = rgba.dimensions();
        Ok((rgba.into_raw(), width, height))
    }
    pub fn has_image(&self, path: &Path) -> bool {
        self.images.contains_key(path)
    }
    pub fn image_settled(&self, path: &Path) -> bool {
        matches!(self.images.get(path), Some(ImageEntry::Ready(_) | ImageEntry::Failed(_)))
    }
    pub fn poll_images(&mut self) -> bool {
        const IMAGE_VRAM_LIMIT: usize = if cfg!(target_os = "android") { 64 * 1024 * 1024 } else { 384 * 1024 * 1024 };
        let mut changed = false;
        for _ in 0..2 {
            let Ok((path, decoded)) = self.image_rx.try_recv() else { break; };
            changed = true;
            match decoded {
                Ok((rgba, width, height)) => {
                    self.image_clock += 1;
                    let image = self.upload_image(&rgba, width, height, self.image_clock);
                    let bytes = (width as usize) * (height as usize) * 4;
                    if let Some(ImageEntry::Ready(old)) = self.images.remove(&path) {
                        self.image_bytes = self.image_bytes.saturating_sub((old.width as usize) * (old.height as usize) * 4);
                    }
                    while self.image_bytes + bytes > IMAGE_VRAM_LIMIT {
                        let Some(oldest) = self.images.iter()
                            .filter_map(|(k, v)| match v { ImageEntry::Ready(img) => Some((img.used, k)), _ => None })
                            .min_by_key(|(used, _)| *used)
                            .map(|(_, k)| k.clone()) else { break; };
                        if let Some(ImageEntry::Ready(old)) = self.images.remove(&oldest) {
                            self.image_bytes = self.image_bytes.saturating_sub((old.width as usize) * (old.height as usize) * 4);
                        }
                    }
                    self.image_bytes += bytes;
                    self.images.insert(path, ImageEntry::Ready(image));
                }
                Err(error) => {
                    self.images.insert(path, ImageEntry::Failed(error));
                }
            }
        }
        changed
    }
    pub fn image_size(
        &mut self,
        path: &Path,
    ) -> Result<Option<(u32, u32)>, String> {
        self.image_clock += 1;
        let clock = self.image_clock;
        match self.images.get_mut(path) {
            Some(ImageEntry::Ready(image)) => {
                image.used = clock;
                Ok(Some((image.width, image.height)))
            }
            Some(ImageEntry::Failed(error)) => Err(error.clone()),
            Some(ImageEntry::Pending) => Ok(None),
            None => {
                let max_dim = self.device.limits().max_texture_dimension_2d.min(4096);
                self.images.insert(path.to_owned(), ImageEntry::Pending);
                let _ = self.image_tx.send((path.to_owned(), max_dim));
                Ok(None)
            }
        }
    }
    fn make_bind_group(&self, texture: &wgpu::Texture) -> wgpu::BindGroup {
        self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.image_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&texture.create_view(&Default::default())),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        })
    }
    fn upload_image(&self, rgba: &[u8], width: u32, height: u32, used: u64) -> Image {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Tau preview"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            texture.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(width * 4), rows_per_image: None },
            texture.size(),
        );
        let bind = self.make_bind_group(&texture);
        Image { texture, bind, width, height, used }
    }
    pub fn touch_minimap(&mut self, key: &Path) -> bool {
        let Some(img) = self.minimap.get_mut(key) else { return false; };
        self.image_clock += 1;
        img.used = self.image_clock;
        true
    }
    pub fn render_to_minimap(
        &mut self,
        key: PathBuf,
        logical_w: f32,
        logical_h: f32,
        tex_w: u32,
        tex_h: u32,
        layer: &Layer,
    ) {
        let (tex_w, tex_h) = (tex_w.max(1), tex_h.max(1));
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Tau minimap"),
            size: wgpu::Extent3d { width: tex_w, height: tex_h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.surface_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        self.encode_layer(&view, (tex_w, tex_h), (logical_w.max(1.), logical_h.max(1.)), wgpu::Color::TRANSPARENT, layer, false);
        let bind = self.make_bind_group(&texture);
        self.image_clock += 1;
        let bytes = (tex_w as usize) * (tex_h as usize) * 4;
        if let Some(old) = self.minimap.remove(&key) {
            self.minimap_bytes = self.minimap_bytes.saturating_sub((old.width as usize) * (old.height as usize) * 4);
        }
        const MINIMAP_VRAM_LIMIT: usize = 24 * 1024 * 1024;
        while self.minimap_bytes + bytes > MINIMAP_VRAM_LIMIT && !self.minimap.is_empty() {
            let Some(oldest) = self.minimap.iter().min_by_key(|(_, img)| img.used).map(|(k, _)| k.clone()) else { break; };
            if let Some(old) = self.minimap.remove(&oldest) {
                self.minimap_bytes = self.minimap_bytes.saturating_sub((old.width as usize) * (old.height as usize) * 4);
            }
        }
        self.minimap_bytes += bytes;
        self.minimap.insert(key, Image { texture, bind, width: tex_w, height: tex_h, used: self.image_clock });
    }
    pub fn icon(
        &mut self,
        layer: &mut Layer,
        icon: crate::icons::Icon,
        rect: Rect,
        color: u32,
    ) {
        self.clipped_icon(layer, icon, rect, color, rect);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn clipped_icon(
        &mut self,
        layer: &mut Layer,
        icon: crate::icons::Icon,
        rect: Rect,
        color: u32,
        clip: Rect,
    ) {
        let size = rect.width.ceil().max(1.) as u32;
        let stamp = icon.stamp(color);
        // Simultaneous disabled/active/hovered icons must not alias the last tint.
        // Static controls have bounded palettes; TTL has 61 minute-sized variants.
        // Only the single context gauge can reuse one dynamic texture.
        let variant = if matches!(icon, crate::icons::Icon::Context(_)) { 0 } else { stamp };
        let key = PathBuf::from(format!("tau-icon/{}/{size}/{variant}", icon.name()));
        if self.icons.get(&key).is_none_or(|(old, _)| *old != stamp) {
            let rgba = icon.pixels(size, color);
            let image = self.upload_image(&rgba, size, size, 0);
            self.icons.insert(key.clone(), (stamp, image));
        }
        layer.images.push((key, rect, intersect(rect, clip)));
    }
    fn encode_layer(
        &mut self,
        target: &wgpu::TextureView,
        (width, height): (u32, u32),
        (lw, lh): (f32, f32),
        clear: wgpu::Color,
        layer: &Layer,
        traced: bool,
    ) -> (Vec<sanscale::Batch>, trace::Commands) {
        let mut commands = trace::Commands::default();
        let text_before = traced.then(trace::text_commands).flatten();
        let (sx, sy) = (width as f32 / lw, height as f32 / lh);
        self.text.set_pixel_scale(sx.min(sy));
        self.text.set_transform([
            2. / lw, 0., 0., 0.,
            0., -2. / lh, 0., 0.,
            0., 0., -1., 0.,
            -1., 1., 0., 1.,
        ]);
        let ndc = |x: f32, y: f32| [x / lw * 2. - 1., 1. - y / lh * 2.];
        let scale_clip = |r: Rect| Rect::new(r.x * sx, r.y * sy, r.width * sx, r.height * sy);
        let layers = layer.batches().collect::<Vec<_>>();
        let mut batches = vec![];
        let mut shapes = vec![];
        let mut image_buffers = vec![];
        for layer in &layers {
            batches.push(self.text.prepare(&self.device, &self.queue, layer.draws));
            let mut vertices = vec![];
            for shape in layer.rects {
                let r = shape.clip;
                let full = shape.rect;
                for [x, y] in [
                    [r.x, r.y],
                    [r.x + r.width, r.y],
                    [r.x, r.y + r.height],
                    [r.x, r.y + r.height],
                    [r.x + r.width, r.y],
                    [r.x + r.width, r.y + r.height],
                ] {
                    vertices.push(Vertex {
                        position: ndc(x, y),
                        color: shape.color.0,
                        local: [x - full.x - full.width * 0.5, y - full.y - full.height * 0.5],
                        half_size: [full.width * 0.5, full.height * 0.5],
                        corners: shape.corners,
                        ripple: shape.ripple.map_or([0.; 4], |(center, radius)| [
                            center.x - full.x - full.width * 0.5,
                            center.y - full.y - full.height * 0.5,
                            radius,
                            1.,
                        ]),
                    });
                }
            }
            shapes.push((
                vertices.len() as u32,
                self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: None,
                    contents: bytemuck::cast_slice(&vertices),
                    usage: wgpu::BufferUsages::VERTEX,
                }),
            ));
            let image_verts: Vec<[f32; 4]> = layer
                .images
                .iter()
                .flat_map(|(_, r, _)| {
                    [
                        [r.x, r.y, 0., 0.],
                        [r.x + r.width, r.y, 1., 0.],
                        [r.x, r.y + r.height, 0., 1.],
                        [r.x, r.y + r.height, 0., 1.],
                        [r.x + r.width, r.y, 1., 0.],
                        [r.x + r.width, r.y + r.height, 1., 1.],
                    ]
                    .map(|[x, y, u, v]| {
                        let p = ndc(x, y);
                        [p[0], p[1], u, v]
                    })
                })
                .collect();
            let image_buf = (!image_verts.is_empty()).then(|| {
                self.device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: None,
                    contents: bytemuck::cast_slice(&image_verts),
                    usage: wgpu::BufferUsages::VERTEX,
                })
            });
            image_buffers.push(image_buf);
        }
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Tau"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(clear), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            for (i, layer) in layers.iter().enumerate() {
                pass.set_scissor_rect(0, 0, width, height);
                if shapes[i].0 > 0 {
                    pass.set_pipeline(&self.pipeline);
                    pass.set_vertex_buffer(0, shapes[i].1.slice(..));
                    pass.draw(0..shapes[i].0, 0..1);
                    commands.shape_draws += 1;
                    commands.shape_vertices += u64::from(shapes[i].0);
                }
                if let Some(image_buf) = &image_buffers[i] {
                    pass.set_pipeline(&self.image_pipeline);
                    pass.set_vertex_buffer(0, image_buf.slice(..));
                    for (j, (path, _, clip)) in layer.images.iter().enumerate() {
                        if let Some(image) = self
                            .images
                            .get(path)
                            .and_then(|entry| match entry { ImageEntry::Ready(img) => Some(img), _ => None })
                            .or_else(|| self.minimap.get(path))
                            .or_else(|| self.icons.get(path).map(|(_, image)| image))
                            && let Some([x, y, w, h]) = scissor(scale_clip(*clip), width, height)
                        {
                            pass.set_scissor_rect(x, y, w, h);
                            pass.set_bind_group(0, &image.bind, &[]);
                            let start = (j * 6) as u32;
                            pass.draw(start..start + 6, 0..1);
                            commands.image_draws += 1;
                        }
                    }
                }
                for (index, segment) in batches[i].segments().iter().enumerate() {
                    let clip = segment.clip.unwrap_or(Rect::new(0., 0., lw, lh));
                    if let Some([x, y, w, h]) = scissor(scale_clip(clip), width, height) {
                        pass.set_scissor_rect(x, y, w, h);
                        self.text.draw_segment(&mut pass, &batches[i], index);
                    } else {
                        commands.skipped_text_segments += 1;
                    }
                }
            }
        }
        if traced { commands.finish_text(text_before); }
        self.queue.submit([encoder.finish()]);
        commands.submitted = true;
        (batches, commands)
    }
    pub fn draw(&mut self, ctx: &Ctx, target: &wgpu::TextureView, layer: &Layer) {
        #[cfg(not(target_os = "android"))]
        let _scope = living_telemetry::scope!("renderer", "draw");
        let trace_started = self.trace.as_ref().map(|_| std::time::Instant::now());
        let (width, height) = ctx.size();
        let clear = wgpu::Color { r: 0.0027, g: 0.004, b: 0.006, a: 1. };
        let (batches, commands) = self.encode_layer(target, (width, height), (width as f32, height as f32), clear, layer, trace_started.is_some());
        if let (Some(trace), Some(started)) = (&mut self.trace, trace_started) {
            #[cfg(not(target_os = "android"))]
            let _scope = living_telemetry::scope!("renderer", "diagnostics");
            let layers = layer.batches().collect::<Vec<_>>();
            trace.frame(ctx, &self.text, &layers, &batches, commands, started);
        }
    }
}
fn scissor(r: Rect, width: u32, height: u32) -> Option<[u32; 4]> {
    let x = r.x.floor().max(0.) as u32;
    let y = r.y.floor().max(0.) as u32;
    let right = (r.x + r.width).ceil().max(0.) as u32;
    let bottom = (r.y + r.height).ceil().max(0.) as u32;
    let w = right.min(width).saturating_sub(x);
    let h = bottom.min(height).saturating_sub(y);
    (w > 0 && h > 0).then_some([x, y, w, h])
}
const SHADER: &str = r#"
struct Out {
    @builtin(position) position: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) local: vec2<f32>,
    @location(2) half_size: vec2<f32>,
    @location(3) corners: vec4<f32>,
    @location(4) ripple: vec4<f32>,
}
@vertex fn vs(@location(0) pos: vec2<f32>, @location(1) color: vec4<f32>,
              @location(2) local: vec2<f32>, @location(3) half_size: vec2<f32>,
              @location(4) corners: vec4<f32>, @location(5) ripple: vec4<f32>) -> Out {
    return Out(vec4<f32>(pos,0.,1.), color, local, half_size, corners, ripple);
}
@fragment fn fs(in: Out) -> @location(0) vec4<f32> {
    let top = select(in.corners.x, in.corners.y, in.local.x > 0.);
    let bottom = select(in.corners.w, in.corners.z, in.local.x > 0.);
    let radius = select(top, bottom, in.local.y > 0.);
    let q = abs(in.local) - in.half_size + vec2<f32>(radius);
    let distance = length(max(q, vec2<f32>(0.))) + min(max(q.x, q.y), 0.) - radius;
    let coverage = clamp(0.5 - distance / max(fwidth(distance), 1.), 0., 1.);
    let circle_distance = length(in.local - in.ripple.xy) - in.ripple.z;
    let circle = clamp(0.5 - circle_distance / max(fwidth(circle_distance), 1.), 0., 1.);
    return vec4<f32>(in.color.rgb, in.color.a * select(1., coverage, radius > 0.) * select(1., circle, in.ripple.w > 0.));
}
"#;
const IMAGE_SHADER: &str = r#"
struct Out { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> }
@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var image_sampler: sampler;
@vertex fn vs(@location(0) pos: vec2<f32>, @location(1) uv: vec2<f32>) -> Out { return Out(vec4<f32>(pos,0.,1.),uv); }
@fragment fn fs(in: Out) -> @location(0) vec4<f32> { return textureSample(image,image_sampler,in.uv); }
"#;

#[cfg(test)]
#[path = "../tests/unit/render_tests.rs"]
mod tests;
