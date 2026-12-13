//! press_val / press_status ABI (src/press_shim.h ≡ src/abi.rs).

use std::ffi::{c_char, CString};

pub type press_val = u64;
pub type press_status = u32;

pub const PRESS_STATUS_OK: press_status = 0;
pub const PRESS_STATUS_ERR: press_status = 1;
pub const PRESS_STATUS_THROW: press_status = 2;

pub(crate) const PRESS_NAN_MASK: u64 = 0x7ff8_0000_0000_0000;
pub(crate) const PRESS_TAG_MASK: u64 = 0x000f_0000_0000_0000;
pub(crate) const PRESS_PAYLOAD_MASK: u64 = 0x0000_ffff_ffff_ffff;

pub(crate) const TAG_ERROR: u64 = 0;
pub(crate) const TAG_NULL: u64 = 1;
pub(crate) const TAG_BOOL_FALSE: u64 = 2;
pub(crate) const TAG_BOOL_TRUE: u64 = 3;
pub(crate) const TAG_STR: u64 = 4;
pub(crate) const TAG_FOREIGN: u64 = 6;

pub(crate) fn press_is_number(v: press_val) -> bool {
    v & PRESS_NAN_MASK != PRESS_NAN_MASK
}

pub(crate) fn press_number(d: f64) -> press_val {
    let bits = d.to_bits();
    if bits & PRESS_NAN_MASK == PRESS_NAN_MASK {
        return PRESS_NAN_MASK;
    }
    bits
}

pub(crate) fn press_as_number(v: press_val) -> f64 {
    f64::from_bits(v)
}

pub(crate) fn press_tag(v: press_val) -> u64 {
    (((v & PRESS_TAG_MASK) >> 48) - 8) & 0xf
}

pub(crate) fn press_payload(v: press_val) -> u64 {
    v & PRESS_PAYLOAD_MASK
}

pub(crate) fn press_tagged(tag: u64, payload: u64) -> press_val {
    PRESS_NAN_MASK | (((tag + 8) & 0xf) << 48) | (payload & PRESS_PAYLOAD_MASK)
}

/// press strings/errors own their bytes for the process lifetime; leak the
/// copy (the C++ shim `strdup`/`malloc`d, for the same reason). Bytes are
/// truncated at the first NUL, matching C string semantics.
pub(crate) fn press_error_value(message: &str) -> press_val {
    let c = CString::new(message).unwrap_or_else(|_| CString::new("unknown foreign error").unwrap());
    press_tagged(TAG_ERROR, c.into_raw() as u64)
}

pub(crate) fn press_string_value(bytes: &[u8]) -> press_val {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let c = CString::new(bytes[..end].to_vec()).unwrap_or_default();
    press_tagged(TAG_STR, c.into_raw() as u64)
}

pub(crate) fn press_string_ptr(v: press_val) -> *const c_char {
    press_payload(v) as *const c_char
}

