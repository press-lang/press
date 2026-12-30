pub use press::parser::Environment;
pub use press::{
    parse_def as press_parse_def, parse_if, parse_let, parse_loop, Expr, Function, Interp,
    LetBinding, Value,
};

/// Helper: create a fresh interpreter
pub fn new_interp() -> Interp {
    Interp::new()
}

/// Helper: create a fresh interpreter from a pre-populated environment.
pub fn interp_from_env(env: Environment) -> Interp {
    Interp {
        env,
        foreign: press::ForeignRegistry::default(),
        scope: press::resolve::Scope::default(),
        import_stack: Vec::new(),
        return_value: None,
        heap_arrays: Vec::new(),
        heap_objects: Vec::new(),
        heap_allocs: 0,
        roots: Vec::new(),
        last_result: None,
        eval_depth: 0,
    }
}

/// Parse one expression and evaluate it in a fresh interpreter.
pub fn eval_str(source: &str) -> Value {
    let mut interp = new_interp();
    let (expr, _) = press::parse_expr(source, 0).expect("parse_expr failed");
    interp.eval(&expr).expect("eval failed")
}

/// Helper: parse a def without side effects by using a throwaway env,
/// then return the parsed Expr and the function stored in the env.
pub fn parse_def_test(input: &str) -> (Expr, Function) {
    let mut env = Environment {
        variables: std::collections::HashMap::new(),
        functions: std::collections::HashMap::new(),
        tags: Default::default(),
        tagged_functions: Default::default(),
    };
    let (expr, _) = press_parse_def(input, 0, &mut env).expect("parse_def failed");
    let func_name = match &expr {
        Expr::FunctionDef(name, _, _) => name.clone(),
        _ => panic!("parse_def did not return FunctionDef"),
    };
    let func = env
        .functions
        .get(&func_name)
        .expect("function not stored")
        .clone();
    (expr, func)
}

