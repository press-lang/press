//! Global language-environment store used by `rho`.
//!
//! Language dependencies live under `$HOME/.rho` (or `PRESS_RHO_HOME` when
//! set), rather than in each project. Each language directory contains the
//! packages installed for that ecosystem and a small manifest recording which
//! libraries have already been installed successfully.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Override for the global store. This is primarily useful for tests and
/// isolated installations.
pub const RHO_HOME_ENV: &str = "PRESS_RHO_HOME";
/// Optional shared cache directory for compiled shims and frontend output.
/// When set and non-empty, cached build output is stored here instead of
/// inside the store root, so several projects or test stores can share it.
pub const RHO_CACHE_ENV: &str = "PRESS_RHO_CACHE";
const MANIFEST_FILE: &str = ".rho-environment.json";
const LOCK_DIR: &str = ".lock";
const INSTALL_LOCK_FILE: &str = ".install.lock";
const SHIMS_DIR: &str = "shims";
/// Directory holding cached language runtimes (`runtime/<language>/<version>/`).
const RUNTIME_DIR: &str = "runtime";
/// Directory holding installed plugins. Like `shims` it is not a language
/// environment, so it must stay out of every store listing.
pub const PLUGINS_DIR: &str = "plugins";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The global language-environment store.
#[derive(Debug, Clone)]
pub struct EnvironmentStore {
    root: PathBuf,
}

impl EnvironmentStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Resolve the store from `PRESS_RHO_HOME`, falling back to `$HOME/.rho`.
    /// The root is made absolute because installs run inside the sandbox
    /// directory, where a relative path would point somewhere else.
    pub fn from_env() -> Self {
        let root = std::env::var_os(RHO_HOME_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(|home| PathBuf::from(home).join(".rho"))
            })
            .unwrap_or_else(|| PathBuf::from(".rho"));
        Self::new(absolute_path(root))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Directory containing all managed language environments.
    pub fn sandbox_dir(&self) -> &Path {
        &self.root
    }

    /// Directory for one canonical language name.
    pub fn language_dir(&self, language: &str) -> PathBuf {
        self.root.join(language)
    }

    /// Root of the shared build cache: `PRESS_RHO_CACHE` when set and
    /// non-empty, otherwise the store root.
    pub fn cache_root(&self) -> PathBuf {
        std::env::var_os(RHO_CACHE_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .map(absolute_path)
            .unwrap_or_else(|| self.root.clone())
    }

    /// Directory containing compiled language shims.
    pub fn shims_dir(&self) -> PathBuf {
        self.cache_root().join(SHIMS_DIR)
    }

    /// Directory containing cached WASM frontend output. It lives under the
    /// shims directory so the store never lists it as a language environment.
    pub fn frontend_cache_dir(&self) -> PathBuf {
        self.shims_dir().join("frontend-wasm")
    }

    /// Root of the cached language runtimes: `runtime/<language>/<version>/`.
    pub fn runtime_dir(&self, language: &str, version: &str) -> PathBuf {
        self.root.join(RUNTIME_DIR).join(language).join(version)
    }

    /// True when the pinned runtime version is present in the shared cache.
    pub fn has_runtime(&self, language: &str, version: &str) -> bool {
        self.runtime_dir(language, version).is_dir()
    }

    /// Root of the installed-plugin tree: `plugins/<tag>/<version>/`.
    pub fn plugins_dir(&self) -> PathBuf {
        self.root.join(PLUGINS_DIR)
    }

    fn manifest_path(&self, language: &str) -> PathBuf {
        self.language_dir(language).join(MANIFEST_FILE)
    }

    /// Return whether a library with the same install command is already
    /// installed in this language environment.
    pub fn is_installed(&self, language: &str, library: &str, command: Option<&str>) -> bool {
        let Ok(manifest) = self.read_manifest(language) else {
            return false;
        };
        manifest
            .libraries
            .get(library)
            .is_some_and(|entry| entry.command.as_deref() == command)
    }

    /// Record a successful installation.
    pub fn mark_installed(
        &self,
        language: &str,
        library: &str,
        command: Option<&str>,
    ) -> Result<(), String> {
        let directory = self.language_dir(language);
        fs::create_dir_all(&directory)
            .map_err(|e| format!("failed to create {}: {}", directory.display(), e))?;
        let lock = self.lock_language(language)?;
        let result = (|| {
            let mut manifest = self.read_manifest(language).unwrap_or_default();
            manifest.libraries.insert(
                library.to_string(),
                InstalledLibrary {
                    library: library.to_string(),
                    command: command.map(str::to_string),
                },
            );
            manifest.language = language.to_string();
            self.write_manifest(language, &manifest)
        })();
        let _ = fs::remove_dir(&lock);
        result
    }

    /// Libraries recorded as installed for one language.
    pub fn installed_libraries(&self, language: &str) -> Vec<String> {
        self.read_manifest(language)
            .map(|manifest| manifest.libraries.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// List all language environments currently present in the global store.
    pub fn environments(&self) -> Vec<LanguageEnvironment> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut environments = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !is_environment_name(name) {
                continue;
            }
            let libraries = self.installed_libraries(name);
            let size = directory_size(&path);
            environments.push(LanguageEnvironment {
                name: name.to_string(),
                path,
                libraries,
                size,
            });
        }
        environments.sort_by(|left, right| left.name.cmp(&right.name));
        environments
    }

    /// Remove one language environment and everything installed in it.
    pub fn clear_language(&self, language: &str) -> Result<(), String> {
        let path = self.language_dir(language);
        if !path.exists() {
            return Ok(());
        }
        fs::remove_dir_all(&path).map_err(|e| format!("failed to remove {}: {}", path.display(), e))
    }

    /// Remove every managed language environment. Compiled shims are kept
    /// because they are build artifacts rather than package environments.
    pub fn clear_all(&self) -> Result<(), String> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let managed = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_environment_name);
            if !path.is_dir() || !managed {
                continue;
            }
            fs::remove_dir_all(&path)
                .map_err(|e| format!("failed to remove {}: {}", path.display(), e))?;
        }
        Ok(())
    }

    /// Hold an exclusive lock for installing into one language environment,
    /// blocking until any other `rho build` installing into it has finished.
    /// The lock is an OS file lock, so a crashed process releases it and a
    /// long install is never mistaken for a stale lock.
    pub fn lock_installs(&self, language: &str) -> Result<InstallLock, String> {
        let directory = self.language_dir(language);
        fs::create_dir_all(&directory)
            .map_err(|e| format!("failed to create {}: {}", directory.display(), e))?;
        let path = directory.join(INSTALL_LOCK_FILE);
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("failed to open {}: {}", path.display(), e))?;
        file.lock()
            .map_err(|e| format!("failed to lock {}: {}", path.display(), e))?;
        Ok(InstallLock { _file: file })
    }

    /// Serialize manifest updates across concurrent `rho build` processes.
    fn lock_language(&self, language: &str) -> Result<PathBuf, String> {
        let lock = self.language_dir(language).join(LOCK_DIR);
        for _ in 0..600 {
            match fs::create_dir(&lock) {
                Ok(()) => return Ok(lock),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    // Recover from a process that exited while holding the lock.
                    if let Ok(metadata) = fs::metadata(&lock) {
                        if let Ok(modified) = metadata.modified() {
                            if modified.elapsed().unwrap_or(Duration::ZERO)
                                > Duration::from_secs(30)
                            {
                                let _ = fs::remove_dir_all(&lock);
                                continue;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    return Err(format!(
                        "failed to create environment lock {}: {}",
                        lock.display(),
                        error
                    ));
                }
            }
        }
        Err(format!(
            "timed out waiting for environment lock {}",
            lock.display()
        ))
    }

    fn read_manifest(&self, language: &str) -> Result<EnvironmentManifest, String> {
        let path = self.manifest_path(language);
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;
        serde_json::from_str(&text)
            .map_err(|e| format!("failed to parse {}: {}", path.display(), e))
    }

    fn write_manifest(&self, language: &str, manifest: &EnvironmentManifest) -> Result<(), String> {
        let directory = self.language_dir(language);
        fs::create_dir_all(&directory)
            .map_err(|e| format!("failed to create {}: {}", directory.display(), e))?;
        let path = self.manifest_path(language);
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), counter));
        let text = serde_json::to_string_pretty(manifest)
            .map_err(|e| format!("failed to serialize {}: {}", path.display(), e))?;
        fs::write(&temporary, text)
            .map_err(|e| format!("failed to write {}: {}", temporary.display(), e))?;
        fs::rename(&temporary, &path)
            .map_err(|e| format!("failed to update {}: {}", path.display(), e))
    }
}

/// Guard for [`EnvironmentStore::lock_installs`]; the lock is released when it
/// is dropped.
pub struct InstallLock {
    _file: fs::File,
}

/// Whether a directory name under the store root is a language environment.
/// Dot-directories, the shared `shims` directory, and the `plugins` tree are
/// not.
fn is_environment_name(name: &str) -> bool {
    !name.starts_with('.') && name != SHIMS_DIR && name != PLUGINS_DIR && name != RUNTIME_DIR
}

/// Make a path absolute against the current directory, resolving symlinks
/// when it exists.
fn absolute_path(path: PathBuf) -> PathBuf {
    let absolute = if path.is_absolute() {
        path
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return path,
        }
    };
    fs::canonicalize(&absolute).unwrap_or(absolute)
}

/// Summary of one installed language environment.
#[derive(Debug, Clone)]
pub struct LanguageEnvironment {
    pub name: String,
    pub path: PathBuf,
    pub libraries: Vec<String>,
    pub size: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct EnvironmentManifest {
    #[serde(default)]
    language: String,
    #[serde(default)]
    libraries: BTreeMap<String, InstalledLibrary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstalledLibrary {
    library: String,
    #[serde(default)]
    command: Option<String>,
}

fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let Ok(file_type) = entry.file_type() else {
                return 0;
            };
            if file_type.is_dir() {
                directory_size(&entry.path())
            } else {
                entry.metadata().map(|meta| meta.len()).unwrap_or(0)
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installation_manifest_tracks_commands() {
        let root = std::env::temp_dir().join(format!(
            "press_environment_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = EnvironmentStore::new(&root);

        assert!(!store.is_installed("python", "requests", None));
        store
            .mark_installed("python", "requests", None)
            .expect("mark installed");
        assert!(store.is_installed("python", "requests", None));
        assert!(!store.is_installed("python", "requests", Some("custom")));
        assert_eq!(store.installed_libraries("python"), vec!["requests"]);

        fs::remove_dir_all(root).expect("remove test store");
    }

    #[test]
    fn clearing_an_environment_removes_its_manifest() {
        let root = std::env::temp_dir().join(format!(
            "press_environment_clear_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = EnvironmentStore::new(&root);
        store
            .mark_installed("javascript", "left-pad", None)
            .expect("mark installed");

        let environments = store.environments();
        assert_eq!(environments.len(), 1);
        assert_eq!(environments[0].name, "javascript");

        store
            .clear_language("javascript")
            .expect("clear environment");
        assert!(!store.is_installed("javascript", "left-pad", None));
        assert!(store.environments().is_empty());

        fs::remove_dir_all(root).expect("remove test store");
    }

    #[test]
    fn clearing_everything_keeps_compiled_shims() {
        let root = std::env::temp_dir().join(format!(
            "press_environment_clear_all_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = EnvironmentStore::new(&root);
        store
            .mark_installed("python", "requests", None)
            .expect("mark python");
        store
            .mark_installed("javascript", "left-pad", None)
            .expect("mark javascript");
        let shims = store.shims_dir();
        fs::create_dir_all(&shims).expect("create shims dir");
        fs::write(shims.join("press_shim_python.o"), b"object").expect("write shim");

        store.clear_all().expect("clear all environments");

        assert!(store.environments().is_empty());
        assert!(shims.join("press_shim_python.o").is_file());

        fs::remove_dir_all(root).expect("remove test store");
    }

    #[test]
    fn clearing_everything_keeps_hidden_directories_and_shims() {
        let root = std::env::temp_dir().join(format!(
            "press_environment_hidden_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = EnvironmentStore::new(&root);
        store
            .mark_installed("python", "requests", None)
            .expect("mark python");
        let hidden = root.join(".cache");
        fs::create_dir_all(&hidden).expect("create hidden dir");

        store.clear_all().expect("clear all environments");

        assert!(hidden.is_dir());
        assert!(store.environments().is_empty());

        fs::remove_dir_all(root).expect("remove test store");
    }

    #[test]
    fn install_lock_is_exclusive_until_released() {
        let root = std::env::temp_dir().join(format!(
            "press_environment_lock_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = EnvironmentStore::new(&root);
        let lock = store.lock_installs("python").expect("first lock");
        let path = store.language_dir("python").join(INSTALL_LOCK_FILE);
        let other = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open lock file");
        assert!(other.try_lock().is_err());
        drop(lock);
        assert!(other.try_lock().is_ok());
        other.unlock().expect("unlock");

        fs::remove_dir_all(root).expect("remove test store");
    }

    #[test]
    fn relative_store_roots_become_absolute() {
        let root = absolute_path(PathBuf::from("relative-store"));
        assert!(root.is_absolute());
        assert!(root.ends_with("relative-store"));
    }
}
