use super::helpers::*;

#[test]
fn test_is_truthy_number_zero_is_falsy() {
    assert!(!Interp::is_truthy(&Value::Number(0.0)));
}

#[test]
fn test_is_truthy_number_nonzero_is_truthy() {
    assert!(Interp::is_truthy(&Value::Number(1.0)));
    assert!(Interp::is_truthy(&Value::Number(-1.0)));
    assert!(Interp::is_truthy(&Value::Number(0.5)));
}

#[test]
fn test_is_truthy_boolean() {
    assert!(Interp::is_truthy(&Value::Boolean(true)));
    assert!(!Interp::is_truthy(&Value::Boolean(false)));
}

#[test]
fn test_is_truthy_null_is_falsy() {
    assert!(!Interp::is_truthy(&Value::Null));
}

#[test]
fn test_is_truthy_empty_string_is_falsy() {
    assert!(!Interp::is_truthy(&Value::String("".to_string())));
}

#[test]
fn test_is_truthy_nonempty_string_is_truthy() {
    assert!(Interp::is_truthy(&Value::String("x".to_string())));
}

