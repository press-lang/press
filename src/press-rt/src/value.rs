//! press_val encoding: mirrors press/src/value.rs.

pub type press_val = u64;
pub type press_u32 = u32;

pub(crate) const TAG_ERROR: u64 = 0;
pub(crate) const TAG_NULL: u64 = 1;
pub(crate) const TAG_BOOL_FALSE: u64 = 2;
pub(crate) const TAG_BOOL_TRUE: u64 = 3;
pub(crate) const TAG_STR: u64 = 4;
pub(crate) const TAG_ARRAY: u64 = 5;
pub(crate) const TAG_OBJECT: u64 = 6;

pub(crate) const NAN_MASK: u64 = 0x7ff8_0000_0000_0000;
const TAG_MASK: u64 = 0x000f_0000_0000_0000;
pub(crate) const PAYLOAD_MASK: u64 = 0x0000_ffff_ffff_ffff;
pub(crate) const CANONICAL_NAN: u64 = 0x7ff8_0000_0000_0000;

pub(crate) fn encode(tag: u64, payload: u64) -> press_val {
    NAN_MASK | (((tag + 8) & 0xf) << 48) | (payload & PAYLOAD_MASK)
}
pub(crate) fn is_number(v: press_val) -> bool {
    v & NAN_MASK != NAN_MASK
}
pub(crate) fn tag_of(v: press_val) -> u64 {
    (((v & TAG_MASK) >> 48).wrapping_sub(8)) & 0xf
}
pub(crate) fn payload_of(v: press_val) -> u64 {
    v & PAYLOAD_MASK
}

// ---------------------------------------------------------------------------
// Errors (host-generated errors carry the `plugin <tag>: ` prefix)
// ---------------------------------------------------------------------------

pub(crate) fn error_value(message: &str) -> press_val {
    let mut copy = message.as_bytes().to_vec();
    copy.push(0);
    let leaked = Box::leak(copy.into_boxed_slice());
    encode(TAG_ERROR, leaked.as_ptr() as u64)
}

pub(crate) fn tagged_error(tag: Option<&str>, detail: &str) -> press_val {
    match tag {
        Some(t) => error_value(&format!("plugin {t}: {detail}")),
        None => error_value(detail),
    }
}
