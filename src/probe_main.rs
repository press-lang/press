use press::parser::Environment;
use press::parse_def;
fn main() {
  for src in ["def (f(x))(x + 1)", "def (f(x))(x)", "def (f()) (1)"] {
    let mut env = Environment { variables: std::collections::HashMap::new(), functions: std::collections::HashMap::new(), tags: Default::default(), tagged_functions: Default::default() };
    println!("{:?} => {:?}", src, parse_def(src, 0, &mut env).map(|(e,n)| (format!("{:?}", e), n)));
  }
}