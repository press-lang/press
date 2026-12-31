use super::helpers::*;

#[test]
fn test_parse_def_stores_body_variable() {
    let (expr, func) = parse_def_test("def (f(x))(x)");
    match expr {
        Expr::FunctionDef(name, params, body) => {
            assert_eq!(name, "f");
            assert_eq!(params, vec!["x"]);
            assert_eq!(*body, Expr::Variable("x".to_string()));
            assert_eq!(func.name, "f");
            assert_eq!(func.params, vec!["x"]);
            assert_eq!(*func.body, Expr::Variable("x".to_string()));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_def_stores_body_number() {
    let (expr, func) = parse_def_test("def (f(x))(42)");
    match expr {
        Expr::FunctionDef(_, params, body) => {
            assert_eq!(params, vec!["x"]);
            assert_eq!(*body, Expr::Number(42.0));
            assert_eq!(func.params, vec!["x"]);
            assert_eq!(*func.body, Expr::Number(42.0));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_def_multiline_body() {
    let (expr, _func) = parse_def_test("def (f(x))(x + 1)");
    match expr {
        Expr::FunctionDef(_, params, body) => {
            assert_eq!(params, vec!["x"]);
            // The full body is parsed as a binary expression: x + 1
            assert_eq!(
                *body,
                Expr::BinaryOp {
                    op: press::BinOp::Add,
                    left: Box::new(Expr::Variable("x".to_string())),
                    right: Box::new(Expr::Number(1.0)),
                }
            );
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_def_multi_param() {
    let (expr, func) = parse_def_test("def (add(a, b))(a)");
    match expr {
        Expr::FunctionDef(_, params, body) => {
            assert_eq!(params, vec!["a", "b"]);
            assert_eq!(*body, Expr::Variable("a".to_string()));
            assert_eq!(func.params, vec!["a", "b"]);
            assert_eq!(*func.body, Expr::Variable("a".to_string()));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_def_empty_body_errors() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    let result = press_parse_def("def (f())()", 0, &mut env);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("body must not be empty"));
}

#[test]
fn test_parse_def_paren_signature() {
    let (expr, func) = parse_def_test("def (f(x))(x)");
    match expr {
        Expr::FunctionDef(name, params, body) => {
            assert_eq!(name, "f");
            assert_eq!(params, vec!["x"]);
            assert_eq!(*body, Expr::Variable("x".to_string()));
            assert_eq!(func.name, "f");
            assert_eq!(func.params, vec!["x"]);
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_def_paren_signature_multi_param() {
    let (expr, _func) = parse_def_test("def (add(a, b))(a + b)");
    match expr {
        Expr::FunctionDef(name, params, _body) => {
            assert_eq!(name, "add");
            assert_eq!(params, vec!["a", "b"]);
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_def_paren_signature_bare_name() {
    let (expr, func) = parse_def_test("def (f)(42)");
    match expr {
        Expr::FunctionDef(name, params, body) => {
            assert_eq!(name, "f");
            assert!(params.is_empty());
            assert_eq!(*body, Expr::Number(42.0));
            assert!(func.params.is_empty());
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_legacy_def_syntax_is_rejected() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    let err = press_parse_def("def f(x)(x)", 0, &mut env).unwrap_err();
    assert!(err.contains("expected `(` after `def`"), "{}", err);
}

#[test]
fn test_parse_tag_def() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    let (expr, end) = press_parse_def("def(@mytag)", 0, &mut env).expect("parse_def failed");
    assert_eq!(end, "def(@mytag)".len());
    assert_eq!(expr, Expr::TagDef("mytag".to_string()));
    assert!(env.tags.contains("mytag"));
}

#[test]
fn test_parse_tagged_def_requires_tag_first() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    let err = press_parse_def("def (f(x)@mytag)(x)", 0, &mut env).unwrap_err();
    assert!(err.contains("not created"), "{}", err);
}

#[test]
fn test_parse_tagged_def_after_tag() {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    press_parse_def("def(@mytag)", 0, &mut env).expect("parse tag failed");
    let (expr, _) =
        press_parse_def("def (f(x)@mytag)(x + 1)", 0, &mut env).expect("parse tagged def failed");
    match expr {
        Expr::TaggedFunctionDef {
            tag,
            name,
            params,
            ..
        } => {
            assert_eq!(tag, "mytag");
            assert_eq!(name, "f");
            assert_eq!(params, vec!["x"]);
        }
        _ => panic!("expected TaggedFunctionDef"),
    }
    assert!(env
        .tagged_functions
        .contains_key(&("mytag".to_string(), "f".to_string())));
}

#[test]
fn test_parse_def_no_params() {
    let (expr, func) = parse_def_test("def (f())(42)");
    match expr {
        Expr::FunctionDef(_, params, body) => {
            assert!(params.is_empty());
            assert_eq!(*body, Expr::Number(42.0));
            assert!(func.params.is_empty());
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_let_single_binding_with_default() {
    let (expr, _) = parse_let("let(x=3; x)", 0).expect("parse_let failed");
    match expr {
        Expr::Let { bindings, body } => {
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0].name, "x");
            assert_eq!(bindings[0].default.as_ref().unwrap(), &Expr::Number(3.0));
            assert_eq!(*body, Expr::Variable("x".to_string()));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_let_two_bindings() {
    let (expr, _) = parse_let("let(x=3, y=5; x)", 0).expect("parse_let failed");
    match expr {
        Expr::Let { bindings, body } => {
            assert_eq!(bindings.len(), 2);
            assert_eq!(bindings[0].name, "x");
            assert_eq!(bindings[1].name, "y");
            assert_eq!(*body, Expr::Variable("x".to_string()));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_let_binding_without_default() {
    let (expr, _) = parse_let("let(x; 42)", 0).expect("parse_let failed");
    match expr {
        Expr::Let { bindings, body } => {
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0].name, "x");
            assert!(bindings[0].default.is_none());
            assert_eq!(*body, Expr::Number(42.0));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_let_without_body_is_statement_form() {
    let (expr, _) = parse_let("let(x=3)", 0).expect("parse_let failed");
    match expr {
        Expr::Let { bindings, body } => {
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0].name, "x");
            assert_eq!(bindings[0].default.as_ref().unwrap(), &Expr::Number(3.0));
            assert_eq!(*body, Expr::Null);
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_if_truthy_no_else() {
    let (expr, _) = parse_if("if(1)(2)", 0).expect("parse_if failed");
    match expr {
        Expr::IfCond(cond, then_branch, else_branch) => {
            assert_eq!(*cond, Expr::Number(1.0));
            assert_eq!(*then_branch, Expr::Number(2.0));
            assert!(else_branch.is_none());
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_if_falsy_with_else() {
    let (expr, _) = parse_if("if(0)(1)else(2)", 0).expect("parse_if failed");
    match expr {
        Expr::IfCond(cond, then_branch, else_branch) => {
            assert_eq!(*cond, Expr::Number(0.0));
            assert_eq!(*then_branch, Expr::Number(1.0));
            assert!(else_branch.is_some());
            assert_eq!(*else_branch.as_ref().unwrap(), Box::new(Expr::Number(2.0)));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_if_with_spaces() {
    let (expr, _) = parse_if("if (1) ( 42 )else( 7 )", 0).expect("parse_if failed");
    match expr {
        Expr::IfCond(cond, then_branch, else_branch) => {
            assert_eq!(*cond, Expr::Number(1.0));
            assert_eq!(*then_branch, Expr::Number(42.0));
            assert_eq!(*else_branch.unwrap(), Expr::Number(7.0));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_if_condition_in_parens() {
    let (expr, _) = parse_if("if((1))(2)", 0).expect("parse_if failed");
    match expr {
        Expr::IfCond(cond, _, _) => {
            assert_eq!(*cond, Expr::Number(1.0));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_loop_zero_cond() {
    let (expr, _) = parse_loop("loop(0)(42)", 0).expect("parse_loop failed");
    match expr {
        Expr::Loop { condition, body } => {
            assert_eq!(*condition, Expr::Number(0.0));
            assert_eq!(*body, Expr::Number(42.0));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_loop_cond_without_parens() {
    let (expr, _) = parse_loop("loop(0) ( 42 )", 0).expect("parse_loop failed");
    match expr {
        Expr::Loop { condition, body } => {
            assert_eq!(*condition, Expr::Number(0.0));
            assert_eq!(*body, Expr::Number(42.0));
        }
        _ => panic!("unexpected expr variant"),
    }
}

#[test]
fn test_parse_negation_of_number() {
    let (expr, _) = press::parse_expr("-3", 0).expect("parse_expr failed");
    match expr {
        Expr::Neg(e) => assert_eq!(*e, Expr::Number(3.0)),
        _ => panic!("expected Neg"),
    }
}

#[test]
fn test_parse_negation_of_variable() {
    let (expr, _) = press::parse_expr("-x", 0).expect("parse_expr failed");
    match expr {
        Expr::Neg(e) => assert_eq!(*e, Expr::Variable("x".to_string())),
        _ => panic!("expected Neg"),
    }
}

#[test]
fn test_parse_negation_of_binary_expr() {
    let (expr, _) = press::parse_expr("-(1 + 2)", 0).expect("parse_expr failed");
    match expr {
        Expr::Neg(e) => match *e {
            Expr::BinaryOp { op, left, right } => {
                assert_eq!(op, press::BinOp::Add);
                assert_eq!(*left, Expr::Number(1.0));
                assert_eq!(*right, Expr::Number(2.0));
            }
            _ => panic!("expected BinaryOp inside Neg"),
        },
        _ => panic!("expected Neg"),
    }
}

#[test]
fn test_parse_update() {
    let (expr, _) = press::parse_expr("update(x = 5)", 0).expect("parse_expr failed");
    match expr {
        Expr::Update { name, value } => {
            assert_eq!(name, "x");
            assert_eq!(*value, Expr::Number(5.0));
        }
        _ => panic!("expected Update"),
    }
}

#[test]
fn test_logical_lines_strip_comments_but_keep_string_hashes() {
    let source = "update(x = 1) # trailing comment\nupdate(s = \"a # b\")\n# whole line\n";
    let lines = press::parser::logical_lines(source);
    assert_eq!(
        lines,
        vec!["update(x = 1)", "update(s = \"a # b\")"]
    );
}

#[test]
fn test_parse_function_with_comments_in_body() {
    let src = "def (f(x))(\n  # add one\n  x + 1 # result\n)";
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    let (expr, end) = press_parse_def(src, 0, &mut env).expect("parse_def failed");
    assert_eq!(end, src.len());
    match expr {
        Expr::FunctionDef(name, params, body) => {
            assert_eq!(name, "f");
            assert_eq!(params, vec!["x"]);
            assert_eq!(
                *body,
                Expr::BinaryOp {
                    op: press::BinOp::Add,
                    left: Box::new(Expr::Variable("x".to_string())),
                    right: Box::new(Expr::Number(1.0)),
                }
            );
        }
        _ => panic!("expected FunctionDef"),
    }
}

#[test]
fn test_parse_block_with_comments_between_expressions() {
    let (expr, _) = press::parse_expr("(# first\n 1, # second\n 2)", 0)
        .expect("parse_expr failed");
    match expr {
        Expr::Block(items) => {
            assert_eq!(items, vec![Expr::Number(1.0), Expr::Number(2.0)]);
        }
        other => panic!("expected Block, got {:?}", other),
    }
}

