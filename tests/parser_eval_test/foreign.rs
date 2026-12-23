use super::helpers::*;

// The host bridge is removed: the interpreter has no WASM guest instance, so
// foreign calls in eval/REPL report a named error pointing at `rho build`.
// Real library calls are covered by the WASM-lane build tests.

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
    assert!(err.contains("needs the WASM lane"), "{err}");
    assert!(err.contains("rho build"), "{err}");
}

#[test]
fn test_steal_then_foreign_call_requires_wasm_lane() {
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
    let err = interp
        .eval(&call)
        .expect_err("eval has no WASM guest, so the foreign call must error");
    assert!(err.contains("sqrt()@py"), "{err}");
    assert!(err.contains("needs the WASM lane"), "{err}");
    assert!(err.contains("rho build"), "{err}");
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
        .expect_err("foreign calls cannot run in eval");
    assert!(err.contains("random()@js"), "{err}");
    assert!(err.contains("needs the WASM lane"), "{err}");
    assert!(err.contains("rho build"), "{err}");
}
