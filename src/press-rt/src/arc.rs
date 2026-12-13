//! ARC support (plan §20): 16-byte block headers + retain/release.
//!
//! Layout (fixed, §20.1): every press-allocated block is
//! `[16-byte header][payload]`. The press_val payload points at offset 16.
//!
//! | offset | size | field  |
//! |--------|------|--------|
//! | 0      | u32  | strong |
//! | 4      | u32  | weak   |
//! | 8      | u16  | kind   (TAG_STR / TAG_ARRAY / …) |
//! | 10     | u16  | flags  (IMMORTAL=1, POISONED=2) |
//! | 12     | u32  | aux    (allocation size in 16-byte units) |
//!
//! Two compiling modes, chosen per program (§20.2): LOCAL (plain increments)
//! and ATOMIC (`fetch_add`/`fetch_sub` + acquire fence, the `std::sync::Arc`
//! protocol). The generated code calls exactly one pair, so there is no
//! runtime branch on the mode.
//!
//! Immortal literals live in `.rodata` with IMMORTAL set; every entry point
//! checks the flag before writing counts, so read-only memory is never
//! touched.
//!
//! Debug poisoning (§20.5): `press_arc_debug` builds poison freed payloads
//! (0xDD bytes, kind 0xFF, POISONED flag) and abort on retain/release of a
//! poisoned block. Release builds skip the checks entirely.

use std::alloc::{alloc_zeroed, dealloc, Layout};
// §20.5.2: under the loom model checker the header atomics are loom's
// instrumented types (the layout and API are identical); every other build
// uses std. Only the two count words and the fence need swapping - kind,
// flags and aux stay plain integers in both worlds.
#[cfg(not(loom))]
use std::sync::atomic::{fence, AtomicU32, Ordering};
#[cfg(loom)]
use loom::sync::atomic::{fence, AtomicU32, Ordering};

pub const FLAG_IMMORTAL: u16 = 0x0001;
pub const FLAG_POISONED: u16 = 0x0002;

/// Fixed 16-byte header (§20.1). `aux` is the allocation size in 16-byte
/// units so a block can be freed without knowing its allocation site.
#[repr(C)]
pub struct Header {
    pub strong: AtomicU32,
    pub weak: AtomicU32,
    pub kind: u16,
    pub flags: u16,
    pub aux: u32,
}

#[cfg(not(loom))]
const _: () = assert!(std::mem::size_of::<Header>() == 16);
#[cfg(not(loom))]
const _: () = assert!(std::mem::align_of::<Header>() == 4);

pub const HEADER_SIZE: usize = 16;

/// Offset of the payload from the block start. Production blocks are exactly
/// the §20.1 layout above; loom's instrumented atomics are wider, so under
/// `cfg(loom)` the header is padded out to a 16-byte boundary to keep the
/// same allocation arithmetic (`aux` still counts 16-byte payload units).
#[cfg(not(loom))]
const HEADER_OFFSET: usize = HEADER_SIZE;
#[cfg(loom)]
const HEADER_OFFSET: usize = (std::mem::size_of::<Header>() + 15) & !15;

/// Leak report at exit (§20.4): under `press-arc-leak` every live block is
/// recorded with its size and kind, and one summary line per block is printed
/// to stderr at exit. `rho build --debug` enables this together with
/// poisoning (§20.5). It is a diagnostic: the exit code never changes, and
/// cycles keep leaking by design (D11).
///
/// The table lives in a side structure keyed by payload address, so the
/// 16-byte header layout is identical to a release build (§20.1).
#[cfg(feature = "press-arc-leak")]
mod leak;


/// Allocate a zeroed ARC block of `payload_bytes` (rounded up to 16) with a
/// fresh header (`strong = 1`). Returns a pointer to the payload (offset 16
/// past the header). `kind` is the press tag. Null on allocation failure.
pub fn arc_alloc(payload_bytes: usize, kind: u16) -> *mut u8 {
    let units = (payload_bytes + HEADER_SIZE - 1) / HEADER_SIZE;
    let total = HEADER_OFFSET + units * HEADER_SIZE;
    let layout = match Layout::from_size_align(total, 16) {
        Ok(l) => l,
        Err(_) => return std::ptr::null_mut(),
    };
    let raw = unsafe { alloc_zeroed(layout) };
    if raw.is_null() {
        return std::ptr::null_mut();
    }
    let header = raw as *mut Header;
    unsafe {
        std::ptr::write(
            header,
            Header {
                strong: AtomicU32::new(1),
                weak: AtomicU32::new(0),
                kind,
                flags: 0,
                aux: units as u32,
            },
        );
    }
    let payload = unsafe { raw.add(HEADER_OFFSET) };
    #[cfg(feature = "press-arc-leak")]
    leak::register(payload, total, kind);
    payload
}

/// Header for a payload pointer, or null if there is none.
#[inline]
unsafe fn header_of(payload: *const u8) -> *const Header {
    if payload.is_null() {
        return std::ptr::null();
    }
    unsafe { (payload as *const u8).sub(HEADER_OFFSET) as *const Header }
}

/// Block size in bytes (header + payload) for a payload pointer.
unsafe fn block_bytes(payload: *const u8) -> usize {
    let h = unsafe { &*header_of(payload) };
    HEADER_OFFSET + (h.aux as usize) * HEADER_SIZE
}

#[cfg(feature = "press-arc-debug")]
fn check_poisoned(payload: *const u8) {
    if payload.is_null() {
        return;
    }
    let h = unsafe { &*header_of(payload) };
    debug_assert_eq!(h.flags & FLAG_POISONED, 0, "use of poisoned ARC block");
    if h.flags & FLAG_POISONED != 0 {
        std::process::abort();
    }
}

#[cfg(not(feature = "press-arc-debug"))]
#[inline]
fn check_poisoned(_payload: *const u8) {}

/// Retain one strong reference (LOCAL mode: plain increment).
/// Returns the value unchanged, as the C ABI convention requires.
pub fn arc_retain_local(payload: *mut u8) -> *mut u8 {
    if payload.is_null() {
        return payload;
    }
    check_poisoned(payload);
    let h = unsafe { &mut *(header_of(payload) as *mut Header) };
    if h.flags & FLAG_IMMORTAL != 0 {
        return payload;
    }
    let prev = h.strong.fetch_add(1, Ordering::Relaxed);
    debug_assert!(prev != u32::MAX, "strong count overflow");
    if prev == u32::MAX {
        std::process::abort();
    }
    payload
}

/// Release one strong reference (LOCAL mode). Frees the block at count 0.
pub fn arc_release_local(payload: *mut u8) {
    if payload.is_null() {
        return;
    }
    check_poisoned(payload);
    let h = unsafe { &mut *(header_of(payload) as *mut Header) };
    if h.flags & FLAG_IMMORTAL != 0 {
        return;
    }
    let prev = h.strong.fetch_sub(1, Ordering::Relaxed);
    debug_assert!(prev >= 1, "release below zero");
    if prev == 1 {
        unsafe { arc_free_block(payload, false) };
    }
}

/// Retain one strong reference (ATOMIC mode, §20.2).
pub fn arc_retain_atomic(payload: *mut u8) -> *mut u8 {
    if payload.is_null() {
        return payload;
    }
    check_poisoned(payload);
    let h = unsafe { &*header_of(payload) };
    if h.flags & FLAG_IMMORTAL != 0 {
        return payload;
    }
    let prev = h.strong.fetch_add(1, Ordering::Relaxed);
    debug_assert!(prev != u32::MAX, "strong count overflow");
    if prev == u32::MAX {
        std::process::abort();
    }
    payload
}

/// Release one strong reference (ATOMIC mode, §20.2): `fetch_sub(Release)`,
/// then an acquire fence before the free when the count reaches zero.
pub fn arc_release_atomic(payload: *mut u8) {
    if payload.is_null() {
        return;
    }
    check_poisoned(payload);
    let h = unsafe { &*header_of(payload) };
    if h.flags & FLAG_IMMORTAL != 0 {
        return;
    }
    let prev = h.strong.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        fence(Ordering::Acquire);
        unsafe { arc_free_block(payload, true) };
    }
}

/// press_val tag of a value (bits 48..51, offset by 8 — mirrors value.rs).
fn tag_of(v: u64) -> u64 {
    (((v & 0x000F_0000_0000_0000) >> 48).wrapping_sub(8)) & 0xF
}

const TAG_STR_RT: u64 = 4;
const TAG_ARRAY_RT: u64 = 5;
const TAG_ERROR_RT: u64 = 0;

/// Release the payload of one press_val element (deep): counted tags only,
/// arrays walk their elements. `atomic` selects the counting mode, matching
/// the release that triggered the walk (§20.2).
unsafe fn release_element(v: u64, atomic: bool) {
    // Numbers (quiet-NaN bits clear) are immediates — never counted, and
    // their tag extraction would be garbage.
    if v & 0x7FF8_0000_0000_0000 != 0x7FF8_0000_0000_0000 {
        return;
    }
    let tag = tag_of(v);
    if tag != TAG_STR_RT && tag != TAG_ARRAY_RT && tag != TAG_ERROR_RT {
        return;
    }
    let payload = (v & 0x0000_FFFF_FFFF_FFFF) as *mut u8;
    if payload.is_null() {
        return;
    }
    if atomic {
        arc_release_atomic(payload);
    } else {
        arc_release_local(payload);
    }
}

/// Free a block whose strong and weak counts are both zero. Array blocks
/// first release every element (elements are owned by the array, §20.3
/// rule 2), recursively.
unsafe fn arc_free_block(payload: *mut u8, atomic: bool) {
    let header = unsafe { &*(header_of(payload) as *const Header) };
    if header.kind == TAG_ARRAY_RT as u16 {
        // Payload layout: [len: i64][elements: press_val * len]
        let len = unsafe { *(payload as *const i64) };
        if len > 0 {
            for i in 0..len as usize {
                let elem = unsafe { *((payload as *const u64).add(1 + i)) };
                unsafe { release_element(elem, atomic) };
            }
        }
    }
    #[cfg(feature = "press-arc-leak")]
    leak::unregister(payload);
    let bytes = unsafe { block_bytes(payload) };
    let layout = Layout::from_size_align(bytes, 16).unwrap();
    let raw = unsafe { (payload as *mut u8).sub(HEADER_OFFSET) };
    #[cfg(feature = "press-arc-debug")]
    {
        let h = unsafe { &mut *(raw as *mut Header) };
        h.flags |= FLAG_POISONED;
        h.kind = 0xFF;
        std::ptr::write_bytes(unsafe { raw.add(HEADER_OFFSET) }, 0xDD, bytes - HEADER_OFFSET);
    }
    unsafe { dealloc(raw, layout) };
}

// ---------------------------------------------------------------------------
// C ABI entry points used by generated code.
//
// Generated press code calls these with a *payload pointer* (the low 48 bits
// of a tagged press_val, already extracted). Retain returns its argument so
// call sites can stay in expression position.
// ---------------------------------------------------------------------------

/// `press_arc_alloc(bytes, kind) -> payload*` (null on failure).
#[no_mangle]
pub extern "C" fn press_arc_alloc(bytes: usize, kind: u16) -> *mut u8 {
    arc_alloc(bytes, kind)
}

/// LOCAL-mode retain: `press_retain_local(payload*) -> payload*`.
#[no_mangle]
pub extern "C" fn press_retain_local(payload: *mut u8) -> *mut u8 {
    arc_retain_local(payload)
}

/// LOCAL-mode release: `press_release_local(payload*)`.
#[no_mangle]
pub extern "C" fn press_release_local(payload: *mut u8) {
    arc_release_local(payload);
}

/// ATOMIC-mode retain: `press_retain_atomic(payload*) -> payload*`.
#[no_mangle]
pub extern "C" fn press_retain_atomic(payload: *mut u8) -> *mut u8 {
    arc_retain_atomic(payload)
}

/// ATOMIC-mode release: `press_release_atomic(payload*)`.
#[no_mangle]
pub extern "C" fn press_release_atomic(payload: *mut u8) {
    arc_release_atomic(payload);
}

/// Copy a NUL-terminated string into a fresh ARC block (kind = given tag).
/// Used at the shim/plugin boundary (§20/§5.1): shim strings are owned by
/// the foreign side for the process lifetime and must never be refcounted in
/// place; the copy is press-owned and counted. Returns null on failure.
#[no_mangle]
pub extern "C" fn press_arc_copy_cstr(src: *const u8, kind: u16) -> *mut u8 {
    if src.is_null() {
        return std::ptr::null_mut();
    }
    let len = unsafe {
        let mut n = 0usize;
        while *src.add(n) != 0 {
            n += 1;
        }
        n
    };
    let out = arc_alloc(len + 1, kind);
    if out.is_null() {
        return out;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(src, out, len + 1);
    }
    out
}

/// `press_arc_free_block(payload*)`: release one strong reference, choosing
/// the mode is the caller's job — this entry point is the LOCAL slow path
/// used by `press_arr_free` under `--arc` when no atomics are needed…
/// (kept for the shim export; generated code uses the mode-specific pair).
#[no_mangle]
pub extern "C" fn press_arc_release(payload: *mut u8) {
    arc_release_local(payload);
}

#[cfg(test)]
mod tests;
