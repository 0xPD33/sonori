use glyphon::{
    Attrs, Buffer, Cache, Color, ColorMode, Family, FontSystem, Metrics, Resolution, Shaping,
    SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer as GlyphonTextRenderer, Viewport,
    Weight,
};
use std::sync::Arc;
use wgpu::{Device, Queue, TextureView};
use winit::dpi::PhysicalSize;

// Import window constants for consistent margins
use super::window::{LEFT_MARGIN, RIGHT_MARGIN};

/// A text renderer that uses glyphon to render text
pub struct TextRenderer {
    font_system: FontSystem,
    cache: SwashCache,
    atlas: TextAtlas,
    renderer: GlyphonTextRenderer,
    buffer: Buffer,
    spans_buffer: Buffer,
    device: Arc<Device>,
    queue: Arc<Queue>,
    size: PhysicalSize<u32>,
    _surface_format: wgpu::TextureFormat,
    _cache_ref: Cache,
    viewport: Viewport,
    cached_layout: Option<CachedTextLayout>,
    cached_spans: Option<CachedSpansLayout>,
    /// Cached `measure_text` widths keyed by `(text, scale_bits)`.
    cached_measure: Vec<(String, u32, f32)>,
    /// Shaped buffers for `render_text_batch`, by slot.
    batch_buffers: Vec<(BatchKey, Buffer)>,
    /// Shaped buffers for `render_labels`, by slot.
    label_buffers: Vec<(LabelKey, Buffer)>,
    label_widths: Vec<(LabelKey, f32)>,
    /// Body text uses the bundled Inter instead of the system sans.
    bundled_font: bool,
}

/// One body-text entry for `render_text_batch`.
pub struct TextBatchItem<'a> {
    pub text: &'a str,
    pub x: f32,
    pub y: f32,
    pub color: [f32; 4],
}

#[derive(Default, PartialEq)]
struct BatchKey {
    text: String,
    font_size_bits: u32,
    buffer_width_bits: u32,
    bundled_font: bool,
}

/// Line height of a label, as a multiple of its font size.
pub const LABEL_LINE: f32 = 1.25;

/// Inter 4.1, SIL Open Font License 1.1 (assets/fonts/OFL.txt).
const LABEL_FONT_MEDIUM: &[u8] = include_bytes!("../../assets/fonts/Inter-Medium.ttf");
const LABEL_FONT_SEMIBOLD: &[u8] = include_bytes!("../../assets/fonts/Inter-SemiBold.ttf");

/// One line of text at a position, for `render_labels`. `px` is the font size
/// in physical pixels; `y` is the top of the line box.
pub struct Label {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub px: f32,
    pub color: [f32; 4],
    pub bold: bool,
    /// Physical px rectangle outside which the label is cut off.
    pub clip: Option<[f32; 4]>,
}

#[derive(Default, PartialEq)]
struct LabelKey {
    text: String,
    px_bits: u32,
    bold: bool,
}

struct CachedTextLayout {
    text: String,
    font_size: f32,
    buffer_width: f32,
    bundled_font: bool,
}

struct CachedSpansLayout {
    text: String,
    /// Coalesced `(byte_end, rgba)` runs; empty when all spans share one color
    /// so `TextArea.default_color` updates opacity/color without reshaping.
    runs: Vec<(usize, [u8; 4])>,
    font_size_bits: u32,
    line_height_bits: u32,
    buffer_width_bits: u32,
    bundled_font: bool,
}

/// Parameters for drawing one body-text string alongside rich spans.
pub struct TextDraw<'a> {
    pub text: &'a str,
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub color: [f32; 4],
    pub area_width: u32,
}

/// Parameters for drawing one rich-span paragraph.
pub struct SpansDraw<'a> {
    pub spans: &'a [(&'a str, [f32; 4])],
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub line_height: f32,
    pub area_width: u32,
}

fn rgba_u8(c: [f32; 4]) -> [u8; 4] {
    [
        (c[0] * 255.0) as u8,
        (c[1] * 255.0) as u8,
        (c[2] * 255.0) as u8,
        (c[3].clamp(0.0, 1.0) * 255.0) as u8,
    ]
}

fn spans_match_cache(
    cached: &CachedSpansLayout,
    spans: &[(&str, [f32; 4])],
    uniform_color: bool,
) -> bool {
    let mut pos = 0usize;
    for (part, _) in spans {
        if cached.text.get(pos..pos + part.len()) != Some(*part) {
            return false;
        }
        pos += part.len();
    }
    if pos != cached.text.len() {
        return false;
    }
    if uniform_color {
        return cached.runs.is_empty();
    }
    if cached.runs.is_empty() {
        return false;
    }
    let mut run_idx = 0usize;
    let mut end = 0usize;
    let mut cur_color: Option<[u8; 4]> = None;
    for (part, color) in spans {
        if part.is_empty() {
            continue;
        }
        let rgba = rgba_u8(*color);
        match cur_color {
            None => {
                cur_color = Some(rgba);
                end = part.len();
            }
            Some(prev) if prev == rgba => {
                end += part.len();
            }
            Some(prev) => {
                if cached.runs.get(run_idx) != Some(&(end, prev)) {
                    return false;
                }
                run_idx += 1;
                cur_color = Some(rgba);
                end += part.len();
            }
        }
    }
    if let Some(last) = cur_color {
        if cached.runs.get(run_idx) != Some(&(end, last)) {
            return false;
        }
        run_idx += 1;
    }
    run_idx == cached.runs.len()
}

impl TextRenderer {
    /// Create a new text renderer
    pub fn new(
        device: Arc<Device>,
        queue: Arc<Queue>,
        size: PhysicalSize<u32>,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        Self::with_color_mode(device, queue, size, surface_format, ColorMode::Accurate)
    }

    /// `ColorMode::Web` treats colors as sRGB values, for non-sRGB surfaces.
    pub fn with_color_mode(
        device: Arc<Device>,
        queue: Arc<Queue>,
        size: PhysicalSize<u32>,
        surface_format: wgpu::TextureFormat,
        color_mode: ColorMode,
    ) -> Self {
        Self::with_color_mode_and_font_system(device, queue, size, surface_format, color_mode, None)
    }

    /// Reuses an existing `FontSystem` when supplied, skipping the system font scan.
    pub fn with_color_mode_and_font_system(
        device: Arc<Device>,
        queue: Arc<Queue>,
        size: PhysicalSize<u32>,
        surface_format: wgpu::TextureFormat,
        color_mode: ColorMode,
        font_system: Option<FontSystem>,
    ) -> Self {
        let mut font_system = font_system.unwrap_or_else(|| {
            // Parses all system fonts; slow, and far slower in debug builds.
            let mut fs = FontSystem::new();
            // Labels use the bundled Inter, so they look the same on every system.
            // A system sans without a Medium face made cosmic-text fall back to a serif.
            for face in [LABEL_FONT_MEDIUM, LABEL_FONT_SEMIBOLD] {
                fs.db_mut().load_font_data(face.to_vec());
            }
            fs
        });
        let cache = SwashCache::new();

        // Create a cache for the TextAtlas
        let cache_ref = Cache::new(&device);

        // Create viewport
        let viewport = Viewport::new(&device, &cache_ref);

        // Create the text atlas with the correct parameters
        let mut atlas =
            TextAtlas::with_color_mode(&device, &queue, &cache_ref, surface_format, color_mode);

        // Create the text renderer with the correct parameters
        let renderer =
            GlyphonTextRenderer::new(&mut atlas, &device, wgpu::MultisampleState::default(), None);

        // Create text buffer with smaller default metrics for less intrusive text
        let mut buffer = Buffer::new(&mut font_system, Metrics::new(16.0, 20.0));
        let mut spans_buffer = Buffer::new(&mut font_system, Metrics::new(16.0, 20.0));

        // Set the buffer size to match the window size
        buffer.set_size(
            &mut font_system,
            Some(size.width as f32),
            Some(size.height as f32),
        );
        spans_buffer.set_size(
            &mut font_system,
            Some(size.width as f32),
            Some(size.height as f32),
        );

        Self {
            font_system,
            cache,
            atlas,
            renderer,
            buffer,
            spans_buffer,
            device,
            queue,
            size,
            _surface_format: surface_format,
            _cache_ref: cache_ref,
            viewport,
            cached_layout: None,
            cached_spans: None,
            cached_measure: Vec::new(),
            batch_buffers: Vec::new(),
            label_buffers: Vec::new(),
            label_widths: Vec::new(),
            bundled_font: false,
        }
    }

    /// Returns the font database so a rebuilt window can reuse it.
    pub fn into_font_system(self) -> FontSystem {
        self.font_system
    }

    /// Resize the text renderer
    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        self.size = size;

        // Update the buffer sizes
        self.buffer.set_size(
            &mut self.font_system,
            Some(size.width as f32),
            Some(size.height as f32),
        );
        self.spans_buffer.set_size(
            &mut self.font_system,
            Some(size.width as f32),
            Some(size.height as f32),
        );

        // Update the viewport resolution
        self.viewport.update(
            &self.queue,
            Resolution {
                width: size.width,
                height: size.height,
            },
        );
        self.cached_layout = None;
        self.cached_spans = None;
        self.cached_measure.clear();
    }

    /// Measure the rendered width of text at a given scale (single line, no wrapping)
    pub fn measure_text(&mut self, text: &str, scale: f32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let scale_bits = scale.to_bits();
        if let Some((_, _, width)) =
            self.cached_measure
                .iter()
                .find(|(cached_text, cached_scale, _)| {
                    cached_text == text && *cached_scale == scale_bits
                })
        {
            return *width;
        }
        self.cached_layout = None;
        self.buffer.lines.clear();
        let font_size = 10.0 * scale;
        let metrics = Metrics::new(font_size, font_size * 1.1);
        let family = self.body_family();
        self.buffer.set_metrics(&mut self.font_system, metrics);
        self.buffer.set_size(&mut self.font_system, None, None);
        self.buffer.set_text(
            &mut self.font_system,
            text,
            &Attrs::new().family(family),
            Shaping::Advanced,
        );
        self.buffer.shape_until_scroll(&mut self.font_system, true);
        let width = self
            .buffer
            .layout_runs()
            .map(|run| run.line_w)
            .next()
            .unwrap_or(0.0);
        if self.cached_measure.len() >= 64 {
            self.cached_measure.clear();
        }
        self.cached_measure
            .push((text.to_string(), scale_bits, width));
        width
    }

    /// Height of `text` wrapped to `area_width`, as `render_text` lays it out.
    /// It shapes with the same cache key, so a frame that measures and then
    /// renders the same text shapes it once.
    pub fn text_height(&mut self, text: &str, scale: f32, color: [f32; 4], area_width: u32) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        self.layout_text(text, scale, color, area_width);
        self.buffer
            .layout_runs()
            .last()
            .map_or(0.0, |run| run.line_top + run.line_height)
    }

    fn layout_text(&mut self, text: &str, scale: f32, color: [f32; 4], area_width: u32) -> Color {
        let font_size = 10.0 * scale;
        let metrics = Metrics::new(font_size, font_size * 1.1);

        let text_color_rgba = [
            (color[0] * 255.0) as u8,
            (color[1] * 255.0) as u8,
            (color[2] * 255.0) as u8,
            (color[3] * 255.0) as u8,
        ];
        let text_color = Color::rgba(
            text_color_rgba[0],
            text_color_rgba[1],
            text_color_rgba[2],
            text_color_rgba[3],
        );

        // Wrap at the text area width, with unlimited height for scrolling.
        // Omit color from Attrs so TextArea.default_color animates without reshaping.
        let buffer_width = area_width as f32 - (LEFT_MARGIN + RIGHT_MARGIN);
        let needs_layout = self.cached_layout.as_ref().is_none_or(|cached| {
            cached.text != text
                || cached.font_size != font_size
                || cached.buffer_width != buffer_width
                || cached.bundled_font != self.bundled_font
        });

        if needs_layout {
            let family = self.body_family();
            self.buffer.lines.clear();
            self.buffer.set_metrics(&mut self.font_system, metrics);
            self.buffer
                .set_size(&mut self.font_system, Some(buffer_width), None);
            self.buffer.set_text(
                &mut self.font_system,
                text,
                &Attrs::new().family(family),
                Shaping::Advanced,
            );
            self.buffer.shape_until_scroll(&mut self.font_system, true);
            self.cached_layout = Some(CachedTextLayout {
                text: text.to_string(),
                font_size,
                buffer_width,
                bundled_font: self.bundled_font,
            });
        }
        text_color
    }

    /// Render text at a specific position with proper wrapping and clipping
    pub fn render_text(
        &mut self,
        view: &TextureView,
        encoder: &mut wgpu::CommandEncoder,
        text: &str,
        x: f32,
        y: f32,
        scale: f32,
        color: [f32; 4],
        area_width: u32,
        _area_height: u32,
        clip_rect: Option<(u32, u32, u32, u32)>,
    ) {
        if text.is_empty() {
            return;
        }

        let text_color = self.layout_text(text, scale, color, area_width);
        self.draw_buffer(view, encoder, x, y, text_color, clip_rect);
    }

    fn layout_spans(
        &mut self,
        spans: &[(&str, [f32; 4])],
        scale: f32,
        line_height: f32,
        area_width: u32,
    ) -> Color {
        let font_size = 10.0 * scale;
        let buffer_width = area_width as f32 - (LEFT_MARGIN + RIGHT_MARGIN);
        let font_size_bits = font_size.to_bits();
        let line_height_bits = line_height.to_bits();
        let buffer_width_bits = buffer_width.to_bits();
        let bundled_font = self.bundled_font;

        let mut first_rgba = None;
        let mut uniform_color = true;
        for (text, color) in spans {
            if text.is_empty() {
                continue;
            }
            let rgba = rgba_u8(*color);
            match first_rgba {
                None => first_rgba = Some(rgba),
                Some(first) if first != rgba => {
                    uniform_color = false;
                    break;
                }
                _ => {}
            }
        }
        let default_rgba = first_rgba.unwrap_or([0; 4]);

        let needs_layout = self.cached_spans.as_ref().is_none_or(|cached| {
            cached.font_size_bits != font_size_bits
                || cached.line_height_bits != line_height_bits
                || cached.buffer_width_bits != buffer_width_bits
                || cached.bundled_font != bundled_font
                || !spans_match_cache(cached, spans, uniform_color)
        });

        let to_color = |rgba: [u8; 4]| Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
        if needs_layout {
            let base = Attrs::new().family(self.body_family());
            let total_len = spans.iter().map(|(t, _)| t.len()).sum();
            let mut text = String::with_capacity(total_len);
            let mut runs: Vec<(usize, [u8; 4])> = Vec::new();

            self.spans_buffer.lines.clear();
            self.spans_buffer.set_metrics(
                &mut self.font_system,
                Metrics::new(font_size, font_size * line_height),
            );
            self.spans_buffer
                .set_size(&mut self.font_system, Some(buffer_width), None);

            if uniform_color {
                for (part, _) in spans {
                    text.push_str(part);
                }
                self.spans_buffer
                    .set_text(&mut self.font_system, &text, &base, Shaping::Advanced);
            } else {
                for (part, color) in spans {
                    if part.is_empty() {
                        continue;
                    }
                    text.push_str(part);
                    let rgba = rgba_u8(*color);
                    let end = text.len();
                    if let Some(last) = runs.last_mut().filter(|(_, lc)| *lc == rgba) {
                        last.0 = end;
                    } else {
                        runs.push((end, rgba));
                    }
                }
                let mut start = 0usize;
                let rich = runs.iter().map(|&(end, rgba)| {
                    let slice = &text[start..end];
                    start = end;
                    (slice, base.clone().color(to_color(rgba)))
                });
                self.spans_buffer.set_rich_text(
                    &mut self.font_system,
                    rich,
                    &base,
                    Shaping::Advanced,
                    None,
                );
            }
            self.spans_buffer
                .shape_until_scroll(&mut self.font_system, true);
            self.cached_spans = Some(CachedSpansLayout {
                text,
                runs,
                font_size_bits,
                line_height_bits,
                buffer_width_bits,
                bundled_font,
            });
        }
        to_color(default_rgba)
    }

    /// Renders `spans` (each text with its own color) as one wrapped paragraph,
    /// reusing the shaped buffer when text and colors are unchanged.
    pub fn render_spans(
        &mut self,
        view: &TextureView,
        encoder: &mut wgpu::CommandEncoder,
        spans: &[(&str, [f32; 4])],
        x: f32,
        y: f32,
        scale: f32,
        line_height: f32,
        area_width: u32,
    ) {
        self.render_text_and_spans(
            view,
            encoder,
            None,
            Some(SpansDraw {
                spans,
                x,
                y,
                scale,
                line_height,
                area_width,
            }),
        );
    }

    /// Draws an optional body-text string and optional rich-span paragraph in one
    /// prepare call and render pass, avoiding a mid-frame queue submit.
    pub fn render_text_and_spans(
        &mut self,
        view: &TextureView,
        encoder: &mut wgpu::CommandEncoder,
        text: Option<TextDraw<'_>>,
        spans: Option<SpansDraw<'_>>,
    ) {
        let text_area_spec = text.filter(|t| !t.text.is_empty()).map(|t| {
            let color = self.layout_text(t.text, t.scale, t.color, t.area_width);
            (t.x, t.y, color)
        });
        let spans_area_spec = spans.filter(|s| !s.spans.is_empty()).map(|s| {
            let color = self.layout_spans(s.spans, s.scale, s.line_height, s.area_width);
            (s.x, s.y, color)
        });
        if text_area_spec.is_none() && spans_area_spec.is_none() {
            return;
        }
        self.viewport.update(
            &self.queue,
            Resolution {
                width: self.size.width,
                height: self.size.height,
            },
        );
        let bounds = TextBounds {
            left: 0,
            top: 0,
            right: self.size.width as i32,
            bottom: self.size.height as i32,
        };
        let mut areas = Vec::with_capacity(2);
        if let Some((x, y, default_color)) = text_area_spec {
            areas.push(TextArea {
                buffer: &self.buffer,
                left: x,
                top: y,
                scale: 1.0,
                bounds,
                default_color,
                custom_glyphs: &[],
            });
        }
        if let Some((x, y, default_color)) = spans_area_spec {
            areas.push(TextArea {
                buffer: &self.spans_buffer,
                left: x,
                top: y,
                scale: 1.0,
                bounds,
                default_color,
                custom_glyphs: &[],
            });
        }
        if self
            .renderer
            .prepare(
                &self.device,
                &self.queue,
                &mut self.font_system,
                &mut self.atlas,
                &self.viewport,
                areas,
                &mut self.cache,
            )
            .is_err()
        {
            return;
        }
        let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Text Render Pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        let _ = self
            .renderer
            .render(&self.atlas, &self.viewport, &mut render_pass);
    }

    fn draw_buffer(
        &mut self,
        view: &TextureView,
        encoder: &mut wgpu::CommandEncoder,
        x: f32,
        y: f32,
        text_color: Color,
        clip_rect: Option<(u32, u32, u32, u32)>,
    ) {
        self.viewport.update(
            &self.queue,
            Resolution {
                width: self.size.width,
                height: self.size.height,
            },
        );

        let (clip_x, clip_y, clip_w, clip_h) =
            clip_rect.unwrap_or((0, 0, self.size.width, self.size.height));

        let text_area = TextArea {
            buffer: &self.buffer,
            left: x,
            top: y,
            scale: 1.0,
            bounds: TextBounds {
                left: clip_x as i32,
                top: clip_y as i32,
                right: (clip_x + clip_w) as i32,
                bottom: (clip_y + clip_h) as i32,
            },
            default_color: text_color,
            custom_glyphs: &[],
        };

        let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Text Render Pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });

        render_pass.set_scissor_rect(clip_x, clip_y, clip_w, clip_h);

        if self
            .renderer
            .prepare(
                &self.device,
                &self.queue,
                &mut self.font_system,
                &mut self.atlas,
                &self.viewport,
                [text_area],
                &mut self.cache,
            )
            .is_ok()
        {
            let _ = self
                .renderer
                .render(&self.atlas, &self.viewport, &mut render_pass);
        }
    }

    /// Draws all text in the bundled Inter, so its size is the same on every system.
    pub fn use_bundled_font(&mut self) {
        self.bundled_font = true;
        self.cached_layout = None;
        self.cached_spans = None;
        self.cached_measure.clear();
    }

    /// Draws multiple body-text items in one prepare and render pass.
    pub fn render_text_batch(
        &mut self,
        view: &TextureView,
        encoder: &mut wgpu::CommandEncoder,
        items: &[TextBatchItem<'_>],
        scale: f32,
        area_width: u32,
    ) {
        let font_size = 10.0 * scale;
        let buffer_width = (area_width as f32 - (LEFT_MARGIN + RIGHT_MARGIN)).max(1.0);
        let mut active: Vec<(usize, &TextBatchItem<'_>)> = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            if item.text.is_empty() {
                continue;
            }
            self.batch_buffer(i, item.text, font_size, buffer_width);
            active.push((i, item));
        }
        if active.is_empty() {
            return;
        }
        self.viewport.update(
            &self.queue,
            Resolution {
                width: self.size.width,
                height: self.size.height,
            },
        );
        let bounds = TextBounds {
            left: 0,
            top: 0,
            right: self.size.width as i32,
            bottom: self.size.height as i32,
        };
        let to_color = |c: [f32; 4]| {
            Color::rgba(
                (c[0] * 255.0) as u8,
                (c[1] * 255.0) as u8,
                (c[2] * 255.0) as u8,
                (c[3].clamp(0.0, 1.0) * 255.0) as u8,
            )
        };
        let areas = active.iter().map(|&(slot, item)| TextArea {
            buffer: &self.batch_buffers[slot].1,
            left: item.x,
            top: item.y,
            scale: 1.0,
            bounds,
            default_color: to_color(item.color),
            custom_glyphs: &[],
        });
        if self
            .renderer
            .prepare(
                &self.device,
                &self.queue,
                &mut self.font_system,
                &mut self.atlas,
                &self.viewport,
                areas,
                &mut self.cache,
            )
            .is_err()
        {
            return;
        }
        let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Text Batch Render Pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        let _ = self
            .renderer
            .render(&self.atlas, &self.viewport, &mut render_pass);
    }

    fn batch_buffer(&mut self, index: usize, text: &str, font_size: f32, buffer_width: f32) {
        while self.batch_buffers.len() <= index {
            let buffer = Buffer::new(&mut self.font_system, Metrics::new(16.0, 20.0));
            self.batch_buffers.push((BatchKey::default(), buffer));
        }
        let key = BatchKey {
            text: text.to_string(),
            font_size_bits: font_size.to_bits(),
            buffer_width_bits: buffer_width.to_bits(),
            bundled_font: self.bundled_font,
        };
        let family = self.body_family();
        let (cached, buffer) = &mut self.batch_buffers[index];
        if *cached != key {
            buffer.lines.clear();
            buffer.set_metrics(
                &mut self.font_system,
                Metrics::new(font_size, font_size * 1.1),
            );
            buffer.set_size(&mut self.font_system, Some(buffer_width), None);
            buffer.set_text(
                &mut self.font_system,
                text,
                &Attrs::new().family(family),
                Shaping::Advanced,
            );
            buffer.shape_until_scroll(&mut self.font_system, true);
            *cached = key;
        }
    }

    fn body_family(&self) -> Family<'static> {
        if self.bundled_font {
            Family::Name("Inter")
        } else {
            Family::SansSerif
        }
    }

    /// Width of one line of `text` as `render_labels` draws it.
    pub fn measure_label(&mut self, text: &str, px: f32, bold: bool) -> f32 {
        let key = LabelKey {
            text: text.to_string(),
            px_bits: px.to_bits(),
            bold,
        };
        if let Some((_, width)) = self.label_widths.iter().find(|(k, _)| *k == key) {
            return *width;
        }
        let index = self.label_buffer(0, text, px, bold);
        let width = self.label_buffers[index]
            .1
            .layout_runs()
            .map(|run| run.line_w)
            .fold(0.0, f32::max);
        if self.label_widths.len() >= 256 {
            self.label_widths.clear();
        }
        self.label_widths.push((key, width));
        width
    }

    /// Draws single-line labels in one pass. Each label keeps its shaped buffer
    /// while its text, size, and weight stay the same, so only colour changes are free.
    pub fn render_labels(
        &mut self,
        view: &TextureView,
        encoder: &mut wgpu::CommandEncoder,
        labels: &[Label],
    ) {
        self.render_label_layer(view, encoder, labels, 0);
    }

    /// `render_labels` for a second layer of the same frame: its labels take the
    /// slots after `first_slot`, so the shaped buffers of the layer below stay.
    /// Submit the encoder of the layer below first: glyphon keeps one vertex buffer.
    pub fn render_label_layer(
        &mut self,
        view: &TextureView,
        encoder: &mut wgpu::CommandEncoder,
        labels: &[Label],
        first_slot: usize,
    ) {
        if labels.is_empty() {
            return;
        }
        // Slot 0 serves `measure_label`; labels use slots from 1 on.
        let base = first_slot + 1;
        for (i, label) in labels.iter().enumerate() {
            self.label_buffer(base + i, &label.text, label.px, label.bold);
        }
        self.viewport.update(
            &self.queue,
            Resolution {
                width: self.size.width,
                height: self.size.height,
            },
        );
        let to_color = |c: [f32; 4]| {
            Color::rgba(
                (c[0] * 255.0) as u8,
                (c[1] * 255.0) as u8,
                (c[2] * 255.0) as u8,
                (c[3].clamp(0.0, 1.0) * 255.0) as u8,
            )
        };
        let full = TextBounds {
            left: 0,
            top: 0,
            right: self.size.width as i32,
            bottom: self.size.height as i32,
        };
        let areas = labels.iter().enumerate().map(|(i, label)| TextArea {
            buffer: &self.label_buffers[base + i].1,
            left: label.x,
            top: label.y,
            scale: 1.0,
            bounds: label.clip.map_or(full, |[x, y, w, h]| TextBounds {
                left: x.floor() as i32,
                top: y.floor() as i32,
                right: (x + w).ceil() as i32,
                bottom: (y + h).ceil() as i32,
            }),
            default_color: to_color(label.color),
            custom_glyphs: &[],
        });
        if self
            .renderer
            .prepare(
                &self.device,
                &self.queue,
                &mut self.font_system,
                &mut self.atlas,
                &self.viewport,
                areas,
                &mut self.cache,
            )
            .is_err()
        {
            return;
        }
        let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Label Render Pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        let _ = self
            .renderer
            .render(&self.atlas, &self.viewport, &mut render_pass);
    }

    /// Shapes `text` into label slot `index` unless it already holds it.
    fn label_buffer(&mut self, index: usize, text: &str, px: f32, bold: bool) -> usize {
        while self.label_buffers.len() <= index {
            let buffer = Buffer::new(&mut self.font_system, Metrics::new(16.0, 20.0));
            self.label_buffers.push((LabelKey::default(), buffer));
        }
        let key = LabelKey {
            text: text.to_string(),
            px_bits: px.to_bits(),
            bold,
        };
        let (cached, buffer) = &mut self.label_buffers[index];
        if *cached != key {
            buffer.set_metrics(&mut self.font_system, Metrics::new(px, px * LABEL_LINE));
            buffer.set_size(&mut self.font_system, None, None);
            let weight = if bold {
                Weight::SEMIBOLD
            } else {
                Weight::MEDIUM
            };
            buffer.set_text(
                &mut self.font_system,
                text,
                &Attrs::new().family(Family::Name("Inter")).weight(weight),
                Shaping::Advanced,
            );
            buffer.shape_until_scroll(&mut self.font_system, true);
            *cached = key;
        }
        index
    }

    /// Trim the atlas to free unused entries.
    /// Call once per frame AFTER queue.submit(), not between render_text calls.
    pub fn trim_atlas(&mut self) {
        self.atlas.trim();
    }
}
