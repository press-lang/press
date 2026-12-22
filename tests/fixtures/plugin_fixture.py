#!/usr/bin/env python3
"""A conforming plugin peer, used by press's integration tests.

The press test suite cannot compile a Rust plugin (that lives in the separate
`press-rs-lib` workspace), so this script implements protocol version 1 exactly
as `PROTOCOL.md` describes it and stands in for a plugin executable. It is also
an independent check that the contract does not depend on the Rust SDK: the
press host must interoperate with any implementation of the framing.

Behaviour is chosen by the function name of the CALL it receives, so one script
covers every failure mode a host has to survive:

  echo(s)           -> string          "echo:<s>"
  plus(a, b)        -> number          a + b
  notnull(x)        -> bool            false for null, true otherwise
  fail()            -> error           a RESULT carrying value kind 5
  ask_host(name)    -> string          sends CALLBACK, returns "host said <r>"
  frames(n)         -> number          n callbacks, returns how many ran
  reentrant(name)   -> string          while awaiting a CALLBACK_RESULT, answers
                                       a nested CALL (a view calling back in)
  never()           -> (nothing)        sleeps, so the host hits its deadline
  dies()            -> (nothing)        exits mid-call
  nonsense()        -> (nothing)        writes bytes that are not a frame
  wrong_kind()      -> (nothing)        a RESULT with an unsupported value kind
  silent()          -> (nothing)        closes without answering

Environment switches shape the handshake so install-time mismatches can be
tested: PP_TAG, PP_VERSION, PP_BAD_PROTOCOL, PP_EXIT_AFTER_HELLO.
"""
import os
import struct
import sys
import time

IN = 0
OUT = 1
MAX_FRAME = 64 * 1024 * 1024

MSG_HELLO = 1
MSG_CALL = 2
MSG_CALLBACK_RESULT = 3
MSG_SHUTDOWN = 4
MSG_HELLO_REPLY = 10
MSG_RESULT = 11
MSG_CALLBACK = 12

K_NULL = 0
K_FALSE = 1
K_TRUE = 2
K_NUMBER = 3
K_STRING = 4
K_ERROR = 5

VERBOSE = os.environ.get("PP_FIXTURE_VERBOSE") == "1"


def log(*parts):
    if VERBOSE:
        sys.stderr.write("fixture: " + " ".join(str(p) for p in parts) + "\n")
        sys.stderr.flush()


def write_all(fd, data):
    while data:
        n = os.write(fd, data)
        if n <= 0:
            raise SystemExit("plugin fixture: cannot write")
        data = data[n:]


def read_exactly(n):
    """Read n bytes. EOFError means the host closed the connection."""
    chunks = []
    left = n
    while left:
        try:
            part = os.read(IN, left)
        except InterruptedError:
            continue
        if not part:
            raise EOFError("host closed the connection")
        chunks.append(part)
        left -= len(part)
    return b"".join(chunks)


def u16(v):
    return struct.pack(">H", v & 0xFFFF)


def u32(v):
    return struct.pack(">I", v & 0xFFFFFFFF)


def u64(v):
    return struct.pack(">Q", v & 0xFFFFFFFFFFFFFFFF)


def text(s):
    b = s.encode("utf-8")
    return u32(len(b)) + b


def write_frame(kind, payload=b""):
    body = bytes([kind]) + payload
    write_all(OUT, u32(len(body)) + body)


def read_frame():
    size = struct.unpack(">I", read_exactly(4))[0]
    if size == 0 or size > MAX_FRAME:
        raise ValueError("bad frame length %d" % size)
    return read_exactly(size)


def encode_value(kind, value):
    if kind in (K_NULL, K_FALSE, K_TRUE):
        return bytes([kind])
    if kind == K_NUMBER:
        return bytes([K_NUMBER]) + struct.pack(">d", float(value))
    if kind == K_STRING:
        return bytes([K_STRING]) + text(value)
    if kind == K_ERROR:
        return bytes([K_ERROR]) + text(value)
    if kind == 6:
        # Arrays have no wire form in v1; used only by the wrong_kind case.
        return bytes([6])
    raise ValueError("cannot encode kind %d" % kind)


def decode_value(buf):
    """Returns (kind, python value, rest)."""
    kind = buf[0]
    buf = buf[1:]
    if kind in (K_NULL, K_FALSE, K_TRUE):
        return kind, None, buf
    if kind == K_NUMBER:
        return kind, struct.unpack(">d", buf[:8])[0], buf[8:]
    size = struct.unpack(">I", buf[:4])[0]
    raw = buf[4:4 + size]
    if kind == K_STRING:
        return kind, raw.decode("utf-8"), buf[4 + size:]
    if kind == K_ERROR:
        return kind, raw.decode("utf-8"), buf[4 + size:]
    return kind, raw, buf[4 + size:]


def parse_call(frame):
    body = frame[1:]
    call_id = struct.unpack(">Q", body[:8])[0]
    body = body[8:]
    size = struct.unpack(">I", body[:4])[0]
    name = body[4:4 + size].decode("utf-8")
    body = body[4 + size:]
    argc = struct.unpack(">I", body[:4])[0]
    body = body[4:]
    args = []
    for _ in range(argc):
        kind, value, body = decode_value(body)
        args.append((kind, value))
    return call_id, name, args


def result(call_id, kind, value=None):
    write_frame(MSG_RESULT, u64(call_id) + encode_value(kind, value))


def wait_for_callback_result(call_id):
    """Wait for our CALLBACK_RESULT, answering any CALL that arrives first.

    A host that is inside a callback can start another plugin call, so a CALL
    legitimately shows up here and must be serviced instead of dropped.
    """
    while True:
        frame = read_frame()
        kind = frame[0]
        if kind == MSG_CALLBACK_RESULT:
            body = frame[1:]
            got = struct.unpack(">Q", body[:8])[0]
            if got != call_id:
                log("callback result for the wrong id", got, "!=", call_id)
                continue
            _k, value, _rest = decode_value(body[8:])
            return value
        if kind == MSG_CALL:
            nested_id, nested_name, nested_args = parse_call(frame)
            log("nested CALL while a callback is pending", nested_name)
            handle_call(nested_id, nested_name, nested_args, nested=True)
            continue
        raise ValueError("unexpected message %d while waiting for a callback" % kind)


def handle_call(call_id, name, args, nested=False):
    """Produce the RESULT for one call. Returns the number of callbacks used."""
    log("CALL", name, "id", call_id, "args", args, "nested", nested)
    first = args[0][1] if args else None

    if name == "echo":
        result(call_id, K_STRING, "echo:%s" % ("" if first is None else first))
    elif name == "plus":
        a = args[0][1] if args and args[0][0] == K_NUMBER else 0.0
        b = args[1][1] if len(args) > 1 and args[1][0] == K_NUMBER else 0.0
        result(call_id, K_NUMBER, a + b)
    elif name == "notnull":
        kind = args[0][0] if args else K_NULL
        result(call_id, K_TRUE if kind != K_NULL else K_FALSE)
    elif name == "fail":
        result(call_id, K_ERROR, "fixture deliberately failed")
    elif name == "ask_host":
        callback_name = first if isinstance(first, str) else "view"
        write_frame(MSG_CALLBACK, u64(call_id) + text(callback_name))
        value = wait_for_callback_result(call_id)
        if value is None:
            result(call_id, K_STRING, "host said null")
        elif isinstance(value, float):
            result(call_id, K_NUMBER, value)
        else:
            result(call_id, K_STRING, "host said %s" % value)
    elif name == "frames":
        total = int(first or 0) if args else 0
        for _ in range(total):
            write_frame(MSG_CALLBACK, u64(call_id) + text("view"))
            wait_for_callback_result(call_id)
        result(call_id, K_NUMBER, float(total))
    elif name == "reentrant":
        write_frame(MSG_CALLBACK, u64(call_id) + text("view"))
        value = wait_for_callback_result(call_id)
        result(call_id, K_STRING, "reentrant:%s" % value)
    elif name == "never":
        time.sleep(float(os.environ.get("PP_DELAY", "30")))
        result(call_id, K_NULL)
    elif name == "dies":
        log("exiting mid-call")
        os._exit(7)
    elif name == "nonsense":
        log("writing bytes that are not a frame")
        write_all(OUT, b"this is not a protocol frame")
    elif name == "wrong_kind":
        log("answering with an unsupported value kind")
        write_frame(MSG_RESULT, u64(call_id) + bytes([6]))
    elif name == "silent":
        log("closing without answering")
        os._exit(0)
    else:
        # A function the manifest never declared should never reach a hosting
        # peer that validates exports, but answer cleanly if it does.
        result(call_id, K_ERROR, "fixture has no function %s" % name)
    return 0


def main():
    hello = read_frame()
    if hello[0] != MSG_HELLO:
        log("expected HELLO, got", hello[0])
        return 2
    protocol = struct.unpack(">H", hello[1:3])[0]
    if os.environ.get("PP_BAD_PROTOCOL") == "1":
        protocol = 99
    tag = os.environ.get("PP_TAG", "calc")
    version = os.environ.get("PP_VERSION", "0.0.0")
    log("HELLO from host (protocol", protocol, "); replying tag", tag, version)
    write_frame(MSG_HELLO_REPLY, u16(protocol) + text(tag) + text(version))
    if os.environ.get("PP_EXIT_AFTER_HELLO") == "1":
        log("exiting after HELLO")
        return 0

    while True:
        try:
            frame = read_frame()
        except (EOFError, ValueError) as e:
            log("stream finished:", e)
            return 0
        kind = frame[0]
        if kind == MSG_SHUTDOWN:
            log("SHUTDOWN")
            return 0
        if kind == MSG_CALL:
            call_id, name, args = parse_call(frame)
            handle_call(call_id, name, args)
        else:
            log("ignoring unexpected message type", kind)


if __name__ == "__main__":
    sys.exit(main())
