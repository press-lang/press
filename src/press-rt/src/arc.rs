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
use std::collections::HashMap;
// §20.5.2: under the loom model checker the header atomics are loom's
// instrumented types (the layout and API are identical); every other build
// uses std. Only the two count words and the fence need swapping - kind,
// flags and aux stay plain integers in both worlds.
#[cfg(not(loom))]
use std::sync::atomic::{fence, AtomicU32, AtomicUsize, Ordering};
#[cfg(loom)]
use loom::sync::atomic::{fence, AtomicU32, Ordering};
#[cfg(not(loom))]
use std::sync::RwLock;
use std::sync::{Mutex, OnceLock};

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

/// Block registry for automatic cycle reclamation (§20.6). Every ARC block
/// is recorded here on allocation and removed on free. The collector runs
/// by itself from the allocation path (no user-visible collection call), using trial
/// deletion: blocks whose strong count equals the number of references
/// they receive from other tracked blocks have no external root and are a
/// reference cycle (or feed one), so they are freed together.
struct TrackedBlock {
    payload: usize,
    kind: u16,
    bytes: usize,
}

/// Safety: payload addresses are only dereferenced under the CYCLE_TABLE
/// lock, so the struct is safe to send and share between threads.
unsafe impl Send for TrackedBlock {}
unsafe impl Sync for TrackedBlock {}

static CYCLE_TABLE: OnceLock<Mutex<Vec<TrackedBlock>>> = OnceLock::new();

fn cycle_table() -> &'static Mutex<Vec<TrackedBlock>> {
    CYCLE_TABLE.get_or_init(|| Mutex::new(Vec::new()))
}

fn cycle_register(payload: *mut u8, bytes: usize, kind: u16) {
    let mut table = cycle_table().lock().unwrap_or_else(|e| e.into_inner());
    table.push(TrackedBlock {
        payload: payload as usize,
        kind,
        bytes,
    });
}

fn cycle_unregister(payload: *mut u8) {
    let addr = payload as usize;
    let mut table = cycle_table().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = table.iter().position(|b| b.payload == addr) {
        table.swap_remove(i);
    }
}

// Automatic cycle reclamation trigger. `HEAP_LOCK` serializes retain,
// release and allocation (shared readers) against one collector pass
// (exclusive writer), so the trial-deletion graph is consistent even in
// ATOMIC/spawn programs. The collector is opportunistic (`try_write`), so
// a contended allocation never blocks on it; the next allocation retries.
#[cfg(not(loom))]
const CYCLE_COLLECT_INTERVAL: usize = 1024;
#[cfg(not(loom))]
static ALLOCS_SINCE_COLLECT: AtomicUsize = AtomicUsize::new(0);
#[cfg(not(loom))]
static HEAP_LOCK: OnceLock<RwLock<()>> = OnceLock::new();

#[cfg(not(loom))]
fn heap_lock() -> &'static RwLock<()> {
    HEAP_LOCK.get_or_init(|| RwLock::new(()))
}

#[cfg(not(loom))]
fn maybe_collect_cycles() {
    if ALLOCS_SINCE_COLLECT.load(Ordering::Relaxed) < CYCLE_COLLECT_INTERVAL {
        return;
    }
    let Ok(_guard) = heap_lock().try_write() else {
        return;
    };
    if ALLOCS_SINCE_COLLECT.swap(0, Ordering::Relaxed) < CYCLE_COLLECT_INTERVAL {
        return;
    }
    collect_cycles_locked();
}

#[cfg(loom)]
fn maybe_collect_cycles() {}

/// Leak report at exit (§20.4): under `press-arc-leak` every live block is
/// recorded with its size and kind, and one summary line per block is printed
/// to stderr at exit. `rho build --debug` enables this together with
/// poisoning (§20.5). It is a diagnostic: the exit code never changes.
///
/// The table lives in a side structure keyed by payload address, so the
/// 16-byte header layout is identical to a release build (§20.1).
#[cfg(feature = "press-arc-leak")]
mod leak;

/// Allocate a zeroed ARC block of `payload_bytes` (rounded up to 16) with a
/// fresh header (`strong = 1`). Returns a pointer to the payload (offset 16
/// past the header). `kind` is the press tag. Null on allocation failure.
pub fn arc_alloc(payload_bytes: usize, kind: u16) -> *mut u8 {
    #[cfg(not(loom))]
    let out = {
        let _guard = heap_lock().read().unwrap_or_else(|e| e.into_inner());
        arc_alloc_raw(payload_bytes, kind)
    };
    #[cfg(loom)]
    let out = arc_alloc_raw(payload_bytes, kind);
    maybe_collect_cycles();
    out
}

fn arc_alloc_raw(payload_bytes: usize, kind: u16) -> *mut u8 {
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
    cycle_register(payload, total, kind);
    #[cfg(not(loom))]
    ALLOCS_SINCE_COLLECT.fetch_add(1, Ordering::Relaxed);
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
    #[cfg(not(loom))]
    let _guard = heap_lock().read().unwrap_or_else(|e| e.into_inner());
    arc_retain_local_raw(payload)
}

fn arc_retain_local_raw(payload: *mut u8) -> *mut u8 {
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
    #[cfg(not(loom))]
    let _guard = heap_lock().read().unwrap_or_else(|e| e.into_inner());
    arc_release_local_raw(payload)
}

fn arc_release_local_raw(payload: *mut u8) {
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
    #[cfg(not(loom))]
    let _guard = heap_lock().read().unwrap_or_else(|e| e.into_inner());
    arc_retain_atomic_raw(payload)
}

fn arc_retain_atomic_raw(payload: *mut u8) -> *mut u8 {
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
    #[cfg(not(loom))]
    let _guard = heap_lock().read().unwrap_or_else(|e| e.into_inner());
    arc_release_atomic_raw(payload)
}

fn arc_release_atomic_raw(payload: *mut u8) {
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
const TAG_OBJECT_RT: u64 = 6;
const TAG_ERROR_RT: u64 = 0;

/// Object payload layout: `[count: i64][cap: i64][table: i64]`. The table is
/// a plain heap block of `cap` `[key, value]` pairs, so `set()` can grow it.
/// It is allocated with the C allocator (the generated code uses malloc and
/// realloc on the same block) and freed with the object.
pub(crate) const OBJECT_HEADER_WORDS: usize = 3;

extern "C" {
    fn malloc(size: usize) -> *mut std::ffi::c_void;
    fn free(ptr: *mut std::ffi::c_void);
}

pub(crate) unsafe fn object_table_alloc(cap: usize) -> *mut u64 {
    unsafe { malloc(cap.max(1) * 16) as *mut u64 }
}

pub(crate) unsafe fn object_table_free(ptr: *mut u64) {
    if !ptr.is_null() {
        unsafe { free(ptr as *mut std::ffi::c_void) }
    }
}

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
    if tag != TAG_STR_RT
        && tag != TAG_ARRAY_RT
        && tag != TAG_OBJECT_RT
        && tag != TAG_ERROR_RT
    {
        return;
    }
    let payload = (v & 0x0000_FFFF_FFFF_FFFF) as *mut u8;
    if payload.is_null() {
        return;
    }
    if atomic {
        arc_release_atomic_raw(payload);
    } else {
        arc_release_local_raw(payload);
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
    } else if header.kind == TAG_OBJECT_RT as u16 {
        // Payload layout: [count: i64][cap: i64][table: i64]
        let words = payload as *const u64;
        let count = unsafe { *(words as *const i64) };
        let table = unsafe { *words.add(2) } as *mut u64;
        if count > 0 && !table.is_null() {
            for i in 0..count as usize {
                let key = unsafe { *table.add(2 * i) };
                let val = unsafe { *table.add(2 * i + 1) };
                unsafe { release_element(key, atomic) };
                unsafe { release_element(val, atomic) };
            }
        }
        unsafe { object_table_free(table) };
    }
    #[cfg(feature = "press-arc-leak")]
    leak::unregister(payload);
    cycle_unregister(payload);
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

// ---------------------------------------------------------------------------
// Press standard library: string operations (called from generated code).
// ---------------------------------------------------------------------------

const NAN_BITS: u64 = 0x7FF8_0000_0000_0000;
const PAYLOAD_BITS: u64 = 0x0000_FFFF_FFFF_FFFF;

unsafe fn str_bytes<'a>(v: u64) -> &'a [u8] {
    if tag_of(v) != TAG_STR_RT {
        return &[];
    }
    let p = (v & PAYLOAD_BITS) as *const u8;
    if p.is_null() {
        return &[];
    }
    let mut len = 0usize;
    unsafe {
        while *p.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(p, len)
    }
}

fn make_str_value(bytes: &[u8]) -> u64 {
    let out = arc_alloc(bytes.len() + 1, TAG_STR_RT as u16);
    if out.is_null() {
        return 0;
    }
    unsafe {
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        }
        *out.add(bytes.len()) = 0;
    }
    let payload = out as u64 & PAYLOAD_BITS;
    NAN_BITS | (((TAG_STR_RT + 8) & 0xF) << 48) | payload
}

fn bool_value(b: bool) -> u64 {
    let tag: u64 = if b { 3 } else { 2 };
    NAN_BITS | (((tag + 8) & 0xF) << 48)
}

#[no_mangle]
pub unsafe extern "C" fn press_builtin_str_concat(a: u64, b: u64) -> u64 {
    let (sa, sb) = unsafe { (str_bytes(a), str_bytes(b)) };
    let mut out = Vec::with_capacity(sa.len() + sb.len());
    out.extend_from_slice(sa);
    out.extend_from_slice(sb);
    make_str_value(&out)
}

#[no_mangle]
pub unsafe extern "C" fn press_builtin_str_upper(s: u64) -> u64 {
    let bytes = unsafe { str_bytes(s) };
    let text = String::from_utf8_lossy(bytes).to_uppercase();
    make_str_value(text.as_bytes())
}

#[no_mangle]
pub unsafe extern "C" fn press_builtin_str_lower(s: u64) -> u64 {
    let bytes = unsafe { str_bytes(s) };
    let text = String::from_utf8_lossy(bytes).to_lowercase();
    make_str_value(text.as_bytes())
}

#[no_mangle]
pub unsafe extern "C" fn press_builtin_str_trim(s: u64) -> u64 {
    let bytes = unsafe { str_bytes(s) };
    let text = String::from_utf8_lossy(bytes);
    make_str_value(text.trim().as_bytes())
}

#[no_mangle]
pub unsafe extern "C" fn press_builtin_str_contains(s: u64, sub: u64) -> u64 {
    let (hay, needle) = unsafe { (str_bytes(s), str_bytes(sub)) };
    bool_value(hay.windows(needle.len().max(1)).any(|w| w == needle))
}

#[no_mangle]
pub unsafe extern "C" fn press_builtin_str_starts(s: u64, prefix: u64) -> u64 {
    let (text, prefix) = unsafe { (str_bytes(s), str_bytes(prefix)) };
    bool_value(text.starts_with(prefix))
}

#[no_mangle]
pub unsafe extern "C" fn press_builtin_str_ends(s: u64, suffix: u64) -> u64 {
    let (text, suffix) = unsafe { (str_bytes(s), str_bytes(suffix)) };
    bool_value(text.ends_with(suffix))
}

#[no_mangle]
pub unsafe extern "C" fn press_builtin_str_substr(s: u64, start: f64, len: f64) -> u64 {
    let bytes = unsafe { str_bytes(s) };
    let start = if start.is_finite() && start > 0.0 {
        start as usize
    } else {
        0
    };
    let len = if len.is_finite() && len > 0.0 {
        len as usize
    } else {
        0
    };
    let start = start.min(bytes.len());
    let end = start.saturating_add(len).min(bytes.len());
    make_str_value(&bytes[start..end])
}

/// Deep copy one press value: `press_value_copy(v) -> v`.
///
/// No aliasing is allowed in Press: array and object values (and strings) are
/// copied into fresh ARC blocks, recursively. Numbers, booleans, null and
/// foreign/cell handles are returned unchanged. The result owns one strong
/// reference to its fresh block (or is an immediate).
#[no_mangle]
pub extern "C" fn press_value_copy(v: u64) -> u64 {
    unsafe { copy_press_value(v) }
}

unsafe fn copy_press_value(v: u64) -> u64 {
    const NAN: u64 = 0x7FF8_0000_0000_0000;
    if v & NAN != NAN {
        return v;
    }
    let tag = tag_of(v);
    let payload = (v & 0x0000_FFFF_FFFF_FFFF) as *mut u8;
    if payload.is_null() {
        return v;
    }
    match tag {
        t if t == TAG_ARRAY_RT => {
            let src = payload as *const u64;
            let len = unsafe { *(src as *const i64) };
            let len = len.max(0) as usize;
            let bytes = (1 + len) * 8;
            let out = arc_alloc(bytes, TAG_ARRAY_RT as u16);
            if out.is_null() {
                return 0;
            }
            let dst = out as *mut u64;
            unsafe { *dst = len as u64 };
            for i in 0..len {
                let child = unsafe { *src.add(1 + i) };
                let copied = unsafe { copy_press_value(child) };
                unsafe { *dst.add(1 + i) = copied };
            }
            let bits = out as u64 & 0x0000_FFFF_FFFF_FFFF;
            0x7FF8_0000_0000_0000 | (((t + 8) & 0xF) << 48) | bits
        }
        t if t == TAG_OBJECT_RT => {
            let src = payload as *const u64;
            let count = unsafe { *(src as *const i64) };
            let count = count.max(0) as usize;
            let bytes = OBJECT_HEADER_WORDS * 8;
            let out = arc_alloc(bytes, TAG_OBJECT_RT as u16);
            if out.is_null() {
                return 0;
            }
            let table = unsafe { object_table_alloc(count) };
            if table.is_null() {
                return 0;
            }
            let src_table = unsafe { *src.add(2) } as *const u64;
            let dst = out as *mut u64;
            unsafe {
                *dst = count as u64;
                *dst.add(1) = count as u64;
                *dst.add(2) = table as u64;
            }
            if !src_table.is_null() {
                for i in 0..count {
                    let key = unsafe { *src_table.add(2 * i) };
                    let val = unsafe { *src_table.add(2 * i + 1) };
                    let ck = unsafe { copy_press_value(key) };
                    let cv = unsafe { copy_press_value(val) };
                    unsafe {
                        *table.add(2 * i) = ck;
                        *table.add(2 * i + 1) = cv;
                    }
                }
            }
            let bits = out as u64 & 0x0000_FFFF_FFFF_FFFF;
            0x7FF8_0000_0000_0000 | (((t + 8) & 0xF) << 48) | bits
        }
        t if t == TAG_STR_RT || t == TAG_ERROR_RT => {
            let src = payload as *const u8;
            let mut len = 0usize;
            unsafe {
                while *src.add(len) != 0 {
                    len += 1;
                }
            }
            let out = arc_alloc(len + 1, t as u16);
            if out.is_null() {
                return 0;
            }
            unsafe {
                std::ptr::copy_nonoverlapping(src, out, len + 1);
            }
            let bits = out as u64 & 0x0000_FFFF_FFFF_FFFF;
            0x7FF8_0000_0000_0000 | (((t + 8) & 0xF) << 48) | bits
        }
        _ => v,
    }
}

/// `press_arc_free_block(payload*)`: release one strong reference, choosing
/// the mode is the caller's job — this entry point is the LOCAL slow path
/// used by `press_arr_free` (ARC is forced; LOCAL mode when no threads)…
/// (kept for the shim export; generated code uses the mode-specific pair).
#[no_mangle]
pub extern "C" fn press_arc_release(payload: *mut u8) {
    arc_release_local(payload);
}

/// If `v` is a tagged press_val whose payload points at a tracked ARC block,
/// return that block's index. Numbers, booleans, null and foreign pointers
/// return None. Only STR/ARRAY/OBJECT payloads can be block addresses.
unsafe fn press_val_to_block_idx(
    v: u64,
    addr_to_idx: &HashMap<usize, usize>,
) -> Option<usize> {
    // Numbers have clear quiet-NaN bits — never pointers.
    if v & 0x7FF8_0000_0000_0000 != 0x7FF8_0000_0000_0000 {
        return None;
    }
    let tag = ((v >> 48).wrapping_sub(8)) & 0xF;
    // Only counted tags can point to ARC blocks (immediates have payload 0).
    if tag != TAG_STR_RT && tag != TAG_ARRAY_RT && tag != TAG_OBJECT_RT {
        return None;
    }
    let payload = (v & 0x0000_FFFF_FFFF_FFFF) as *mut u8;
    if payload.is_null() {
        return None;
    }
    addr_to_idx.get(&(payload as usize)).copied()
}

/// Scan one tracked block's payload for tagged press_val pointers to other
/// tracked blocks. `out` receives their indices. Strings and errors are leaf
/// nodes: their payloads are raw bytes or C strings, not press_val fields.
unsafe fn scan_block_references(
    b: &TrackedBlock,
    addr_to_idx: &HashMap<usize, usize>,
    out: &mut Vec<usize>,
) {
    if b.payload == 0 {
        return;
    }
    let ptr = b.payload as *mut u8;
    match b.kind {
        k if k == TAG_ARRAY_RT as u16 => {
            let len = unsafe { *(ptr as *const i64) };
            if len <= 0 {
                return;
            }
            let elems = unsafe { (ptr as *const u64).add(1) };
            for i in 0..len as usize {
                let v = unsafe { *elems.add(i) };
                if let Some(idx) = press_val_to_block_idx(v, addr_to_idx) {
                    out.push(idx);
                }
            }
        }
        k if k == TAG_OBJECT_RT as u16 => {
            let words = ptr as *const u64;
            let count = unsafe { *(words as *const i64) };
            if count <= 0 {
                return;
            }
            let table = unsafe { *words.add(2) } as *const u64;
            if table.is_null() {
                return;
            }
            for i in 0..(count as usize * 2) {
                let v = unsafe { *table.add(i) };
                if let Some(idx) = press_val_to_block_idx(v, addr_to_idx) {
                    out.push(idx);
                }
            }
        }
        k if k == TAG_STR_RT as u16 || k == TAG_ERROR_RT as u16 => {}
        _ => {}
    }
}

/// Free a garbage block without touching strong counts: trial deletion has
/// already established the block (and every block it references internally)
/// is unreachable from outside, so all garbage blocks are deallocated
/// together. Element references between garbage blocks become dangling but
/// never matter — both sides are freed. Elements pointing to externally-held
/// (non-garbage) blocks must NOT be released, since those blocks stay alive.
/// `bytes` is the total block size including the 16-byte header.
unsafe fn cycle_free_block(payload: *mut u8, kind: u16, bytes: usize) {
    #[cfg(feature = "press-arc-leak")]
    leak::unregister(payload);
    cycle_unregister(payload);
    let layout = Layout::from_size_align(bytes, 16).unwrap();
    let raw = unsafe { (payload as *mut u8).sub(HEADER_OFFSET) };
    unsafe { dealloc(raw, layout) };
}

/// Automatic cycle reclamation using trial deletion (§20.6).
///
/// Walks every tracked ARC block, builds the reference graph, and frees
/// blocks that are only reachable through reference cycles — blocks whose
/// strong count equals the number of references they receive from other
/// tracked blocks (no external root holds them). A cycle still reachable
/// from a live value keeps an external strong reference (the stack slot or
/// variable), so its strong count exceeds its internal reference count and
/// it survives.
///
/// Called by `maybe_collect_cycles` after it takes the exclusive `HEAP_LOCK`
/// (so no retain/release/allocation runs concurrently). No user-facing
/// entry point exists: ARC reclaims unreachable cycles on its own.
fn collect_cycles_locked() {
    let table = match cycle_table().lock() {
        Ok(t) => t,
        Err(_) => return,
    };
    let n = table.len();
    if n == 0 {
        return;
    }

    // Map payload address -> index for fast lookup.
    let mut addr_to_idx: HashMap<usize, usize> = HashMap::with_capacity(n);
    for (i, b) in table.iter().enumerate() {
        addr_to_idx.insert(b.payload, i);
    }

    // internal_refs[i] = indices of tracked blocks that block i references.
    let mut internal_refs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, b) in table.iter().enumerate() {
        unsafe { scan_block_references(b, &addr_to_idx, &mut internal_refs[i]) };
    }

    // internal_count[j] = how many tracked blocks reference block j.
    let mut internal_count: Vec<usize> = vec![0; n];
    for i in 0..n {
        for &j in &internal_refs[i] {
            internal_count[j] += 1;
        }
    }

    // strong_count[i] = current strong count of block i.
    let mut strong_count: Vec<u32> = vec![0; n];
    for (i, b) in table.iter().enumerate() {
        let h = unsafe { &*header_of(b.payload as *const u8) };
        strong_count[i] = h.strong.load(Ordering::Relaxed);
    }

    // A block whose strong count exceeds the references it receives from
    // other tracked blocks has an external root (a stack slot, a variable, a
    // temporary). Mark everything reachable from those roots as live; blocks
    // not reached are reachable only through cycles (or garbage feeding a
    // cycle) and are reclaimed.
    let mut live: Vec<bool> = vec![false; n];
    let mut worklist: Vec<usize> = Vec::new();
    for i in 0..n {
        if strong_count[i] as usize > internal_count[i] {
            worklist.push(i);
        }
    }
    while let Some(i) = worklist.pop() {
        if live[i] {
            continue;
        }
        live[i] = true;
        for &j in &internal_refs[i] {
            if !live[j] {
                worklist.push(j);
            }
        }
    }
    let garbage: Vec<bool> = (0..n).map(|i| !live[i]).collect();

    // Free the garbage without re-checking strong counts (arc_release_* would
    // do that and could double-free). Drop the lock first — cycle_free_block
    // re-acquires it via cycle_unregister / leak::unregister.
    let to_free: Vec<(*mut u8, u16, usize)> = table
        .iter()
        .enumerate()
        .filter(|(i, _)| garbage[*i])
        .map(|(i, b)| (b.payload as *mut u8, b.kind, b.bytes))
        .collect();

    drop(table);

    for (payload, kind, bytes) in to_free {
        unsafe { cycle_free_block(payload, kind, bytes) };
    }
}

/// Test-only: true when a payload is still in the cycle-tracking table.
#[cfg(test)]
fn is_tracked(payload: *const u8) -> bool {
    let addr = payload as usize;
    cycle_table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|b| b.payload == addr)
}

/// Test-only entry point: takes the same exclusive lock the automatic
/// trigger uses, then runs one cycle-reclaim pass.
#[cfg(test)]
fn collect_cycles() {
    #[cfg(not(loom))]
    let _guard = heap_lock().write().unwrap_or_else(|e| e.into_inner());
    #[cfg(not(loom))]
    ALLOCS_SINCE_COLLECT.store(0, Ordering::Relaxed);
    collect_cycles_locked();
}

/// Manual collection entry point for `tidy()`: takes the same exclusive lock
/// the automatic trigger uses and runs one mark-sweep pass over the tracked
/// heap. External roots are the blocks whose strong count exceeds the
/// references they receive from other tracked blocks; the mark phase is an
/// iterative worklist, so the pass is non-recursive and collects cycles with
/// no external root. Returns the encoded Null value, matching builtins that
/// return no value.
#[no_mangle]
pub extern "C" fn press_gc_tidy() -> i64 {
    #[cfg(not(loom))]
    {
        let _guard = heap_lock().write().unwrap_or_else(|e| e.into_inner());
        ALLOCS_SINCE_COLLECT.store(0, Ordering::Relaxed);
        collect_cycles_locked();
    }
    crate::value::encode(crate::value::TAG_NULL, 0) as i64
}

#[cfg(test)]
mod tests;
