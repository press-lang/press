use press::parser::Environment;
#[allow(dead_code)]
fn main() {
  for src in ["def (f(x))(x + 1)", "x + 1"] {
    let mut env = Environment { variables: std::collections::HashMap::new(), functions: std::collections::HashMap::new(), tags: Default::default(), tagged_functions: Default::default() };
    println!("{} => {:?}", src, press::parse_def(src, 0, &mut env).or_else(|e| press::parse_expr(src, 0).map_err(|_| e)));
  }
}