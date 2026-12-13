//! Wire protocol constants (press-rs-lib/PROTOCOL.md), the frame buffer and
//! cursor, and blocking frame IO over the plugin socket.

use std::ffi::{c_char, c_int, c_void};

use crate::sys::{errno, poll, pollfd, recv, send, EINTR, EAGAIN, MSG_NOSIGNAL, MSG_WAITALL, POLLIN};
use crate::value::{
    encode, is_number, payload_of, press_val, tag_of, CANONICAL_NAN, TAG_BOOL_FALSE,
    TAG_BOOL_TRUE, TAG_ERROR, TAG_NULL, TAG_STR,
};

pub(crate) const W_NULL: u8 = 0;
pub(crate) const W_FALSE: u8 = 1;
pub(crate) const W_TRUE: u8 = 2;
pub(crate) const W_NUMBER: u8 = 3;
pub(crate) const W_STRING: u8 = 4;
pub(crate) const W_ERROR: u8 = 5;

pub(crate) const M_HELLO: u8 = 1;
pub(crate) const M_CALL: u8 = 2;
pub(crate) const M_CALLBACK_RESULT: u8 = 3;
pub(crate) const M_SHUTDOWN: u8 = 4;
pub(crate) const M_HELLO_REPLY: u8 = 10;
pub(crate) const M_RESULT: u8 = 11;
pub(crate) const M_CALLBACK: u8 = 12;

pub(crate) const PROTOCOL_VERSION: u32 = 1;
pub(crate) const MAX_FRAME: usize = 64 * 1024 * 1024;

pub(crate) struct Buf {
    pub data: Vec<u8>,
    pub err: Option<&'static str>,
}

impl Buf {
    pub(crate) fn new() -> Self {
        Buf { data: Vec::new(), err: None }
    }
    fn reserve(&mut self, extra: usize) -> bool {
        if self.err.is_some() {
            return false;
        }
        if self.data.len() + extra > MAX_FRAME {
            self.err = Some("argument is larger than the protocol frame limit");
            return false;
        }
        true
    }
    pub(crate) fn put_u8(&mut self, v: u8) {
        if self.reserve(1) {
            self.data.push(v);
        }
    }
    pub(crate) fn put_u32(&mut self, v: u32) {
        if self.reserve(4) {
            self.data.extend_from_slice(&v.to_be_bytes());
        }
    }
    pub(crate) fn put_u64(&mut self, v: u64) {
        if self.reserve(8) {
            self.data.extend_from_slice(&v.to_be_bytes());
        }
    }
    pub(crate) fn put_bytes(&mut self, p: &[u8]) {
        if self.reserve(p.len()) {
            self.data.extend_from_slice(p);
        }
    }
    pub(crate) fn put_string(&mut self, s: &[u8]) {
        self.put_u32(s.len() as u32);
        self.put_bytes(s);
    }
    /// Encode one press_val. Returns false for kinds that cannot cross a
    /// process boundary (arrays, foreign handles, cells).
    pub(crate) fn put_value(&mut self, v: press_val) -> bool {
        if is_number(v) {
            self.put_u8(W_NUMBER);
            self.put_u64(v);
            return true;
        }
        match tag_of(v) {
            TAG_NULL => {
                self.put_u8(W_NULL);
                true
            }
            TAG_BOOL_FALSE => {
                self.put_u8(W_FALSE);
                true
            }
            TAG_BOOL_TRUE => {
                self.put_u8(W_TRUE);
                true
            }
            TAG_STR => {
                let p = payload_of(v) as *const c_char;
                if p.is_null() {
                    // Null payload: must still fit the string wire shape the
                    // C host produced (W_NULL alone).
                    self.put_u8(W_NULL);
                } else {
                    self.put_u8(W_STRING);
                    let s = unsafe { std::ffi::CStr::from_ptr(p) }.to_bytes();
                    self.put_string(s);
                }
                true
            }
            TAG_ERROR => {
                let p = payload_of(v) as *const c_char;
                self.put_u8(W_ERROR);
                if p.is_null() {
                    self.put_string(b"error");
                } else {
                    let s = unsafe { std::ffi::CStr::from_ptr(p) }.to_bytes();
                    self.put_string(s);
                }
                true
            }
            _ => {
                self.err = Some("only numbers, strings, booleans and null can be passed to a plugin");
                false
            }
        }
    }
}

pub(crate) struct Cursor<'a> {
    pub p: &'a [u8],
    pub pos: usize,
    pub err: Option<&'static str>,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(p: &'a [u8]) -> Self {
        Cursor { p, pos: 0, err: None }
    }
    fn need(&mut self, n: usize) -> bool {
        if self.err.is_some() {
            return false;
        }
        if self.pos + n > self.p.len() {
            self.err = Some("truncated frame");
            return false;
        }
        true
    }
    pub(crate) fn get_u8(&mut self) -> Option<u8> {
        if !self.need(1) {
            return None;
        }
        let v = self.p[self.pos];
        self.pos += 1;
        Some(v)
    }
    pub(crate) fn get_u16(&mut self) -> Option<u32> {
        if !self.need(2) {
            return None;
        }
        let v = ((self.p[self.pos] as u32) << 8) | self.p[self.pos + 1] as u32;
        self.pos += 2;
        Some(v)
    }
    pub(crate) fn get_u32(&mut self) -> Option<u32> {
        if !self.need(4) {
            return None;
        }
        let v = u32::from_be_bytes([self.p[self.pos], self.p[self.pos + 1], self.p[self.pos + 2], self.p[self.pos + 3]]);
        self.pos += 4;
        Some(v)
    }
    pub(crate) fn get_u64(&mut self) -> Option<u64> {
        if !self.need(8) {
            return None;
        }
        let mut v = 0u64;
        for i in 0..8 {
            v = (v << 8) | self.p[self.pos + i] as u64;
        }
        self.pos += 8;
        Some(v)
    }
    /// Length-prefixed UTF-8 name into a bounded buffer; a name that does
    /// not fit (or carries a NUL) is a protocol error.
    pub(crate) fn get_text(&mut self, cap: usize) -> Option<String> {
        let len = self.get_u32()? as usize;
        if !self.need(len) {
            return None;
        }
        if len + 1 > cap {
            self.err = Some("name from plugin is too long");
            return None;
        }
        let bytes = &self.p[self.pos..self.pos + len];
        if bytes.contains(&0) {
            self.err = Some("name from plugin contains a NUL byte");
            return None;
        }
        self.pos += len;
        Some(String::from_utf8_lossy(bytes).into_owned())
    }
    pub(crate) fn get_value(&mut self) -> Option<press_val> {
        match self.get_u8()? {
            W_NULL => Some(encode(TAG_NULL, 0)),
            W_FALSE => Some(encode(TAG_BOOL_FALSE, 0)),
            W_TRUE => Some(encode(TAG_BOOL_TRUE, 0)),
            W_NUMBER => {
                let bits = self.get_u64()?;
                let d = f64::from_bits(bits);
                // Real NaNs fold to the canonical pattern, as value.rs does.
                Some(if d.is_nan() { CANONICAL_NAN } else { bits })
            }
            W_STRING | W_ERROR => {
                let kind = if self.p[self.pos - 1] == W_ERROR { TAG_ERROR } else { TAG_STR };
                let len = self.get_u32()? as usize;
                if !self.need(len) {
                    return None;
                }
                // Copied into a leaked block: press strings live for the
                // process lifetime (there is no collector).
                let mut copy = self.p[self.pos..self.pos + len].to_vec();
                copy.push(0);
                self.pos += len;
                let leaked = Box::leak(copy.into_boxed_slice());
                Some(encode(kind, leaked.as_ptr() as u64))
            }
            _ => {
                self.err = Some("unknown value kind from plugin");
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

pub(crate) fn write_all(fd: c_int, buf: &[u8]) -> bool {
    let mut done = 0usize;
    while done < buf.len() {
        let n = unsafe {
            send(fd, buf.as_ptr().add(done) as *const c_void, buf.len() - done, MSG_NOSIGNAL)
        };
        if n > 0 {
            done += n as usize;
            continue;
        }
        if n < 0 && errno() == EINTR {
            continue;
        }
        return false;
    }
    true
}

pub(crate) fn write_frame(fd: c_int, payload: &[u8]) -> bool {
    let header = (payload.len() as u32).to_be_bytes();
    write_all(fd, &header) && write_all(fd, payload)
}

/// Read exactly `len` bytes. Returns the count read (short = plugin closed
/// or failed).
fn read_all(fd: c_int, buf: &mut [u8], len: usize, blocking: bool) -> usize {
    let mut done = 0usize;
    while done < len {
        let n = unsafe {
            recv(fd, buf.as_mut_ptr().add(done) as *mut c_void, len - done, MSG_WAITALL)
        };
        if n > 0 {
            done += n as usize;
            continue;
        }
        if n == 0 {
            break;
        }
        let e = errno();
        if e == EINTR {
            continue;
        }
        if e == EAGAIN && blocking {
            let mut pfd = pollfd { fd, events: POLLIN, revents: 0 };
            let ready = unsafe { poll(&mut pfd, 1, 1000) };
            if ready <= 0 {
                break;
            }
            continue;
        }
        break;
    }
    done
}

/// 1 = frame read, 0 = plugin closed the connection, -1 = invalid frame.
pub(crate) fn read_frame(fd: c_int) -> (i32, Vec<u8>) {
    let mut header = [0u8; 4];
    let got = read_all(fd, &mut header, 4, true);
    if got != 4 {
        return if got == 0 { (0, Vec::new()) } else { (-1, Vec::new()) };
    }
    let n = u32::from_be_bytes(header) as usize;
    if n == 0 || n > MAX_FRAME {
        return (-1, Vec::new());
    }
    let mut buf = vec![0u8; n];
    if read_all(fd, &mut buf, n, true) != n {
        return (0, Vec::new());
    }
    (1, buf)
}
