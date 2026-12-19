use press::{
    expr_to_string, parse_def, parse_expr, parse_if, parse_import, parse_let, parse_loop,
    parse_return, parse_steal, Expr,
};
use std::io::{self, Write};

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
        let inpt = inpt.trim();
        if inpt == "exit" || inpt == "quit" {
            break;
        }
        if press::parser::is_def_start(inpt) {
            let trimmed = inpt.trim_start().trim();
            match parse_def(trimmed, 0, &mut interp.env) {
                Ok((ex, end)) => {
                    let rest = &trimmed[end..].trim();
                    if !rest.is_empty() {
                        println!("Parse: trailing input after def");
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
                    match interp.eval(&ex) {
                        Ok(v) => println!("Defined: {:?}", v),
                        Err(e) => println!("Error: {}", e),
                    }
                    continue;
                }
                Err(e) => println!("Parse: {}", e),
            }
            continue;
        }
        if inpt.starts_with("update ") || inpt.starts_with("update(") {
            match press::parse_update(inpt, 0) {
                Ok((ex, end)) => {
                    let rest = &inpt[end..].trim();
                    if !rest.is_empty() {
                        println!("Parse: trailing input after update");
                        continue;
                    }
                    match interp.eval(&ex) {
                        Ok(v) => println!("Updated: {:?}", v),
                        Err(e) => println!("Error: {}", e),
                    }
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
                    match interp.eval(&ex) {
                        Ok(v) => println!("Result: {:?}", v),
                        Err(e) => println!("Error: {}", e),
                    }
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
                    match interp.eval(&ex) {
                        Ok(v) => println!("Result: {:?}", v),
                        Err(e) => println!("Error: {}", e),
                    }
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
                Ok((ex, _)) => match interp.eval(&ex) {
                    Ok(v) => println!("Result: {:?}", v),
                    Err(e) => println!("Error: {}", e),
                },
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
                Ok((ex, _)) => match interp.eval(&ex) {
                    Ok(v) => println!("Result: {:?}", v),
                    Err(e) => println!("Error: {}", e),
                },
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
                    match interp.eval(&ex) {
                        Ok(v) => println!("Result: {:?}", v),
                        Err(e) => println!("Error: {}", e),
                    }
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
                match interp.eval(&ex) {
                    Ok(v) => println!("Result: {:?}", v),
                    Err(e) => println!("Err: {}", e),
                }
                continue;
            }
            Err(e) => println!("Parse: {}", e),
        }
    }
}

fn main() {
    repl();
}
