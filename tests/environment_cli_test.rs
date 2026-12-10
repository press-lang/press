use press::environment::EnvironmentStore;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn temp_store() -> PathBuf {
    std::env::temp_dir().join(format!(
        "press_environment_cli_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[test]
fn environment_cli_lists_and_clears_global_environments() {
    let root = temp_store();
    let store = EnvironmentStore::new(&root);
    store
        .mark_installed("python", "requests", None)
        .expect("mark python environment");

    let list = Command::new(env!("CARGO_BIN_EXE_rho"))
        .args(["manage", "env", "list"])
        .env("PRESS_RHO_HOME", &root)
        .output()
        .expect("run rho manage env list");
    assert!(list.status.success());
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(stdout.contains(&root.display().to_string()), "{stdout}");
    assert!(stdout.contains("python"), "{stdout}");
    assert!(stdout.contains("requests"), "{stdout}");

    let clear = Command::new(env!("CARGO_BIN_EXE_rho"))
        .args(["manage", "env", "clear", "python"])
        .env("PRESS_RHO_HOME", &root)
        .output()
        .expect("run rho manage env clear");
    assert!(clear.status.success());
    assert!(!root.join("python").exists());

    if root.exists() {
        fs::remove_dir_all(root).expect("remove test store");
    }
}

#[test]
fn sandbox_command_uses_the_global_store() {
    let root = temp_store();
    let output = Command::new(env!("CARGO_BIN_EXE_rho"))
        .args(["manage", "env", "path", "py"])
        .env("PRESS_RHO_HOME", &root)
        .output()
        .expect("run rho manage env path");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        root.join("python").display().to_string()
    );

    if root.exists() {
        fs::remove_dir_all(root).expect("remove test store");
    }
}
