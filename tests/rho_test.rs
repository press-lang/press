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
fn auto_steal_expands_go_modules_from_calls() {
    let got = entries(
        "steal(*AUTO*)\nfmt.Println(\"hi\")\njson.Marshal(arr(0))\nPrintln(\"bare\")\n",
    );
    assert_eq!(
        got,
        vec![
            ("go".into(), "encoding/json".into(), None),
            ("go".into(), "fmt".into(), None),
        ]
    );
}

#[test]
fn auto_steal_members_are_recorded() {
    let members = press::rho_scan::collect_auto_go_members_from_text(
        "steal(*AUTO*)\nfmt.Println(\"hi\")\nSplit(\"a,b\", \",\")\n",
    )
    .unwrap();
    assert!(members.contains(&("fmt".to_string(), "fmt.Println".to_string())));
    assert!(members.contains(&("strings".to_string(), "Split".to_string())));
}

#[test]
fn auto_steal_works_for_any_language() {
    let got = entries("steal(*AUTO* @ python)\nmath.sqrt(9)@python\n");
    assert_eq!(got, vec![("python".into(), "math".into(), None)]);
    let got = entries("steal(*AUTO* @ javascript)\npath.join(\"a\", \"b\")@js\n");
    assert_eq!(got, vec![("javascript".into(), "path".into(), None)]);
    let err = collect_steals_from_text("steal(*AUTO* @ python as m)\n").unwrap_err();
    assert!(err.contains("AUTO"), "unexpected: {err}");
}

#[test]
fn auto_steal_records_member_arities() {
    let members = press::rho_scan::collect_auto_members_from_text(
        "steal(*AUTO* @ python)\nmath.sqrt(9)@python\n",
    )
    .unwrap();
    assert!(members.contains(&(
        "python".to_string(),
        "math".to_string(),
        "math.sqrt".to_string(),
        1
    )));
}
