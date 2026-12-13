//! Shared plugin state: the serving context, pending-call tracking, host
//! callbacks, and the frame dispatcher.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::call::Handler;
use crate::protocol::{
    Reader, Writer, MSG_CALL, MSG_CALLBACK, MSG_CALLBACK_RESULT, MSG_HELLO, MSG_HELLO_REPLY,
    MSG_RESULT, MSG_SHUTDOWN, PROTOCOL_VERSION,
};
use crate::value::{Error, PressResult, Timeout, Value};

/// A waiting call, parked until the host answers its callback.
enum Waiter {
    Waiting,
    Answered(Result<Value, Error>),
}

/// State shared by handlers: identity, the write half of the socket, and the
/// callbacks this plugin is waiting on.
pub struct Context {
    tag: String,
    version: String,
    functions: Vec<(String, Timeout, Handler)>,
    out: Arc<Mutex<io::Stdout>>,
    /// Pending host callbacks, paired with a condvar the dispatcher signals.
    waiters: Arc<(Mutex<BTreeMap<u64, Waiter>>, Condvar)>,
    next_id: Arc<AtomicU64>,
    /// Only the dispatcher reads stdin, so frames are never stolen from a
    /// handler that is parked on a callback.
    stdin: Arc<Mutex<io::Stdin>>,
    closed: Arc<AtomicBool>,
    pending: Arc<Pending>,
}

/// Calls whose answer has not been written yet.
#[derive(Default)]
struct Pending {
    count: Mutex<usize>,
    idle: Condvar,
}

/// Grace period for in-flight calls to write their answers after the
/// dispatcher exits (SHUTDOWN or EOF), before `serve` abandons them.
/// Must stay under the host's 2 s shutdown deadline so plugins exit
/// cleanly instead of being SIGKILLed.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_millis(1500);

impl Pending {
    fn start(self: &Arc<Self>) -> PendingCall {
        *self.count.lock().unwrap() += 1;
        PendingCall(self.clone())
    }

    /// Waits until no calls are in flight, at most `deadline`; returns the
    /// number still running (0 when idle within the budget).
    fn wait_idle_for(&self, deadline: Duration) -> usize {
        let mut count = self.count.lock().unwrap();
        let until = Instant::now() + deadline;
        while *count > 0 {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, _) = self.idle.wait_timeout(count, remaining).unwrap();
            count = guard;
        }
        *count
    }
}

/// Held by a call's thread until its answer is written.
struct PendingCall(Arc<Pending>);

impl Drop for PendingCall {
    fn drop(&mut self) {
        let mut count = self.0.count.lock().unwrap();
        *count -= 1;
        if *count == 0 {
            self.0.idle.notify_all();
        }
    }
}

impl Context {
    pub(crate) fn new(
        tag: String,
        version: String,
        functions: Vec<(String, Timeout, Handler)>,
    ) -> Context {
        Context {
            tag,
            version,
            functions,
            out: Arc::new(Mutex::new(io::stdout())),
            waiters: Arc::new((Mutex::new(BTreeMap::new()), Condvar::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            stdin: Arc::new(Mutex::new(io::stdin())),
            closed: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(Pending::default()),
        }
    }

    pub fn tag(&self) -> &str {
        &self.tag
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// True once the host has shut the plugin down or closed the connection.
    /// A main-thread hook that waits for work should poll this to know when to
    /// give up.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Waits until no calls are in flight, at most `deadline`.
    pub(crate) fn wait_calls_idle(&self, deadline: Duration) {
        self.pending.wait_idle_for(deadline);
    }

    fn send(&self, payload: Vec<u8>) -> io::Result<()> {
        let mut guard = self.out.lock().unwrap();
        crate::protocol::write_frame(&mut *guard, &payload)?;
        guard.flush()
    }

    /// Read one frame, blocking. Returns `None` on a clean end of stream.
    fn read(&self) -> io::Result<Option<Vec<u8>>> {
        let mut guard = self.stdin.lock().unwrap();
        crate::protocol::read_frame(&mut *guard)
    }

    fn answer(&self, id: u64, result: Result<Value, Error>) {
        let (lock, cv) = &*self.waiters;
        lock.lock().unwrap().insert(id, Waiter::Answered(result));
        cv.notify_all();
    }
}

static CONTEXT: Mutex<Option<Arc<Context>>> = Mutex::new(None);

/// Accessor for the process-wide serving context slot.
pub(crate) struct ContextSlot;

pub(crate) fn context_slot() -> ContextSlot {
    ContextSlot
}

impl ContextSlot {
    pub(crate) fn install(&self, ctx: Arc<Context>) {
        *CONTEXT.lock().unwrap() = Some(ctx);
    }

    pub(crate) fn clear(&self) {
        *CONTEXT.lock().unwrap() = None;
    }
}

fn context() -> Result<Arc<Context>, Error> {
    CONTEXT
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| Error::new("no plugin is serving this process"))
}

/// Returns the global plugin context, if a plugin is currently serving.
pub fn global_context() -> Option<Arc<Context>> {
    CONTEXT.lock().unwrap().clone()
}

/// Calls a zero-argument function that the host program exports, such as the
/// `view` function of a UI plugin, and waits for its value.
///
/// Other traffic keeps flowing while this blocks: the dispatcher answers calls
/// the host starts meanwhile, and a handler that is itself parked on a callback
/// is woken by that same dispatcher.
pub fn callback(name: &str) -> PressResult {
    let id = start_callback(name)?;
    wait_for(&context()?, id)
}

/// Starts a host callback without waiting, for a handler that owns an event loop
/// and must not block. Collect the answer later with [`take_callback`].
pub fn start_callback(name: &str) -> Result<u64, Error> {
    let ctx = context()?;
    let id = ctx.next_id.fetch_add(1, Ordering::Relaxed);
    ctx.waiters.0.lock().unwrap().insert(id, Waiter::Waiting);
    if let Err(e) = ctx.send(Writer::new(MSG_CALLBACK).u64(id).string(name).finish()) {
        ctx.waiters.0.lock().unwrap().remove(&id);
        return Err(Error::new(format!("host connection failed: {e}")));
    }
    Ok(id)
}

/// Non-blocking counterpart of [`start_callback`]: `None` while the host is still
/// running the function, otherwise the callback's value or error.
pub fn take_callback(id: u64) -> Option<PressResult> {
    let ctx = context().ok()?;
    let mut waiters = ctx.waiters.0.lock().unwrap();
    if !matches!(waiters.get(&id), Some(Waiter::Answered(_))) {
        return None;
    }
    match waiters.remove(&id) {
        Some(Waiter::Answered(result)) => Some(result),
        _ => None,
    }
}

/// Parks until the dispatcher stores this callback's answer. The dispatcher owns
/// stdin, so a handler waiting here never blocks frame delivery.
fn wait_for(ctx: &Arc<Context>, id: u64) -> PressResult {
    let (lock, cv) = &*ctx.waiters;
    let mut guard = lock.lock().unwrap();
    loop {
        if matches!(guard.get(&id), Some(Waiter::Answered(_))) {
            if let Some(Waiter::Answered(result)) = guard.remove(&id) {
                return result;
            }
        }
        if ctx.closed.load(Ordering::SeqCst) {
            guard.remove(&id);
            return Err(Error::new("host closed the connection"));
        }
        guard = cv.wait(guard).unwrap();
    }
}

/// Marks the connection closed and wakes every parked callback.
fn wake_all(ctx: &Arc<Context>) {
    ctx.closed.store(true, Ordering::SeqCst);
    // Taking the lock orders this notify after any waiter's closed check.
    let (lock, cv) = &*ctx.waiters;
    let _guard = lock.lock().unwrap();
    cv.notify_all();
}

/// Serves frames until the host closes the connection or shuts the plugin down.
/// Every exit wakes parked callbacks so none waits forever.
pub(crate) fn dispatcher(ctx: Arc<Context>) -> io::Result<()> {
    let result = dispatch_frames(&ctx);
    wake_all(&ctx);
    result
}

fn invalid(e: crate::protocol::ProtocolError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.0)
}

/// Reads frames. Calls run on their own threads so a blocked handler cannot stall
/// the connection or a host callback.
fn dispatch_frames(ctx: &Arc<Context>) -> io::Result<()> {
    loop {
        let payload = match ctx.read()? {
            Some(payload) => payload,
            None => return Ok(()),
        };
        let mut r = Reader::new(&payload);
        let kind = r.u8().map_err(invalid)?;
        match kind {
            MSG_CALL => {
                let (id, name, args) = read_call(&mut r).map_err(invalid)?;
                let ctx = ctx.clone();
                let pending = ctx.pending.start();
                thread::spawn(move || {
                    let _pending = pending;
                    let value = handle_call(&ctx, id, &name, &args);
                    if let Err(e) = ctx.send(value) {
                        eprintln!("plugin {}: cannot answer call {id}: {e}", ctx.tag);
                    }
                });
            }
            MSG_CALLBACK_RESULT => {
                let id = r.u64().map_err(invalid)?;
                let value = r.value().map_err(invalid)?;
                r.finish().map_err(invalid)?;
                let result = match value {
                    Value::Error(message) => Err(Error::new(message)),
                    other => Ok(other),
                };
                ctx.answer(id, result);
            }
            MSG_HELLO => {
                let version = r.u16().map_err(invalid)?;
                if version != PROTOCOL_VERSION {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "host requested protocol {version}, plugin speaks {PROTOCOL_VERSION}"
                        ),
                    ));
                }
                ctx.send(
                    Writer::new(MSG_HELLO_REPLY)
                        .u16(PROTOCOL_VERSION)
                        .string(&ctx.tag)
                        .string(&ctx.version)
                        .finish(),
                )?;
            }
            MSG_SHUTDOWN => return Ok(()),
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown message type {other}"),
                ))
            }
        }
    }
}

fn read_call(r: &mut Reader) -> Result<(u64, String, Vec<Value>), crate::protocol::ProtocolError> {
    let id = r.u64()?;
    let name = r.string()?;
    let argc = r.u32()?;
    let mut args = Vec::new();
    for _ in 0..argc {
        args.push(r.value()?);
    }
    r.finish()?;
    Ok((id, name, args))
}

/// Runs one handler and returns the encoded RESULT frame. Panics and unknown
/// names become Press error values, never a broken connection.
fn handle_call(ctx: &Arc<Context>, id: u64, name: &str, args: &[Value]) -> Vec<u8> {
    let value = match ctx.functions.iter().find(|(n, _, _)| n == name) {
        None => Value::Error(format!("plugin {}: no function `{name}`", ctx.tag)),
        Some((_, _, handler)) => {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(args, id))) {
                Ok(Ok(value)) => value,
                Ok(Err(e)) => Value::Error(e.message().to_string()),
                Err(_) => Value::Error(format!("plugin {}: function `{name}` panicked", ctx.tag)),
            }
        }
    };
    Writer::new(MSG_RESULT).u64(id).value(&value).finish()
}
