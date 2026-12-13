//! Import every language: the test walks the whole registry (primary keys and
//! aliases) and checks that each one can be stolen through the same path a
//! real project takes — registry lookup, parser, name resolution, `rho` scan,
//! and LLVM codegen.
//!
//! This is the guard against a new `ecosystems/*.toml` file being added
//! without being embedded in `environment_languages()`: the compiled registry
//! and the on-disk registry must agree exactly.

use inkwell::context::Context;
use press::codegen::Codegen;
use press::ecosystem::{
    environment_languages, parse_registry_toml, resolve_language_in, LanguageDef,
};
use press::rho_scan::collect_steals_from_text;
use press::{parse_expr, Expr};
use std::collections::{BTreeMap, BTreeSet};

fn ecosystem_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ecosystems")
}

/// Every `ecosystems/*.toml` on disk, parsed and ordered by key.
fn on_disk_registry() -> BTreeMap<String, LanguageDef> {
    let dir = ecosystem_dir();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {}", dir.display(), e))
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no ecosystems/*.toml files found");

    let mut out = BTreeMap::new();
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        let def =
            parse_registry_toml(&text).unwrap_or_else(|e| panic!("{}: {}", path.display(), e));
        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
        assert_eq!(
            def.key,
            stem,
            "{} declares key `{}`; the file name is the key",
            path.display(),
            def.key
        );
        assert!(!def.name.trim().is_empty(), "{} has an empty name", stem);
        assert!(
            out.insert(def.key.clone(), def).is_none(),
            "duplicate ecosystem key in {}",
            stem
        );
    }
    out
}

/// Primary key plus every alias, mapped back to the canonical key.
fn spellings() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for lang in environment_languages() {
        out.push((lang.key.clone(), lang.key.clone()));
        for alias in &lang.aliases {
            out.push((alias.clone(), lang.key.clone()));
        }
    }
    out.sort();
    out
}

#[test]
fn every_ecosystem_file_is_embedded() {
    let disk = on_disk_registry();
    let mut embedded: BTreeMap<String, LanguageDef> = environment_languages()
        .into_iter()
        .map(|l| (l.key.clone(), l))
        .collect();

    let disk_keys: Vec<_> = disk.keys().cloned().collect();
    let mut embedded_keys: Vec<_> = embedded.keys().cloned().collect();
    embedded_keys.sort();
    assert_eq!(
        embedded_keys, disk_keys,
        "compiled registry and ecosystems/*.toml disagree; add missing files to \
         environment_languages() in src/ecosystem.rs"
    );

    // Field-level drift between the embedded copy and the file it came from.
    for (key, from_file) in &disk {
        let from_build = embedded.remove(key).expect("checked above");
        assert_eq!(from_build.name, from_file.name, "{}: name drift", key);
        assert_eq!(
            from_build.aliases, from_file.aliases,
            "{}: alias drift",
            key
        );
        assert_eq!(from_build.shim, from_file.shim, "{}: shim drift", key);
        assert_eq!(
            from_build.shim_src, from_file.shim_src,
            "{}: shim_src drift",
            key
        );
        assert_eq!(
            from_build.install_command_template, from_file.install_command_template,
            "{}: install drift",
            key
        );
        assert_eq!(
            from_build.backend, from_file.backend,
            "{}: backend drift",
            key
        );
        assert_eq!(
            from_build.shim_lang, from_file.shim_lang,
            "{}: shim_lang drift (§18.4)",
            key
        );
        assert_eq!(
            from_build.threadsafe, from_file.threadsafe,
            "{}: threadsafe drift (§3.4)",
            key
        );
        assert_eq!(
            from_build.thread_class(),
            from_file.thread_class(),
            "{}: thread_class drift",
            key
        );
    }
}

#[test]
fn every_language_import_parses_and_resolves() {
    let registry = environment_languages();
    for (spelling, canonical) in spellings() {
        let source = format!("steal( lib @ {} )", spelling);
        let (expr, end) = parse_expr(&source, 0)
            .unwrap_or_else(|e| panic!("`{}` failed to parse: {}", source, e));
        assert!(
            source[end..].trim().is_empty(),
            "{}: trailing input",
            source
        );
        match &expr {
            Expr::Steal {
                library,
                language,
                alias,
                command,
            } => {
                assert_eq!(library, "lib", "{}", spelling);
                assert_eq!(language, &spelling, "{}", spelling);
                assert_eq!(alias, &None, "{}", spelling);
                assert_eq!(command, &None, "{}", spelling);
            }
            other => panic!("{}: unexpected AST {:?}", spelling, other),
        }

        let def = resolve_language_in(&registry, &spelling)
            .unwrap_or_else(|e| panic!("{} did not resolve: {}", spelling, e));
        assert_eq!(
            def.key, canonical,
            "{} resolved to the wrong language",
            spelling
        );

        // `use()` takes the same language slot.
        let use_source = format!("use( lib @ {} )", spelling);
        let (use_expr, end) = parse_expr(&use_source, 0)
            .unwrap_or_else(|e| panic!("`{}` failed to parse: {}", use_source, e));
        assert!(use_source[end..].trim().is_empty());
        match use_expr {
            Expr::Use { library, language } => {
                assert_eq!(library, "lib", "{}", spelling);
                assert_eq!(language, spelling, "{}", spelling);
            }
            other => panic!("{}: unexpected use AST {:?}", spelling, other),
        }
    }
}

#[test]
fn every_language_import_is_scanned_by_rho() {
    for (spelling, canonical) in spellings() {
        let source = format!("steal( lib @ {} )\n", spelling);
        let entries = collect_steals_from_text(&source)
            .unwrap_or_else(|e| panic!("rho scan failed for {}: {}", spelling, e));
        assert_eq!(entries.len(), 1, "{} was not scanned", spelling);
        assert_eq!(entries[0].language, spelling, "{}", spelling);
        assert_eq!(entries[0].library, "lib", "{}", spelling);
        assert!(
            !entries[0].language.is_empty()
                && resolve_language_in(&environment_languages(), &entries[0].language)
                    .map(|d| d.key == canonical)
                    .unwrap_or(false),
            "{}: scanned language did not resolve",
            spelling
        );
    }
}

fn sanitize(key: &str) -> String {
    key.chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect()
}

#[test]
fn every_language_import_lowers_to_a_foreign_call() {
    for (spelling, _canonical) in spellings() {
        let source = format!("steal( lib @ {} )\nlib_probe(1)\n", spelling);
        let ctx = Context::create();
        let mut cg = Codegen::new(&ctx);
        cg.compile_entry(&source)
            .unwrap_or_else(|e| panic!("{} failed to compile: {}", spelling, e));
        let ir = cg.module().print_to_string().to_string();

        assert!(
            ir.contains("call i64 @press_foreign"),
            "{}: no foreign call in IR:\n{}",
            spelling,
            ir
        );
        // `language#function` becomes a per-callsite cache global, sanitized.
        let cache = format!("fcache_{}_lib_probe", sanitize(&spelling));
        assert!(
            ir.contains(&cache),
            "{}: missing cache slot `{}` in IR:\n{}",
            spelling,
            cache,
            ir
        );
        // The language name is passed to the ABI, not just used at compile
        // time: codegen emits it as a string constant.
        assert!(
            ir.contains(&format!("c\"{}\\00\"", spelling)),
            "{}: language not embedded in IR:\n{}",
            spelling,
            ir
        );
    }
}

#[test]
fn imports_of_many_languages_coexist_in_one_module() {
    // A project may steal several ecosystems at once; resolution must keep
    // each call bound to the language it was stolen from.
    // Without index data every steal claims every bare name, so each call
    // carries its explicit `@language` suffix to stay unambiguous.
    let mut source = String::new();
    let mut seen = BTreeSet::new();
    for lang in environment_languages() {
        if seen.insert(lang.key.clone()) {
            source.push_str(&format!(
                "steal( lib_{} @ {} )\n",
                sanitize(&lang.key),
                lang.key
            ));
            source.push_str(&format!("probe(1)@{}\n", lang.key));
        }
    }

    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry(&source)
        .unwrap_or_else(|e| panic!("mixed-language import failed: {}", e));
    let ir = cg.module().print_to_string().to_string();
    for lang in environment_languages() {
        let cache = format!("fcache_{}_probe", sanitize(&lang.key));
        assert!(
            ir.contains(&cache),
            "missing mixed-language call for {}:\n{}",
            lang.key,
            ir
        );
    }
}
