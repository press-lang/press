use press::{
    expr_to_string, parse_def, parse_expr, parse_if, parse_import, parse_let, parse_loop,
    parse_return, parse_steal, Expr,
};
use std::io::{self, Write};

/// Build the whole-program function list for the static type checker from
/// the interpreter environment.
fn function_defs(interp: &press::Interp) -> Vec<(String, Vec<String>, Expr)> {
    let mut defs: Vec<(String, Vec<String>, Expr)> = interp
        .env
        .functions
        .iter()
        .map(|(name, f)| (name.clone(), f.params.clone(), (*f.body).clone()))
        .collect();
    let mut tagged: Vec<(String, Vec<String>, Expr)> = interp
        .env
        .tagged_functions
        .iter()
        .filter(|((_, name), _)| !defs.iter().any(|(n, _, _)| n == name))
        .map(|((_, name), f)| (name.clone(), f.params.clone(), (*f.body).clone()))
        .collect();
    tagged.sort_by(|a, b| a.0.cmp(&b.0));
    defs.extend(tagged);
    defs
}

/// Run the static type checker on one REPL input. Variables already bound in
/// the REPL are treated as dynamic (`Any`), matching how earlier inputs were
/// evaluated.
fn check(interp: &press::Interp, ex: &Expr) -> Result<(), String> {
    let defs = function_defs(interp);
    let vars: Vec<String> = interp.env.variables.keys().cloned().collect();
    press::types::check_input(&defs, &vars, ex)
}

/// Type-check and evaluate one input, printing the result with `label` as the
/// success prefix and `err_label` as the error prefix.
fn eval_checked(interp: &mut press::Interp, ex: &Expr, label: &str, err_label: &str) {
    if let Err(e) = check(interp, ex) {
        println!("Type: {}", e);
        return;
    }
    match interp.eval(ex) {
        Ok(v) => println!("{}{:?}", label, v),
        Err(e) => println!("{}{}", err_label, e),
    }
}

fn repl() {
    let mut interp = press::Interp::new();
    println!("Press Language (REPL for ad-hoc evaluation; build with `rho build`)");
    loop {
        print!("press> ");
        io::stdout().flush().unwrap();
        let mut inpt = String::new();
        match std::io::stdin().read_line(&mut inpt) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let inpt = press::parser::strip_line_comment(inpt.trim()).trim();
        if inpt.is_empty() {
            continue;
        }
        if inpt == "exit" || inpt == "quit" {
            break;
        }
        if press::parser::is_def_start(inpt) {
            let trimmed = inpt.trim_start().trim();
            let prev_funcs = interp.env.functions.clone();
            let prev_tagged = interp.env.tagged_functions.clone();
            match parse_def(trimmed, 0, &mut interp.env) {
                Ok((ex, end)) => {
                    let rest = &trimmed[end..].trim();
                    if !rest.is_empty() {
                        println!("Parse: trailing input after def");
                        continue;
                    }
                    if let Err(e) = check(&interp, &Expr::Null) {
                        interp.env.functions = prev_funcs;
                        interp.env.tagged_functions = prev_tagged;
                        println!("Type: {}", e);
                        continue;
                    }
                    match ex {
                        Expr::FunctionDef(name, _params, _body) => {
                            let func_name = name.clone();
                            if let Some(ef) = interp.env.functions.get(&func_name) {
                                println!(
                                    "Defined: {}({}) = {}",
                                    func_name,
                                    ef.params.len(),
                                    expr_to_string(&ef.body)
                                );
                            } else {
                                println!("Defined: {}", func_name);
                            }
                        }
                        Expr::TaggedFunctionDef {
                            tag,
                            name,
                            params,
                            body,
                        } => {
                            println!(
                                "Defined: {}({})@{} = {}",
                                name,
                                params.len(),
                                tag,
                                expr_to_string(&body)
                            );
                        }
                        Expr::TagDef(tag) => {
                            println!("Created tag: @{}", tag);
                        }
                        _ => {}
                    }
                }
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        if inpt.starts_with("let ") || inpt.starts_with("let(") {
            match parse_let(inpt, 0) {
                Ok((ex, end)) => {
                    let rest = &inpt[end..].trim();
                    if !rest.is_empty() {
                        println!("Parse: trailing input after let");
                        continue;
                    }
                    eval_checked(&mut interp, &ex, "Defined: ", "Error: ");
                    continue;
                }
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        if inpt.starts_with("update") {
            match press::parse_update(inpt, 0) {
                Ok((ex, end)) => {
                    let rest = &inpt[end..].trim();
                    if !rest.is_empty() {
                        println!("Parse: trailing input after update");
                        continue;
                    }
                    eval_checked(&mut interp, &ex, "Updated: ", "Error: ");
                    continue;
                }
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        if inpt.starts_with("import(") {
            match parse_import(inpt, 0) {
                Ok((ex, end)) => {
                    let rest = &inpt[end..].trim();
                    if !rest.is_empty() {
                        println!("Parse: trailing input after import()");
                        continue;
                    }
                    eval_checked(&mut interp, &ex, "Result: ", "Error: ");
                }
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        if inpt.starts_with("return(") {
            match parse_return(inpt, 0) {
                Ok((ex, end)) => {
                    let rest = &inpt[end..].trim();
                    if !rest.is_empty() {
                        println!("Parse: trailing input after return()");
                        continue;
                    }
                    eval_checked(&mut interp, &ex, "Result: ", "Error: ");
                }
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        if inpt.starts_with("loop")
            && (inpt.len() == 4
                || inpt.chars().nth(4) == Some(' ')
                || inpt.chars().nth(4) == Some('('))
        {
            match parse_loop(inpt, 0) {
                Ok((ex, _)) => eval_checked(&mut interp, &ex, "Result: ", "Error: "),
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        if inpt.starts_with("if")
            && (inpt.len() == 2
                || inpt.chars().nth(2) == Some(' ')
                || inpt.chars().nth(2) == Some('('))
        {
            match parse_if(inpt, 0) {
                Ok((ex, _)) => eval_checked(&mut interp, &ex, "Result: ", "Error: "),
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        if inpt.starts_with("steal(") {
            match parse_steal(inpt, 0) {
                Ok((ex, end)) => {
                    let rest = &inpt[end..].trim();
                    if !rest.is_empty() {
                        println!("Parse: trailing input after steal()");
                        continue;
                    }
                    eval_checked(&mut interp, &ex, "Result: ", "Error: ");
                }
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        match parse_expr(inpt, 0) {
            Ok((ex, end)) => {
                let rest = &inpt[end..].trim();
                if !rest.is_empty() {
                    println!("Parse: trailing input after expression");
                    continue;
                }
                eval_checked(&mut interp, &ex, "Result: ", "Err: ");
                continue;
            }
            Err(e) => println!("Parse: {}", e),
        }
    }
}

fn main() {
    repl();
}
