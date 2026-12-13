;; Bootstrap guest for the wasm-aot lane (plan §4): the same surface the
;; wasmtime shim's built-in module exposes (inc/add/raise/eval), lowered
;; to native code at `rho build` time by press::wasm_lower instead of
;; interpreted. `raise` traps via unreachable, exactly like the shim's
;; host-import trap. Rebuild the .wasm with:
;;   wat2wasm shims/wasm-aot/bootstrap.wat -o shims/wasm-aot/bootstrap.wasm
(module
  (func (export "inc") (param f64) (result f64)
    (f64.add (local.get 0) (f64.const 1)))
  (func (export "add") (param f64 f64) (result f64)
    (f64.add (local.get 0) (local.get 1)))
  (func (export "raise") (unreachable))
  (func (export "eval") (param i64) (result f64)
    (f64.const 0))
)
