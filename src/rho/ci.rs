use super::*;

/// `rho CI ...`: non-interactive commands for CI jobs.
///
/// Every command checks the CI verification key from `rho.list` before it
/// changes anything. `rho CI` never opens a TUI and never asks a yes/no
/// question.
pub(super) fn cmd_ci(args: &[String]) {
    let Some(command) = args.first().map(String::as_str) else {
        ci_usage();
        std::process::exit(2);
    };
    let rest = &args[1..];
    match command {
        "help" | "--help" | "-h" => ci_usage(),
        "--build" => ci_build(rest),
        "install" => ci_install(rest),
        "remove" => ci_remove(rest),
        "plug" => ci_plug(rest),
        "unplug" => ci_unplug(rest),
        other => {
            eprintln!("Error: unknown rho CI command: {other}");
            ci_usage();
            std::process::exit(2);
        }
    }
}

fn ci_usage() {
    println!("rho CI - non-interactive commands for CI");
    println!();
    println!("Usage:");
    println!("  rho CI --build <file> <key> [--release] [--refresh]");
    println!("  rho CI install <@lang> <key>");
    println!("  rho CI remove <@lang> <key>");
    println!("  rho CI plug <github-link> <key>");
    println!("  rho CI unplug <plugin-name> <key>");
    println!();
    println!("Every command checks <key> against the `key` field in rho.list.");
    println!("A key needs at least 20 characters, 10 letters, 5 digits and 5 special symbols.");
    println!("Exit codes: 0 = ok, 2 = wrong command line, 3 = CI key check failed.");
}

/// Exit code for a failed CI verification key check.
const KEY_CHECK_FAILED: i32 = 3;

/// Print a detailed CI key error and stop.
fn fail_key(message: &str) -> ! {
    eprintln!("Error: CI key check failed.");
    for line in message.lines() {
        eprintln!("  {line}");
    }
    eprintln!();
    eprintln!("Nothing was changed.");
    std::process::exit(KEY_CHECK_FAILED);
}

/// Read the key from `rho.list` in `root` and compare it with `given`.
fn verify_key(root: &Path, given: &str) {
    let list_path = root.join("rho.list");
    if !list_path.is_file() {
        fail_key(&format!(
            "Cannot find {}.\nNo rho.list exists in the project folder {}.\nRun `rho init` there, or create rho.list with a `key` field.",
            list_path.display(),
            root.display()
        ));
    }
    let list = match read_existing_rho_list(root) {
        Some(list) => list,
        None => fail_key(&format!(
            "Cannot read {}.\nThe file exists but is not valid JSON in the rho.list format.\nFix the JSON syntax, or run `rho init` in a new folder and copy its rho.list.",
            list_path.display()
        )),
    };
    let Some(expected) = list.key.as_deref().map(str::trim).filter(|key| !key.is_empty()) else {
        fail_key(&format!(
            "{} has no `key` field.\nAdd a `key` field to that file, for example:\n  \"key\": \"MyCiKey2027!@#$%^&*5\"\nA key needs at least 20 characters: 10 letters, 5 digits and 5 special symbols.",
            list_path.display()
        ));
    };
    if let Err(rule) = press::ecosystem::validate_ci_key(expected) {
        fail_key(&format!(
            "The `key` in {} is not valid: {}.\nEdit that `key` so it has at least 20 characters: 10 letters, 5 digits and 5 special symbols.",
            list_path.display(),
            rule
        ));
    }
    if given != expected {
        fail_key(&format!(
            "The key you passed does not match the `key` in {}.\nPass the exact value of the `key` field from that file as the last argument.\nCheck for extra quotes, spaces or a missing character.",
            list_path.display()
        ));
    }
}

fn ci_build(rest: &[String]) {
    let mut build_args: Vec<String> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--release" | "--refresh" | "--json" | "--timings" | "--timings=json"
            | "--dump-ir" | "--dump-wasm-ir" | "--keep-intermediates" | "--debug" => {
                build_args.push(arg.clone());
            }
            "--jobs" | "--codegen-units" => {
                let value = iter.next().cloned().unwrap_or_default();
                build_args.push(arg.clone());
                build_args.push(value);
            }
            other if other.starts_with("--jobs=") || other.starts_with("--codegen-units=") => {
                build_args.push(arg.clone());
            }
            other if other.starts_with('-') => {
                eprintln!("Error: unknown rho CI build option `{other}`");
                std::process::exit(2);
            }
            other => positionals.push(other.to_string()),
        }
    }
    if positionals.len() != 2 {
        eprintln!("Error: usage: rho CI --build <file> <key> [--release] [--refresh]");
        std::process::exit(2);
    }
    let file = positionals[0].clone();
    let key = positionals[1].clone();
    let (root, _) = match resolve_project(Some(&file)) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };
    verify_key(&root, &key);
    let mut forwarded = vec![file];
    forwarded.extend(build_args);
    cmd_build(&forwarded);
}

fn ci_two_args(rest: &[String], usage: &str) -> (String, String) {
    if rest.len() != 2 {
        eprintln!("Error: usage: {usage}");
        std::process::exit(2);
    }
    (rest[0].clone(), rest[1].clone())
}

fn ci_install(rest: &[String]) {
    let (lang_arg, key) = ci_two_args(rest, "rho CI install <@lang> <key>");
    let root = project_root();
    verify_key(&root, &key);
    let lang = lang_arg.trim_start_matches('@');
    let def = match press::ecosystem::resolve_language(lang) {
        Ok(def) => def,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = ensure_toolchains(&root) {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
    let store = EnvironmentStore::from_env();
    let (progress, _updates) = rho_ui::Progress::new();
    let entries = vec![RhoEntry {
        language: def.key.clone(),
        library: press::modules::BUILTINS_LIBRARY.to_string(),
        command: None,
    }];
    match install_language_sandbox(&progress, &store, &root, &def.key, &entries) {
        Ok(()) => println!("installed language environment {lang} at {}", store.language_dir(&def.key).display()),
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

fn ci_remove(rest: &[String]) {
    let (lang_arg, key) = ci_two_args(rest, "rho CI remove <@lang> <key>");
    let root = project_root();
    verify_key(&root, &key);
    let lang = lang_arg.trim_start_matches('@');
    let canonical = press::ecosystem::resolve_language(lang)
        .map(|def| def.key)
        .unwrap_or_else(|_| lang.to_string());
    let store = EnvironmentStore::from_env();
    match store.clear_language(&canonical) {
        Ok(()) => println!("removed language environment {canonical}"),
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

/// Accept `https://github.com/<owner>/<repo>` (with or without `.git`, a
/// trailing slash, or a sub-path such as `/releases`).
fn parse_github_repo(link: &str) -> Result<(String, String), String> {
    let trimmed = link.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("github.com/"))
        .ok_or_else(|| format!("`{link}` is not a GitHub link"))?;
    let mut parts = rest.split('/');
    let owner = parts.next().unwrap_or("").trim();
    let repo = parts.next().unwrap_or("").trim().trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() {
        return Err(format!(
            "`{link}` must name a GitHub repository, for example https://github.com/owner/repo"
        ));
    }
    Ok((owner.to_string(), repo.to_string()))
}

fn curl_get(url: &str, dest: Option<&Path>) -> Result<Vec<u8>, String> {
    let mut command = Command::new("curl");
    command.args(["-fsSL", "--max-time", "120"]);
    if let Some(dest) = dest {
        command.arg("-o").arg(dest);
    }
    command.arg(url);
    let output = command
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "download failed ({url}): {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn ci_plug(rest: &[String]) {
    let (link, key) = ci_two_args(rest, "rho CI plug <github-link> <key>");
    let root = project_root();
    verify_key(&root, &key);
    let (owner, repo) = match parse_github_repo(&link) {
        Ok(repo) => repo,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };
    let api = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
    let body = match curl_get(&api, None) {
        Ok(body) => String::from_utf8_lossy(&body).to_string(),
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };
    let release = match parse_release(&body) {
        Ok(release) => release,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };
    let Some(asset) = release
        .assets
        .iter()
        .find(|asset| asset.name.ends_with(press::plugins::PLUGIN_EXTENSION))
    else {
        eprintln!(
            "Error: latest release {} of {owner}/{repo} has no *{} asset",
            release.tag,
            press::plugins::PLUGIN_EXTENSION
        );
        std::process::exit(1);
    };
    let dir = std::env::temp_dir().join(format!("rho-ci-plug-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("Error: cannot create {}: {e}", dir.display());
        std::process::exit(1);
    }
    let path = dir.join(&asset.name);
    let result = curl_get(&asset.url, Some(&path))
        .and_then(|_| press::plugins::install(&EnvironmentStore::from_env(), &path, true, true));
    let _ = fs::remove_dir_all(&dir);
    match result {
        Ok(plugin) => println!(
            "installed plugin {} {} from {} ({owner}/{repo} {})",
            plugin.manifest.tag, plugin.manifest.version, plugin.dir.display(), release.tag
        ),
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

fn ci_unplug(rest: &[String]) {
    let (name, key) = ci_two_args(rest, "rho CI unplug <plugin-name> <key>");
    let root = project_root();
    verify_key(&root, &key);
    let store = EnvironmentStore::from_env();
    match press::plugins::remove(&store, &name, None) {
        Ok(removed) => {
            for path in removed {
                println!("removed {}", path.display());
            }
        }
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    }
}

/// `rho clean`: delete generated build files and stale environment markers.
pub(super) fn cmd_clean() {
    let root = project_root();
    let store = EnvironmentStore::from_env();
    let languages: Vec<String> = read_existing_rho_list(&root)
        .map(|list| list.languages.keys().cloned().collect())
        .unwrap_or_default();
    if let Err(e) = refresh_generated_caches(&root, &store, &languages) {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
    let _ = fs::remove_file(source_stamp_path(&root));
    println!("cleaned generated files in {}", root.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_links() {
        assert_eq!(
            parse_github_repo("https://github.com/press-lang/weather").unwrap(),
            ("press-lang".to_string(), "weather".to_string())
        );
        assert_eq!(
            parse_github_repo("https://github.com/press-lang/weather.git/").unwrap(),
            ("press-lang".to_string(), "weather".to_string())
        );
        assert!(parse_github_repo("https://example.com/a/b").is_err());
    }

    #[test]
    fn key_shape_is_enforced() {
        assert!(press::ecosystem::validate_ci_key("AbCdEfGhIj12345!@#$%").is_ok());
        assert!(press::ecosystem::validate_ci_key("short").is_err());
        assert!(press::ecosystem::validate_ci_key("AbCdEfGhIj1234!@#$%").is_err());
        assert!(press::ecosystem::validate_ci_key("AbCdEfGhIj1234567890").is_err());
        let generated = press::ecosystem::generate_ci_key();
        assert!(press::ecosystem::validate_ci_key(&generated).is_ok(), "{generated}");
    }
}
