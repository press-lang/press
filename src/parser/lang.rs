use super::*;
/// Parse `steal( library @ language [as alias] ["cmd"] )`.
///
/// Only the inline form is accepted: the `@ language` (plus an optional
/// `as alias` and an optional `"cmd"`) must appear inside the parens.
/// The `steal( lib ) @ lang` form is no longer valid and is rejected.
pub fn parse_steal(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let r = &i[pos + 5..];
    if !r.starts_with("(") {
        return Err("expected `(` after `steal`, e.g. `steal( lib @ python )`".to_string());
    }
    let r = &r[1..];
    let paren_end = r
        .find(')')
        .ok_or("missing closing `)` in `steal()`, e.g. `steal( lib @ python )`")?;

    let inside = r[..paren_end].trim();

    // Reject any text after the closing paren — that would be the old
    // "outside parens" form, which is no longer supported.
    let after_paren = r[paren_end + 1..].trim_start();
    if !after_paren.is_empty() {
        return Err(
            "extra text after `steal()`: `@language` must be inside the parens, e.g. `steal( lib @ python )`".to_string(),
        );
    }

    // `steal(*AUTO*)` infers Go modules; `steal(*AUTO* @ language)` does the
    // same for any language. Alias and custom command are not meaningful here.
    if inside.len() >= 6 && inside[..6].eq_ignore_ascii_case("*AUTO*") {
        let rest = inside[6..].trim();
        let language = if rest.is_empty() {
            crate::auto_steal::AUTO_LANGUAGE.to_string()
        } else if let Some(after_at) = rest.strip_prefix('@') {
            let (language, tail) = parse_lang_token(after_at)?;
            if !tail.trim().is_empty() {
                return Err(
                    "`steal(*AUTO* @ language)` accepts only one language; remove the alias or command"
                        .to_string(),
                );
            }
            language
        } else {
            return Err(
                "expected `steal(*AUTO*)` or `steal(*AUTO* @ language)`".to_string(),
            );
        };
        let total_end = pos + 5 + 1 + paren_end + 1;
        return Ok((
            Expr::Steal {
                library: crate::auto_steal::AUTO_LIBRARY.to_string(),
                language,
                command: None,
                alias: None,
            },
            total_end,
        ));
    }

    let at = inside.find('@');
    let (library, after_at) = match at {
        Some(idx) => (inside[..idx].trim().to_string(), Some(&inside[idx + 1..])),
        None => (inside.to_string(), None),
    };

    if !library
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '/' || c == '.')
    {
        return Err(format!(
            "invalid library name `{library}`; use letters, digits, `_`, `-`, `/`, or `.`"
        ));
    }

    let (language, alias, command) = match after_at {
        Some(after_at) if !after_at.is_empty() => parse_lang_alias_and_command(after_at)?,
        _ => {
            return Err(
                "expected `@ language` inside `steal()` — e.g. steal( lib @ python )".to_string(),
            );
        }
    };

    let total_end = pos + 5 + 1 + paren_end + 1;
    Ok((
        Expr::Steal {
            library,
            language,
            command,
            alias,
        },
        total_end,
    ))
}

/// Parse `use( library @ language )` — pull a stolen library's members into
/// scope without a full-module bind. No alias, no custom command.
pub fn parse_use(i: &str, pos: usize) -> Result<(Expr, usize), String> {
    let r = &i[pos + 3..];
    if !r.starts_with('(') {
        return Err("expected `(` after `use`, e.g. `use( lib @ python )`".to_string());
    }
    let r = &r[1..];
    let paren_end = r
        .find(')')
        .ok_or("missing closing `)` in `use()`, e.g. `use( lib @ python )`")?;
    let inside = r[..paren_end].trim();
    let after_paren = r[paren_end + 1..].trim_start();
    if !after_paren.is_empty() {
        return Err("extra text after `use()`; write `use( lib @ python )`".to_string());
    }
    let at = inside
        .find('@')
        .ok_or("expected `@ language` inside `use()` — e.g. use( lib @ python )".to_string())?;
    let library = inside[..at].trim().to_string();
    let language = inside[at + 1..].trim().to_string();
    if library.is_empty() || language.is_empty() {
        return Err("use() needs `library @ language`".to_string());
    }
    if language.contains(char::is_whitespace) || language.contains('"') {
        return Err(format!(
            "invalid language name `{language}`; write one name after `@`, e.g. `use( lib @ python )`"
        ));
    }
    let total_end = pos + 3 + 1 + paren_end + 1;
    Ok((Expr::Use { library, language }, total_end))
}

/// Language slot inside `steal()`: `language [as alias] ["cmd"]`.
pub(super) fn parse_lang_alias_and_command(
    rest: &str,
) -> Result<(String, Option<String>, Option<String>), String> {
    let (language, after_lang) = parse_lang_token(rest)?;
    let after_lang = after_lang.trim_start();
    // Optional `as alias` — the alias is a bare word, not a quoted string.
    let (alias, after_alias) = if strip_as_keyword(after_lang).is_some() {
        let rest = strip_as_keyword(after_lang).unwrap().trim_start();
        let alias_end = rest
            .find(|c: char| c.is_whitespace() || c == '"')
            .unwrap_or(rest.len());
        let alias = rest[..alias_end].trim().to_string();
        if alias.is_empty() || !alias.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err(format!(
                "invalid alias name `{alias}`; use letters, digits, or `_`, e.g. `as np`"
            ));
        }
        (Some(alias), rest[alias_end..].trim_start())
    } else {
        (None, after_lang)
    };
    let command = if let Some(first) = after_alias.chars().next() {
        if first == '"' {
            let close = after_alias[1..]
                .find('"')
                .ok_or("missing closing `\"` in the steal command string")?
                + 1;
            Some(after_alias[1..close].to_string())
        } else {
            return Err(format!(
                "unexpected text after steal(): \"{}\" — expected `as alias` or a quoted command",
                after_alias
            ));
        }
    } else {
        None
    };
    Ok((language, alias, command))
}

/// Split the leading language token off `rest`; return it plus the remainder.
pub(super) fn parse_lang_token(rest: &str) -> Result<(String, &str), String> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Err("expected a language after `@`, e.g. `steal( lib @ python )`".to_string());
    }
    let lang_end = rest
        .find(|c: char| c.is_whitespace() || c == '"')
        .unwrap_or(rest.len());
    let language = rest[..lang_end].trim().to_string();
    if language.is_empty() {
        return Err("expected a language after `@`, e.g. `steal( lib @ python )`".to_string());
    }
    Ok((language, &rest[lang_end..]))
}

/// If `rest` starts with the keyword `as` (followed by a boundary), return
/// the remainder after it.
pub(super) fn strip_as_keyword(rest: &str) -> Option<&str> {
    if !rest.starts_with("as") {
        return None;
    }
    let tail = &rest[2..];
    if tail.is_empty() {
        return None;
    }
    let next = tail.chars().next().unwrap();
    if next.is_whitespace() {
        Some(tail)
    } else {
        None
    }
}

