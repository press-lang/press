use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::thread;

use crate::call::{Call, Handler};
use crate::runtime::{context_slot, dispatcher, Context, SHUTDOWN_GRACE};
use crate::value::{FunctionSpec, Manifest, PressResult, Timeout, Value};

/// Builder for a plugin's tag, version, and exported functions.
pub struct PressPlugin {
    tag: String,
    version: String,
    executable: String,
    functions: Vec<(String, Timeout, Handler)>,
    main_thread: Option<MainThread>,
}

type MainThread = Box<dyn FnOnce(Arc<Context>) -> PressResult + Send>;

impl PressPlugin {
    pub fn new(tag: &str, version: &str) -> Self {
        let default_exe = format!("bin/{}", tag.to_ascii_lowercase());
        PressPlugin {
            tag: tag.to_string(),
            version: version.to_string(),
            executable: default_exe,
            functions: Vec::new(),
            main_thread: None,
        }
    }

    /// Sets the path of the plugin executable, relative to the directory that
    /// holds `plugin.json`. Defaults to `bin/<tag lowercase>`.
    pub fn executable(mut self, path: &str) -> Self {
        self.executable = path.to_string();
        self
    }

    /// Exports `name` as a Press-callable function under this plugin's tag.
    pub fn function<F>(self, name: &str, handler: F) -> Self
    where
        F: Fn(&Call<'_>) -> PressResult + Send + Sync + 'static,
    {
        self.function_with_timeout(name, Timeout::Default, handler)
    }

    /// Exports `name` with an explicit host timeout policy.
    pub fn function_with_timeout<F>(mut self, name: &str, timeout: Timeout, handler: F) -> Self
    where
        F: Fn(&Call<'_>) -> PressResult + Send + Sync + 'static,
    {
        self.functions.push((
            name.to_string(),
            timeout,
            Arc::new(move |args: &[Value], id: u64| handler(&Call { args, id })),
        ));
        self
    }

    /// Exports `name` with the raw argument list and call id. Use it with
    /// [`crate::start_callback`] when the handler owns an event loop.
    pub fn function_with_id<F>(mut self, name: &str, timeout: Timeout, handler: F) -> Self
    where
        F: Fn(&[Value], u64) -> PressResult + Send + Sync + 'static,
    {
        self.functions
            .push((name.to_string(), timeout, Arc::new(handler)));
        self
    }

    /// Runs `hook` on the process' main thread while calls are dispatched from a
    /// worker thread.
    ///
    /// GUI toolkits require the event loop to own the main thread, but the
    /// protocol must keep answering calls while that loop runs. The hook starts
    /// the loop; it returns when the loop ends or the host shuts the plugin down.
    pub fn main_thread<F>(mut self, hook: F) -> Self
    where
        F: FnOnce(Arc<Context>) -> PressResult + Send + 'static,
    {
        self.main_thread = Some(Box::new(hook));
        self
    }

    /// The declared exports, in registration order.
    pub fn manifest(&self) -> Manifest {
        Manifest {
            tag: self.tag.clone(),
            version: self.version.clone(),
            executable: self.executable.clone(),
            functions: self
                .functions
                .iter()
                .map(|(name, timeout, _)| FunctionSpec {
                    name: name.clone(),
                    timeout: *timeout,
                })
                .collect(),
        }
    }

    /// Serves protocol requests on stdin and stdout until the host shuts the
    /// plugin down or closes the connection. Returns once calls in progress
    /// have written their answers, or after a bounded grace period — a handler
    /// still running then is abandoned, never waited on forever: the host
    /// kills the process after its own shutdown deadline (2 s, see
    /// `PROTOCOL.md`), and a plugin that blocked forever would be SIGKILLed
    /// mid-flight instead of exiting cleanly.
    ///
    /// Calls run on their own thread, so a handler that blocks (a
    /// `timeout: "none"` event loop) cannot stop the plugin from answering other
    /// calls or from receiving callbacks the host starts on its own.
    pub fn serve(self) -> io::Result<()> {
        let ctx = Arc::new(Context::new(
            self.tag,
            self.version,
            self.functions,
        ));
        context_slot().install(ctx.clone());

        let dispatcher = {
            let ctx = ctx.clone();
            thread::spawn(move || dispatcher(ctx))
        };

        let result = match self.main_thread {
            Some(hook) => match catch_unwind(AssertUnwindSafe(|| hook(ctx.clone()))) {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(io::Error::other(e.message())),
                Err(_) => Err(io::Error::other("the main thread hook panicked")),
            },
            None => match dispatcher.join() {
                Ok(result) => result,
                Err(_) => Err(io::Error::other("the plugin dispatcher panicked")),
            },
        };
        // Calls still running may hold a reply the host is waiting for, but
        // a handler that never returns must not pin the process: the host
        // has already given up after its shutdown deadline.
        ctx.wait_calls_idle(SHUTDOWN_GRACE);
        context_slot().clear();
        result
    }
}

/// Standard entry point for a plugin executable.
///
/// With `--print-manifest` the builder's metadata is written to stdout and the
/// process exits without touching stdin, which is how `rho plugin install` reads
/// a manifest from a built binary. Anything else serves the protocol.
pub fn cli<F>(build: F) -> io::Result<()>
where
    F: FnOnce() -> PressPlugin,
{
    if std::env::args().any(|a| a == "--print-manifest") {
        print!("{}", build().manifest().to_json());
        return Ok(());
    }
    build().serve()
}
