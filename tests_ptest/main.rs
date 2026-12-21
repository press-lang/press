fn main() {
    for src in [
        "let(m = { \"a\": 42 }; get(m, \"a\"))",
        "let(m = { \"a\": 42 });",
        "{ \"a\": 42 }",
    ] {
        match press::parse_expr(src, 0) {
            Ok((e, end)) => println!("OK {} end={} expr={}", src, end, press::expr::expr_to_string(&e)),
            Err(e) => println!("ERR {}: {}", src, e),
        }
    }
}
