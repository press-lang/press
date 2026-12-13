use super::*;
// ---------------------------------------------------------------------------
// Build-time view of the store
// ---------------------------------------------------------------------------

/// One tag a build resolved to an installed plugin, ready to be baked into the
/// generated host config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginBinding {
    pub tag: String,
    pub version: String,
    /// Absolute path of the executable the program will spawn.
    pub exe: PathBuf,
    pub sha256: String,
    /// `(function, idle timeout in milliseconds)`; zero means no deadline.
    pub functions: Vec<(String, u64)>,
}

impl PluginBinding {
    pub fn exports(&self, function: &str) -> bool {
        self.functions.iter().any(|(name, _)| name == function)
    }

    pub fn function_names(&self) -> Vec<&str> {
        self.functions
            .iter()
            .map(|(name, _)| name.as_str())
            .collect()
    }
}

/// Resolve every tag a project actually uses against its lockfile and the
/// store. Errors here are build errors: a pinned plugin that is not installed,
/// a tag that is not pinned at all, and a digest that no longer matches are all
/// rejected rather than quietly repaired.
pub fn bindings_for(
    store: &EnvironmentStore,
    lock: &PluginLock,
    tags_used: &[String],
) -> Result<Vec<PluginBinding>, String> {
    let idle = idle_timeout_ms();
    let mut out = Vec::new();
    for tag in tags_used {
        if lock.pinned(tag).is_none() {
            continue; // not a plugin tag: the shim path handles it
        }
        // A registry entry cannot be shadowed by a plugin of the same name, even
        // if the plugin was installed before the registry gained that language.
        if let Some(def) = language_conflict(tag) {
            return Err(format!(
                "plugin tag `{tag}` collides with the `{}` language ecosystem",
                def.key
            ));
        }
        let plugin = lock.resolve(store, tag)?;
        if !plugin.tag().eq_ignore_ascii_case(tag) {
            return Err(format!(
                "plugin pinned as `{tag}` reports the tag `{}`",
                plugin.tag()
            ));
        }
        let mut functions = Vec::new();
        for f in &plugin.manifest.functions {
            let ms = match f.timeout.as_str() {
                TIMEOUT_NONE => 0,
                _ => idle,
            };
            functions.push((f.name.clone(), ms));
        }
        out.push(PluginBinding {
            tag: plugin.manifest.tag.clone(),
            version: plugin.manifest.version.clone(),
            exe: plugin.exe,
            sha256: plugin.sha256,
            functions,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Project pinning: press-plugins.json
// ---------------------------------------------------------------------------

/// One pinned plugin. The digest makes the pin reproducible: a build refuses an
/// installed executable that does not match it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPin {
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sha256: String,
    /// Where the plugin came from, recorded for whoever reads the lockfile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// The tracked project-level plugin manifest. `rho build` reads it and never
/// rewrites it, and it is separate from `rho.list` (generated from `steal()`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLock {
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginPin>,
}

impl PluginLock {
    pub fn path(root: &Path) -> PathBuf {
        root.join(LOCK_FILE)
    }

    /// Load the lockfile. A missing file means "no plugin dependencies"; a
    /// malformed one is an error, because silently resetting it would drop the
    /// project's trust decisions.
    pub fn load(root: &Path) -> Result<Self, String> {
        let path = Self::path(root);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", display(&path)))?;
        let lock: PluginLock = serde_json::from_str(&text)
            .map_err(|e| format!("malformed {}: {e}", display(&path)))?;
        for (tag, pin) in &lock.plugins {
            validate_tag(tag).map_err(|e| format!("{}: {e}", display(&path)))?;
            validate_version(&pin.version).map_err(|e| format!("{}: {e}", display(&path)))?;
        }
        Ok(lock)
    }

    /// Write the lockfile atomically: a build may be reading it concurrently.
    pub fn save(&self, root: &Path) -> Result<PathBuf, String> {
        let path = Self::path(root);
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize {LOCK_FILE}: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, format!("{text}\n"))
            .map_err(|e| format!("failed to write {}: {e}", display(&tmp)))?;
        fs::rename(&tmp, &path).map_err(|e| format!("failed to update {}: {e}", display(&path)))?;
        Ok(path)
    }

    pub fn pinned(&self, tag: &str) -> Option<&PluginPin> {
        self.plugins.get(&tag.to_ascii_lowercase())
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    pub fn tags(&self) -> Vec<String> {
        self.plugins.keys().cloned().collect()
    }

    /// Pin one installed plugin, replacing any previous pin for that tag.
    pub fn pin(
        &mut self,
        store: &EnvironmentStore,
        tag: &str,
        version: Option<&str>,
        source: Option<String>,
    ) -> Result<PluginPin, String> {
        let plugin = find(store, tag, version)?;
        let pin = PluginPin {
            version: plugin.version().to_string(),
            sha256: plugin.sha256.clone(),
            source,
        };
        self.plugins
            .insert(plugin.tag().to_ascii_lowercase(), pin.clone());
        Ok(pin)
    }

    pub fn unpin(&mut self, tag: &str) -> bool {
        self.plugins.remove(&tag.to_ascii_lowercase()).is_some()
    }

    /// The installed plugin a build must use for `tag`, validated against the
    /// pin.
    pub fn resolve(&self, store: &EnvironmentStore, tag: &str) -> Result<InstalledPlugin, String> {
        let lowered = tag.to_ascii_lowercase();
        let pin = self.plugins.get(&lowered).ok_or_else(|| {
            format!(
                "plugin `{tag}` is used by this project but not pinned in {LOCK_FILE}; run `rho \
                 plugin pin {tag} <version>`"
            )
        })?;
        let plugin = find(store, tag, Some(&pin.version))?;
        if !pin.sha256.is_empty() && plugin.sha256 != pin.sha256 {
            return Err(format!(
                "plugin {tag}: pinned digest {} does not match the installed executable ({}); \
                 install the intended build and re-run `rho manage plugins pin {tag} {}`",
                pin.sha256, plugin.sha256, pin.version
            ));
        }
        check_executable(&plugin.exe, tag)?;
        Ok(plugin)
    }
}

// ---------------------------------------------------------------------------
// Host side of the protocol
// ---------------------------------------------------------------------------

