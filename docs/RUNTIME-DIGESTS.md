# Pinned Guest Runtime Digests

Each embedded guest runtime is a prebuilt static archive checked into
`press/src/backends/<runtime>/` and linked into the build-time `.wasm` guest by
`press_wasm_frontend`. The archive bytes are the pin: the version file and the
SHA-256 below are checked by `tests/runtime_digest_test.rs` on every test run.
If an archive is rebuilt, update its version and digest here in the same change.

| Language key(s) | Runtime | Version | Archive | SHA-256 |
|---|---|---|---|---|
| `javascript`, `typescript` | QuickJS + wasi-libc | 2024-01-13 | `src/backends/quickjs/libpress_qjs_rt.a` | `ef7c287a620141e451f1775c598f283b26e5d1f6ac974aa3e0a48e95b221b637` |
| `lua` | Lua 5.4 + wasi-libc | 5.4.7 | `src/backends/lua/libpress_lua_rt.a` | `d422cba896afc43d058227f98b49f11a9f60e44012ad73ed73b58a45e4c437ad` |
| `ruby` | mruby + wasi-libc | 3.3.0 | `src/backends/ruby/libpress_ruby_rt.a` | `33f8b1a4400c007d9ef23fb4b1322ad062b7940d2cdcbb000ae3b764fe79e0be` |
| `python`, `python-binary`, `python-wheel` | CPython + wasi-libc | 3.13.11 | `src/backends/python/libpress_python_rt.a` | `aab908bff7dd4beb3df1a30fe7409ea3608c4401ab31e4568ac6db983b7c0621` |
| `php` | PHP embed + wasi-libc | 8.2.6 | `src/backends/php/libpress_php_rt.a` | `48c73215167196cf2d715ff90d27c511e9e8ed6ce8c41f1fc44847e85a3e5bab` |
| `c`, `cpp` | clang `--target=wasm32` + host WASI sysroot | host clang | none embedded | n/a (built at build time) |
| `rust` | cargo, `wasm32-wasip1` target | host rustc | none embedded | n/a (built at build time) |
| `go` | Go >= 1.24 wasip1 reactor (`-buildmode=c-shared`) | host Go | none embedded | n/a (built at build time) |
| `swift` | host Swift >= 6.1 + SwiftWasm `wasm32-unknown-wasi` SDK (`swift build --swift-sdk`) | host `swiftc` + Swift SDK | none embedded | n/a (SDK installed with `swift sdk install`, pinned below) |
| `java`, `kotlin` | TeaVM CLI + classlib (`webassembly-wasi` target) | 0.10.0 | `src/backends/java/teavm/jars/` (40 jars; checksums in `src/backends/java/teavm/SHA256SUMS`) | manifest `SHA256SUMS` = `1ccdb9a1e0df49d2085f5d8d79648a18e4fa9977242af0f3c1e9e057344132f9` |
| `csharp` | host .NET 10.0.116 SDK with `wasi-experimental` workload (Mono WASI runtime) + wasi-sdk 25 | host `dotnet` + wasi-sdk | none embedded | n/a (build-time toolchain) |

Version files beside the archives: `src/backends/quickjs/QUICKJS-VERSION`,
`src/backends/ruby/MRUBY-VERSION`, `src/backends/python/PYTHON-VERSION`, and
`src/backends/php/PHP-VERSION` (the Lua version is recorded in
`src/backends/lua/README.md`).

SWIFTWASM SDK pin (installed on the build host with `swift sdk install`):
`https://github.com/swiftwasm/swift/releases/download/swift-wasm-6.1-RELEASE/swift-wasm-6.1-RELEASE-wasm32-unknown-wasi.artifactbundle.zip`
SHA-256 `7550b4c77a55f4b637c376f5d192f297fe185607003a6212ad608276928db992`.
It is a toolchain SDK (not an archive linked into the guest), so it is recorded
here for reproducibility rather than checked by `tests/runtime_digest_test.rs`.

Java/Kotlin TeaVM 0.10.0 jars are vendored under
`src/backends/java/teavm/jars/` with per-jar SHA-256 sums in
`src/backends/java/teavm/SHA256SUMS`; the frontend runs them with a Java 17/21
runtime at build time only. C# uses the host .NET 10.0.116 SDK with the
`wasi-experimental` workload and wasi-sdk 25 at build time. Other runtime
assets resolve through the upstream catalog in `src/runtime.rs` and are cached
under `$STORE/runtime/<language>/<version>/` with their pinned SHA-256.
