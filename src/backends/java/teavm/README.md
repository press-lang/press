TeaVM 0.10.0 CLI jars (Apache-2.0), downloaded from Maven Central.
Used by `press_wasm_compiler` (TeaVM entry) for the Java/Kotlin -> WASI module
lane (`webassembly-wasi` target). The frontend runs these jars with a Java
17/21 runtime (`org.teavm.cli.TeaVMRunner`) at build time only; no JVM is
present at run time.

Version: 0.10.0 (pinned). Jars and SHA-256 sums are recorded in `SHA256SUMS`.
