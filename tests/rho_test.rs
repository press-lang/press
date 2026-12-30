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
        entries("def (f())(steal( foo @ python ))\nf()\n"),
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
fn builtins_only_steal_records_the_language() {
    let got = entries("steal(@python)\nprint(\"hi\")@python\n");
    assert_eq!(got, vec![("python".into(), "builtins".into(), None)]);
}

#[test]
fn library_steal_records_the_library_and_language() {
    let got = entries("steal(math @ python)\n");
    assert_eq!(got, vec![("python".into(), "math".into(), None)]);
}

#[test]
fn auto_steal_flag_is_rejected() {
    let err = collect_steals_from_text("steal(*AUTO*)\n").unwrap_err();
    assert!(err.contains("removed"), "unexpected: {err}");
    let err = collect_steals_from_text("steal(*AUTO* @ python)\n").unwrap_err();
    assert!(err.contains("removed"), "unexpected: {err}");
}
