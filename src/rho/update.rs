use super::*;

/// Latest GitHub release of the press repository.
pub(crate) const RELEASES_API: &str =
    "https://api.github.com/repos/press-lang/press/releases/latest";
/// Version of the running `rho` binary.
pub(crate) const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseAsset {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseInfo {
    pub(crate) fn asset_url(&self, name: &str) -> Option<&str> {
        self.assets
            .iter()
            .find(|asset| asset.name == name)
            .map(|asset| asset.url.as_str())
    }
}

/// Strip whitespace and a leading `v` from a release tag.
pub(crate) fn version_of(tag: &str) -> String {
    tag.trim()
        .trim_start_matches(['v', 'V'])
        .trim()
        .to_string()
}

/// True when the release version is different from the running version.
pub(crate) fn is_new_release(latest: &str, current: &str) -> bool {
    let latest = version_of(latest);
    !latest.is_empty() && latest != version_of(current)
}

pub(crate) fn parse_release(json: &str) -> Result<ReleaseInfo, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid release JSON: {e}"))?;
    if let Some(message) = value.get("message").and_then(|v| v.as_str()) {
        return Err(format!("GitHub API error: {message}"));
    }
    let tag = value
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "release JSON has no tag_name".to_string())?
        .to_string();
    let version = version_of(&tag);
    let assets = value
        .get("assets")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_string();
                    let url = item.get("browser_download_url")?.as_str()?.to_string();
                    Some(ReleaseAsset { name, url })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(ReleaseInfo {
        tag,
        version,
        assets,
    })
}

pub(crate) fn fetch_latest() -> Result<ReleaseInfo, String> {
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "15",
            "-H",
            "Accept: application/vnd.github+json",
            RELEASES_API,
        ])
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cannot fetch {RELEASES_API}: {}", stderr.trim()));
    }
    parse_release(&String::from_utf8_lossy(&output.stdout))
}

/// Returns the latest release when it differs from this binary's version.
pub(crate) fn check_for_update() -> Option<ReleaseInfo> {
    fetch_latest()
        .ok()
        .filter(|release| is_new_release(&release.tag, CURRENT_VERSION))
}

/// Package asset and install command for the host package manager.
pub(crate) fn package_update(manager: &str, path: &str) -> Option<(&'static str, Vec<String>)> {
    match manager {
        "apt" => Some((
            "presslang.deb",
            vec![
                "apt-get".to_string(),
                "install".to_string(),
                "-y".to_string(),
                path.to_string(),
            ],
        )),
        "dnf" => Some((
            "presslang.rpm",
            vec![
                "dnf".to_string(),
                "install".to_string(),
                "-y".to_string(),
                path.to_string(),
            ],
        )),
        "pacman" => Some((
            "presslang.pkg.tar.zst",
            vec![
                "pacman".to_string(),
                "-U".to_string(),
                "--noconfirm".to_string(),
                path.to_string(),
            ],
        )),
        _ => None,
    }
}

fn detect_manager() -> Option<&'static str> {
    for (manager, bin) in [("apt", "apt-get"), ("dnf", "dnf"), ("pacman", "pacman")] {
        if command_exists(bin) {
            return Some(manager);
        }
    }
    None
}

fn download(url: &str, path: &Path) -> Result<(), String> {
    let output = Command::new("curl")
        .args(["-fsSL", "--max-time", "120", "-o"])
        .arg(path)
        .arg(url)
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cannot download {url}: {}", stderr.trim()));
    }
    Ok(())
}

fn run_install(argv: &[String]) -> Result<(), String> {
    if argv.is_empty() {
        return Err("empty install command".to_string());
    }
    let status = if is_root() {
        Command::new(&argv[0]).args(&argv[1..]).status()
    } else {
        Command::new("sudo").args(argv).status()
    }
    .map_err(|e| format!("cannot run `{}`: {e}", argv.join(" ")))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("`{}` failed", argv.join(" ")))
    }
}

fn install_release(release: &ReleaseInfo) -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!("press-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let result = install_release_in(release, &dir);
    let _ = fs::remove_dir_all(&dir);
    result
}

fn install_release_in(release: &ReleaseInfo, dir: &Path) -> Result<(), String> {
    if let Some(manager) = detect_manager() {
        if let Some((asset, mut argv)) = package_update(manager, "") {
            let url = release
                .asset_url(asset)
                .ok_or_else(|| format!("release {} has no asset `{asset}`", release.tag))?;
            let path = dir.join(asset);
            let last = argv.len() - 1;
            argv[last] = path.display().to_string();
            println!("Downloading {asset} from {}...", release.tag);
            download(url, &path)?;
            println!("Installing press {} with {manager}...", release.tag);
            return run_install(&argv);
        }
    }
    install_loose_binaries(release, dir)
}

/// Fallback for hosts without a supported package manager: copy the loose
/// `rho` and `presslang` binaries next to the running `rho`.
fn install_loose_binaries(release: &ReleaseInfo, dir: &Path) -> Result<(), String> {
    let target_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin"));
    for name in ["rho", "presslang"] {
        let url = release
            .asset_url(name)
            .ok_or_else(|| format!("release {} has no asset `{name}`", release.tag))?;
        let path = dir.join(name);
        println!("Downloading {name} from {}...", release.tag);
        download(url, &path)?;
        let dest = target_dir.join(name);
        let argv = vec![
            "install".to_string(),
            "-m".to_string(),
            "755".to_string(),
            path.display().to_string(),
            dest.display().to_string(),
        ];
        run_install(&argv)?;
    }
    Ok(())
}

/// `rho update`: install the latest GitHub release of press. Used only from the
/// interactive menu. Verifies the system password, then installs the release.
pub(super) fn cmd_update() {
    let release = match fetch_latest() {
        Ok(release) => release,
        Err(e) => {
            eprintln!("Error: cannot check for updates: {e}");
            std::process::exit(1);
        }
    };
    if !is_new_release(&release.tag, CURRENT_VERSION) {
        println!("press is up to date (v{CURRENT_VERSION})");
        return;
    }
    println!(
        "A new press release is available: {} (current v{CURRENT_VERSION})",
        release.tag
    );
    if let Err(e) = require_system_password("update") {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
    match install_release(&release) {
        Ok(()) => println!("press updated to {}", release.tag),
        Err(e) => {
            eprintln!("Error: update failed: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ignores_leading_v() {
        assert_eq!(version_of("v0.0.11"), "0.0.11");
        assert_eq!(version_of(" 0.1.0 "), "0.1.0");
        assert!(is_new_release("v0.0.11", "0.1.0"));
        assert!(!is_new_release("v0.1.0", "0.1.0"));
        assert!(!is_new_release("v", "0.1.0"));
    }

    #[test]
    fn parses_release_assets() {
        let json = r#"{
            "tag_name": "v0.0.11",
            "assets": [
                {"name": "rho", "browser_download_url": "https://example.invalid/rho"},
                {"name": "presslang.deb", "browser_download_url": "https://example.invalid/presslang.deb"}
            ]
        }"#;
        let release = parse_release(json).unwrap();
        assert_eq!(release.version, "0.0.11");
        assert_eq!(release.assets.len(), 2);
        assert_eq!(
            release.asset_url("presslang.deb"),
            Some("https://example.invalid/presslang.deb")
        );
    }

    #[test]
    fn package_update_picks_asset_and_command() {
        let (asset, argv) = package_update("apt", "/tmp/presslang.deb").unwrap();
        assert_eq!(asset, "presslang.deb");
        assert_eq!(argv[0], "apt-get");
        let (asset, _) = package_update("pacman", "/tmp/presslang.pkg.tar.zst").unwrap();
        assert_eq!(asset, "presslang.pkg.tar.zst");
        assert!(package_update("zypper", "/tmp/x").is_none());
    }
}
