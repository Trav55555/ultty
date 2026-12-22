//! GPU rendering subsystem for terminal emulation.
//!
//! This module provides hardware-accelerated rendering using wgpu:
//! - [`Renderer`] - Main renderer with device/queue management
//! - [`GlyphAtlas`] - Texture atlas for glyph caching
//! - [`TextRenderer`] - Text shaping and rendering with cosmic-text
//! - [`ColorScheme`] - Terminal color palette

mod atlas;
mod bg_cache;
pub mod block_chars;
pub mod color;
mod command_palette;
mod cpu_frame;
mod cursor;
mod decoration;
mod emoji;
mod image;
mod image_cache;
mod native_render;
mod overlays;
mod panes;
mod pipeline;
mod powerline;
mod screenshot;
mod search_bar;
mod tabbar;
mod text;
mod text_cache;

pub use atlas::{AtlasStats, GlyphAtlas};
pub use color::{ColorScheme, Rgba};
pub use cpu_frame::{shows_output, CpuFrame};
pub use pipeline::RenderPipeline;
pub use text::{FontGridKey, FontGridSet, Fonts, SharedFontSystem, TextRenderer};

use crate::config::{ColorConfig, FontConfig};
#[cfg(test)]
use crate::grid::Color;
use crate::grid::{CellFlags, CursorShape, Terminal};
use crate::tabs::TabBarState;
use crate::url::DetectedUrl;
use crate::vim::CopyMode;
use block_chars::block_char_rects;
use powerline::{powerline_triangle, triangle_points, PowerlineTriangle};
use std::sync::Arc;
use wgpu::util::DeviceExt;

const DEFAULT_WINDOW_CORNER_RADIUS: f32 = 10.0;

#[allow(clippy::too_many_arguments)]
fn append_powerline_triangle(
    vertices: &mut Vec<Vertex>,
    indices: &mut Vec<u32>,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    direction: PowerlineTriangle,
    color: Rgba,
) {
    let points = triangle_points(direction);
    let base = vertices.len() as u32;
    let color = color.to_array();

    for (px, py) in points {
        vertices.push(Vertex {
            position: [x + px * width, y + py * height],
            tex_coord: [0.0, 0.0],
            color,
            is_color: 0,
        });
    }

    indices.push(base);
    indices.push(base + 1);
    indices.push(base + 2);
}

/// Overlay state for rendering vim mode and URL highlights.
#[derive(Debug)]
pub struct OverlayState<'a> {
    /// Vim copy mode state (if active)
    pub copy_mode: Option<&'a CopyMode>,
    /// Detected URLs to highlight
    pub urls: &'a [DetectedUrl],
    /// Whether Ctrl is held (for URL highlighting)
    pub ctrl_held: bool,
    /// Tab bar state (if tabs are visible)
    pub tab_bar: Option<&'a TabBarState>,
    /// Visual bell active (border flash)
    pub bell_active: bool,
    /// Pane recently received control-plane input (Issue #241 visibility indicator)
    pub control_input_active: bool,
    /// Keyboard shortcuts overlay visible
    pub shortcuts_visible: bool,
    /// Keybindings to display in shortcuts overlay
    pub keybindings: Option<&'a [(String, String)]>,
    /// Protocol status rows to display in the status overlay
    pub protocol_status: Option<&'a [(String, String)]>,
    /// Whether cursor should be visible in current blink phase
    pub cursor_blink_visible: bool,
    /// Text the input method is composing, drawn over the cursor
    pub ime_preedit: Option<ImePreedit<'a>>,
    /// The command palette, when it is open
    pub command_palette: Option<&'a crate::command_palette::CommandPalette>,
    /// The floating overlay search bar, when it is open
    pub search_bar: Option<&'a crate::search_bar::SearchBar>,
}

/// Uncommitted input method text and where it goes: the top-left corner of
/// the cursor cell, in window pixels.
#[derive(Debug, Clone, Copy)]
pub struct ImePreedit<'a> {
    pub text: &'a str,
    pub x: f32,
    pub y: f32,
}

impl<'a> Default for OverlayState<'a> {
    fn default() -> Self {
        Self {
            copy_mode: None,
            urls: &[],
            ctrl_held: false,
            tab_bar: None,
            bell_active: false,
            control_input_active: false,
            shortcuts_visible: false,
            keybindings: None,
            protocol_status: None,
            cursor_blink_visible: true, // Default visible
            ime_preedit: None,
            command_palette: None,
            search_bar: None,
        }
    }
}

/// A pane as the multi-pane frame draws it: its terminal, its rectangle,
/// and the shown native sessions bound to it (ADR 0025), whose full scenes
/// are drawn in place of its grid text.
pub struct PaneDraw<'a> {
    pub terminal: &'a Terminal,
    pub info: PaneInfo,
    pub sessions: Vec<&'a dyn crate::scene::view::NativeRenderSource>,
    /// Visible native selection highlights in this pane.
    pub selection: Vec<crate::scene::SearchMatch>,
}

/// Information about a pane for rendering.
#[derive(Debug, Clone, Copy)]
pub struct PaneInfo {
    /// X offset in pixels
    pub x: f32,
    /// Y offset in pixels
    pub y: f32,
    /// Width in pixels
    pub width: f32,
    /// Height in pixels
    pub height: f32,
    /// Whether this pane is focused
    pub is_focused: bool,
    /// Whether this pane recently received control-plane input (#241)
    pub control_input_active: bool,
}

impl PaneInfo {
    /// Create a new pane info.
    pub fn new(x: f32, y: f32, width: f32, height: f32, is_focused: bool) -> Self {
        Self {
            x,
            y,
            width,
            height,
            is_focused,
            control_input_active: false,
        }
    }

    /// Mark whether this pane recently received control-plane input.
    pub fn with_control_input_active(mut self, active: bool) -> Self {
        self.control_input_active = active;
        self
    }

    /// Create pane info for a single full-screen terminal.
    pub fn full_screen(width: f32, height: f32) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width,
            height,
            is_focused: true,
            control_input_active: false,
        }
    }
}

/// Vertex for quad rendering.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Vertex {
    pub position: [f32; 2],
    pub tex_coord: [f32; 2],
    pub color: [f32; 4],
    pub is_color: u32,
}

impl Vertex {
    const ATTRIBS: [wgpu::VertexAttribute; 4] = wgpu::vertex_attr_array![
        0 => Float32x2,
        1 => Float32x2,
        2 => Float32x4,
        3 => Uint32,
    ];

    pub fn desc() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Vertex>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &Self::ATTRIBS,
        }
    }
}

/// Uniform buffer for projection matrix and window parameters.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Uniforms {
    pub projection: [[f32; 4]; 4],
    /// Window size (width, height) and corner radius, padding.
    pub window_params: [f32; 4],
}

impl Uniforms {
    pub fn orthographic(width: f32, height: f32) -> Self {
        Self::orthographic_with_corner_radius(width, height, DEFAULT_WINDOW_CORNER_RADIUS)
    }

    fn orthographic_with_corner_radius(width: f32, height: f32, corner_radius: f32) -> Self {
        // Orthographic projection: (0,0) top-left, (width, height) bottom-right
        Self {
            projection: [
                [2.0 / width, 0.0, 0.0, 0.0],
                [0.0, -2.0 / height, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [-1.0, 1.0, 0.0, 1.0],
            ],
            window_params: [width, height, corner_radius, 0.0],
        }
    }
}

/// Cached GPU texture for a terminal image.
#[allow(dead_code)] // Infrastructure for Sixel/image rendering pipeline
pub(super) struct CachedImageTexture {
    pub(super) texture: wgpu::Texture,
    pub(super) bind_group: wgpu::BindGroup,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) revision: Option<u64>,
}

/// Image or animation identity scoped to its native application session.
pub type NativeResourceKey = (u64, ultty_protocol::RegionId);

/// GPU renderer for the terminal.
pub struct Renderer {
    /// wgpu device
    device: Arc<wgpu::Device>,
    /// wgpu queue
    queue: Arc<wgpu::Queue>,
    /// Surface configuration
    config: wgpu::SurfaceConfiguration,
    /// Render pipeline for backgrounds
    bg_pipeline: RenderPipeline,
    /// Render pipeline for images
    image_pipeline: Option<ImagePipeline>,
    /// Text renderer
    text_renderer: TextRenderer,
    /// Color scheme
    color_scheme: ColorScheme,
    /// Cell dimensions in pixels
    cell_width: f32,
    cell_height: f32,
    /// Uniform buffer
    uniform_buffer: wgpu::Buffer,
    /// Uniform bind group
    uniform_bind_group: wgpu::BindGroup,
    /// Current tab bar height (0 if not visible)
    tab_bar_height: f32,
    /// Current pane X offset for rendering
    pane_offset_x: f32,
    /// Current pane Y offset for rendering
    pane_offset_y: f32,
    /// Window opacity (0.0-1.0)
    opacity: f32,
    /// Window corner radius used by the shader clip mask.
    window_corner_radius: f32,
    /// Cached image textures (terminal sixel images)
    image_cache: image_cache::ImageCache<CachedImageTexture>,
    /// Cached image textures, scoped to their native application session.
    native_image_cache: std::collections::HashMap<NativeResourceKey, CachedImageTexture>,
    /// Animated progress bars' displayed values, easing toward their targets.
    animated_progress:
        std::collections::HashMap<NativeResourceKey, native_render::animation::EasedValue>,
    /// When the native scene last built next looks different because of an
    /// animated widget in it.
    native_animation_due: Option<std::time::Instant>,
    /// Cached native session GPU buffers.
    cached_native_buffers: NativeBufferCache,
    /// The glyph atlas epoch those buffers' UVs belong to.
    cached_native_atlas_epoch: u64,
    /// Where those buffers drew inline surfaces; when a surface moves
    /// (scrolling, new output) they are built again.
    cached_native_surfaces: Vec<(u64, native_render::SurfaceOrigin)>,
    /// Which pane rectangle those buffers drew each full scene in (ADR
    /// 0025); when a pane moves or resizes they are built again.
    cached_native_panes: Vec<(u64, native_render::PaneBounds)>,
    /// Previous frame vertex/index counts for smarter pre-allocation
    prev_bg_count: (usize, usize),
    prev_text_count: (usize, usize),
    /// Per-pane cached background, block-character, and powerline GPU buffers.
    bg_caches: Vec<bg_cache::GridBgCache>,
    /// Cached tab-bar geometry and shaped title label GPU buffers.
    tab_bar_cache: bg_cache::TabBarCache,
    /// Reusable GPU buffers for overlay quads.
    overlay_buffers: bg_cache::DynamicGpuBuffers,
    /// Reusable GPU buffers for batched pane borders.
    pane_border_buffers: bg_cache::DynamicGpuBuffers,
    /// Each full-scene session's scroll adjustments and clip rectangles,
    /// by session id, kept between frames while its scroll state and
    /// placement are unchanged.
    native_geometry: std::collections::HashMap<u64, native_render::SceneGeometry>,
    /// The GPU adapter in use, recorded so benchmarks and diagnostics can
    /// say whether a number came from a real GPU or a software rasterizer.
    adapter_info: wgpu::AdapterInfo,
}

/// Uploaded native vertices: vertex buffer, index buffer, index range, and
/// A slice of a cached native vertex/index buffer pair drawn within an optional scissor.
#[derive(Debug, PartialEq, Eq)]
struct NativeBufferSlice {
    buffer: usize,
    indices: std::ops::Range<u32>,
    scissor: Option<native_render::Scissor>,
}

/// A pre-uploaded native image quad drawn within an optional scissor.
struct NativeImageSlice {
    buffer: usize,
    indices: std::ops::Range<u32>,
    resource: NativeResourceKey,
    scissor: Option<native_render::Scissor>,
}

#[derive(Default)]
struct NativeBufferCache {
    buffers: Vec<(wgpu::Buffer, wgpu::Buffer)>,
    bg: Vec<NativeBufferSlice>,
    text: Vec<NativeBufferSlice>,
    images: Vec<NativeImageSlice>,
    order: Vec<NativeBufferDraw>,
}

enum NativeBufferDraw {
    Background(usize),
    Text(usize),
    Image(usize),
}

impl NativeBufferCache {
    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn clear(&mut self) {
        self.buffers.clear();
        self.bg.clear();
        self.text.clear();
        self.images.clear();
        self.order.clear();
    }

    fn push_buffers(&mut self, buffers: (wgpu::Buffer, wgpu::Buffer)) -> usize {
        let index = self.buffers.len();
        self.buffers.push(buffers);
        index
    }

    fn push_bg(&mut self, slice: NativeBufferSlice) {
        self.order.push(NativeBufferDraw::Background(self.bg.len()));
        self.bg.push(slice);
    }

    fn push_text(&mut self, slice: NativeBufferSlice) {
        self.order.push(NativeBufferDraw::Text(self.text.len()));
        self.text.push(slice);
    }

    fn push_image(&mut self, slice: NativeImageSlice) {
        self.order.push(NativeBufferDraw::Image(self.images.len()));
        self.images.push(slice);
    }
}

/// Deferred native image render request (collected during widget content rendering).
#[derive(Clone)]
pub(super) struct DeferredImageRender {
    resource: NativeResourceKey,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

/// Pipeline for rendering images.
pub(super) struct ImagePipeline {
    pub(super) pipeline: wgpu::RenderPipeline,
    pub(super) bind_group_layout: wgpu::BindGroupLayout,
    pub(super) sampler: wgpu::Sampler,
}

pub use crate::geometry::{grid_dimensions_for, MAX_GRID_DIMENSION};

/// The surface size for a `width` x `height` window, with each axis clamped
/// to the device's largest 2D texture. wgpu treats a larger surface as a
/// fatal error, so a window spanning several monitors (or an oversized
/// `resize` request) must never reach `Surface::configure` unclamped.
pub fn clamp_surface_size(width: u32, height: u32, max_texture_dimension: u32) -> (u32, u32) {
    let clamped = (
        width.min(max_texture_dimension),
        height.min(max_texture_dimension),
    );
    if clamped != (width, height) {
        tracing::warn!(
            "Window {width}x{height} exceeds the GPU texture limit {max_texture_dimension}; drawing {}x{}",
            clamped.0,
            clamped.1
        );
    }
    clamped
}

/// The present mode for a window surface that supports `supported`.
///
/// Where the window system paces frames with frame callbacks (Wayland; see
/// `app::pacing`), Ultty draws at most one frame per callback already, so
/// the swapchain need not throttle as well. FIFO would: the driver holds a
/// present behind the previous frame's FIFO barrier or callback, and on an
/// idle window that can keep a keystroke's echo off the screen for a whole
/// extra compositor frame (docs/perf/2026-11-09-wayland-echo-frame.md).
/// Mailbox never blocks and never tears, so it is used when available.
/// Elsewhere (X11) FIFO is the only pacing a present has, so it stays.
pub fn present_mode(
    supported: &[wgpu::PresentMode],
    paced_by_frame_callbacks: bool,
) -> wgpu::PresentMode {
    if paced_by_frame_callbacks && supported.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else {
        wgpu::PresentMode::AutoVsync
    }
}

/// The font size one step up or down from `current`: larger steps for
/// larger sizes.
pub fn stepped_font_size(current: f32, increase: bool) -> f32 {
    if increase {
        current + if current >= 20.0 { 2.0 } else { 1.0 }
    } else {
        current - if current > 20.0 { 2.0 } else { 1.0 }
    }
}

enum FontSource<'a> {
    Measured(Box<Fonts>),
    Config(&'a FontConfig),
}

/// The build's wgpu flags without `DEBUG`, which has debug builds name every
/// Vulkan object. The Vulkan loader looks the device up for each name without
/// a lock, and crashes when another thread creates or drops a device then, as
/// tests that each make a headless renderer do.
fn headless_instance_flags() -> wgpu::InstanceFlags {
    wgpu::InstanceFlags::from_build_config() - wgpu::InstanceFlags::DEBUG
}

/// Whether the cursor is drawn: visible, not in the hidden phase of its
/// blink, and on screen. Scrolled back, its row shows unrelated history.
fn cursor_shown(terminal: &Terminal, blink_visible: bool) -> bool {
    let cursor = terminal.buffer().grid().cursor();
    cursor.visible && (!cursor.blinking || blink_visible) && !terminal.buffer().is_scrolled()
}

impl Renderer {
    /// Create a new renderer with configuration. `paced_by_frame_callbacks`
    /// is whether the window system paces frames (see [`present_mode`]).
    pub async fn with_config(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        width: u32,
        height: u32,
        color_config: &ColorConfig,
        font_config: &FontConfig,
        paced_by_frame_callbacks: bool,
    ) -> anyhow::Result<Self> {
        Self::with_fonts(
            surface,
            adapter,
            width,
            height,
            color_config,
            Fonts::load(font_config),
            paced_by_frame_callbacks,
        )
        .await
    }

    /// Create a renderer drawing with `fonts`, measured beforehand (see
    /// [`Fonts`]); its cell size is theirs.
    pub async fn with_fonts(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        width: u32,
        height: u32,
        color_config: &ColorConfig,
        fonts: Fonts,
        paced_by_frame_callbacks: bool,
    ) -> anyhow::Result<Self> {
        let mut renderer = Self::new(
            surface,
            adapter,
            width,
            height,
            fonts,
            paced_by_frame_callbacks,
        )
        .await?;
        renderer.color_scheme = ColorScheme::from_config(color_config);
        Ok(renderer)
    }

    /// Create a renderer drawing with `fonts` on an existing shared GPU device
    /// and queue (ADR 0027).
    #[allow(clippy::too_many_arguments)]
    pub fn with_shared_device(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        width: u32,
        height: u32,
        color_config: &ColorConfig,
        fonts: Fonts,
        paced_by_frame_callbacks: bool,
    ) -> anyhow::Result<Self> {
        let font_grids = FontGridSet::new(
            Arc::clone(&device),
            Arc::clone(&queue),
            fonts.shared_font_system(),
        );
        let mut renderer = Self::from_device_with_font_grids(
            surface,
            adapter,
            device,
            queue,
            width,
            height,
            font_grids,
            FontSource::Measured(Box::new(fonts)),
            paced_by_frame_callbacks,
        )?;
        renderer.color_scheme = ColorScheme::from_config(color_config);
        Ok(renderer)
    }

    /// Create a renderer on an existing shared GPU device, queue, and
    /// ref-counted [`FontGridSet`] (ADR 0027 slice 2).
    ///
    /// When another window on the same device already uses `font_config`, this
    /// reuses its glyph atlas and shaping caches without re-measuring fonts or
    /// allocating a second atlas texture.
    #[allow(clippy::too_many_arguments)]
    pub fn with_shared_device_and_font_grids(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        font_grids: FontGridSet,
        width: u32,
        height: u32,
        color_config: &ColorConfig,
        font_config: &FontConfig,
        paced_by_frame_callbacks: bool,
    ) -> anyhow::Result<Self> {
        let mut renderer = Self::from_device_with_font_grids(
            surface,
            adapter,
            device,
            queue,
            width,
            height,
            font_grids,
            FontSource::Config(font_config),
            paced_by_frame_callbacks,
        )?;
        renderer.color_scheme = ColorScheme::from_config(color_config);
        Ok(renderer)
    }

    /// The shared wgpu device this renderer draws with.
    pub fn device(&self) -> &Arc<wgpu::Device> {
        &self.device
    }

    /// The shared wgpu queue this renderer submits to.
    pub fn queue(&self) -> &Arc<wgpu::Queue> {
        &self.queue
    }

    /// The per-device shared font grid pool backing this renderer.
    pub fn font_grids(&self) -> &FontGridSet {
        self.text_renderer.font_grids()
    }

    /// Glyph atlas and shared font-grid statistics for this renderer.
    pub fn cache_stats(&self) -> AtlasStats {
        self.text_renderer.cache_stats()
    }

    /// Create a new renderer drawing with `fonts`.
    pub async fn new(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        width: u32,
        height: u32,
        fonts: Fonts,
        paced_by_frame_callbacks: bool,
    ) -> anyhow::Result<Self> {
        let (device, queue) = Self::request_device(adapter).await?;
        Self::from_device(
            surface,
            adapter,
            device,
            queue,
            width,
            height,
            fonts,
            paced_by_frame_callbacks,
        )
    }

    /// The device and queue a renderer on `adapter` draws with, as
    /// [`Self::new`] requests them; pass them to [`Self::with_shared_device`]
    /// to configure the surface later.
    pub async fn request_device(
        adapter: &wgpu::Adapter,
    ) -> anyhow::Result<(Arc<wgpu::Device>, Arc<wgpu::Queue>)> {
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("ultty_device"),
                required_features: wgpu::Features::empty(),
                // Allow windows as large as the adapter can draw, not just
                // the 8192 px default.
                required_limits: wgpu::Limits {
                    max_texture_dimension_2d: adapter.limits().max_texture_dimension_2d,
                    ..wgpu::Limits::default()
                },
                ..Default::default()
            })
            .await?;
        tracing::debug!(target: "ultty::startup", "GPU device ready");
        Ok((Arc::new(device), Arc::new(queue)))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_device(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        width: u32,
        height: u32,
        fonts: Fonts,
        paced_by_frame_callbacks: bool,
    ) -> anyhow::Result<Self> {
        let font_grids = FontGridSet::new(
            Arc::clone(&device),
            Arc::clone(&queue),
            fonts.shared_font_system(),
        );
        Self::from_device_with_font_grids(
            surface,
            adapter,
            device,
            queue,
            width,
            height,
            font_grids,
            FontSource::Measured(Box::new(fonts)),
            paced_by_frame_callbacks,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_device_with_font_grids(
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        width: u32,
        height: u32,
        font_grids: FontGridSet,
        font_source: FontSource<'_>,
        paced_by_frame_callbacks: bool,
    ) -> anyhow::Result<Self> {
        let (width, height) =
            clamp_surface_size(width, height, device.limits().max_texture_dimension_2d);

        let surface_caps = surface.get_capabilities(adapter);
        if surface_caps.formats.is_empty() || surface_caps.alpha_modes.is_empty() {
            anyhow::bail!("surface is not compatible with GPU adapter");
        }
        let surface_format = surface_caps
            .formats
            .iter()
            .find(|f| f.is_srgb())
            .copied()
            .unwrap_or(surface_caps.formats[0]);

        // Prefer pre-multiplied alpha for transparency support
        let alpha_mode = if surface_caps
            .alpha_modes
            .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
        {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else {
            surface_caps.alpha_modes[0]
        };
        let present_mode = present_mode(&surface_caps.present_modes, paced_by_frame_callbacks);
        tracing::info!("Present mode: {present_mode:?}");

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width,
            height,
            present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);
        tracing::debug!(target: "ultty::startup", "surface configured");

        // Create uniform buffer
        let uniforms = Uniforms::orthographic(width as f32, height as f32);
        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("uniform_buffer"),
            contents: bytemuck::cast_slice(&[uniforms]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        // Create uniform bind group layout
        let uniform_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("uniform_bind_group_layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            });

        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("uniform_bind_group"),
            layout: &uniform_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        // Create render pipeline
        let bg_pipeline = RenderPipeline::new(&device, surface_format, &uniform_bind_group_layout)?;
        tracing::debug!(target: "ultty::startup", "background pipeline ready");

        // Create text renderer
        let text_renderer = match font_source {
            FontSource::Measured(fonts) => TextRenderer::with_fonts_and_grid_set(
                device.clone(),
                queue.clone(),
                surface_format,
                &uniform_bind_group_layout,
                font_grids,
                *fonts,
            )?,
            FontSource::Config(font_config) => TextRenderer::with_grid_set_and_config(
                device.clone(),
                queue.clone(),
                surface_format,
                &uniform_bind_group_layout,
                font_grids,
                font_config,
            )?,
        };

        // Get cell dimensions from text renderer
        tracing::debug!(target: "ultty::startup", "text renderer ready");
        let (cell_width, cell_height) = text_renderer.cell_dimensions();

        Ok(Self {
            device,
            queue,
            config,
            bg_pipeline,
            image_pipeline: None, // Created lazily when needed
            text_renderer,
            color_scheme: ColorScheme::default(),
            cell_width,
            cell_height,
            uniform_buffer,
            uniform_bind_group,
            tab_bar_height: 0.0,
            pane_offset_x: 0.0,
            pane_offset_y: 0.0,
            opacity: 1.0,
            window_corner_radius: DEFAULT_WINDOW_CORNER_RADIUS,
            image_cache: image_cache::ImageCache::new(),
            native_image_cache: std::collections::HashMap::new(),
            animated_progress: std::collections::HashMap::new(),
            native_animation_due: None,
            cached_native_buffers: NativeBufferCache::default(),
            cached_native_atlas_epoch: 0,
            cached_native_surfaces: Vec::new(),
            cached_native_panes: Vec::new(),
            prev_bg_count: (0, 0),
            prev_text_count: (0, 0),
            bg_caches: Vec::new(),
            tab_bar_cache: bg_cache::TabBarCache::default(),
            overlay_buffers: bg_cache::DynamicGpuBuffers::default(),
            pane_border_buffers: bg_cache::DynamicGpuBuffers::default(),
            native_geometry: std::collections::HashMap::new(),
            adapter_info: adapter.get_info(),
        })
    }

    /// Create a new headless renderer for benchmarking (no window/surface required).
    ///
    /// This creates a renderer that can render to textures without a window.
    /// Useful for benchmarking and testing.
    pub async fn new_headless(width: u32, height: u32) -> anyhow::Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            flags: headless_instance_flags(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        // Request adapter without a surface (headless)
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: None,
                force_fallback_adapter: false,
                ..Default::default()
            })
            .await
            .map_err(|e| {
                anyhow::anyhow!("Failed to find suitable GPU adapter for headless rendering: {e}")
            })?;

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("ultty_headless_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            })
            .await?;

        let device = Arc::new(device);
        let queue = Arc::new(queue);

        // Use a common sRGB format for headless rendering
        let surface_format = wgpu::TextureFormat::Rgba8UnormSrgb;

        // Create a dummy surface configuration (not actually used for surface rendering)
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };

        // Create uniform buffer
        let uniforms = Uniforms::orthographic(width as f32, height as f32);
        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("uniform_buffer"),
            contents: bytemuck::cast_slice(&[uniforms]),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        // Create uniform bind group layout
        let uniform_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("uniform_bind_group_layout"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                }],
            });

        let uniform_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("uniform_bind_group"),
            layout: &uniform_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        // Create render pipeline
        let bg_pipeline = RenderPipeline::new(&device, surface_format, &uniform_bind_group_layout)?;

        // Create text renderer with default font config
        let font_config = crate::config::FontConfig::default();
        let text_renderer = TextRenderer::with_config(
            device.clone(),
            queue.clone(),
            surface_format,
            &uniform_bind_group_layout,
            &font_config,
        )?;

        // Get cell dimensions from text renderer
        let (cell_width, cell_height) = text_renderer.cell_dimensions();

        Ok(Self {
            device,
            queue,
            config,
            bg_pipeline,
            image_pipeline: None,
            text_renderer,
            color_scheme: ColorScheme::default(),
            cell_width,
            cell_height,
            uniform_buffer,
            uniform_bind_group,
            tab_bar_height: 0.0,
            pane_offset_x: 0.0,
            pane_offset_y: 0.0,
            opacity: 1.0,
            window_corner_radius: DEFAULT_WINDOW_CORNER_RADIUS,
            image_cache: image_cache::ImageCache::new(),
            native_image_cache: std::collections::HashMap::new(),
            animated_progress: std::collections::HashMap::new(),
            native_animation_due: None,
            cached_native_buffers: NativeBufferCache::default(),
            cached_native_atlas_epoch: 0,
            cached_native_surfaces: Vec::new(),
            cached_native_panes: Vec::new(),
            prev_bg_count: (0, 0),
            prev_text_count: (0, 0),
            bg_caches: Vec::new(),
            tab_bar_cache: bg_cache::TabBarCache::default(),
            overlay_buffers: bg_cache::DynamicGpuBuffers::default(),
            pane_border_buffers: bg_cache::DynamicGpuBuffers::default(),
            native_geometry: std::collections::HashMap::new(),
            adapter_info: adapter.get_info(),
        })
    }

    /// The GPU adapter this renderer runs on.
    pub fn adapter_info(&self) -> &wgpu::AdapterInfo {
        &self.adapter_info
    }

    /// The text renderer native scenes lay their labels and rich text out
    /// with, for measuring that path on its own.
    pub fn text_renderer_mut(&mut self) -> &mut crate::renderer::TextRenderer {
        &mut self.text_renderer
    }

    /// An offscreen render target the size and format of this renderer's
    /// configuration, for [`Renderer::render_to_view`].
    pub fn create_offscreen_target(&self) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen_render_target"),
            size: wgpu::Extent3d {
                width: self.config.width,
                height: self.config.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_bg_slot(
        &mut self,
        slot: usize,
        label: &str,
        use_base_cleared_bg: bool,
        origin: (f32, f32),
        include_window_border: bool,
        round_coords: bool,
        terminal: &Terminal,
        show_cursor: bool,
    ) {
        if self.bg_caches.len() <= slot {
            self.bg_caches
                .resize_with(slot + 1, bg_cache::GridBgCache::default);
        }
        let scheme = self
            .color_scheme
            .for_terminal(terminal.palette(), terminal.modes().reverse_video);
        let cleared_bg = if use_base_cleared_bg {
            self.color_scheme.background
        } else {
            scheme.background
        };
        self.bg_caches[slot].prepare(
            &self.device,
            &self.queue,
            label,
            &scheme,
            self.color_scheme.background,
            cleared_bg,
            (self.config.width, self.config.height),
            (self.cell_width, self.cell_height),
            origin,
            include_window_border,
            round_coords,
            terminal,
            show_cursor,
        );
    }

    pub(super) fn prepare_tab_bar(&mut self, tab_bar: Option<&TabBarState>) {
        let Some(tab_bar) = tab_bar else {
            self.tab_bar_cache.clear_active();
            return;
        };
        let cell_size = (self.cell_width, self.cell_height);
        let atlas_epoch = self.text_renderer.atlas_epoch();
        let font_generation = self.text_renderer.font_generation();
        if self.tab_bar_cache.is_valid(
            tab_bar,
            &self.color_scheme,
            cell_size,
            atlas_epoch,
            font_generation,
        ) {
            return;
        }
        let (bg_vertices, bg_indices) = self.build_tab_bar_vertices(tab_bar);
        let (title_vertices, title_indices) = if tab_bar.visible {
            self.build_tab_title_vertices(tab_bar)
        } else {
            (Vec::new(), Vec::new())
        };
        let post_atlas_epoch = self.text_renderer.atlas_epoch();
        self.tab_bar_cache.store(
            &self.device,
            &self.queue,
            tab_bar,
            &self.color_scheme,
            cell_size,
            post_atlas_epoch,
            font_generation,
            &bg_vertices,
            &bg_indices,
            &title_vertices,
            &title_indices,
        );
    }

    fn prepare_overlay(&mut self, terminal: &Terminal, overlay: &OverlayState) {
        let (overlay_vertices, overlay_indices) = self.build_overlay_vertices(terminal, overlay);
        if overlay_vertices.is_empty() || overlay_indices.is_empty() {
            self.overlay_buffers.clear();
        } else {
            self.overlay_buffers.upload(
                &self.device,
                &self.queue,
                "overlay_buffers",
                &overlay_vertices,
                &overlay_indices,
            );
        }
    }

    /// Draw overlay geometry in a pass of its own. The buffers hold one
    /// upload per frame, so call this at most once in each.
    fn draw_overlay_vertices(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        view: &wgpu::TextureView,
        vertices: &[Vertex],
        indices: &[u32],
    ) {
        self.overlay_buffers.upload(
            &self.device,
            &self.queue,
            "overlay_buffers",
            vertices,
            indices,
        );
        if self.overlay_buffers.is_empty() {
            return;
        }
        let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("overlay_render_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        render_pass.set_pipeline(self.bg_pipeline.pipeline());
        render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
        self.overlay_buffers.draw(&mut render_pass);
    }

    /// Render one frame into `view` (headless) and wait for the GPU.
    ///
    /// Used by benchmarks; create the target once with
    /// [`Renderer::create_offscreen_target`] and reuse it, as a swapchain
    /// would, so texture allocation is not timed as part of the frame.
    pub fn render_to_view(
        &mut self,
        view: &wgpu::TextureView,
        terminal: &Terminal,
        overlay: &OverlayState,
    ) -> anyhow::Result<()> {
        self.tab_bar_height = overlay
            .tab_bar
            .map_or(crate::tabs::TERMINAL_TOP_PADDING, |tb| tb.content_top());
        self.text_renderer.begin_frame();
        self.bg_caches.truncate(1);

        let show_cursor = cursor_shown(terminal, overlay.cursor_blink_visible);
        self.prepare_bg_slot(
            0,
            "bg_buffers",
            false,
            (0.0, self.tab_bar_height),
            true,
            false,
            terminal,
            show_cursor,
        );
        let scheme = self
            .color_scheme
            .for_terminal(terminal.palette(), terminal.modes().reverse_video);
        let clear = self.clear_color(scheme.background);
        let text_draw = self.text_renderer.prepare_with_offset(
            terminal,
            &scheme,
            self.cell_width,
            self.cell_height,
            0.0,
            self.tab_bar_height,
            overlay.cursor_blink_visible,
        );
        self.prepare_overlay(terminal, overlay);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bench_render_encoder"),
            });

        {
            let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("bench_render_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            if !self.bg_caches[0].buffers().is_empty() {
                render_pass.set_pipeline(self.bg_pipeline.pipeline());
                render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                self.bg_caches[0].buffers().draw(&mut render_pass);
            }
            if let Some((slot, quads)) = text_draw {
                self.text_renderer.draw_prepared(
                    &mut render_pass,
                    slot,
                    quads,
                    &self.uniform_bind_group,
                );
            }
            if !self.overlay_buffers.is_empty() {
                render_pass.set_pipeline(self.bg_pipeline.pipeline());
                render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                self.overlay_buffers.draw(&mut render_pass);
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        self.device.poll(wgpu::PollType::wait_indefinitely())?;

        Ok(())
    }

    /// Get cell dimensions in pixels.
    pub fn cell_dimensions(&self) -> (f32, f32) {
        (self.cell_width, self.cell_height)
    }

    /// Get terminal dimensions in cells for the current surface size.
    ///
    /// Always within `1..=MAX_GRID_DIMENSION` on each axis, whatever the
    /// surface size or cell metrics.
    pub fn terminal_dimensions(&self) -> (u16, u16) {
        let available_height = self.config.height as f32 - self.tab_bar_height;
        grid_dimensions_for(
            self.config.width as f32,
            available_height,
            self.cell_width,
            self.cell_height,
        )
    }

    /// The surface size in physical pixels: the window size clamped to the
    /// GPU texture limit. Layout and drawing use this, never the raw window
    /// size.
    pub fn surface_size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    /// The pixel area below the bar that terminal panes share.
    pub fn terminal_area(&self) -> (f32, f32) {
        (
            self.config.width as f32,
            (self.config.height as f32 - self.tab_bar_height).max(0.0),
        )
    }

    /// Set the tab bar height for dimension calculations.
    pub fn set_tab_bar_height(&mut self, height: f32) {
        self.tab_bar_height = height;
    }

    /// Get the current tab bar height.
    pub fn tab_bar_height(&self) -> f32 {
        self.tab_bar_height
    }

    /// Resize the renderer.
    pub fn resize(&mut self, surface: &wgpu::Surface, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }

        let (width, height) =
            clamp_surface_size(width, height, self.device.limits().max_texture_dimension_2d);
        self.config.width = width;
        self.config.height = height;
        surface.configure(&self.device, &self.config);

        // Update projection matrix
        let uniforms = Uniforms::orthographic_with_corner_radius(
            width as f32,
            height as f32,
            self.window_corner_radius,
        );
        self.queue
            .write_buffer(&self.uniform_buffer, 0, bytemuck::cast_slice(&[uniforms]));
    }

    /// Set the shader corner radius used for top-level window clipping.
    pub fn set_window_corner_radius(&mut self, radius: f32) {
        let radius = radius.max(0.0);
        if (self.window_corner_radius - radius).abs() < f32::EPSILON {
            return;
        }

        self.window_corner_radius = radius;
        if self.config.width == 0 || self.config.height == 0 {
            return;
        }

        let uniforms = Uniforms::orthographic_with_corner_radius(
            self.config.width as f32,
            self.config.height as f32,
            self.window_corner_radius,
        );
        self.queue
            .write_buffer(&self.uniform_buffer, 0, bytemuck::cast_slice(&[uniforms]));
    }

    /// Whether any terminal image texture is currently cached.
    pub fn has_cached_terminal_images(&self) -> bool {
        !self.image_cache.is_empty()
    }

    /// Drop the cached image textures of terminals that are no longer open
    /// (closed tabs and panes). `live` holds [`Terminal::uid`]s.
    pub fn retain_terminal_images(&mut self, live: &std::collections::HashSet<u64>) {
        self.image_cache.retain_owners(live);
    }

    /// Whether any native image texture or animated progress entry is cached.
    pub fn has_cached_native_resources(&self) -> bool {
        !self.native_image_cache.is_empty() || !self.animated_progress.is_empty()
    }

    /// Retain only resources belonging to the given live session/region pairs.
    pub fn retain_native_images(
        &mut self,
        live_regions: &std::collections::HashSet<NativeResourceKey>,
    ) {
        self.native_image_cache
            .retain(|id, _| live_regions.contains(id));
        self.animated_progress
            .retain(|id, _| live_regions.contains(id));
    }

    /// Set the color scheme. Native scenes drawn in the old one are drawn
    /// again, though nothing in them changed.
    pub fn set_color_scheme(&mut self, scheme: ColorScheme) {
        if self.color_scheme != scheme {
            self.color_scheme = scheme;
            self.clear_cached_native_buffers();
        }
    }

    /// Set window opacity (0.0-1.0).
    pub fn set_opacity(&mut self, opacity: f32) {
        self.opacity = opacity.clamp(0.0, 1.0);
    }

    /// Enable or disable ligatures.
    pub fn set_ligatures(&mut self, enabled: bool) {
        self.text_renderer.set_ligatures(enabled);
    }

    /// Apply the font section of a reloaded config (families, size, line
    /// height, features, emoji font). Returns whether the cell size changed.
    pub fn apply_font_config(&mut self, config: &crate::config::FontConfig) -> bool {
        let changed = self.text_renderer.apply_font_config(config);
        let (cell_width, cell_height) = self.text_renderer.cell_dimensions();
        self.cell_width = cell_width;
        self.cell_height = cell_height;
        changed
    }

    /// Get the current font size.
    pub fn font_size(&self) -> f32 {
        self.text_renderer.font_size()
    }

    /// Set the font size and update cell dimensions.
    /// Returns the new font size (may be clamped).
    pub fn set_font_size(&mut self, size: f32) -> f32 {
        self.text_renderer.set_font_size(size);
        let (cell_width, cell_height) = self.text_renderer.cell_dimensions();
        self.cell_width = cell_width;
        self.cell_height = cell_height;
        self.text_renderer.font_size()
    }

    /// Change the font size by one step (see [`stepped_font_size`]).
    /// Returns the new font size (may be clamped).
    pub fn step_font_size(&mut self, increase: bool) -> f32 {
        self.set_font_size(stepped_font_size(self.font_size(), increase))
    }

    /// Draw the terminal into `view`, a view of a surface frame. The frame
    /// is not presented; see [`Renderer::present`].
    pub fn render(&mut self, view: &wgpu::TextureView, terminal: &Terminal) {
        self.render_with_overlay(view, terminal, &OverlayState::default())
    }

    /// Show a frame drawn by one of the `render*` methods.
    ///
    /// This can block until the compositor takes the frame (FIFO presents on
    /// Wayland wait for the previous frame's callback, which a compositor
    /// may withhold indefinitely), so call it with no terminal locked: the
    /// terminals' I/O threads parse output under that lock.
    pub fn present(&self, output: wgpu::SurfaceTexture) {
        self.queue.present(output);
    }

    /// Draw the terminal with overlay state (vim mode, URL highlights) into
    /// `view`, without presenting the frame.
    pub fn render_with_overlay(
        &mut self,
        view: &wgpu::TextureView,
        terminal: &Terminal,
        overlay: &OverlayState,
    ) {
        self.tab_bar_height = overlay
            .tab_bar
            .map_or(crate::tabs::TERMINAL_TOP_PADDING, |tb| tb.content_top());
        self.text_renderer.begin_frame();
        self.bg_caches.truncate(1);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("render_encoder"),
            });

        let show_cursor = cursor_shown(terminal, overlay.cursor_blink_visible);
        self.prepare_bg_slot(
            0,
            "bg_buffers",
            false,
            (0.0, self.tab_bar_height),
            true,
            false,
            terminal,
            show_cursor,
        );
        self.prepare_tab_bar(overlay.tab_bar);
        let scheme = self
            .color_scheme
            .for_terminal(terminal.palette(), terminal.modes().reverse_video);
        let text_draw = self.text_renderer.prepare_with_offset(
            terminal,
            &scheme,
            self.cell_width,
            self.cell_height,
            0.0,
            self.tab_bar_height,
            overlay.cursor_blink_visible,
        );
        self.prepare_overlay(terminal, overlay);

        let has_below_text = self.has_images_in(terminal, image::ImageLayer::BelowText);
        let has_above_text = self.has_images_in(terminal, image::ImageLayer::AboveText);
        let bg_load = self.images_under_backgrounds(
            &mut encoder,
            view,
            terminal,
            (0.0, self.tab_bar_height),
            self.clear_color(self.terminal_background(terminal)),
        );

        if !has_below_text && !has_above_text {
            let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("terminal_render_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: bg_load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            render_pass.set_pipeline(self.bg_pipeline.pipeline());
            render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            self.bg_caches[0].buffers().draw(&mut render_pass);
            self.draw_tab_bar(&mut render_pass);
            if let Some((slot, quads)) = text_draw {
                self.text_renderer.draw_prepared(
                    &mut render_pass,
                    slot,
                    quads,
                    &self.uniform_bind_group,
                );
            }
            if !self.overlay_buffers.is_empty() {
                render_pass.set_pipeline(self.bg_pipeline.pipeline());
                render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                self.overlay_buffers.draw(&mut render_pass);
            }
        } else {
            {
                let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("terminal_render_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: bg_load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });

                render_pass.set_pipeline(self.bg_pipeline.pipeline());
                render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                self.bg_caches[0].buffers().draw(&mut render_pass);
            }

            if has_below_text {
                self.render_images(
                    &mut encoder,
                    view,
                    terminal,
                    (0.0, self.tab_bar_height),
                    None,
                    image::ImageLayer::BelowText,
                );
            }

            {
                let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("terminal_foreground_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });

                self.draw_tab_bar(&mut render_pass);
                if let Some((slot, quads)) = text_draw {
                    self.text_renderer.draw_prepared(
                        &mut render_pass,
                        slot,
                        quads,
                        &self.uniform_bind_group,
                    );
                }
                if !has_above_text && !self.overlay_buffers.is_empty() {
                    render_pass.set_pipeline(self.bg_pipeline.pipeline());
                    render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                    self.overlay_buffers.draw(&mut render_pass);
                }
            }

            if has_above_text {
                self.render_images(
                    &mut encoder,
                    view,
                    terminal,
                    (0.0, self.tab_bar_height),
                    None,
                    image::ImageLayer::AboveText,
                );
                if !self.overlay_buffers.is_empty() {
                    let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("overlay_render_pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });
                    render_pass.set_pipeline(self.bg_pipeline.pipeline());
                    render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                    self.overlay_buffers.draw(&mut render_pass);
                }
            }
        }

        // Render vim mode indicator if in copy mode
        if let Some(copy_mode) = overlay.copy_mode {
            if copy_mode.is_active() {
                let (indicator_vertices, indicator_indices) =
                    self.build_vim_mode_indicator_vertices(copy_mode);
                if !indicator_vertices.is_empty() {
                    // Render background quads
                    let bg_vertices: Vec<_> = indicator_vertices
                        .iter()
                        .take(4) // First 4 vertices are the background quad
                        .cloned()
                        .collect();
                    let bg_indices: Vec<u32> = vec![0, 1, 2, 0, 2, 3];

                    let indicator_bg_vb =
                        self.device
                            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                label: Some("indicator_bg_vb"),
                                contents: bytemuck::cast_slice(&bg_vertices),
                                usage: wgpu::BufferUsages::VERTEX,
                            });
                    let indicator_bg_ib =
                        self.device
                            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                label: Some("indicator_bg_ib"),
                                contents: bytemuck::cast_slice(&bg_indices),
                                usage: wgpu::BufferUsages::INDEX,
                            });

                    let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("indicator_bg_pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Load,
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    });

                    rp.set_pipeline(self.bg_pipeline.pipeline());
                    rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                    rp.set_vertex_buffer(0, indicator_bg_vb.slice(..));
                    rp.set_index_buffer(indicator_bg_ib.slice(..), wgpu::IndexFormat::Uint32);
                    rp.draw_indexed(0..bg_indices.len() as u32, 0, 0..1);
                }

                // Render text vertices (skip the first 4 background vertices)
                if indicator_vertices.len() > 4 {
                    let text_vertices: Vec<_> = indicator_vertices.into_iter().skip(4).collect();
                    let text_indices: Vec<u32> = indicator_indices
                        .into_iter()
                        .filter(|i| *i >= 4)
                        .map(|i| i - 4)
                        .collect();

                    if !text_vertices.is_empty() {
                        let indicator_text_vb =
                            self.device
                                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                    label: Some("indicator_text_vb"),
                                    contents: bytemuck::cast_slice(&text_vertices),
                                    usage: wgpu::BufferUsages::VERTEX,
                                });
                        let indicator_text_ib =
                            self.device
                                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                    label: Some("indicator_text_ib"),
                                    contents: bytemuck::cast_slice(&text_indices),
                                    usage: wgpu::BufferUsages::INDEX,
                                });

                        let mut rp = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("indicator_text_pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Load,
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });

                        rp.set_pipeline(self.text_renderer.pipeline());
                        rp.set_bind_group(0, &self.uniform_bind_group, &[]);
                        rp.set_bind_group(1, self.text_renderer.atlas_bind_group(), &[]);
                        rp.set_vertex_buffer(0, indicator_text_vb.slice(..));
                        rp.set_index_buffer(indicator_text_ib.slice(..), wgpu::IndexFormat::Uint32);
                        rp.draw_indexed(0..text_indices.len() as u32, 0, 0..1);
                    }
                }
            }
        }

        if let Some(preedit) = overlay.ime_preedit {
            self.render_ime_preedit(&mut encoder, view, preedit);
        }

        self.render_modal_overlays(&mut encoder, view, overlay);

        self.queue.submit(std::iter::once(encoder.finish()));
    }

    /// The background of `terminal`'s cells: its own (OSC 11, reverse video)
    /// over the theme's.
    fn terminal_background(&self, terminal: &Terminal) -> Rgba {
        self.color_scheme
            .for_terminal(terminal.palette(), terminal.modes().reverse_video)
            .background
    }

    /// What a frame is cleared to: `background` at the window's opacity,
    /// with premultiplied alpha as the compositor expects it.
    fn clear_color(&self, background: Rgba) -> wgpu::Color {
        let linear = background.to_linear();
        let opacity = f64::from(self.opacity);
        wgpu::Color {
            r: f64::from(linear.r) * opacity,
            g: f64::from(linear.g) * opacity,
            b: f64::from(linear.b) * opacity,
            a: opacity,
        }
    }

    /// Draw the prepared tab bar, if there is one: its backgrounds, then its
    /// titles.
    fn draw_tab_bar<'a>(&'a self, render_pass: &mut wgpu::RenderPass<'a>) {
        if !self.tab_bar_cache.bg_buffers().is_empty() {
            render_pass.set_pipeline(self.bg_pipeline.pipeline());
            render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            self.tab_bar_cache.bg_buffers().draw(render_pass);
        }
        if !self.tab_bar_cache.title_buffers().is_empty() {
            render_pass.set_pipeline(self.text_renderer.pipeline());
            render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            render_pass.set_bind_group(1, self.text_renderer.atlas_bind_group(), &[]);
            self.tab_bar_cache.title_buffers().draw(render_pass);
        }
    }

    /// Draw the terminal and the visible native sessions into `view`,
    /// without presenting the frame.
    pub fn render_with_native_sessions<'a>(
        &mut self,
        view: &wgpu::TextureView,
        terminal: &Terminal,
        overlay: &OverlayState,
        sessions: impl Iterator<Item = &'a dyn crate::scene::view::NativeRenderSource>,
        native_search_matches: Option<&[crate::scene::SearchMatch]>,
        native_search_index: usize,
    ) {
        self.tab_bar_height = overlay
            .tab_bar
            .map_or(crate::tabs::TERMINAL_TOP_PADDING, |tb| tb.content_top());
        self.text_renderer.begin_frame();
        self.bg_caches.truncate(1);

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("render_encoder"),
            });

        let sessions: Vec<_> = sessions.collect();
        let full_scene = sessions.iter().any(|session| session.is_full_scene());

        let show_cursor = cursor_shown(terminal, overlay.cursor_blink_visible);
        self.prepare_bg_slot(
            0,
            "bg_buffers",
            false,
            (0.0, self.tab_bar_height),
            true,
            false,
            terminal,
            show_cursor,
        );
        self.prepare_tab_bar(overlay.tab_bar);
        let text_draw = if full_scene {
            None
        } else {
            let scheme = self
                .color_scheme
                .for_terminal(terminal.palette(), terminal.modes().reverse_video);
            self.text_renderer.prepare_with_offset(
                terminal,
                &scheme,
                self.cell_width,
                self.cell_height,
                0.0,
                self.tab_bar_height,
                overlay.cursor_blink_visible,
            )
        };

        let has_below_text =
            !full_scene && self.has_images_in(terminal, image::ImageLayer::BelowText);
        let bg_load = self.images_under_backgrounds(
            &mut encoder,
            view,
            terminal,
            (0.0, self.tab_bar_height),
            self.clear_color(self.terminal_background(terminal)),
        );

        if !has_below_text {
            let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("terminal_render_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: bg_load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });

            render_pass.set_pipeline(self.bg_pipeline.pipeline());
            render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
            self.bg_caches[0].buffers().draw(&mut render_pass);
            self.draw_tab_bar(&mut render_pass);
            if let Some((slot, quads)) = text_draw {
                self.text_renderer.draw_prepared(
                    &mut render_pass,
                    slot,
                    quads,
                    &self.uniform_bind_group,
                );
            }
        } else {
            {
                let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("terminal_render_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: bg_load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });

                render_pass.set_pipeline(self.bg_pipeline.pipeline());
                render_pass.set_bind_group(0, &self.uniform_bind_group, &[]);
                self.bg_caches[0].buffers().draw(&mut render_pass);
            }

            self.render_images(
                &mut encoder,
                view,
                terminal,
                (0.0, self.tab_bar_height),
                None,
                image::ImageLayer::BelowText,
            );

            if !self.tab_bar_cache.bg_buffers().is_empty() || text_draw.is_some() {
                let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("tab_and_text_render_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });

                self.draw_tab_bar(&mut render_pass);
                if let Some((slot, quads)) = text_draw {
                    self.text_renderer.draw_prepared(
                        &mut render_pass,
                        slot,
                        quads,
                        &self.uniform_bind_group,
                    );
                }
            }
        }

        if !full_scene {
            self.render_images(
                &mut encoder,
                view,
                terminal,
                (0.0, self.tab_bar_height),
                None,
                image::ImageLayer::AboveText,
            );
        }

        let any_dirty = sessions.iter().any(|s| s.is_render_dirty());
        let surfaces = if full_scene {
            Vec::new()
        } else {
            self.visible_surfaces(terminal, &sessions)
        };

        if self.native_cache_valid(any_dirty, &surfaces, &[]) {
            self.draw_cached_native_buffers(&mut encoder, view);
        } else {
            self.clear_cached_native_buffers();
            self.draw_native_scenes(
                &mut encoder,
                view,
                terminal,
                &sessions,
                &surfaces,
                native_search_matches.map(|matches| (matches, native_search_index)),
            );
            self.cached_native_surfaces = surfaces;
            self.cached_native_panes.clear();
        }

        let (vertices, indices) = if full_scene {
            let mut border = (Vec::new(), Vec::new());
            if overlay.bell_active {
                self.emit_bell_border(&mut border.0, &mut border.1);
            }
            if overlay.control_input_active {
                self.emit_control_input_border(&mut border.0, &mut border.1);
            }
            border
        } else {
            self.build_overlay_vertices(terminal, overlay)
        };
        self.draw_overlay_vertices(&mut encoder, view, &vertices, &indices);
        self.render_copy_mode_indicator(&mut encoder, view, overlay);

        if let Some(preedit) = overlay.ime_preedit {
            self.render_ime_preedit(&mut encoder, view, preedit);
        }
        self.render_modal_overlays(&mut encoder, view, overlay);

        self.queue.submit(std::iter::once(encoder.finish()));
    }

    /// Emit a rectangle (helper for tab bar).
    #[allow(clippy::too_many_arguments)]
    fn emit_rect(
        &self,
        vertices: &mut Vec<Vertex>,
        indices: &mut Vec<u32>,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        color: Rgba,
    ) {
        let base_idx = vertices.len() as u32;
        let color_arr = color.to_array();

        vertices.push(Vertex {
            position: [x, y],
            tex_coord: [0.0, 0.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x + width, y],
            tex_coord: [1.0, 0.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x + width, y + height],
            tex_coord: [1.0, 1.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x, y + height],
            tex_coord: [0.0, 1.0],
            color: color_arr,
            is_color: 0,
        });

        indices.push(base_idx);
        indices.push(base_idx + 1);
        indices.push(base_idx + 2);
        indices.push(base_idx);
        indices.push(base_idx + 2);
        indices.push(base_idx + 3);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_powerline_triangle(
        &self,
        vertices: &mut Vec<Vertex>,
        indices: &mut Vec<u32>,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        direction: PowerlineTriangle,
        color: Rgba,
    ) {
        append_powerline_triangle(vertices, indices, x, y, width, height, direction, color);
    }

    /// Emit a filled rounded rectangle.
    #[allow(clippy::too_many_arguments)]
    fn emit_rounded_rect(
        &self,
        vertices: &mut Vec<Vertex>,
        indices: &mut Vec<u32>,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        radius: f32,
        color: Rgba,
    ) {
        if width <= 0.0 || height <= 0.0 {
            return;
        }

        let radius = radius.clamp(0.0, width.min(height) / 2.0);
        if radius <= 0.0 {
            self.emit_rect(vertices, indices, x, y, width, height, color);
            return;
        }

        const ARC_SEGMENTS: usize = 6;

        let mut points = Vec::with_capacity(ARC_SEGMENTS * 4 + 1);
        let mut append_arc = |cx: f32, cy: f32, start: f32, end: f32, skip_first: bool| {
            for segment in 0..=ARC_SEGMENTS {
                if skip_first && segment == 0 {
                    continue;
                }

                let t = segment as f32 / ARC_SEGMENTS as f32;
                let angle = start + (end - start) * t;
                points.push([cx + angle.cos() * radius, cy + angle.sin() * radius]);
            }
        };

        let half_pi = std::f32::consts::FRAC_PI_2;
        let pi = std::f32::consts::PI;
        append_arc(x + width - radius, y + radius, -half_pi, 0.0, false);
        append_arc(x + width - radius, y + height - radius, 0.0, half_pi, true);
        append_arc(x + radius, y + height - radius, half_pi, pi, true);
        append_arc(x + radius, y + radius, pi, pi + half_pi, true);

        let base_idx = vertices.len() as u32;
        let color_arr = color.to_array();
        vertices.push(Vertex {
            position: [x + width / 2.0, y + height / 2.0],
            tex_coord: [0.5, 0.5],
            color: color_arr,
            is_color: 0,
        });

        for point in &points {
            vertices.push(Vertex {
                position: *point,
                tex_coord: [0.0, 0.0],
                color: color_arr,
                is_color: 0,
            });
        }

        for index in 0..points.len() {
            let current = base_idx + 1 + index as u32;
            let next = base_idx + 1 + ((index + 1) % points.len()) as u32;
            indices.push(base_idx);
            indices.push(current);
            indices.push(next);
        }
    }

    /// Build background vertex data from terminal state.
    fn build_background_vertices(
        &self,
        terminal: &Terminal,
        overlay: &OverlayState,
    ) -> (Vec<Vertex>, Vec<u32>) {
        let buffer = terminal.buffer();
        let dims = terminal.dimensions();
        let est_quads = dims.rows as usize * 4 + 10;
        let mut vertices = Vec::with_capacity(est_quads * 4);
        let mut indices = Vec::with_capacity(est_quads * 6);

        // Window border (1px, slightly lighter than bg)
        let bg = self.color_scheme.background;
        let scheme = self
            .color_scheme
            .for_terminal(terminal.palette(), terminal.modes().reverse_video);
        let w = self.config.width as f32;
        let h = self.config.height as f32;
        let border_color = Rgba::new(
            (bg.r + 0.12).min(1.0),
            (bg.g + 0.12).min(1.0),
            (bg.b + 0.12).min(1.0),
            1.0,
        );
        // Border: top and sides only (1px). Bottom uses separate rect to avoid corner gaps.
        self.emit_rect(&mut vertices, &mut indices, 0.0, 0.0, w, 1.0, border_color); // top
        self.emit_rect(&mut vertices, &mut indices, 0.0, 0.0, 1.0, h, border_color); // left
        self.emit_rect(
            &mut vertices,
            &mut indices,
            w - 1.0,
            0.0,
            1.0,
            h,
            border_color,
        ); // right
        self.emit_rect(
            &mut vertices,
            &mut indices,
            0.0,
            h - 1.0,
            w,
            1.0,
            border_color,
        );
        // Inner background
        self.emit_rect(
            &mut vertices,
            &mut indices,
            1.0,
            1.0,
            w - 2.0,
            h - 2.0,
            scheme.background,
        );

        let selection = terminal.selection();
        for row_idx in 0..dims.rows {
            let row = match buffer.visible_row(row_idx) {
                Some(r) => r,
                None => continue,
            };

            // Track runs of same background color
            let mut run_start = 0u16;
            let mut run_color: Option<Rgba> = None;
            let selection_bg = scheme.selection_background();

            for col_idx in 0..dims.cols {
                let cell = match row.cell(col_idx) {
                    Some(c) => c,
                    None => continue,
                };

                let is_selected = selection.is_some_and(|sel| sel.contains(col_idx, row_idx));
                let bg_color = if is_selected {
                    selection_bg
                } else if cell.has_flag(CellFlags::REVERSE) {
                    scheme.resolve(cell.fg(), true)
                } else {
                    scheme.resolve(cell.bg(), false)
                };

                // Check if we should extend the run or start a new one
                let should_flush = match run_color {
                    None => false,
                    Some(rc) => {
                        // Different color or at end
                        rc != bg_color
                    }
                };

                if should_flush {
                    if let Some(color) = run_color {
                        // Only emit non-default backgrounds
                        if color != scheme.background {
                            self.emit_quad(
                                &mut vertices,
                                &mut indices,
                                (0.0, self.tab_bar_height),
                                run_start,
                                col_idx,
                                row_idx,
                                color,
                            );
                        }
                    }
                    run_start = col_idx;
                }

                run_color = Some(bg_color);
            }

            // Flush final run
            if let Some(color) = run_color {
                if color != scheme.background {
                    self.emit_quad(
                        &mut vertices,
                        &mut indices,
                        (0.0, self.tab_bar_height),
                        run_start,
                        dims.cols,
                        row_idx,
                        color,
                    );
                }
            }
        }

        // Block characters (U+2580..U+259F) rendered as solid quads for pixel-perfect cell fill
        for row_idx in 0..dims.rows {
            let row = match buffer.visible_row(row_idx) {
                Some(r) => r,
                None => continue,
            };
            for col_idx in 0..dims.cols {
                let cell = match row.cell(col_idx) {
                    Some(c) => c,
                    None => continue,
                };
                let ch = cell.char();
                if let Some((rects, count)) = block_char_rects(ch) {
                    let fg = if cell.has_flag(CellFlags::REVERSE) {
                        scheme.resolve(cell.bg(), false)
                    } else {
                        scheme.resolve(cell.fg(), true)
                    };
                    let fg = if cell.has_flag(CellFlags::DIM) {
                        Rgba::new(fg.r * 0.65, fg.g * 0.65, fg.b * 0.65, fg.a)
                    } else {
                        fg
                    };
                    let c = fg.to_array();
                    let cx = col_idx as f32 * self.cell_width;
                    let cy = row_idx as f32 * self.cell_height + self.tab_bar_height;
                    for &(rx, ry, rw, rh) in &rects[..count] {
                        let x0 = cx + rx * self.cell_width;
                        let y0 = cy + ry * self.cell_height;
                        let w = rw * self.cell_width;
                        let h = rh * self.cell_height;
                        let base = vertices.len() as u32;
                        vertices.push(Vertex {
                            position: [x0, y0],
                            tex_coord: [0.0, 0.0],
                            color: c,
                            is_color: 0,
                        });
                        vertices.push(Vertex {
                            position: [x0 + w, y0],
                            tex_coord: [0.0, 0.0],
                            color: c,
                            is_color: 0,
                        });
                        vertices.push(Vertex {
                            position: [x0 + w, y0 + h],
                            tex_coord: [0.0, 0.0],
                            color: c,
                            is_color: 0,
                        });
                        vertices.push(Vertex {
                            position: [x0, y0 + h],
                            tex_coord: [0.0, 0.0],
                            color: c,
                            is_color: 0,
                        });
                        indices.push(base);
                        indices.push(base + 1);
                        indices.push(base + 2);
                        indices.push(base);
                        indices.push(base + 2);
                        indices.push(base + 3);
                    }
                }
            }
        }

        // Full Powerline separators rendered as solid triangles for edge-to-edge
        // statusline transitions. Font glyph side bearings otherwise leave
        // visible gaps around symbols such as U+E0B0 and U+E0B2.
        for row_idx in 0..dims.rows {
            let row = match buffer.visible_row(row_idx) {
                Some(r) => r,
                None => continue,
            };
            for col_idx in 0..dims.cols {
                let cell = match row.cell(col_idx) {
                    Some(c) => c,
                    None => continue,
                };
                let Some(direction) = powerline_triangle(cell.char()) else {
                    continue;
                };

                let fg = if cell.has_flag(CellFlags::REVERSE) {
                    scheme.resolve(cell.bg(), false)
                } else {
                    scheme.resolve(cell.fg(), true)
                };
                let fg = if cell.has_flag(CellFlags::DIM) {
                    Rgba::new(fg.r * 0.65, fg.g * 0.65, fg.b * 0.65, fg.a)
                } else {
                    fg
                };

                self.emit_powerline_triangle(
                    &mut vertices,
                    &mut indices,
                    col_idx as f32 * self.cell_width,
                    row_idx as f32 * self.cell_height + self.tab_bar_height,
                    self.cell_width,
                    self.cell_height,
                    direction,
                    fg,
                );
            }
        }

        // Draw cursor
        let cursor = terminal.buffer().grid().cursor();
        if cursor_shown(terminal, overlay.cursor_blink_visible) {
            let cursor_color = scheme.cursor;
            let col = cursor.position.col;
            let row = cursor.position.row;

            match cursor.shape {
                CursorShape::Block => {
                    self.emit_cursor_block(&mut vertices, &mut indices, col, row, cursor_color);
                }
                CursorShape::Underline => {
                    // Thin underline cursor (bottom 2 pixels of cell)
                    self.emit_cursor_underline(&mut vertices, &mut indices, col, row, cursor_color);
                }
                CursorShape::Bar => {
                    // Thin bar cursor (left 2 pixels of cell)
                    self.emit_cursor_bar(&mut vertices, &mut indices, col, row, cursor_color);
                }
            }
        }

        (vertices, indices)
    }

    /// Emit a quad for a cell range (offset by tab bar height).
    #[allow(clippy::too_many_arguments)]
    fn emit_quad(
        &self,
        vertices: &mut Vec<Vertex>,
        indices: &mut Vec<u32>,
        (origin_x, origin_y): (f32, f32),
        start_col: u16,
        end_col: u16,
        row: u16,
        color: Rgba,
    ) {
        let x0 = start_col as f32 * self.cell_width + origin_x;
        let x1 = end_col as f32 * self.cell_width + origin_x;
        let y0 = row as f32 * self.cell_height + origin_y;
        let y1 = y0 + self.cell_height;

        let base_idx = vertices.len() as u32;
        let color_arr = color.to_array();

        vertices.push(Vertex {
            position: [x0, y0],
            tex_coord: [0.0, 0.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x1, y0],
            tex_coord: [1.0, 0.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x1, y1],
            tex_coord: [1.0, 1.0],
            color: color_arr,
            is_color: 0,
        });
        vertices.push(Vertex {
            position: [x0, y1],
            tex_coord: [0.0, 1.0],
            color: color_arr,
            is_color: 0,
        });

        // Two triangles per quad
        indices.push(base_idx);
        indices.push(base_idx + 1);
        indices.push(base_idx + 2);
        indices.push(base_idx);
        indices.push(base_idx + 2);
        indices.push(base_idx + 3);
    }

    /// True when the last frame skipped at least one glyph because the atlas
    /// was full; the next frame will evict and draw it, so schedule one.
    pub fn frame_incomplete(&self) -> bool {
        self.text_renderer.frame_incomplete()
    }

    /// When an animated widget (spinner, moving progress bar) in the native
    /// scene last built needs its next frame, or `None` when nothing moves.
    pub fn native_animation_due(&self) -> Option<std::time::Instant> {
        self.native_animation_due
    }

    /// Have the next frame rebuild the native scene if an animated widget in
    /// it is due by `now`. Call before each frame: the due time is spent even
    /// if the frame no longer shows that widget.
    pub fn expire_native_animation(&mut self, now: std::time::Instant) {
        if self.native_animation_due.is_some_and(|due| due <= now) {
            self.clear_cached_native_buffers();
        }
    }
}

#[cfg(test)]
mod tests {
    use wgpu::PresentMode;

    #[test]
    fn a_reloaded_font_config_resizes_the_cell_and_clears_the_atlas() {
        use crate::config::FontConfig;
        let Ok(mut renderer) = pollster::block_on(super::Renderer::new_headless(400, 200)) else {
            eprintln!("no GPU adapter; skipped");
            return;
        };
        let config = FontConfig::default();
        let before = renderer.cell_dimensions();
        assert!(
            !renderer.apply_font_config(&config),
            "same config, same cell"
        );
        assert_eq!(renderer.cell_dimensions(), before);

        let bigger = FontConfig {
            size: config.size * 2.0,
            ..config.clone()
        };
        assert!(renderer.apply_font_config(&bigger));
        let after = renderer.cell_dimensions();
        assert!(
            after.0 > before.0 && after.1 > before.1,
            "{before:?} -> {after:?}"
        );
        assert_eq!(renderer.font_size(), bigger.size);

        let taller = FontConfig {
            line_height: 1.5,
            ..bigger
        };
        assert!(renderer.apply_font_config(&taller));
        assert_eq!(renderer.cell_dimensions().0, after.0);
        assert!(renderer.cell_dimensions().1 > after.1);
    }

    /// Startup sizes the grid from [`super::Fonts`] before the GPU is up;
    /// the renderer must then report the same cell, or the shell starts at
    /// one size and is resized to another on the first frame.
    #[test]
    fn cpu_cell_metrics_match_the_renderers() {
        use crate::config::FontConfig;
        let Ok(mut renderer) = pollster::block_on(super::Renderer::new_headless(400, 200)) else {
            eprintln!("no GPU adapter; skipped");
            return;
        };
        let default = FontConfig::default();
        let configs = [
            default.clone(),
            FontConfig {
                size: 23.0,
                line_height: 1.3,
                ..default.clone()
            },
            FontConfig {
                size: 9.5,
                family: "a family nobody has installed".into(),
                ..default
            },
        ];
        for config in configs {
            renderer.apply_font_config(&config);
            let fonts = super::Fonts::load(&config);
            assert_eq!(
                fonts.cell_dimensions(),
                renderer.cell_dimensions(),
                "{config:?}"
            );
            assert_eq!(fonts.font_size(), renderer.font_size(), "{config:?}");
        }
    }

    #[test]
    fn frames_paced_by_callbacks_present_in_mailbox() {
        let modes = [
            PresentMode::Fifo,
            PresentMode::Mailbox,
            PresentMode::Immediate,
        ];
        assert_eq!(super::present_mode(&modes, true), PresentMode::Mailbox);
    }

    #[test]
    fn frames_paced_by_callbacks_keep_vsync_without_mailbox() {
        // Immediate may tear (Mesa can ask for asynchronous page flips).
        let modes = [PresentMode::Fifo, PresentMode::Immediate];
        assert_eq!(super::present_mode(&modes, true), PresentMode::AutoVsync);
    }

    #[test]
    fn frames_without_callbacks_keep_vsync() {
        let modes = [PresentMode::Fifo, PresentMode::Mailbox];
        assert_eq!(super::present_mode(&modes, false), PresentMode::AutoVsync);
    }

    #[test]
    fn surface_size_is_clamped_to_the_texture_limit() {
        assert_eq!(super::clamp_surface_size(800, 600, 8192), (800, 600));
        assert_eq!(super::clamp_surface_size(8192, 8192, 8192), (8192, 8192));
        assert_eq!(super::clamp_surface_size(17000, 600, 8192), (8192, 600));
        assert_eq!(super::clamp_surface_size(600, 17000, 8192), (600, 8192));
        assert_eq!(
            super::clamp_surface_size(u32::MAX, u32::MAX, 16384),
            (16384, 16384)
        );
    }

    #[test]
    fn grid_dimensions_are_clamped_to_sane_range() {
        assert_eq!(
            super::grid_dimensions_for(800.0, 600.0, 8.0, 16.0),
            (100, 37)
        );
        assert_eq!(super::grid_dimensions_for(0.0, 0.0, 8.0, 16.0), (1, 1));
        assert_eq!(super::grid_dimensions_for(800.0, 600.0, 0.0, 0.0), (1, 1));
        assert_eq!(
            super::grid_dimensions_for(800.0, -50.0, 8.0, 16.0),
            (100, 1)
        );
        assert_eq!(
            super::grid_dimensions_for(1.0e9, 1.0e9, 0.001, 0.001),
            (super::MAX_GRID_DIMENSION, super::MAX_GRID_DIMENSION)
        );
        assert_eq!(
            super::grid_dimensions_for(f32::NAN, 600.0, 8.0, 16.0),
            (1, 37)
        );
    }

    use super::*;

    #[test]
    fn append_powerline_triangle_emits_cell_filling_points() {
        let mut vertices = Vec::new();
        let mut indices = Vec::new();

        append_powerline_triangle(
            &mut vertices,
            &mut indices,
            10.0,
            20.0,
            8.0,
            16.0,
            PowerlineTriangle::Right,
            Rgba::new(1.0, 0.0, 0.0, 1.0),
        );

        assert_eq!(indices, vec![0, 1, 2]);
        assert_eq!(vertices.len(), 3);
        assert_eq!(vertices[0].position, [10.0, 20.0]);
        assert_eq!(vertices[1].position, [10.0, 36.0]);
        assert_eq!(vertices[2].position, [18.0, 28.0]);
    }

    #[test]
    fn native_buffer_cache_accumulates_multiple_sessions() {
        let mut cache = NativeBufferCache::default();
        let s1_bg = NativeBufferSlice {
            buffer: 0,
            indices: 0..6,
            scissor: None,
        };
        let s1_text = NativeBufferSlice {
            buffer: 1,
            indices: 0..12,
            scissor: None,
        };
        let s2_bg = NativeBufferSlice {
            buffer: 2,
            indices: 0..6,
            scissor: Some((10, 0, 100, 50)),
        };
        let s2_text = NativeBufferSlice {
            buffer: 3,
            indices: 0..18,
            scissor: Some((10, 0, 100, 50)),
        };

        cache.push_bg(NativeBufferSlice {
            buffer: 0,
            indices: 0..6,
            scissor: None,
        });
        cache.push_text(NativeBufferSlice {
            buffer: 1,
            indices: 0..12,
            scissor: None,
        });
        cache.push_bg(NativeBufferSlice {
            buffer: 2,
            indices: 0..6,
            scissor: Some((10, 0, 100, 50)),
        });
        cache.push_text(NativeBufferSlice {
            buffer: 3,
            indices: 0..18,
            scissor: Some((10, 0, 100, 50)),
        });

        assert_eq!(cache.bg, vec![s1_bg, s2_bg]);
        assert_eq!(cache.text, vec![s1_text, s2_text]);
        assert!(matches!(
            cache.order.as_slice(),
            [
                NativeBufferDraw::Background(0),
                NativeBufferDraw::Text(0),
                NativeBufferDraw::Background(1),
                NativeBufferDraw::Text(1),
            ]
        ));
        assert!(!cache.is_empty());
    }

    #[test]
    fn native_buffer_cache_clear_drops_all_sessions() {
        let mut cache = NativeBufferCache::default();
        cache.push_bg(NativeBufferSlice {
            buffer: 0,
            indices: 0..6,
            scissor: None,
        });
        cache.push_text(NativeBufferSlice {
            buffer: 1,
            indices: 0..6,
            scissor: None,
        });

        cache.clear();

        assert!(cache.is_empty());
    }

    #[test]
    fn color_scheme_resolves_colors() {
        let scheme = ColorScheme::dark();

        // Default colors
        assert_eq!(scheme.resolve(Color::Default, true), scheme.foreground);
        assert_eq!(scheme.resolve(Color::Default, false), scheme.background);

        // Named colors
        let red = scheme.resolve(Color::RED, true);
        assert!(red.r > 0.5);
        assert!(red.g < 0.1);
        assert!(red.b < 0.1);

        // RGB
        let custom = scheme.resolve(Color::Rgb(100, 150, 200), true);
        assert!((custom.r - 100.0 / 255.0).abs() < 0.01);
        assert!((custom.g - 150.0 / 255.0).abs() < 0.01);
        assert!((custom.b - 200.0 / 255.0).abs() < 0.01);
    }

    #[test]
    fn indexed_colors() {
        let scheme = ColorScheme::dark();

        // Standard colors
        assert_eq!(scheme.indexed_color(0), scheme.named[0]);
        assert_eq!(scheme.indexed_color(15), scheme.named[15]);

        // 216-color cube
        let color = scheme.indexed_color(196); // Should be bright red
        assert!(color.r > 0.8);

        // Grayscale
        let gray = scheme.indexed_color(244);
        assert!((gray.r - gray.g).abs() < 0.01);
        assert!((gray.g - gray.b).abs() < 0.01);
    }

    #[test]
    fn rgba_conversions() {
        let color = Rgba::from_u8(128, 64, 255);
        assert!((color.r - 0.502).abs() < 0.01);
        assert!((color.g - 0.251).abs() < 0.01);
        assert!((color.b - 1.0).abs() < 0.01);

        let arr = color.to_array();
        assert_eq!(arr.len(), 4);
    }

    #[test]
    fn srgb_to_linear_conversion() {
        // Test the sRGB to linear conversion
        // Black stays black
        let black = Rgba::new(0.0, 0.0, 0.0, 1.0);
        let linear_black = black.to_linear();
        assert!((linear_black.r).abs() < 0.0001);
        assert!((linear_black.g).abs() < 0.0001);
        assert!((linear_black.b).abs() < 0.0001);

        // White stays white
        let white = Rgba::new(1.0, 1.0, 1.0, 1.0);
        let linear_white = white.to_linear();
        assert!((linear_white.r - 1.0).abs() < 0.0001);
        assert!((linear_white.g - 1.0).abs() < 0.0001);
        assert!((linear_white.b - 1.0).abs() < 0.0001);

        // Mid gray in sRGB (~0.5) should be darker in linear (~0.214)
        let mid_gray = Rgba::new(0.5, 0.5, 0.5, 1.0);
        let linear_mid = mid_gray.to_linear();
        assert!((linear_mid.r - 0.214).abs() < 0.01);

        // Gruvbox dark background #1D2021 (29, 32, 33) -> ~(0.114, 0.125, 0.129) sRGB
        // Should convert to much darker linear values
        let gruvbox_bg = Rgba::from_u8(0x1D, 0x20, 0x21);
        let linear_gruvbox = gruvbox_bg.to_linear();
        // Linear values should be much smaller (< 0.02)
        assert!(
            linear_gruvbox.r < 0.02,
            "Expected r < 0.02, got {}",
            linear_gruvbox.r
        );
        assert!(
            linear_gruvbox.g < 0.02,
            "Expected g < 0.02, got {}",
            linear_gruvbox.g
        );
        assert!(
            linear_gruvbox.b < 0.02,
            "Expected b < 0.02, got {}",
            linear_gruvbox.b
        );

        // Alpha should not be affected
        let with_alpha = Rgba::new(0.5, 0.5, 0.5, 0.75);
        let linear_alpha = with_alpha.to_linear();
        assert!((linear_alpha.a - 0.75).abs() < 0.0001);
    }

    #[test]
    fn orthographic_projection() {
        let uniforms = Uniforms::orthographic(800.0, 600.0);
        // Top-left should map to (-1, 1)
        // Bottom-right should map to (1, -1)
        assert!((uniforms.projection[0][0] - 2.0 / 800.0).abs() < 0.0001);
        assert!((uniforms.projection[1][1] - (-2.0 / 600.0)).abs() < 0.0001);
    }
}
