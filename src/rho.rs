use press::ecosystem::{LanguageDef, RhoEntry, RhoList};
use press::environment::EnvironmentStore;
use press::rho_scan::collect_steals_from_text;
use rayon::prelude::*;
mod rho_agent;
mod rho_dictionary;
mod rho_plugin;
mod rho_ui;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static BUILD_COUNTER: AtomicU64 = AtomicU64::new(0);

fn main() {
    prepend_exe_dir_to_path();
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && args[1] == "--agent" {
        cmd_agent_mode(&args[2..]);
        return;
    }
    if args.len() >= 2 {
        dispatch(&args[1..]);
        return;
    }
    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        match rho_ui::run_menu() {
            Ok(Some(argv)) => {
                match argv.first().map(String::as_str) {
                    Some("manage") => cmd_manage(),
                    Some("update") => cmd_update(),
                    _ => dispatch(&argv),
                }
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
    } else {
        print_usage();
    }
}

/// Make companion tools built next to `rho` (such as the default WASM
/// frontend `wasm_frontend_default`) visible to the registry tool checks and
/// to the child processes that run them, without requiring the build
/// directory on the caller's PATH.
fn prepend_exe_dir_to_path() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let old = std::env::var_os("PATH").unwrap_or_default();
    let mut paths = vec![dir.to_path_buf()];
    paths.extend(std::env::split_paths(&old));
    if let Ok(joined) = std::env::join_paths(paths) {
        std::env::set_var("PATH", joined);
    }
}

fn dispatch(args: &[String]) {
    match args[0].as_str() {
        "help" | "--help" | "-h" => cmd_help(),
        "build" => cmd_build(&args[1..]),
        "ci" => cmd_ci(&args[1..]),
        "clean" => cmd_clean(),
        "init" => cmd_init(),
        "code" => cmd_code(&args[1..]),
        "wiki" => cmd_wiki(&args[1..]),
        other => {
            eprintln!("Unknown command: {other}");
            print_usage();
            std::process::exit(1);
        }
    }
}

fn print_usage() {
    println!("rho - build and manage press projects");
    println!();
    println!("Usage:");
    println!(
        "  rho init            Create the project layout (pressSRC/main.pressl and rho.list)"
    );
    println!(
        "                      in the current directory; refuses if they already exist"
    );
    println!(
        "  rho build           Build the project in the current directory (pressSRC/main.pressl,"
    );
    println!(
        "                      or main.pressl). Scans .pressl files for steal()/use(), writes"
    );
    println!("                      rho.list and pressINDEX/, installs or reuses the language");
    println!(
        "                      libraries in the global store ($HOME/.rho, or $PRESS_RHO_HOME),"
    );
    println!(
        "                      compiles the needed shims/plugins, and links ./press via LLVM."
    );
    println!("  rho code [<prompt>] Write Press code with a coding agent that reads the Press");
    println!("                      dictionary (language plus installed plugins); with no prompt");
    println!("                      in a terminal, type the prompt in a full-screen prompt view");
    println!("  rho wiki <page>     Print one page of the press wiki as markdown to stdout;");
    println!("                      `rho wiki --list` lists all page names. Page names match");
    println!("                      without regard to case, spaces or dashes.");
    println!("  rho CI <command>    Non-interactive commands for CI, guarded by the `key` in");
    println!("                      rho.list: `rho CI --build <file> <key> [--release]`,");
    println!("                      `rho CI install <@lang> <key>`, `rho CI remove <@lang> <key>`,");
    println!("                      `rho CI plug <github-link> <key>`, `rho CI unplug <name> <key>`");
    println!("  rho clean           Delete generated build files and stale environment markers");
    println!("  rho help            Show this guide");
    println!("  rho                 (in a terminal) Choose init, build, code, manage, update, or help from a menu");
    println!("                      Plugins and language environments are managed only from the");
    println!("                      interactive menu; there is no `rho manage` command.");
    println!();
    println!("Examples:");
    println!("  rho build");
    println!("  rho");
}


#[path = "rho/agent.rs"]
mod agent;
#[path = "rho/update.rs"]
mod update;
#[path = "rho/build/mod.rs"]
mod build;
#[path = "rho/ci.rs"]
mod ci;
#[path = "rho/code.rs"]
mod code;
#[path = "rho/manage.rs"]
mod manage;
#[path = "rho/project.rs"]
mod project;
#[path = "rho/toolchains.rs"]
mod toolchains;
#[path = "rho/wiki.rs"]
mod wiki;

use agent::*;
use update::*;
use build::*;
use ci::*;
use code::*;
use manage::*;
use project::*;
use toolchains::*;
use wiki::*;

fn cmd_help() {
    print_usage();
}


#[cfg(test)]
mod tests {
    use super::*;
    use press::environment::EnvironmentStore;

    #[test]
    fn build_error_json_has_machine_readable_fields() {
        let text = build_error_json(Some(Path::new("/tmp/p")), Some("Link executable"), "boom");
        let value: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(value["ok"], serde_json::json!(false));
        assert_eq!(value["command"], "build");
        assert_eq!(value["project"], "/tmp/p");
        assert_eq!(value["stage"], "Link executable");
        assert_eq!(value["error"], "boom");
    }

    #[test]
    fn build_accepts_a_main_pressl_path_or_a_project_directory() {
        let root = std::env::temp_dir().join(format!(
            "press_rho_entry_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("pressSRC")).expect("create project");
        fs::write(root.join("pressSRC/main.pressl"), "1\n").expect("write main.pressl");

        let entry = root.join("pressSRC/main.pressl");
        let (entry_root, resolved_entry) =
            resolve_project(Some(entry.to_str().unwrap())).expect("resolve main.pressl path");
        assert_eq!(entry_root, root.canonicalize().unwrap());
        assert_eq!(
            resolved_entry,
            Some(entry.canonicalize().unwrap()),
            "the named file is the entry point"
        );

        let (dir_root, dir_entry) =
            resolve_project(Some(root.to_str().unwrap())).expect("resolve project directory");
        assert_eq!(dir_root, root.canonicalize().unwrap());
        assert!(
            dir_entry.is_none(),
            "a directory lets the build find its entry"
        );

        fs::remove_dir_all(root).expect("remove test project");
    }

    #[test]
    fn init_creates_project_files_and_refuses_to_overwrite() {
        let root = std::env::temp_dir().join(format!(
            "press_rho_init_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("create root");

        init_project(&root).expect("first init");
        assert!(root.join("pressSRC/main.pressl").is_file());
        assert!(root.join("rho.list").is_file());

        let err = init_project(&root).expect_err("second init must refuse");
        assert!(err.contains("already exists"), "{err}");

        fs::remove_dir_all(root).expect("remove test project");
    }

    #[test]
    fn corrupt_shim_cache_entry_is_not_reused() {
        let dir = std::env::temp_dir().join(format!(
            "press_shim_cache_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create cache dir");
        let object = dir.join("press_shim_test.0123456789abcdef.o");
        let bytes = b"\x7fELF fake shim object".to_vec();
        fs::write(&object, &bytes).expect("write object");
        // Without a sidecar the object is unrecorded and must be rebuilt.
        assert!(!shim_object_intact(&object));

        let digest = sha256_of_parts(&[bytes.as_slice()]).expect("digest");
        fs::write(shim_digest_path(&object), format!("{digest}\n")).expect("write sidecar");
        assert!(shim_object_intact(&object));

        let mut flipped = bytes.clone();
        flipped[3] ^= 0x01;
        fs::write(&object, &flipped).expect("write flipped object");
        assert!(
            !shim_object_intact(&object),
            "a bit flip must not be linked"
        );

        fs::write(&object, &bytes[..5]).expect("write truncated object");
        assert!(
            !shim_object_intact(&object),
            "a truncated object must not be linked"
        );

        fs::remove_dir_all(dir).expect("remove cache dir");
    }

    #[test]
    fn timings_flag_accepts_bare_and_json_forms() {
        let bare = vec!["--timings".to_string()];
        assert!(wants_timings(&bare));
        let json = vec!["--timings=json".to_string()];
        assert!(wants_timings(&json));
        let other = vec!["--timings=xml".to_string()];
        assert!(!wants_timings(&other));
        let empty: Vec<String> = vec![];
        assert!(!wants_timings(&empty));
    }

    #[test]
    fn language_aliases_share_one_global_environment() {
        let mut list = RhoList::new();
        list.add("python".to_string(), "requests".to_string(), None);
        list.add("py".to_string(), "pygame".to_string(), None);
        let environments = canonical_environments(&list);
        assert_eq!(environments.len(), 1);
        assert_eq!(environments.get("python").map(Vec::len), Some(2));
    }

    #[test]
    fn rho_list_keeps_runtime_pins_bridge_and_binary() {
        let root = std::env::temp_dir().join(format!(
            "press_rho_list_keep_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("create root");
        let existing = serde_json::json!({
            "binary": "game",
            "languages": {},
            "runtimes": {
                "python": { "version": "3.12.4", "url": "https://example.invalid/py.tar.gz", "sha256": "abc" }
            },
            "bridge": ["python:requests"]
        });
        fs::write(
            root.join("rho.list"),
            serde_json::to_string_pretty(&existing).unwrap(),
        )
        .unwrap();
        let entry = RhoEntry {
            language: "python".to_string(),
            library: "requests".to_string(),
            command: None,
        };
        let list = write_rho_list(&root, &[entry]).expect("rewrite rho.list");
        assert_eq!(list.binary.as_deref(), Some("game"));
        assert_eq!(
            list.runtimes.get("python").map(|p| p.version.as_str()),
            Some("3.12.4")
        );
        assert_eq!(list.bridge, vec!["python:requests".to_string()]);
        assert!(list.bridge_requested("python", "requests"));
        let on_disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(root.join("rho.list")).unwrap()).unwrap();
        assert_eq!(on_disk["runtimes"]["python"]["sha256"], "abc");
        assert_eq!(on_disk["bridge"][0], "python:requests");
        fs::remove_dir_all(root).expect("remove test root");
    }

    // Custom install commands run through `sh -c` (env.rs), which Windows
    // runners cannot execute (System32's WSL bash stub exits 1 without a
    // distro). The reuse logic is shell-independent; the shell path itself
    // is covered on Unix.
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn installed_library_is_reused_in_the_global_environment() {
        let root = std::env::temp_dir().join(format!(
            "press_rho_environment_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = EnvironmentStore::new(&root);
        let sandbox = store.language_dir("demo");
        fs::create_dir_all(&sandbox).expect("create sandbox");
        let def = press::ecosystem::resolve_language("demo").expect("resolve demo");
        let entry = RhoEntry {
            language: "demo".to_string(),
            library: "example".to_string(),
            command: Some("printf install >> {sandbox}/installs.log".to_string()),
        };
        let (progress, updates) = rho_ui::Progress::new();

        install_entry(&progress, &store, &root, "demo", &sandbox, &def, &entry)
            .expect("first installation");
        install_entry(&progress, &store, &root, "demo", &sandbox, &def, &entry)
            .expect("reuse installation");

        let installs = fs::read_to_string(sandbox.join("installs.log")).expect("read install log");
        assert_eq!(installs.lines().count(), 1, "{installs}");
        drop(progress);
        let logs: Vec<String> = updates
            .into_iter()
            .filter_map(|update| match update {
                rho_ui::Update::Log(line) => Some(line),
                _ => None,
            })
            .collect();
        assert!(logs
            .iter()
            .any(|line| line.contains("installed example@demo")));
        assert!(logs
            .iter()
            .any(|line| line.contains("using installed example@demo")));

        fs::remove_dir_all(root).expect("remove test store");
    }
}
