//! Leak report at exit (§20.4): under `press-arc-leak` every live block is
//! recorded with its size and kind, and one summary line per block is printed
//! to stderr at exit. `rho build --debug` enables this together with
//! poisoning (§20.5). It is a diagnostic: the exit code never changes, and
//! cycles keep leaking by design (D11).
//!
//! The table lives in a side structure keyed by payload address, so the
//! 16-byte header layout is identical to a release build (§20.1).

use std::sync::{Mutex, Once, OnceLock};

struct Live {
    payload: usize,
    bytes: usize,
    kind: u16,
}

static LIVE: OnceLock<Mutex<Vec<Live>>> = OnceLock::new();
static INSTALLED: Once = Once::new();

/// Hard cap so a runaway program cannot turn the report into an OOM.
const MAX_RECORDED: usize = 1 << 20;
const MAX_PRINTED: usize = 8;

extern "C" {
    fn atexit(f: unsafe extern "C" fn()) -> i32;
}

fn table() -> &'static Mutex<Vec<Live>> {
    LIVE.get_or_init(|| Mutex::new(Vec::new()))
}

fn label(kind: u16) -> &'static str {
    match kind {
        0 => "error",
        4 => "string",
        5 => "array",
        7 => "cell",
        _ => "other",
    }
}

unsafe extern "C" fn report() {
    let table = table().lock().unwrap_or_else(|e| e.into_inner());
    if table.is_empty() {
        return;
    }
    let bytes: usize = table.iter().map(|b| b.bytes).sum();
    eprintln!(
        "press arc leak check: {} block(s), {} byte(s) still live at exit (diagnostic only; cycles leak by design)",
        table.len(),
        bytes
    );
    for b in table.iter().take(MAX_PRINTED) {
        eprintln!(
            "  live block payload=0x{:x} bytes={} kind={}",
            b.payload,
            b.bytes,
            label(b.kind)
        );
    }
    if table.len() > MAX_PRINTED {
        eprintln!("  ... {} more", table.len() - MAX_PRINTED);
    }
}

pub fn register(payload: *mut u8, total_bytes: usize, kind: u16) {
    INSTALLED.call_once(|| unsafe {
        atexit(report);
    });
    let mut table = table().lock().unwrap_or_else(|e| e.into_inner());
    if table.len() < MAX_RECORDED {
        table.push(Live {
            payload: payload as usize,
            bytes: total_bytes,
            kind,
        });
    }
}

pub fn unregister(payload: *mut u8) {
    let mut table = table().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = table.iter().position(|b| b.payload == payload as usize) {
        table.swap_remove(i);
    }
}

/// Live block count, used by the unit tests.
pub fn live_count() -> usize {
    table().lock().unwrap_or_else(|e| e.into_inner()).len()
}

