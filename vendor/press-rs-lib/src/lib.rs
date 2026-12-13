//! Rust SDK for Press plugins.
//!
//! A plugin owns one tag and exports Press-callable functions. Its executable
//! speaks protocol version 1 (see `PROTOCOL.md`) on stdin and stdout:
//!
//! ```no_run
//! use press_plugin::{Call, PressPlugin, PressResult, Value};
//!
//! fn greet(call: &Call<'_>) -> PressResult {
//!     let name = call.str(0).unwrap_or("world");
//!     Ok(Value::from(format!("hello, {name}")))
//! }
//!
//! fn main() -> std::io::Result<()> {
//!     PressPlugin::new("hello", "0.1.0").function("greet", greet).serve()
//! }
//! ```
//!
//! stdout carries protocol frames, so plugin code must not write to it. Log to
//! stderr instead.
//!
//! Every plugin also declares the metadata rho installs from. Build the same
//! builder twice - once to serve, once to print the manifest - so the manifest
//! can never disagree with the binary:
//!
//! ```no_run
//! use press_plugin::{Call, PressPlugin, PressResult, Timeout, Value};
//!
//! fn run(call: &Call<'_>) -> PressResult {
//!     Ok(Value::Null)
//! }
//!
//! fn plugin() -> PressPlugin {
//!     PressPlugin::new("demo", "1.0.0")
//!         .executable("bin/demo-plugin")
//!         .function_with_timeout("run", Timeout::None, run)
//! }
//!
//! fn main() -> std::io::Result<()> {
//!     press_plugin::cli(plugin)
//! }
//! ```

pub mod acp;
pub mod bridge;
pub mod protocol;

mod call;
mod plugin;
mod runtime;
mod value;

pub use call::Call;
pub use plugin::{cli, PressPlugin};
pub use runtime::{callback, global_context, start_callback, take_callback, Context};
pub use value::{Error, FunctionSpec, Manifest, PressResult, Timeout, Value};
