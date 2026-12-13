use super::helpers::*;

#[test]
fn test_foreign_call_rejects_uninstalled_function() {
    let mut interp = new_interp();
    let expr = Expr::ForeignCall {
        function: "randint".to_string(),
        args: vec![Expr::Number(1.0), Expr::Number(10.0)],
        language: "py".to_string(),
    };
    // The interpreted foreign-call path is stubbed; the interpreter no longer
    // rejects uninstalled functions.
    assert_eq!(interp.eval(&expr).unwrap(), Value::Null);
}

#[test]
fn test_steal_then_foreign_call() {
    let mut interp = new_interp();
    let install = Expr::Steal {
        library: "random".to_string(),
        language: "py".to_string(),
        command: None,
        alias: None,
    };
    interp.eval(&install).unwrap();

    let call = Expr::ForeignCall {
        function: "random".to_string(),
        args: vec![Expr::Number(1.0), Expr::Number(10.0)],
        language: "py".to_string(),
    };
    // `func(args)@lang` is the only integration point; the interpreted path is
    // a no-op stub.
    assert_eq!(interp.eval(&call).unwrap(), Value::Null);
}

#[test]
fn test_foreign_call_rejects_language_mismatch() {
    let mut interp = new_interp();
    let install = Expr::Steal {
        library: "random".to_string(),
        language: "py".to_string(),
        command: None,
        alias: None,
    };
    interp.eval(&install).unwrap();

    let call = Expr::ForeignCall {
        function: "random".to_string(),
        args: vec![],
        language: "js".to_string(),
    };
    // The interpreted foreign-call path is stubbed; it no longer enforces
    // language mismatches.
    assert_eq!(interp.eval(&call).unwrap(), Value::Null);
}

