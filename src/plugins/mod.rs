//! Installed plugins, their manifests, and the project-level plugin lockfile.
//!
//! A plugin is a tagged set of Press-callable functions shipped as an
//! executable. It is installed under the rho store at
//! `plugins/<tag>/<version>/` and run as a persistent child process speaking the
//! framed protocol documented in `press-rs-lib/PROTOCOL.md`. Plugins are never
//! linked into a Press program: the compiled program talks to the plugin
//! process at run time.
//!
//! Install location follows the store root, so `PRESS_RHO_HOME` moves plugins
//! together with language environments and shims.
//!
//! Which plugin a *build* may use is decided by the tracked project lockfile
//! (`press-plugins.json`), not by whatever happens to be in the shared store:
//! every pin records a version and the digest of the executable it was made
//! from. `rho build` never installs, fetches, or builds a plugin.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::ecosystem;
use crate::environment::EnvironmentStore;

/// Manifest schema version this rho understands.
pub const MANIFEST_VERSION: u64 = 1;
/// Host/plugin protocol version this rho speaks.
pub const PROTOCOL_VERSION: u16 = 1;
/// Name of the manifest file inside a plugin directory.
pub const MANIFEST_FILE: &str = "plugin.json";
/// Extension of a built plugin binary. The file can be installed by itself
/// because its manifest is embedded at the end of the file.
pub const PLUGIN_EXTENSION: &str = ".Rhoplugin";
/// Tracked project file recording which plugin version a build must use.
pub const LOCK_FILE: &str = "press-plugins.json";

/// Manifest timeout spellings.
pub const TIMEOUT_DEFAULT: &str = "default";
pub const TIMEOUT_NONE: &str = "none";

/// Idle deadline for `"default"` calls when the environment does not override
/// it. A frame in either direction resets the deadline.
pub const DEFAULT_IDLE_MS: u64 = 10_000;
/// Budget for the install handshake (`HELLO` -> `HELLO_REPLY`).
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Graceful shutdown budget before `SIGKILL`.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Largest frame the host will accept, matching `PROTOCOL.md`.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

/// Words a plugin may never own. The first group are language keywords and
/// builtins that would read wrong with `@` after them; the second are store
/// directory names that are not languages.
pub const RESERVED_TAGS: &[&str] = &[
    "press", "rho", "shim", "shims", "plugin", "plugins", "steal", "use", "arr", "len", "get",
    "set", "true", "false", "null",
];

// Protocol message types (host -> plugin).

mod install;
mod lock;
mod manifest;
mod store;
mod wire;

pub use install::*;
pub use lock::*;
pub use manifest::*;
pub use store::*;
pub use wire::*;
