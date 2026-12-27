//! Press window demo guest (wasm32-unknown-unknown).
//!
//! Creates a transparent frameless window, draws one premultiplied RGBA8
//! frame, reads events, starts a drag on a left click in the top drag strip,
//! and closes on the close event or Esc.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code, unused))]

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
compile_error!("window_demo targets wasm32-unknown-unknown only");

use press_guest::{
    Window, EVENT_CLOSE, EVENT_KEY_DOWN, EVENT_MOUSE_DOWN, KEY_ESCAPE, MOD_CTRL,
};

const WIDTH: u32 = 256;
const HEIGHT: u32 = 256;

fn fill_frame(pixels: &mut [u8], r: u8, g: u8, b: u8, a: u8) {
    for px in pixels.chunks_exact_mut(4) {
        px[0] = r;
        px[1] = g;
        px[2] = b;
        px[3] = a;
    }
}

/// Run the demo: create a window, draw a frame, read events, drag, close.
/// Returns 0 when the demo ran to the end.
#[no_mangle]
pub extern "C" fn window_demo() -> i32 {
    let Some(win) = Window::create(WIDTH, HEIGHT) else {
        return -1;
    };
    let mut pixels = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    // Premultiplied translucent blue frame.
    fill_frame(&mut pixels, 0, 64, 160, 128);
    let _ = win.set_title("Press window demo");
    let _ = win.set_cursor(press_guest::CURSOR_DEFAULT);
    let _ = win.present(&pixels, WIDTH, HEIGHT);

    let mut polls = 0;
    loop {
        match win.poll() {
            Some(ev) => {
                if ev.kind == EVENT_CLOSE {
                    break;
                }
                if ev.kind == EVENT_KEY_DOWN
                    && ev.key() == KEY_ESCAPE
                    && ev.mods() & MOD_CTRL != 0
                {
                    break;
                }
                if ev.kind == EVENT_MOUSE_DOWN {
                    let (x, y) = ev.point();
                    let _ = (x, y);
                    // Left button drag anywhere in the top 32 px strip.
                    if ev.a == 0 && y < 32 {
                        let _ = win.begin_drag();
                    }
                }
            }
            None => {
                polls += 1;
                if polls > 64 {
                    break;
                }
            }
        }
    }
    let _ = win.close();
    0
}
