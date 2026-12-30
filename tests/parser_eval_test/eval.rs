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
fn test_eval_stdlib_math_and_string_builtins() {
    assert_eq!(
        eval_str("sqrt(9)"),
        Value::Number(3.0)
    );
    assert_eq!(eval_str("abs(-2)"), Value::Number(2.0));
    assert_eq!(eval_str("floor(1.7)"), Value::Number(1.0));
    assert_eq!(eval_str("ceil(1.2)"), Value::Number(2.0));
    assert_eq!(eval_str("min(3, 2)"), Value::Number(2.0));
    assert_eq!(eval_str("max(3, 2)"), Value::Number(3.0));
    assert_eq!(
        eval_str("str_concat(\"ab\", \"cd\")"),
        Value::String("abcd".to_string())
    );
    assert_eq!(
        eval_str("str_upper(\"ab\")"),
        Value::String("AB".to_string())
    );
    assert_eq!(
        eval_str("str_lower(\"AB\")"),
        Value::String("ab".to_string())
    );
    assert_eq!(
        eval_str("str_trim(\"  hi  \")"),
        Value::String("hi".to_string())
    );
    assert_eq!(
        eval_str("str_contains(\"hello\", \"ell\")"),
        Value::Boolean(true)
    );
    assert_eq!(
        eval_str("str_starts(\"hello\", \"he\")"),
        Value::Boolean(true)
    );
    assert_eq!(
        eval_str("str_ends(\"hello\", \"lo\")"),
        Value::Boolean(true)
    );
    assert_eq!(
        eval_str("str_substr(\"hello\", 1, 3)"),
        Value::String("ell".to_string())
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
    let (upd, _) = press::parse_expr("update(a = arr(3))", 0).expect("parse_expr failed");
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

#[test]
fn test_eval_object_literal() {
    let mut interp = new_interp();
    // Parse the whole `let(...)` program as one expression: `let( m = {...}; get(m, "a") )`.
    let (get, _) = press::parse_expr(
                "let(m = { \"a\": 42, \"b\": 7 }; get(m, \"a\"))", 0
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&get).unwrap(), Value::Number(42.0));
    let (get2, _) = press::parse_expr(
                "let(m = { \"a\": 42, \"b\": 7 }; get(m, \"b\"))", 0
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&get2).unwrap(), Value::Number(7.0));
}

#[test]
fn test_eval_object_len_and_empty() {
    let mut interp = new_interp();
    let (e, _) = press::parse_expr("len({})", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&e).unwrap(), Value::Number(0.0));
    let (e, _) = press::parse_expr(
                "let(m = { \"a\": 1, \"b\": 2, \"c\": 3 }; len(m))", 0
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&e).unwrap(), Value::Number(3.0));
}

#[test]
fn test_eval_object_get_missing_is_null() {
    let mut interp = new_interp();
    let (e, _) = press::parse_expr(
                "let(m = { \"a\": 1 }; get(m, \"missing\"))", 0
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&e).unwrap(), Value::Null);
    // Non-string key on an object yields null.
    let (e, _) =
        press::parse_expr("get({ \"a\": 1 }, 5)", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&e).unwrap(), Value::Null);
}

#[test]
fn test_eval_object_set_updates_and_adds() {
    let mut interp = new_interp();
        let (upd, _) = press::parse_expr(
        "let(m = { \"a\": 1 })( (set(m, \"a\", 9), get(m, \"a\")) )", 0
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&upd).unwrap(), Value::Number(9.0));
    let (upd, _) = press::parse_expr(
        "let(m = { \"a\": 1 })( (set(m, \"b\", 2), len(m)) )", 0
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&upd).unwrap(), Value::Number(2.0));
}

#[test]
fn test_eval_object_free_clears() {
    let mut interp = new_interp();
    let (upd, _) =
        press::parse_expr("update(m = { \"a\": 1 })", 0).expect("parse_expr failed");
    interp.eval(&upd).unwrap();
    let (free, _) = press::parse_expr("free(m)", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&free).unwrap(), Value::Null);
    let (len, _) = press::parse_expr("len(m)", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&len).unwrap(), Value::Number(0.0));
}

#[test]
fn test_eval_object_truthy() {
    let mut interp = new_interp();
    let (e, _) =
        press::parse_expr("if({})(1)else(2)", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&e).unwrap(), Value::Number(2.0));
    let (e, _) = press::parse_expr(
                "if({ \"a\": 1 })(1)else(2)", 0
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&e).unwrap(), Value::Number(1.0));
}

#[test]
fn test_eval_object_nested() {
    let mut interp = new_interp();
    let (e, _) = press::parse_expr(
                "let(m = { \"inner\": { \"x\": 5 } }; get(get(m, \"inner\"), \"x\"))", 0
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&e).unwrap(), Value::Number(5.0));
}

#[test]
fn test_eval_let_copies_values() {
    let mut interp = new_interp();
    let (expr, _) = press::parse_expr(
        "let(a = arr(2), b = a)( (set(b, 0, 7), get(a, 0)) )",
        0,
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(0.0));
    let (expr, _) = press::parse_expr(
        "let(a = arr(2), b = a)( (set(b, 0, 7), get(b, 0)) )",
        0,
    )
    .expect("parse_expr failed");
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(7.0));
}

#[test]
fn test_eval_update_requires_parentheses() {
    assert!(press::parse_expr("update x = 1", 0).is_err());
    let mut interp = new_interp();
    let (expr, _) = press::parse_expr("update(x = 1)", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&expr).unwrap(), Value::Number(1.0));
}

#[test]
fn test_eval_def_function_call_syntax() {
    let mut interp = new_interp();
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press::parse_def("def(add, a, b)(a + b)", 0, &mut env).expect("parse_def failed");
    let f = env.functions.get("add").expect("add must exist").clone();
    env.functions.insert("add".to_string(), f);
    interp.env.functions = env.functions;
    let (call, _) = press::parse_expr("add(2, 3)", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&call).unwrap(), Value::Number(5.0));
}

#[test]
fn test_eval_gc_builtin() {
    // `gc()` is a builtin alias for `tidy()`: one mark-and-sweep pass.
    let mut interp = new_interp();
    let (gc, _) = press::parse_expr("gc()", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&gc).unwrap(), Value::Null);
}

#[test]
fn test_eval_cycles_reclaimed_automatically() {
    let mut interp = new_interp();
    // Make one self-referential object, remember a weak handle, then drop it
    // from the environment and allocate enough more cycles to cross the
    // automatic reclaim interval. Without any user call, the cycle must be
    // freed.
    let (mk, _) = press::parse_expr("update(a = {})", 0).expect("parse_expr failed");
    interp.eval(&mk).unwrap();
    let (set, _) =
        press::parse_expr("set(a, \"self\", a)", 0).expect("parse_expr failed");
    interp.eval(&set).unwrap();
    let weak = match interp.env.variables.get("a") {
        Some(Value::Object(rc)) => std::rc::Rc::downgrade(rc),
        _ => panic!("expected an object"),
    };
    let (mk2, _) = press::parse_expr("update(a = {})", 0).expect("parse_expr failed");
    let (set2, _) =
        press::parse_expr("set(a, \"self\", a)", 0).expect("parse_expr failed");
    for _ in 0..1300 {
        interp.eval(&mk2).unwrap();
        interp.eval(&set2).unwrap();
    }
    assert!(
        weak.upgrade().is_none(),
        "unreachable cycle must be reclaimed automatically"
    );
}


fn env_with_sweep() -> Environment {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press::parse_def("def (sweep())(tidy())", 0, &mut env).expect("parse_def failed");
    env
}

fn make_cycle(interp: &mut Interp) {
    let (mk, _) = press::parse_expr("update(a = {})", 0).expect("parse_expr failed");
    interp.eval(&mk).unwrap();
    let (set, _) = press::parse_expr("set(a, \"self\", a)", 0).expect("parse_expr failed");
    interp.eval(&set).unwrap();
}

fn object_weak(interp: &Interp) -> std::rc::Weak<std::cell::RefCell<Vec<(String, Value)>>> {
    match interp.env.variables.get("a") {
        Some(Value::Object(rc)) => std::rc::Rc::downgrade(rc),
        _ => panic!("expected an object in `a`"),
    }
}

#[test]
fn test_eval_tidy_collects_unreachable_cycle() {
    let mut interp = new_interp();
    make_cycle(&mut interp);
    let weak = object_weak(&interp);
    // Overwrite `a`: the old cycle is unreachable but still internally
    // referenced, so only a collection pass can reclaim it.
    let (replace, _) = press::parse_expr("update(a = {})", 0).expect("parse_expr failed");
    interp.eval(&replace).unwrap();
    let (tidy, _) = press::parse_expr("tidy()", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&tidy).unwrap(), Value::Null);
    assert!(
        weak.upgrade().is_none(),
        "tidy() must reclaim an unreachable cycle in one pass"
    );
}

#[test]
fn test_eval_tidy_keeps_caller_roots() {
    let mut interp = interp_from_env(env_with_sweep());
    make_cycle(&mut interp);
    let weak = object_weak(&interp);
    let (call, _) = press::parse_expr("sweep()", 0).expect("parse_expr failed");
    interp.eval(&call).unwrap();
    assert!(
        weak.upgrade().is_some(),
        "tidy() in a callee must keep values referenced by callers"
    );
}

#[test]
fn test_eval_tidy_in_callee_keeps_caller_roots() {
    let mut interp = interp_from_env(env_with_sweep());
    make_cycle(&mut interp);
    let caller_weak = object_weak(&interp);
    // The callee builds a second cycle, drops it, then collects. The caller's
    // cycle must survive the pass.
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press::parse_def(
        "def (sweep())(update(a = {}); set(a, \"self\", a); update(a = {}); tidy())",
        0,
        &mut env,
    )
    .expect("parse_def failed");
    interp.env.functions = env.functions;
    let (call, _) = press::parse_expr("sweep()", 0).expect("parse_expr failed");
    interp.eval(&call).unwrap();
    assert!(
        caller_weak.upgrade().is_some(),
        "tidy() must keep caller-rooted cycles"
    );
    // A second pass at top level must not disturb the surviving caller cycle.
    let (tidy, _) = press::parse_expr("tidy()", 0).expect("parse_expr failed");
    interp.eval(&tidy).unwrap();
    assert!(
        caller_weak.upgrade().is_some(),
        "later tidy() passes must keep caller-rooted cycles"
    );
}

#[test]
fn test_eval_tidy_twice_is_stable() {
    let mut interp = new_interp();
    make_cycle(&mut interp);
    let weak = object_weak(&interp);
    let (tidy, _) = press::parse_expr("tidy()", 0).expect("parse_expr failed");
    assert_eq!(interp.eval(&tidy).unwrap(), Value::Null);
    assert_eq!(interp.eval(&tidy).unwrap(), Value::Null);
    assert!(
        weak.upgrade().is_some(),
        "a second tidy() must not collect a live cycle"
    );
}

#[test]
fn test_eval_tidy_rejects_args() {
    let mut interp = new_interp();
    let (tidy, _) = press::parse_expr("tidy(1)", 0).expect("parse_expr failed");
    assert!(interp.eval(&tidy).is_err(), "tidy() takes no arguments");
}
