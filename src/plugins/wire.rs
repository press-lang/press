use super::*;
/// Spawn a plugin process. stdin/stdout carry frames; stderr is inherited so
/// plugin logs reach the terminal (or whatever the build redirected).
///
/// A file that was just written can briefly be "busy" (ETXTBSY) while another
/// thread forks a child that still holds its write descriptor, so that one
/// error is retried for a short, bounded time.
pub(super) fn spawn_plugin(exe: &Path, tag: &str) -> Result<Child, String> {
    let mut attempts = 0;
    loop {
        let result = Command::new(exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn();
        match result {
            Err(e) if e.raw_os_error() == Some(26) && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => {
                return other
                    .map_err(|e| format!("plugin {tag}: failed to start {}: {e}", display(exe)))
            }
        }
    }
}

/// Introduce ourselves to a staged plugin and require that its answer agrees
/// with its manifest. This is the validation step of an install: rho does not
/// infer a plugin's identity from arbitrary executable behaviour, it checks the
/// declaration against the binary.
pub fn handshake(exe: &Path, manifest: &PluginManifest) -> Result<(), String> {
    let tag = manifest.tag.as_str();
    let mut child = spawn_plugin(exe, tag)?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("plugin {tag}: no stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("plugin {tag}: no stdout"))?;

    let mut hello = vec![MSG_HELLO];
    hello.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    let mut stdin = stdin;
    if let Err(e) = write_frame(&mut stdin, &hello) {
        kill(&mut child);
        return Err(format!("plugin {tag}: failed to send HELLO: {e}"));
    }

    let result = match read_frame_with_timeout(stdout, HELLO_TIMEOUT, tag) {
        Ok(None) => Err(format!(
            "plugin {tag}: closed the connection without answering HELLO"
        )),
        Ok(Some(payload)) => check_hello_reply(&payload, manifest),
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => {
            let _ = write_frame(&mut stdin, &[MSG_SHUTDOWN]);
            let _ = stdin.flush();
            drop(stdin);
            let _ = stdin_closed(&mut child, tag);
            Ok(())
        }
        Err(e) => {
            kill(&mut child);
            Err(e)
        }
    }
}

pub(super) fn stdin_closed(child: &mut Child, tag: &str) -> Result<(), String> {
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                return Err(format!("plugin {tag}: exited {status} after SHUTDOWN"))
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                kill(child);
                return Err(format!(
                    "plugin {tag}: did not exit within {} s of SHUTDOWN",
                    SHUTDOWN_TIMEOUT.as_secs()
                ));
            }
            Err(e) => {
                kill(child);
                return Err(format!("plugin {tag}: failed to wait for shutdown: {e}"));
            }
        }
    }
}

pub(super) fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Decode `HELLO_REPLY` and compare it with the manifest.
pub(super) fn check_hello_reply(payload: &[u8], manifest: &PluginManifest) -> Result<(), String> {
    let tag = manifest.tag.as_str();
    let Some((&kind, rest)) = payload.split_first() else {
        return Err(format!("plugin {tag}: empty frame"));
    };
    if kind != MSG_HELLO_REPLY {
        return Err(format!(
            "plugin {tag}: expected HELLO_REPLY ({MSG_HELLO_REPLY}), got message type {kind}"
        ));
    }
    let (protocol, rest) = take_u16(rest)
        .ok_or_else(|| format!("plugin {tag}: HELLO_REPLY is missing its protocol version"))?;
    let (reported_tag, rest) = take_string(rest, tag)?;
    let (reported_version, _) = take_string(rest, tag)?;
    if protocol != PROTOCOL_VERSION as u64 {
        return Err(format!(
            "plugin {tag}: the executable speaks protocol {protocol}, its manifest says {}; this \
             rho speaks {PROTOCOL_VERSION}",
            manifest.protocol
        ));
    }
    if !reported_tag.eq_ignore_ascii_case(tag) {
        return Err(format!(
            "plugin {tag}: the executable reported tag `{reported_tag}`"
        ));
    }
    if reported_version != manifest.version {
        return Err(format!(
            "plugin {tag}: the executable reported version {reported_version}, its manifest says {}",
            manifest.version
        ));
    }
    Ok(())
}

/// Read one frame on a worker thread: a plugin that never answers must not
/// wedge `rho manage plugins install`. On timeout the thread is left holding the pipe
/// and finishes when the killed child closes it.
pub(super) fn read_frame_with_timeout(
    stdout: std::process::ChildStdout,
    timeout: Duration,
    tag: &str,
) -> Result<Option<Vec<u8>>, String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = stdout;
        let result = read_frame(&mut reader).map_err(|e| e.to_string());
        let _ = tx.send(result);
    });
    rx.recv_timeout(timeout)
        .map_err(|_| {
            format!(
                "plugin {tag}: did not answer HELLO within {} s",
                timeout.as_secs()
            )
        })?
        .map_err(|e| format!("plugin {tag}: {e}"))
}

// Frame helpers, matching `PROTOCOL.md`: a big-endian u32 length (excluding
// itself) followed by the payload.

pub(super) fn write_frame<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    writer.write_all(&len.to_be_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

pub(super) fn read_frame<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut header = [0u8; 4];
    if !read_exact_or_eof(reader, &mut header)? {
        return Ok(None);
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame length {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    if !read_exact_or_eof(reader, &mut payload)? {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "frame ended early",
        ));
    }
    Ok(Some(payload))
}

pub(super) fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "frame ended early",
                ))
            }
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

pub(super) fn take_u16(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (head, rest) = bytes.split_first()?;
    let (next, rest) = rest.split_first()?;
    Some(((u64::from(*head) << 8) | u64::from(*next), rest))
}

pub(super) fn take_string<'a>(bytes: &'a [u8], tag: &str) -> Result<(String, &'a [u8]), String> {
    if bytes.len() < 4 {
        return Err(format!("plugin {tag}: truncated string"));
    }
    let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let rest = &bytes[4..];
    if rest.len() < len {
        return Err(format!("plugin {tag}: truncated string"));
    }
    let text = std::str::from_utf8(&rest[..len])
        .map_err(|e| format!("plugin {tag}: string is not valid UTF-8: {e}"))?
        .to_string();
    Ok((text, &rest[len..]))
}

// ---------------------------------------------------------------------------
// Digests and timeouts
// ---------------------------------------------------------------------------

/// SHA-256 of a file, from coreutils. This workspace has no crypto dependency,
/// and adding one for a single digest is a supply-chain decision rather than an
/// implementation detail.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|e| format!("failed to run sha256sum (is coreutils installed?): {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "sha256sum failed for {}: {}",
            display(path),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let digest = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("unexpected sha256sum output for {}", display(path)));
    }
    Ok(digest)
}

/// Idle deadline used for `"default"` calls, in milliseconds.
pub fn idle_timeout_ms() -> u64 {
    std::env::var("PRESS_PLUGIN_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_IDLE_MS)
}

pub(super) fn display(path: &Path) -> String {
    path.display().to_string()
}
