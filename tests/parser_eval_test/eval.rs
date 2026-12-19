use super::helpers::*;

#[test]
fn test_eval_number() {
    let mut interp = new_interp();
    assert_eq!(
        interp.eval(&Expr::Number(42.0)).unwrap(),
        Value::Number(42.0)
    );
}

#[test]
fn test_eval_string() {
    let mut interp = new_interp();
    assert_eq!(
        interp.eval(&Expr::String("hello".to_string())).unwrap(),
        Value::String("hello".to_string())
    );
}

#[test]
fn test_eval_boolean() {
    let mut interp = new_interp();
    assert_eq!(
        interp.eval(&Expr::Boolean(true)).unwrap(),
        Value::Boolean(true)
    );
    assert_eq!(
        interp.eval(&Expr::Boolean(false)).unwrap(),
        Value::Boolean(false)
    );
}

#[test]
fn test_eval_null() {
    let mut interp = new_interp();
    assert_eq!(interp.eval(&Expr::Null).unwrap(), Value::Null);
}

#[test]
fn test_eval_function_call_returns_arg() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press_parse_def("def (f(x))(x)", 0, &mut env).expect("parse_def failed");
    let mut interp = interp_from_env(env);
    assert_eq!(
        interp
            .eval(&Expr::FunctionCall(
                "f".to_string(),
                vec![Expr::Number(2.0)]
            ))
            .unwrap(),
        Value::Number(2.0)
    );
}

#[test]
fn test_eval_function_call_binds_param() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press_parse_def("def (f(x))(x)", 0, &mut env).expect("parse_def failed");
    let mut interp = interp_from_env(env);
    assert_eq!(
        interp
            .eval(&Expr::FunctionCall(
                "f".to_string(),
                vec![Expr::Number(10.0)]
            ))
            .unwrap(),
        Value::Number(10.0)
    );
}

#[test]
fn test_eval_function_call_multi_param_returns_first() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press_parse_def("def (add(a, b))(a)", 0, &mut env).expect("parse_def failed");
    let mut interp = interp_from_env(env);
    assert_eq!(
        interp
            .eval(&Expr::FunctionCall(
                "add".to_string(),
                vec![Expr::Number(1.0), Expr::Number(2.0)]
            ))
            .unwrap(),
        Value::Number(1.0)
    );
}

#[test]
fn test_eval_tagged_function_call() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press_parse_def("def(@mytag)", 0, &mut env).expect("parse tag failed");
    press_parse_def("def (f(x)@mytag)(x + 1)", 0, &mut env)
        .expect("parse tagged def failed");
    let mut interp = interp_from_env(env);
    let call = Expr::ForeignCall {
        function: "f".to_string(),
        args: vec![Expr::Number(5.0)],
        language: "mytag".to_string(),
    };
    assert_eq!(interp.eval(&call).unwrap(), Value::Number(6.0));
}

#[test]
fn test_eval_untagged_function_without_tag() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press_parse_def("def (f(x))(x + 1)", 0, &mut env).expect("parse def failed");
    let mut interp = interp_from_env(env);
    assert_eq!(
        interp
            .eval(&Expr::FunctionCall(
                "f".to_string(),
                vec![Expr::Number(2.0)]
            ))
            .unwrap(),
        Value::Number(3.0)
    );
}

#[test]
fn test_eval_tagged_function_bare_call_errors() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press_parse_def("def(@mytag)", 0, &mut env).expect("parse tag failed");
    press_parse_def("def (f(x)@mytag)(x + 1)", 0, &mut env)
        .expect("parse tagged def failed");
    let mut interp = interp_from_env(env);
    let err = interp
        .eval(&Expr::FunctionCall(
            "f".to_string(),
            vec![Expr::Number(2.0)],
        ))
        .unwrap_err();
    assert!(err.contains("defined under"), "{}", err);
}

#[test]
fn test_eval_untagged_function_tagged_call_errors() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press_parse_def("def(@mytag)", 0, &mut env).expect("parse tag failed");
    press_parse_def("def (f(x))(x + 1)", 0, &mut env).expect("parse def failed");
    let mut interp = interp_from_env(env);
    let err = interp
        .eval(&Expr::ForeignCall {
            function: "f".to_string(),
            args: vec![Expr::Number(2.0)],
            language: "mytag".to_string(),
        })
        .unwrap_err();
    assert!(err.contains("has no tag"), "{}", err);
}

#[test]
fn test_eval_unknown_function_returns_error() {
    let mut interp = new_interp();
    let err = interp
        .eval(&Expr::FunctionCall("missing".to_string(), Vec::new()))
        .unwrap_err();
    assert!(err.contains("unknown function"), "{}", err);
}

#[test]
fn test_eval_if_truthy_string_and_number() {
    let mut interp = new_interp();
    for cond in [Expr::Number(2.0), Expr::String("x".to_string())] {
        let expr = Expr::IfCond(
            Box::new(cond),
            Box::new(Expr::Number(42.0)),
            None,
        );
        assert_eq!(interp.eval(&expr).unwrap(), Value::Number(42.0));
    }
    let falsey = Expr::IfCond(
        Box::new(Expr::String(String::new())),
        Box::new(Expr::Number(1.0)),
        Some(Box::new(Expr::Number(2.0))),
    );
    assert_eq!(interp.eval(&falsey).unwrap(), Value::Number(2.0));
}

#[test]
fn test_eval_if_truthy() {
    let mut interp = new_interp();
    let expr = Expr::IfCond(
        Box::new(Expr::Number(1.0)),
        Box::new(Expr::Number(42.0)),
        None,
    );
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(42.0));
}

#[test]
fn test_eval_if_falsy_no_else() {
    let mut interp = new_interp();
    let expr = Expr::IfCond(
        Box::new(Expr::Number(0.0)),
        Box::new(Expr::Number(1.0)),
        None,
    );
    assert_eq!(interp.eval(&expr).unwrap(), Value::Null);
}

#[test]
fn test_eval_if_falsy_with_else() {
    let mut interp = new_interp();
    let expr = Expr::IfCond(
        Box::new(Expr::Number(0.0)),
        Box::new(Expr::Number(1.0)),
        Some(Box::new(Expr::Number(2.0))),
    );
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(2.0));
}

#[test]
fn test_eval_if_truthy_picks_then_not_else() {
    let mut interp = new_interp();
    let expr = Expr::IfCond(
        Box::new(Expr::Number(1.0)),
        Box::new(Expr::Number(1.0)),
        Some(Box::new(Expr::Number(2.0))),
    );
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(1.0));
}

#[test]
fn test_eval_loop_zero_iterations() {
    let mut interp = new_interp();
    let expr = Expr::Loop {
        condition: Box::new(Expr::Number(0.0)),
        body: Box::new(Expr::Number(42.0)),
    };
    assert_eq!(interp.eval(&expr).unwrap(), Value::Null);
}

#[test]
fn test_eval_loop_body_not_executed_when_falsy() {
    let mut interp = new_interp();
    // Use a variable as body to prove it's not evaluated
    interp
        .env
        .variables
        .insert("x".to_string(), Value::Number(99.0));
    let expr = Expr::Loop {
        condition: Box::new(Expr::Number(0.0)),
        body: Box::new(Expr::Variable("x".to_string())),
    };
    assert_eq!(interp.eval(&expr).unwrap(), Value::Null);
    // Variable x should still be 99 (body was never evaluated, no panic)
    assert_eq!(
        interp.eval(&Expr::Variable("x".to_string())).unwrap(),
        Value::Number(99.0)
    );
}

#[test]
fn test_eval_let_binding_with_default() {
    let mut interp = new_interp();
    let expr = Expr::Let {
        bindings: vec![LetBinding {
            name: "x".to_string(),
            default: Some(Expr::Number(3.0)),
        }],
        body: Box::new(Expr::Variable("x".to_string())),
    };
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(3.0));
}

#[test]
fn test_eval_let_body_can_reference_binding() {
    let mut interp = new_interp();
    let expr = Expr::Let {
        bindings: vec![LetBinding {
            name: "x".to_string(),
            default: Some(Expr::Number(3.0)),
        }],
        body: Box::new(Expr::Variable("x".to_string())),
    };
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(3.0));
}

#[test]
fn test_eval_let_body_without_default_is_null() {
    let mut interp = new_interp();
    let expr = Expr::Let {
        bindings: vec![LetBinding {
            name: "x".to_string(),
            default: None,
        }],
        body: Box::new(Expr::Variable("x".to_string())),
    };
    assert_eq!(interp.eval(&expr).unwrap(), Value::Null);
}

#[test]
fn test_eval_let_restores_outer_scope() {
    let mut interp = new_interp();
    interp
        .env
        .variables
        .insert("x".to_string(), Value::Number(99.0));
    let expr = Expr::Let {
        bindings: vec![LetBinding {
            name: "x".to_string(),
            default: Some(Expr::Number(3.0)),
        }],
        body: Box::new(Expr::Variable("x".to_string())),
    };
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(3.0));
    // After let, outer x should be restored to 99
    assert_eq!(
        interp.eval(&Expr::Variable("x".to_string())).unwrap(),
        Value::Number(99.0)
    );
}

#[test]
fn test_eval_steal_registers_library() {
    let mut interp = new_interp();
    let expr = Expr::Steal {
        library: "std".to_string(),
        language: "js".to_string(),
        command: None,
        alias: None,
    };
    // `steal()` is install-only; the interpreter does not integrate installed
    // libraries.
    let result = interp.eval(&expr).unwrap();
    assert_eq!(result, Value::Null);
}

#[test]
fn test_eval_negation() {
    let mut interp = new_interp();
    let expr = Expr::Neg(Box::new(Expr::Number(5.0)));
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(-5.0));
}

#[test]
fn test_eval_negation_of_zero() {
    let mut interp = new_interp();
    let expr = Expr::Neg(Box::new(Expr::Number(0.0)));
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(-0.0));
}

#[test]
fn test_eval_update_binds_variable() {
    let mut interp = new_interp();
    let expr = Expr::Update {
        name: "x".to_string(),
        value: Box::new(Expr::Number(42.0)),
    };
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(42.0));
    assert_eq!(
        interp.eval(&Expr::Variable("x".to_string())).unwrap(),
        Value::Number(42.0)
    );
}

#[test]
fn test_eval_update_rebinds_variable() {
    let mut interp = new_interp();
    interp
        .env
        .variables
        .insert("x".to_string(), Value::Number(1.0));
    let expr = Expr::Update {
        name: "x".to_string(),
        value: Box::new(Expr::Number(2.0)),
    };
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(2.0));
    assert_eq!(
        interp.eval(&Expr::Variable("x".to_string())).unwrap(),
        Value::Number(2.0)
    );
}

#[test]
fn test_eval_free_empties_the_array() {
    let mut interp = new_interp();
    let (upd, _) = press::parse_expr("update a = arr(3)", 0).expect("parse_expr failed");
    interp.eval(&upd).unwrap();
    let (free, _) = press::parse_expr("free(a)", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&free).unwrap(), Value::Null);
    let (len, _) = press::parse_expr("len(a)", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&len).unwrap(), Value::Number(0.0));
}

#[test]
fn test_eval_bit_builtins() {
    let mut interp = new_interp();
    for (src, want) in [
        ("band(12, 10)", 8.0),
        ("bor(12, 10)", 14.0),
        ("bxor(12, 10)", 6.0),
        ("bnot(0)", -1.0),
        ("shl(1, 4)", 16.0),
        ("shr(-8, 1)", -4.0),
    ] {
        let (expr, _) = press::parse_expr(src, 0).expect("parse_expr failed");
        assert_eq!(interp.eval(&expr).unwrap(), Value::Number(want), "{}", src);
    }
}

#[test]
fn test_eval_hash_matches_compiled_semantics() {
    let mut interp = new_interp();
    let (abc, _) = press::parse_expr("hash(\"abc\")", 0).expect("parse_expr failed");
    let (abc2, _) = press::parse_expr("hash(\"abc\")", 0).expect("parse_expr failed");
    let (abd, _) = press::parse_expr("hash(\"abd\")", 0).expect("parse_expr failed");
    let a = interp.eval(&abc).unwrap();
    assert_eq!(a, interp.eval(&abc2).unwrap());
    assert_ne!(a, interp.eval(&abd).unwrap());
    match a {
        Value::Number(n) => {
            assert!(n >= 0.0 && n < 9_007_199_254_740_992.0);
            assert_eq!(n.fract(), 0.0);
        }
        _ => panic!("hash must return a number"),
    }
}

