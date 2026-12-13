//! Wasm backend, in Rust (plan §18.4).
//!
//! Faithful port of `src/backends/wasm` (the deleted C++ shim), which this replaces.
//! One embedded wasmtime engine per process; only `press_shim_wasm()` is
//! exported. A wasm trap becomes a press error value, never a host crash.
//!
//! The bootstrap module below provides inc/add/raise/eval for acceptance
//! testing; it imports one host function, `press_raise`, purely so a guest
//! `raise()` can produce a trap with a message (wasm has no way to carry
//! trap text on its own). Values cross as i64 press_val bits unless the
//! guest signature says f64, in which case the shim unboxes/boxes the
//! number at the boundary. `concat` is implemented on the host because a
//! wasm guest cannot allocate press strings without a shared allocator.
//!
//! `press/tests/shim_test.rs` (wasm cases) is the differential gate.

#![allow(non_camel_case_types, dead_code)]

use std::ffi::CStr;
use std::sync::{Mutex, MutexGuard};

use wasmtime::{Caller, Engine, Error, Extern, Func, Instance, Module, Store, Trap, Val, ValType};

mod abi;
mod shim;

pub use abi::*;
pub use shim::*;

// ---------------------------------------------------------------------------
// Runtime mirror of the C++ shim
// ---------------------------------------------------------------------------

struct Runtime {
    store: Option<Store<()>>,
    instance: Option<Instance>,
    attempted: bool,
    ready: bool,
    // Opaque guest objects: process-lifetime handles. Entries are never
    // removed except via `release()`.
    handles: Vec<Val>,
}

// SAFETY: one engine per process behind the mutex; wasmtime Store/Instance/
// Val are Send when their contents are, and `()` is Send. Every entry point
// holds the lock for its whole body.
unsafe impl Send for Runtime {}

static RUNTIME: Mutex<Runtime> = Mutex::new(Runtime {
    store: None,
    instance: None,
    attempted: false,
    ready: false,
    handles: Vec::new(),
});

fn lock_runtime() -> MutexGuard<'static, Runtime> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn fail(out: *mut press_val, message: &str, status: press_status) -> press_status {
    eprintln!("press wasm shim: {message}");
    if !out.is_null() {
        unsafe { *out = press_error_value(message) };
    }
    status
}

const K_WAT: &str = r#"(module
  (import "env" "press_raise" (func $press_raise))
  (func $inc (param $x f64) (result f64)
    (f64.add (local.get $x) (f64.const 1)))
  (func $add (param $a f64) (param $b f64) (result f64)
    (f64.add (local.get $a) (local.get $b)))
  (func $raise
    (call $press_raise)
    (unreachable))
  (func $eval (param $src i64) (result f64)
    ;; eval cannot be implemented in pure wasm without host imports.
    (f64.const 0))
  (export "inc" (func $inc))
  (export "add" (func $add))
  (export "raise" (func $raise))
  (export "eval" (func $eval))
)
"#;

/// Caller holds the runtime lock.
fn ensure_runtime_locked(rt: &mut Runtime, out: *mut press_val) -> press_status {
    if rt.ready {
        return PRESS_STATUS_OK;
    }
    if rt.attempted {
        return fail(out, "Wasm runtime initialization failed earlier", PRESS_STATUS_ERR);
    }
    rt.attempted = true;

    let engine = match Engine::new(&wasmtime::Config::new()) {
        Ok(e) => e,
        Err(e) => return fail(out, &format!("wasmtime engine: {e}"), PRESS_STATUS_ERR),
    };
    let mut store = Store::new(&engine, ());
    let module = match Module::new(&engine, K_WAT) {
        Ok(m) => m,
        Err(e) => return fail(out, &format!("wasmtime module: {e}"), PRESS_STATUS_ERR),
    };

    // Host import: raise a trap whose message names the guest's intent, so
    // the press side sees a normal error value with a useful message. The
    // error's root cause is a real `Trap` (UnreachableCodeReached) so the
    // press side reports PRESS_STATUS_THROW like the C++ shim's wasm_trap_t,
    // while the anyhow context carries the "intentional" text.
    let raise = Func::wrap(
        &mut store,
        |_: Caller<'_, ()>| -> Result<(), Error> {
            Err(Error::new(Trap::UnreachableCodeReached)
                .context("press wasm shim: intentional"))
        },
    );
    let instance = match Instance::new(&mut store, &module, &[Extern::Func(raise)]) {
        Ok(i) => i,
        Err(e) => return fail(out, &format!("wasmtime instance: {e}"), PRESS_STATUS_ERR),
    };

    rt.store = Some(store);
    rt.instance = Some(instance);
    rt.ready = true;
    PRESS_STATUS_OK
}

fn press_to_wasm(v: press_val, ty: &ValType) -> Val {
    // wasmtime::Val stores float raw bits, matching how press_val boxes f64.
    if matches!(ty, ValType::F64) {
        return Val::F64(if press_is_number(v) { press_as_number(v).to_bits() } else { 0.0f64.to_bits() });
    }
    Val::I64(v as i64)
}

fn wasm_to_press(val: &Val) -> press_val {
    // Mirrors the C++ shim: F64 unboxes to a press number, I64 reinterprets
    // as press_val bits; every other kind becomes null.
    match val {
        Val::F64(bits) => press_number(f64::from_bits(*bits)),
        Val::I64(i) => *i as u64,
        _ => press_tagged(TAG_NULL, 0),
    }
}

/// Caller holds the runtime lock.
fn call_export_locked(
    rt: &mut Runtime,
    name: &str,
    args: *const press_val,
    argc: u32,
    out: *mut press_val,
) -> press_status {
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };

    let store = match rt.store.as_mut() {
        Some(s) => s,
        None => return fail(out, "Wasm runtime is not initialized", PRESS_STATUS_ERR),
    };
    let instance = match rt.instance {
        Some(i) => i,
        None => return fail(out, "Wasm runtime is not initialized", PRESS_STATUS_ERR),
    };

    let Some(func) = instance.get_func(&mut *store, name) else {
        return fail(out, &format!("wasm export not found: {name}"), PRESS_STATUS_ERR);
    };

    let ty = func.ty(&*store);
    let params: Vec<ValType> = ty.params().collect();
    let nresults = ty.results().len();
    if params.len() != argc as usize {
        return fail(out, "wasm function arity mismatch", PRESS_STATUS_ERR);
    }

    let argv: Vec<Val> = (0..argc as usize)
        .map(|i| press_to_wasm(unsafe { *args.add(i) }, &params[i]))
        .collect();
    let mut results = vec![Val::I32(0); nresults];

    match func.call(&mut *store, &argv, &mut results) {
        Ok(()) => {
            unsafe {
                *out = results.first().map(wasm_to_press).unwrap_or_else(|| press_tagged(TAG_NULL, 0));
            }
            PRESS_STATUS_OK
        }
        Err(err) => {
            // Mirrors the C++ shim's wasmtime_error_t vs wasm_trap_t split:
            // a root-cause Trap is PRESS_STATUS_THROW, anything else ERR.
            let is_trap = err.root_cause().is::<Trap>();
            let status = if is_trap { PRESS_STATUS_THROW } else { PRESS_STATUS_ERR };
            // `{err:#}` prints the anyhow chain (wasmtime context → host
            // message → trap code) so the guest's "intentional" text
            // reaches stderr like the C shim's trap message did.
            let message = if is_trap {
                format!("wasm trap: {err:#}")
            } else {
                format!("wasm call error: {err:#}")
            };
            fail(out, &message, status)
        }
    }
}

fn call_export(name: &str, args: *const press_val, argc: u32, out: *mut press_val) -> press_status {
    let mut rt = lock_runtime();
    let mut ignored = press_tagged(TAG_NULL, 0);
    let out = if out.is_null() { &mut ignored as *mut press_val } else { out };
    let status = ensure_runtime_locked(&mut rt, out);
    if status != PRESS_STATUS_OK {
        return status;
    }
    call_export_locked(&mut rt, name, args, argc, out)
}
