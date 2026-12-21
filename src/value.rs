// NaN-boxed value representation.
//
// press_val = u64. A number is the f64 bit pattern inline; everything else is
// a quiet NaN with a 4-bit tag in bits 48..51 and a 48-bit payload. This is the
// ABI that crosses every press function call and (in later phases) every
// foreign call, so it must stay in sync with `src/codegen.rs`.

pub const TAG_NULL: u64 = 0x0001;
pub const TAG_BOOL_FALSE: u64 = 0x0002;
pub const TAG_BOOL_TRUE: u64 = 0x0003;
pub const TAG_STR: u64 = 0x0004;
pub const TAG_ARRAY: u64 = 0x0005;
/// Keyed object (JSON object): payload layout is `[count: i64]` followed by
/// `count` pairs of `[key: press_val][value: press_val]`. Keys are strings.
/// Shares the otherwise unused foreign tag slot (the NaN-box format has no
/// spare fourth tag bit).
pub const TAG_OBJECT: u64 = 0x0006;
pub const TAG_FOREIGN: u64 = 0x0006;
pub const TAG_CELL: u64 = 0x0007;
/// Foreign-call failure. The payload is a pointer to a NUL-terminated message
/// (or 0 when the shim did not supply one). Errors are values, not unwinds.
/// Tags are stored offset by 8, so logical tag 0 occupies raw tag bits 8 —
/// the only free slot that does not collide with the canonical-NaN pattern.
pub const TAG_ERROR: u64 = 0x0000;

/// Top 13 bits of a quiet NaN. Any value with these bits set is *not* a number.
pub const NAN_MASK: u64 = 0x7FF8_0000_0000_0000;
/// The 4-bit tag lives just below the quiet-NaN bits.
pub const TAG_MASK: u64 = 0x000F_0000_0000_0000;
pub const PAYLOAD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// The single canonical NaN. Real NaNs are folded to this on construction so
/// they cannot be mistaken for a tagged value.
pub const CANONICAL_NAN: u64 = NAN_MASK;

/// ARC object header (plan §20.1): 16 bytes immediately before the payload
/// pointer carried in a press_val. Field offsets within the header:
/// `strong: u32 @0`, `weak: u32 @4`, `kind: u16 @8`, `flags: u16 @10`,
/// `aux: u32 @12` (allocation size in 16-byte units).
pub const ARC_HEADER_SIZE: usize = 16;
/// `flags` bit 0: block lives in `.rodata`; retain/release never write it.
pub const ARC_FLAG_IMMORTAL: u16 = 0x0001;
/// `flags` bit 1: debug builds only — a freed block (§20.5).
pub const ARC_FLAG_POISONED: u16 = 0x0002;

#[inline]
pub fn is_number(v: u64) -> bool {
    v & NAN_MASK != NAN_MASK
}

#[inline]
pub fn number(n: f64) -> u64 {
    if n.is_nan() {
        CANONICAL_NAN
    } else {
        n.to_bits()
    }
}

#[inline]
pub fn as_number(v: u64) -> f64 {
    f64::from_bits(v)
}

/// Tag of a boxed value. For a number this is meaningless (it returns 0).
#[inline]
pub fn tag_of(v: u64) -> u64 {
    (((v & TAG_MASK) >> 48).wrapping_sub(8)) & 0x000F
}

#[inline]
pub fn payload_of(v: u64) -> u64 {
    v & PAYLOAD_MASK
}

/// Encode a tag and payload. Tags are stored offset by 8 so that the lowest
/// tag (1) does not produce the canonical NaN bit pattern.
#[inline]
pub fn encode(tag: u64, payload: u64) -> u64 {
    NAN_MASK | (((tag + 8) & 0x000F) << 48) | (payload & PAYLOAD_MASK)
}

/// True for tags that carry no payload (null and booleans).
#[inline]
pub fn is_immediate(v: u64) -> bool {
    !is_number(v) && payload_of(v) == 0
}

/// Convert a pointer to a 48-bit payload. Returns None on targets where the
/// assumption does not hold (32-bit is fine; 5-level paging extremes are not).
#[inline]
pub fn pointer_payload(ptr: usize) -> Option<u64> {
    let bits = ptr as u64;
    if bits & !PAYLOAD_MASK == 0 {
        Some(bits)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_roundtrip() {
        for n in [
            0.0,
            -0.0,
            1.0,
            -1.0,
            1e308,
            f64::MIN,
            f64::MAX,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE,
            5e-324, // smallest denormal
        ] {
            let bits = number(n);
            assert!(is_number(bits), "n={}", n);
            assert_eq!(as_number(bits).to_bits(), n.to_bits(), "n={}", n);
        }
        assert_eq!(number(-0.0), (-0.0f64).to_bits());
        assert_ne!(number(-0.0), number(0.0));
    }

    #[test]
    fn real_nan_is_canonicalized() {
        assert_eq!(number(f64::NAN), CANONICAL_NAN);
        assert!(!is_number(CANONICAL_NAN));
        assert_eq!(number(-f64::NAN), CANONICAL_NAN);
    }

    #[test]
    fn tags_roundtrip() {
        for tag in [
            TAG_NULL,
            TAG_BOOL_FALSE,
            TAG_BOOL_TRUE,
            TAG_STR,
            TAG_ARRAY,
            TAG_FOREIGN,
            TAG_CELL,
            TAG_ERROR,
        ] {
            let v = encode(tag, 0x1234_5678_9ABC);
            assert!(!is_number(v), "tag={}", tag);
            assert_eq!(tag_of(v), tag);
            assert_eq!(payload_of(v), 0x1234_5678_9ABC);
        }
    }

    #[test]
    fn immediates_have_no_payload() {
        assert!(is_immediate(encode(TAG_NULL, 0)));
        assert!(is_immediate(encode(TAG_BOOL_TRUE, 0)));
        assert!(!is_immediate(encode(TAG_STR, 0x1000)));
        assert!(!is_immediate(number(42.0)));
    }

    #[test]
    fn pointer_payload_fits_48_bits() {
        assert_eq!(pointer_payload(0x1234_5678), Some(0x1234_5678));
        #[cfg(target_pointer_width = "64")]
        assert_eq!(pointer_payload(0x1234_5678_9ABC), Some(0x1234_5678_9ABC));
        // A 32-bit pointer always fits in the 48-bit payload.
        if usize::BITS > 48 {
            assert_eq!(pointer_payload(usize::MAX), None);
        } else {
            assert_eq!(pointer_payload(usize::MAX), Some(usize::MAX as u64));
        }
    }
}
