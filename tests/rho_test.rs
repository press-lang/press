use press::rho_scan::collect_steals_from_text;

fn entries(source: &str) -> Vec<(String, String, Option<String>)> {
    let mut out: Vec<_> = collect_steals_from_text(source)
        .unwrap()
        .into_iter()
        .map(|e| (e.language, e.library, e.command))
        .collect();
    out.sort();
    out
}

#[test]
fn steal_nested_in_def_is_collected() {
    assert_eq!(
        entries("def f()(steal( foo @ python ))\nf()\n"),
        vec![("python".into(), "foo".into(), None)]
    );
}

#[test]
fn steal_split_across_lines_is_collected() {
    assert_eq!(
        entries("steal(\n  foo @ python\n)\n"),
        vec![("python".into(), "foo".into(), None)]
    );
}

#[test]
fn steal_after_let_is_collected() {
    assert_eq!(
        entries("let(x = 1; steal( bar @ py \"pip install bar\" ))\n"),
        vec![("py".into(), "bar".into(), Some("pip install bar".into()))]
    );
}

#[test]
fn commented_steal_is_not_collected() {
    assert!(entries("# steal( nope @ python )\n1\n").is_empty());
}

#[test]
fn outside_parens_language_form_is_rejected() {
    let err = collect_steals_from_text("steal( lib )@python\n").unwrap_err();
    assert!(
        err.contains("steal") || err.contains("parse error"),
        "unexpected error: {}",
        err
    );
}

#[test]
fn example_press_src_produces_expected_entry() {
    let source = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/example/pressSRC/main.pressl"
    ))
    .unwrap();
    assert_eq!(
        entries(&source),
        vec![("python".into(), "pygame".into(), Some("true".into()))]
    );
}
