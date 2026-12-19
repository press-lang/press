//! Registry gate for the backend languages: each one must point at a real
//! runtime shim crate under `src/backends/`, not at the fallback WASM
//! frontend.

use press::ecosystem::{environment_languages, LanguageDef};
use std::path::Path;

fn language(key: &str) -> LanguageDef {
    environment_languages()
        .into_iter()
        .find(|l| l.key == key)
        .unwrap_or_else(|| panic!("missing ecosystem `{}`", key))
}

#[test]
fn backend_languages_use_real_native_shims() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for key in [
        "lua",
        "python",
        "ruby",
        "javascript",
        "typescript",
        "java",
        "kotlin",
        "worker",
    ] {
        let def = language(key);
        assert_eq!(
            def.shim_lang.as_deref(),
            Some("rust"),
            "{} must use a real Rust shim, not the fallback frontend",
            key
        );
        assert!(
            def.frontend.is_none(),
            "{} must not use a build-time fallback frontend",
            key
        );
        let src = def
            .shim_src
            .as_deref()
            .unwrap_or_else(|| panic!("{} has no shim_src", key));
        assert!(
            root.join(src).join("Cargo.toml").is_file(),
            "{} shim source `{}` has no Cargo.toml",
            key,
            src
        );
        assert!(def.shim.is_some(), "{} has no shim library name", key);
        assert!(
            matches!(def.thread_class(), "serialized" | "none" | "free"),
            "{} has an unknown thread class",
            key
        );
    }
}
