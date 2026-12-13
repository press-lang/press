# Optional shim runtimes (linked only when their language is used)

press itself (rho/presslang) does not link these. `rho build` compiles and
links a shim only for languages a project actually steals (see
press/ecosystems/*.toml), and each shim's licence applies to programs
built with it:

- Node.js (javascript/typescript shim): MIT-style licence in the Node
  distribution (LICENSE in the Node source/binary tarball).
- JVM / Java / Kotlin: GPL-2.0 with Classpath Exception (OpenJDK) —
  see the JDK's LICENSE + ASSEMBLY_EXCEPTION files.
- Ruby: Ruby Licence / BSD-2-Clause dual (see libruby distribution).
- Python: PSF Licence (child process via src/backends/python; not linked).
- Lua: MIT (text fetched into system/lua/ by this generator).
- wasmtime: Apache-2.0 with LLVM Exception (text in system/wasmtime/).

Present on generation host: Node.js headers (/usr/include/node).
