use std::io::Write;
use std::process::{Command, Stdio};

/// Helper to run the presslang REPL with the given input and capture output.
fn run_repl(input: &str) -> String {
    let mut child = Command::new("cargo")
        .args(["run", "--quiet", "--bin", "presslang"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start presslang");

    if let Some(ref mut stdin) = child.stdin {
        stdin
            .write_all(input.as_bytes())
            .expect("failed to write to stdin");
    }

    let output = child
        .wait_with_output()
        .expect("failed to wait on presslang");
    let mut result = String::from_utf8_lossy(&output.stdout).to_string();
    if !output.stderr.is_empty() {
        result.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    result
}

fn assert_output_contains(input: &str, expected: &str, test_name: &str) {
    let output = run_repl(input);
    assert!(
        output.contains(expected),
        "{}: expected output to contain {:?}, but got:\n--- OUTPUT ---\n{}\n--- END ---",
        test_name,
        expected,
        output
    );
}

#[test]
fn test_def_and_function_call() {
    assert_output_contains(
        "def (f(x))(x)\nf(2)\n",
        "Number(2",
        "def (f(x))(x); f(2) should return Number(2",
    );
}

#[test]
fn test_def_stores_body_correctly() {
    assert_output_contains(
        "def (f(x))(x)\n",
        "Defined: f(1) = x",
        "def (f(x))(x) should show body as 'x'",
    );
}

#[test]
fn test_def_with_multiple_params() {
    assert_output_contains(
        "def (add(a,b))(a)\nadd(1,2)\n",
        "Number(1",
        "def (add(a,b))(a); add(1,2) should return Number(1",
    );
}

#[test]
fn test_let_binding() {
    assert_output_contains(
        "let(x=3; x)\n",
        "Number(3",
        "let(x=3; x) should evaluate to Number(3",
    );
}

#[test]
fn test_if_truthy() {
    assert_output_contains(
        "if(1)(42)\n",
        "Number(42",
        "if(1)(42) should return Number(42",
    );
}

#[test]
fn test_if_truthy_with_parens() {
    assert_output_contains("if(1)(2)\n", "Number(2", "if(1)(2) should return Number(2");
}

#[test]
fn test_if_falsy_with_else() {
    assert_output_contains(
        "if(0)(1)else(2)\n",
        "Number(2",
        "if(0)(1)else(2) should return Number(2",
    );
}

#[test]
fn test_if_falsy_no_else() {
    assert_output_contains("if(0)(1)\n", "Null", "if(0)(1) should return Null");
}

#[test]
fn test_loop_zero_iterations() {
    assert_output_contains("loop(0)(42)\n", "Null", "loop(0)(42) should return Null");
}

#[test]
fn test_steal() {
    // `steal()` is install-only; the interpreter no longer integrates installed
    // libraries.
    assert_output_contains(
        "steal( std @ js )\n",
        "Null",
        "steal( std @ js ) should be accepted as a no-op registration form",
    );
}

#[test]
fn test_foreign_call() {
    // `func(args)@lang` is the only integration point, and its compiled bridge is
    // `press_foreign`; the interpreted path is now a stub.
    assert_output_contains(
        "steal( random @ py )\nrandom(1, 10)@py\n",
        "Null",
        "steal( random @ py ); random(1, 10)@py should be accepted as a no-op foreign call",
    );
}

#[test]
fn test_number_literal() {
    assert_output_contains("42\n", "Number(42", "42 should return Number(42");
}

#[test]
fn test_string_literal() {
    assert_output_contains(
        "\"hello\"\n",
        "hello",
        "\"hello\" should return a string containing hello",
    );
}

#[test]
fn test_boolean_true() {
    assert_output_contains("true\n", "Boolean(true", "true should return Boolean(true");
}

#[test]
fn test_boolean_false() {
    assert_output_contains(
        "false\n",
        "Boolean(false",
        "false should return Boolean(false",
    );
}

#[test]
fn test_null() {
    assert_output_contains("null\n", "Null", "null should return Null");
}

/// Note: loop(1)(42) is an infinite loop by design — condition 1 is always truthy.
/// We do not test it here because it would hang the test runner.
#[test]
fn test_def_body_is_evaluated_in_fresh_scope() {
    // f(10) should return Number(10) — the param x is bound to 10 in a fresh scope
    assert_output_contains(
        "def (f(x))(x)\nf(10)\n",
        "Number(10",
        "f(10) should return Number(10)",
    );
}

#[test]
fn test_update_binds_and_references_variable() {
    assert_output_contains(
        "update(x = 5)\nx\n",
        "Number(5",
        "update(x = 5); x should return Number(5)",
    );
}

#[test]
fn test_update_rebinds_existing_variable() {
    assert_output_contains(
        "update(x = 1)\nx\nupdate(x = 2)\nx\n",
        "Number(2",
        "update(x = 1); x; update(x = 2); x should return Number(2)",
    );
}

#[test]
fn test_unknown_call_does_not_produce_a_number() {
    // Output comes only from stolen languages; an unknown call has no special form.
    let output = run_repl("not_defined(42)\n");
    assert!(
        !output.contains("Number(42"),
        "not_defined(42) must not produce Number(42), got:\n{}\n",
        output
    );
}

#[test]
fn test_negation_of_variable() {
    assert_output_contains(
        "update(x = 5)\n-x\n",
        "Number(-5",
        "update(x = 5); -x should return Number(-5)",
    );
}

#[test]
fn test_negation_of_literal() {
    assert_output_contains("-3\n", "Number(-3", "-3 should return Number(-3)");
}

#[test]
fn test_negation_in_expression() {
    assert_output_contains("-1 + 2\n", "Number(1", "-1 + 2 should return Number(1)");
}

#[test]
fn test_negation_with_space() {
    assert_output_contains("- 3\n", "Number(-3", "- 3 should return Number(-3)");
}
