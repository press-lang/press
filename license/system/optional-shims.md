# Optional shim runtimes (linked only when their language is used)

press itself (rho/presslang) does not link these. `rho build` uses a
language runtime only for languages a project actually steals (see
press/ecosystems/*.toml), and each runtime's licence applies to programs
built or bridged with it:

- Node.js (javascript/typescript): MIT-style licence in the Node
  distribution (LICENSE in the Node source/binary tarball).
- JVM / Java / Kotlin: GPL-2.0 with Classpath Exception (OpenJDK) —
  see the JDK's LICENSE + ASSEMBLY_EXCEPTION files.
- Ruby: Ruby Licence / BSD-2-Clause dual (see ruby.wasm distribution).
- Python: PSF Licence (CPython wasm32-wasi runtime or host bridge).
- Lua: MIT (text fetched into system/lua/ by this generator).
- wasm-aot: no external runtime; lowered in-process by press::wasm_lower.

Present on generation host: Node.js headers (/usr/include/node).
