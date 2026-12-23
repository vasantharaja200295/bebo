//! GPU renderer. Draws rounded rectangles and text rows with wgpu and glyphon.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use glyphon::{
    Attrs, Buffer, Cache, Color, ContentType, CustomGlyph, Family, FontSystem, Metrics, RasterizedCustomGlyph, Resolution,
    Shaping, Style, SwashCache, TextArea, TextAtlas, TextBounds, TextRenderer, Viewport, Weight, Wrap, fontdb,
};
use winit::window::Window;

/// The font for the private codes (icons) that the terminal font does not have. It is inside bebo.
const SYMBOLS: &str = "Symbols Nerd Font Mono";

/// A code of the Private Use Areas. Unicode gives it no meaning, so each font can have a different picture for it.
fn is_private(c: char) -> bool {
    matches!(c as u32, 0xe000..=0xf8ff | 0xf0000..=0x10fffd)
}

/// The font and weight that draw the private code `c`: the font of the text, or the symbol font. None: no font has it.
/// The fallback search of cosmic-text is not correct for these codes: Segoe UI Symbol and Lucide have other pictures
/// at the same codes, and the search does not use its preferred fonts if the text weight is not 400.
fn icon_font<'a>(system: &mut FontSystem, family: &'a str, weight: Weight, c: char) -> Option<(&'a str, Weight)> {
    [(family, weight), (SYMBOLS, Weight::NORMAL)].into_iter().find(|(name, weight)| {
        let query = fontdb::Query { families: &[Family::Name(name)], weight: *weight, ..Default::default() };
        let font = system.db().query(&query).and_then(|id| system.get_font(id, *weight));
        font.is_some_and(|font| font.as_swash().charmap().map(c) != 0)
    })
}

#[derive(Clone, Copy)]
pub struct Quad {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub color: [u8; 4],
    /// Corner radius in pixels. 0 is a plain rectangle.
    pub radius: f32,
}

#[derive(Clone, Copy, Hash, PartialEq, Eq, Default)]
pub enum Font {
    /// Terminal font, fixed width.
    #[default]
    Mono,
    /// Terminal font for the prompt rows: one weight step heavier than `Mono`, so that the prompt and the output look different.
    MonoPrompt,
    /// Interface font.
    Ui,
    UiBold,
    /// Lucide icons.
    Icon,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Align {
    #[default]
    Left,
    Right,
    Center,
}

#[derive(Hash)]
pub struct Span {
    pub text: String,
    pub color: [u8; 3],
    pub bold: bool,
    pub italic: bool,
}

#[derive(Default)]
pub struct Row {
    /// Anchor point. `align` tells which side of the text is at `x`.
    pub x: f32,
    pub y: f32,
    /// Clip rectangle: left, top, right, bottom.
    pub clip: [f32; 4],
    pub spans: Vec<Span>,
    pub font: Font,
    /// Font size in pixels. 0 selects the terminal font size.
    pub size: f32,
    pub align: Align,
    /// The cell after this row is blank, so an icon of the symbol font can be wider than its cell.
    pub wide_icon: bool,
    /// Transparency. 0 is opaque and 255 is invisible.
    pub fade: u8,
    /// An image with its top left corner at (`x`, `y`): the image id and its size in pixels.
    /// Get the size from `Gpu::image_size`. A row with an image has no text.
    pub image: Option<(u16, u16)>,
}

#[derive(Default)]
pub struct Frame {
    /// Rectangles below the terminal text.
    pub quads: Vec<Quad>,
    pub rows: Vec<Row>,
    /// Rectangles above the terminal text (popups, bars).
    pub overlay: Vec<Quad>,
    /// Text above the overlay rectangles.
    pub top_rows: Vec<Row>,
    /// Popups: rectangles and text of each popup. Each popup is a layer above the layers before it,
    /// so that the text of one popup does not show through the next popup.
    pub popups: Vec<(Vec<Quad>, Vec<Row>)>,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Vertex {
    pos: [f32; 2],
    color: [f32; 4],
    /// Pixel position from the rectangle center.
    local: [f32; 2],
    half: [f32; 2],
    radius: f32,
}

const SHADER: &str = "
struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) local: vec2<f32>,
    @location(2) half: vec2<f32>,
    @location(3) radius: f32,
};
@vertex fn vs(
    @location(0) pos: vec2<f32>, @location(1) color: vec4<f32>, @location(2) local: vec2<f32>,
    @location(3) half: vec2<f32>, @location(4) radius: f32,
) -> Out {
    var out: Out;
    out.pos = vec4<f32>(pos, 0.0, 1.0);
    out.color = color;
    out.local = local;
    out.half = half;
    out.radius = radius;
    return out;
}
@fragment fn fs(in: Out) -> @location(0) vec4<f32> {
    if (in.radius <= 0.0) { return in.color; }
    // Signed distance to a rounded box. The edge is smooth for one pixel.
    let q = abs(in.local) - in.half + vec2<f32>(in.radius);
    let d = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - in.radius;
    return vec4<f32>(in.color.rgb, in.color.a * clamp(0.5 - d, 0.0, 1.0));
}
";

/// The GPU device. `init_device` makes it on a second thread while the window and the shell start.
pub struct Device {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
}

/// An error is possible when the driver is not ready, for example after sleep.
pub fn init_device(t0: std::time::Instant) -> Result<Device, String> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    // OpenGL is the default: on the test PC it starts in about 250 ms and uses about 90 MB.
    // DirectX 12 needs about 600 ms and 160 MB, because wgpu examines each adapter. Set BEBO_BACKEND=dx12 to use it.
    // macOS has only Metal.
    descriptor.backends = match std::env::var("BEBO_BACKEND").as_deref() {
        _ if cfg!(target_os = "macos") => wgpu::Backends::METAL,
        Ok("dx12") => wgpu::Backends::DX12,
        _ => wgpu::Backends::GL,
    };
    let instance = wgpu::Instance::new(descriptor);
    // The dedicated GPU is the default. Set BEBO_GPU=low to use the integrated GPU.
    let power_preference = match std::env::var("BEBO_GPU").as_deref() {
        Ok("low") => wgpu::PowerPreference::LowPower,
        _ => wgpu::PowerPreference::HighPerformance,
    };
    let adapter = pollster::block_on(
        instance.request_adapter(&wgpu::RequestAdapterOptions { power_preference, ..Default::default() }),
    )
    .map_err(|e| format!("no GPU adapter: {e}"))?;
    tick(t0, "adapter (thread)");
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).map_err(|e| format!("no GPU device: {e}"))?;
    tick(t0, "device (thread)");
    Ok(Device { instance, adapter, device, queue })
}

/// The OpenGL context of wgpu, for a check before each frame.
///
/// After sleep, the NVIDIA driver can refuse the context. wgpu then panics, and all tabs are lost.
/// So bebo asks the driver first, with the same device contexts as wgpu.
#[cfg(windows)]
struct GlContext {
    context: windows_sys::Win32::Graphics::OpenGL::HGLRC,
    /// The device context of the hidden window of wgpu. wgpu uses it for all commands except the present.
    hidden_dc: windows_sys::Win32::Graphics::Gdi::HDC,
    window: windows_sys::Win32::Foundation::HWND,
}

#[cfg(windows)]
impl GlContext {
    /// None: the backend is not OpenGL.
    fn new(device: &wgpu::Device, window: &Window) -> Option<Self> {
        use windows_sys::Win32::Graphics::OpenGL::{wglGetCurrentContext, wglGetCurrentDC};
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else { return None };
        // SAFETY: bebo only reads the handles, and does not destroy the device through them.
        let device = unsafe { device.as_hal::<wgpu::hal::api::Gles>() }?;
        // The lock makes the context current on this thread, so the two calls give the handles of wgpu.
        let _lock = device.context().lock();
        // SAFETY: the calls have no parameters and only read the state of this thread.
        let (context, hidden_dc) = unsafe { (wglGetCurrentContext(), wglGetCurrentDC()) };
        Some(Self { context, hidden_dc, window: handle.hwnd.get() as _ })
    }

    /// True if the driver accepts the context now.
    fn ready(&self) -> bool {
        use windows_sys::Win32::Graphics::Gdi::{GetDC, ReleaseDC};
        use windows_sys::Win32::Graphics::OpenGL::wglMakeCurrent;
        // SAFETY: the context and the hidden window live as long as the wgpu device. wgpu makes the context current only
        // during its own calls, and all of them are on this thread, so no context is current here.
        unsafe {
            let dc = GetDC(self.window);
            let ok = wglMakeCurrent(self.hidden_dc, self.context) != 0 && wglMakeCurrent(dc, self.context) != 0;
            wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
            ReleaseDC(self.window, dc);
            ok
        }
    }
}

pub struct Gpu {
    instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    vertices: wgpu::Buffer,
    vertex_capacity: u64,

    font_system: FontSystem,
    swash_cache: SwashCache,
    viewport: Viewport,
    atlas: TextAtlas,
    /// One text renderer for each layer: terminal text, interface text, and one for each popup.
    text: Vec<TextRenderer>,
    mono: String,
    /// All installed font families: (name, fixed width). Empty until `families` reads the system fonts.
    families: Vec<(String, bool)>,
    /// The file of the font list (see `set_font_cache`), and the fonts that were loaded from it.
    font_cache: Option<std::path::PathBuf>,
    cached: std::collections::HashSet<String>,
    ui: String,
    /// Weight of the terminal font, 100 to 900. Bold text is 300 heavier.
    weight: u16,
    /// The last frame did not show (the window was covered or hidden, or the driver was not ready). The App draws it again.
    pub missed: bool,
    #[cfg(windows)]
    gl: Option<GlContext>,
    /// The time of the first frame that the driver refused. None: the driver accepts frames.
    refused_at: Option<std::time::Instant>,
    /// The surface needs the size in `config` before the next frame.
    resized: bool,
    /// Images as RGBA pixels. The key is the image id and the size in pixels (the images are squares).
    images: HashMap<(u16, u16), Vec<u8>>,
    /// Shaped text for each row content. The key is the hash of the row.
    row_cache: HashMap<u64, (Buffer, f32, u64)>,
    frame_number: u64,

    pub font_px: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub adapter_name: String,

    // The window must drop after the surface.
    window: Arc<Window>,
}

impl Gpu {
    pub fn new(window: Arc<Window>, parts: Device, fonts: Fonts, font_px: f32, t0: std::time::Instant) -> Self {
        let Device { instance, adapter, device, queue } = parts;
        let size = window.inner_size();
        let surface = instance.create_surface(window.clone()).expect("create surface");
        tick(t0, "surface");
        let caps = surface.get_capabilities(&adapter);
        let format = caps.formats.iter().copied().find(|f| f.is_srgb()).unwrap_or(caps.formats[0]);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            // A frame with vsync waits about 8 ms in the present call, and the event loop waits with it. That delays the next key.
            // Windows composes each window, so a window does not tear without vsync. bebo limits the frame rate itself.
            // Set BEBO_VSYNC=1 to use vsync.
            present_mode: [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate]
                .into_iter()
                .find(|mode| caps.present_modes.contains(mode) && std::env::var_os("BEBO_VSYNC").is_none())
                .unwrap_or(wgpu::PresentMode::Fifo),
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
            color_space: wgpu::SurfaceColorSpace::Auto,
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: None,
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x2, 1 => Float32x4, 2 => Float32x2, 3 => Float32x2, 4 => Float32
                    ],
                })],
            },
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        tick(t0, "pipeline");
        let vertex_capacity = 256 * 1024;
        let vertices = Self::vertex_buffer(&device, vertex_capacity);

        let Fonts { system: font_system, from_list, families } = fonts;
        let has = |name: &str| font_system.db().faces().any(|f| f.families.iter().any(|(n, _)| n == name));
        let fallback = if cfg!(target_os = "macos") { "Menlo" } else { "Consolas" };
        let mono = ["JetBrains Mono NL", "Cascadia Mono", "SF Mono", "Menlo", "Consolas"].into_iter().find(|n| has(n)).unwrap_or(fallback).to_string();
        let ui = "Geist".to_string();
        tick(t0, "fonts");

        let cache = Cache::new(&device);
        let viewport = Viewport::new(&device, &cache);
        let mut atlas = TextAtlas::new(&device, &queue, &cache, format);
        let text = (0..3).map(|_| TextRenderer::new(&mut atlas, &device, Default::default(), None)).collect();
        tick(t0, "text renderer");

        let mut gpu = Self {
            #[cfg(windows)]
            gl: GlContext::new(&device, &window),
            refused_at: None,
            resized: false,
            adapter_name: adapter.get_info().name,
            instance,
            device,
            queue,
            surface,
            config,
            pipeline,
            vertices,
            vertex_capacity,
            font_system,
            swash_cache: SwashCache::new(),
            viewport,
            atlas,
            text,
            mono,
            families,
            font_cache: None,
            cached: from_list.into_iter().collect(),
            ui,
            weight: 400,
            missed: false,
            images: HashMap::new(),
            row_cache: HashMap::new(),
            frame_number: 0,
            font_px,
            cell_w: 1.0,
            cell_h: 1.0,
            window,
        };
        gpu.set_font_px(font_px);
        gpu
    }

    /// Removes a renderer with a lost context and gives its fonts, for a new renderer.
    /// The GPU objects stay in memory until bebo closes: wgpu uses the context when it removes them, and then panics.
    pub fn abandon(self) -> Fonts {
        let Self { instance, device, queue, surface, pipeline, vertices, viewport, atlas, text, .. } = self;
        std::mem::forget((instance, device, queue, surface, pipeline, vertices, viewport, atlas, text));
        Fonts { system: self.font_system, from_list: self.cached.into_iter().collect(), families: self.families }
    }

    /// Asks the driver if it accepts commands. bebo must not call wgpu if the answer is no.
    fn ready(&mut self) -> bool {
        #[cfg(windows)]
        let ready = self.gl.as_ref().is_none_or(|gl| gl.ready());
        #[cfg(not(windows))]
        let ready = true;
        if ready {
            self.refused_at = None;
        } else {
            self.refused_at.get_or_insert_with(std::time::Instant::now);
        }
        ready
    }

    /// The driver refused all frames for 3 seconds: the context does not come back.
    pub fn lost(&self) -> bool {
        self.refused_at.is_some_and(|t| t.elapsed().as_secs() >= 3)
    }

    /// Test aid: destroys the OpenGL context, as a permanent loss after sleep.
    pub fn lose_context(&self) {
        #[cfg(windows)]
        if let Some(gl) = &self.gl {
            // SAFETY: the context is not current. `ready` finds the loss before the next wgpu call.
            unsafe { windows_sys::Win32::Graphics::OpenGL::wglDeleteContext(gl.context) };
        }
    }

    fn vertex_buffer(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }

    /// Adds one size of an image from PNG data. An image id can have many sizes.
    pub fn add_image(&mut self, id: u16, data: &[u8]) {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
        let Ok(mut reader) = decoder.read_info() else { return };
        let mut pixels = vec![0; reader.output_buffer_size().unwrap_or(0)];
        let Ok(info) = reader.next_frame(&mut pixels) else { return };
        pixels.truncate(info.buffer_size());
        // Only square RGBA images are accepted.
        if info.width == info.height && pixels.len() == (info.width * info.height * 4) as usize {
            self.images.insert((id, info.width as u16), pixels);
        }
    }

    /// The size of image `id` that is nearest to `want` pixels. bebo does not scale images.
    pub fn image_size(&self, id: u16, want: f32) -> u16 {
        let sizes = self.images.keys().filter(|key| key.0 == id).map(|key| key.1);
        sizes.min_by_key(|size| (*size as f32 - want).abs() as u32).unwrap_or(0)
    }

    pub fn mono(&self) -> &str {
        &self.mono
    }

    /// All installed font families: (name, fixed width). Fixed-width fonts are first.
    /// The first call reads the system font folders. That is too slow for the start of bebo.
    pub fn families(&mut self) -> &[(String, bool)] {
        if self.families.is_empty() {
            let db = self.font_system.db_mut();
            // macOS loads the system fonts at the start.
            if !cfg!(target_os = "macos") {
                db.load_system_fonts();
            }
            let mut list: Vec<(String, bool)> =
                db.faces().filter_map(|f| f.families.first().map(|(n, _)| (n.clone(), f.monospaced))).collect();
            list.retain(|(n, _)| n != "lucide" && n != SYMBOLS);
            list.sort_by_key(|(n, fixed)| (!fixed, n.to_lowercase()));
            list.dedup_by(|a, b| a.0 == b.0);
            self.families = list;
            self.write_font_cache();
        }
        &self.families
    }

    /// The file of the font list: each line is "family<TAB>file". bebo writes it after a full scan of the system fonts,
    /// so that the next start loads only the files of the fonts in use.
    pub fn set_font_cache(&mut self, path: Option<std::path::PathBuf>) {
        self.font_cache = path;
    }

    fn write_font_cache(&self) {
        let Some(path) = &self.font_cache else { return };
        let mut lines: Vec<String> = Vec::new();
        for face in self.font_system.db().faces() {
            let file = match &face.source {
                fontdb::Source::File(p) => p,
                fontdb::Source::SharedFile(p, _) => p,
                fontdb::Source::Binary(_) => continue,
            };
            for (name, _) in &face.families {
                lines.push(format!("{name}\t{}", file.display()));
            }
        }
        lines.sort();
        lines.dedup();
        let _ = std::fs::write(path, lines.join("\n"));
    }

    /// Loads all files (all weights and styles) of font `name` from the font list.
    /// Returns false if the list does not have the font; the caller then reads all system fonts.
    fn load_family(&mut self, name: &str) -> bool {
        if !self.families.is_empty() || self.cached.contains(name) {
            return true;
        }
        let Some(text) = self.font_cache.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) else { return false };
        let files: Vec<&str> = text.lines().filter_map(|l| l.split_once('\t')).filter(|(n, _)| *n == name).map(|(_, f)| f).collect();
        if files.is_empty() {
            return false;
        }
        let db = self.font_system.db_mut();
        // A file that is gone (an uninstalled font) gives an error. `installed` then finds no font and reads all system fonts.
        let ok = files.iter().filter(|f| db.load_font_file(f).is_ok()).count() == files.len();
        if ok {
            self.cached.insert(name.to_string());
        }
        ok
    }

    pub fn ui(&self) -> &str {
        &self.ui
    }

    /// True if font `name` is installed. A name that is not loaded comes from the font list.
    /// Only a name that the list does not have reads the system font folders.
    fn installed(&mut self, name: &str) -> bool {
        let has = |db: &fontdb::Database| db.faces().any(|f| f.families.iter().any(|(n, _)| n == name));
        if !has(self.font_system.db()) && !(self.load_family(name) && has(self.font_system.db())) {
            self.families();
        }
        has(self.font_system.db())
    }

    /// Selects the terminal font. A name that is not installed changes nothing.
    pub fn set_mono(&mut self, name: &str) {
        if !name.is_empty() && name != self.mono && self.installed(name) {
            self.mono = name.to_string();
            self.set_font_px(self.font_px);
        }
    }

    /// Selects the interface font. An empty name selects Geist, the font inside bebo.
    pub fn set_ui(&mut self, name: &str) {
        let name = if name.is_empty() { "Geist" } else { name };
        if name != self.ui && self.installed(name) {
            self.ui = name.to_string();
            self.row_cache.clear();
        }
    }

    /// Sets the weight of the terminal font. The other weights of the font come from the font list,
    /// or from the system font folders if the list does not have the font. A font without that weight uses its nearest weight.
    pub fn set_weight(&mut self, weight: u16) {
        let weight = weight.clamp(100, 900) / 100 * 100;
        if weight != self.weight {
            let mono = self.mono.clone();
            if weight != 400 && !self.load_family(&mono) {
                self.families();
            }
            self.weight = weight;
            self.set_font_px(self.font_px);
        }
    }

    pub fn set_font_px(&mut self, font_px: f32) {
        self.font_px = font_px.clamp(6.0, 96.0);
        self.cell_h = (self.font_px * 1.25).ceil();
        let mut probe = Buffer::new(&mut self.font_system, Metrics::new(self.font_px, self.cell_h));
        let attrs = Attrs::new().family(Family::Name(&self.mono)).weight(Weight(self.weight));
        probe.set_text("M", &attrs, Shaping::Advanced, None);
        probe.shape_until_scroll(&mut self.font_system, false);
        let advance = probe.layout_runs().next().and_then(|run| run.glyphs.first().map(|g| g.w));
        // The cell width is the exact advance of the font. A rounded width moves the cursor away from the text.
        // ponytail: a font that is not fixed-width, and wide characters from a fallback font, do not stay on the cell grid.
        // Fix: draw each cell as its own text area.
        self.cell_w = advance.unwrap_or(self.font_px * 0.6).max(1.0);
        self.row_cache.clear();
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        // Windows can report a wrong, very large size during a resize. A size above the limit stops wgpu.
        let max = self.device.limits().max_texture_dimension_2d;
        self.config.width = width.clamp(1, max);
        self.config.height = height.clamp(1, max);
        self.resized = true;
    }

    pub fn size(&self) -> (f32, f32) {
        (self.config.width as f32, self.config.height as f32)
    }

    /// Shapes the row if it is not in the cache. Returns the cache key and the text width.
    fn shape(&mut self, row: &Row) -> (u64, f32) {
        let start = std::time::Instant::now();
        let size = if row.size > 0.0 { row.size } else { self.font_px };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        row.spans.hash(&mut hasher);
        row.font.hash(&mut hasher);
        size.to_bits().hash(&mut hasher);
        row.fade.hash(&mut hasher);
        row.wide_icon.hash(&mut hasher);
        let key = hasher.finish();
        let frame_number = self.frame_number;
        let mut missed = false;
        let entry = self.row_cache.entry(key).or_insert_with(|| {
            missed = true;
            let mono = matches!(row.font, Font::Mono | Font::MonoPrompt);
            let family = match row.font {
                Font::Mono | Font::MonoPrompt => self.mono.as_str(),
                Font::Ui | Font::UiBold => self.ui.as_str(),
                Font::Icon => "lucide",
            };
            let mut base = Attrs::new().family(Family::Name(family));
            let regular = match row.font {
                Font::Mono => Weight(self.weight),
                // The prompt is 50 heavier, rounded up to the next step of 100: a font file has only these steps,
                // and the font search picks the lower weight for 450. So 400 gives 500 (Medium).
                Font::MonoPrompt => Weight((self.weight + 50).div_ceil(100) * 100),
                _ => Weight::NORMAL,
            };
            base = base.weight(if row.font == Font::UiBold { Weight::SEMIBOLD } else { regular });
            let bold = Weight((regular.0 + 300).min(950));
            let line_height = if mono && row.size == 0.0 { self.cell_h } else { (size * 1.4).ceil() };
            let mut buffer = Buffer::new(&mut self.font_system, Metrics::new(size, line_height));
            buffer.set_wrap(Wrap::None);
            buffer.set_size(None, Some(line_height));
            // An icon of the symbol font is one em wide. In the terminal, its size makes it as wide as a cell, or 1.5 cells
            // if the next cell is blank (the width of the icons in a patched Nerd Font).
            let cells = if row.wide_icon { 1.5 } else { 1.0 };
            let icon_size = if mono { size * self.cell_w / self.font_px * cells } else { size };
            let private = |c: char| row.font != Font::Icon && is_private(c);
            let mut spans = Vec::new();
            for s in &row.spans {
                let mut attrs = base.clone().color(Color::rgba(s.color[0], s.color[1], s.color[2], 255 - row.fade));
                if s.bold {
                    attrs = attrs.weight(bold);
                }
                if s.italic {
                    attrs = attrs.style(Style::Italic);
                }
                // Each piece is usual text, with a private code at its end.
                for piece in s.text.split_inclusive(private) {
                    let icon = piece.chars().next_back().filter(|c| private(*c));
                    let (text, code) = piece.split_at(piece.len() - icon.map_or(0, char::len_utf8));
                    if !text.is_empty() {
                        spans.push((text, attrs.clone()));
                    }
                    let Some(c) = icon else { continue };
                    spans.push(match icon_font(&mut self.font_system, family, attrs.weight, c) {
                        Some((SYMBOLS, weight)) => {
                            let attrs = attrs.clone().family(Family::Name(SYMBOLS)).weight(weight).style(Style::Normal);
                            (code, attrs.metrics(Metrics::new(icon_size, line_height)))
                        },
                        Some(_) => (code, attrs.clone()),
                        // The replacement character, not a wrong picture from another font.
                        None => ("\u{fffd}", attrs.clone()),
                    });
                }
            }
            buffer.set_rich_text(spans, &base, Shaping::Advanced, None);
            buffer.shape_until_scroll(&mut self.font_system, false);
            let width = buffer.layout_runs().next().map_or(0.0, |run| run.line_w);
            (buffer, width, 0)
        });
        entry.2 = frame_number;
        let width = entry.1;
        if missed {
            prof::add("shape: new row", start);
        }
        (key, width)
    }

    /// Width in pixels of `text` in the interface font.
    pub fn text_width(&mut self, text: &str, font: Font, size: f32) -> f32 {
        let span = Span { text: text.to_string(), color: [0; 3], bold: false, italic: false };
        self.shape(&Row { spans: vec![span], font, size, ..Default::default() }).1
    }

    pub fn render(&mut self, frame: &Frame, background: [u8; 3]) {
        // ponytail: a refusal in the middle of a frame still panics in wgpu. The check makes that time some milliseconds long.
        let check = std::time::Instant::now();
        let ready = self.ready();
        prof::add("render: driver check", check);
        if !ready {
            self.missed = true;
            return;
        }
        if std::mem::take(&mut self.resized) {
            self.surface.configure(&self.device, &self.config);
        }
        let t0 = std::time::Instant::now();
        self.frame_number += 1;
        let (width, height) = self.size();
        self.viewport.update(&self.queue, Resolution { width: self.config.width, height: self.config.height });

        let layers: Vec<&Vec<Row>> = [&frame.rows, &frame.top_rows].into_iter().chain(frame.popups.iter().map(|p| &p.1)).collect();
        while self.text.len() < layers.len() {
            self.text.push(TextRenderer::new(&mut self.atlas, &self.device, Default::default(), None));
        }
        for (layer, rows) in layers.iter().enumerate() {
            let shaped: Vec<(u64, f32)> = rows.iter().map(|row| self.shape(row)).collect();
            // An image is a custom glyph of its row.
            let glyphs: Vec<Option<CustomGlyph>> = rows
                .iter()
                .map(|row| {
                    row.image.map(|(id, size)| CustomGlyph {
                        id,
                        left: 0.0,
                        top: 0.0,
                        width: size as f32,
                        height: size as f32,
                        color: None,
                        snap_to_physical_pixel: true,
                        metadata: 0,
                    })
                })
                .collect();
            let images = &self.images;
            let areas = rows.iter().zip(&shaped).zip(&glyphs).map(|((row, (key, w)), glyph)| TextArea {
                buffer: &self.row_cache[key].0,
                left: match row.align {
                    Align::Left => row.x,
                    Align::Right => row.x - w,
                    Align::Center => row.x - w / 2.0,
                },
                top: row.y,
                scale: 1.0,
                bounds: TextBounds {
                    left: row.clip[0] as i32,
                    top: row.clip[1] as i32,
                    right: row.clip[2] as i32,
                    bottom: row.clip[3] as i32,
                },
                default_color: Color::rgb(255, 255, 255),
                custom_glyphs: glyph.as_slice(),
            });
            self.text[layer]
                .prepare_with_custom(
                    &self.device,
                    &self.queue,
                    &mut self.font_system,
                    &mut self.atlas,
                    &self.viewport,
                    areas,
                    &mut self.swash_cache,
                    |request| {
                        let data = images.get(&(request.id, request.width))?.clone();
                        Some(RasterizedCustomGlyph { data, content_type: ContentType::Color })
                    },
                )
                .expect("prepare text");
        }

        // Rectangles: two triangles for each.
        let groups: Vec<&Vec<Quad>> = [&frame.quads, &frame.overlay].into_iter().chain(frame.popups.iter().map(|p| &p.0)).collect();
        let mut vertices: Vec<Vertex> = Vec::with_capacity(groups.iter().map(|g| g.len()).sum::<usize>() * 6);
        for q in groups.iter().flat_map(|g| g.iter()) {
            let color = [linear(q.color[0]), linear(q.color[1]), linear(q.color[2]), q.color[3] as f32 / 255.0];
            let (x0, y0) = (q.x / width * 2.0 - 1.0, 1.0 - q.y / height * 2.0);
            let (x1, y1) = ((q.x + q.w) / width * 2.0 - 1.0, 1.0 - (q.y + q.h) / height * 2.0);
            let half = [q.w / 2.0, q.h / 2.0];
            let radius = q.radius.min(half[0]).min(half[1]);
            let corners = [(x0, y0, -1.0, -1.0), (x1, y0, 1.0, -1.0), (x0, y1, -1.0, 1.0), (x1, y1, 1.0, 1.0)];
            for i in [0, 1, 2, 2, 1, 3] {
                let (x, y, sx, sy) = corners[i];
                vertices.push(Vertex { pos: [x, y], color, local: [sx * half[0], sy * half[1]], half, radius });
            }
        }
        let bytes: &[u8] = bytemuck::cast_slice(&vertices);
        if bytes.len() as u64 > self.vertex_capacity {
            self.vertex_capacity = (bytes.len() as u64).next_power_of_two();
            self.vertices = Self::vertex_buffer(&self.device, self.vertex_capacity);
        }
        self.queue.write_buffer(&self.vertices, 0, bytes);
        // The vertex range of each layer.
        let mut start = 0;
        let ranges: Vec<std::ops::Range<u32>> = groups
            .iter()
            .map(|g| {
                let range = start..start + g.len() as u32 * 6;
                start = range.end;
                range
            })
            .collect();

        prof::add("render: text+vertices", t0);
        let t1 = std::time::Instant::now();
        let surface_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(texture) => {
                self.missed = false;
                texture
            },
            // The App draws this frame again later (see `missed`).
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                self.missed = true;
                return;
            },
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Suboptimal(_) => {
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return;
            },
            wgpu::CurrentSurfaceTexture::Lost => {
                self.surface = self.instance.create_surface(self.window.clone()).expect("create surface");
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return;
            },
            wgpu::CurrentSurfaceTexture::Validation => panic!("surface validation error"),
        };
        let view = surface_texture.texture.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let clear = wgpu::Color {
                r: linear(background[0]) as f64,
                g: linear(background[1]) as f64,
                b: linear(background[2]) as f64,
                a: 1.0,
            };
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(clear), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            // Order: rectangles, terminal text, overlay rectangles, overlay text, then the rectangles and the text of each popup.
            for (layer, range) in ranges.into_iter().enumerate() {
                if !range.is_empty() {
                    pass.set_pipeline(&self.pipeline);
                    pass.set_vertex_buffer(0, self.vertices.slice(..));
                    pass.draw(range, 0..1);
                }
                self.text[layer].render(&self.atlas, &self.viewport, &mut pass).expect("render text");
            }
        }
        prof::add("render: wait for frame", t1);
        let t2 = std::time::Instant::now();
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(surface_texture);
        prof::add("render: submit+present", t2);

        // Keep only the rows that this frame used.
        let frame_number = self.frame_number;
        // Shaped rows stay for a later frame, for example after a scroll back. Above 400 rows (about 10 screens,
        // about 4 MB), only the rows of this frame stay.
        // ponytail: one cleanup removes all old rows. Use an LRU order if the cleanup frame is slow.
        if self.row_cache.len() > 400 {
            self.row_cache.retain(|_, entry| entry.2 + 1 >= frame_number);
        }
        self.atlas.trim();
    }
}

/// Built-in profiler. With BEBO_PROFILE set to a file path, bebo adds the time of each named step
/// and writes a table to the file every second: count, total, mean, and maximum in microseconds.
pub mod prof {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;

    static ON: AtomicBool = AtomicBool::new(false);
    static DATA: Mutex<BTreeMap<&'static str, (u64, u64, u64)>> = Mutex::new(BTreeMap::new());

    pub fn init() {
        ON.store(std::env::var_os("BEBO_PROFILE").is_some(), Ordering::Relaxed);
    }

    /// Adds the time from `start` to now to the step `name`.
    pub fn add(name: &'static str, start: Instant) {
        if ON.load(Ordering::Relaxed) {
            count(name, start.elapsed().as_micros() as u64);
        }
    }

    /// Adds `value` to the step `name`, for a value that is not a time.
    pub fn count(name: &'static str, value: u64) {
        if ON.load(Ordering::Relaxed) {
            let mut data = DATA.lock().unwrap();
            let entry = data.entry(name).or_default();
            entry.0 += 1;
            entry.1 += value;
            entry.2 = entry.2.max(value);
        }
    }

    /// Counts the heap memory of bebo: the bytes in use now and the maximum. The GPU driver uses its own memory, so it is not in this count.
    pub struct Counter;
    static HEAP: AtomicUsize = AtomicUsize::new(0);
    static HEAP_MAX: AtomicUsize = AtomicUsize::new(0);

    unsafe impl GlobalAlloc for Counter {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let now = HEAP.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            HEAP_MAX.fetch_max(now, Ordering::Relaxed);
            // SAFETY: the caller keeps the contract of `GlobalAlloc`.
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            HEAP.fetch_sub(layout.size(), Ordering::Relaxed);
            // SAFETY: the caller keeps the contract of `GlobalAlloc`.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    pub fn write() {
        let Some(path) = std::env::var_os("BEBO_PROFILE") else { return };
        let data = DATA.lock().unwrap();
        let mb = |v: usize| v as f64 / 1048576.0;
        let mut text = format!("heap now {:.1} MB, heap maximum {:.1} MB
", mb(HEAP.load(Ordering::Relaxed)), mb(HEAP_MAX.load(Ordering::Relaxed)));
        text += &format!("{:<22} {:>9} {:>12} {:>9} {:>9}\n", "step", "count", "total", "mean", "max");
        for (name, (n, total, max)) in data.iter() {
            text += &format!("{name:<22} {n:>9} {total:>12} {:>9} {max:>9}\n", total / (*n).max(1));
        }
        let _ = std::fs::write(path, text);
    }
}

/// Start-up timing log. `main` writes it to a file if BEBO_TIMING is set.
pub static TIMING: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The fonts for the renderer, made on a second thread while the GPU starts. File reads do not need the GPU.
pub struct Fonts {
    system: FontSystem,
    /// The fonts that came from the font list, with all their files.
    from_list: Vec<String>,
    /// See `Gpu::families`. Empty at the start.
    families: Vec<(String, bool)>,
}

/// Loads the fonts that bebo uses at the start, and the fonts in `wanted` from the font list (see `Gpu::set_font_cache`).
/// `wanted` is the terminal font and the interface font (empty: the default font). For a terminal font `weight` that is not 400,
/// the other weights of the terminal font load also. A font that the list does not have stays for `Gpu::installed`,
/// which then reads all system fonts.
pub fn load_fonts(wanted: &[String], weight: u16, list: Option<std::path::PathBuf>) -> Fonts {
    let all_weights = weight != 400;
    let mut db = fontdb::Database::new();
    if cfg!(windows) {
        // Windows: load only the fonts that bebo uses. A scan of all system fonts is slow.
        let user_fonts = std::env::var("LOCALAPPDATA").unwrap_or_default() + r"\Microsoft\Windows\Fonts\";
        // Medium is for the prompt rows, which are 50 heavier than regular.
        for file in ["JetBrainsMonoNL-Regular.ttf", "JetBrainsMonoNL-Medium.ttf", "JetBrainsMonoNL-Bold.ttf", "JetBrainsMonoNL-Italic.ttf"] {
            if db.load_font_file(format!("{user_fonts}{file}")).is_err() {
                let _ = db.load_font_file(format!(r"C:\Windows\Fonts\{file}"));
            }
        }
        let system = [
            "CascadiaMono.ttf", "consola.ttf", "consolab.ttf", "segoeui.ttf", "seguisb.ttf", "seguisym.ttf",
            "seguiemj.ttf",
            // Fallback fonts for Chinese, Japanese, Korean, and Indian scripts. fontdb maps the files and reads only the parts in use.
            "msyh.ttc", "YuGothR.ttc", "malgun.ttf", "Nirmala.ttc",
        ];
        for file in system {
            let _ = db.load_font_file(format!(r"C:\Windows\Fonts\{file}"));
        }
    } else {
        // macOS: the fonts of the system are in many files, and the fallback fonts (emoji, CJK, symbols) are among them.
        // ponytail: this reads all system fonts at the start. Load a short list, as on Windows, if the start is slow.
        db.load_system_fonts();
    }
    db.load_font_source(fontdb::Source::Binary(Arc::new(lucide_icons::LUCIDE_FONT_BYTES)));
    // Geist is the interface font. The two weights are inside bebo.exe (Open Font License, see assets/fonts/OFL.txt).
    // Segoe UI gives the characters that Geist does not have.
    db.load_font_source(fontdb::Source::Binary(Arc::new(include_bytes!("../assets/fonts/Geist-Regular.ttf"))));
    db.load_font_source(fontdb::Source::Binary(Arc::new(include_bytes!("../assets/fonts/Geist-SemiBold.ttf"))));
    // The icons of the Nerd Fonts, for a terminal font without icons (see assets/fonts/SymbolsNerdFont-LICENSE.txt).
    db.load_font_source(fontdb::Source::Binary(Arc::new(include_bytes!("../assets/fonts/SymbolsNerdFontMono-Regular.ttf"))));
    let text = list.and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
    let mut from_list = Vec::new();
    for name in wanted.iter().filter(|n| !n.is_empty()) {
        let loaded = db.faces().any(|f| f.families.iter().any(|(n, _)| n == name));
        if loaded && !all_weights {
            continue;
        }
        let files: Vec<&str> = text.lines().filter_map(|l| l.split_once('\t')).filter(|(n, _)| n == name).map(|(_, f)| f).collect();
        if !files.is_empty() && files.iter().all(|f| db.load_font_file(f).is_ok()) {
            from_list.push(name.clone());
        }
    }
    let mut system = FontSystem::new_with_locale_and_db("en-US".into(), db);
    // The first text in a font reads and parses the font file (about 15 ms for each font). Do it here, not in the first frame.
    let mono = wanted.first().filter(|n| !n.is_empty()).map_or("JetBrains Mono NL", |n| n.as_str());
    let ui = wanted.get(1).filter(|n| !n.is_empty()).map_or("Geist", |n| n.as_str());
    let prompt = (weight + 50).div_ceil(100) * 100;
    for (family, w) in [(mono, weight), (mono, prompt), (mono, (weight + 300).min(900)), (ui, 400), (ui, 600)] {
        let mut probe = Buffer::new(&mut system, Metrics::new(14.0, 18.0));
        probe.set_text("M", &Attrs::new().family(Family::Name(family)).weight(Weight(w)), Shaping::Advanced, None);
        probe.shape_until_scroll(&mut system, false);
    }
    Fonts { system, from_list, families: Vec::new() }
}

pub fn tick(start: std::time::Instant, label: &str) {
    TIMING.lock().unwrap().push_str(&format!("{:>5} ms  {label}\n", start.elapsed().as_millis()));
}

/// sRGB byte to linear value. The surface format is sRGB.
fn linear(c: u8) -> f32 {
    (c as f32 / 255.0).powf(2.2)
}

#[cfg(test)]
mod font_tests {
    use super::*;

    #[test]
    fn icons_come_from_the_terminal_font_or_the_symbol_font() {
        let mut system = load_fonts(&[], 400, None).system;
        // Geist has no icons. The weights are regular, medium (cosmic-text skips its fallback list), and bold.
        for weight in [400, 500, 700].map(Weight) {
            // PostgreSQL (also in Lucide), a round label end (also in Segoe UI Symbol and Lucide), and Docker.
            for c in ['\u{e76e}', '\u{e0b4}', '\u{f308}'] {
                assert_eq!(icon_font(&mut system, "Geist", weight, c), Some((SYMBOLS, Weight::NORMAL)), "{c:?}");
            }
        }
        // The result is the same after the font list in the settings loads all system fonts.
        system.db_mut().load_system_fonts();
        assert_eq!(icon_font(&mut system, "Geist", Weight::MEDIUM, '\u{e76e}'), Some((SYMBOLS, Weight::NORMAL)));
        // The terminal font is first if it has the icon. Lucide is the font with icons here.
        assert_eq!(icon_font(&mut system, "lucide", Weight::NORMAL, '\u{e76e}'), Some(("lucide", Weight::NORMAL)));
        // No picture from another font for a code that the two fonts do not have.
        assert_eq!(icon_font(&mut system, "Geist", Weight::NORMAL, '\u{10fffd}'), None);
        assert!(!is_private('a') && !is_private('\u{2500}') && !is_private('\u{1f600}'));
    }
}
