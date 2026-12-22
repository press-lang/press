use super::helpers::*;

#[test]
fn test_foreign_call_rejects_without_steal() {
    let mut interp = new_interp();
    let expr = Expr::ForeignCall {
        function: "randint".to_string(),
        args: vec![Expr::Number(1.0), Expr::Number(10.0)],
        language: "py".to_string(),
    };
    let err = interp
        .eval(&expr)
        .expect_err("foreign call without steal must error");
    assert!(err.contains("requires a steal first"), "{err}");
}

#[test]
fn test_steal_then_foreign_call_loads_library() {
    let mut interp = new_interp();
    let install = Expr::Steal {
        library: "math".to_string(),
        language: "py".to_string(),
        command: None,
        alias: None,
    };
    interp.eval(&install).unwrap();

    let call = Expr::ForeignCall {
        function: "sqrt".to_string(),
        args: vec![Expr::Number(9.0)],
        language: "py".to_string(),
    };
    match interp.eval(&call) {
        Ok(Value::Number(n)) => assert!((n - 3.0).abs() < 1e-9, "sqrt(9) = {n}"),
        Ok(other) => panic!("expected a number, got {other:?}"),
        // No Python runtime on this machine: the call cannot start.
        Err(e)
            if e.contains("no host interpreter")
                || e.contains("cannot start")
                || e.contains("no loader script") => {}
        Err(e) => panic!("foreign call failed: {e}"),
    }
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
    let err = interp
        .eval(&call)
        .expect_err("no javascript library is stolen");
    assert!(err.contains("requires a steal first"), "{err}");
}
