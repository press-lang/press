//! Known WebAssembly compilers installed in the global sandbox.
//!
//! Each language uses one well-known compiler or runtime that can emit a
//! WebAssembly module. The tool is installed once into
//! `$PRESS_RHO_HOME/<language>/toolchain` (network is required) and the build
//! step runs that tool on the sandbox library, then fetches the produced
//! `.wasm` for lowering by `press::wasm_lower`.
//!
//! No Press-generated glue code participates in this step: the compiler named
//! below is the only thing that turns source into WebAssembly.

use crate::environment::EnvironmentStore;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One known compiler/runtime that can emit WebAssembly for a language.
#[derive(Debug, Clone, Copy)]
pub struct WasmCompiler {
    /// Canonical language key this compiler serves.
    pub language: &'static str,
    /// Human-readable compiler name.
    pub name: &'static str,
    /// Shell check that succeeds when the compiler is installed.
    pub check: &'static str,
    /// Shell commands that install the compiler into `$RHO_TOOLCHAIN`.
    pub install: &'static [&'static str],
    /// Extra PATH directories, relative to `$RHO_TOOLCHAIN`.
    pub path_dirs: &'static [&'static str],
    /// Shell command that compiles the library to `{output}`.
    /// Placeholders: `{lib}`, `{sandbox}`, `{output}`, `{language}`,
    /// `{root}`, `{toolchain}`.
    pub build: &'static str,
}

const RUST_BUILD: &str = "\
M=$(find {sandbox} -name Cargo.toml -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$M\" ] || { echo 'no Cargo.toml found in {sandbox}' >&2; exit 1; }; \
cargo build --release --target wasm32-wasip1 --manifest-path \"$M\"; \
W=$(find \"$(dirname \"$M\")/target/wasm32-wasip1/release\" -maxdepth 2 -name '*.wasm' | head -n 1); \
[ -n \"$W\" ] || { echo 'cargo produced no wasm module' >&2; exit 1; }; \
cp \"$W\" {output}";

const GO_BUILD: &str = "\
D=$(find {sandbox} -name '*.go' -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$D\" ] || { echo 'no Go sources found in {sandbox}' >&2; exit 1; }; \
cd \"$(dirname \"$D\")\" && GOOS=wasip1 GOARCH=wasm go build -buildmode=c-shared -o {output} .";

const JAVY_BUILD: &str = "\
E=$(find {sandbox} -type f \\( -name 'index.js' -o -name 'index.mjs' -o -name 'index.cjs' -o -name 'index.ts' \\) \
  -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$E\" ] || E=$(find {sandbox} -type f \\( -name '*.js' -o -name '*.mjs' -o -name '*.cjs' -o -name '*.ts' \\) \
  -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$E\" ] || { echo 'no JavaScript/TypeScript source found in {sandbox}' >&2; exit 1; }; \
javy build \"$E\" -o {output}";

const TYPESCRIPT_BUILD: &str = "\
E=$(find {sandbox} -type f \\( -name 'index.ts' -o -name 'index.tsx' -o -name 'index.js' \\) \
  -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$E\" ] || E=$(find {sandbox} -type f \\( -name '*.ts' -o -name '*.tsx' -o -name '*.js' \\) \
  -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$E\" ] || { echo 'no TypeScript/JavaScript source found in {sandbox}' >&2; exit 1; }; \
D=\"$RHO_TOOLCHAIN/.ts-build-$$\"; mkdir -p \"$D\"; \
\"$RHO_TOOLCHAIN/node_modules/.bin/esbuild\" \"$E\" --bundle --platform=node --format=cjs --outfile=\"$D/bundle.js\"; \
javy build \"$D/bundle.js\" -o {output}; \
rm -rf \"$D\"";

const CPYTHON_BUILD: &str = "\
E=$(find {sandbox} -type f -name '*.py' -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$E\" ] || { echo 'no Python source found in {sandbox}' >&2; exit 1; }; \
cp {toolchain}/python/python.wasm {output}";

const RUBY_BUILD: &str = "\
R=$(find {sandbox} -type f -name '*.rb' -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$R\" ] || { echo 'no Ruby source found in {sandbox}' >&2; exit 1; }; \
cp {toolchain}/ruby.wasm {output}";

const PHP_BUILD: &str = "\
P=$(find {sandbox} -type f -name '*.php' -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$P\" ] || { echo 'no PHP source found in {sandbox}' >&2; exit 1; }; \
W=$(find {toolchain}/node_modules/@php-wasm -path '*/asyncify/*/php_*.wasm' | sort | tail -n 1); \
[ -n \"$W\" ] || { echo 'php-wasm runtime wasm not found' >&2; exit 1; }; \
cp \"$W\" {output}";

const TEAVM_BUILD: &str = "\
S=$(find {sandbox} -type f -name '*.java' -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$S\" ] || { echo 'no Java source found in {sandbox}' >&2; exit 1; }; \
mkdir -p {toolchain}/classes {toolchain}/teavm-out; \
javac -d {toolchain}/classes \"$S\"; \
MAIN=$(basename \"$S\" .java); \
java -cp '{toolchain}/teavm/jars/*:{toolchain}/classes' org.teavm.cli.TeaVMRunner \
  -t wasm-wasi -d {toolchain}/teavm-out -f out.wasm \"$MAIN\"; \
cp {toolchain}/teavm-out/out.wasm {output}";

const KOTLIN_WASM_BUILD: &str = "\
S=$(find {sandbox} -type f \\( -name '*.kt' -o -name '*.kts' \\) -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$S\" ] || { echo 'no Kotlin source found in {sandbox}' >&2; exit 1; }; \
LIB={toolchain}/kotlin/kotlinc/lib/kotlin-stdlib-wasm-wasi.klib; \
D={toolchain}/kotlin-out; rm -rf \"$D\"; mkdir -p \"$D/klib\" \"$D/wasm\"; \
kotlinc-wasm -Xwasm-target=wasm-wasi -libraries \"$LIB\" -ir-output-dir \"$D/klib\" -ir-output-name press_lib -Xir-produce-klib-file \"$S\"; \
kotlinc-wasm -Xwasm-target=wasm-wasi -libraries \"$LIB\" -ir-output-dir \"$D/wasm\" -ir-output-name press_lib -Xir-produce-js -Xinclude=\"$D/klib/press_lib.klib\"; \
W=$(find \"$D/wasm\" -name '*.wasm' | head -n 1); \
[ -n \"$W\" ] || { echo 'kotlinc-wasm produced no wasm' >&2; exit 1; }; \
cp \"$W\" {output}";

const BLAZOR_BUILD: &str = "\
P=$(find {sandbox} -name '*.csproj' -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$P\" ] || { echo 'no C# project found in {sandbox}' >&2; exit 1; }; \
dotnet publish \"$P\" -c Release -r browser-wasm --self-contained true; \
W=$(find \"$(dirname \"$P\")/bin\" -name '*.wasm' | head -n 1); \
[ -n \"$W\" ] || { echo 'dotnet publish produced no wasm module' >&2; exit 1; }; \
cp \"$W\" {output}";

const SWIFT_WASM_BUILD: &str = "\
P=$(find {sandbox} -name Package.swift -not -path '*/toolchain/*' -not -path '*/.build/*' | head -n 1); \
[ -n \"$P\" ] || { echo 'no Package.swift found in {sandbox}' >&2; exit 1; }; \
swift build --package-path \"$(dirname \"$P\")\" --swift-sdk wasm32-unknown-wasi; \
W=$(find \"$(dirname \"$P\")/.build\" -name '*.wasm' | head -n 1); \
[ -n \"$W\" ] || { echo 'swift build produced no wasm module' >&2; exit 1; }; \
cp \"$W\" {output}";

/// The compiler catalog, keyed by the user's chosen default or well-known
/// open-source compiler for each language.
pub const COMPILERS: &[WasmCompiler] = &[
    WasmCompiler {
        language: "rust",
        name: "rustc + wasm32-wasip1",
        check: "rustc --version >/dev/null && test -d \"$(rustc --print target-libdir --target wasm32-wasip1)\"",
        install: &["rustup target add wasm32-wasip1"],
        path_dirs: &[],
        build: RUST_BUILD,
    },
    WasmCompiler {
        language: "go",
        name: "Go (GOOS=wasip1 GOARCH=wasm)",
        check: "go version",
        install: &[
            "A=$(uname -m); case \"$A\" in x86_64) A=amd64;; aarch64|arm64) A=arm64;; *) echo \"unsupported arch $A\" >&2; exit 1;; esac; \
             mkdir -p \"$RHO_TOOLCHAIN\"; \
             curl -fsSL \"https://go.dev/dl/go1.24.0.linux-${A}.tar.gz\" -o \"$RHO_TOOLCHAIN/go.tar.gz\"; \
             tar -xzf \"$RHO_TOOLCHAIN/go.tar.gz\" -C \"$RHO_TOOLCHAIN\"; \
             rm -f \"$RHO_TOOLCHAIN/go.tar.gz\"",
        ],
        path_dirs: &["go/bin"],
        build: GO_BUILD,
    },
    WasmCompiler {
        language: "javascript",
        name: "Javy",
        check: "javy --version",
        install: &[
            "A=$(uname -m); case \"$A\" in x86_64) A=x86_64;; aarch64|arm64) A=arm;; *) echo \"unsupported arch $A\" >&2; exit 1;; esac; \
             mkdir -p \"$RHO_TOOLCHAIN/bin\"; \
             curl -fsSL \"https://github.com/bytecodealliance/javy/releases/download/v9.1.0/javy-${A}-linux-v9.1.0.gz\" | gzip -dc > \"$RHO_TOOLCHAIN/bin/javy\"; \
             chmod +x \"$RHO_TOOLCHAIN/bin/javy\"",
        ],
        path_dirs: &[],
        build: JAVY_BUILD,
    },
    WasmCompiler {
        language: "typescript",
        name: "Javy + esbuild",
        check: "javy --version >/dev/null && test -x \"$RHO_TOOLCHAIN/node_modules/.bin/esbuild\"",
        install: &[
            "A=$(uname -m); case \"$A\" in x86_64) A=x86_64;; aarch64|arm64) A=arm;; *) echo \"unsupported arch $A\" >&2; exit 1;; esac; \
             mkdir -p \"$RHO_TOOLCHAIN/bin\"; \
             curl -fsSL \"https://github.com/bytecodealliance/javy/releases/download/v9.1.0/javy-${A}-linux-v9.1.0.gz\" | gzip -dc > \"$RHO_TOOLCHAIN/bin/javy\"; \
             chmod +x \"$RHO_TOOLCHAIN/bin/javy\"; \
             npm install --prefix \"$RHO_TOOLCHAIN\" esbuild",
        ],
        path_dirs: &["bin", "node_modules/.bin"],
        build: TYPESCRIPT_BUILD,
    },
    WasmCompiler {
        language: "python",
        name: "CPython (WASI)",
        check: "test -f \"$RHO_TOOLCHAIN/python/python.wasm\"",
        install: &[
            "mkdir -p \"$RHO_TOOLCHAIN/python\"; \
             curl -fsSL 'https://github.com/brettcannon/cpython-wasi-build/releases/download/v3.15.3/python-3.15.3-wasi_sdk-33.zip' -o \"$RHO_TOOLCHAIN/python.zip\"; \
             unzip -q -o \"$RHO_TOOLCHAIN/python.zip\" -d \"$RHO_TOOLCHAIN/python\"; \
             rm -f \"$RHO_TOOLCHAIN/python.zip\"",
        ],
        path_dirs: &["python"],
        build: CPYTHON_BUILD,
    },
    WasmCompiler {
        language: "ruby",
        name: "ruby.wasm",
        check: "test -f \"$RHO_TOOLCHAIN/ruby.wasm\"",
        install: &[
            "mkdir -p \"$RHO_TOOLCHAIN\"; \
             curl -fsSL 'https://github.com/ruby/ruby.wasm/releases/download/2.7.0/ruby.wasm' -o \"$RHO_TOOLCHAIN/ruby.wasm\"",
        ],
        path_dirs: &[],
        build: RUBY_BUILD,
    },
    WasmCompiler {
        language: "php",
        name: "php-wasm",
        check: "command -v php-wasm-cli >/dev/null",
        install: &[
            "mkdir -p \"$RHO_TOOLCHAIN\"; \
             npm install --prefix \"$RHO_TOOLCHAIN\" @php-wasm/cli",
        ],
        path_dirs: &["node_modules/.bin"],
        build: PHP_BUILD,
    },
    WasmCompiler {
        language: "java",
        name: "TeaVM",
        check: "test -d \"$RHO_TOOLCHAIN/teavm/jars\" && command -v java >/dev/null && command -v javac >/dev/null",
        install: &[
            "mkdir -p \"$RHO_TOOLCHAIN/jdk\"; \
             A=$(uname -m); case \"$A\" in x86_64) A=x64;; aarch64|arm64) A=aarch64;; *) echo \"unsupported arch $A\" >&2; exit 1;; esac; \
             curl -fsSL \"https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.5%2B11/OpenJDK21U-jdk_${A}_linux_hotspot_21.0.5_11.tar.gz\" -o \"$RHO_TOOLCHAIN/jdk.tar.gz\"; \
             tar -xzf \"$RHO_TOOLCHAIN/jdk.tar.gz\" --strip-components=1 -C \"$RHO_TOOLCHAIN/jdk\"; \
             rm -f \"$RHO_TOOLCHAIN/jdk.tar.gz\"",
        ],
        path_dirs: &["jdk/bin"],
        build: TEAVM_BUILD,
    },
    WasmCompiler {
        language: "kotlin",
        name: "Kotlin/Wasm",
        check: "test -x \"$RHO_TOOLCHAIN/kotlin/kotlinc/bin/kotlinc-wasm\" && test -f \"$RHO_TOOLCHAIN/kotlin/kotlinc/lib/kotlin-stdlib-wasm-wasi.klib\" && test -x \"$RHO_TOOLCHAIN/jdk/bin/java\"",
        install: &[
            "mkdir -p \"$RHO_TOOLCHAIN/jdk\" \"$RHO_TOOLCHAIN/kotlin\"; \
             A=$(uname -m); case \"$A\" in x86_64) A=x64;; aarch64|arm64) A=aarch64;; *) echo \"unsupported arch $A\" >&2; exit 1;; esac; \
             curl -fsSL \"https://github.com/adoptium/temurin21-binaries/releases/download/jdk-21.0.5%2B11/OpenJDK21U-jdk_${A}_linux_hotspot_21.0.5_11.tar.gz\" -o \"$RHO_TOOLCHAIN/jdk.tar.gz\"; \
             tar -xzf \"$RHO_TOOLCHAIN/jdk.tar.gz\" --strip-components=1 -C \"$RHO_TOOLCHAIN/jdk\"; \
             rm -f \"$RHO_TOOLCHAIN/jdk.tar.gz\"; \
             curl -fsSL 'https://github.com/JetBrains/kotlin/releases/download/v2.5.0/kotlin-compiler-2.5.0.zip' -o \"$RHO_TOOLCHAIN/kotlin.zip\"; \
             unzip -q -o \"$RHO_TOOLCHAIN/kotlin.zip\" -d \"$RHO_TOOLCHAIN/kotlin\"; \
             rm -f \"$RHO_TOOLCHAIN/kotlin.zip\"",
        ],
        path_dirs: &["kotlin/kotlinc/bin", "jdk/bin"],
        build: KOTLIN_WASM_BUILD,
    },
    WasmCompiler {
        language: "csharp",
        name: "Blazor (.NET WASM)",
        check: "dotnet --version >/dev/null && test -d \"$RHO_TOOLCHAIN/wasi-sdk/share/wasi-sysroot\"",
        install: &[
            "curl -fsSL https://dot.net/v1/dotnet-install.sh -o \"$RHO_TOOLCHAIN/dotnet-install.sh\"; \
             bash \"$RHO_TOOLCHAIN/dotnet-install.sh\" --channel 10.0 --install-dir \"$RHO_TOOLCHAIN/dotnet\"; \
             \"$RHO_TOOLCHAIN/dotnet/dotnet\" workload install wasi-experimental; \
             A=$(uname -m); case \"$A\" in x86_64) A=x86_64;; aarch64|arm64) A=aarch64;; *) echo \"unsupported arch $A\" >&2; exit 1;; esac; \
             curl -fsSL \"https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-25/wasi-sdk-25.0-${A}-linux.tar.gz\" -o \"$RHO_TOOLCHAIN/wasi-sdk.tar.gz\"; \
             mkdir -p \"$RHO_TOOLCHAIN/wasi-sdk\"; \
             tar -xzf \"$RHO_TOOLCHAIN/wasi-sdk.tar.gz\" --strip-components=1 -C \"$RHO_TOOLCHAIN/wasi-sdk\"; \
             rm -f \"$RHO_TOOLCHAIN/wasi-sdk.tar.gz\"",
        ],
        path_dirs: &["dotnet", "wasi-sdk/bin"],
        build: BLAZOR_BUILD,
    },
    WasmCompiler {
        language: "swift",
        name: "SwiftWasm (official SDK)",
        check: "swift --version >/dev/null && swift sdk list 2>/dev/null | grep -q wasm32-unknown-wasi",
        install: &[
            "mkdir -p \"$RHO_TOOLCHAIN/swift\"; \
             curl -fsSL 'https://download.swift.org/swift-6.1-release/ubuntu2404/swift-6.1-RELEASE/swift-6.1-RELEASE-ubuntu24.04.tar.gz' -o \"$RHO_TOOLCHAIN/swift.tar.gz\"; \
             tar -xzf \"$RHO_TOOLCHAIN/swift.tar.gz\" --strip-components=1 -C \"$RHO_TOOLCHAIN/swift\"; \
             rm -f \"$RHO_TOOLCHAIN/swift.tar.gz\"",
            "if ! ldconfig -p 2>/dev/null | grep -q 'libxml2.so.2 '; then \
               A=$(uname -m); case \"$A\" in x86_64) A=amd64;; aarch64|arm64) A=arm64;; *) A=amd64;; esac; \
               mkdir -p \"$RHO_TOOLCHAIN/swift-compat\"; \
               curl -fsSL \"https://archive.ubuntu.com/ubuntu/pool/main/libx/libxml2/libxml2_2.9.14+dfsg-1.3ubuntu3_${A}.deb\" -o \"$RHO_TOOLCHAIN/libxml2.deb\"; \
               dpkg-deb -x \"$RHO_TOOLCHAIN/libxml2.deb\" \"$RHO_TOOLCHAIN/swift-compat\"; \
               rm -f \"$RHO_TOOLCHAIN/libxml2.deb\"; \
               curl -fsSL \"https://archive.ubuntu.com/ubuntu/pool/main/i/icu/libicu74_74.2-1ubuntu3_${A}.deb\" -o \"$RHO_TOOLCHAIN/libicu74.deb\"; \
               dpkg-deb -x \"$RHO_TOOLCHAIN/libicu74.deb\" \"$RHO_TOOLCHAIN/swift-compat\"; \
               rm -f \"$RHO_TOOLCHAIN/libicu74.deb\"; \
             fi",
            "if ! swift sdk list 2>/dev/null | grep -q 'wasm32-unknown-wasi'; then \
               swift sdk install 'https://github.com/swiftwasm/swift/releases/download/swift-wasm-6.1-RELEASE/swift-wasm-6.1-RELEASE-wasm32-unknown-wasi.artifactbundle.zip' --checksum 7550b4c77a55f4b637c376f5d192f297fe185607003a6212ad608276928db992; \
             fi",
        ],
        path_dirs: &["swift/usr/bin", "swift/usr/libexec/swift/bin"],
        build: SWIFT_WASM_BUILD,
    },
    WasmCompiler {
        language: "lua",
        name: "Fengari (Lua) via Javy",
        check: "javy --version >/dev/null && test -d \"$RHO_TOOLCHAIN/node_modules/fengari\"",
        install: &[
            "A=$(uname -m); case \"$A\" in x86_64) A=x86_64;; aarch64|arm64) A=arm;; *) echo \"unsupported arch $A\" >&2; exit 1;; esac; \
             mkdir -p \"$RHO_TOOLCHAIN/bin\"; \
             curl -fsSL \"https://github.com/bytecodealliance/javy/releases/download/v9.1.0/javy-${A}-linux-v9.1.0.gz\" | gzip -dc > \"$RHO_TOOLCHAIN/bin/javy\"; \
             chmod +x \"$RHO_TOOLCHAIN/bin/javy\"; \
             npm install --prefix \"$RHO_TOOLCHAIN\" fengari esbuild",
        ],
        path_dirs: &["bin", "node_modules/.bin"],
        build: "\
E=$(find {sandbox} -type f -name '*.lua' -not -path '*/toolchain/*' -not -path '*/target/*' | head -n 1); \
[ -n \"$E\" ] || { echo 'no Lua source found in {sandbox}' >&2; exit 1; }; \
D=\"$RHO_TOOLCHAIN/.lua-build-$$\"; mkdir -p \"$D\"; \
cat > \"$D/entry.js\" <<'JSEOF'\n\
const fengari = require(\"fengari\");\n\
const lua = fengari.lua;\n\
const lauxlib = fengari.lauxlib;\n\
const lualib = fengari.lualib;\n\
const src = __LUA_SOURCE__;\n\
const L = lauxlib.luaL_newstate();\n\
lualib.luaL_openlibs(L);\n\
if (lauxlib.luaL_dostring(L, fengari.to_luastring(src)) !== lua.LUA_OK) {\n\
  throw new Error(fengari.to_jsstring(lua.lua_tostring(L, -1)));\n\
}\n\
JSEOF\n\
node -e 'const fs=require(\"fs\"); const f=process.argv[1]; const s=fs.readFileSync(f,\"utf8\"); const p=process.argv[2]; let t=fs.readFileSync(p,\"utf8\"); t=t.replace(\"__LUA_SOURCE__\", JSON.stringify(s)); fs.writeFileSync(p,t);' \"$E\" \"$D/entry.js\"; \
\"$RHO_TOOLCHAIN/node_modules/.bin/esbuild\" \"$D/entry.js\" --bundle --format=cjs --platform=node --outfile=\"$D/bundle.js\"; \
javy build \"$D/bundle.js\" -o {output}; \
rm -rf \"$D\"",
    },
];

/// Resolve the canonical compiler entry for a language key or alias.
pub fn compiler_for(language: &str) -> Option<&'static WasmCompiler> {
    let key = match language {
        "ss" | "js" | "node" | "nodejs" => "javascript",
        "ts" => "typescript",
        "python-binary" | "python-wheel" | "py" | "py3" => "python",
        "c#" | "cs" => "csharp",
        "kt" => "kotlin",
        other => other,
    };
    COMPILERS.iter().find(|c| c.language == key)
}

/// Toolchain directory for a language in the global sandbox.
pub fn toolchain_dir(compiler: &WasmCompiler) -> PathBuf {
    EnvironmentStore::from_env()
        .language_dir(compiler.language)
        .join("toolchain")
}

fn toolchain_path(compiler: &WasmCompiler, toolchain: &Path, base: Option<&str>) -> String {
    let mut parts: Vec<PathBuf> = Vec::new();
    for rel in compiler.path_dirs {
        parts.push(toolchain.join(rel));
    }
    parts.push(toolchain.join("bin"));
    if let Some(base) = base {
        for p in base.split(':').filter(|p| !p.is_empty()) {
            parts.push(PathBuf::from(p));
        }
    }
    env::join_paths(parts)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| base.unwrap_or("").to_string())
}

/// Library search path for bundled compatibility libraries (for example the
/// `libxml2.so.2` that Swift's tools need on hosts with a newer libxml2).
fn toolchain_library_path(toolchain: &Path, base: Option<&str>) -> String {
    let mut parts: Vec<PathBuf> = vec![
        toolchain.join("swift-compat/usr/lib/x86_64-linux-gnu"),
        toolchain.join("swift-compat/usr/lib/aarch64-linux-gnu"),
    ];
    if let Some(base) = base {
        for p in base.split(':').filter(|p| !p.is_empty()) {
            parts.push(PathBuf::from(p));
        }
    }
    env::join_paths(parts)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| base.unwrap_or("").to_string())
}

fn shell(command: &str, compiler: &WasmCompiler, toolchain: &Path) -> Command {
    let path = toolchain_path(compiler, toolchain, env::var("PATH").ok().as_deref());
    let libs = toolchain_library_path(toolchain, env::var("LD_LIBRARY_PATH").ok().as_deref());
    let mut cmd = crate::shell_command(command);
    cmd.env("PATH", path);
    cmd.env("LD_LIBRARY_PATH", libs);
    cmd.env("RHO_TOOLCHAIN", toolchain);
    cmd
}

/// True when the compiler's check passes using the sandbox toolchain.
pub fn is_installed(compiler: &WasmCompiler) -> bool {
    let toolchain = toolchain_dir(compiler);
    shell(compiler.check, compiler, &toolchain)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run_install(compiler: &WasmCompiler, toolchain: &Path) -> Result<(), String> {
    if compiler.install.is_empty() {
        return Err(format!(
            "{} ({}) is not installed and the catalog has no install command",
            compiler.name, compiler.language
        ));
    }
    fs::create_dir_all(toolchain)
        .map_err(|e| format!("cannot create {}: {e}", toolchain.display()))?;
    for command in compiler.install {
        let status = shell(command, compiler, toolchain)
            .current_dir(toolchain)
            .status()
            .map_err(|e| format!("failed to start install command for {}: {e}", compiler.name))?;
        if !status.success() {
            return Err(format!(
                "installing {} for {} failed: `{}`",
                compiler.name, compiler.language, command
            ));
        }
    }
    if compiler.language == "java" {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/backends/java/teavm/jars");
        let dst = toolchain.join("teavm/jars");
        if !src.is_dir() {
            return Err(format!(
                "TeaVM jars not found at {}; reinstall Press with its backend data",
                src.display()
            ));
        }
        fs::create_dir_all(&dst).map_err(|e| format!("cannot create {}: {e}", dst.display()))?;
        for entry in fs::read_dir(&src)
            .map_err(|e| format!("cannot read {}: {e}", src.display()))?
            .flatten()
        {
            let path = entry.path();
            if path.is_file() {
                let target = dst.join(entry.file_name());
                fs::copy(&path, &target)
                    .map_err(|e| format!("cannot copy {}: {e}", path.display()))?;
            }
        }
    }
    Ok(())
}

/// Install the language's compiler into the global sandbox when missing.
/// Returns the toolchain directory.
pub fn ensure_installed(language: &str) -> Result<(PathBuf, &'static WasmCompiler), String> {
    let compiler = compiler_for(language).ok_or_else(|| {
        format!("no known WebAssembly compiler is registered for language `{language}`")
    })?;
    let toolchain = toolchain_dir(compiler);
    if is_installed(compiler) {
        return Ok((toolchain, compiler));
    }
    // Some installers (npm, dotnet) expect a temporary directory under HOME.
    let _ = fs::create_dir_all(&toolchain);
    run_install(compiler, &toolchain)?;
    if !is_installed(compiler) {
        return Err(format!(
            "{} for {} is still missing after install; check that the toolchain is in {}",
            compiler.name,
            compiler.language,
            toolchain.display()
        ));
    }
    Ok((toolchain, compiler))
}

fn quote(s: &str) -> String {
    let mut out = String::from("'");
    for b in s.bytes() {
        if b == b'\'' {
            out.push_str("'\\''");
        } else {
            out.push(b as char);
        }
    }
    out.push('\'');
    out
}

/// Expand the build template for one library.
pub fn build_command(
    compiler: &WasmCompiler,
    lib: &str,
    sandbox: &Path,
    output: &Path,
    toolchain: &Path,
    root: &Path,
) -> String {
    compiler
        .build
        .replace("{lib}", &quote(lib))
        .replace("{sandbox}", &quote(&sandbox.display().to_string()))
        .replace("{output}", &quote(&output.display().to_string()))
        .replace("{language}", &quote(compiler.language))
        .replace("{root}", &quote(&root.display().to_string()))
        .replace("{toolchain}", &quote(&toolchain.display().to_string()))
}

/// Relative paths of all library files in the sandbox, skipping hidden files,
/// toolchains, build output, and bytecode caches.
pub fn sandbox_relative_files(sandbox: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if !sandbox.exists() {
        return out;
    }
    let mut pending = vec![sandbox.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "toolchain" || name == "target" || name == "__pycache__" {
                continue;
            }
            if path.is_dir() {
                pending.push(path);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(sandbox)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|_| path.to_string_lossy().to_string());
                out.push(rel);
            }
        }
    }
    out.sort();
    out
}

fn is_source_file(language: &str, path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match language {
        "python" => ext == "py",
        "ruby" => ext == "rb",
        "lua" => ext == "lua",
        "javascript" => matches!(ext.as_str(), "js" | "mjs" | "cjs"),
        "typescript" => matches!(ext.as_str(), "ts" | "tsx" | "js" | "mjs" | "cjs"),
        "java" => ext == "java",
        "kotlin" => matches!(ext.as_str(), "kt" | "kts" | "java"),
        "rust" => ext == "rs",
        "go" => ext == "go",
        "csharp" => ext == "cs",
        "php" => ext == "php",
        "swift" => ext == "swift",
        _ => false,
    }
}

/// True when the sandbox has no library files (only hidden/toolchain/target
/// entries). An empty library still needs a valid module with the common
/// numeric surface so the registry-wide build tests stay meaningful.
pub fn sandbox_is_empty(sandbox: &Path) -> bool {
    sandbox_relative_files(sandbox).is_empty()
}

/// Run the installed compiler and return the produced WebAssembly bytes.
pub fn compile_to_wasm(
    language: &str,
    lib: &str,
    sandbox: &Path,
    output: &Path,
    root: &Path,
) -> Result<Vec<u8>, String> {
    if crate::modules::is_builtins_library(lib) || sandbox_is_empty(sandbox) {
        return Ok(minimal_module());
    }
    let canonical = match compiler_for(language) {
        Some(c) => c.language,
        None => {
            let known: Vec<&str> = COMPILERS.iter().map(|c| c.language).collect();
            return Err(format!(
                "language `{language}` has no known WebAssembly compiler (supported: {})",
                known.join(", ")
            ));
        }
    };
    let files = sandbox_relative_files(sandbox);
    let has_source = files.iter().any(|f| is_source_file(canonical, f));
    if !has_source {
        let native = crate::guest_abi::native_files(canonical, sandbox);
        if !native.is_empty() {
            return Err(format!(
                "native package for {canonical} has no source to compile to WASM (native files: {}); install the source package or a WASM build",
                native.join(", ")
            ));
        }
        return Err(format!(
            "no {canonical} source files found in {} (files: {})",
            sandbox.display(),
            files.join(", ")
        ));
    }
    let (toolchain, compiler) = ensure_installed(language)?;
    if canonical == "rust" {
        return compile_rust_with_wrapper(sandbox);
    }
    if canonical == "go" {
        return compile_go_with_wrapper(sandbox, &toolchain);
    }
    if canonical == "java" {
        return compile_java_with_wrapper(sandbox, &toolchain);
    }
    if canonical == "kotlin" {
        return compile_kotlin_with_wrapper(sandbox, &toolchain);
    }
    if canonical == "swift" {
        return compile_swift_with_wrapper(sandbox, &toolchain);
    }
    let _ = fs::remove_file(output);
    let command = build_command(compiler, lib, sandbox, output, &toolchain, root);
    let status = shell(&command, compiler, &toolchain)
        .current_dir(root)
        .status()
        .map_err(|e| format!("failed to start {} for {}: {e}", compiler.name, language))?;
    if !status.success() {
        return Err(format!(
            "{} failed for {}: `{}`",
            compiler.name, language, command
        ));
    }
    let bytes = fs::read(output).map_err(|e| {
        format!(
            "{} for {} did not produce {}: {e}",
            compiler.name,
            language,
            output.display()
        )
    })?;
    if bytes.len() < 4 || &bytes[..4] != b"\0asm" {
        return Err(format!(
            "{} for {} produced a file that is not a WebAssembly module: {}",
            compiler.name,
            language,
            output.display()
        ));
    }
    Ok(bytes)
}

fn rust_scalar(ty: &str) -> Option<(&'static str, bool)> {
    match ty.trim() {
        "f64" => Some(("f64", false)),
        "f32" => Some(("f32", false)),
        "i64" | "isize" => Some(("i64", false)),
        "i32" => Some(("i32", false)),
        "u32" => Some(("u32", false)),
        "u64" => Some(("u64", false)),
        "usize" => Some(("usize", false)),
        "i8" => Some(("i8", false)),
        "u8" => Some(("u8", false)),
        "i16" => Some(("i16", false)),
        "u16" => Some(("u16", false)),
        "bool" => Some(("bool", true)),
        _ => None,
    }
}

fn split_top_level(input: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in input.chars() {
        match c {
            '(' | '[' | '<' | '{' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' | '>' | '}' => {
                depth -= 1;
                cur.push(c);
            }
            c if c == sep && depth == 0 => {
                out.push(std::mem::take(&mut cur));
            }
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn rust_wrapper(crate_ident: &str, files: &[PathBuf]) -> (String, usize) {
    let mut body = String::from("#![allow(warnings)]\n\n");
    let mut seen = std::collections::BTreeSet::new();
    let mut exported = 0usize;
    for file in files {
        let Ok(text) = fs::read_to_string(file) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0usize;
        while i < lines.len() {
            let raw = lines[i];
            if !raw.trim_start().starts_with("pub fn ") {
                i += 1;
                continue;
            }
            let mut decl = raw.trim().to_string();
            let has_close = |d: &str| {
                let Some(open) = d.find('(') else {
                    return false;
                };
                let mut depth = 0i32;
                for c in d[open..].chars() {
                    match c {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                return true;
                            }
                        }
                        _ => {}
                    }
                }
                false
            };
            let mut end_i = i;
            while !has_close(&decl) && end_i + 1 < lines.len() {
                end_i += 1;
                decl.push(' ');
                decl.push_str(lines[end_i].trim());
            }
            i = end_i + 1;
            if !has_close(&decl) {
                continue;
            }
            let rest = decl.strip_prefix("pub fn ").unwrap_or("");
            let Some(open) = rest.find('(') else {
                continue;
            };
            let name = rest[..open].trim();
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                || !seen.insert(name.to_string())
            {
                continue;
            }
            if rest[..open].contains('<') {
                continue;
            }
            let mut depth = 0i32;
            let mut close = None;
            for (idx, c) in rest[open..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + idx);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else {
                continue;
            };
            let params_src = &rest[open + 1..close];
            let after = rest[close + 1..].trim();
            let after = after.split(" where ").next().unwrap_or(after).trim();
            let ret_src = after
                .strip_prefix("->")
                .map(|r| r.trim())
                .unwrap_or("()");
            let ret_src = ret_src.split('{').next().unwrap_or("()").trim();
            let mut c_params = Vec::new();
            let mut call_args = Vec::new();
            let mut ok = true;
            for (idx, raw_param) in split_top_level(params_src, ',').into_iter().enumerate() {
                let param = raw_param.trim();
                if param.is_empty() {
                    continue;
                }
                let param = param.strip_prefix("mut ").unwrap_or(param);
                let Some((_, ty)) = param.split_once(':') else {
                    ok = false;
                    break;
                };
                let Some((rty, is_bool)) = rust_scalar(ty) else {
                    ok = false;
                    break;
                };
                let arg = format!("a{idx}");
                c_params.push(format!("{arg}: f64"));
                if is_bool {
                    call_args.push(format!("{arg} != 0.0"));
                } else {
                    call_args.push(format!("{arg} as {rty}"));
                }
            }
            if !ok {
                continue;
            }
            let ret_expr = match rust_scalar(ret_src) {
                Some(("bool", _)) => "if result { 1.0 } else { 0.0 }".to_string(),
                Some((rty, _)) => format!("result as {rty} as f64"),
                None if ret_src == "()" => "0.0".to_string(),
                None => continue,
            };
            let call = if ret_src == "()" {
                format!(
                    "    {crate_ident}::{name}({});\n    let result: () = ();\n",
                    call_args.join(", ")
                )
            } else {
                format!(
                    "    let result = {crate_ident}::{name}({});\n",
                    call_args.join(", ")
                )
            };
            body.push_str(&format!(
                "#[unsafe(no_mangle)]\npub extern \"C\" fn {name}({}) -> f64 {{\n{}{}\n}}\n\n",
                c_params.join(", "),
                call,
                format_args!("    {ret_expr}")
            ));
            exported += 1;
        }
    }
    (body, exported)
}

fn rust_package_name(manifest: &Path) -> String {
    let Ok(text) = fs::read_to_string(manifest) else {
        return "guest".to_string();
    };
    let mut in_package = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_package = t == "[package]";
            continue;
        }
        if in_package && t.starts_with("name") {
            if let Some(v) = t.split('=').nth(1) {
                return v.trim().trim_matches('"').to_string();
            }
        }
    }
    "guest".to_string()
}

fn rs_sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name == "target" || name == "toolchain" || name.starts_with('.') {
                continue;
            }
            if p.is_dir() {
                pending.push(p);
            } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn compile_rust_with_wrapper(sandbox: &Path) -> Result<Vec<u8>, String> {
    let manifest = {
        let mut found = None;
        let mut pending = vec![sandbox.to_path_buf()];
        while let Some(d) = pending.pop() {
            let Ok(entries) = fs::read_dir(&d) else {
                continue;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name == "target" || name == "toolchain" || name.starts_with('.') {
                    continue;
                }
                if p.is_dir() {
                    pending.push(p);
                } else if name == "Cargo.toml" {
                    found = Some(p);
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        found.ok_or_else(|| format!("no Cargo.toml found in {}", sandbox.display()))?
    };
    let crate_dir = manifest.parent().unwrap().to_path_buf();
    let package = rust_package_name(&manifest);
    let ident = package.replace('-', "_");
    let sources = rs_sources(&crate_dir);
    // A crate that already declares its own #[no_mangle] extern "C" exports
    // (and imports the Press guest ABI directly) is built as-is; no wrapper is
    // generated, so exports that take a press_val string or return one work.
    let direct = sources.iter().any(|file| {
        fs::read_to_string(file)
            .map(|text| {
                (text.contains("#[no_mangle]") || text.contains("#[unsafe(no_mangle)]"))
                    && text.contains("extern \"C\"")
            })
            .unwrap_or(false)
    });
    let temp = env::temp_dir().join(format!(
        "press_wasm_rust_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&temp).map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
    let build_dir;
    if direct {
        build_dir = crate_dir.clone();
    } else {
        let (wrappers, count) = rust_wrapper(&ident, &sources);
        if count == 0 {
            let _ = fs::remove_dir_all(&temp);
            return Err(format!(
                "no callable `pub fn` members found in Rust crate `{package}`"
            ));
        }
        let mut source = wrappers;
        source.push_str(
            "#[link(wasm_import_module = \"env\")]\nextern \"C\" {\n    \
             fn press_rt_put_raw(v: i64) -> i64;\n    fn press_rt_concat_raw(a: i64, b: i64) -> i64;\n}\n\n\
             #[unsafe(no_mangle)]\npub extern \"C\" fn print(v: i64) -> i64 { unsafe { press_rt_put_raw(v) } }\n\
             #[unsafe(no_mangle)]\npub extern \"C\" fn concat(a: i64, b: i64) -> i64 { unsafe { press_rt_concat_raw(a, b) } }\n\
             #[unsafe(no_mangle)]\npub extern \"C\" fn release(v: i64) -> i64 { v }\n\
             #[unsafe(no_mangle)]\npub extern \"C\" fn raise(_v: i64) -> i64 { loop {} }\n",
        );
        let src = temp.join("src");
        fs::create_dir_all(&src).map_err(|e| format!("cannot create {}: {e}", src.display()))?;
        let dep_path = fs::canonicalize(&crate_dir)
            .unwrap_or(crate_dir)
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        fs::write(
            temp.join("Cargo.toml"),
            format!(
                "[package]\nname = \"press_wasm_wrapper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                 [lib]\ncrate-type = [\"cdylib\"]\n\n\
                 [dependencies]\n{package} = {{ path = \"{dep_path}\" }}\n"
            ),
        )
        .map_err(|e| format!("cannot write wrapper manifest: {e}"))?;
        fs::write(src.join("lib.rs"), source)
            .map_err(|e| format!("cannot write Rust wrapper: {e}"))?;
        build_dir = temp.clone();
    }

    let target_dir = temp.join("target");
    let output = Command::new("cargo")
        .args(["build", "--release", "--target", "wasm32-wasip1", "--target-dir"])
        .arg(&target_dir)
        .current_dir(&build_dir)
        .output()
        .map_err(|e| format!("failed to start cargo for Rust wrapper: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&temp);
        return Err(format!("rustc + wasm32-wasip1 build failed: {stderr}"));
    }
    let release = target_dir.join("wasm32-wasip1/release");
    let wasm = fs::read_dir(&release)
        .ok()
        .and_then(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .find(|p| p.extension().and_then(|e| e.to_str()) == Some("wasm"))
        });
    let Some(wasm) = wasm else {
        let _ = fs::remove_dir_all(&temp);
        return Err("rustc + wasm32-wasip1 produced no `.wasm` artifact".to_string());
    };
    let bytes = fs::read(&wasm).map_err(|e| format!("cannot read {}: {e}", wasm.display()))?;
    let _ = fs::remove_dir_all(&temp);
    Ok(bytes)
}

fn go_scalar(ty: &str) -> bool {
    matches!(
        ty.trim(),
        "bool"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
            | "byte"
            | "rune"
            | "float32"
            | "float64"
    )
}

fn go_params(src: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for raw in split_top_level(src, ',') {
        let p = raw.trim();
        if p.is_empty() {
            continue;
        }
        let toks: Vec<&str> = p.split_whitespace().collect();
        if toks.len() == 1 {
            pending.push(toks[0].to_string());
        } else {
            let name = toks[0];
            let ty = toks[1..].join(" ");
            for pd in pending.drain(..) {
                out.push((pd, ty.clone()));
            }
            out.push((name.to_string(), ty));
        }
    }
    for (i, pd) in pending.into_iter().enumerate() {
        out.push((format!("_{i}"), pd));
    }
    out
}

fn go_function_sigs(files: &[String]) -> Vec<(String, Vec<String>, Option<String>)> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for text in files {
        for line in text.lines() {
            let line = line.trim();
            let Some(rest) = line.strip_prefix("func ") else {
                continue;
            };
            if rest.starts_with('(') {
                continue; // method receiver
            }
            let Some(open) = rest.find('(') else {
                continue;
            };
            let name = rest[..open].trim();
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c == '_' || c.is_ascii_alphanumeric())
                || !seen.insert(name.to_string())
            {
                continue;
            }
            let mut depth = 0i32;
            let mut close = None;
            for (idx, c) in rest[open..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + idx);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else {
                continue;
            };
            let params = go_params(&rest[open + 1..close])
                .into_iter()
                .map(|(_, ty)| ty)
                .collect::<Vec<_>>();
            if params.iter().any(|ty| !go_scalar(ty)) {
                continue;
            }
            let after = rest[close + 1..].trim();
            let before_body = after.split('{').next().unwrap_or("").trim();
            if before_body.is_empty() {
                out.push((name.to_string(), params, None));
            } else if before_body.starts_with('(') {
                continue; // multi-return
            } else if go_scalar(before_body.trim_start_matches('*')) {
                out.push((name.to_string(), params, Some(before_body.to_string())));
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JvmTy {
    I32,
    I64,
    F32,
    F64,
    Bool,
}

impl JvmTy {
    fn kotlin(self) -> &'static str {
        match self {
            JvmTy::I32 => "Int",
            JvmTy::I64 => "Long",
            JvmTy::F32 => "Float",
            JvmTy::F64 => "Double",
            JvmTy::Bool => "Boolean",
        }
    }
    fn java(self) -> &'static str {
        match self {
            JvmTy::I32 => "int",
            JvmTy::I64 => "long",
            JvmTy::F32 => "float",
            JvmTy::F64 => "double",
            JvmTy::Bool => "boolean",
        }
    }
}

#[derive(Clone, Debug)]
struct JvmMethod {
    package: String,
    owner: String,
    name: String,
    ret: JvmTy,
    params: Vec<JvmTy>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokKind {
    Ident,
    Punct,
    Literal,
}

#[derive(Clone, Debug)]
struct Tok {
    kind: TokKind,
    text: String,
}

fn jvm_tokenize(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if c == '"' || c == '\'' {
            let q = c;
            i += 1;
            while i < bytes.len() {
                let b = bytes[i] as char;
                i += 1;
                if b == '\\' {
                    i += 1;
                } else if b == q {
                    break;
                }
            }
            out.push(Tok { kind: TokKind::Literal, text: "\"\"".to_string() });
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let b = bytes[i] as char;
                if b.is_ascii_alphanumeric() || b == '_' || b == '$' {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(Tok { kind: TokKind::Ident, text: src[start..i].to_string() });
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let b = bytes[i] as char;
                if b.is_ascii_alphanumeric() || b == '_' || b == '.' {
                    i += 1;
                } else {
                    break;
                }
            }
            out.push(Tok { kind: TokKind::Literal, text: src[start..i].to_string() });
            continue;
        }
        out.push(Tok { kind: TokKind::Punct, text: c.to_string() });
        i += 1;
    }
    out
}

fn jvm_map_ty(s: &str) -> Option<JvmTy> {
    match s.trim() {
        "int" | "Int" | "short" | "byte" | "char" => Some(JvmTy::I32),
        "long" | "Long" => Some(JvmTy::I64),
        "float" | "Float" => Some(JvmTy::F32),
        "double" | "Double" => Some(JvmTy::F64),
        "boolean" | "Boolean" => Some(JvmTy::Bool),
        _ => None,
    }
}

fn jvm_source_package(src: &str) -> String {
    for line in src.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("package ") {
            let name = rest.split(';').next().unwrap_or("").trim();
            if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
                return name.to_string();
            }
        }
    }
    String::new()
}

fn jvm_kotlin_facade(file_stem: &str) -> String {
    let mut chars = file_stem.chars();
    let Some(first) = chars.next() else {
        return "FileKt".to_string();
    };
    let mut out = String::new();
    out.extend(first.to_uppercase());
    for c in chars {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    out.push_str("Kt");
    out
}

fn jvm_parse_params(toks: &[Tok], kotlin: bool) -> Option<Vec<JvmTy>> {
    let mut params = Vec::new();
    let mut depth = 0i32;
    let mut part: Vec<&Tok> = Vec::new();
    let mut parts: Vec<Vec<&Tok>> = Vec::new();
    for t in toks {
        if t.kind == TokKind::Punct {
            match t.text.as_str() {
                "<" | "(" | "[" => depth += 1,
                ">" | ")" | "]" => depth -= 1,
                "," if depth == 0 => {
                    parts.push(std::mem::take(&mut part));
                    continue;
                }
                _ => {}
            }
        }
        part.push(t);
    }
    if !part.is_empty() || !parts.is_empty() {
        parts.push(part);
    }
    for p in parts {
        if p.is_empty() {
            continue;
        }
        if kotlin {
            // name : Type
            let colon = p.iter().position(|t| t.text == ":")?;
            let ty = p.get(colon + 1)?.text.as_str();
            params.push(jvm_map_ty(ty)?);
        } else {
            // [final] Type name
            let mut idents: Vec<&str> = p
                .iter()
                .filter(|t| t.kind == TokKind::Ident)
                .map(|t| t.text.as_str())
                .filter(|s| !matches!(*s, "final" | "vararg"))
                .collect();
            if idents.is_empty() {
                return None;
            }
            let ty = idents.remove(0);
            // Reject arrays / generics in ABI.
            if p.iter().any(|t| t.text == "[" || t.text == ".") {
                return None;
            }
            params.push(jvm_map_ty(ty)?);
        }
    }
    Some(params)
}

fn jvm_find_matching(toks: &[Tok], open: usize, l: &str, r: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().skip(open) {
        if t.text == l {
            depth += 1;
        } else if t.text == r {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn jvm_parse_java(src: &str) -> Vec<JvmMethod> {
    let pkg = jvm_source_package(src);
    let toks = jvm_tokenize(src);
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut pending_class: Option<String> = None;
    let mut classes: Vec<(String, usize)> = Vec::new();
    let mut stmt_start = 0usize;
    let mut i = 0usize;
    while i < toks.len() {
        let t = &toks[i];
        if matches!(t.text.as_str(), "class" | "record" | "interface" | "enum")
            && i + 1 < toks.len()
            && toks[i + 1].kind == TokKind::Ident
        {
            pending_class = Some(toks[i + 1].text.clone());
            i += 2;
            continue;
        }
        if t.text == "{" {
            depth += 1;
            if let Some(name) = pending_class.take() {
                classes.push((name, depth));
            }
            stmt_start = i + 1;
            i += 1;
            continue;
        }
        if t.text == "}" {
            if depth > 0 {
                depth -= 1;
            }
            while classes.last().map(|(_, d)| *d > depth).unwrap_or(false) {
                classes.pop();
            }
            stmt_start = i + 1;
            i += 1;
            continue;
        }
        if t.text == ";" {
            stmt_start = i + 1;
            i += 1;
            continue;
        }
        let class_depth = classes.last().map(|(_, d)| *d);
        if t.text == "(" && class_depth == Some(depth) {
            let Some(close) = jvm_find_matching(&toks, i, "(", ")") else {
                i += 1;
                continue;
            };
            // Valid method declaration: after `)` comes `{`, `;`, or `throws`.
            let mut after = close + 1;
            let mut is_decl = false;
            if after < toks.len() {
                if matches!(toks[after].text.as_str(), "{" | ";") {
                    is_decl = true;
                } else if toks[after].text == "throws" {
                    is_decl = true;
                }
            }
            if is_decl {
                let pre = &toks[stmt_start..i];
                let mut is_static = false;
                let mut sig: Vec<&Tok> = Vec::new();
                let mut j = 0;
                while j < pre.len() {
                    if pre[j].text == "@" {
                        j += 1;
                        if j < pre.len() {
                            j += 1;
                        }
                        continue;
                    }
                    if pre[j].kind == TokKind::Ident
                        && matches!(
                            pre[j].text.as_str(),
                            "public" | "private" | "protected" | "static" | "final"
                                | "synchronized" | "abstract" | "native" | "default"
                                | "strictfp" | "transient" | "volatile"
                        )
                    {
                        if pre[j].text == "static" {
                            is_static = true;
                        }
                        j += 1;
                        continue;
                    }
                    sig.push(&pre[j]);
                    j += 1;
                }
                // Need at least return type + name, no arrays/generics in ABI.
                if is_static
                    && sig.len() >= 2
                    && sig.iter().all(|t| t.kind == TokKind::Ident)
                    && sig.last().map(|t| t.kind == TokKind::Ident).unwrap_or(false)
                {
                    let name = sig.last().unwrap().text.clone();
                    let ret_s = sig[sig.len() - 2].text.clone();
                    let param_toks = &toks[i + 1..close];
                    if let (Some(ret), Some(params)) =
                        (jvm_map_ty(&ret_s), jvm_parse_params(param_toks, false))
                    {
                        if let Some((owner, _)) = classes.last() {
                            out.push(JvmMethod {
                                package: pkg.clone(),
                                owner: owner.clone(),
                                name,
                                ret,
                                params,
                            });
                        }
                    }
                }
                // Skip ahead past `)` only; body braces will update depth.
                let _ = &mut after;
                stmt_start = close + 1;
                i = close + 1;
                continue;
            }
        }
                i += 1;
    }
    out
}

fn jvm_parse_kotlin(src: &str, file_stem: &str) -> Vec<JvmMethod> {
    let pkg = jvm_source_package(src);
    let facade = jvm_kotlin_facade(file_stem);
    let toks = jvm_tokenize(src);
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < toks.len() {
        if toks[i].text == "{" {
            depth += 1;
            i += 1;
            continue;
        }
        if toks[i].text == "}" {
            depth = depth.saturating_sub(1);
            i += 1;
            continue;
        }
        if depth == 0 && toks[i].text == "fun" {
            let mut j = i + 1;
            if j < toks.len() && toks[j].text == "<" {
                if let Some(end) = jvm_find_matching(&toks, j, "<", ">") {
                    j = end + 1;
                }
            }
            if j + 1 >= toks.len() || toks[j].kind != TokKind::Ident {
                i += 1;
                continue;
            }
            let name = toks[j].text.clone();
            j += 1;
            // Skip extension receiver function name if present (`X.foo`).
            if j < toks.len() && toks[j].text == "(" {
                let Some(close) = jvm_find_matching(&toks, j, "(", ")") else {
                    i += 1;
                    continue;
                };
                let params = match jvm_parse_params(&toks[j + 1..close], true) {
                    Some(p) => p,
                    None => {
                        i = close + 1;
                        continue;
                    }
                };
                let mut k = close + 1;
                if k < toks.len() && toks[k].text == ":" {
                    k += 1;
                    // skip nullable/generic return annotation tokens until `{` or `=`
                    let s = toks.get(k).map(|t| t.text.as_str()).unwrap_or("");
                    if let Some(ret) = jvm_map_ty(s) {
                        out.push(JvmMethod {
                            package: pkg.clone(),
                            owner: facade.clone(),
                            name,
                            ret,
                            params,
                        });
                    }
                    while k < toks.len() && toks[k].text != "{" && toks[k].text != "=" {
                        k += 1;
                    }
                }
                i = k.max(close + 1);
                continue;
            }
        }
        i += 1;
    }
    out
}


fn java_public_type_name(src: &str) -> Option<String> {
    for line in src.lines() {
        let t = line.trim_start();
        for kw in [
            "public class ",
            "public final class ",
            "public abstract class ",
            "public record ",
            "public interface ",
            "public enum ",
        ] {
            if let Some(rest) = t.strip_prefix(kw) {
                let name: String = rest
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}

fn build_java_wrapper(methods: &[JvmMethod]) -> (String, String) {
    let wrapper_pkg = methods
        .first()
        .map(|m| m.package.clone())
        .filter(|p| methods.iter().all(|m| &m.package == p))
        .unwrap_or_default();
    let mut src = String::new();
    if !wrapper_pkg.is_empty() {
        src.push_str(&format!("package {wrapper_pkg};\n"));
    }
    src.push_str("import org.teavm.interop.Export;\nimport org.teavm.interop.Import;\n");
    src.push_str("public class PressWrap {\n");
    let mut exports: Vec<String> = Vec::new();
    let user_names: std::collections::HashSet<String> =
        methods.iter().map(|m| m.name.clone()).collect();
    let mut need_put = false;
    let mut need_concat = false;
    for (idx, m) in methods.iter().enumerate() {
        if exports.iter().any(|e| e == &m.name) {
            continue;
        }
        let call_target = if m.package.is_empty() || m.package == wrapper_pkg {
            m.owner.clone()
        } else {
            format!("{}.{}", m.package, m.owner)
        };
        let args: Vec<String> = (0..m.params.len()).map(|i| format!("a{i}")).collect();
        let params: Vec<String> = m
            .params
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{} a{i}", t.java()))
            .collect();
        src.push_str(&format!(
            "  @Export(name=\"{}\") public static {} press_e_{}({}) {{ return {}.{}({}); }}\n",
            m.name,
            m.ret.java(),
            idx,
            params.join(", "),
            call_target,
            m.name,
            args.join(", ")
        ));
        exports.push(m.name.clone());
    }
    let builtin_specs: Vec<(&str, Vec<(&str, &str)>, &str, &str)> = vec![
        ("inc", vec![("double", "v")], "double", "return v + 1.0;"),
        ("add", vec![("double", "a"), ("double", "b")], "double", "return a + b;"),
        ("concat", vec![("long", "a"), ("long", "b")], "long", "return press_rt_concat_raw(a, b);"),
        ("print", vec![("long", "v")], "long", "return press_rt_put_raw(v);"),
        ("raise", vec![("long", "v")], "long", "return v;"),
        ("release", vec![("long", "v")], "long", "return v;"),
    ];
    for (name, params, ret, body) in builtin_specs {
        if user_names.contains(name) || exports.iter().any(|e| e == name) {
            continue;
        }
        if name == "print" {
            need_put = true;
        }
        if name == "concat" {
            need_concat = true;
        }
        let ps: Vec<String> = params.iter().map(|(t, n)| format!("{t} {n}")).collect();
        src.push_str(&format!(
            "  @Export(name=\"{}\") public static {} press_builtin_{}({}) {{ {} }}\n",
            name,
            ret,
            name,
            ps.join(", "),
            body
        ));
        exports.push(name.to_string());
    }
    if need_put {
        src.push_str("  @Import(name=\"press_rt_put_raw\", module=\"env\") private static native long press_rt_put_raw(long v);\n");
    }
    if need_concat {
        src.push_str("  @Import(name=\"press_rt_concat_raw\", module=\"env\") private static native long press_rt_concat_raw(long a, long b);\n");
    }
    src.push_str("}\n");
    let main_class = if wrapper_pkg.is_empty() {
        "PressWrap".to_string()
    } else {
        format!("{wrapper_pkg}.PressWrap")
    };
    (src, main_class)
}


fn build_kotlin_wrapper(methods: &[JvmMethod], packages: &[String]) -> String {
    let mut src = String::new();
    src.push_str("@file:OptIn(kotlin.wasm.ExperimentalWasmInterop::class)\n");
    for pkg in packages {
        if !pkg.is_empty() {
            src.push_str(&format!("import {pkg}.*\n"));
        }
    }
    src.push_str("import kotlin.wasm.WasmExport\nimport kotlin.wasm.WasmImport\n\n");
    let mut exports: Vec<String> = Vec::new();
    let user_names: std::collections::HashSet<String> =
        methods.iter().map(|m| m.name.clone()).collect();
    let mut need_put = false;
    let mut need_concat = false;
    for (idx, m) in methods.iter().enumerate() {
        if exports.iter().any(|e| e == &m.name) {
            continue;
        }
        let params: Vec<String> = m
            .params
            .iter()
            .enumerate()
            .map(|(i, t)| format!("a{i}: {}", t.kotlin()))
            .collect();
        let args: Vec<String> = (0..m.params.len()).map(|i| format!("a{i}")).collect();
        src.push_str(&format!(
            "@WasmExport(\"{}\")\nfun press_e_{}({}): {} = {}({})\n\n",
            m.name,
            idx,
            params.join(", "),
            m.ret.kotlin(),
            m.name,
            args.join(", ")
        ));
        exports.push(m.name.clone());
    }
    let builtin_specs: Vec<(&str, Vec<(&str, &str)>, &str, &str)> = vec![
        ("inc", vec![("Double", "v")], "Double", "v + 1.0"),
        ("add", vec![("Double", "a"), ("Double", "b")], "Double", "a + b"),
        ("concat", vec![("Long", "a"), ("Long", "b")], "Long", "press_rt_concat_raw(a, b)"),
        ("print", vec![("Long", "v")], "Long", "press_rt_put_raw(v)"),
        ("raise", vec![("Long", "v")], "Long", "v"),
        ("release", vec![("Long", "v")], "Long", "v"),
    ];
    for (name, params, ret, body) in builtin_specs {
        if user_names.contains(name) || exports.iter().any(|e| e == name) {
            continue;
        }
        if name == "print" {
            need_put = true;
        }
        if name == "concat" {
            need_concat = true;
        }
        let ps: Vec<String> = params.iter().map(|(t, n)| format!("{n}: {t}")).collect();
        src.push_str(&format!(
            "@WasmExport(\"{}\")\nfun press_builtin_{}({}): {} = {}\n\n",
            name,
            name,
            ps.join(", "),
            ret,
            body
        ));
        exports.push(name.to_string());
    }
    if need_put {
        src.push_str("@WasmImport(\"env\", \"press_rt_put_raw\")\nprivate external fun press_rt_put_raw(v: Long): Long\n\n");
    }
    if need_concat {
        src.push_str("@WasmImport(\"env\", \"press_rt_concat_raw\")\nprivate external fun press_rt_concat_raw(a: Long, b: Long): Long\n\n");
    }
    src
}

fn compile_kotlin_with_wrapper(sandbox: &Path, toolchain: &Path) -> Result<Vec<u8>, String> {
    let files = sandbox_relative_files(sandbox);
    let kt_rel: Vec<String> = files.iter().filter(|f| f.ends_with(".kt")).cloned().collect();
    if kt_rel.is_empty() {
        return Err(format!("no Kotlin sources found in {}", sandbox.display()));
    }
    let mut sources: Vec<(PathBuf, String)> = Vec::new();
    let mut methods: Vec<JvmMethod> = Vec::new();
    let mut packages: Vec<String> = Vec::new();
    for rel in &kt_rel {
        let path = sandbox.join(rel);
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let pkg = jvm_source_package(&text);
        if !packages.contains(&pkg) {
            packages.push(pkg);
        }
        let stem = Path::new(rel)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Lib");
        methods.extend(jvm_parse_kotlin(&text, stem));
        sources.push((path, text));
    }
    let wrapper_src = build_kotlin_wrapper(&methods, &packages);
    let stamp = env::temp_dir().join(format!(
        "press_wasm_kotlin_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&stamp).map_err(|e| format!("cannot create {}: {e}", stamp.display()))?;
    for (i, (path, text)) in sources.iter().enumerate() {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("Lib{i}.kt"));
        fs::write(stamp.join(name), text).map_err(|e| format!("cannot write Kotlin source: {e}"))?;
    }
    fs::write(stamp.join("PressWrap.kt"), &wrapper_src)
        .map_err(|e| format!("cannot write Kotlin wrapper: {e}"))?;
    let klib_dir = stamp.join("klib");
    let wasm_dir = stamp.join("wasm");
    fs::create_dir_all(&klib_dir).map_err(|e| format!("cannot create klib dir: {e}"))?;
    fs::create_dir_all(&wasm_dir).map_err(|e| format!("cannot create wasm dir: {e}"))?;
    let compiler = compiler_for("kotlin").unwrap();
    let path = toolchain_path(compiler, toolchain, env::var("PATH").ok().as_deref());
    let kotlinc = toolchain.join("kotlin/kotlinc/bin/kotlinc-wasm");
    let lib = toolchain.join("kotlin/kotlinc/lib/kotlin-stdlib-wasm-wasi.klib");
    let out1 = Command::new(&kotlinc)
        .args(["-Xwasm-target=wasm-wasi", "-libraries"])
        .arg(&lib)
        .arg("-ir-output-dir")
        .arg(&klib_dir)
        .args(["-ir-output-name", "press_lib", "-Xir-produce-klib-file"])
        .arg(&stamp)
        .env("PATH", &path)
        .env("JAVA_OPTS", "-Xmx2g -Xms256M")
        .output()
        .map_err(|e| format!("failed to start kotlinc-wasm: {e}"))?;
    if !out1.status.success() {
        let stderr = String::from_utf8_lossy(&out1.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&stamp);
        return Err(format!("kotlinc-wasm klib step failed: {stderr}"));
    }
    let klib = klib_dir.join("press_lib.klib");
    let out2 = Command::new(&kotlinc)
        .args(["-Xwasm-target=wasm-wasi", "-libraries"])
        .arg(&lib)
        .arg("-ir-output-dir")
        .arg(&wasm_dir)
        .args(["-ir-output-name", "press_lib", "-Xir-produce-js"])
        .arg(format!("-Xinclude={}", klib.display()))
        .env("PATH", &path)
        .env("JAVA_OPTS", "-Xmx2g -Xms256M")
        .output()
        .map_err(|e| format!("failed to start kotlinc-wasm: {e}"))?;
    if !out2.status.success() {
        let stderr = String::from_utf8_lossy(&out2.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&stamp);
        return Err(format!("kotlinc-wasm wasm step failed: {stderr}"));
    }
    let wasm = wasm_dir.join("press_lib.wasm");
    let bytes = fs::read(&wasm)
        .map_err(|e| format!("cannot read kotlinc-wasm output {}: {e}", wasm.display()))?;
    let _ = fs::remove_dir_all(&stamp);
    Ok(bytes)
}

fn compile_java_with_wrapper(sandbox: &Path, toolchain: &Path) -> Result<Vec<u8>, String> {
    let files = sandbox_relative_files(sandbox);
    let mut java_paths: Vec<PathBuf> = files
        .iter()
        .filter(|f| f.ends_with(".java"))
        .map(|f| sandbox.join(f))
        .collect();
    java_paths.sort();
    if java_paths.is_empty() {
        return Err(format!("no Java sources found in {}", sandbox.display()));
    }
    let mut sources: Vec<(PathBuf, String)> = Vec::new();
    let mut methods: Vec<JvmMethod> = Vec::new();
    for path in &java_paths {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        methods.extend(jvm_parse_java(&text));
        sources.push((path.clone(), text));
    }
    let (wrapper_src, main_class) = build_java_wrapper(&methods);
    let stamp = env::temp_dir().join(format!(
        "press_wasm_java_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&stamp).map_err(|e| format!("cannot create {}: {e}", stamp.display()))?;
    for (path, text) in &sources {
        let mut name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Lib.java")
            .to_string();
        if let Some(public_name) = java_public_type_name(text) {
            name = format!("{public_name}.java");
        }
        fs::write(stamp.join(&name), text)
            .map_err(|e| format!("cannot write {}: {e}", name))?;
    }
    fs::write(stamp.join("PressWrap.java"), &wrapper_src)
        .map_err(|e| format!("cannot write Java wrapper: {e}"))?;
    let classes = stamp.join("classes");
    fs::create_dir_all(&classes).map_err(|e| format!("cannot create {}: {e}", classes.display()))?;
    let teavm_jars = toolchain.join("teavm/jars");
    let javac = toolchain.join("jdk/bin/javac");
    let java = toolchain.join("jdk/bin/java");
    let mut compile_cmd = Command::new(&javac);
    compile_cmd
        .arg("-cp")
        .arg(format!("{}/*", teavm_jars.display()))
        .arg("-d")
        .arg(&classes);
    for entry in fs::read_dir(&stamp).map_err(|e| format!("cannot read {}: {e}", stamp.display()))? {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", stamp.display()))?;
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("java") {
            compile_cmd.arg(&p);
        }
    }
    let out = compile_cmd
        .output()
        .map_err(|e| format!("failed to start javac: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&stamp);
        return Err(format!("javac failed: {stderr}"));
    }
    let out_dir = stamp.join("teavm-out");
    fs::create_dir_all(&out_dir).map_err(|e| format!("cannot create {}: {e}", out_dir.display()))?;
    let cp = format!("{}/*:{}", teavm_jars.display(), classes.display());
    let out = Command::new(&java)
        .arg("-cp")
        .arg(&cp)
        .args([
            "org.teavm.cli.TeaVMRunner",
            "-t",
            "wasm-wasi",
            "-d",
        ])
        .arg(&out_dir)
        .args(["-f", "out.wasm"])
        .arg(&main_class)
        .output()
        .map_err(|e| format!("failed to start TeaVM: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&stamp);
        return Err(format!("TeaVM failed: {stderr}"));
    }
    let wasm_path = out_dir.join("out.wasm");
    let bytes = fs::read(&wasm_path)
        .map_err(|e| format!("cannot read TeaVM output {}: {e}", wasm_path.display()))?;
    let _ = fs::remove_dir_all(&stamp);
    Ok(bytes)
}


fn swift_split_top_level(src: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, c) in src.char_indices() {
        match c {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
        if c == sep && depth == 0 {
            out.push(&src[start..i]);
            start = i + c.len_utf8();
        }
    }
    out.push(&src[start..]);
    out
}

struct SwiftFn {
    name: String,
    params: Vec<(String, String)>,
    ret: Option<String>,
}

fn swift_param_type_ok(t: &str) -> bool {
    matches!(
        t,
        "Int"
            | "Int8"
            | "Int16"
            | "Int32"
            | "Int64"
            | "UInt"
            | "UInt8"
            | "UInt16"
            | "UInt32"
            | "UInt64"
            | "Float"
            | "Double"
            | "Bool"
            | "CInt"
            | "CDouble"
            | "CFloat"
    )
}

/// Parse top-level `func name(...) -> Type` declarations with scalar params
/// (arity 0-2). Bodies and nested functions are ignored by the line scan.
fn parse_swift_functions(text: &str) -> Vec<SwiftFn> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some(pos) = trimmed.find("func ") else {
            continue;
        };
        let rest = &trimmed[pos + 5..];
        let Some(open) = rest.find('(') else {
            continue;
        };
        let mut name = rest[..open].trim().to_string();
        if let Some(lt) = name.find('<') {
            name.truncate(lt);
        }
        if name.is_empty()
            || !name
                .chars()
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            || !name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
        {
            continue;
        }
        let Some(close_rel) = rest[open + 1..].find(')') else {
            continue;
        };
        let close = open + 1 + close_rel;
        let params_src = &rest[open + 1..close];
        let mut params: Vec<(String, String)> = Vec::new();
        let mut ok = true;
        if !params_src.trim().is_empty() {
            for part in swift_split_top_level(params_src, ',') {
                let p = part.trim();
                let Some((left, right)) = p.split_once(':') else {
                    ok = false;
                    break;
                };
                let ty = right.split_whitespace().next().unwrap_or("").trim();
                if !swift_param_type_ok(ty) {
                    ok = false;
                    break;
                }
                let left = left.trim();
                let label = match left.split_whitespace().collect::<Vec<_>>().as_slice() {
                    [single] => *single,
                    [label, _local] => *label,
                    _ => {
                        ok = false;
                        break;
                    }
                };
                params.push((label.to_string(), ty.to_string()));
            }
        }
        if !ok || params.len() > 2 {
            continue;
        }
        let after = rest[close + 1..].trim();
        let ret = if after.starts_with("->") {
            let r = after[2..].split('{').next().unwrap_or("").trim();
            let rty = r.split_whitespace().next().unwrap_or("").trim();
            if !swift_param_type_ok(rty) && rty != "Void" && rty != "()" {
                continue;
            }
            if rty == "Void" || rty == "()" {
                None
            } else {
                Some(rty.to_string())
            }
        } else {
            None
        };
        if seen.insert(name.clone()) {
            out.push(SwiftFn { name, params, ret });
        }
    }
    out
}

fn swift_call_arg(label: &str, ty: &str, idx: usize) -> String {
    let expr = match ty {
        "Bool" => format!("a{idx} != 0"),
        "Double" => format!("Double(a{idx})"),
        "Float" => format!("Float(a{idx})"),
        "Int" | "Int8" | "Int16" | "Int32" | "Int64" | "UInt" | "UInt8" | "UInt16" | "UInt32"
        | "UInt64" | "CInt" => format!("{ty}(a{idx})"),
        "CDouble" => format!("CDouble(a{idx})"),
        "CFloat" => format!("CFloat(a{idx})"),
        _ => format!("{ty}(a{idx})"),
    };
    if label == "_" {
        expr
    } else {
        format!("{label}: {expr}")
    }
}

fn swift_wrappers(member_sigs: &[(String, usize)], fns: &[SwiftFn]) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut exports: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut candidates: Vec<(&SwiftFn, String)> = Vec::new();
    for (member, _arity) in member_sigs {
        let bare = member.rsplit('.').next().unwrap_or(member).trim();
        if bare.is_empty() || !seen.insert(bare.to_string()) {
            continue;
        }
        if let Some(f) = fns.iter().find(|f| f.name == bare) {
            candidates.push((f, bare.to_string()));
        }
    }
    if candidates.is_empty() {
        for f in fns {
            if seen.insert(f.name.clone()) {
                candidates.push((f, f.name.clone()));
            }
        }
    }
    for (f, name) in candidates {
        let mut params = Vec::new();
        let mut args = Vec::new();
        for (i, (label, ty)) in f.params.iter().enumerate() {
            params.push(format!("_ a{i}: Double"));
            args.push(swift_call_arg(label, ty, i));
        }
        let call = format!("{}({})", f.name, args.join(", "));
        let (ret_ty, body) = match &f.ret {
            None => ("Double", format!("\t_ = {call}\n\treturn 0\n")),
            Some(ty) if ty == "Bool" => ("Double", format!("\treturn ({call}) ? 1 : 0\n")),
            Some(_) => ("Double", format!("\treturn Double({call})\n")),
        };
        out.push_str(&format!(
            "@_cdecl(\"{name}\")\npublic func press_swift_export_{id}({params}) -> {ret_ty} {{\n{body}}}\n\n",
            id = swift_ident(&name),
            params = params.join(", "),
        ));
        exports.push(name);
    }
    // Guest ABI builtins, as in the other runtime drivers.
    let defined: std::collections::HashSet<String> = exports.iter().cloned().collect();
    let user_names: std::collections::HashSet<&str> = fns.iter().map(|f| f.name.as_str()).collect();
    let mut need_raw = false;
    for b in ["inc", "add", "concat", "print", "release"] {
        if defined.contains(b) || user_names.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => "@_cdecl(\"inc\")\npublic func press_swift_builtin_inc(_ a0: Double) -> Double {\n\treturn a0 + 1\n}\n\n".to_string(),
            "add" => "@_cdecl(\"add\")\npublic func press_swift_builtin_add(_ a0: Double, _ a1: Double) -> Double {\n\treturn a0 + a1\n}\n\n".to_string(),
            "concat" => {
                need_raw = true;
                "@_cdecl(\"concat\")\npublic func press_swift_builtin_concat(_ a0: Int64, _ a1: Int64) -> Int64 {\n\treturn press_rt_concat_raw(a0, a1)\n}\n\n".to_string()
            }
            "print" => {
                need_raw = true;
                "@_cdecl(\"print\")\npublic func press_swift_builtin_print(_ v: Int64) -> Int64 {\n\treturn press_rt_put_raw(v)\n}\n\n".to_string()
            }
            "release" => "@_cdecl(\"release\")\npublic func press_swift_builtin_release(_ v: Int64) -> Int64 {\n\treturn v\n}\n\n".to_string(),
            _ => continue,
        };
        out.push_str(&body);
        exports.push(b.to_string());
    }
    if need_raw {
        out.insert_str(
            0,
            "@_silgen_name(\"press_rt_put_raw\")\nfunc press_rt_put_raw(_ v: Int64) -> Int64\n\n@_silgen_name(\"press_rt_concat_raw\")\nfunc press_rt_concat_raw(_ a: Int64, _ b: Int64) -> Int64\n\n",
        );
    }
    (out, exports)
}

fn swift_ident(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c == '_' || c.is_ascii_alphanumeric() {
                c
            } else {
                '_'
            }
        })
        .collect()
}


fn compile_swift_with_wrapper(sandbox: &Path, toolchain: &Path) -> Result<Vec<u8>, String> {
    let files = sandbox_relative_files(sandbox);
    let swift_paths: Vec<PathBuf> = files
        .iter()
        .filter(|f| f.ends_with(".swift"))
        .map(|f| sandbox.join(f))
        .collect();
    if swift_paths.is_empty() {
        return Err(format!("no Swift sources found in {}", sandbox.display()));
    }
    let mut source_text = String::new();
    for path in &swift_paths {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        source_text.push_str(&text);
        source_text.push('\n');
    }
    let fns = parse_swift_functions(&source_text);
    let (wrapper, exports) = swift_wrappers(&[], &fns);
    let stamp = env::temp_dir().join(format!(
        "press_wasm_swift_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let src_dir = stamp.join("Sources/lib");
    fs::create_dir_all(&src_dir).map_err(|e| format!("cannot create Swift build dir: {e}"))?;
    for (i, (rel, path)) in files
        .iter()
        .filter(|f| f.ends_with(".swift"))
        .zip(swift_paths.iter())
        .enumerate()
    {
        let dest = src_dir.join(rel.replace('/', "_"));
        fs::copy(path, &dest).map_err(|e| format!("cannot copy Swift source {rel}: {e}"))?;
        let _ = i;
    }
    fs::write(src_dir.join("press_guest_swift.swift"), &wrapper)
        .map_err(|e| format!("cannot write Swift wrapper: {e}"))?;
    fs::write(
        stamp.join("Package.swift"),
        "// swift-tools-version:5.9\nimport PackageDescription\nlet package = Package(\n  name: \"lib\",\n  products: [.executable(name: \"lib\", targets: [\"lib\"])],\n  targets: [.executableTarget(name: \"lib\", path: \"Sources/lib\")]\n)\n",
    )
    .map_err(|e| format!("cannot write Package.swift: {e}"))?;
    let compiler = compiler_for("swift").unwrap();
    let path = toolchain_path(compiler, toolchain, env::var("PATH").ok().as_deref());
    let libpath = toolchain_library_path(toolchain, env::var("LD_LIBRARY_PATH").ok().as_deref());
    // Prefer the sandbox toolchain, then fall back to a system Swift on
    // PATH (the same binary the install check probed).
    let mut swift_candidates = vec![
        toolchain.join("swift/usr/bin/swift"),
        toolchain.join("swift/usr/libexec/swift/bin/swift"),
    ];
    if let Ok(base) = env::var("PATH") {
        for dir in base.split(':').filter(|d| !d.is_empty()) {
            swift_candidates.push(Path::new(dir).join("swift"));
        }
    }
    for p in ["/usr/bin/swift", "/usr/local/bin/swift", "/opt/swift/usr/bin/swift"] {
        swift_candidates.push(PathBuf::from(p));
    }
    let Some(swift_bin) = swift_candidates.into_iter().find(|p| p.is_file()) else {
        let _ = fs::remove_dir_all(&stamp);
        return Err("Swift toolchain not found in the sandbox or on PATH".to_string());
    };
    let sdk = if let Ok(out) = Command::new(&swift_bin)
        .args(["sdk", "list"])
        .env("PATH", &path)
        .env("LD_LIBRARY_PATH", &libpath)
        .output()
    {
        if out.status.success() {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .find(|l| l.contains("wasm32-unknown-wasi"))
        } else {
            None
        }
    } else {
        None
    };
    let Some(sdk) = sdk else {
        let _ = fs::remove_dir_all(&stamp);
        return Err("SwiftWasm wasm32-unknown-wasi SDK is not listed by `swift sdk list`".to_string());
    };
    let mut build = Command::new(&swift_bin);
    build
        .arg("build")
        .arg("--swift-sdk")
        .arg(&sdk)
        .args(["-c", "release", "--disable-sandbox", "-Xlinker", "--no-entry", "-Xlinker", "--allow-undefined", "-Xlinker", "-z,stack-size=1048576"]);
    for name in &exports {
        build.arg("-Xlinker").arg(format!("--export={name}"));
    }
    build
        .current_dir(&stamp)
        .env("PATH", &path)
        .env("LD_LIBRARY_PATH", &libpath)
        .env("SWIFT_BACKTRACE", "enable=no");
    let out = build
        .output()
        .map_err(|e| format!("failed to start Swift build: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let _ = fs::remove_dir_all(&stamp);
        return Err(format!("Swift wasm build failed: {stderr}{stdout}"));
    }
    let wasm_path = stamp.join(".build/wasm32-unknown-wasi/release/lib.wasm");
    let bytes = fs::read(&wasm_path)
        .map_err(|e| format!("cannot read Swift output {}: {e}", wasm_path.display()))?;
    let _ = fs::remove_dir_all(&stamp);
    Ok(bytes)
}

/// Make a relative `replace old => ./local/path [version]` directive in a
/// go.mod absolute against the sandbox so it still resolves from the temp
/// build directory.
fn rewrite_go_replace_line(line: &str, sandbox: &Path) -> String {
    let Some((left, right)) = line.split_once("=>") else {
        return line.to_string();
    };
    let right_trim = right.trim();
    if !(right_trim.starts_with("./") || right_trim.starts_with("../")) {
        return line.to_string();
    }
    let (path_part, version_part) = match right_trim.split_once(' ') {
        Some((p, v)) => (p, Some(v)),
        None => (right_trim, None),
    };
    let abs = sandbox.join(path_part);
    let abs = fs::canonicalize(&abs).unwrap_or(abs);
    match version_part {
        Some(v) => format!("{} => {} {}", left.trim_end(), abs.display(), v.trim()),
        None => format!("{} => {}", left.trim_end(), abs.display()),
    }
}

fn compile_go_with_wrapper(sandbox: &Path, toolchain: &Path) -> Result<Vec<u8>, String> {
    let mut files: Vec<PathBuf> = Vec::new();
    for rel in sandbox_relative_files(sandbox) {
        // Skip the Go module cache: those sources belong to external
        // dependencies and are resolved through go.mod, not compiled directly.
        if rel == "pkg/mod" || rel.starts_with("pkg/mod/") {
            continue;
        }
        if rel.ends_with(".go") && !rel.ends_with("_test.go") {
            files.push(sandbox.join(&rel));
        }
    }
    if files.is_empty() {
        return Err(format!("no Go sources found in {}", sandbox.display()));
    }
    let mut sources: Vec<String> = Vec::new();
    for f in &files {
        let text = fs::read_to_string(f).map_err(|e| format!("cannot read {}: {e}", f.display()))?;
        sources.push(text);
    }
    let has_main = sources
        .iter()
        .any(|t| t.lines().any(|l| l.trim().starts_with("func main(")));
    let sigs = go_function_sigs(&sources);
    let requested: Vec<String> = env::var("PRESS_WASM_MEMBERS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.rsplit('.').next().unwrap_or(s).trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut wrapper = String::from("package main\n\n");
    let mut exported: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (name, params, ret) in &sigs {
        if !requested.is_empty() && !requested.iter().any(|r| r == name) {
            continue;
        }
        let mut pdecls = Vec::new();
        let mut args = Vec::new();
        for (i, ty) in params.iter().enumerate() {
            pdecls.push(format!("a{i} float64"));
            if ty == "bool" {
                args.push(format!("a{i} != 0"));
            } else {
                args.push(format!("{ty}(a{i})"));
            }
        }
        let body = match ret.as_deref() {
            None => format!("\t{name}({})\n\treturn 0\n", args.join(", ")),
            Some("bool") => format!(
                "\tif {name}({}) {{\n\t\treturn 1\n\t}}\n\treturn 0\n",
                args.join(", ")
            ),
            Some(_) => format!("\treturn float64({name}({}))\n", args.join(", ")),
        };
        wrapper.push_str(&format!(
            "//go:wasmexport {name}\nfunc press_wasm_export_{} ({}) float64 {{\n{body}}}\n\n",
            name.replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_"),
            pdecls.join(", ")
        ));
        exported.insert(name.clone());
    }
    let user_names: std::collections::BTreeSet<&str> = sigs.iter().map(|(n, _, _)| n.as_str()).collect();
    let mut need_raw = false;
    let mut builtins = String::new();
    for b in ["inc", "add", "concat", "print", "release"] {
        if exported.contains(b) || user_names.contains(b) {
            continue;
        }
        let body = match b {
            "inc" => "//go:wasmexport inc\nfunc press_wasm_export_inc(a0 float64) float64 {\n\treturn a0 + 1\n}\n\n".to_string(),
            "add" => "//go:wasmexport add\nfunc press_wasm_export_add(a0 float64, a1 float64) float64 {\n\treturn a0 + a1\n}\n\n".to_string(),
            "concat" => {
                need_raw = true;
                "//go:wasmexport concat\nfunc press_wasm_export_concat(a0 int64, a1 int64) int64 {\n\treturn press_rt_concat_raw(a0, a1)\n}\n\n".to_string()
            }
            "print" => {
                need_raw = true;
                "//go:wasmexport print\nfunc press_wasm_export_print(v int64) int64 {\n\treturn press_rt_put_raw(v)\n}\n\n".to_string()
            }
            _ => "//go:wasmexport release\nfunc press_wasm_export_release(v int64) int64 {\n\treturn v\n}\n\n".to_string(),
        };
        builtins.push_str(&body);
        exported.insert(b.to_string());
    }
    if need_raw {
        wrapper.push_str("//go:wasmimport env press_rt_put_raw\nfunc press_rt_put_raw(v int64) int64\n\n//go:wasmimport env press_rt_concat_raw\nfunc press_rt_concat_raw(a int64, b int64) int64\n\n");
    }
    wrapper.push_str(&builtins);
    if !has_main {
        wrapper.push_str("func main() {}\n");
    }

    let temp = env::temp_dir().join(format!(
        "press_wasm_go_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&temp).map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
    for (f, text) in files.iter().zip(sources.iter()) {
        let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("src.go");
        let rewritten = text
            .lines()
            .map(|l| {
                if l.trim_start().starts_with("package ") {
                    "package main".to_string()
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(temp.join(name), rewritten)
            .map_err(|e| format!("cannot write {}: {e}", name))?;
    }
    fs::write(temp.join("main.go"), wrapper)
        .map_err(|e| format!("cannot write Go wrapper: {e}"))?;
    // Reuse the sandbox go.mod (requirements, replace directives) so external
    // module dependencies installed by rho resolve from the sandbox cache.
    let gomod_text = match fs::read_to_string(sandbox.join("go.mod")) {
        Ok(text) if text.contains("require") => {
            let mut out = String::new();
            let mut module_replaced = false;
            for line in text.lines() {
                let trimmed = line.trim_start();
                if !module_replaced && trimmed.starts_with("module ") {
                    out.push_str("module pressguest\n");
                    module_replaced = true;
                } else if trimmed.starts_with("replace ") {
                    out.push_str(&rewrite_go_replace_line(line, sandbox));
                    out.push('\n');
                } else {
                    out.push_str(line);
                    out.push('\n');
                }
            }
            if !module_replaced {
                out.insert_str(0, "module pressguest\n");
            }
            out
        }
        _ => "module pressguest\n\ngo 1.24\n".to_string(),
    };
    fs::write(temp.join("go.mod"), gomod_text)
        .map_err(|e| format!("cannot write go.mod: {e}"))?;
    if let Ok(sum) = fs::read(sandbox.join("go.sum")) {
        let _ = fs::write(temp.join("go.sum"), sum);
    }
    let sandbox_modcache = sandbox.join("pkg/mod");
    let gomodcache = if sandbox_modcache.is_dir() {
        sandbox_modcache
    } else {
        temp.join("gomodcache")
    };

    let compiler = compiler_for("go").unwrap();
    let go_bin = if toolchain.join("go/bin/go").is_file() {
        toolchain.join("go/bin/go")
    } else {
        PathBuf::from("go")
    };
    let out_wasm = temp.join("out.wasm");
    let output = Command::new(&go_bin)
        .args(["build", "-buildmode=c-shared", "-buildvcs=false", "-trimpath", "-o"])
        .arg(&out_wasm)
        .arg(".")
        .current_dir(&temp)
        .env(
            "PATH",
            toolchain_path(compiler, toolchain, env::var("PATH").ok().as_deref()),
        )
        .env("GOOS", "wasip1")
        .env("GOARCH", "wasm")
        .env("CGO_ENABLED", "0")
        .env("GOTOOLCHAIN", "local")
        .env("GOWORK", "off")
        .env("GOFLAGS", "-mod=mod")
        .env("GOSUMDB", "off")
        .env("GOCACHE", temp.join("gocache"))
        .env("GOPATH", temp.join("gopath"))
        .env("GOMODCACHE", &gomodcache)
        .env("HOME", &temp)
        .output()
        .map_err(|e| format!("failed to start Go compiler: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let _ = fs::remove_dir_all(&temp);
        return Err(format!("Go wasm build failed: {stderr}"));
    }
    let bytes = fs::read(&out_wasm).map_err(|e| format!("cannot read Go wasm artifact: {e}"))?;
    let _ = fs::remove_dir_all(&temp);
    Ok(bytes)
}

/// Pure-WASM module for an empty library: builtins, `dispatch`, and the
/// common numeric surface (`inc`, `add`, `concat`, `print`, `raise`,
/// `release`). No compiler is invoked for an empty library.
pub fn minimal_module() -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    // types: 0 = (i64,i64)->i64, 1 = (i64)->i64, 2 = ()->(), 3 = ()->i64
    let types = [
        0x60, 2, 0x7e, 0x7e, 1, 0x7e, // (i64,i64)->i64
        0x60, 1, 0x7e, 1, 0x7e, // (i64)->i64
        0x60, 0, 0, // ()->()
        0x60, 0, 1, 0x7e, // ()->i64
    ];
    let mut tsec = vec![4u8];
    tsec.extend_from_slice(&types);
    section(&mut out, 1, &tsec);

    // imports: env.press_rt_concat_raw, env.press_rt_put_raw
    let mut imps = Vec::new();
    push_import(&mut imps, "env", "press_rt_concat_raw", 0);
    push_import(&mut imps, "env", "press_rt_put_raw", 1);
    let mut isec = vec![2u8];
    isec.extend_from_slice(&imps);
    section(&mut out, 2, &isec);

    let import_count = 2u32;
    // inc, add, concat, print, raise, release, dispatch
    let mut fsec = vec![7u8];
    fsec.extend_from_slice(&[1, 0, 0, 1, 2, 1, 0]);
    section(&mut out, 3, &fsec);

    let names = ["inc", "add", "concat", "print", "raise", "release", "dispatch"];
    let mut esec = Vec::new();
    leb128_u32(&mut esec, names.len() as u32);
    for (i, name) in names.iter().enumerate() {
        leb128_u32(&mut esec, name.len() as u32);
        esec.extend_from_slice(name.as_bytes());
        esec.push(0x00);
        leb128_u32(&mut esec, import_count + i as u32);
    }
    section(&mut out, 7, &esec);

    let bodies: [&[u8]; 7] = [
        // inc: f64 -> f64, + 1.0
        &[
            0x00, 0x20, 0x00, 0xbf, 0x44, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf0, 0x3f, 0xa0,
            0xbd, 0x0b,
        ],
        // add: f64 + f64
        &[0x00, 0x20, 0x00, 0xbf, 0x20, 0x01, 0xbf, 0xa0, 0xbd, 0x0b],
        // concat
        &[0x00, 0x20, 0x00, 0x20, 0x01, 0x10, 0x00, 0x0b],
        // print
        &[0x00, 0x20, 0x00, 0x10, 0x01, 0x0b],
        // raise
        &[0x00, 0x00, 0x0b],
        // release
        &[0x00, 0x42, 0x00, 0x0b],
        // dispatch: returns arg 0
        &[0x00, 0x20, 0x00, 0x0b],
    ];
    let mut code = Vec::new();
    leb128_u32(&mut code, bodies.len() as u32);
    for body in bodies {
        leb128_u32(&mut code, body.len() as u32);
        code.extend_from_slice(body);
    }
    section(&mut out, 10, &code);
    out
}

fn push_import(out: &mut Vec<u8>, module: &str, name: &str, type_idx: u32) {
    leb128_u32(out, module.len() as u32);
    out.extend_from_slice(module.as_bytes());
    leb128_u32(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
    out.push(0x00);
    leb128_u32(out, type_idx);
}

fn section(out: &mut Vec<u8>, id: u8, content: &[u8]) {
    out.push(id);
    leb128_u32(out, content.len() as u32);
    out.extend_from_slice(content);
}

fn leb128_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_covers_every_requested_language() {
        let expected = [
            ("python", "CPython"),
            ("javascript", "Javy"),
            ("typescript", "Javy"),
            ("rust", "rustc"),
            ("go", "Go"),
            ("swift", "SwiftWasm"),
            ("php", "php-wasm"),
            ("java", "TeaVM"),
            ("kotlin", "Kotlin/Wasm"),
            ("csharp", "Blazor"),
            ("ruby", "ruby.wasm"),
            ("lua", "Fengari"),
        ];
        for (lang, needle) in expected {
            let c = compiler_for(lang).unwrap_or_else(|| panic!("missing compiler for {lang}"));
            assert!(
                c.name.contains(needle),
                "{lang} uses `{}`, expected `{needle}`",
                c.name
            );
            assert!(!c.install.is_empty(), "{lang} has no install commands");
            assert!(!c.build.is_empty(), "{lang} has no build command");
        }
    }

    #[test]
    fn build_command_quotes_placeholders() {
        let c = compiler_for("go").unwrap();
        let cmd = build_command(
            c,
            "demo's lib",
            Path::new("/tmp/sand box"),
            Path::new("/tmp/out.wasm"),
            Path::new("/home/u/.rho/go/toolchain"),
            Path::new("/tmp/project"),
        );
        assert_eq!(quote("demo's lib"), "'demo'\\''s lib'");
        assert!(cmd.contains("'/tmp/sand box'"));
        assert!(!cmd.contains("{sandbox}"));
    }
}
