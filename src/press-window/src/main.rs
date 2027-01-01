//! `press-window` — the Press pixel window host.
//!
//! A small separate process owned by press-rt. It owns one frameless,
//! transparent window and the GPU surface. Commands arrive on stdin as
//! length-prefixed frames and replies leave on stdout with the same framing.
//! stdin/stdout are private pipes; this process never touches a terminal.
//!
//! Rendering is raw winit + wgpu: the surface is cleared to fully
//! transparent on every frame, then the latest RGBA8 guest frame is drawn
//! as a full-window quad with a nearest sampler (1:1 physical pixels).

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize, Position, Size};
use winit::event::{ElementState, Ime, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, ResizeDirection, Window, WindowId};

// Commands from the client.
const C_CREATE: u8 = 1;
const C_PRESENT: u8 = 2;
const C_POLL: u8 = 3;
const C_BEGIN_DRAG: u8 = 4;
const C_CLOSE: u8 = 5;
const C_SET_TITLE: u8 = 6;
const C_SET_CURSOR: u8 = 7;
const C_BEGIN_RESIZE: u8 = 8;
const C_SET_CLICK_THROUGH: u8 = 9;
const C_SET_HIT_RECTS: u8 = 10;
const C_SET_IME_ALLOWED: u8 = 11;
const C_SET_IME_AREA: u8 = 12;
const C_GET_TEXT: u8 = 13;
const C_DESTROY: u8 = 14;

// Replies to the client.
const R_OK: u8 = 0x80;
const R_WINDOW: u8 = 0x81;
const R_POLL: u8 = 0x82;
const R_TEXT: u8 = 0x83;

// Event kinds (press.wiki/Guest-ABI.md).
const E_KEY_DOWN: i32 = 1;
const E_KEY_UP: i32 = 2;
const E_MOUSE_MOVE: i32 = 3;
const E_MOUSE_DOWN: i32 = 4;
const E_MOUSE_UP: i32 = 5;
const E_CLOSE: i32 = 6;
const E_RESIZE: i32 = 7;
const E_TEXT_COMMIT: i32 = 8;

const DRAG_STRIP_HEIGHT: f64 = 32.0;
const WINDOW_ID: u64 = 1;

enum UserEvent {
    Frame(Vec<u8>),
    StdinClosed,
}

fn write_frame(payload: &[u8]) {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_all(&out);
    let _ = lock.flush();
}

fn put_i32(v: &mut Vec<u8>, x: i32) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn put_u32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}
fn put_u64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_be_bytes());
}

fn get_u32(p: &[u8], pos: &mut usize) -> Option<u32> {
    if *pos + 4 > p.len() {
        return None;
    }
    let v = u32::from_be_bytes([p[*pos], p[*pos + 1], p[*pos + 2], p[*pos + 3]]);
    *pos += 4;
    Some(v)
}
fn get_i32(p: &[u8], pos: &mut usize) -> Option<i32> {
    get_u32(p, pos).map(|v| v as i32)
}
fn get_u64(p: &[u8], pos: &mut usize) -> Option<u64> {
    if *pos + 8 > p.len() {
        return None;
    }
    let mut b = [0u8; 8];
    b.copy_from_slice(&p[*pos..*pos + 8]);
    *pos += 8;
    Some(u64::from_be_bytes(b))
}

fn reply_ok(code: i32) {
    let mut v = vec![R_OK];
    put_i32(&mut v, code);
    write_frame(&v);
}

fn key_code(key: &Key) -> Option<i32> {
    match key {
        Key::Character(s) => {
            let ch = s.chars().next()?;
            if ch.is_ascii_alphanumeric() {
                Some(ch.to_ascii_uppercase() as i32)
            } else if ch == ' ' {
                Some(32)
            } else {
                None
            }
        }
        Key::Named(named) => Some(match named {
            NamedKey::Escape => 256,
            NamedKey::Enter => 257,
            NamedKey::Tab => 258,
            NamedKey::Backspace => 259,
            NamedKey::Delete => 260,
            NamedKey::Insert => 261,
            NamedKey::Home => 262,
            NamedKey::End => 263,
            NamedKey::PageUp => 264,
            NamedKey::PageDown => 265,
            NamedKey::ArrowLeft => 266,
            NamedKey::ArrowRight => 267,
            NamedKey::ArrowUp => 268,
            NamedKey::ArrowDown => 269,
            NamedKey::F1 => 270,
            NamedKey::F2 => 271,
            NamedKey::F3 => 272,
            NamedKey::F4 => 273,
            NamedKey::F5 => 274,
            NamedKey::F6 => 275,
            NamedKey::F7 => 276,
            NamedKey::F8 => 277,
            NamedKey::F9 => 278,
            NamedKey::F10 => 279,
            NamedKey::F11 => 280,
            NamedKey::F12 => 281,
            NamedKey::Shift => 282,
            NamedKey::Control => 283,
            NamedKey::Alt => 284,
            NamedKey::Super => 285,
            _ => return None,
        }),
        _ => None,
    }
}

fn mods_bits(m: ModifiersState) -> i32 {
    let mut b = 0;
    if m.shift_key() {
        b |= 1;
    }
    if m.control_key() {
        b |= 2;
    }
    if m.alt_key() {
        b |= 4;
    }
    if m.super_key() {
        b |= 8;
    }
    b
}

fn cursor_icon(id: i32) -> Option<CursorIcon> {
    Some(match id {
        0 => CursorIcon::Default,
        1 => CursorIcon::Pointer,
        2 => CursorIcon::Text,
        3 => CursorIcon::Crosshair,
        4 => CursorIcon::Move,
        5 => CursorIcon::NwResize,
        6 => CursorIcon::NeResize,
        7 => CursorIcon::SwResize,
        8 => CursorIcon::SeResize,
        9 => CursorIcon::NsResize,
        10 => CursorIcon::EwResize,
        11 => CursorIcon::WResize,
        12 => CursorIcon::EResize,
        13 => CursorIcon::NResize,
        14 => CursorIcon::SResize,
        _ => return None,
    })
}

fn resize_direction(edge: i32) -> Option<ResizeDirection> {
    Some(match edge {
        1 | 4 => ResizeDirection::NorthWest,
        1 | 8 => ResizeDirection::NorthEast,
        2 | 4 => ResizeDirection::SouthWest,
        2 | 8 => ResizeDirection::SouthEast,
        1 => ResizeDirection::North,
        2 => ResizeDirection::South,
        4 => ResizeDirection::West,
        8 => ResizeDirection::East,
        _ => return None,
    })
}

fn mouse_button(b: MouseButton) -> i32 {
    match b {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
        MouseButton::Other(n) => 5 + n as i32,
    }
}

const SHADER: &str = r#"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VsOut {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(3.0, 1.0),
        vec2<f32>(-1.0, -3.0),
    );
    var uv = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(2.0, 0.0),
        vec2<f32>(0.0, 2.0),
    );
    var out: VsOut;
    out.pos = vec4<f32>(pos[i], 0.0, 1.0);
    out.uv = uv[i];
    return out;
}

@group(0) @binding(0) var frame_tex: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(frame_tex, frame_sampler, in.uv);
}
"#;

struct Gpu {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    frame_w: u32,
    frame_h: u32,
}

impl Gpu {
    fn new(window: Arc<Window>, width: u32, height: u32) -> Result<Self, String> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| format!("cannot create a window surface: {e}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .ok_or_else(|| "no graphics adapter is available for the window".to_string())?;
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("press-window"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .map_err(|e| format!("cannot open a graphics device: {e}"))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .unwrap_or(caps.formats[0]);
        let alpha_mode = if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::PreMultiplied) {
            wgpu::CompositeAlphaMode::PreMultiplied
        } else {
            caps.alpha_modes[0]
        };
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: width.max(1),
            height: height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("press-window-shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("press-window-bgl"),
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
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("press-window-layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("press-window-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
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
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("press-window-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let (texture, view, bind_group) =
            make_texture(&device, &queue, &bind_group_layout, &sampler, 1, 1, &[0, 0, 0, 0]);
        Ok(Gpu {
            window,
            surface,
            device,
            queue,
            config,
            pipeline,
            bind_group_layout,
            sampler,
            texture,
            view,
            bind_group,
            frame_w: 1,
            frame_h: 1,
        })
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        self.render();
    }

    fn upload(&mut self, width: u32, height: u32, pixels: &[u8]) {
        let (texture, view, bind_group) = make_texture(
            &self.device,
            &self.queue,
            &self.bind_group_layout,
            &self.sampler,
            width,
            height,
            pixels,
        );
        self.texture = texture;
        self.view = view;
        self.bind_group = bind_group;
        self.frame_w = width.max(1);
        self.frame_h = height.max(1);
    }

    fn render(&mut self) {
        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                match self.surface.get_current_texture() {
                    Ok(frame) => frame,
                    Err(_) => return,
                }
            }
            Err(_) => return,
        };
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("press-window-encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("press-window-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        // Fully transparent before any guest draw.
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 0.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            // Show the frame 1:1 at physical pixels in the top-left corner,
            // never rescaling or filtering it.
            let vw = self.frame_w.min(self.config.width).max(1);
            let vh = self.frame_h.min(self.config.height).max(1);
            pass.set_viewport(0.0, 0.0, vw as f32, vh as f32, 0.0, 1.0);
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        frame.present();
        let _ = &self.view;
        let _ = &self.texture;
    }
}

fn make_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> (wgpu::Texture, wgpu::TextureView, wgpu::BindGroup) {
    let size = wgpu::Extent3d {
        width: width.max(1),
        height: height.max(1),
        depth_or_array_layers: 1,
    };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("press-window-frame"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    if !pixels.is_empty() {
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width.max(1) * 4),
                rows_per_image: Some(height.max(1)),
            },
            size,
        );
    }
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("press-window-bind-group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    (texture, view, bind_group)
}

#[derive(Clone, Copy)]
struct ManualResize {
    edge: i32,
    start_cursor_x: f64,
    start_cursor_y: f64,
    start_pos_x: i32,
    start_pos_y: i32,
    start_w: f64,
    start_h: f64,
}

struct App {
    resumed: bool,
    gpu: Option<Gpu>,
    pending: VecDeque<Vec<u8>>,
    events: VecDeque<[i32; 5]>,
    mods: i32,
    cursor: PhysicalPosition<f64>,
    hit_rects: Vec<[i32; 4]>,
    hittest: bool,
    manual_resize: Option<ManualResize>,
    text: Vec<u8>,
    exiting: bool,
}

impl App {
    fn push_event(&mut self, kind: i32, a: i32, b: i32, c: i32, d: i32) {
        if self.events.len() < 4096 {
            self.events.push_back([kind, a, b, c, d]);
        }
    }

    fn process_frame(&mut self, event_loop: &ActiveEventLoop, frame: Vec<u8>) {
        if self.exiting {
            return;
        }
        let mut pos = 0usize;
        let Some(kind) = frame.first().copied() else {
            return;
        };
        pos += 1;
        match kind {
            C_CREATE => {
                let (Some(w), Some(h)) = (get_i32(&frame, &mut pos), get_i32(&frame, &mut pos))
                else {
                    reply_window(-1, 0);
                    return;
                };
                if self.gpu.is_some() {
                    reply_window(-1, 0);
                    return;
                }
                let attrs = Window::default_attributes()
                    .with_decorations(false)
                    .with_transparent(true)
                    .with_title("press-window")
                    .with_inner_size(PhysicalSize::new(w.max(1) as u32, h.max(1) as u32));
                let window = match event_loop.create_window(attrs) {
                    Ok(window) => Arc::new(window),
                    Err(e) => {
                        eprintln!("press-window: cannot create window: {e}");
                        reply_window(-1, 0);
                        return;
                    }
                };
                match Gpu::new(window, w.max(1) as u32, h.max(1) as u32) {
                    Ok(mut gpu) => {
                        gpu.render();
                        self.gpu = Some(gpu);
                        reply_window(0, WINDOW_ID as i64);
                    }
                    Err(e) => {
                        eprintln!("press-window: {e}");
                        reply_window(-1, 0);
                    }
                }
            }
            C_PRESENT => {
                let Some(win) = get_u64(&frame, &mut pos) else {
                    reply_ok(-1);
                    return;
                };
                let (Some(w), Some(h)) =
                    (get_i32(&frame, &mut pos), get_i32(&frame, &mut pos))
                else {
                    reply_ok(-1);
                    return;
                };
                if win != WINDOW_ID || w <= 0 || h <= 0 || w > 16384 || h > 16384 {
                    reply_ok(-1);
                    return;
                }
                let need = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                if frame.len() < pos + need {
                    reply_ok(-1);
                    return;
                }
                let Some(gpu) = self.gpu.as_mut() else {
                    reply_ok(-2);
                    return;
                };
                let pixels = &frame[pos..pos + need];
                gpu.upload(w as u32, h as u32, pixels);
                gpu.render();
                reply_ok(0);
            }
            C_POLL => {
                let Some(win) = get_u64(&frame, &mut pos) else {
                    reply_poll(-1, None);
                    return;
                };
                if win != WINDOW_ID {
                    reply_poll(-1, None);
                    return;
                }
                let ev = self.events.pop_front();
                reply_poll(0, ev);
            }
            C_BEGIN_DRAG => {
                let ok = match (get_u64(&frame, &mut pos), self.gpu.as_ref()) {
                    (Some(win), Some(gpu)) if win == WINDOW_ID => {
                        gpu.window.drag_window().is_ok()
                    }
                    (Some(win), Some(_)) if win != WINDOW_ID => {
                        reply_ok(-1);
                        return;
                    }
                    (Some(_), None) => {
                        reply_ok(-2);
                        return;
                    }
                    _ => {
                        reply_ok(-1);
                        return;
                    }
                };
                reply_ok(if ok { 0 } else { -1 });
            }
            C_CLOSE | C_DESTROY => {
                let Some(win) = get_u64(&frame, &mut pos) else {
                    reply_ok(-1);
                    return;
                };
                if win != WINDOW_ID {
                    reply_ok(-1);
                    return;
                }
                reply_ok(0);
                self.gpu = None;
                self.exiting = true;
                event_loop.exit();
            }
            C_SET_TITLE => {
                let Some(win) = get_u64(&frame, &mut pos) else {
                    reply_ok(-1);
                    return;
                };
                let Some(len) = get_u32(&frame, &mut pos) else {
                    reply_ok(-1);
                    return;
                };
                if win != WINDOW_ID || frame.len() < pos + len as usize {
                    reply_ok(-1);
                    return;
                }
                let title = String::from_utf8_lossy(&frame[pos..pos + len as usize]).into_owned();
                match self.gpu.as_ref() {
                    Some(gpu) => {
                        gpu.window.set_title(&title);
                        reply_ok(0);
                    }
                    None => reply_ok(-2),
                }
            }
            C_SET_CURSOR => {
                let (win, id) = (get_u64(&frame, &mut pos), get_i32(&frame, &mut pos));
                match (win, id, self.gpu.as_ref()) {
                    (Some(win), Some(id), Some(gpu)) if win == WINDOW_ID => {
                        match cursor_icon(id) {
                            Some(icon) => {
                                gpu.window.set_cursor(icon);
                                reply_ok(0);
                            }
                            None => reply_ok(-1),
                        }
                    }
                    (Some(_), Some(_), None) => reply_ok(-2),
                    _ => reply_ok(-1),
                }
            }
            C_BEGIN_RESIZE => {
                let (win, edge) = (get_u64(&frame, &mut pos), get_i32(&frame, &mut pos));
                let window = self.gpu.as_ref().map(|g| g.window.clone());
                match (win, edge, window) {
                    (Some(win), Some(edge), Some(gpu_window)) if win == WINDOW_ID => {
                        match resize_direction(edge) {
                            Some(dir) => {
                                if gpu_window.drag_resize_window(dir).is_ok() {
                                    self.manual_resize = None;
                                    reply_ok(0);
                                } else {
                                    // OS refused: fall back to manual resize.
                                    let size = gpu_window.inner_size();
                                    let pos = gpu_window
                                        .outer_position()
                                        .unwrap_or(PhysicalPosition::new(0, 0));
                                    self.manual_resize = Some(ManualResize {
                                        edge,
                                        start_cursor_x: self.cursor.x,
                                        start_cursor_y: self.cursor.y,
                                        start_pos_x: pos.x,
                                        start_pos_y: pos.y,
                                        start_w: size.width as f64,
                                        start_h: size.height as f64,
                                    });
                                    reply_ok(0);
                                }
                            }
                            None => reply_ok(-1),
                        }
                    }
                    (Some(_), Some(_), None) => reply_ok(-2),
                    _ => reply_ok(-1),
                }
            }
            C_SET_CLICK_THROUGH => {
                let (win, on) = (get_u64(&frame, &mut pos), get_i32(&frame, &mut pos));
                match (win, on, self.gpu.as_ref()) {
                    (Some(win), Some(on), Some(gpu)) if win == WINDOW_ID => {
                        let hittest = on == 0;
                        match gpu.window.set_cursor_hittest(hittest) {
                            Ok(()) => {
                                self.hittest = hittest;
                                reply_ok(0);
                            }
                            Err(_) => reply_ok(-1),
                        }
                    }
                    (Some(_), Some(_), None) => reply_ok(-2),
                    _ => reply_ok(-1),
                }
            }
            C_SET_HIT_RECTS => {
                let Some(win) = get_u64(&frame, &mut pos) else {
                    reply_ok(-1);
                    return;
                };
                let Some(count) = get_u32(&frame, &mut pos) else {
                    reply_ok(-1);
                    return;
                };
                if win != WINDOW_ID || frame.len() < pos + (count as usize) * 16 {
                    reply_ok(-1);
                    return;
                }
                if self.gpu.is_none() {
                    reply_ok(-2);
                    return;
                }
                let mut rects = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    let x = get_i32(&frame, &mut pos).unwrap_or(0);
                    let y = get_i32(&frame, &mut pos).unwrap_or(0);
                    let w = get_i32(&frame, &mut pos).unwrap_or(0);
                    let h = get_i32(&frame, &mut pos).unwrap_or(0);
                    rects.push([x, y, w, h]);
                }
                self.hit_rects = rects;
                reply_ok(0);
            }
            C_SET_IME_ALLOWED => {
                let (win, on) = (get_u64(&frame, &mut pos), get_i32(&frame, &mut pos));
                match (win, on, self.gpu.as_ref()) {
                    (Some(win), Some(on), Some(gpu)) if win == WINDOW_ID => {
                        gpu.window.set_ime_allowed(on != 0);
                        reply_ok(0);
                    }
                    (Some(_), Some(_), None) => reply_ok(-2),
                    _ => reply_ok(-1),
                }
            }
            C_SET_IME_AREA => {
                let (win, x, y, w, h) = (
                    get_u64(&frame, &mut pos),
                    get_i32(&frame, &mut pos),
                    get_i32(&frame, &mut pos),
                    get_i32(&frame, &mut pos),
                    get_i32(&frame, &mut pos),
                );
                match (win, x, y, w, h, self.gpu.as_ref()) {
                    (Some(win), Some(x), Some(y), Some(w), Some(h), Some(gpu))
                        if win == WINDOW_ID =>
                    {
                        gpu.window.set_ime_cursor_area(
                            Position::Physical(PhysicalPosition::new(x, y)),
                            Size::Physical(PhysicalSize::new(w.max(0) as u32, h.max(0) as u32)),
                        );
                        reply_ok(0);
                    }
                    (Some(_), _, _, _, _, None) => reply_ok(-2),
                    _ => reply_ok(-1),
                }
            }
            C_GET_TEXT => {
                let Some(win) = get_u64(&frame, &mut pos) else {
                    reply_ok(-1);
                    return;
                };
                if win != WINDOW_ID {
                    reply_ok(-1);
                    return;
                }
                if self.gpu.is_none() {
                    reply_ok(-2);
                    return;
                }
                let text = std::mem::take(&mut self.text);
                let mut v = vec![R_TEXT];
                put_i32(&mut v, 0);
                put_u32(&mut v, text.len() as u32);
                v.extend_from_slice(&text);
                write_frame(&v);
            }
            _ => reply_ok(-1),
        }
    }

    fn apply_manual_resize(&mut self) {
        let Some(mr) = self.manual_resize else {
            return;
        };
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let dx = self.cursor.x - mr.start_cursor_x;
        let dy = self.cursor.y - mr.start_cursor_y;
        let mut w = mr.start_w;
        let mut h = mr.start_h;
        let mut x = mr.start_pos_x as f64;
        let mut y = mr.start_pos_y as f64;
        if mr.edge & 4 != 0 {
            w -= dx;
            x += dx;
        } else if mr.edge & 8 != 0 {
            w += dx;
        }
        if mr.edge & 1 != 0 {
            h -= dy;
            y += dy;
        } else if mr.edge & 2 != 0 {
            h += dy;
        }
        let w = w.max(1.0) as u32;
        let h = h.max(1.0) as u32;
        let _ = gpu.window.request_inner_size(PhysicalSize::new(w, h));
        if mr.edge & (1 | 4) != 0 {
            let _ = gpu.window.set_outer_position(PhysicalPosition::new(
                x.round() as i32,
                y.round() as i32,
            ));
        }
    }

    fn update_hittest(&mut self) {
        if self.hit_rects.is_empty() {
            return;
        }
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        let inside = self.hit_rects.iter().any(|r| {
            self.cursor.x >= r[0] as f64
                && self.cursor.y >= r[1] as f64
                && self.cursor.x < (r[0] + r[2]) as f64
                && self.cursor.y < (r[1] + r[3]) as f64
        });
        if inside != self.hittest {
            if gpu.window.set_cursor_hittest(inside).is_ok() {
                self.hittest = inside;
            }
        }
    }
}

fn reply_window(code: i32, win: i64) {
    let mut v = vec![R_WINDOW];
    put_i32(&mut v, code);
    v.extend_from_slice(&win.to_be_bytes());
    write_frame(&v);
}

fn reply_poll(code: i32, ev: Option<[i32; 5]>) {
    let mut v = vec![R_POLL];
    put_i32(&mut v, code);
    put_i32(&mut v, if ev.is_some() { 1 } else { 0 });
    let e = ev.unwrap_or([0; 5]);
    for x in e {
        put_i32(&mut v, x);
    }
    write_frame(&v);
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        self.resumed = true;
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::Frame(frame) => {
                if !self.resumed {
                    self.pending.push_back(frame);
                } else {
                    self.process_frame(event_loop, frame);
                }
            }
            UserEvent::StdinClosed => {
                self.exiting = true;
                self.gpu = None;
                event_loop.exit();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        while let Some(frame) = self.pending.pop_front() {
            if self.exiting {
                break;
            }
            self.process_frame(event_loop, frame);
        }
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.push_event(E_CLOSE, 0, 0, 0, 0);
                self.exiting = true;
                event_loop.exit();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.logical_key == Key::Named(NamedKey::Escape) && event.state == ElementState::Pressed {
                    self.push_event(E_CLOSE, 0, 0, 0, 0);
                    self.exiting = true;
                    event_loop.exit();
                    return;
                }
                let Some(code) = key_code(&event.logical_key) else {
                    return;
                };
                match event.state {
                    ElementState::Pressed => {
                        self.push_event(E_KEY_DOWN, code, i32::from(event.repeat), self.mods, 0)
                    }
                    ElementState::Released => self.push_event(E_KEY_UP, code, 0, self.mods, 0),
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                self.mods = mods_bits(m.state());
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = position;
                if self.manual_resize.is_some() {
                    self.apply_manual_resize();
                } else {
                    self.update_hittest();
                }
                let (x, y) = (position.x.round() as i32, position.y.round() as i32);
                self.push_event(E_MOUSE_MOVE, x, y, self.mods, 0);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let b = mouse_button(button);
                let (x, y) = (
                    self.cursor.x.round() as i32,
                    self.cursor.y.round() as i32,
                );
                match state {
                    ElementState::Pressed => {
                        if button == MouseButton::Left && self.cursor.y < DRAG_STRIP_HEIGHT {
                            if let Some(gpu) = self.gpu.as_ref() {
                                let _ = gpu.window.drag_window();
                            }
                        }
                        self.push_event(E_MOUSE_DOWN, b, x, y, self.mods);
                    }
                    ElementState::Released => {
                        self.manual_resize = None;
                        self.push_event(E_MOUSE_UP, b, x, y, self.mods);
                    }
                }
            }
            WindowEvent::Resized(size) => {
                let scale = self
                    .gpu
                    .as_ref()
                    .map(|g| g.window.scale_factor() as f32)
                    .unwrap_or(1.0);
                self.push_event(
                    E_RESIZE,
                    size.width as i32,
                    size.height as i32,
                    scale.to_bits() as i32,
                    0,
                );
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let (w, h) = self
                    .gpu
                    .as_ref()
                    .map(|g| (g.config.width as i32, g.config.height as i32))
                    .unwrap_or((0, 0));
                self.push_event(
                    E_RESIZE,
                    w,
                    h,
                    (scale_factor as f32).to_bits() as i32,
                    0,
                );
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                self.text = text.into_bytes();
                self.push_event(E_TEXT_COMMIT, self.text.len() as i32, 0, 0, 0);
            }
            WindowEvent::RedrawRequested => {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.render();
                }
            }
            _ => {}
        }
    }
}

fn main() {
    let event_loop = match EventLoop::<UserEvent>::with_user_event().build() {
        Ok(el) => el,
        Err(e) => {
            eprintln!("press-window: no display available: {e}");
            std::process::exit(1);
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);
    let reader_proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        loop {
            let mut header = [0u8; 4];
            if stdin.read_exact(&mut header).is_err() {
                break;
            }
            let len = u32::from_be_bytes(header) as usize;
            if len == 0 || len > 64 * 1024 * 1024 {
                break;
            }
            let mut payload = vec![0u8; len];
            if stdin.read_exact(&mut payload).is_err() {
                break;
            }
            if reader_proxy.send_event(UserEvent::Frame(payload)).is_err() {
                break;
            }
        }
        // Client closed stdin: shut the window down even with no pending
        // commands.
        let _ = reader_proxy.send_event(UserEvent::StdinClosed);
    });
    let mut app = App {
        resumed: false,
        gpu: None,
        pending: VecDeque::new(),
        events: VecDeque::new(),
        mods: 0,
        cursor: PhysicalPosition::new(0.0, 0.0),
        hit_rects: Vec::new(),
        hittest: true,
        manual_resize: None,
        text: Vec::new(),
        exiting: false,
    };
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("press-window: event loop failed: {e}");
        std::process::exit(1);
    }
    // Give pipe readers a moment to finish before exiting.
    std::thread::sleep(Duration::from_millis(1));
}
