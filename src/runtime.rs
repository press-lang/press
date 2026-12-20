//! Runtime pins and installation for WASM frontends
//! (docs/wasm-every-language-plan.md: "Runtime install and pins").
//!
//! Runtime files are cached in the global store at
//! `$HOME/.rho/runtime/<language>/<version>/` and shared by all projects.
//! Every install comes from a pinned upstream release download and must match
//! its recorded SHA-256 checksum before it is published into the cache.

use crate::ecosystem::RuntimePin;
use crate::environment::EnvironmentStore;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Exact shell command a non-terminal build prints when a pinned runtime is
/// missing. It downloads the pinned release, checks its SHA-256 and extracts
/// it into the shared runtime cache.
pub fn install_command(store: &EnvironmentStore, language: &str, pin: &RuntimePin) -> String {
    let dir = store.runtime_dir(language, &pin.version);
    let archive = format!("{}/runtime.download", dir.display());
    let lower = pin.url.to_ascii_lowercase();
    let fetch = if local_source(&pin.url).is_some() {
        format!("cp '{}' '{}'", pin.url, archive)
    } else {
        format!("curl -fsSL '{}' -o '{}'", pin.url, archive)
    };
    let check = if pin.sha256.trim().is_empty() {
        format!(
            "sha=$(curl -fsSL '{url}.sha256' | awk '{{print $1}}') && printf '%s  %s\\n' \"$sha\" '{archive}' | sha256sum -c -",
            url = pin.url,
            archive = archive
        )
    } else {
        format!(
            "printf '%s  %s\\n' '{}' '{}' | sha256sum -c -",
            pin.sha256, archive
        )
    };
    let publish = if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        format!("tar -xzf '{}' -C '{}'", archive, dir.display())
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        format!("tar -xJf '{}' -C '{}'", archive, dir.display())
    } else if lower.ends_with(".tar") {
        format!("tar -xf '{}' -C '{}'", archive, dir.display())
    } else if lower.ends_with(".zip") {
        format!("unzip -q -o '{}' -d '{}'", archive, dir.display())
    } else {
        format!("mv '{}' '{}/runtime.wasm'", archive, dir.display())
    };
    format!(
        "mkdir -p '{dir}' && {fetch} && {check} && {publish}",
        dir = dir.display()
    )
}

/// SHA-256 of one file as lowercase hex, using the host `sha256sum` tool.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut child = Command::new("sha256sum")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run sha256sum: {e}"))?;
    let output = child
        .wait_with_output()
        .map_err(|e| format!("sha256sum failed: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "sha256sum failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .map(str::to_string)
        .ok_or_else(|| "sha256sum produced no digest".to_string())
}

fn version_key(version: &str) -> Vec<u64> {
    version
        .split(['.', '-', '_'])
        .filter_map(|part| {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().ok()
        })
        .collect()
}

/// Pick the newest pin in a catalog list.
fn newest_pin(pins: Vec<RuntimePin>) -> Option<RuntimePin> {
    pins.into_iter().max_by(|a, b| {
        version_key(&a.version)
            .cmp(&version_key(&b.version))
            .then_with(|| a.version.cmp(&b.version))
    })
}

fn pins_from_json(value: &serde_json::Value) -> Vec<RuntimePin> {
    let mut out = Vec::new();
    if value.get("version").is_some() && value.get("url").is_some() {
        if let (Some(version), Some(url)) = (
            value.get("version").and_then(|v| v.as_str()),
            value.get("url").and_then(|v| v.as_str()),
        ) {
            return vec![RuntimePin {
                version: version.to_string(),
                url: url.to_string(),
                sha256: value
                    .get("sha256")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            }];
        }
    }
    let record = |v: &serde_json::Value| -> Option<RuntimePin> {
        let version = v.get("version")?.as_str()?.to_string();
        let url = v.get("url")?.as_str()?.to_string();
        let sha256 = v
            .get("sha256")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        Some(RuntimePin {
            version,
            url,
            sha256,
        })
    };
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                if let Some(pin) = record(item) {
                    out.push(pin);
                } else if let Some(version) = item.get("version").and_then(|v| v.as_str()) {
                    if let (Some(url), sha) = (
                        item.get("url").and_then(|v| v.as_str()),
                        item.get("sha256").and_then(|v| v.as_str()).unwrap_or(""),
                    ) {
                        out.push(RuntimePin {
                            version: version.to_string(),
                            url: url.to_string(),
                            sha256: sha.to_string(),
                        });
                    }
                }
            }
        }
        serde_json::Value::Object(map) => {
            // A version map `{ "3.12.4": { "url": ..., "sha256": ... } }`.
            for (version, item) in map {
                if let Some(url) = item.get("url").and_then(|v| v.as_str()) {
                    out.push(RuntimePin {
                        version: version.clone(),
                        url: url.to_string(),
                        sha256: item
                            .get("sha256")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
        }
        _ => {}
    }
    out
}

/// The newest official runtime record for one language. The manifest file
/// named by `PRESS_RUNTIME_MANIFEST` (JSON: language -> pin, pin array or
/// version map) overrides the built-in catalog, so tests and air-gapped
/// installs can pin local archives.
pub fn latest_runtime(language: &str) -> Option<RuntimePin> {
    if let Ok(path) = std::env::var("PRESS_RUNTIME_MANIFEST") {
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&text) {
                let root = doc.get("runtimes").unwrap_or(&doc);
                if let Some(entry) = root.get(language) {
                    if let Some(pin) = newest_pin(pins_from_json(entry)) {
                        return Some(pin);
                    }
                }
            }
        }
    }
    builtin_catalog(language)
        .into_iter()
        .max_by(|a, b| version_key(&a.version).cmp(&version_key(&b.version)))
}

/// Compatibility alias for callers that want the newest pin for a language.
pub fn latest_runtime_pin(language: &str) -> Option<RuntimePin> {
    latest_runtime(language)
}

/// Built-in upstream runtime catalog. Checksums are resolved from the
/// upstream `.sha256` sidecar at install time when empty.
fn builtin_catalog(language: &str) -> Vec<RuntimePin> {
    let entry = |version: &str, url: &str| RuntimePin {
        version: version.to_string(),
        url: url.to_string(),
        sha256: String::new(),
    };
    match language {
        "python" | "python-binary" | "python-wheel" => vec![entry(
            "3.12.7",
            "https://github.com/indygreg/python-build-standalone/releases/download/20241016/cpython-3.12.7%2B20241016-wasm32-wasi-install_only.tar.gz",
        )],
        "ruby" => vec![entry(
            "2.7.0",
            "https://github.com/ruby/ruby.wasm/releases/download/2.7.0/ruby.wasm",
        )],
        "lua" => vec![entry(
            "5.4.7",
            "https://www.lua.org/ftp/lua-5.4.7.tar.gz",
        )],
        "javascript" | "typescript" => vec![entry(
            "2024-01-13",
            "https://bellard.org/quickjs/quickjs-2024-01-13.tar.xz",
        )],
        "java" | "kotlin" => vec![entry(
            "0.10.0",
            "https://github.com/konsoletyper/teavm/releases/download/0.10.0/teavm-0.10.0.tar.gz",
        )],
        _ => Vec::new(),
    }
}

fn resolve_sidecar_checksum(pin: &RuntimePin, staging: &Path) -> Result<String, String> {
    if !pin.sha256.trim().is_empty() {
        return Ok(pin.sha256.clone());
    }
    for suffix in [".sha256", ".sha256sum"] {
        let sidecar = format!("{}{suffix}", pin.url);
        if let Some(local) = local_source(&sidecar) {
            if let Ok(text) = fs::read_to_string(&local) {
                if let Some(hash) = text
                    .split_whitespace()
                    .find(|tok| tok.len() == 64 && tok.chars().all(|c| c.is_ascii_hexdigit()))
                {
                    return Ok(hash.to_ascii_lowercase());
                }
            }
            continue;
        }
        let output = Command::new("curl")
            .args(["-fsSL", &sidecar])
            .output();
        if let Ok(output) = output {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                if let Some(hash) = text
                    .split_whitespace()
                    .find(|tok| tok.len() == 64 && tok.chars().all(|c| c.is_ascii_hexdigit()))
                {
                    return Ok(hash.to_ascii_lowercase());
                }
            }
        }
    }
    let _ = staging;
    Err(format!(
        "runtime pin for {} {} has no sha256 and no upstream sidecar checksum was found",
        pin.url, pin.version
    ))
}

/// Verify a downloaded file against the pin checksum.
pub fn verify_checksum(path: &Path, expected: &str) -> Result<(), String> {
    let actual = sha256_file(path)?;
    let expected = expected.trim().to_ascii_lowercase();
    if actual != expected {
        return Err(format!(
            "checksum mismatch for {}: expected {}, got {}",
            path.display(),
            expected,
            actual
        ));
    }
    Ok(())
}

fn local_source(url: &str) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        return Some(PathBuf::from(rest));
    }
    let path = PathBuf::from(url);
    if path.is_file() {
        return Some(path);
    }
    None
}

/// Install one pinned runtime into the shared cache. Existing installs are
/// reused. The download is staged in a temporary file, checked against
/// `pin.sha256`, then published atomically into
/// `runtime/<language>/<version>/`.
pub fn install_runtime(
    store: &EnvironmentStore,
    language: &str,
    pin: &RuntimePin,
) -> Result<PathBuf, String> {
    let dir = store.runtime_dir(language, &pin.version);
    if dir.is_dir() {
        return Ok(dir);
    }
    let parent = dir
        .parent()
        .ok_or_else(|| format!("invalid runtime cache path {}", dir.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;

    let staging = parent.join(format!(
        ".{}.download.{}.{}",
        pin.version,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let cleanup = |path: &Path, dir: Option<&Path>| {
        let _ = fs::remove_file(path);
        if let Some(d) = dir {
            let _ = fs::remove_dir_all(d);
        }
    };

    let fetch_result = if let Some(local) = local_source(&pin.url) {
        fs::copy(&local, &staging)
            .map(|_| ())
            .map_err(|e| format!("cannot read runtime archive {}: {e}", local.display()))
    } else {
        let status = Command::new("curl")
            .args(["-fsSL", &pin.url, "-o"])
            .arg(&staging)
            .status()
            .map_err(|e| format!("failed to start curl: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("runtime download failed: {}", pin.url))
        }
    };
    if let Err(e) = fetch_result {
        cleanup(&staging, None);
        return Err(format!("runtime: {e}"));
    }

    let expected_sha = match resolve_sidecar_checksum(pin, &staging) {
        Ok(sha) => sha,
        Err(e) => {
            cleanup(&staging, None);
            return Err(format!("runtime: {e}"));
        }
    };
    if let Err(e) = verify_checksum(&staging, &expected_sha) {
        cleanup(&staging, None);
        return Err(format!("runtime: {e}"));
    }

    let extract_dir = parent.join(format!(
        ".{}.extract.{}.{}",
        pin.version,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&extract_dir)
        .map_err(|e| format!("cannot create {}: {e}", extract_dir.display()))?;

    let lower = pin.url.to_ascii_lowercase();
    let extract_result: Result<(), String> = if lower.ends_with(".tar.gz")
        || lower.ends_with(".tgz")
        || lower.ends_with(".tar")
    {
        let flag = if lower.ends_with(".tar") { "-xf" } else { "-xzf" };
        let status = Command::new("tar")
            .arg(flag)
            .arg(&staging)
            .arg("-C")
            .arg(&extract_dir)
            .status()
            .map_err(|e| format!("failed to start tar: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("runtime archive extraction failed: {}", pin.url))
        }
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        let status = Command::new("tar")
            .args(["-xJf"])
            .arg(&staging)
            .arg("-C")
            .arg(&extract_dir)
            .status()
            .map_err(|e| format!("failed to start tar: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("runtime archive extraction failed: {}", pin.url))
        }
    } else if lower.ends_with(".zip") {
        let status = Command::new("unzip")
            .args(["-q", "-o"])
            .arg(&staging)
            .arg("-d")
            .arg(&extract_dir)
            .status()
            .map_err(|e| format!("failed to start unzip: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("runtime archive extraction failed: {}", pin.url))
        }
    } else {
        // Raw single-file runtime download (for example `ruby.wasm`).
        fs::copy(&staging, extract_dir.join("runtime.wasm"))
            .map(|_| ())
            .map_err(|e| format!("cannot publish runtime file: {e}"))
    };
    if let Err(e) = extract_result {
        cleanup(&staging, Some(&extract_dir));
        return Err(format!("runtime: {e}"));
    }
    let _ = fs::remove_file(&staging);
    fs::rename(&extract_dir, &dir)
        .map_err(|e| format!("cannot publish runtime cache {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Write a runtime pin into the project `rho.list` without overwriting a
/// record the user changed. Returns `true` when the file was updated.
pub fn write_runtime_pin(project_root: &Path, language: &str, pin: &RuntimePin) -> Result<bool, String> {
    let path = project_root.join("rho.list");
    let text = fs::read_to_string(&path).map_err(|e| {
        format!("cannot read {}: {e}", path.display())
    })?;
    let mut list: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
    let runtimes = list
        .as_object_mut()
        .ok_or_else(|| "rho.list is not a JSON object".to_string())?
        .entry("runtimes")
        .or_insert_with(|| serde_json::json!({}));
    let map = runtimes
        .as_object_mut()
        .ok_or_else(|| "rho.list runtimes is not an object".to_string())?;
    if map.contains_key(language) {
        // User-edited record wins; never overwrite it.
        return Ok(false);
    }
    map.insert(language.to_string(), serde_json::to_value(pin).map_err(|e| e.to_string())?);
    let mut file = fs::File::create(&path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    file.write_all(serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "press_runtime_{}_{}_{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    fn install_command_names_cache_and_checksum() {
        let root = temp_root("cmd");
        let store = EnvironmentStore::new(&root);
        let pin = RuntimePin {
            version: "1.2.3".into(),
            url: "https://example.com/lua.tar.gz".into(),
            sha256: "abc123".into(),
        };
        let cmd = install_command(&store, "lua", &pin);
        assert!(cmd.contains(&store.runtime_dir("lua", "1.2.3").display().to_string()));
        assert!(cmd.contains("sha256sum"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_checksum_does_not_publish_runtime() {
        let root = temp_root("badsum");
        let store = EnvironmentStore::new(&root);
        let source = root.join("runtime.wasm");
        fs::create_dir_all(&root).unwrap();
        fs::write(&source, b"runtime bytes").unwrap();
        let pin = RuntimePin {
            version: "1.0.0".into(),
            url: source.display().to_string(),
            sha256: "0000000000000000000000000000000000000000000000000000000000000000".into(),
        };
        let err = install_runtime(&store, "lua", &pin).expect_err("bad checksum must fail");
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(!store.has_runtime("lua", "1.0.0"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pinned_runtime_is_cached_under_language_and_version() {
        let root = temp_root("goodsum");
        let store = EnvironmentStore::new(&root);
        let source = root.join("runtime.wasm");
        fs::create_dir_all(&root).unwrap();
        fs::write(&source, b"runtime bytes").unwrap();
        let sha = sha256_file(&source).unwrap();
        let pin = RuntimePin {
            version: "2.0.0".into(),
            url: source.display().to_string(),
            sha256: sha,
        };
        let dir = install_runtime(&store, "lua", &pin).expect("install runtime");
        assert_eq!(dir, store.runtime_dir("lua", "2.0.0"));
        assert!(store.has_runtime("lua", "2.0.0"));
        assert!(dir.join("runtime.wasm").is_file());
        let _ = fs::remove_dir_all(&root);
    }
}
