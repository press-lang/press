//! Linking without a C compiler driver (plan §18.2 stage 5).
//!
//! `rho build` and `press_bench` link the generated objects with `ld.lld`
//! directly. The CRT objects and runtime libraries that `gcc` used to supply
//! are located by searching the standard library directories — press never
//! invokes `gcc`/`cc` to find them. Link order mirrors the historical
//! `gcc -no-pie` invocation: `crt1 crti crtbegin [objects] libgcc libgcc_s
//! libc libgcc libgcc_s crtend crtn` with the host dynamic linker.
//!
//! The emulation only claims the hosts press supports (plan P7): Linux
//! x86-64 and aarch64. On any other host `find_ld_lld()`/`crt_objects()`
//! fail and the build stops naming the missing tool (no driver fallback
//! remains since the §18 exit, rev 15).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Locate `ld.lld`: PATH first, then `$LLVM_SYS_211_PREFIX/bin`.
/// Probing `--version` keeps a broken stub off the default path.
pub fn find_ld_lld() -> Option<PathBuf> {
    if Command::new("ld.lld")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return Some(PathBuf::from("ld.lld"));
    }
    if let Ok(prefix) = std::env::var("LLVM_SYS_211_PREFIX") {
        let path = Path::new(&prefix).join("bin").join("ld.lld");
        if path.exists() {
            return Some(path);
        }
    }
    // Distro layout: /usr/lib/llvm-<major>/bin/ld.lld with no PATH entry
    // and no prefix var (the §18 exit removed the C-driver fallback, so
    // discovery must not depend on the caller's environment).
    if let Ok(entries) = std::fs::read_dir("/usr/lib") {
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("llvm-"))
            })
            .map(|p| p.join("bin").join("ld.lld"))
            .filter(|p| p.is_file())
            .collect();
        candidates.sort();
        // Prefer the newest LLVM directory (highest major sorts last
        // lexicographically for the common llvm-21 shape; take any hit).
        if let Some(path) = candidates.into_iter().next() {
            return Some(path);
        }
    }
    None
}

/// Add every `<root>/<triple>/<version>` directory, newest GCC major first.
/// Fedora keeps its CRT and libgcc in /usr/lib64 and /usr/lib/gcc/<triple>/<version>,
/// Arch in /usr/lib and /usr/lib/gcc/<triple>/<version>, and the version (16 on
/// current releases) changes independently of this source tree.
fn push_gcc_dirs(dirs: &mut Vec<PathBuf>, roots: &[&str]) {
    let mut versions: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(triples) = fs::read_dir(root) else {
            continue;
        };
        for triple in triples.flatten() {
            let triple_path = triple.path();
            if !triple_path.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&triple_path) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    versions.push(path);
                }
            }
        }
    }
    let major = |p: &Path| -> u32 {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.split('.').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    versions.sort_by(|a, b| major(b).cmp(&major(a)).then_with(|| b.cmp(a)));
    versions.dedup();
    dirs.extend(versions);
}

/// Library directories for the host triple, most specific first. These are
/// the only places a distro glibc puts its CRT objects and the gcc runtime
/// archives; no compiler query is needed to find them.
/// Add every `<root>/<triple>/<version>` directory, newest GCC major first.
/// Fedora keeps its CRT and libgcc in /usr/lib64 and /usr/lib/gcc/<triple>/<version>,
/// Arch in /usr/lib and /usr/lib/gcc/<triple>/<version>, and the version (16 on
/// current releases) changes independently of this source tree.
fn push_gcc_dirs(dirs: &mut Vec<PathBuf>, roots: &[&str]) {
    let mut versions: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(triples) = fs::read_dir(root) else {
            continue;
        };
        for triple in triples.flatten() {
            let triple_path = triple.path();
            if !triple_path.is_dir() {
                continue;
            }
            let Ok(entries) = fs::read_dir(&triple_path) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    versions.push(path);
                }
            }
        }
    }
    let major = |p: &Path| -> u32 {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.split('.').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    versions.sort_by(|a, b| major(b).cmp(&major(a)).then_with(|| b.cmp(a)));
    versions.dedup();
    dirs.extend(versions);
}

fn library_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    #[cfg(target_arch = "x86_64")]
    dirs.push(PathBuf::from("/usr/lib/x86_64-linux-gnu"));
    #[cfg(target_arch = "aarch64")]
    dirs.push(PathBuf::from("/usr/lib/aarch64-linux-gnu"));
    dirs.extend([
        // Fedora/RHEL install the 64-bit CRT and runtime libraries here.
        PathBuf::from("/usr/lib64"),
        PathBuf::from("/lib64"),
        PathBuf::from("/usr/lib"),
        PathBuf::from("/lib"),
    ]);
    // GCC's target directories differ per distro: x86_64-linux-gnu on Debian
    // and Ubuntu, x86_64-redhat-linux on Fedora, x86_64-pc-linux-gnu on Arch.
    push_gcc_dirs(
        &mut dirs,
        &["/usr/lib/gcc", "/usr/lib64/gcc", "/lib/gcc", "/lib64/gcc"],
    );
    // A user-supplied sysroot prefix (cross builds, local toolchains).
    if let Ok(sysroot) = std::env::var("PRESS_SYSROOT") {
        let base = PathBuf::from(sysroot);
        let mut sysroot_dirs = vec![
            base.join("usr/lib/x86_64-linux-gnu"),
            base.join("usr/lib/aarch64-linux-gnu"),
            base.join("lib/x86_64-linux-gnu"),
            base.join("lib/aarch64-linux-gnu"),
            base.join("usr/lib64"),
            base.join("lib64"),
            base.join("usr/lib"),
            base.join("lib"),
        ];
        let gcc_roots = [
            base.join("usr/lib/gcc"),
            base.join("usr/lib64/gcc"),
            base.join("lib/gcc"),
            base.join("lib64/gcc"),
        ];
        for root in &gcc_roots {
            let Some(root_str) = root.to_str() else {
                continue;
            };
            push_gcc_dirs(&mut sysroot_dirs, &[root_str]);
        }
        sysroot_dirs.extend(dirs);
        dirs = sysroot_dirs;
    }
    dirs
}

fn find_in_dirs(name: &str) -> Option<PathBuf> {
    library_dirs()
        .iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The CRT set and runtime libraries, in link order. `head` is
/// `crt1 crti crtbegin`, `libs` the runtime archives/shared objects,
/// `tail` is `crtend crtn`.
pub struct CrtSet {
    pub head: Vec<PathBuf>,
    pub libs: Vec<PathBuf>,
    pub tail: Vec<PathBuf>,
}

pub fn crt_objects() -> Result<CrtSet, String> {
    let find = |names: &[&str]| -> Result<Vec<PathBuf>, String> {
        let mut out = Vec::new();
        for name in names {
            match find_in_dirs(name) {
                Some(p) => out.push(p),
                None => return Err(format!("cannot locate {name} in {}", search_summary())),
            }
        }
        Ok(out)
    };
    Ok(CrtSet {
        head: find(&["crt1.o", "crti.o", "crtbegin.o"])?,
        tail: find(&["crtend.o", "crtn.o"])?,
        libs: find(&["libgcc.a", "libgcc_s.so.1", "libc.so"])?,
    })
}

fn search_summary() -> String {
    library_dirs()
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// `ld.lld -flavor gnu` arguments matching the historical `gcc -no-pie`
/// link on this host. The emulation string and `-m` flag are the two
/// arch-specific choices (P7).
fn gnu_link_args(crt: &CrtSet, objects: &[PathBuf], out: &Path) -> Vec<std::ffi::OsString> {
    use std::ffi::OsString;
    let (emulation, dynamic_linker) = {
        #[cfg(target_arch = "aarch64")]
        {
            ("elf_aarch64", "/lib/ld-linux-aarch64.so.1")
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            ("elf_x86_64", "/lib64/ld-linux-x86-64.so.2")
        }
    };
    let mut args: Vec<OsString> = [
        "-flavor",
        "gnu",
        "--build-id",
        "--eh-frame-hdr",
        "-m",
        emulation,
        "--hash-style=gnu",
        "--as-needed",
        "-dynamic-linker",
        dynamic_linker,
        "-z",
        "relro",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    args.extend(crt.head.iter().map(|p| p.as_os_str().to_owned()));
    args.extend(objects.iter().map(|p| p.as_os_str().to_owned()));
    // The second (libgcc, libgcc_s) pair resolves symbols libc pulled in —
    // the same group gcc passes around the objects.
    for name in ["libgcc.a", "libgcc_s.so.1"] {
        args.push(
            crt.libs
                .iter()
                .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
                .map(|p| p.as_os_str().to_owned())
                .unwrap_or_else(|| OsString::from(name)),
        );
    }
    args.extend(crt.libs.iter().map(|p| p.as_os_str().to_owned()));
    for name in ["libgcc.a", "libgcc_s.so.1"] {
        args.push(
            crt.libs
                .iter()
                .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
                .map(|p| p.as_os_str().to_owned())
                .unwrap_or_else(|| OsString::from(name)),
        );
    }
    args.extend(crt.tail.iter().map(|p| p.as_os_str().to_owned()));
    args.push(OsString::from("-o"));
    args.push(out.as_os_str().to_owned());
    args
}

/// Link `objects` into `out` with `ld.lld`. Returns Err with the linker
/// path when `ld.lld` or the CRT set is unavailable. Extra `-l*`/`-L*`
/// flags (shim libraries) are appended after the objects, exactly as the
/// old driver link did. gcc-driver `-Wl,a,b` flags (found in older
/// registry entries) are expanded to plain linker arguments, since
/// `ld.lld` itself rejects the `-Wl,` form.
pub fn link(
    ld_path: &Path,
    objects: &[PathBuf],
    out: &Path,
    ldflags: &[String],
) -> Result<(), String> {
    let crt = crt_objects()?;
    let mut cmd = Command::new(ld_path);
    cmd.args(gnu_link_args(&crt, objects, out));
    for flag in expand_driver_flags(ldflags) {
        cmd.arg(flag);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("ld.lld invocation failed: {e}"))?;
    if !status.success() {
        return Err("ld.lld link failed".to_string());
    }
    Ok(())
}

/// Expand gcc-driver `-Wl,a,b,c` flags into plain linker arguments.
/// Other flags pass through unchanged.
pub fn expand_driver_flags(flags: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(flags.len());
    for flag in flags {
        if let Some(rest) = flag.strip_prefix("-Wl,") {
            out.extend(
                rest.split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            );
        } else {
            out.push(flag.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wl_flags_expand_to_linker_args() {
        let flags = vec![
            "-ljvm".to_string(),
            "-Wl,-rpath,/opt/jdk/lib/server".to_string(),
            "-Wl,--as-needed".to_string(),
        ];
        assert_eq!(
            expand_driver_flags(&flags),
            vec![
                "-ljvm".to_string(),
                "-rpath".to_string(),
                "/opt/jdk/lib/server".to_string(),
                "--as-needed".to_string()
            ]
        );
    }

    #[test]
    fn crt_search_covers_the_host_library_dirs() {
        // On a supported host (P7) the standard dirs must resolve the full
        // set; on an unsupported one this is a skip, not a failure.
        if cfg!(target_arch = "x86_64") || cfg!(target_arch = "aarch64") {
            if std::path::Path::new("/usr/lib").exists() {
                let crt = crt_objects().expect("CRT set should be locatable");
                assert_eq!(crt.head.len(), 3);
                assert_eq!(crt.tail.len(), 2);
                assert_eq!(crt.libs.len(), 3);
                for p in crt
                    .head
                    .iter()
                    .chain(crt.tail.iter())
                    .chain(crt.libs.iter())
                {
                    assert!(p.is_file(), "{} should exist", p.display());
                }
            }
        }
    }

    #[test]
    fn gnu_args_put_objects_between_crtbegin_and_crtend() {
        let crt = CrtSet {
            head: vec![
                PathBuf::from("crt1.o"),
                PathBuf::from("crti.o"),
                PathBuf::from("crtbegin.o"),
            ],
            tail: vec![PathBuf::from("crtend.o"), PathBuf::from("crtn.o")],
            libs: vec![
                PathBuf::from("/usr/lib/libgcc.a"),
                PathBuf::from("/usr/lib/libgcc_s.so.1"),
                PathBuf::from("/usr/lib/libc.so"),
            ],
        };
        let args = gnu_link_args(&crt, &[PathBuf::from("prog.o")], Path::new("press"));
        let text: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let pos = |needle: &str| text.iter().position(|a| a == needle).expect(needle);
        assert!(pos("crtbegin.o") < pos("prog.o"));
        assert!(pos("prog.o") < pos("/usr/lib/libgcc.a"));
        assert!(pos("crtend.o") < pos("crtn.o"));
        assert_eq!(text[text.len() - 2], "-o");
        assert_eq!(text[text.len() - 1], "press");
    }
}
