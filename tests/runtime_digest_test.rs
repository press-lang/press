#![cfg(unix)]
//! Pinned guest runtime digest gate (M5).
//!
//! Every embedded runtime archive must match the version and SHA-256 recorded
//! in `docs/RUNTIME-DIGESTS.md`. This keeps builds reproducible and makes any
//! runtime archive change an explicit, reviewed pin update.

use press::runtime::sha256_file;
use std::path::PathBuf;

fn checkout() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn assert_pin(relative_archive: &str, expected_sha: &str, version_file: Option<(&str, &str)>) {
    let path = checkout().join(relative_archive);
    assert!(path.is_file(), "missing runtime archive {}", path.display());
    let actual = sha256_file(&path).expect("hash runtime archive");
    assert_eq!(
        actual, expected_sha,
        "digest mismatch for {}: update docs/RUNTIME-DIGESTS.md when rebuilding a runtime",
        relative_archive
    );
    if let Some((version_relative, expected_version)) = version_file {
        let version_path = checkout().join(version_relative);
        let text = std::fs::read_to_string(&version_path).expect("read version file");
        assert!(
            text.contains(expected_version),
            "{} should record {}: {}",
            version_relative,
            expected_version,
            text
        );
    }
}

#[test]
fn embedded_runtime_archives_match_pinned_digests() {
    assert_pin(
        "src/backends/quickjs/libpress_qjs_rt.a",
        "ef7c287a620141e451f1775c598f283b26e5d1f6ac974aa3e0a48e95b221b637",
        Some(("src/backends/quickjs/QUICKJS-VERSION", "2024-01-13")),
    );
    assert_pin(
        "src/backends/lua/libpress_lua_rt.a",
        "d422cba896afc43d058227f98b49f11a9f60e44012ad73ed73b58a45e4c437ad",
        None,
    );
    assert_pin(
        "src/backends/ruby/libpress_ruby_rt.a",
        "33f8b1a4400c007d9ef23fb4b1322ad062b7940d2cdcbb000ae3b764fe79e0be",
        Some(("src/backends/ruby/MRUBY-VERSION", "3.3.0")),
    );
    assert_pin(
        "src/backends/python/libpress_python_rt.a",
        "aab908bff7dd4beb3df1a30fe7409ea3608c4401ab31e4568ac6db983b7c0621",
        Some(("src/backends/python/PYTHON-VERSION", "3.13.11")),
    );
    assert_pin(
        "src/backends/php/libpress_php_rt.a",
        "48c73215167196cf2d715ff90d27c511e9e8ed6ce8c41f1fc44847e85a3e5bab",
        Some(("src/backends/php/PHP-VERSION", "8.2.6")),
    );
}

#[test]
fn runtime_digest_doc_lists_every_embedded_archive() {
    let doc = std::fs::read_to_string(checkout().join("docs/RUNTIME-DIGESTS.md"))
        .expect("read docs/RUNTIME-DIGESTS.md");
    for archive in [
        "src/backends/quickjs/libpress_qjs_rt.a",
        "src/backends/lua/libpress_lua_rt.a",
        "src/backends/ruby/libpress_ruby_rt.a",
        "src/backends/python/libpress_python_rt.a",
        "src/backends/php/libpress_php_rt.a",
    ] {
        assert!(doc.contains(archive), "doc missing archive {}", archive);
    }
}

#[test]
fn vendored_teavm_jars_match_pinned_manifest() {
    let dir = checkout().join("src/backends/java/teavm");
    let manifest = std::fs::read_to_string(dir.join("SHA256SUMS"))
        .expect("read src/backends/java/teavm/SHA256SUMS");
    let mut count = 0;
    for line in manifest.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (expected, file) = line.split_once("  ").expect("manifest line");
        let actual = sha256_file(&dir.join("jars").join(file)).expect("hash TeaVM jar");
        assert_eq!(
            actual, expected,
            "TeaVM jar digest mismatch for {}: update SHA256SUMS and docs/RUNTIME-DIGESTS.md",
            file
        );
        count += 1;
    }
    assert!(count >= 30, "expected the full TeaVM 0.10.0 jar set, got {count}");
}
