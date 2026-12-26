//! `rho wiki <page>`: read the press wiki (GitHub wiki) as markdown.
//!
//! The command is non-interactive and prints the page markdown to stdout, so
//! coding agents can read the documentation with one command.

use super::*;

const WIKI_INDEX_URL: &str = "https://github.com/press-lang/press/wiki";
const WIKI_RAW_BASE: &str = "https://raw.githubusercontent.com/wiki/press-lang/press/";

/// `rho wiki <page>` / `rho wiki --list`.
pub(super) fn cmd_wiki(args: &[String]) {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        wiki_usage();
        return;
    }
    if args.first().map(String::as_str) == Some("--list") {
        if args.len() != 1 {
            wiki_usage();
            std::process::exit(1);
        }
        match fetch_index() {
            Ok(slugs) => {
                for slug in slugs {
                    println!("{slug}");
                }
            }
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    let page = args.join(" ").trim().to_string();
    if page.is_empty() {
        wiki_usage();
        std::process::exit(1);
    }
    match read_page(&page) {
        Ok((_slug, text)) => {
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
        }
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

fn wiki_usage() {
    println!("Usage: rho wiki <page>");
    println!("       rho wiki --list");
    println!();
    println!("Print one page of the press wiki (https://github.com/press-lang/press/wiki)");
    println!("as markdown to stdout. Page names are matched without regard to case;");
    println!("`Getting Started`, `getting-started` and `Getting-Started` are the same page.");
    println!();
    println!("Examples:");
    println!("  rho wiki Syntax");
    println!("  rho wiki \"getting started\"");
    println!("  rho wiki --list");
}

/// Lower-case key used to match page names: spaces and underscores become `-`.
fn normalize_page_key(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch == ' ' || ch == '\t' || ch == '_' || ch == '-' {
            if !out.is_empty() && !prev_dash {
                out.push('-');
                prev_dash = true;
            }
        } else if ch.is_alphanumeric() || ch == '.' {
            out.extend(ch.to_lowercase());
            prev_dash = false;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Candidate slug for a direct raw fetch, preserving the page name's case.
/// Returns `None` when the name has characters that are not valid in a wiki
/// page file name; the caller then resolves the page through the index.
fn direct_slug(page: &str) -> Option<String> {
    let trimmed = page.trim();
    if trimmed.is_empty() {
        return None;
    }
    let joined = trimmed.split_whitespace().collect::<Vec<_>>().join("-");
    if joined
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        Some(joined)
    } else {
        None
    }
}

/// Page slugs from the wiki index HTML: every `.../wiki/<Slug>` link with a
/// single path segment, sorted by name.
fn extract_page_slugs(html: &str) -> Vec<String> {
    let mut slugs: Vec<String> = Vec::new();
    let needle = "/wiki/";
    let mut rest = html;
    while let Some(pos) = rest.find(needle) {
        rest = &rest[pos + needle.len()..];
        let end = rest
            .find(|c: char| {
                matches!(c, '"' | '\'' | '#' | '?' | '&' | ' ' | '>' | '<') || c == '\\'
            })
            .unwrap_or(rest.len());
        let slug = &rest[..end];
        if slug.is_empty()
            || slug.starts_with('_')
            || slug.contains('/')
            || slug.contains(':')
        {
            continue;
        }
        if !slugs.iter().any(|s| s == slug) {
            slugs.push(slug.to_string());
        }
    }
    slugs.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
    slugs
}

fn fetch_page_raw(slug: &str) -> Result<Option<String>, String> {
    let url = format!("{WIKI_RAW_BASE}{slug}.md");
    let output = Command::new("curl")
        .args(["-fsSL", "--max-time", "30", &url])
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if output.status.success() {
        return Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()));
    }
    // curl exit code 22 is an HTTP error response (page not found).
    if output.status.code() == Some(22) {
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!("cannot fetch {url}: {}", stderr.trim()))
}

fn fetch_index() -> Result<Vec<String>, String> {
    let output = Command::new("curl")
        .args(["-fsSL", "--max-time", "30", WIKI_INDEX_URL])
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cannot fetch {WIKI_INDEX_URL}: {}", stderr.trim()));
    }
    let html = String::from_utf8_lossy(&output.stdout);
    let slugs = extract_page_slugs(&html);
    if slugs.is_empty() {
        return Err(format!("no wiki pages found at {WIKI_INDEX_URL}"));
    }
    Ok(slugs)
}

fn read_page(page: &str) -> Result<(String, String), String> {
    if let Some(slug) = direct_slug(page) {
        if let Some(text) = fetch_page_raw(&slug)? {
            return Ok((slug, text));
        }
    }
    let slugs = fetch_index()?;
    let key = normalize_page_key(page);
    if let Some(slug) = slugs.iter().find(|s| normalize_page_key(s) == key) {
        let text = fetch_page_raw(slug)?
            .ok_or_else(|| format!("wiki page `{slug}` is listed but its markdown was not found"))?;
        return Ok((slug.clone(), text));
    }
    Err(format!(
        "wiki page not found: `{page}` (run `rho wiki --list` to see all pages)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_names_match_without_case_spaces_or_underscores() {
        assert_eq!(normalize_page_key("Getting-Started"), "getting-started");
        assert_eq!(normalize_page_key("getting started"), "getting-started");
        assert_eq!(normalize_page_key("  Memory_ARC "), "memory-arc");
        assert_eq!(normalize_page_key("rho.list"), "rho.list");
        assert_eq!(normalize_page_key("rho agent"), "rho-agent");
    }

    #[test]
    fn direct_slug_sanitizes_whitespace_and_rejects_other_characters() {
        assert_eq!(direct_slug("Syntax").as_deref(), Some("Syntax"));
        assert_eq!(
            direct_slug("Getting Started").as_deref(),
            Some("Getting-Started")
        );
        assert_eq!(direct_slug("rho.list").as_deref(), Some("rho.list"));
        assert_eq!(direct_slug("what?"), None);
        assert_eq!(direct_slug("  "), None);
    }

    #[test]
    fn index_links_become_sorted_page_slugs() {
        let html = r#"<a href="/press-lang/press/wiki/Syntax">Syntax</a>
            <a href="/press-lang/press/wiki/Home/_history">history</a>
            <a href="https://github.com/press-lang/press/wiki/Getting-Started">Getting Started</a>
            <a href="/press-lang/press/wiki/Syntax#logical-lines">same page</a>
            <a href="/press-lang/press/wiki/rho.list">rho.list</a>
            <a href="/press-lang/press/wiki/Special:AllPages">special</a>"#;
        assert_eq!(
            extract_page_slugs(html),
            vec![
                "Getting-Started".to_string(),
                "rho.list".to_string(),
                "Syntax".to_string()
            ]
        );
    }
}
