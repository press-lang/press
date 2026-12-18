//! Helpers for the interactive plugin manager.

use std::path::Path;

use press::plugins;

/// The pin hint to show after an install, when this project has a lock or
/// sources that a pin would affect.
pub fn pin_hint(plugin: &plugins::InstalledPlugin, project_root: &Path) -> Option<String> {
    let has_lock = project_root.join(plugins::LOCK_FILE).is_file();
    let has_sources = std::fs::read_dir(project_root)
        .map(|entries| {
            entries.flatten().any(|e| {
                e.path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x == "pressl")
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    (has_lock || has_sources).then(|| {
        format!(
            "pin it for this project: add {} {} to {}",
            plugin.tag(),
            plugin.version(),
            plugins::LOCK_FILE
        )
    })
}
