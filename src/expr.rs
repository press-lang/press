use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Number(f64),
    String(String),
    Boolean(bool),
    Null,
    Array(std::rc::Rc<std::cell::RefCell<Vec<Value>>>),
    /// Keyed object (map/struct): an ordered vector of `(string key, value)`
    /// pairs. Mirrors the codegen/runtime layout `[count][key, value]*count`
    /// under `TAG_OBJECT`.
    Object(std::rc::Rc<std::cell::RefCell<Vec<(String, Value)>>>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct LetBinding {
    pub name: String,
    pub default: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub name: String,
    pub params: Vec<String>,
    pub body: Box<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Ge => ">=",
            BinOp::Gt => ">",
        }
    }

    /// Precedence: higher binds tighter. All comparison operators share the
    /// lowest precedence, additive operators are in the middle, and
    /// multiplicative operators bind tightest. Operators are left-associative.
    pub fn precedence(self) -> u8 {
        match self {
            BinOp::Mul | BinOp::Div => 2,
            BinOp::Add | BinOp::Sub => 1,
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Number(f64),
    String(String),
    Boolean(bool),
    Null,
    Variable(String),
    /// Keyed object literal: `{ "k1": v1, "k2": v2, ... }`. Keys are string
    /// literals; both maps and structs are represented by this one type.
    Object(Vec<(String, Box<Expr>)>),
    Neg(Box<Expr>),
    Let {
        bindings: Vec<LetBinding>,
        body: Box<Expr>,
    },
    FunctionDef(String, Vec<String>, Box<Expr>),
    /// `def(@tag)` — create a new tag.
    TagDef(String),
    /// `def (name(params)@tag)(body)` — a function defined under a tag.
    TaggedFunctionDef {
        tag: String,
        name: String,
        params: Vec<String>,
        body: Box<Expr>,
    },
    FunctionCall(String, Vec<Expr>),
    IfCond(Box<Expr>, Box<Expr>, Option<Box<Expr>>),
    /// `try(body)(handler)` — evaluate `body`; if it yields an error value,
    /// bind the message to `err` and evaluate `handler` instead.
    Try {
        body: Box<Expr>,
        handler: Box<Expr>,
    },
    /// The standard foreign-call shape: every call into an external-language
    /// library is written as `function(args)@lang`. The `@lang` tag is mandatory
    /// and addresses the installed language ecosystem that implements the call.
    ForeignCall {
        function: String,
        args: Vec<Expr>,
        language: String,
    },
    /// Library/binding registration form. `steal{}` only records the library and
    /// language for install by `rho`; it does not integrate the library.
    /// The runtime integration point for `func(args)@lang` is `ForeignCall` below.
    Steal {
        library: String,
        language: String,
        command: Option<String>,
        /// Optional local rename: `steal( numpy @ python as np )`.
        /// The alias participates in name resolution like a press-scope name.
        alias: Option<String>,
    },
    /// `use( lib @ lang )` — pull a stolen library's members into scope
    /// without a full-module bind. Members resolve like steal heads but rank
    /// below them; ambiguity is still a compile error.
    Use {
        library: String,
        language: String,
    },
    Loop {
        condition: Box<Expr>,
        body: Box<Expr>,
    },
    Block(Vec<Expr>),
    BinaryOp {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Update {
        name: String,
        value: Box<Expr>,
    },
    /// `import( module )` - import a PRESS module by project-relative path.
    /// The `functions` map holds the imported functions, merged into the
    /// importer's environment at evaluation/compile time.
    Import {
        module: String,
        functions: HashMap<String, Function>,
    },
    /// `return( expr )` - explicit return from a function.
    Return(Box<Expr>),
}

pub fn expr_to_string(expr: &Expr) -> String {
    match expr {
        Expr::Number(n) => n.to_string(),
        Expr::String(s) => expr_to_string_str(s),
        Expr::Boolean(b) => b.to_string(),
        Expr::Null => "null".to_string(),
        Expr::Variable(name) => name.clone(),
            Expr::Object(pairs) => {
                let ps = pairs
                    .iter()
                    .map(|(k, v)| format!("{}: {}", expr_to_string_str(k), expr_to_string(v)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{{{}}}", ps)
            }
        Expr::Neg(e) => format!("(- {})", expr_to_string(e)),
        Expr::Let { bindings, body } => {
            let bs = bindings
                .iter()
                .map(let_binding_to_string)
                .collect::<Vec<_>>()
                .join(", ");
            format!("let({{{}}}; {})", bs, expr_to_string(body))
        }
        Expr::FunctionDef(name, params, body) => {
            let ps = params.join(", ");
            format!("def ({}({}))({})", name, ps, expr_to_string(body))
        }
        Expr::TagDef(tag) => format!("def(@{})", tag),
        Expr::TaggedFunctionDef {
            tag,
            name,
            params,
            body,
        } => {
            let ps = params.join(", ");
            format!("def ({}({})@{}) ({})", name, ps, tag, expr_to_string(body))
        }
        Expr::FunctionCall(name, args) => {
            let as_ = args
                .iter()
                .map(expr_to_string)
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}({})", name, as_)
        }
        Expr::Try { body, handler } => {
            format!("try({})({})", expr_to_string(body), expr_to_string(handler))
        }
        Expr::IfCond(c, tb, fb) => {
            if let Some(fb) = fb.as_ref() {
                format!(
                    "if ({}) ({})else({})",
                    expr_to_string(c),
                    expr_to_string(tb),
                    expr_to_string(fb)
                )
            } else {
                format!("if ({}) ({})", expr_to_string(c), expr_to_string(tb))
            }
        }
        Expr::ForeignCall {
            function,
            args,
            language,
        } => {
            let as_ = args
                .iter()
                .map(expr_to_string)
                .collect::<Vec<_>>()
                .join(", ");
            format!("{}({})@{}", function, as_, language)
        }
        Expr::Steal {
            library,
            language,
            command,
            alias,
        } => {
            if crate::auto_steal::is_auto_library(library) {
                if language.eq_ignore_ascii_case(crate::auto_steal::AUTO_LANGUAGE) {
                    return "steal(*AUTO*)".to_string();
                }
                return format!("steal(*AUTO* @ {})", language);
            }
            let base = if let Some(a) = alias {
                format!("steal({}@{} as {})", library, language, a)
            } else if let Some(cmd) = command {
                format!("steal({}@{} \"{}\") (install-only)", library, language, cmd)
            } else {
                format!("steal({}@{}) (install-only)", library, language)
            };
            base
        }
        Expr::Use { library, language } => {
            format!("use({}@{})", library, language)
        }
        Expr::Loop { condition, body } => format!(
            "loop ({}) ({})",
            expr_to_string(condition),
            expr_to_string(body)
        ),
        Expr::Block(block) => {
            let items = block
                .iter()
                .map(expr_to_string)
                .collect::<Vec<_>>()
                .join("; ");
            format!("({})", items)
        }
        Expr::BinaryOp { op, left, right } => {
            format!(
                "({} {} {})",
                expr_to_string(left),
                op.symbol(),
                expr_to_string(right)
            )
        }
        Expr::Update { name, value } => {
            format!("update({} = {})", name, expr_to_string(value))
        }
        Expr::Import { module, .. } => format!("import({})", module),
        Expr::Return(e) => format!("return({})", expr_to_string(e)),
    }
}

fn expr_to_string_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    out.push_str(s);
    out.push('"');
    out
}

fn let_binding_to_string(b: &LetBinding) -> String {
    if let Some(default) = &b.default {
        format!("{} = {}", b.name, expr_to_string(default))
    } else {
        b.name.clone()
    }
}

pub struct Environment {
    pub variables: HashMap<String, Value>,
    pub functions: HashMap<String, Function>,
}
