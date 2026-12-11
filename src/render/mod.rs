//! Rendering engine for OpenKit.
//!
//! Provides GPU-accelerated rendering using wgpu with a CPU fallback using skia-rs,
//! presented to the window through softbuffer.
//!
//! # GPU Acceleration
//!
//! The GPU renderer provides:
//! - Batched draw calls for minimal GPU overhead
//! - Custom WGSL shaders for primitives (rectangles, rounded rectangles, gradients)
//! - Texture atlas for efficient text and image rendering
//! - GPU-accelerated effects (blur, shadow, glow)
//! - Multi-sample anti-aliasing (MSAA)
//! - HDR support (when available)
//!
//! # Performance Tips
//!
//! - Draw calls are automatically batched - draw similar elements together
//! - Use the texture atlas for frequently-used images
//! - Minimize effect usage (blur, shadow) as they require extra passes

mod painter;
mod text;

#[cfg(feature = "gpu")]
pub mod gpu;

pub use painter::{Painter, DrawCommand};
pub use text::TextRenderer;

#[cfg(feature = "gpu")]
pub use gpu::{GpuRenderer, GpuConfig, GpuError, RenderStats, PowerPreference};

use crate::geometry::{Color, Point, Rect, Size, BorderRadius};
use crate::platform::Window;

use std::num::NonZeroU32;

use skia_rs_safe::canvas::raster::{PixelBuffer, Rasterizer};
use skia_rs_safe::core::{Color as SkiaColor, Matrix};
use skia_rs_safe::paint::{Paint, Style};
use skia_rs_safe::path::{parse_svg_path, Path as SkiaPath, PathBuilder};

/// The main renderer.
pub struct Renderer {
    #[cfg(feature = "gpu")]
    gpu: Option<GpuRenderer>,
    cpu: CpuRenderer,
    text: TextRenderer,
    /// Softbuffer surface for CPU rendering presentation
    software_surface: Option<SoftwareSurface>,
    /// Window reference for deferred surface creation
    window: std::sync::Arc<winit::window::Window>,
    /// Frame count for initial frames (to work around X11 timing)
    frame_count: u32,
}

/// Software surface for CPU rendering presentation using softbuffer.
struct SoftwareSurface {
    #[allow(dead_code)]
    context: softbuffer::Context<std::sync::Arc<winit::window::Window>>,
    surface: softbuffer::Surface<std::sync::Arc<winit::window::Window>, std::sync::Arc<winit::window::Window>>,
}

impl SoftwareSurface {
    #[allow(dead_code)]
    fn new(window: &Window) -> Option<Self> {
        Self::new_from_arc(window.inner_arc())
    }
    
    fn new_from_arc(arc: std::sync::Arc<winit::window::Window>) -> Option<Self> {
        let context = match softbuffer::Context::new(arc.clone()) {
            Ok(c) => c,
            Err(e) => {
                log::warn!("Failed to create softbuffer context: {}", e);
                return None;
            }
        };

        let surface = match softbuffer::Surface::new(&context, arc) {
            Ok(s) => s,
            Err(e) => {
                log::warn!("Failed to create softbuffer surface: {}", e);
                return None;
            }
        };

        Some(Self { context, surface })
    }

    fn present(&mut self, pixels: &[u8], width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }

        // Resize surface if needed
        if let Err(e) = self.surface.resize(
            NonZeroU32::new(width).unwrap(),
            NonZeroU32::new(height).unwrap(),
        ) {
            log::warn!("Failed to resize software surface: {}", e);
            return;
        }

        // Get buffer and copy pixels
        let mut buffer = match self.surface.buffer_mut() {
            Ok(b) => b,
            Err(e) => {
                log::warn!("Failed to get software surface buffer: {}", e);
                return;
            }
        };

        // Convert RGBA8 to the format softbuffer expects (0x00RRGGBB)
        let pixel_count = (width * height) as usize;
        for (i, pixel) in pixels.chunks_exact(4).take(pixel_count).enumerate() {
            if i >= buffer.len() {
                break;
            }
            let r = pixel[0] as u32;
            let g = pixel[1] as u32;
            let b = pixel[2] as u32;
            buffer[i] = (r << 16) | (g << 8) | b;
        }

        // Present
        if let Err(e) = buffer.present() {
            log::warn!("Failed to present software surface: {}", e);
        }
    }
}

impl Renderer {
    /// Create a new renderer for a window.
    ///
    /// The GPU backend does not draw 2D primitives yet, so this always renders on the CPU
    /// (skia-rs) and presents through softbuffer. Use [`Renderer::with_config`] to opt into
    /// the GPU backend explicitly.
    pub fn new(window: &Window) -> Self {
        #[cfg(feature = "gpu")]
        let gpu: Option<GpuRenderer> = {
            log::info!("GPU 2D rendering not yet implemented, using CPU rendering (skia-rs)");
            None
        };

        #[cfg(not(feature = "gpu"))]
        log::info!("Using CPU rendering (skia-rs)");

        // Defer software surface creation until first resize to ensure window is mapped
        Self {
            #[cfg(feature = "gpu")]
            gpu,
            cpu: CpuRenderer::new(),
            text: TextRenderer::new(),
            software_surface: None,
            window: window.inner_arc(),
            frame_count: 0,
        }
    }

    /// Create a new renderer with custom GPU configuration.
    #[cfg(feature = "gpu")]
    pub fn with_config(window: &Window, config: GpuConfig) -> Self {
        let gpu = GpuRenderer::new(window, config).ok();

        Self {
            gpu,
            cpu: CpuRenderer::new(),
            text: TextRenderer::new(),
            software_surface: None,
            window: window.inner_arc(),
            frame_count: 0,
        }
    }

    /// Resize the renderer.
    pub fn resize(&mut self, size: Size) {
        #[cfg(feature = "gpu")]
        if let Some(gpu) = &mut self.gpu {
            gpu.resize(size);
        }
        self.cpu.resize(size);
        
        // Create software surface on first resize (when window is mapped)
        if self.software_surface.is_none() {
            #[cfg(feature = "gpu")]
            let should_create = self.gpu.is_none();
            #[cfg(not(feature = "gpu"))]
            let should_create = true;
            
            if should_create {
                self.software_surface = SoftwareSurface::new_from_arc(self.window.clone());
                if self.software_surface.is_some() {
                    log::info!("Software surface created for CPU rendering presentation (deferred)");
                }
            }
        }
    }

    /// Begin a new frame.
    pub fn begin_frame(&mut self, background: Color) {
        #[cfg(feature = "gpu")]
        if let Some(gpu) = &mut self.gpu {
            let _ = gpu.begin_frame(background);
            return;
        }
        self.cpu.begin_frame(background);
    }

    /// End the frame and present.
    pub fn end_frame(&mut self) {
        #[cfg(feature = "gpu")]
        if let Some(gpu) = &mut self.gpu {
            let _ = gpu.end_frame();
            return;
        }
        self.cpu.end_frame();

        // Present CPU-rendered pixels to window using softbuffer
        if let Some(surface) = &mut self.software_surface {
            let size = self.cpu.size;
            surface.present(self.cpu.pixels(), size.width as u32, size.height as u32);
        }
        
        self.frame_count += 1;
    }
    
    /// Returns true if we need to force another paint for X11 timing workaround.
    /// Call this after end_frame() and force a repaint if it returns true.
    pub fn needs_initial_frames(&self) -> bool {
        self.frame_count <= 5
    }

    /// Get a painter for drawing.
    pub fn painter(&mut self) -> Painter {
        Painter::new()
    }

    /// Execute draw commands.
    pub fn draw(&mut self, commands: &[DrawCommand]) {
        for cmd in commands {
            match cmd {
                DrawCommand::Rect { rect, color, radius } => {
                    self.draw_rect(*rect, *color, *radius);
                }
                DrawCommand::Text { text, position, color, size } => {
                    self.draw_text(text, *position, *color, *size);
                }
                DrawCommand::Line { from, to, color, width } => {
                    self.draw_line(*from, *to, *color, *width);
                }
                DrawCommand::Image { rect, .. } => {
                    // TODO: Image rendering
                    self.draw_rect(*rect, Color::from_rgb8(200, 200, 200), BorderRadius::ZERO);
                }
                DrawCommand::StrokeRoundedRect { rect, color, radius, width } => {
                    self.stroke_rounded_rect(*rect, *color, *radius, *width);
                }
                DrawCommand::Path { path, rect, color, viewbox } => {
                    self.draw_path(path, *rect, *color, *viewbox);
                }
            }
        }
    }

    /// Draw an SVG path scaled to fit within the given rect.
    pub fn draw_path(&mut self, path: &str, rect: Rect, color: Color, viewbox: (f32, f32, f32, f32)) {
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            return;
        }
        self.cpu.draw_path(path, rect, color, viewbox);
    }

    /// Draw a stroked rounded rectangle.
    pub fn stroke_rounded_rect(&mut self, rect: Rect, color: Color, _radius: BorderRadius, width: f32) {
        // For now, use stroke_rect as fallback
        // TODO: Implement proper rounded rect stroking in CPU/GPU backends
        self.stroke_rect(rect, color, width);
    }

    /// Draw a filled rectangle.
    pub fn draw_rect(&mut self, rect: Rect, color: Color, radius: BorderRadius) {
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            // GPU path - would use wgpu
            return;
        }
        self.cpu.draw_rect(rect, color, radius);
    }

    /// Draw text.
    pub fn draw_text(&mut self, text: &str, position: Point, color: Color, size: f32) {
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            // GPU path
            return;
        }
        self.cpu.draw_text(text, position, color, size, &mut self.text);
    }

    /// Draw a line.
    pub fn draw_line(&mut self, from: Point, to: Point, color: Color, width: f32) {
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            return;
        }
        self.cpu.draw_line(from, to, color, width);
    }

    /// Draw a stroked rectangle.
    pub fn stroke_rect(&mut self, rect: Rect, color: Color, width: f32) {
        // Draw four lines for the stroke
        let x = rect.x();
        let y = rect.y();
        let max_x = rect.max_x();
        let max_y = rect.max_y();
        self.draw_line(Point::new(x, y), Point::new(max_x, y), color, width);
        self.draw_line(Point::new(max_x, y), Point::new(max_x, max_y), color, width);
        self.draw_line(Point::new(max_x, max_y), Point::new(x, max_y), color, width);
        self.draw_line(Point::new(x, max_y), Point::new(x, y), color, width);
    }

    /// Measure text size.
    pub fn measure_text(&self, text: &str, size: f32) -> Size {
        self.text.measure(text, size)
    }

    /// Get the pixel buffer for software rendering (for presenting to window).
    pub fn pixels(&self) -> Option<&[u8]> {
        Some(self.cpu.pixels())
    }
}

/// GPU renderer using wgpu.

/// CPU renderer using skia-rs raster backend.
pub struct CpuRenderer {
    pixel_buffer: PixelBuffer,
    size: Size,
}

impl CpuRenderer {
    pub fn new() -> Self {
        Self {
            pixel_buffer: PixelBuffer::new(1, 1),
            size: Size::new(1.0, 1.0),
        }
    }

    pub fn resize(&mut self, size: Size) {
        if size.width > 0.0 && size.height > 0.0 {
            self.size = size;
            let w = size.width as i32;
            let h = size.height as i32;
            self.pixel_buffer = PixelBuffer::new(w, h);
        }
    }

    pub fn begin_frame(&mut self, background: Color) {
        let [r, g, b, a] = background.to_rgba8();
        // Fill all pixels with background color (RGBA format)
        let pixels = &mut self.pixel_buffer.pixels;
        for chunk in pixels.chunks_exact_mut(4) {
            chunk[0] = r;
            chunk[1] = g;
            chunk[2] = b;
            chunk[3] = a;
        }
    }

    pub fn end_frame(&mut self) {
        // Pixels are already in the buffer, nothing to do
    }

    pub fn pixels(&self) -> &[u8] {
        // PixelBuffer.pixels is already Vec<u8> in RGBA format
        &self.pixel_buffer.pixels
    }

    pub fn draw_rect(&mut self, rect: Rect, color: Color, radius: BorderRadius) {
        if !radius.is_zero() {
            // Rounded rectangle: rasterize the corner path with skia-rs
            let path = create_rounded_rect_path(rect, radius);
            let paint = fill_paint(color);
            let mut rasterizer = Rasterizer::new(&mut self.pixel_buffer);
            rasterizer.draw_path(&path, &paint);
            return;
        }

        let [r, g, b, a] = color.to_rgba8();

        // Manually fill pixels
        let x_start = rect.x().max(0.0) as i32;
        let y_start = rect.y().max(0.0) as i32;
        let x_end = (rect.x() + rect.width()).min(self.size.width) as i32;
        let y_end = (rect.y() + rect.height()).min(self.size.height) as i32;
        let stride = self.pixel_buffer.width;
        
        // PixelBuffer.pixels is Vec<u8> in RGBA format (4 bytes per pixel)
        for y in y_start..y_end {
            for x in x_start..x_end {
                let idx = ((y * stride + x) * 4) as usize;
                if idx + 3 < self.pixel_buffer.pixels.len() {
                    // Alpha blend if the color has transparency
                    if a < 255 {
                        let alpha = a as f32 / 255.0;
                        let inv_alpha = 1.0 - alpha;
                        self.pixel_buffer.pixels[idx] = (r as f32 * alpha + self.pixel_buffer.pixels[idx] as f32 * inv_alpha) as u8;
                        self.pixel_buffer.pixels[idx + 1] = (g as f32 * alpha + self.pixel_buffer.pixels[idx + 1] as f32 * inv_alpha) as u8;
                        self.pixel_buffer.pixels[idx + 2] = (b as f32 * alpha + self.pixel_buffer.pixels[idx + 2] as f32 * inv_alpha) as u8;
                        self.pixel_buffer.pixels[idx + 3] = 255; // Result is opaque
                    } else {
                        self.pixel_buffer.pixels[idx] = r;
                        self.pixel_buffer.pixels[idx + 1] = g;
                        self.pixel_buffer.pixels[idx + 2] = b;
                        self.pixel_buffer.pixels[idx + 3] = a;
                    }
                }
            }
        }
    }

    pub fn draw_line(&mut self, from: Point, to: Point, color: Color, width: f32) {
        let [r, g, b, a] = color.to_rgba8();
        let skia_color = SkiaColor::from_argb(a, r, g, b);

        let mut paint = Paint::new();
        paint.set_color(skia_color.into());
        paint.set_style(Style::Stroke);
        paint.set_stroke_width(width);
        paint.set_anti_alias(true);

        let mut rasterizer = Rasterizer::new(&mut self.pixel_buffer);

        let p0 = skia_rs_safe::core::Point::new(from.x, from.y);
        let p1 = skia_rs_safe::core::Point::new(to.x, to.y);
        rasterizer.draw_line(p0, p1, &paint);
    }

    pub fn draw_text(&mut self, text: &str, position: Point, color: Color, size: f32, text_renderer: &mut TextRenderer) {
        if text.is_empty() {
            return;
        }
        
        let [r, g, b, a] = color.to_rgba8();
        
        // Rasterize the text using cosmic-text
        let (text_width, text_height, text_pixels) = text_renderer.rasterize(text, size, [r, g, b, a]);
        
        if text_width == 0 || text_height == 0 {
            return;
        }
        
        // Blit text pixels to the pixel buffer
        // position.y is the baseline, so offset up by most of the text height
        let dest_x = position.x as i32;
        let dest_y = (position.y - size * 0.8) as i32;
        let stride = self.pixel_buffer.width;
        let dest_pixels = &mut self.pixel_buffer.pixels;
        
        for ty in 0..text_height as i32 {
            for tx in 0..text_width as i32 {
                let src_idx = ((ty as u32 * text_width + tx as u32) * 4) as usize;
                let dx = dest_x + tx;
                let dy = dest_y + ty;
                
                if dx >= 0 && dy >= 0 && dx < stride && dy < (self.size.height as i32) {
                    let dest_idx = ((dy * stride + dx) * 4) as usize;
                    
                    if src_idx + 3 < text_pixels.len() && dest_idx + 3 < dest_pixels.len() {
                        let src_a = text_pixels[src_idx + 3] as f32 / 255.0;
                        
                        if src_a > 0.0 {
                            // Alpha blend
                            let inv_a = 1.0 - src_a;
                            dest_pixels[dest_idx] = (text_pixels[src_idx] as f32 + dest_pixels[dest_idx] as f32 * inv_a) as u8;
                            dest_pixels[dest_idx + 1] = (text_pixels[src_idx + 1] as f32 + dest_pixels[dest_idx + 1] as f32 * inv_a) as u8;
                            dest_pixels[dest_idx + 2] = (text_pixels[src_idx + 2] as f32 + dest_pixels[dest_idx + 2] as f32 * inv_a) as u8;
                            dest_pixels[dest_idx + 3] = (text_pixels[src_idx + 3] as f32 + dest_pixels[dest_idx + 3] as f32 * inv_a) as u8;
                        }
                    }
                }
            }
        }
    }

    /// Draw an SVG path scaled to fit within the given rect.
    /// Supports the full SVG path syntax (M, L, H, V, C, S, Q, T, A, Z and relative forms).
    pub fn draw_path(&mut self, path_str: &str, rect: Rect, color: Color, viewbox: (f32, f32, f32, f32)) {
        let (vb_x, vb_y, vb_w, vb_h) = viewbox;
        if vb_w <= 0.0 || vb_h <= 0.0 {
            return;
        }

        let path = match parse_svg_path(path_str) {
            Ok(path) => path,
            Err(e) => {
                log::warn!("Failed to parse SVG path: {}", e);
                return;
            }
        };

        // Calculate scale and offset to fit path in rect
        let scale_x = rect.width() / vb_w;
        let scale_y = rect.height() / vb_h;
        let scale = scale_x.min(scale_y);
        let offset_x = rect.x() - vb_x * scale + (rect.width() - vb_w * scale) / 2.0;
        let offset_y = rect.y() - vb_y * scale + (rect.height() - vb_h * scale) / 2.0;
        let matrix = Matrix::translate(offset_x, offset_y).concat(&Matrix::scale(scale, scale));

        let paint = fill_paint(color);
        let mut rasterizer = Rasterizer::new(&mut self.pixel_buffer);
        rasterizer.set_matrix(&matrix);
        rasterizer.draw_path(&path, &paint);
    }
}

/// Create an anti-aliased fill paint for a color.
fn fill_paint(color: Color) -> Paint {
    let [r, g, b, a] = color.to_rgba8();
    let mut paint = Paint::new();
    paint.set_color(SkiaColor::from_argb(a, r, g, b).into());
    paint.set_style(Style::Fill);
    paint.set_anti_alias(true);
    paint
}

/// Create a rounded rectangle path with per-corner radii.
fn create_rounded_rect_path(rect: Rect, radius: BorderRadius) -> SkiaPath {
    let mut pb = PathBuilder::new();

    let x = rect.x();
    let y = rect.y();
    let w = rect.width();
    let h = rect.height();

    let tl = radius.top_left.min(w / 2.0).min(h / 2.0);
    let tr = radius.top_right.min(w / 2.0).min(h / 2.0);
    let br = radius.bottom_right.min(w / 2.0).min(h / 2.0);
    let bl = radius.bottom_left.min(w / 2.0).min(h / 2.0);

    // Top edge
    pb.move_to(x + tl, y);
    pb.line_to(x + w - tr, y);

    // Top right corner
    if tr > 0.0 {
        pb.quad_to(x + w, y, x + w, y + tr);
    }

    // Right edge
    pb.line_to(x + w, y + h - br);

    // Bottom right corner
    if br > 0.0 {
        pb.quad_to(x + w, y + h, x + w - br, y + h);
    }

    // Bottom edge
    pb.line_to(x + bl, y + h);

    // Bottom left corner
    if bl > 0.0 {
        pb.quad_to(x, y + h, x, y + h - bl);
    }

    // Left edge
    pb.line_to(x, y + tl);

    // Top left corner
    if tl > 0.0 {
        pb.quad_to(x, y, x + tl, y);
    }

    pb.close();
    pb.build()
}

impl Default for CpuRenderer {
    fn default() -> Self {
        Self::new()
    }
}

/// Render error types.
#[derive(Debug, Clone)]
pub enum RenderError {
    SurfaceCreation(String),
    NoAdapter,
    DeviceCreation(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RenderError::SurfaceCreation(e) => write!(f, "Failed to create surface: {}", e),
            RenderError::NoAdapter => write!(f, "No suitable GPU adapter found"),
            RenderError::DeviceCreation(e) => write!(f, "Failed to create device: {}", e),
        }
    }
}

impl std::error::Error for RenderError {}
