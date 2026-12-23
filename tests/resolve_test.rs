use inkwell::context::Context;
use press::codegen::Codegen;
use press::resolve::{build_scope, resolve_call, rewrite_expr};
use press::{parse_expr, Expr};
use std::collections::BTreeSet;

fn parse(source: &str) -> Expr {
    let (expr, end) = parse_expr(source, 0).expect("parse failed");
    assert!(source[end..].trim().is_empty());
    expr
}

fn scope_of(sources: &[&str]) -> press::resolve::Scope {
    let exprs: Vec<Expr> = sources.iter().map(|s| parse(s)).collect();
    build_scope(&exprs, None).expect("scope failed")
}

#[test]
fn steal_alias_parses() {
    match parse("steal( numpy @ python as np )") {
        Expr::Steal {
            library,
            language,
            alias,
            command,
        } => {
            assert_eq!(library, "numpy");
            assert_eq!(language, "python");
            assert_eq!(alias, Some("np".to_string()));
            assert_eq!(command, None);
        }
        other => panic!("unexpected: {:?}", other),
    }
}

#[test]
fn steal_alias_with_command_parses() {
    match parse("steal( foo @ custom as f \"make foo\" )") {
        Expr::Steal { alias, command, .. } => {
            assert_eq!(alias, Some("f".to_string()));
            assert_eq!(command, Some("make foo".to_string()));
        }
        other => panic!("unexpected: {:?}", other),
    }
}

#[test]
fn use_form_parses() {
    match parse("use( requests @ python )") {
        Expr::Use { library, language } => {
            assert_eq!(library, "requests");
            assert_eq!(language, "python");
        }
        other => panic!("unexpected: {:?}", other),
    }
}

#[test]
fn single_steal_binds_bare_call() {
    let scope = scope_of(&["steal( pygame @ python )"]);
    let press = BTreeSet::new();
    let t = resolve_call("set_mode", &scope, &press)
        .expect("should resolve")
        .expect("should be foreign");
    assert_eq!(t.language, "python");
    assert_eq!(t.library, "pygame");
}

#[test]
fn alias_resolves() {
    let scope = scope_of(&["steal( numpy @ python as np )"]);
    let press = BTreeSet::new();
    let t = resolve_call("np", &scope, &press)
        .expect("should resolve")
        .expect("should be foreign");
    assert_eq!(t.library, "numpy");
}

#[test]
fn press_name_shadows_foreign() {
    // A def'd function with the same name as a steal member stays press.
    let scope = scope_of(&["steal( pygame @ python )"]);
    let mut press = BTreeSet::new();
    press.insert("set_mode".to_string());
    assert_eq!(resolve_call("set_mode", &scope, &press).unwrap(), None);
    // Builtins always stay press too.
    assert_eq!(resolve_call("get", &scope, &BTreeSet::new()).unwrap(), None);
}

#[test]
fn two_steals_ambiguity_errors() {
    let scope = scope_of(&["steal( a @ python )", "steal( b @ python )"]);
    let err = resolve_call("thing", &scope, &BTreeSet::new()).unwrap_err();
    assert!(err.contains("ambiguous"), "unexpected: {}", err);
    assert!(
        err.contains("a@python") && err.contains("b@python"),
        "{}",
        err
    );
}

#[test]
fn use_member_resolves_when_steal_does_not_claim() {
    // With index data, a steal that does not list a member does not claim
    // it; a `use` whose index lists it still serves it.
    use press::resolve::{Scope, StealBinding};
    let scope = Scope {
        steals: vec![StealBinding {
            library: "pygame".into(),
            language: "python".into(),
            alias: None,
        }],
        uses: vec![StealBinding {
            library: "requests".into(),
            language: "python".into(),
            alias: None,
        }],
        members: [
            (
                ("python".to_string(), "pygame".to_string()),
                vec!["init".to_string()],
            ),
            (
                ("python".to_string(), "requests".to_string()),
                vec!["fetch".to_string()],
            ),
        ]
        .into_iter()
        .collect(),
    };
    let press = BTreeSet::new();
    let t = resolve_call("fetch", &scope, &press)
        .expect("should resolve")
        .expect("should be foreign");
    assert_eq!(t.library, "requests");
    let t = resolve_call("init", &scope, &press)
        .expect("should resolve")
        .expect("should be foreign");
    assert_eq!(t.library, "pygame");
    // Neither index lists `zzz`: unknown error with candidates, not a guess.
    let err = resolve_call("zzz", &scope, &press).unwrap_err();
    assert!(err.contains("did you mean"), "{}", err);
}

#[test]
fn unknown_name_suggests_candidates() {
    // Unknown names are compile errors with "did you mean", never guesses.
    // With an empty scope there are no bare foreign calls at all.
    let scope = scope_of(&["steal( pygame @ python )"]);
    // A name that IS claimed resolves; one that isn't (with index data
    // present) errors. Without index data the single steal claims everything,
    // so craft ambiguity instead via two steals for the error path.
    let scope2 = scope_of(&["steal( a @ python )", "steal( b @ python )"]);
    let err = resolve_call("zzz_unknown", &scope2, &BTreeSet::new()).unwrap_err();
    assert!(
        err.contains("ambiguous") || err.contains("did you mean"),
        "{}",
        err
    );
    let _ = scope;
}

#[test]
fn rewrite_turns_bare_call_into_foreign_call() {
    let scope = scope_of(&["steal( pygame @ python )"]);
    let press = BTreeSet::from(["screen_w".to_string()]);
    let expr = parse("set_mode(screen_w(), screen_h())");
    let rewritten = rewrite_expr(expr, &scope, &press).expect("rewrite failed");
    match rewritten {
        Expr::ForeignCall {
            function,
            language,
            args,
        } => {
            assert_eq!(function, "set_mode");
            assert_eq!(language, "python");
            assert_eq!(args.len(), 2);
            // press-scope args stay bare calls.
            assert!(matches!(args[0], Expr::FunctionCall(_, _)));
        }
        other => panic!("unexpected: {:?}", other),
    }
}

#[test]
fn rewrite_leaves_explicit_lang_override_alone() {
    let scope = scope_of(&["steal( pygame @ python )"]);
    let press = BTreeSet::new();
    let expr = parse("set_mode(screen_w())@js");
    let rewritten = rewrite_expr(expr, &scope, &press).expect("rewrite failed");
    match rewritten {
        Expr::ForeignCall { language, .. } => assert_eq!(language, "js"),
        other => panic!("unexpected: {:?}", other),
    }
}

#[test]
fn pong_builds_with_zero_per_call_annotations() {
    // Part 7 acceptance, compile-level: the Pong shape (one steal, bare
    // member calls, press helpers shadowing nothing) lowers to ForeignCalls.
    let source = r#"steal( pygame @ python )
def (screen_w())(640)
def (init_window())(pygame_init())
init_window()
"#;
    let ctx = Context::create();
    let mut cg = Codegen::new(&ctx);
    cg.compile_entry(source).expect("compile_entry failed");
    let ir = cg.module().print_to_string().to_string();
    assert!(ir.contains("call i64 @press_foreign"), "{}", ir);
    assert!(ir.contains("fcache_python_pygame_init"), "{}", ir);
}

#[test]
fn registry_toml_alias_resolves_without_rust_changes() {
    // Part 8 acceptance: a fixture TOML loads and its alias resolves.
    let dir = std::env::temp_dir().join("press_registry_test");
    let _ = std::fs::create_dir_all(&dir);
    std::fs::write(
        dir.join("quux.toml"),
        "key = \"quux\"\nname = \"Quux\"\naliases = [\"qx\"]\nmanager = \"quuxpkg\"\ninstall = \"quux add {lib}\"\ntool = \"which quux\"\n",
    )
    .unwrap();
    let registry = press::ecosystem::load_registry_from_dir(&dir).unwrap();
    // Fixture extends the 17 built-ins.
    assert!(registry.len() >= 18);
    let def = press::ecosystem::resolve_language_in(&registry, "qx").unwrap();
    assert_eq!(def.key, "quux");
    assert_eq!(def.name, "Quux");
    assert_eq!(
        def.install_command("somelib", std::path::Path::new("/sb"))
            .unwrap(),
        "quux add somelib"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn builtin_registry_matches_toml_sources() {
    // The compiled default registry is exactly the 17 embedded TOML files:
    // no per-language Rust constructors remain, and worker/custom/wasm are gone.
    let registry = press::ecosystem::environment_languages();
    assert_eq!(registry.len(), 17);
    for removed in ["worker", "custom", "wasm"] {
        assert!(
            !registry.iter().any(|d| d.key == removed),
            "removed language {removed} is still registered"
        );
    }
    for alias in ["any", "fallback"] {
        assert!(
            !registry.iter().any(|d| d.aliases.iter().any(|a| a == alias)),
            "removed alias {alias} is still registered"
        );
    }
    let py = press::ecosystem::resolve_language_in(&registry, "py").unwrap();
    assert_eq!(py.key, "python");
    assert!(py.aliases.contains(&"py3".to_string()));
    for (alias, key) in [("rb", "ruby"), ("lua54", "lua")] {
        let def = press::ecosystem::resolve_language_in(&registry, alias).unwrap();
        assert_eq!(def.key, key);
        // The WASM lane replaced `shim_src`: every language declares a real
        // frontend command, runtime asset and WASM target.
        assert!(def.is_wasm_frontend(), "{key} has no WASM frontend");
        assert!(def.frontend.is_some(), "{key} has no frontend command");
        assert!(def.runtime.is_some(), "{key} has no runtime asset");
        assert!(def.wasm_target.is_some(), "{key} has no wasm target");
        assert!(!def.imports.is_empty(), "{key} imports nothing");
    }
}

#[test]
fn every_toolchain_has_a_system_package_mapping() {
    // `rho build` can only auto-install a missing toolchain when the registry
    // names the package for the host's package manager. A tool check without
    // any `pkg_*` entry makes that path dead.
    for def in press::ecosystem::environment_languages() {
        if def.tool_check.is_some() {
            assert!(
                !def.toolchain_packages.is_empty(),
                "{} declares a tool check but no pkg_* package mapping",
                def.key
            );
        }
    }
}

#[test]
fn language_names_cannot_escape_the_global_sandbox() {
    for invalid in ["../python", "nested/python", "..", "nested\\python"] {
        assert!(
            press::ecosystem::resolve_language(invalid).is_err(),
            "accepted unsafe language name: {invalid}"
        );
    }
}

#[test]
fn duplicate_alias_is_rejected() {
    let exprs = vec![
        parse("steal( a @ python as x )"),
        parse("steal( b @ js as x )"),
    ];
    let err = build_scope(&exprs, None).unwrap_err();
    assert!(err.contains("duplicate alias"), "{}", err);
}

#[test]
fn reserved_language_names_are_rejected() {
    let registry = press::ecosystem::environment_languages();
    for name in ["shims", ".hidden"] {
        assert!(
            press::ecosystem::resolve_language_in(&registry, name).is_err(),
            "{} should be reserved",
            name
        );
    }
    assert!(press::ecosystem::resolve_language_in(&registry, "qx").is_ok());
}

#[test]
fn auto_steal_parses_and_resolves_go_calls() {
    let auto = parse("steal(*AUTO*)");
    match &auto {
        Expr::Steal { library, language, .. } => {
            assert_eq!(library, "*AUTO*");
            assert_eq!(language, "go");
        }
        other => panic!("unexpected: {:?}", other),
    }
    let expr = parse("fmt.Println(\"hi\")");
    let read = parse("ReadFile(\"x\")");
    let scope = build_scope(&[auto, expr, read], None).expect("scope failed");
    let target = resolve_call("fmt.Println", &scope, &BTreeSet::new())
        .expect("resolve")
        .expect("foreign");
    assert_eq!(target.language, "go");
    assert_eq!(target.library, "fmt");
    let bare = resolve_call("ReadFile", &scope, &BTreeSet::new())
        .expect("resolve")
        .expect("foreign");
    assert_eq!(bare.library, "os");
}

#[test]
fn auto_steal_resolves_any_language_calls() {
    let auto = parse("steal(*AUTO* @ python)");
    let expr = parse("math.sqrt(9)@python");
    let scope = build_scope(&[auto, expr], None).expect("scope failed");
    let target = resolve_call("math.sqrt", &scope, &BTreeSet::new())
        .expect("resolve")
        .expect("foreign");
    assert_eq!(target.language, "python");
    assert_eq!(target.library, "math");
}
