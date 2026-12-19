use inkwell::context::Context;
use press::codegen::Codegen;
use press::rho_scan::source_uses_press_ui;
use press::{parse_expr, Expr};

#[test]
fn declarative_suffix_preserves_press_ui_spelling() {
    let source = "background(18, 28, 48, 0.75)@pressUI";
    let (expr, end) = parse_expr(source, 0).unwrap();
    assert!(source[end..].trim().is_empty());
    match expr {
        Expr::ForeignCall {
            function,
            language,
            args,
        } => {
            assert_eq!(function, "background");
            assert_eq!(language, "pressUI");
            assert_eq!(args.len(), 4);
        }
        other => panic!("unexpected AST: {other:?}"),
    }
}

#[test]
fn utf8_text_is_parsed_by_byte_offset() {
    let source = "label(\"crystal · glass · 日本語\", 0, 0, 10, 10)@pressUI";
    let (expr, end) = parse_expr(source, 0).unwrap();
    assert!(source[end..].trim().is_empty());
    match expr {
        Expr::ForeignCall { args, .. } => match args.first() {
            Some(Expr::String(text)) => assert_eq!(text, "crystal · glass · 日本語"),
            other => panic!("unexpected first argument: {other:?}"),
        },
        other => panic!("unexpected AST: {other:?}"),
    }
}

#[test]
fn ui_detection_uses_the_ast_and_recurses_into_views() {
    assert!(!source_uses_press_ui("# run(\"view\")@pressUI\n1\n").unwrap());
    assert!(source_uses_press_ui(
        "def (view())(button(\"go\", \"Go\", 1, 2, 3, 4, 0, 0, 0, 0.5)@pressUI)\n"
    )
    .unwrap());
    assert!(source_uses_press_ui("run(\"view\")@pressui\n").unwrap());
    assert!(!source_uses_press_ui("run(\"view\")@python\n").unwrap());
}

#[test]
fn press_ui_lowers_to_a_foreign_call() {
    // pressUI is an external plugin now, not a built-in shim: the call must
    // carry its tag and go through the generic foreign-call path, and codegen
    // must not assume a statically linked `press_shim_pressui` getter.
    let ctx = Context::create();
    let mut codegen = Codegen::new(&ctx);
    codegen
        .compile_entry("background(1, 2, 3, 0.5)@pressUI\n")
        .unwrap();
    let ir = codegen.module().print_to_string().to_string();
    assert!(ir.contains("call i64 @press_foreign"), "{ir}");
    assert!(ir.contains("fcache_pressUI_background"), "{ir}");
    assert!(!ir.contains("@press_shim_pressui"), "{ir}");
}

fn complete_app(view: &str) -> String {
    format!("{view}\nwindow(\"Demo\", 640, 480)@pressUI\nrun(\"view\")@pressUI\n")
}

#[test]
fn declarative_view_compiles() {
    let source = complete_app(
        "def (view())((background(12, 18, 32, 0.9)@pressUI, panel(\"main\", 10, 10, 300, 200, 30, 40, 70, 0.6)@pressUI, heading(\"Title\", 20, 20, 200, 40, 220, 230, 255, 0.9)@pressUI, text_input(\"name\", \"glass\", 20, 70, 200, 40, 30, 80, 130, 0.7)@pressUI, separator(20, 120, 200, 4, 80, 120, 180, 0.5)@pressUI))",
    );
    let ctx = Context::create();
    let mut codegen = Codegen::new(&ctx);
    codegen.compile_entry(&source).unwrap();
}

#[test]
fn multiline_declarative_view_compiles() {
    let source = r#"def (view())(
  (
    background(10, 16, 30, 0.96)@pressUI,
    heading("crystal · glass", 20, 20, 300, 40, 220, 235, 255, 0.95)@pressUI,
    button("go", "Go", 20, 80, 120, 44, 40, 120, 190, 0.72)@pressUI
  )
)
window("Demo", 640, 480)@pressUI
run("view")@pressUI
"#;
    assert!(source_uses_press_ui(source).unwrap());
    let ctx = Context::create();
    let mut codegen = Codegen::new(&ctx);
    codegen.compile_entry(source).unwrap();
}

#[test]
fn named_view_errors_are_compile_time_errors() {
    for (source, expected) in [
        (
            "window(\"Demo\", 640, 480)@pressUI\nrun(\"missing\")@pressUI\n".to_string(),
            "is not defined",
        ),
        (
            complete_app("def (view(value))(background(value, 0, 0, 1)@pressUI)"),
            "zero arguments",
        ),
        (complete_app("def (view())(42)"), "numeric-only"),
    ] {
        let ctx = Context::create();
        let mut codegen = Codegen::new(&ctx);
        let error = codegen.compile_entry(&source).unwrap_err();
        assert!(error.contains(expected), "unexpected error: {error}");
    }
}
