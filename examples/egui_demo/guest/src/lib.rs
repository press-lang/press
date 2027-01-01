//! Press egui demo guest (compiled to `wasm32-wasip1` by the Rust frontend).
//!
//! `egui_probe(width, height)` draws a standard egui window (default dark
//! theme, frame, title bar) with the text "test passed" in a colour that
//! changes every frame. It tessellates the UI, rasterizes the triangles in
//! software to premultiplied sRGBA8 pixels, and presents the frame through
//! the `press:window` capability imports (the Press window emulator). When no
//! `press-window` host is running the call falls back to headless mode and
//! returns the number of non-transparent pixels of the rendered frame.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use egui_real as egui;

use egui::epaint::textures::TexturesDelta;
use egui::epaint::{ImageData, Primitive};
use egui::{
    Color32, ClippedPrimitive, Context, Event, PointerButton, Pos2, RawInput, Rect, RichText,
    TextureId, Vec2,
};

// press:window capability imports (press.wiki/Guest-ABI.md).
#[link(wasm_import_module = "press:window")]
extern "C" {
    fn create(width: i32, height: i32) -> i64;
    fn present(win: i64, ptr: i32, w: i32, h: i32) -> i32;
    fn poll(win: i64, out: i32) -> i32;
    fn begin_drag(win: i64) -> i32;
    fn close(win: i64) -> i32;
    fn destroy(win: i64) -> i32;
    fn set_title(win: i64, ptr: i32, len: i32) -> i32;
}

const DRAG_STRIP: i32 = 32;
const FRAME_MS: u64 = 16;

struct Texture {
    w: usize,
    h: usize,
    px: Vec<[u8; 4]>,
}

fn apply_deltas(textures: &mut HashMap<TextureId, Texture>, delta: &TexturesDelta) {
    for (id, deltas) in &delta.set {
        for d in deltas {
            let ImageData::Color(img) = &d.image;
            let [tw, th] = img.resolution();
            let src: Vec<[u8; 4]> = img.pixels().iter().map(|c| c.to_array()).collect();
            match d.pos {
                Some([x0, y0]) => {
                    if let Some(t) = textures.get_mut(id) {
                        for y in 0..th {
                            for x in 0..tw {
                                let (tx, ty) = (x0 + x, y0 + y);
                                if tx < t.w && ty < t.h {
                                    t.px[ty * t.w + tx] = src[y * tw + x];
                                }
                            }
                        }
                    }
                }
                None => {
                    textures.insert(*id, Texture { w: tw, h: th, px: src });
                }
            }
        }
    }
    for id in &delta.free {
        textures.remove(id);
    }
}

fn sample(tex: Option<&Texture>, u: f32, v: f32) -> [f32; 4] {
    let Some(tex) = tex else {
        return [1.0, 1.0, 1.0, 1.0];
    };
    if tex.w == 0 || tex.h == 0 {
        return [1.0, 1.0, 1.0, 1.0];
    }
    let fx = u.clamp(0.0, 1.0) * tex.w as f32 - 0.5;
    let fy = v.clamp(0.0, 1.0) * tex.h as f32 - 0.5;
    let x0 = fx.floor() as i32;
    let y0 = fy.floor() as i32;
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;
    let mut out = [0f32; 4];
    for (dy, wy) in [(0i32, 1.0 - ty), (1i32, ty)] {
        for (dx, wx) in [(0i32, 1.0 - tx), (1i32, tx)] {
            let x = (x0 + dx).clamp(0, tex.w as i32 - 1) as usize;
            let y = (y0 + dy).clamp(0, tex.h as i32 - 1) as usize;
            let c = tex.px[y * tex.w + x];
            let w = wx * wy;
            for (o, ch) in out.iter_mut().zip(c.iter()) {
                *o += *ch as f32 / 255.0 * w;
            }
        }
    }
    out
}

fn edge(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

fn render(
    prims: &[ClippedPrimitive],
    textures: &HashMap<TextureId, Texture>,
    w: usize,
    h: usize,
    ppp: f32,
) -> Vec<u8> {
    let mut acc = vec![[0f32; 4]; w * h];
    for cp in prims {
        let clip_min = [cp.clip_rect.min.x * ppp, cp.clip_rect.min.y * ppp];
        let clip_max = [cp.clip_rect.max.x * ppp, cp.clip_rect.max.y * ppp];
        match &cp.primitive {
            Primitive::Mesh(mesh) => {
                let tex = textures.get(&mesh.texture_id);
                let verts = &mesh.vertices;
                for tri in mesh.indices.chunks_exact(3) {
                    let (Some(v0), Some(v1), Some(v2)) = (
                        verts.get(tri[0] as usize),
                        verts.get(tri[1] as usize),
                        verts.get(tri[2] as usize),
                    ) else {
                        continue;
                    };
                    let p0 = [v0.pos.x * ppp, v0.pos.y * ppp];
                    let p1 = [v1.pos.x * ppp, v1.pos.y * ppp];
                    let p2 = [v2.pos.x * ppp, v2.pos.y * ppp];
                    let area = edge(p0, p1, p2);
                    if area.abs() < 1e-6 {
                        continue;
                    }
                    let minx = p0[0]
                        .min(p1[0])
                        .min(p2[0])
                        .floor()
                        .max(clip_min[0])
                        .max(0.0) as i32;
                    let miny = p0[1]
                        .min(p1[1])
                        .min(p2[1])
                        .floor()
                        .max(clip_min[1])
                        .max(0.0) as i32;
                    let maxx = p0[0]
                        .max(p1[0])
                        .max(p2[0])
                        .ceil()
                        .min(clip_max[0])
                        .min(w as f32) as i32;
                    let maxy = p0[1]
                        .max(p1[1])
                        .max(p2[1])
                        .ceil()
                        .min(clip_max[1])
                        .min(h as f32) as i32;
                    if minx > maxx || miny > maxy {
                        continue;
                    }
                    let c0 = v0.color.to_array();
                    let c1 = v1.color.to_array();
                    let c2 = v2.color.to_array();
                    for y in miny..maxy {
                        for x in minx..maxx {
                            let p = [x as f32 + 0.5, y as f32 + 0.5];
                            let w0 = edge(p1, p2, p) / area;
                            let w1 = edge(p2, p0, p) / area;
                            let w2 = edge(p0, p1, p) / area;
                            if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                                continue;
                            }
                            let u = w0 * v0.uv.x + w1 * v1.uv.x + w2 * v2.uv.x;
                            let v = w0 * v0.uv.y + w1 * v1.uv.y + w2 * v2.uv.y;
                            let t = sample(tex, u, v);
                            let mut src = [0f32; 4];
                            for i in 0..4 {
                                let c = (w0 * c0[i] as f32 + w1 * c1[i] as f32 + w2 * c2[i] as f32)
                                    / 255.0;
                                src[i] = c * t[i];
                            }
                            let dst = &mut acc[y as usize * w + x as usize];
                            for i in 0..4 {
                                dst[i] = src[i] + dst[i] * (1.0 - src[3]);
                            }
                        }
                    }
                }
            }
            Primitive::Clear(rect) => {
                let x0 = (rect.min.x * ppp).max(clip_min[0]).max(0.0) as usize;
                let y0 = (rect.min.y * ppp).max(clip_min[1]).max(0.0) as usize;
                let x1 = ((rect.max.x * ppp).min(clip_max[0]).min(w as f32)) as usize;
                let y1 = ((rect.max.y * ppp).min(clip_max[1]).min(h as f32)) as usize;
                for y in y0..y1.min(h) {
                    for x in x0..x1.min(w) {
                        acc[y * w + x] = [0.0; 4];
                    }
                }
            }
            Primitive::Callback(_) => {}
        }
    }
    let mut out = vec![0u8; w * h * 4];
    for (o, p) in out.chunks_exact_mut(4).zip(acc.iter()) {
        for i in 0..4 {
            o[i] = (p[i].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        }
    }
    out
}

struct UiState {
    clicks: u32,
    value: f32,
    on: bool,
}

/// HSV (h, s, v in 0..=1) to opaque sRGB.
fn hsv_color(h: f32, s: f32, v: f32) -> Color32 {
    let h = (h.fract() * 6.0 + 6.0) % 6.0;
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as i32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    Color32::from_rgb(
        ((r + m) * 255.0 + 0.5) as u8,
        ((g + m) * 255.0 + 0.5) as u8,
        ((b + m) * 255.0 + 0.5) as u8,
    )
}

fn draw_ui(ui: &mut egui::Ui, frame: u32, t: f32, w: f32, h: f32, st: &mut UiState) {
    let ctx = ui.ctx().clone();
    // A standard egui window: default dark visuals, frame, rounded corners,
    // shadow and title bar. It sits at the top-left so the Press drag strip
    // overlaps the egui title bar.
    egui::Window::new("Press egui render test")
        .fixed_rect(Rect::from_min_size(
            Pos2::new(6.0, 4.0),
            Vec2::new((w - 12.0).max(120.0), (h - 10.0).max(80.0)),
        ))
        .movable(false)
        .resizable(false)
        .collapsible(false)
        .show(&ctx, |ui| {
            // The colour of the text changes every frame (one full hue cycle
            // every 4 seconds at 60 frames per second).
            let hue = (t * 0.25).fract();
            let color = hsv_color(hue, 0.85, 1.0);
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                ui.label(RichText::new("test passed").size(36.0).strong().color(color));
                ui.add_space(6.0);
                ui.label(format!("hue = {hue:.2}   frame {frame}   t = {t:.2}s"));
            });
            ui.add_space(16.0);
            ui.separator();
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Click me").clicked() {
                    st.clicks += 1;
                }
                ui.label(format!("clicks: {}", st.clicks));
            });
            ui.add(egui::Slider::new(&mut st.value, 0.0..=1.0).text("value"));
            ui.checkbox(&mut st.on, "checkbox");
        });
}

fn key_to_egui(code: i32) -> Option<egui::Key> {
    Some(match code {
        256 => egui::Key::Escape,
        257 => egui::Key::Enter,
        258 => egui::Key::Tab,
        259 => egui::Key::Backspace,
        260 => egui::Key::Delete,
        43 | 61 => egui::Key::Plus,
        266 => egui::Key::ArrowLeft,
        267 => egui::Key::ArrowRight,
        268 => egui::Key::ArrowUp,
        269 => egui::Key::ArrowDown,
        32 => egui::Key::Space,
        c if (65..=90).contains(&c) => egui::Key::from_name(&(c as u8 as char).to_string())?,
        _ => return None,
    })
}

/// Lay out one egui frame, rasterize it, present it on the Press window and
/// pump events until close, Esc, or the frame limit. Returns the number of
/// non-transparent pixels in the last rendered frame, or a negative value on
/// error. With a window host the loop runs until the window is closed or Esc
/// is pressed. `rho build` embeds the `press-window` host in `./press`, so
/// running it starts the window.
pub fn egui_probe(width: f64, height: f64) -> f64 {
    let w = (width as i32).clamp(160, 1920) as u32;
    let h = (height as i32).clamp(120, 1080) as u32;
    let title = b"Press egui demo";
    let win = unsafe { create(w as i32, h as i32) };
    if win <= 0 {
        return -1.0;
    }
    unsafe {
        set_title(win, title.as_ptr() as i32, title.len() as i32);
    }

    let ctx = Context::default();
    ctx.set_pixels_per_point(1.0);
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut textures: HashMap<TextureId, Texture> = HashMap::new();
    let mut state = UiState {
        clicks: 0,
        value: 0.6,
        on: true,
    };
    let mut events: Vec<Event> = Vec::new();
    let mut frames = 0u32;
    let mut nonzero: u64;

    loop {
        let t = frames as f32 / 60.0;
        let mut input = RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(w as f32, h as f32),
            )),
            time: Some(t as f64),
            predicted_dt: 1.0 / 60.0,
            events: std::mem::take(&mut events),
            ..Default::default()
        };
        let output = ctx.run_ui(std::mem::take(&mut input), |ui| {
            draw_ui(ui, frames, t, w as f32, h as f32, &mut state);
        });
        apply_deltas(&mut textures, &output.textures_delta);
        let prims = ctx.tessellate(output.shapes, output.pixels_per_point);
        let pixels = render(&prims, &textures, w as usize, h as usize, output.pixels_per_point);
        // Count non-transparent pixels, so the number shows that egui shapes
        // and text were actually rasterized.
        nonzero = pixels
            .chunks_exact(4)
            .filter(|p| p[3] != 0)
            .count() as u64;

        let rc = unsafe { present(win, pixels.as_ptr() as i32, w as i32, h as i32) };
        if rc < 0 {
            // Headless: no press-window host. Frame 0 is egui's invisible
            // sizing pass for a new window, so render one more frame first.
            if frames < 1 {
                frames += 1;
                continue;
            }
            unsafe {
                destroy(win);
            }
            return nonzero as f64;
        }

        let frame_start = Instant::now();
        let mut ev = [0i32; 5];
        let mut open = true;
        while unsafe { poll(win, ev.as_mut_ptr() as i32) } == 1 {
            match ev[0] {
                1 => {
                    if ev[1] == 256 {
                        open = false;
                    } else if let Some(key) = key_to_egui(ev[1]) {
                        events.push(Event::Key {
                            key,
                            physical_key: None,
                            pressed: true,
                            repeat: ev[2] != 0,
                            modifiers: Default::default(),
                        });
                    }
                }
                2 => {
                    if let Some(key) = key_to_egui(ev[1]) {
                        events.push(Event::Key {
                            key,
                            physical_key: None,
                            pressed: false,
                            repeat: false,
                            modifiers: Default::default(),
                        });
                    }
                }
                3 => {
                    events.push(Event::PointerMoved(Pos2::new(ev[1] as f32, ev[2] as f32)));
                }
                4 => {
                    let (x, y) = (ev[2], ev[3]);
                    let pos = Pos2::new(x as f32, y as f32);
                    if ev[1] == 0 && y < DRAG_STRIP {
                        unsafe {
                            begin_drag(win);
                        }
                    }
                    events.push(Event::PointerButton {
                        pos,
                        button: button_of(ev[1]),
                        pressed: true,
                        modifiers: Default::default(),
                    });
                }
                5 => {
                    let pos = Pos2::new(ev[2] as f32, ev[3] as f32);
                    events.push(Event::PointerButton {
                        pos,
                        button: button_of(ev[1]),
                        pressed: false,
                        modifiers: Default::default(),
                    });
                }
                6 => open = false,
                _ => {}
            }
        }
        if !open {
            break;
        }
        frames += 1;
        // Pace to ~60 fps. `std::thread::sleep` traps in the Press wasm
        // runtime (WASI `poll_oneoff` is not implemented), so spin on the
        // monotonic clock instead.
        while frame_start.elapsed() < Duration::from_millis(FRAME_MS) {
            std::hint::spin_loop();
        }
    }
    unsafe {
        close(win);
    }
    nonzero as f64
}

fn button_of(code: i32) -> PointerButton {
    match code {
        0 => PointerButton::Primary,
        1 => PointerButton::Secondary,
        2 => PointerButton::Middle,
        _ => PointerButton::Extra1,
    }
}
