//! Stable foreign-function ABI (Part 6, step 2).
//!
//! v1 FREEZE (plan §3.0): this module together with src/press_shim.h and
//! src/value.rs is the frozen v1 contract. Any change requires a versioned v2
//! proposal with conformance tests (plan D1).
//!
//! This module is the Rust-side statement of the C ABI every shim implements,
//! plus the compile-time shim table that `Codegen` bakes into each generated
//! module. The header shipped with the shims mirrors it exactly:
//! `src/press_shim.h`.
//!
//! ```c
//! typedef uint64_t press_val;  /* NaN-boxed: f64 inline, else tag+payload */
//! typedef enum { PRESS_OK = 0, PRESS_ERR = 1, PRESS_THROW = 2 } press_status;
//!
//! /* `out` always receives a press_val; on failure it may hold TAG_ERROR. */
//! typedef press_status (*press_fn)(const press_val *args, uint32_t argc,
//!                                  press_val *out);
//!
//! typedef struct {
//!   const char *name;
//!   press_fn fn;
//! } press_fn_entry;
//!
//! typedef struct {
//!   const char *language;
//!   uint32_t nfns;
//!   const press_fn_entry *fns;       /* searched at resolve time */
//!   press_status (*init)(void);      /* idempotent; called on first resolve */
//!   void (*fini)(void);              /* process-lifetime; usually a no-op */
//! } press_shim;
//!
//! press_shim *press_shim_<lang>(void);   /* the only symbol a shim exports */
//! ```
//!
//! Rules every shim follows:
//! - One runtime per family per process; no per-call spawn ever.
//! - Every entry point catches its language's exceptions and returns a
//!   `press_status`. A guest traceback must never become a host segfault.
//! - `press_val` is `Copy`; handles remain valid for the process lifetime
//!   (Part 5 decision: no collector yet).
//! - Each shim is built with `-fvisibility=hidden`; only `press_shim_<lang>`
//!   stays visible. `objcopy --localize-hidden` localizes the rest, so two
//!   ecosystems can both define `parse` without colliding.
//!
//! Codegen emits `extern_weak` declarations of every registered shim getter
//! and a private constant table of `{language, getter}` pairs. A binary with
//! no shim linked resolves those getters to null at link time; its foreign
//! calls become a `TAG_ERROR` value instead of a link failure or a crash.

use crate::ecosystem;

/// A press value on the wire: inline f64 bits, or NaN-boxed tag + payload.
/// Must stay in sync with `src/value.rs` and `src/codegen.rs`.
pub type PressVal = u64;

/// Outcome of one foreign call. Guests map their exceptions onto this;
/// the host never sees a guest-language unwind.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok = 0,
    Err = 1,
    Throw = 2,
}

/// One function exported by a shim: name plus entry point.
#[derive(Debug, Clone, Copy)]
pub struct FnEntry {
    pub name: &'static str,
}

/// Descriptor for one language shim.
#[derive(Debug, Clone, Copy)]
pub struct Shim {
    pub language: &'static str,
    pub fns: &'static [FnEntry],
}

/// Sentinel in a per-callsite cache slot meaning "not yet resolved".
pub const CACHE_EMPTY: u64 = 0;
/// Sentinel meaning "resolved once, no matching shim/function". Avoids
/// repeating failed resolution on every call.
pub const CACHE_MISSING: u64 = 1;

/// A compile-time shim binding: language key (or alias) to getter symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimSpec {
    pub language: String,
    pub getter: String,
}

/// Derive the single exported getter symbol from a registry `shim` filename.
/// `libpress_shim_node.so` -> `press_shim_node`.
pub fn shim_symbol_for(shim_file: &str) -> Option<String> {
    let mut stem = shim_file;
    if let Some(rest) = stem.strip_prefix("lib") {
        stem = rest;
    }
    // Strip `.so` (and an optional ABI suffix such as `.so.1`).
    let stem = stem.split(".so").next().unwrap_or(stem).replace('-', "_");
    if stem.starts_with("press_shim_") && stem.len() > "press_shim_".len() {
        Some(stem)
    } else {
        None
    }
}

/// All language keys/aliases that declare a shim in the registry. Codegen
/// uses this to build the weak getter table; `rho build` uses the same fields
/// to decide which shim objects to compile and link.
pub fn shim_specs() -> Vec<ShimSpec> {
    let mut specs = Vec::new();
    for def in ecosystem::environment_languages() {
        let Some(file) = def.shim.as_deref() else {
            continue;
        };
        let Some(getter) = shim_symbol_for(file) else {
            continue;
        };
        for key in std::iter::once(def.key.as_str()).chain(def.aliases.iter().map(String::as_str)) {
            specs.push(ShimSpec {
                language: key.to_string(),
                getter: getter.clone(),
            });
        }
    }
    specs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_codes_match_c_abi() {
        assert_eq!(Status::Ok as u32, 0);
        assert_eq!(Status::Err as u32, 1);
        assert_eq!(Status::Throw as u32, 2);
    }

    /// Parse `#define PRESS_<NAME> <value>` from the shipped header so the
    /// Rust constants and the C header cannot drift apart silently.
    fn header_defines() -> std::collections::HashMap<String, u64> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/press_shim.h");
        let text = std::fs::read_to_string(path).expect("read src/press_shim.h");
        let mut out = std::collections::HashMap::new();
        for line in text.lines() {
            let Some(rest) = line.trim().strip_prefix("#define PRESS_") else {
                continue;
            };
            let mut parts = rest.splitn(2, char::is_whitespace);
            let name = parts.next().unwrap().to_string();
            let body = parts
                .next()
                .unwrap_or("")
                .trim()
                .replace("UINT64_C", "")
                .replace("press_status", "");
            let digits: String = body
                .split(|c: char| !c.is_ascii_hexdigit() && c != 'x' && c != 'X')
                .find(|t| !t.is_empty())
                .unwrap_or("")
                .to_string();
            let value = if let Some(hex) = digits.strip_prefix("0x").or(digits.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).ok()
            } else {
                digits.parse::<u64>().ok()
            };
            if let Some(v) = value {
                out.insert(name, v);
            }
        }
        out
    }

    #[test]
    fn header_constants_match_rust_abi() {
        use crate::value::*;
        let h = header_defines();
        let expect = [
            ("NAN_MASK", NAN_MASK),
            ("TAG_MASK", TAG_MASK),
            ("PAYLOAD_MASK", PAYLOAD_MASK),
            ("TAG_NULL", TAG_NULL),
            ("TAG_BOOL_FALSE", TAG_BOOL_FALSE),
            ("TAG_BOOL_TRUE", TAG_BOOL_TRUE),
            ("TAG_STR", TAG_STR),
            ("TAG_ARRAY", TAG_ARRAY),
            ("TAG_FOREIGN", TAG_FOREIGN),
            ("TAG_CELL", TAG_CELL),
            ("TAG_ERROR", TAG_ERROR),
            ("STATUS_OK", Status::Ok as u64),
            ("STATUS_ERR", Status::Err as u64),
            ("STATUS_THROW", Status::Throw as u64),
        ];
        for (name, want) in expect {
            let got = h
                .get(name)
                .unwrap_or_else(|| panic!("press_shim.h lacks PRESS_{}", name));
            assert_eq!(*got, want, "PRESS_{} disagrees with the Rust ABI", name);
        }
    }

    #[test]
    fn header_tag_encoding_matches_rust() {
        use crate::value::*;
        for tag in [TAG_NULL, TAG_BOOL_TRUE, TAG_STR, TAG_CELL, TAG_ERROR] {
            let boxed = encode(tag, 0x1234);
            assert!(!is_number(boxed));
            assert_eq!(tag_of(boxed), tag);
            assert_eq!(payload_of(boxed), 0x1234);
        }
    }

    #[test]
    fn getter_symbol_from_shim_filename() {
        assert_eq!(
            shim_symbol_for("libpress_shim_node.so"),
            Some("press_shim_node".to_string())
        );
        assert_eq!(
            shim_symbol_for("libpress_shim_my-lang.so.2"),
            Some("press_shim_my_lang".to_string())
        );
        assert_eq!(shim_symbol_for("libnode.so"), None);
    }

    #[test]
    fn registry_declares_the_node_shim() {
        let specs = shim_specs();
        assert!(specs
            .iter()
            .any(|s| s.language == "javascript" && s.getter == "press_shim_node"));
        assert!(specs
            .iter()
            .any(|s| s.language == "js" && s.getter == "press_shim_node"));
    }

    #[test]
    fn python_declares_a_shim_getter() {
        let specs = shim_specs();
        assert!(specs
            .iter()
            .any(|s| s.language == "python" && s.getter == "press_shim_python"));
        assert!(specs
            .iter()
            .any(|s| s.language == "py" && s.getter == "press_shim_python"));
    }

    #[test]
    fn ruby_and_lua_declare_shim_getters() {
        let specs = shim_specs();
        assert!(specs
            .iter()
            .any(|s| s.language == "ruby" && s.getter == "press_shim_ruby"));
        assert!(specs
            .iter()
            .any(|s| s.language == "rb" && s.getter == "press_shim_ruby"));
        assert!(specs
            .iter()
            .any(|s| s.language == "lua" && s.getter == "press_shim_lua"));
        assert!(specs
            .iter()
            .any(|s| s.language == "lua54" && s.getter == "press_shim_lua"));
    }

    #[test]
    fn jvm_aliases_share_one_getter() {
        let specs = shim_specs();
        for language in ["java", "jvm", "kotlin"] {
            assert!(
                specs
                    .iter()
                    .any(|s| s.language == language && s.getter == "press_shim_java"),
                "{} does not map to the shared JVM shim",
                language
            );
        }
    }

    #[test]
    fn wasm_and_worker_declare_shim_getters() {
        let specs = shim_specs();
        assert!(specs
            .iter()
            .any(|s| s.language == "wasm" && s.getter == "press_shim_wasm"));
        assert!(specs
            .iter()
            .any(|s| s.language == "wat" && s.getter == "press_shim_wasm"));
        assert!(specs
            .iter()
            .any(|s| s.language == "worker" && s.getter == "press_shim_worker"));
        assert!(specs
            .iter()
            .any(|s| s.language == "any" && s.getter == "press_shim_worker"));
        assert!(specs
            .iter()
            .any(|s| s.language == "fallback" && s.getter == "press_shim_worker"));
    }
}
