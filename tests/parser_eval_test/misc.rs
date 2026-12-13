use super::helpers::*;

#[test]
fn test_print_is_an_ordinary_call_not_a_keyword() {
    // `print` has no special syntax; it parses as a plain function call.
    let (expr, _) = press::parse_expr("print(42)", 0).expect("parse_expr failed");
    match expr {
        Expr::FunctionCall(name, args) => {
            assert_eq!(name, "print");
            assert_eq!(args, vec![Expr::Number(42.0)]);
        }
        other => panic!("expected FunctionCall, got {:?}", other),
    }
}

#[test]
fn test_negation_binds_tighter_than_subtraction() {
    // -a + b should parse as (-a) + b, not -(a + b)
    let (expr, _) = press::parse_expr("-a + b", 0).expect("parse_expr failed");
    match expr {
        Expr::BinaryOp { op, left, right } => {
            assert_eq!(op, press::BinOp::Add);
            match *left {
                Expr::Neg(e) => assert_eq!(*e, Expr::Variable("a".to_string())),
                _ => panic!("expected Neg on left"),
            }
            assert_eq!(*right, Expr::Variable("b".to_string()));
        }
        _ => panic!("expected BinaryOp"),
    }
}

#[test]
fn test_double_negation() {
    let (expr, _) = press::parse_expr("--3", 0).expect("parse_expr failed");
    match expr {
        Expr::Neg(e) => match *e {
            Expr::Neg(inner) => assert_eq!(*inner, Expr::Number(3.0)),
            _ => panic!("expected nested Neg"),
        },
        _ => panic!("expected Neg"),
    }
}

#[test]
fn test_negation_with_space() {
    let (expr, _) = press::parse_expr("- 3", 0).expect("parse_expr failed");
    match expr {
        Expr::Neg(e) => assert_eq!(*e, Expr::Number(3.0)),
        _ => panic!("expected Neg"),
    }
}

#[test]
fn test_negation_in_function_call_arg() {
    let (expr, _) = press::parse_expr("f(-1)", 0).expect("parse_expr failed");
    match expr {
        Expr::FunctionCall(_, args) => {
            assert_eq!(args.len(), 1);
            let arg = args[0].clone();
            match arg {
                Expr::Neg(e) => assert_eq!(*e, Expr::Number(1.0)),
                _ => panic!("expected Neg arg"),
            }
        }
        _ => panic!("expected FunctionCall"),
    }
}
