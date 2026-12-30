"""Live multi-binary end-to-end and SIGKILL chaos suite for the Borg release binaries.

Drives the compiled `borgd`, `borg-relay` and `borg-capture` processes (from `BORG_BIN_DIR`,
default `borg/build`) with real `libborg_client.so` engines loaded through ctypes, against the
deterministic mock providers in `tools/mock_providers`. Every test runs in its own temporary
directory on loopback ports and reaps every process group it started.
"""

import base64
import ctypes
import fcntl
import hashlib
import json
import os
import pty
import select
import signal
import socket
import sqlite3
import zlib
import ssl
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unittest
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
BIN_DIR = Path(os.environ.get("BORG_BIN_DIR") or REPO / "borg" / "build").resolve()
LIB_PATH = Path(os.environ.get("BORG_CLIENT_LIB") or REPO / "native" / "dist" / "lib" / "libborg_client.so")
MOCK_SERVER = REPO / "tools" / "mock_providers" / "server.py"
MOCK_ACP = REPO / "tools" / "mock_providers" / "mock_acp.py"
ANTHROPIC_REPLY = b"Hello from the Borg mock provider. This reply is deterministic."
BINARIES = ("borg", "borgd", "borg-relay", "borg-capture")
MAX_BINARY_BYTES = 12 * 1024 * 1024

# borg_client.h / borg_proto.h constants.
OK, IDLE, ERR_NOT_FOUND = 0, 1, -12
ROUTE_LOCAL_IPC, ROUTE_DIRECT_LAN, ROUTE_THIN_RELAY = 0, 1, 4
LINK_ONLINE = 3
EV_DIAL, EV_CLOSE_TRANSPORT, EV_WELCOME, EV_SESSION_SUMMARY = 2, 3, 5, 6
EV_RENDER_BLOCK_DELTA, EV_RENDER_BLOCK_COMMIT, EV_SNAPSHOT_APPLIED = 7, 8, 9
EV_COMMAND_ACK, EV_APPROVAL_REQUESTED, EV_TURN_STATE_CHANGED = 12, 13, 14
TURN_COMPLETED, TURN_FAILED, TURN_CANCELLED = 6, 7, 8
ACK_ACCEPTED, ACK_DUPLICATE, ACK_REJECTED = 0, 1, 2
TRANSPORT_IO = 0
PLATFORM_IOS, PLATFORM_TUI = 1, 5
SUITE_STANDARD = 1
MAX_UNIT = 65567


class Config(ctypes.Structure):
    _fields_ = [
        ("db_path", ctypes.c_char_p),
        ("identity_private", ctypes.c_char_p), ("identity_private_len", ctypes.c_size_t),
        ("server_identity_public", ctypes.c_char_p), ("server_identity_public_len", ctypes.c_size_t),
        ("root_public", ctypes.c_char_p), ("root_public_len", ctypes.c_size_t),
        ("server_cert_sig", ctypes.c_char_p), ("server_cert_sig_len", ctypes.c_size_t),
        ("psk", ctypes.c_char_p),
        ("relay_host_id", ctypes.c_char_p),
        ("client_version", ctypes.c_char_p),
        ("device_name", ctypes.c_char_p),
        ("jitter_seed", ctypes.c_uint64),
        ("rekey_max_frames", ctypes.c_uint64),
        ("rekey_max_bytes", ctypes.c_uint64),
        ("rekey_interval_ms", ctypes.c_uint32),
        ("backoff_base_ms", ctypes.c_uint32),
        ("backoff_max_ms", ctypes.c_uint32),
        ("connect_timeout_ms", ctypes.c_uint32),
        ("dpop_ttl_ms", ctypes.c_uint32),
        ("initial_credit", ctypes.c_uint32),
        ("lane_queue_cap", ctypes.c_uint32 * 4),
        ("max_snapshot_bytes", ctypes.c_uint32),
        ("render_caps", ctypes.c_uint32),
        ("platform", ctypes.c_uint16),
        ("suite", ctypes.c_uint16),
    ]


class RawEvent(ctypes.Structure):
    _fields_ = [
        ("link_gen", ctypes.c_uint64), ("seq", ctypes.c_uint64), ("block_id", ctypes.c_uint64),
        ("turn_id", ctypes.c_uint64), ("expires_at_ms", ctypes.c_uint64), ("daemon_epoch", ctypes.c_uint64),
        ("capnp", ctypes.c_void_p), ("capnp_len", ctypes.c_size_t),
        ("type", ctypes.c_uint32), ("state", ctypes.c_uint32), ("prev_state", ctypes.c_uint32),
        ("route", ctypes.c_uint32), ("status", ctypes.c_int32), ("kind", ctypes.c_uint32),
        ("lane", ctypes.c_uint32), ("risk", ctypes.c_uint32), ("ack_status", ctypes.c_uint32),
        ("has_error_code", ctypes.c_uint32), ("error_code", ctypes.c_uint32),
        ("heartbeat_ms", ctypes.c_uint32), ("initial_credit", ctypes.c_uint32), ("reserved", ctypes.c_uint32),
        ("session_id", ctypes.c_uint8 * 16), ("cmd_id", ctypes.c_uint8 * 16),
        ("approval_id", ctypes.c_uint8 * 16), ("result_id", ctypes.c_uint8 * 16),
    ]


class CachedSession(ctypes.Structure):
    _fields_ = [
        ("summary", ctypes.c_void_p), ("summary_len", ctypes.c_size_t),
        ("updated_at_ms", ctypes.c_uint64), ("last_applied_seq", ctypes.c_uint64),
        ("sync_state", ctypes.c_uint32), ("subscribed", ctypes.c_uint32), ("turn_state", ctypes.c_uint32),
        ("unread", ctypes.c_uint32), ("pending_approvals", ctypes.c_uint32), ("archived", ctypes.c_uint32),
        ("session_id", ctypes.c_uint8 * 16),
    ]


class CachedBlock(ctypes.Structure):
    _fields_ = [("block", ctypes.c_void_p), ("block_len", ctypes.c_size_t),
                ("block_id", ctypes.c_uint64), ("seq", ctypes.c_uint64),
                ("created_ms", ctypes.c_uint64)]


def load_lib():
    lib = ctypes.CDLL(str(LIB_PATH))
    P, U8P, SZ, U32, U64, I = ctypes.c_void_p, ctypes.c_char_p, ctypes.c_size_t, ctypes.c_uint32, ctypes.c_uint64, ctypes.c_int
    sig = {
        "borg_client_new": (I, [ctypes.POINTER(Config), ctypes.POINTER(P)]),
        "borg_client_new_pairing": (I, [ctypes.POINTER(Config), U8P, U8P, ctypes.POINTER(P)]),
        "borg_client_is_paired": (I, [P]),
        "borg_client_pair_relay_ticket": (I, [P, ctypes.c_char_p, SZ, ctypes.POINTER(SZ)]),
        "borg_client_relay_token": (I, [P, ctypes.c_char_p, SZ, ctypes.POINTER(SZ)]),
        "borg_client_free": (None, [P]),
        "borg_client_set_route": (I, [P, U32, I]),
        "borg_client_set_recovery_policy": (I, [P, U32]),
        "borg_client_start": (I, [P, U64]),
        "borg_client_stop": (I, [P, U64]),
        "borg_client_transport_connected": (I, [P, U64, U64]),
        "borg_client_transport_recv": (I, [P, U64, U8P, SZ, U64]),
        "borg_client_transport_failed": (I, [P, U64, U32, U64]),
        "borg_client_poll_transmit": (I, [P, U64, ctypes.c_char_p, SZ, ctypes.POINTER(SZ)]),
        "borg_client_tick": (I, [P, U64]),
        "borg_client_next_deadline_ms": (U64, [P]),
        "borg_client_poll_event": (I, [P, ctypes.POINTER(RawEvent)]),
        "borg_client_link_state": (U32, [P]),
        "borg_client_ready": (I, [P]),
        "borg_client_outbox_count": (I, [P, ctypes.POINTER(U32)]),
        "borg_client_send_prompt": (I, [P, U8P, U8P, P, SZ, U64, ctypes.c_char_p]),
        "borg_client_steer_turn": (I, [P, U8P, U64, U8P, U64, ctypes.c_char_p]),
        "borg_client_create_session": (I, [P, U8P, U8P, U8P, U8P, U8P, U64, ctypes.c_char_p]),
        "borg_client_subscribe": (I, [P, U8P, I, U64, U64]),
        "borg_client_cached_sessions": (I, [P, ctypes.POINTER(ctypes.POINTER(CachedSession)), ctypes.POINTER(SZ)]),
        "borg_client_cached_blocks": (I, [P, U8P, ctypes.POINTER(ctypes.POINTER(CachedBlock)), ctypes.POINTER(SZ),
                                          ctypes.POINTER(U64)]),
        "borg_client_strerror": (ctypes.c_char_p, [I]),
        "borg_identity_generate": (I, [ctypes.c_uint16, U8P, ctypes.POINTER(P)]),
        "borg_identity_serialize_private": (I, [P, ctypes.c_char_p, SZ, ctypes.POINTER(SZ)]),
        "borg_identity_free": (None, [P]),
    }
    for name, (res, args) in sig.items():
        fn = getattr(lib, name)
        fn.restype, fn.argtypes = res, args
    return lib


def now_ms():
    return time.time_ns() // 1_000_000


def decode_pair_uri(uri):
    """borg_push.h: borg-pair://v2/ + base64url(body || SHA-256(body)[:4])."""
    prefix = "borg-pair://v2/"
    assert uri.startswith(prefix), uri
    raw = uri[len(prefix):]
    blob = base64.urlsafe_b64decode(raw + "=" * (-len(raw) % 4))
    body, tag = blob[:-4], blob[-4:]
    assert hashlib.sha256(body).digest()[:4] == tag, "pairing URI integrity tag"
    version, suite = struct.unpack_from("<HH", body, 0)
    host_id, root_sha, psk = body[4:20], body[20:52], body[52:84]
    (expires_ms,) = struct.unpack_from("<Q", body, 84)
    off, fields = 92, []
    for _ in range(4):
        n = body[off]
        fields.append(body[off + 1:off + 1 + n].decode())
        off += 1 + n
    return {"version": version, "suite": suite, "host_id": host_id, "root_sha": root_sha, "psk": psk,
            "expires_ms": expires_ms, "relay_url": fields[0]}


# ------------------------------------------------------------------------------------- transports

class StreamTransport:
    """A connected byte stream (AF_UNIX or TLS) driven without blocking reads."""

    def __init__(self, sock):
        self.sock = sock
        sock.setblocking(False)

    def fileno(self):
        return self.sock.fileno()

    def send(self, data):
        view = memoryview(data)
        deadline = time.monotonic() + 10
        while view:
            try:
                n = self.sock.send(view)
                view = view[n:]
            except (BlockingIOError, ssl.SSLWantWriteError, ssl.SSLWantReadError):
                if time.monotonic() > deadline:
                    raise ConnectionError("send timed out")
                select.select([], [self.sock], [], 0.05)

    def recv(self):
        """Available bytes (b"" when none); raises ConnectionError at EOF."""
        out = bytearray()
        while True:
            try:
                chunk = self.sock.recv(65536)
            except (BlockingIOError, ssl.SSLWantReadError, ssl.SSLWantWriteError):
                return bytes(out)
            if not chunk:
                if out:
                    return bytes(out)
                raise ConnectionError("eof")
            out += chunk

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


class WsTransport(StreamTransport):
    """RFC 6455 client (masked binary frames) over TLS to borg-relay, `borg.v2` subprotocol."""

    def __init__(self, sock):
        super().__init__(sock)
        self.buf = bytearray()

    def send(self, data):
        mask = os.urandom(4)
        n = len(data)
        if n < 126:
            head = struct.pack("!BB", 0x82, 0x80 | n)
        elif n < 65536:
            head = struct.pack("!BBH", 0x82, 0x80 | 126, n)
        else:
            head = struct.pack("!BBQ", 0x82, 0x80 | 127, n)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        super().send(head + mask + masked)

    def recv(self):
        self.buf += super().recv()
        out = bytearray()
        while len(self.buf) >= 2:
            op, ln = self.buf[0] & 0x0F, self.buf[1] & 0x7F
            off = 2
            if ln == 126:
                if len(self.buf) < 4:
                    break
                (ln,) = struct.unpack_from("!H", self.buf, 2)
                off = 4
            elif ln == 127:
                if len(self.buf) < 10:
                    break
                (ln,) = struct.unpack_from("!Q", self.buf, 2)
                off = 10
            if len(self.buf) < off + ln:
                break
            payload = bytes(self.buf[off:off + ln])
            del self.buf[:off + ln]
            if op == 0x8:
                raise ConnectionError("websocket closed")
            if op in (0x2, 0x0):
                out += payload
        return bytes(out)


def tls_client_context(cafile=None):
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_3
    if cafile:
        ctx.load_verify_locations(cafile)
    else:
        # borgd's --ephemeral-tls certificate is self-signed; the inner hybrid PQC handshake pins
        # the host identity, so the outer TLS only needs to be TLS 1.3.
        ctx.check_hostname = False
        ctx.verify_mode = ssl.CERT_NONE
    return ctx


def open_tls(host, port, cafile=None, timeout=5):
    raw = socket.create_connection((host, port), timeout=timeout)
    try:
        s = tls_client_context(cafile).wrap_socket(raw, server_hostname=host)
    except BaseException:
        raw.close()
        raise
    return s


def open_ws(host, port, path, headers, cafile, timeout=5):
    s = open_tls(host, port, cafile, timeout)
    key = base64.b64encode(os.urandom(16)).decode()
    lines = [f"GET {path} HTTP/1.1", f"Host: {host}:{port}", "Upgrade: websocket", "Connection: Upgrade",
             f"Sec-WebSocket-Key: {key}", "Sec-WebSocket-Version: 13", "Sec-WebSocket-Protocol: borg.v2"]
    lines += [f"{k}: {v}" for k, v in headers.items()]
    s.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
    head = b""
    while b"\r\n\r\n" not in head:
        chunk = s.recv(4096)
        if not chunk:
            s.close()
            raise ConnectionError("relay closed during upgrade")
        head += chunk
    status, rest = head.split(b"\r\n\r\n", 1)
    if b" 101 " not in status.split(b"\r\n", 1)[0] + b" ":
        s.close()
        raise ConnectionError(f"relay refused upgrade: {status[:80]!r}")
    accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
    if accept not in status:
        s.close()
        raise ConnectionError("bad Sec-WebSocket-Accept")
    t = WsTransport(s)
    t.buf += rest
    return t


# ------------------------------------------------------------------------------------------ engine

class Event:
    __slots__ = (
        "ack_status",
        "block_id",
        "capnp",
        "cmd_id",
        "kind",
        "link_gen",
        "result_id",
        "route",
        "seq",
        "session_id",
        "state",
        "turn_id",
        "type",
    )

    def __init__(self, raw):
        self.type, self.state, self.ack_status = raw.type, raw.state, raw.ack_status
        self.seq, self.block_id, self.turn_id, self.kind = raw.seq, raw.block_id, raw.turn_id, raw.kind
        self.link_gen, self.route = raw.link_gen, raw.route
        self.capnp = ctypes.string_at(raw.capnp, raw.capnp_len) if raw.capnp and raw.capnp_len else b""
        self.session_id, self.cmd_id = bytes(raw.session_id), bytes(raw.cmd_id)
        self.result_id = bytes(raw.result_id)


class Engine:
    """A libborg_client handle plus the host-side transport loop the sans-IO engine asks for."""

    def __init__(self, lib, db, identity_private, psk, *, server_public=None, pairing=None, route,
                 dial, platform=PLATFORM_TUI, name="borg-e2e/1", device_name=None):
        self.lib, self.dial_route, self.route = lib, dial, route
        self.transport, self.gen, self.events = None, 0, []
        ident, key = ctypes.create_string_buffer(identity_private), ctypes.create_string_buffer(psk)
        self._keep = [db.encode(), ident, key, name.encode()]
        cfg = Config()
        cfg.db_path = self._keep[0]
        cfg.identity_private = ctypes.cast(ident, ctypes.c_char_p)
        cfg.identity_private_len = len(identity_private)
        cfg.psk = ctypes.cast(key, ctypes.c_char_p)
        cfg.client_version = self._keep[3]
        cfg.device_name = device_name
        cfg.platform = platform
        cfg.backoff_base_ms, cfg.backoff_max_ms, cfg.connect_timeout_ms = 200, 600, 5000
        if server_public is not None:
            self._keep.append(server_public)
            cfg.server_identity_public, cfg.server_identity_public_len = server_public, len(server_public)
        handle = ctypes.c_void_p()
        t0 = time.perf_counter()
        if pairing is None:
            rc = lib.borg_client_new(ctypes.byref(cfg), ctypes.byref(handle))
        else:
            rc = lib.borg_client_new_pairing(ctypes.byref(cfg), pairing[0], pairing[1], ctypes.byref(handle))
        self.open_ms = (time.perf_counter() - t0) * 1000
        if rc != OK:
            raise RuntimeError(f"borg_client_new: {lib.borg_client_strerror(rc).decode()}")
        self.c = handle
        self.txbuf = ctypes.create_string_buffer(MAX_UNIT)
        self.dial_started = None
        self.ready_ms = None

    # -- lifecycle
    def start(self):
        self.lib.borg_client_set_route(self.c, self.route, 1)
        self.lib.borg_client_start(self.c, now_ms())

    def close(self):
        if self.c:
            self.lib.borg_client_stop(self.c, now_ms())
            self.pump()
            self._drop()
            self.lib.borg_client_free(self.c)
            self.c = None

    def _drop(self):
        if self.transport is not None:
            self.transport.close()
            self.transport = None

    def _fail(self):
        self._drop()
        self.lib.borg_client_transport_failed(self.c, self.gen, TRANSPORT_IO, now_ms())

    def _dial(self, gen):
        self._drop()
        self.gen = gen
        self.dial_started = time.perf_counter()
        try:
            self.transport = self.dial_route(self)
        except (OSError, ConnectionError, ssl.SSLError):
            self.lib.borg_client_transport_failed(self.c, gen, TRANSPORT_IO, now_ms())
            return
        self.lib.borg_client_transport_connected(self.c, gen, now_ms())

    # -- the host loop
    def pump(self):
        raw = RawEvent()
        while self.lib.borg_client_poll_event(self.c, ctypes.byref(raw)) == OK:
            ev = Event(raw)
            if ev.type == EV_DIAL:
                self._dial(ev.link_gen)
            elif ev.type == EV_CLOSE_TRANSPORT:
                self._drop()
            else:
                self.events.append(ev)
        if self.transport is not None:
            n = ctypes.c_size_t()
            try:
                while self.lib.borg_client_poll_transmit(self.c, now_ms(), self.txbuf, MAX_UNIT, ctypes.byref(n)) == OK:
                    self.transport.send(self.txbuf.raw[:n.value])
                data = self.transport.recv()
                if data:
                    self.lib.borg_client_transport_recv(self.c, self.gen, data, len(data), now_ms())
            except (OSError, ConnectionError, ssl.SSLError):
                self._fail()
        if self.lib.borg_client_next_deadline_ms(self.c) <= now_ms():
            self.lib.borg_client_tick(self.c, now_ms())
        if self.ready_ms is None and self.ready() and self.dial_started is not None:
            self.ready_ms = (time.perf_counter() - self.dial_started) * 1000

    def ready(self):
        return self.lib.borg_client_ready(self.c) == 1

    def paired(self):
        return self.lib.borg_client_is_paired(self.c) == 1

    def outbox(self):
        n = ctypes.c_uint32()
        self.lib.borg_client_outbox_count(self.c, ctypes.byref(n))
        return n.value

    def relay_headers(self):
        headers = {}
        buf, n = ctypes.create_string_buffer(8192), ctypes.c_size_t()
        if self.lib.borg_client_relay_token(self.c, buf, 8192, ctypes.byref(n)) == OK and n.value:
            headers["Authorization"] = "DPoP " + buf.raw[:n.value].rstrip(b"\0").decode()
        if self.lib.borg_client_pair_relay_ticket(self.c, buf, 8192, ctypes.byref(n)) == OK and n.value:
            headers["X-Borg-Pair-Ticket"] = buf.raw[:n.value].rstrip(b"\0").decode()
        return headers

    def has_pair_ticket(self):
        buf, n = ctypes.create_string_buffer(128), ctypes.c_size_t()
        return self.lib.borg_client_pair_relay_ticket(self.c, buf, 128, ctypes.byref(n)) == OK

    # -- waiting
    def wait(self, pred, timeout, others=()):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            for e in (self, *others):
                e.pump()
            if pred():
                return True
            fds = [e.transport for e in (self, *others) if e.transport is not None]
            select.select(fds, [], [], 0.005)
        return pred()

    def ack(self, cmd):
        for e in self.events:
            if e.type == EV_COMMAND_ACK and e.cmd_id == cmd:
                return e
        return None

    def wait_ack(self, cmd, timeout=15):
        self.wait(lambda: self.ack(cmd) is not None, timeout)
        return self.ack(cmd)

    def count(self, etype):
        return sum(1 for e in self.events if e.type == etype)

    def commits(self):
        return b"\n".join(e.capnp for e in self.events if e.type == EV_RENDER_BLOCK_COMMIT)

    def deltas(self):
        return b"\n".join(e.capnp for e in self.events if e.type == EV_RENDER_BLOCK_DELTA)

    def turn_states(self, sid):
        return [e.state for e in self.events if e.type == EV_TURN_STATE_CHANGED and e.session_id == sid]

    # -- commands
    def create_session(self, cwd, provider, model, timeout=15):
        cmd = ctypes.create_string_buffer(16)
        rc = self.lib.borg_client_create_session(self.c, cwd.encode(), b"e2e", provider.encode(),
                                                 model.encode() if model else None, None, now_ms(), cmd)
        assert rc == OK, self.lib.borg_client_strerror(rc)
        ack = self.wait_ack(cmd.raw, timeout)
        assert ack is not None and ack.ack_status == ACK_ACCEPTED, "CreateSession acked"
        return ack.result_id

    def subscribe(self, sid, timeout=15):
        before = self.count(EV_SNAPSHOT_APPLIED)
        rc = self.lib.borg_client_subscribe(self.c, sid, 1, 0, now_ms())
        assert rc == OK, self.lib.borg_client_strerror(rc)
        return self.wait(lambda: self.count(EV_SNAPSHOT_APPLIED) > before, timeout)

    def send_prompt(self, sid, text):
        cmd = ctypes.create_string_buffer(16)
        rc = self.lib.borg_client_send_prompt(self.c, sid, text.encode(), None, 0, now_ms(), cmd)
        assert rc == OK, self.lib.borg_client_strerror(rc)
        return cmd.raw

    def steer(self, sid, text):
        cmd = ctypes.create_string_buffer(16)
        rc = self.lib.borg_client_steer_turn(self.c, sid, 0, text.encode(), now_ms(), cmd)
        assert rc == OK, self.lib.borg_client_strerror(rc)
        return cmd.raw

    def wait_turn_end(self, sid, after, timeout=30, others=()):
        """Waits for a terminal TurnStateChanged beyond the first `after` state changes."""
        def done():
            states = self.turn_states(sid)[after:]
            return any(s in (TURN_COMPLETED, TURN_FAILED, TURN_CANCELLED) for s in states)
        ok = self.wait(done, timeout, others)
        return ok, self.turn_states(sid)[after:]

    # -- cold-start cache
    def cached_blocks(self, sid):
        arr, n, last = ctypes.POINTER(CachedBlock)(), ctypes.c_size_t(), ctypes.c_uint64()
        rc = self.lib.borg_client_cached_blocks(self.c, sid, ctypes.byref(arr), ctypes.byref(n), ctypes.byref(last))
        assert rc == OK, self.lib.borg_client_strerror(rc)
        return [ctypes.string_at(arr[i].block, arr[i].block_len) for i in range(n.value)], last.value

    def cached_session_ids(self):
        arr, n = ctypes.POINTER(CachedSession)(), ctypes.c_size_t()
        rc = self.lib.borg_client_cached_sessions(self.c, ctypes.byref(arr), ctypes.byref(n))
        assert rc == OK, self.lib.borg_client_strerror(rc)
        return [bytes(arr[i].session_id) for i in range(n.value)]


def new_identity(lib):
    handle = ctypes.c_void_p()
    assert lib.borg_identity_generate(SUITE_STANDARD, None, ctypes.byref(handle)) == OK
    buf, n = ctypes.create_string_buffer(512), ctypes.c_size_t()
    rc = lib.borg_identity_serialize_private(handle, buf, 512, ctypes.byref(n))
    lib.borg_identity_free(handle)
    assert rc == OK
    return buf.raw[:n.value]


def unix_dialer(path):
    def dial(engine):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            s.connect(path)
        except OSError:
            s.close()
            raise
        return StreamTransport(s)
    return dial


def direct_dialer(port):
    return lambda engine: StreamTransport(open_tls("127.0.0.1", port))


def relay_dialer(port, host_id_hex, cafile):
    return lambda engine: open_ws("127.0.0.1", port, f"/ws/client/{host_id_hex}", engine.relay_headers(), cafile)


def uuid_text(raw):
    return str(uuid.UUID(bytes=raw))


# ---------------------------------------------------------------------------------- process harness

class LiveCase(unittest.TestCase):
    lib = None

    @classmethod
    def setUpClass(cls):
        missing = [b for b in ("borgd", "borg-relay", "borg-capture") if not (BIN_DIR / b).is_file()]
        if missing or not LIB_PATH.is_file():
            raise unittest.SkipTest(f"build the release binaries first (missing {missing or LIB_PATH})")
        if LiveCase.lib is None:
            LiveCase.lib = load_lib()

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="borg-e2e-")
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.procs = []
        self.addCleanup(self._reap)
        for d in ("home", "run", "ws", "xdgcfg"):
            (self.root / d).mkdir()
        self.env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(self.root / "home"),
            "BORG_HOME": str(self.root / "home" / ".borg"),
            "CLAUDE_CONFIG_DIR": str(self.root / "home" / ".claude"),
            "CODEX_HOME": str(self.root / "home" / ".codex"),
            "XDG_RUNTIME_DIR": str(self.root / "run"),
            "XDG_CONFIG_HOME": str(self.root / "xdgcfg"),
            "XDG_DATA_HOME": str(self.root / "home" / ".local" / "share"),
            "ANTHROPIC_API_KEY": "sk-ant-api-test",
            "OPENAI_API_KEY": "sk-openai-test",
        }
        self.sock = str(self.root / "run" / "borg" / "borgd.sock")
        self.engines = []

    # -- processes
    def spawn(self, name, argv, env=None):
        log = open(self.root / f"{name}.log", "wb")  # noqa: SIM115 - closed by _reap after the process exits
        proc = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                                env=env or self.env, cwd=str(self.root), start_new_session=True)
        self.procs.append((proc, log))
        return proc

    def log_text(self, name):
        try:
            return (self.root / f"{name}.log").read_text(errors="replace")
        except FileNotFoundError:
            return ""

    def wait_log(self, name, needle, timeout=20):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            text = self.log_text(name)
            if needle in text:
                return text
            time.sleep(0.01)
        self.fail(f"{name} never logged {needle!r}:\n{self.log_text(name)[-2000:]}")

    def _reap(self):
        for e in self.engines:
            e.close()
        for proc, log in self.procs:
            if proc.poll() is None:
                try:
                    os.killpg(proc.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    proc.wait(3)
                except subprocess.TimeoutExpired:
                    pass
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
            proc.wait()
            log.close()

    def stop(self, proc, sig=signal.SIGTERM):
        os.killpg(proc.pid, sig)
        proc.wait(10)

    def start_mock(self):
        self.spawn("mock", [sys.executable, str(MOCK_SERVER), "--port", "0"])
        line = self.wait_log("mock", "\n").splitlines()[0]
        return json.loads(line)["url"]

    def borgd_args(self, mock_url, *extra):
        return [str(BIN_DIR / "borgd"), "--data-dir", str(self.root / "data"), "--config-dir", str(self.root / "cfg"),
                "--socket", self.sock, "--provider", "claude", "--model", "mock-model",
                "--provider-base", mock_url, "--workspace", str(self.root / "ws"), *extra]

    def start_borgd(self, mock_url, *extra, name="borgd"):
        proc = self.spawn(name, self.borgd_args(mock_url, *extra))
        self.wait_log(name, "listening on")
        return proc

    def borgd_cli(self, *args, timeout=20):
        r = subprocess.run([str(BIN_DIR / "borgd"), *args], env=self.env, capture_output=True, text=True,
                           timeout=timeout, stdin=subprocess.DEVNULL, check=False)
        return r

    def status(self):
        r = self.borgd_cli("status", "--socket", self.sock, "--json")
        return json.loads(r.stdout) if r.stdout.strip() else {}

    def rpc(self, method, params, timeout=10):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.settimeout(timeout)
            s.connect(self.sock)
            s.sendall((json.dumps({"id": 1, "method": method, "params": params}) + "\n").encode())
            buf = b""
            while b"\n" not in buf:
                chunk = s.recv(65536)
                if not chunk:
                    break
                buf += chunk
        return json.loads(buf.split(b"\n", 1)[0])

    # -- engines
    def local_creds(self):
        cfg = self.root / "cfg"
        return (cfg / "device.key").read_bytes(), (cfg / "psk").read_bytes(), (cfg / "host.pub").read_bytes()

    def local_engine(self, db, route=ROUTE_LOCAL_IPC, dial=None):
        device, psk, host = self.local_creds()
        e = Engine(self.lib, str(self.root / db), device, psk, server_public=host, route=route,
                   dial=dial or unix_dialer(self.sock))
        self.engines.append(e)
        return e

    def release(self, engine):
        engine.close()
        self.engines.remove(engine)


def metric(label, value):
    sys.stderr.write(f"\n    [metric] {label}: {value}\n")


def make_cert(root):
    cert, key = root / "relay-cert.pem", root / "relay-key.pem"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
                    "-keyout", str(key), "-out", str(cert), "-days", "1", "-subj", "/CN=127.0.0.1",
                    "-addext", "subjectAltName=IP:127.0.0.1"], check=True, capture_output=True, stdin=subprocess.DEVNULL)
    return cert, key


def log_port(text, marker):
    tail = text.split(marker, 1)[1]
    return int(tail.split()[0])


class RelayPairingTest(LiveCase):
    """1: borgd + borg-relay (TLS/WSS), QR-only first contact, live turn, lean flags=0 reconnect."""

    def start_relay(self):
        mock = self.start_mock()
        cert, key = make_cert(self.root)
        self.spawn("relay", [str(BIN_DIR / "borg-relay"), "--listen", "127.0.0.1:0", "--tls-cert", str(cert),
                             "--tls-key", str(key)])
        rport = log_port(self.wait_log("relay", "listening on port"), "listening on port")
        relay_url = f"wss://127.0.0.1:{rport}"
        self.start_borgd(mock, "--relay", relay_url, "--relay-ca", str(cert))
        deadline = time.monotonic() + 20
        while not self.status().get("relay_connected") and time.monotonic() < deadline:
            time.sleep(0.05)
        self.assertTrue(self.status().get("relay_connected"), "borgd registered at borg-relay")
        return relay_url, rport, cert

    def test_qr_pairing_turn_and_flags0_reconnect(self):
        relay_url, rport, cert = self.start_relay()

        r = self.borgd_cli("pair", "--socket", self.sock, "--relay", relay_url, "--json")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        uri = json.loads(r.stdout)["uri"]
        self.assertTrue(uri.startswith("borg-pair://v2/"))
        info = decode_pair_uri(uri)
        self.assertEqual(info["host_id"].hex(), self.status()["host_id"])
        self.assertEqual(self.status()["pairing_windows"], 1)

        # The phone knows only what the QR carries: host id, root key hash, PSK and relay URL.
        phone_key = new_identity(self.lib)
        rhost, rport_qr = info["relay_url"].removeprefix("wss://").rsplit(":", 1)
        self.assertEqual((rhost, int(rport_qr)), ("127.0.0.1", rport))
        dial = relay_dialer(rport, info["host_id"].hex(), str(cert))
        pairing = (info["host_id"], info["root_sha"])
        db = str(self.root / "phone.db")
        phone = Engine(self.lib, db, phone_key, info["psk"], pairing=pairing, route=ROUTE_THIN_RELAY, dial=dial,
                       platform=PLATFORM_IOS)
        self.engines.append(phone)
        self.assertFalse(phone.paired())
        self.assertTrue(phone.has_pair_ticket(), "unpaired engine presents X-Borg-Pair-Ticket")
        phone.start()
        self.assertTrue(phone.wait(phone.ready, 30), "Hello -> Welcome through borg-relay after pairing")
        self.assertTrue(phone.paired(), "BORG_HS_FLAG_PAIRING adopted the root-verified host identity")
        self.assertTrue(phone.wait(lambda: phone.count(EV_WELCOME) == 1, 5), "one Welcome")
        st = self.status()
        self.assertEqual((st["devices"], st["pairing_windows"]), (2, 0), "device persisted, window consumed")
        metric("relay pairing handshake -> Welcome (ms)", round(phone.ready_ms or -1, 1))

        sid = phone.create_session(str(self.root / "ws"), "claude", "mock-model")
        self.assertTrue(phone.subscribe(sid))
        cmd = phone.send_prompt(sid, "hello over the relay")
        ack = phone.wait_ack(cmd)
        self.assertIsNotNone(ack)
        self.assertEqual(ack.ack_status, ACK_ACCEPTED)
        ok, states = phone.wait_turn_end(sid, 0)
        self.assertTrue(ok and TURN_COMPLETED in states, f"turn completed through the relay ({states})")
        phone.wait(lambda: ANTHROPIC_REPLY in phone.commits(), 5)
        self.assertIn(ANTHROPIC_REPLY, phone.commits(), "RenderBlockCommit over borgd -> relay -> client")
        self.assertGreaterEqual(phone.count(EV_RENDER_BLOCK_DELTA), 3, "live RenderBlockDelta stream")
        self.release(phone)

        # Restart on the same cache without the QR (no ticket, no pairing window): only the lean
        # flags=0 handshake can succeed.
        reopened = []
        for _ in range(3):
            t0 = time.perf_counter()
            e = Engine(self.lib, db, phone_key, info["psk"], pairing=pairing, route=ROUTE_THIN_RELAY, dial=dial,
                       platform=PLATFORM_IOS)
            ids = e.cached_session_ids()
            blocks, last = e.cached_blocks(sid)
            reopened.append((time.perf_counter() - t0) * 1000)
            self.assertEqual(ids, [sid])
            self.assertIn(ANTHROPIC_REPLY, b"".join(blocks), "cached blocks reload from SQLite")
            self.assertGreater(last, 0)
            self.assertTrue(e.paired() and not e.has_pair_ticket(), "cache opens paired; no pairing ticket")
            if len(reopened) < 3:
                e.close()
        cold = min(reopened)
        metric("cold-start SQLite reload, relay phone (ms, best of 3)", f"{cold:.3f} {[round(x, 3) for x in reopened]}")
        self.assertLess(cold, 100.0, "cold-start SQLite reload under 100 ms")
        self.engines.append(e)
        e.start()
        self.assertTrue(e.wait(e.ready, 30), "paired reconnect with flags=0 through borg-relay")
        self.assertEqual(self.status()["pairing_windows"], 0)
        metric("relay flags=0 reconnect -> Welcome (ms)", round(e.ready_ms or -1, 1))
        cmd2 = e.send_prompt(sid, "and once more")
        ack2 = e.wait_ack(cmd2)
        self.assertTrue(ack2 is not None and ack2.ack_status == ACK_ACCEPTED)
        ok, states = e.wait_turn_end(sid, 0)
        self.assertTrue(ok and TURN_COMPLETED in states, f"second turn after reconnect ({states})")

    def test_session_guests_over_wss(self):
        (self.root / "cfg").mkdir()
        (self.root / "cfg" / "agent.toml").write_text('permission_mode = "auto"\n')
        relay, port, cert = self.start_relay()
        host = self.local_engine("owner.db")
        host.start()
        self.assertTrue(host.wait(host.ready, 10))
        shared = host.create_session(str(self.root / "ws"), "claude", "mock-model")
        private = host.create_session(str(self.root / "ws"), "openai", "mock-model")
        self.assertTrue(host.subscribe(shared))
        params = {"session_id": uuid_text(shared)}

        def invite(**opts):
            result = self.rpc("share.create", {**params, **opts})["result"]
            origin, fragment = result["url"].split("#")
            self.assertEqual(origin, f"https://127.0.0.1:{port}/join/")
            fields = urllib.parse.parse_qs(fragment)
            self.assertEqual((fields["v"], fields["session"], fields["mode"]),
                             (["1"], [uuid_text(shared)], [opts.get("mode", "view")]))
            info = decode_pair_uri(fields["invite"][0])
            self.assertEqual((info["relay_url"], info["expires_ms"]), (relay, result["expires_ms"]))
            return info

        def guest(info, name, key):
            e = Engine(self.lib, str(self.root / f"{name}.db"), key, info["psk"],
                       pairing=(info["host_id"], info["root_sha"]), route=ROUTE_THIN_RELAY,
                       dial=relay_dialer(port, info["host_id"].hex(), str(cert)),
                       name="borg-guest/1", device_name=name.encode())
            self.engines.append(e)
            self.assertEqual(self.lib.borg_client_set_recovery_policy(e.c, 1), OK)  # wantSnapshot even on reconnect
            e.start()
            return e

        # Both outstanding invites work, independently of creation order and durable devices.
        view, chat = invite(), invite(mode="chat")
        key = new_identity(self.lib)
        alice = guest(view, "Alice", new_identity(self.lib))
        bob = guest(chat, "Bob", key)
        for e in (alice, bob):
            self.assertTrue(e.wait(lambda: e.count(EV_SESSION_SUMMARY) == 1, 10))
            self.assertTrue(e.subscribe(shared))
            self.assertEqual(e.cached_session_ids(), [shared])
        self.assertEqual(self.status()["devices"], 1)
        self.assertEqual(self.status()["pairing_windows"], 0)
        self.assertEqual(alice.wait_ack(alice.send_prompt(shared, "view only")).ack_status, ACK_REJECTED)
        self.assertEqual(bob.wait_ack(bob.send_prompt(private, "wrong room")).ack_status, ACK_REJECTED)
        cmd = ctypes.create_string_buffer(16)
        self.assertEqual(self.lib.borg_client_send_prompt(bob.c, shared, b"upload", b"x" * 32, 1, now_ms(), cmd), OK)
        self.assertEqual(bob.wait_ack(cmd.raw).ack_status, ACK_REJECTED)
        self.assertEqual(self.lib.borg_client_subscribe(alice.c, private, 1, 0, now_ms()), OK)
        host.send_prompt(private, "private-text [[mock:tools]]")
        self.assertTrue(host.wait(lambda: host.count(EV_APPROVAL_REQUESTED) == 1, 10))
        self.assertEqual(bob.wait_ack(bob.send_prompt(shared, "hello [[mock:thinking]]")).ack_status, ACK_ACCEPTED)
        for e in (host, alice, bob):
            self.assertTrue(e.wait(lambda: ANTHROPIC_REPLY in e.commits(), 10))
            self.assertIn(b"[Guest: Bob] hello", e.commits())
        self.assertIn(b"The user wants", host.commits())
        for e in (alice, bob):
            self.assertTrue(e.wait(lambda: TURN_COMPLETED in e.turn_states(shared), 5))
            self.assertEqual(e.count(EV_APPROVAL_REQUESTED), 0)
            data = b"".join(ev.capnp for ev in e.events)
            for hidden in (private, b"private-text", b"The user wants", b"mock-model", str(self.root).encode()):
                self.assertNotIn(hidden, data)
            seq = [ev.seq for ev in e.events if ev.type in (EV_RENDER_BLOCK_DELTA, EV_RENDER_BLOCK_COMMIT)]
            self.assertEqual(seq, list(range(seq[0], seq[-1] + 1)))

        self.release(bob)
        before = len(host.turn_states(shared))
        host.send_prompt(shared, "while offline [[mock:thinking]]")
        self.assertTrue(host.wait_turn_end(shared, before)[0])
        bob = guest(chat, "Bob", key)
        self.assertFalse(bob.has_pair_ticket())
        self.assertTrue(bob.wait(lambda: bob.count(EV_SNAPSHOT_APPLIED) > 0, 10))
        self.assertEqual(bob.count(EV_APPROVAL_REQUESTED), 0)
        blocks = b"".join(bob.cached_blocks(shared)[0])
        self.assertIn(ANTHROPIC_REPLY, blocks)
        self.assertIn(b"while offline", blocks)
        self.assertNotIn(b"The user wants", blocks)
        unused = invite()
        self.assertTrue(self.rpc("share.stop", params)["result"]["ok"])
        self.assertTrue(alice.wait(lambda: not alice.ready() and not bob.ready(), 5, (bob,)))
        late = guest(unused, "Late", new_identity(self.lib))
        self.assertFalse(late.wait(late.ready, 1))
        self.assertTrue(host.ready())


class AcpSteerTest(LiveCase):
    """2: Gemini ACP steer through real borgd + mock_acp.py: the CANCELED step is never replayed."""

    def test_shared_agy_isolates_concurrent_chats(self):
        # Exercise the default agy path, not --acp-cmd (which may be single-session).
        record = self.root / "shared.ndjson"
        (self.root / "agy").symlink_to(MOCK_ACP)
        self.env.update(PATH=f"{self.root}:{self.env['PATH']}", MOCK_ACP_RECORD=str(record))
        self.start_borgd(self.start_mock(), "--no-self-update")
        c = self.local_engine("shared.db")
        c.start()
        self.assertTrue(c.wait(c.ready, 15))
        other = self.root / "other"
        other.mkdir()
        first, second = [c.create_session(str(path), "gemini", "") for path in (self.root / "ws", other)]
        for sid in (first, second):
            self.assertTrue(c.subscribe(sid))

        def deltas(sid):
            return b"".join(e.capnp for e in c.events if e.type == EV_RENDER_BLOCK_DELTA and e.session_id == sid)

        c.send_prompt(first, "[[mock:cancel-omit-history]] check the workspace")
        c.send_prompt(second, "blueberry")
        self.assertTrue(c.wait(lambda: b"green." in deltas(first) and TURN_COMPLETED in c.turn_states(second), 15))
        self.assertNotIn(TURN_COMPLETED, c.turn_states(first))
        c.steer(first, "cranberry")
        self.assertTrue(c.wait(lambda: TURN_COMPLETED in c.turn_states(first), 15))
        self.assertIn(b"blueberry", deltas(second))
        self.assertNotIn(b"blueberry", deltas(first))
        self.assertIn(b"cranberry", deltas(first))
        self.assertNotIn(b"cranberry", deltas(second))
        self.assertNotIn(b"green.", deltas(second))

        frames = [json.loads(line) for line in record.read_text().splitlines()]
        msgs = [f["msg"] for f in frames if f["dir"] == "in"]
        self.assertEqual(sum(m.get("method") == "initialize" for m in msgs), 1)
        setups = [m["params"] for m in msgs if m.get("method") == "session/new"]
        self.assertCountEqual([p["cwd"] for p in setups], [str(self.root / "ws"), str(other)])
        bridges = [e["value"] for p in setups for s in p["mcpServers"] for e in s["env"]
                   if e["name"] == "BORG_AGENT_MCP_SESSION"]
        self.assertEqual(len(set(bridges)), 2)

    def test_steer_omits_canceled_step(self):
        sys.path.insert(0, str(MOCK_ACP.parent))
        try:
            import mock_acp
        finally:
            sys.path.remove(str(MOCK_ACP.parent))
        omitted = mock_acp.STEER_STEP_TEXT
        mock = self.start_mock()
        record = self.root / "acp.ndjson"
        self.start_borgd(mock, "--acp-cmd",
                         f"{sys.executable} {MOCK_ACP} acp --scenario cancel-omit-history --record {record}")
        c = self.local_engine("client.db")
        c.start()
        self.assertTrue(c.wait(c.ready, 15))
        sid = c.create_session(str(self.root / "ws"), "gemini", "")
        self.assertTrue(c.subscribe(sid))
        first = c.send_prompt(sid, "check the workspace")
        self.assertTrue(c.wait(lambda: b"green." in c.deltas(), 20), "in-flight ACP step streams")
        self.assertEqual(c.ack(first).ack_status, ACK_ACCEPTED)
        steer = c.steer(sid, "focus on the tests")
        ack = c.wait_ack(steer)
        self.assertTrue(ack is not None and ack.ack_status == ACK_ACCEPTED, "SteerTurn accepted mid-turn")
        reply = b"Mock Antigravity reply to: focus on the tests"
        self.assertTrue(c.wait(lambda: reply in c.commits(), 30), "agent answered the steer")
        ok, states = c.wait_turn_end(sid, 0)
        self.assertTrue(ok, f"turn ended ({states})")
        self.assertEqual(c.commits().count(omitted.strip().encode()), 1, "CANCELED step shown once, never replayed")

        frames = [json.loads(line) for line in record.read_text().splitlines() if line.strip()]
        prompts = [f["msg"] for f in frames if f["dir"] == "in" and f["msg"].get("method") == "session/prompt"]
        self.assertGreaterEqual(len(prompts), 2)
        steer_text = "".join(b.get("text", "") for b in prompts[1]["params"]["prompt"] if isinstance(b, dict))
        shown = mock_acp.CONTINUITY.search(steer_text)
        self.assertIsNotNone(shown, "steer prompt carries <already-shown-assistant-reply>")
        self.assertEqual(shown.group(1).strip(), omitted.strip(), "continuity holds exactly the omitted reply")
        chunks_after = []
        seen_steer = False
        for f in frames:
            m = f["msg"]
            if f["dir"] == "in" and m.get("method") == "session/prompt":
                seen_steer = m is prompts[1] or seen_steer
                continue
            if seen_steer and f["dir"] == "out" and m.get("method") == "session/update":
                upd = m["params"]["update"]
                if upd.get("sessionUpdate") == "agent_message_chunk":
                    chunks_after.append(upd["content"].get("text", ""))
        self.assertNotIn(omitted.strip(), "".join(chunks_after), "agent did not repeat the canceled step")

    def test_agent_mcp_nonblocking_and_cancel(self):
        """`borg __agent-mcp` must not block subsequent calls or ignore notifications/cancelled."""
        import threading

        sock_path = str(self.root / "mock-mcp.sock")
        call1_eof = threading.Event()
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(sock_path)
        srv.listen(8)

        def handle(conn):
            try:
                buf = b""
                while b"\n" not in buf:
                    chunk = conn.recv(65536)
                    if not chunk:
                        return
                    buf += chunk
                req = json.loads(buf.split(b"\n", 1)[0])
                if req["method"] == "agent_mcp.tools":
                    reply = {"id": req["id"], "result": {"tools": [
                        {"name": "runtime_exec", "description": "run", "inputSchema": {"type": "object"}},
                        {"name": "send_user_message", "description": "say", "inputSchema": {"type": "object"}},
                    ]}}
                    conn.sendall((json.dumps(reply) + "\n").encode())
                    return
                if req["params"]["name"] == "runtime_exec":
                    conn.settimeout(5.0)
                    if conn.recv(16) == b"":
                        call1_eof.set()
                    return
                reply = {"id": req["id"], "result": {"content": "sent ok", "is_error": False}}
                conn.sendall((json.dumps(reply) + "\n").encode())
            finally:
                conn.close()

        def accept_loop():
            while True:
                try:
                    c, _ = srv.accept()
                    threading.Thread(target=handle, args=(c,), daemon=True).start()
                except OSError:
                    break

        threading.Thread(target=accept_loop, daemon=True).start()
        env = os.environ.copy()
        env["BORG_AGENT_MCP_SOCKET"] = sock_path
        env["BORG_AGENT_MCP_SESSION"] = "sess-cancel"
        proc = subprocess.Popen(
            [str(BIN_DIR / "borg"), "__agent-mcp"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env,
        )
        try:
            def send(obj):
                proc.stdin.write((json.dumps(obj) + "\n").encode())
                proc.stdin.flush()

            send({"jsonrpc": "2.0", "id": 10, "method": "initialize", "params": {}})
            self.assertIn("result", json.loads(proc.stdout.readline()))

            send({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                  "params": {"name": "runtime_exec", "arguments": {"code": "wait"}}})
            time.sleep(0.05)

            t0 = time.monotonic()
            send({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                  "params": {"name": "send_user_message", "arguments": {"message": "hi"}}})
            r2 = json.loads(proc.stdout.readline())
            self.assertEqual(r2["id"], 2)
            self.assertLess(time.monotonic() - t0, 1.0)

            send({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}})
            self.assertTrue(call1_eof.wait(1.0), "cancelled MCP call must close its borgd RPC socket")

            send({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                  "params": {"name": "send_user_message", "arguments": {"message": "after"}}})
            r3 = json.loads(proc.stdout.readline())
            self.assertEqual(r3["id"], 3)
        finally:
            proc.stdin.close()
            proc.wait(timeout=5)
            proc.stdout.close()
            proc.stderr.close()
            srv.close()


class CaptureDeliveryTest(LiveCase):
    """3: the compiled borg-capture against the live borgd.sock: dry run, delivery, dedup, cancel."""

    def capture(self, *args, env=None, timeout=30):
        return subprocess.run([str(BIN_DIR / "borg-capture"), *args], env=env or self.cap_env, capture_output=True,
                              text=True, timeout=timeout, cwd=str(self.root / "ws"), stdin=subprocess.DEVNULL,
                              check=False)

    def test_capture_delivers_idempotently_and_cancels(self):
        mock = self.start_mock()
        self.start_borgd(mock)
        c = self.local_engine("client.db")
        c.start()
        self.assertTrue(c.wait(c.ready, 15))
        sid = c.create_session(str(self.root / "ws"), "claude", "mock-model")
        self.assertTrue(c.subscribe(sid))
        shots = self.root / "shots"
        cfg = self.root / "xdgcfg" / "borg" / "v2"
        cfg.mkdir(parents=True)
        # agent.toml [capture] supplies the tool, directory and quiet UI; the environment and flags
        # layer over it.
        (cfg / "agent.toml").write_text(
            "[capture]\n"
            "screenshot_command = \"printf 'PNGDATA' > {output}\"\n"
            f"screenshot_dir = \"{shots}\"\n"
            "mode = \"still\"\nhold_button = \"none\"\nhud = false\ndictation = false\n"
            "sounds = true\nnotifications = true\n")
        self.cap_env = dict(self.env, BORG_CAPTURE_SOUNDS="0", BORG_CAPTURE_NOTIFICATIONS="0")
        sid_text = uuid_text(sid)
        turns_before = self.status()["turns_completed"]

        dry = self.capture("--dry-run", "--json", "--session", sid_text, "--note", "dry run note")
        self.assertEqual(dry.returncode, 0, dry.stdout + dry.stderr)
        out = json.loads(dry.stdout)
        self.assertTrue(out["dry_run"])
        self.assertEqual(out["mode"], "still", "mode from editor.toml")
        self.assertEqual((out["target"] or {}).get("session_id"), sid_text)
        self.assertEqual(len(out["attachments"]), 1)
        shot = Path(out["attachments"][0])
        self.assertEqual(shot.parent, shots, "screenshot_dir from editor.toml")
        self.assertEqual(shot.read_bytes(), b"PNGDATA", "screenshot_command from editor.toml")
        time.sleep(0.3)
        c.pump()
        self.assertEqual(self.status()["turns_completed"], turns_before, "dry run delivers nothing")

        states_before = len(c.turn_states(sid))
        real = self.capture("--json", "--session", sid_text, "--note", "capture note for borgd", "--delivery", "queue")
        self.assertEqual(real.returncode, 0, real.stdout + real.stderr)
        delivered = json.loads(real.stdout)
        message_id = delivered.get("message_id")
        self.assertTrue(message_id, f"delivery reports its message_id: {real.stdout}")
        ok, states = c.wait_turn_end(sid, states_before)
        self.assertTrue(ok and TURN_COMPLETED in states, f"borgd ran the captured prompt ({states})")
        listed = self.rpc("sessions.list", {"live": True})["result"]
        self.assertIn(sid_text, [s["session_id"] for s in listed], "sessions.list reflects the session")
        turns_after = self.status()["turns_completed"]
        self.assertEqual(turns_after, turns_before + 1)

        replay = self.rpc("session.prompt", {"session_id": sid_text, "message_id": message_id,
                                             "text": "capture note for borgd", "attachments": [], "delivery": "queue"})
        self.assertTrue(replay["result"]["ok"] and replay["result"]["duplicate"], f"message_id dedup: {replay}")
        time.sleep(0.5)
        c.pump()
        self.assertEqual(self.status()["turns_completed"], turns_after, "a replayed message_id starts no turn")

        # Cancel mid-capture. The environment overrides editor.toml's tool with a slow one.
        slow_env = dict(self.cap_env, BORG_CAPTURE_SCREENSHOT_COMMAND="sleep 30; printf X > {output}")
        before_files = set(shots.iterdir())
        slow = self.spawn("capture-slow", [str(BIN_DIR / "borg-capture"), "--session", sid_text, "--note", "never"],
                          env=slow_env)
        deadline = time.monotonic() + 15
        phase = ""
        while time.monotonic() < deadline:
            st = json.loads(self.capture("status", "--json", env=slow_env).stdout)
            self.assertEqual(st["screenshot_dir"], str(shots), "status reports the editor.toml config")
            phase = (st["active"] or {}).get("phase", "")
            if phase == "capturing_still":
                break
            time.sleep(0.05)
        self.assertEqual(phase, "capturing_still", "status reports the running capture")
        cancel = self.capture("cancel", "--json", env=slow_env)
        self.assertEqual(cancel.returncode, 0, cancel.stdout + cancel.stderr)
        reply = json.loads(cancel.stdout)
        self.assertEqual((reply.get("phase"), reply.get("action")), ("capturing_still", "cancelling"))
        slow.wait(10)
        self.assertEqual(set(shots.iterdir()), before_files, "cancelled capture left no screenshot")
        time.sleep(0.3)
        self.assertEqual(self.status()["turns_completed"], turns_after, "cancelled capture delivered nothing")


class SigkillRecoveryTest(LiveCase):
    """4: SIGKILL borgd after a turn, queue offline, restart on the same dirs, replay the outbox."""

    def test_sigkill_offline_outbox_replay(self):
        mock = self.start_mock()
        borgd = self.start_borgd(mock)
        c = self.local_engine("client.db")
        c.start()
        self.assertTrue(c.wait(c.ready, 15))
        sid = c.create_session(str(self.root / "ws"), "claude", "mock-model")
        self.assertTrue(c.subscribe(sid))
        cmd1 = c.send_prompt(sid, "turn one before the crash")
        self.assertEqual(c.wait_ack(cmd1).ack_status, ACK_ACCEPTED)
        ok, states = c.wait_turn_end(sid, 0)
        self.assertTrue(ok and TURN_COMPLETED in states, f"turn 1 ({states})")
        c.wait(lambda: ANTHROPIC_REPLY in c.commits(), 5)
        turn1_blocks, _ = c.cached_blocks(sid)

        borgd.send_signal(signal.SIGKILL)
        borgd.wait(10)
        self.assertTrue(c.wait(lambda: not c.ready(), 15), "client noticed the dead daemon")
        cmd2 = c.send_prompt(sid, "turn two queued while borgd was dead")
        self.assertEqual(c.outbox(), 1, "SendPrompt parked in the SQLite outbox")
        self.release(c)
        c2 = self.local_engine("client.db")
        self.assertEqual(c2.outbox(), 1, "outbox survives an engine restart")

        self.start_borgd(mock, name="borgd2")
        doctor = self.borgd_cli("doctor", "--socket", self.sock, "--data-dir", str(self.root / "data"),
                                "--config-dir", str(self.root / "cfg"), "--json")
        report = json.loads(doctor.stdout)
        self.assertTrue(report["ok"], doctor.stdout)
        checks = {ch["name"]: ch["ok"] for ch in report["checks"]}
        self.assertTrue(checks.get("borgd socket") and checks.get("host identity") and checks.get("data dir"))
        self.assertEqual(self.status()["sessions"], 1, "session recovered from the SQLite WAL store")

        c2.start()
        ack = c2.wait_ack(cmd2, 30)
        self.assertIsNotNone(ack, "outbox replayed after reconnect")
        self.assertEqual(ack.ack_status, ACK_ACCEPTED)
        self.assertTrue(c2.wait(lambda: c2.outbox() == 0, 10), "CommandAck retired the outbox entry")
        ok, states = c2.wait_turn_end(sid, 0)
        self.assertTrue(ok and TURN_COMPLETED in states, f"turn 2 after restart ({states})")
        self.assertTrue(c2.wait(lambda: b"".join(c2.cached_blocks(sid)[0]).count(ANTHROPIC_REPLY) >= 2, 10))
        blocks, _ = c2.cached_blocks(sid)
        joined = b"".join(blocks)
        self.assertEqual(joined.count(ANTHROPIC_REPLY), 2, "turn 1 and turn 2 replies both intact")
        self.assertGreater(len(blocks), len(turn1_blocks), "turn 2 appended to the recovered journal")
        for b in turn1_blocks:
            self.assertIn(b, blocks, "every turn 1 block survived the crash byte-for-byte")


class DirectTlsConcurrencyTest(LiveCase):
    """5: four concurrent engines on the direct TLS 1.3 listener, latency and footprint gates."""

    def test_four_clients_direct_tls(self):
        mock = self.start_mock()
        self.start_borgd(mock, "--listen", "127.0.0.1:0", "--ephemeral-tls")
        port = log_port(self.wait_log("borgd", "listener on port"), "listener on port")

        # Bare TLS probe that hangs up immediately BEFORE concurrent clients dial (regression guard
        # against flush_peer/poll_fds stalling subsequent direct TLS peers for ~15s until Ping).
        probe = subprocess.run(["openssl", "s_client", "-connect", f"127.0.0.1:{port}", "-groups", "X25519MLKEM768",
                                "-tls1_3", "-brief"], input="", capture_output=True, text=True, timeout=20, check=False)
        self.assertIn("X25519MLKEM768", probe.stdout + probe.stderr, "listener negotiates X25519MLKEM768")
        self.assertIn("TLSv1.3", probe.stdout + probe.stderr)

        engines = [self.local_engine(f"client{i}.db", route=ROUTE_DIRECT_LAN, dial=direct_dialer(port))
                   for i in range(4)]
        lead, rest = engines[0], engines[1:]
        for e in engines:
            e.start()
        self.assertTrue(lead.wait(lambda: all(e.ready() for e in engines), 30, rest), "all four online")
        latencies = [round(e.ready_ms, 1) for e in engines]
        metric("direct TLS 1.3 X25519MLKEM768 + hybrid PQC handshake -> Welcome (ms)", latencies)
        self.assertEqual(self.status()["clients"], 4)

        sids = [e.create_session(str(self.root / "ws"), "claude", "mock-model") for e in engines]
        for e, sid in zip(engines, sids):
            self.assertTrue(e.subscribe(sid))
        t0 = time.perf_counter()
        cmds = [e.send_prompt(sid, f"parallel prompt {i}") for i, (e, sid) in enumerate(zip(engines, sids))]
        done = lambda: all(any(s == TURN_COMPLETED for s in e.turn_states(sid)) for e, sid in zip(engines, sids))
        self.assertTrue(lead.wait(done, 60, rest), "four parallel turns completed without deadlock")
        wall = (time.perf_counter() - t0) * 1000
        metric("4 parallel turns wall time (ms)", round(wall, 1))
        self.assertLess(wall, 10000, "no peer starved while the others streamed")
        for e, sid, cmd in zip(engines, sids, cmds):
            self.assertEqual(e.ack(cmd).ack_status, ACK_ACCEPTED)
            self.assertIn(ANTHROPIC_REPLY, e.commits())
            self.assertGreaterEqual(e.count(EV_RENDER_BLOCK_DELTA), 3)
            self.assertEqual(e.count(11), 0, "no ResyncRequired: no dropped frames")
            self.assertEqual(e.lib.borg_client_link_state(e.c), LINK_ONLINE)

        cached = len(lead.cached_blocks(sids[0])[0])
        for e in list(engines):
            self.release(e)
        device, psk, host = self.local_creds()
        reloads = []
        for _ in range(3):
            t0 = time.perf_counter()
            e = Engine(self.lib, str(self.root / "client0.db"), device, psk, server_public=host,
                       route=ROUTE_DIRECT_LAN, dial=direct_dialer(port))
            ids = e.cached_session_ids()
            blocks, _ = e.cached_blocks(sids[0])
            reloads.append((time.perf_counter() - t0) * 1000)
            e.close()
            self.assertIn(sids[0], ids)
            self.assertEqual(len(blocks), cached)
        metric("cold-start SQLite reload (ms, best of 3)", f"{min(reloads):.3f} {[round(x, 3) for x in reloads]}")
        self.assertLess(min(reloads), 100.0, "cold-start SQLite reload under 100 ms")

        sizes = {b: (BIN_DIR / b).stat().st_size for b in BINARIES if (BIN_DIR / b).is_file()}
        metric("release binary sizes (bytes)", sizes)
        self.assertEqual(sorted(sizes), sorted(BINARIES), f"all release binaries present in {BIN_DIR}")
        for name, size in sizes.items():
            self.assertLess(size, MAX_BINARY_BYTES, f"{name} under 12 MB")


class BorgTuiPtyTest(LiveCase):
    """6: live compiled `borg` CLI/TUI inside a real PTY against live `borgd` + idle quiescence."""

    def test_live_tui_pty_turn_and_idle_quiescence(self):
        mock = self.start_mock()
        xdg_rt = self.root / "xdg_rt"
        xdg_cfg = self.root / "xdg_cfg"
        xdg_data = self.root / "xdg_data"
        for d in (xdg_rt, xdg_cfg, xdg_data):
            d.mkdir(parents=True, exist_ok=True)
        tui_env = dict(
            self.env,
            XDG_RUNTIME_DIR=str(xdg_rt),
            XDG_CONFIG_HOME=str(xdg_cfg),
            XDG_DATA_HOME=str(xdg_data),
            TERM="xterm-256color",
        )
        sock = str(xdg_rt / "borg" / "borgd.sock")

        stopped = subprocess.run([str(BIN_DIR / "borg"), "status"], env=tui_env, capture_output=True, text=True,
                                 stdin=subprocess.DEVNULL, timeout=10, check=False)
        self.assertNotEqual(stopped.returncode, 0, "borg status reports non-zero before borgd starts")

        self.spawn("borgd_tui", [
            str(BIN_DIR / "borgd"),
            "--provider", "claude", "--model", "mock-model",
            "--provider-base", mock, "--workspace", str(self.root / "ws"),
        ], env=tui_env)
        self.wait_log("borgd_tui", "listening on")

        running = subprocess.run([str(BIN_DIR / "borg"), "status"], env=tui_env, capture_output=True, text=True,
                                 stdin=subprocess.DEVNULL, timeout=10, check=False)
        self.assertEqual(running.returncode, 0, running.stdout + running.stderr)

        doc = subprocess.run([str(BIN_DIR / "borg"), "doctor", "--json"], env=tui_env, capture_output=True, text=True,
                             stdin=subprocess.DEVNULL, timeout=10, check=False)
        self.assertEqual(doc.returncode, 0, doc.stdout + doc.stderr)
        self.assertTrue(json.loads(doc.stdout)["ok"], doc.stdout)

        pair = subprocess.run([str(BIN_DIR / "borgd"), "pair", "--socket", sock, "--json"], env=tui_env,
                              capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=10, check=False)
        self.assertEqual(pair.returncode, 0, pair.stdout + pair.stderr)
        uri = json.loads(pair.stdout)["uri"]
        dec = subprocess.run([str(BIN_DIR / "borg"), "pair", "--decode", uri, "--json"], env=tui_env,
                             capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=10, check=False)
        self.assertEqual(dec.returncode, 0, dec.stdout + dec.stderr)
        dec_json = json.loads(dec.stdout)
        self.assertEqual(dec_json["version"], 2)
        self.assertTrue(dec_json["psk_wiped"])

        self._run_pty_turn(
            [str(BIN_DIR / "borg"), "hello from live pty"],
            tui_env, str(self.root / "ws"), "live borg TUI PTY",
        )

        st = subprocess.run([str(BIN_DIR / "borgd"), "status", "--socket", sock, "--json"], env=tui_env,
                            capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=10, check=False)
        self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
        st_json = json.loads(st.stdout)
        self.assertEqual(st_json["turns_completed"], 1)

    def _run_pty_turn(self, argv, env, cwd, label):
        master_fd, slave_fd = pty.openpty()
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        tui = subprocess.Popen(
            argv, env=env, cwd=cwd,
            stdin=slave_fd, stdout=slave_fd, stderr=slave_fd,
            close_fds=True, start_new_session=True,
        )
        os.close(slave_fd)
        self.procs.append((tui, open(os.devnull, "rb")))
        try:
            captured = bytearray()
            t0 = time.perf_counter()
            deadline = t0 + 15.0
            while time.perf_counter() < deadline:
                if select.select([master_fd], [], [], 0.05)[0]:
                    try:
                        chunk = os.read(master_fd, 65536)
                    except OSError:
                        break
                    if not chunk:
                        break
                    captured.extend(chunk)
                if all(w in captured for w in (b"Hello", b"Borg", b"mock", b"provider.", b"deterministic.")):
                    break
            reply_ms = (time.perf_counter() - t0) * 1000
            for w in (b"Hello", b"Borg", b"mock", b"provider.", b"deterministic."):
                self.assertIn(w, captured, f"{label}: live PTY rendered mock reply token {w!r}")
            metric(f"{label} launch -> reply rendered (ms)", round(reply_ms, 1))

            settle_end = time.perf_counter() + 0.2
            while time.perf_counter() < settle_end:
                if select.select([master_fd], [], [], 0.02)[0]:
                    try:
                        chunk = os.read(master_fd, 65536)
                    except OSError:
                        break
                    if not chunk:
                        break
                    captured.extend(chunk)

            idle_bytes = bytearray()
            quiet_end = time.perf_counter() + 0.35
            while time.perf_counter() < quiet_end:
                if select.select([master_fd], [], [], 0.05)[0]:
                    try:
                        chunk = os.read(master_fd, 65536)
                    except OSError:
                        break
                    if not chunk:
                        break
                    idle_bytes.extend(chunk)
            self.assertEqual(len(idle_bytes), 0, f"{label}: TUI must emit 0 bytes while idle, got {idle_bytes!r}")

            os.write(master_fd, b"\x03")
            time.sleep(0.1)
            os.write(master_fd, b"\x03")
            rc = tui.wait(timeout=5)
            self.assertEqual(rc, 0, f"{label}: borg TUI exits cleanly with rc=0 on double Ctrl-C")
        finally:
            os.close(master_fd)

    def test_live_tui_remote_tls_relay_pairing_and_dpop(self):
        mock = self.start_mock()
        cert, key = make_cert(self.root)
        self.spawn("relay_tui", [
            str(BIN_DIR / "borg-relay"), "--listen", "127.0.0.1:0",
            "--tls-cert", str(cert), "--tls-key", str(key),
        ])
        relay_port = log_port(self.wait_log("relay_tui", "listening on port"), "listening on port")
        relay_url = f"wss://127.0.0.1:{relay_port}"

        xdg_rt = self.root / "rem_rt"
        xdg_cfg = self.root / "rem_cfg"
        xdg_data = self.root / "rem_data"
        ws_dir = self.root / "ws"
        for d in (xdg_rt, xdg_cfg, xdg_data, ws_dir):
            d.mkdir(parents=True, exist_ok=True)
        host_env = dict(
            self.env,
            XDG_RUNTIME_DIR=str(xdg_rt),
            XDG_CONFIG_HOME=str(xdg_cfg),
            XDG_DATA_HOME=str(xdg_data),
            TERM="xterm-256color",
        )
        sock = str(xdg_rt / "borg" / "borgd.sock")
        self.spawn("borgd_rem", [
            str(BIN_DIR / "borgd"),
            "--listen", "127.0.0.1:0", "--tls-cert", str(cert), "--tls-key", str(key),
            "--relay", relay_url, "--relay-ca", str(cert),
            "--provider", "claude", "--model", "mock-model",
            "--provider-base", mock, "--workspace", str(ws_dir),
        ], env=host_env)
        self.wait_log("borgd_rem", "listening on")

        def daemon_status():
            st = subprocess.run([str(BIN_DIR / "borgd"), "status", "--socket", sock, "--json"], env=host_env,
                                capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=10, check=False)
            self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
            return json.loads(st.stdout)

        deadline = time.monotonic() + 15
        st = daemon_status()
        while (not st.get("relay_connected") or not st.get("direct_port")) and time.monotonic() < deadline:
            time.sleep(0.05)
            st = daemon_status()
        self.assertTrue(st.get("relay_connected"), f"borgd registered at relay: {st}")
        direct_port = int(st["direct_port"])
        self.assertGreater(direct_port, 0)

        # A) Direct TLS 1.3 (`--connect tls://... --ca ...`) with paired local credentials (no AF_UNIX).
        direct_env = dict(host_env, XDG_RUNTIME_DIR=str(self.root / "no_local_rt"))
        self._run_pty_turn(
            [str(BIN_DIR / "borg"), "--connect", f"tls://127.0.0.1:{direct_port}",
             "--ca", str(cert), "--db", str(self.root / "cli_tls.db"), "hello over direct tls"],
            direct_env, str(ws_dir), "live borg TUI direct TLS",
        )
        self.assertEqual(daemon_status()["turns_completed"], 1)

        # B) QR-only pairing over thin relay (`--pair borg-pair://v2/...`) from a brand-new empty XDG_CONFIG_HOME.
        pair_out = subprocess.run([str(BIN_DIR / "borgd"), "pair", "--socket", sock, "--relay", relay_url, "--json"], env=host_env,
                                  capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=10, check=False)
        self.assertEqual(pair_out.returncode, 0, pair_out.stdout + pair_out.stderr)
        pair_uri = json.loads(pair_out.stdout)["uri"]

        fresh_cfg = self.root / "fresh_cfg"
        fresh_data = self.root / "fresh_data"
        fresh_env = dict(
            self.env,
            XDG_RUNTIME_DIR=str(self.root / "no_local_rt2"),
            XDG_CONFIG_HOME=str(fresh_cfg),
            XDG_DATA_HOME=str(fresh_data),
            TERM="xterm-256color",
        )
        self._run_pty_turn(
            [str(BIN_DIR / "borg"), "--pair", pair_uri, "--ca", str(cert),
             "--db", str(self.root / "cli_pair.db"), "hello over relay pair"],
            fresh_env, str(ws_dir), "live borg TUI QR pairing over wss relay",
        )
        for fname in ("device.key", "psk", "pair.meta", "relay.url"):
            p = fresh_cfg / "borg" / "v2" / fname
            self.assertTrue(p.is_file(), f"borg --pair persisted {fname}")
            self.assertEqual(p.stat().st_mode & 0o777, 0o600, f"{fname} has mode 0600")
        self.assertEqual(daemon_status()["turns_completed"], 2)

        # B2) Day-2 reconnect with NO --pair and NO --connect flags: loads persisted pair.meta + relay.url +
        # SLH-DSA bundle from client.db and reconnects via DPoP + flags=0 over wss://.
        self._run_pty_turn(
            [str(BIN_DIR / "borg"), "--ca", str(cert),
             "--db", str(self.root / "cli_pair.db"), "hello on day 2 after pairing"],
            fresh_env, str(ws_dir), "live borg TUI day-2 zero-flag relay reconnect",
        )
        self.assertEqual(daemon_status()["turns_completed"], 3)

        # C) Already-paired DPoP over thin relay (`--connect wss://127.0.0.1:<port>` with auto /ws/client/<host_id>).
        self._run_pty_turn(
            [str(BIN_DIR / "borg"), "--connect", relay_url, "--ca", str(cert),
             "--db", str(self.root / "cli_dpop.db"), "hello over relay dpop"],
            direct_env, str(ws_dir), "live borg TUI paired DPoP over wss relay",
        )
        self.assertEqual(daemon_status()["turns_completed"], 4)

    def test_live_tui_openai_exec_approval_and_multi_provider_tools(self):
        mock = self.start_mock()
        ws_dir = self.root / "ws"
        ws_dir.mkdir(parents=True, exist_ok=True)
        (ws_dir / "README.md").write_text("# Borg 0.25\nTODO: live multi-provider tool verification\n")

        def mock_post(path, payload=None):
            data = json.dumps(payload).encode() if payload is not None else None
            headers = {"Content-Type": "application/json"} if data is not None else {}
            req = urllib.request.Request(mock + path, data=data, headers=headers, method="POST")
            with urllib.request.urlopen(req, timeout=5) as r:
                return r.status

        def mock_requests():
            with urllib.request.urlopen(mock + "/_mock/requests", timeout=5) as r:
                return json.loads(r.read())["requests"]

        # 1) Claude (/v1/messages) & OpenCode-Go (/v1/chat/completions): auto-approved read-only tool loop.
        for prov, model, expected_path in (
            ("claude", "mock-claude", "/v1/messages"),
            ("opencode-go", "mock-go", "/v1/chat/completions"),
        ):
            mock_post("/_mock/reset")
            mock_post("/_mock/scenario", {"scenario": "tools"})
            pdir = self.root / f"prov_{prov}"
            for sub in ("rt", "cfg", "data"):
                (pdir / sub).mkdir(parents=True, exist_ok=True)
            env = dict(
                self.env,
                ANTHROPIC_API_KEY="sk-ant-mock-test",
                OPENCODE_GO_API_KEY="sk-opencode-mock-test",
                XDG_RUNTIME_DIR=str(pdir / "rt"),
                XDG_CONFIG_HOME=str(pdir / "cfg"),
                XDG_DATA_HOME=str(pdir / "data"),
                TERM="xterm-256color",
            )
            sock = str(pdir / "rt" / "borg" / "borgd.sock")
            self.spawn(f"borgd_{prov}", [
                str(BIN_DIR / "borgd"),
                "--provider", prov, "--model", model,
                "--provider-base", mock, "--workspace", str(ws_dir),
            ], env=env)
            self.wait_log(f"borgd_{prov}", "listening on")
            dev_key = (pdir / "cfg" / "borg" / "v2" / "device.key").read_bytes()
            host_pub = (pdir / "cfg" / "borg" / "v2" / "host.pub").read_bytes()
            psk = (pdir / "cfg" / "borg" / "v2" / "psk").read_bytes()
            eng = Engine(self.lib, str(pdir / "cli.db"), dev_key, psk,
                         server_public=host_pub, route=ROUTE_LOCAL_IPC, dial=unix_dialer(sock))
            try:
                eng.start()
                self.assertTrue(eng.wait(eng.ready, 10), f"{prov}: client ready")
                sid = eng.create_session(str(ws_dir), prov, model)
                eng.subscribe(sid)
                eng.send_prompt(sid, f"run tools on {prov}")
                self.assertTrue(eng.wait(lambda: any(ev.type == EV_TURN_STATE_CHANGED and ev.state == 6 for ev in eng.events), 10),
                                f"{prov}: multi-round tool turn completed")
                reqs = mock_requests()
                self.assertEqual([r["path"] for r in reqs], [expected_path, expected_path],
                                 f"{prov}: executed tool round + final round")
            finally:
                eng.close()

        # 2) OpenAI Responses (/backend-api/codex/responses): exec("ls -la") requires explicit human approval
        #    in live `borg` PTY (`Allow · Y`), then executes and completes Round 2.
        mock_post("/_mock/reset")
        mock_post("/_mock/scenario", {"scenario": "tools"})
        odir = self.root / "prov_openai"
        for sub in ("rt", "cfg", "data"):
            (odir / sub).mkdir(parents=True, exist_ok=True)
        (odir / "cfg" / "borg" / "v2").mkdir(parents=True, exist_ok=True)
        (odir / "cfg" / "borg" / "v2" / "agent.toml").write_text('permission_mode = "auto"\n')
        oenv = dict(
            self.env,
            OPENAI_API_KEY="sk-openai-mock-test",
            XDG_RUNTIME_DIR=str(odir / "rt"),
            XDG_CONFIG_HOME=str(odir / "cfg"),
            XDG_DATA_HOME=str(odir / "data"),
            TERM="xterm-256color",
        )
        osock = str(odir / "rt" / "borg" / "borgd.sock")
        self.spawn("borgd_openai", [
            str(BIN_DIR / "borgd"),
            "--provider", "openai", "--model", "gpt-5.4",
            "--provider-base", mock, "--workspace", str(ws_dir),
        ], env=oenv)
        self.wait_log("borgd_openai", "listening on")

        master_fd, slave_fd = pty.openpty()
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        tui = subprocess.Popen(
            [str(BIN_DIR / "borg"), "run exec via openai"],
            env=oenv, cwd=str(ws_dir),
            stdin=slave_fd, stdout=slave_fd, stderr=slave_fd,
            close_fds=True, start_new_session=True,
        )
        os.close(slave_fd)
        self.procs.append((tui, open(os.devnull, "rb")))
        try:
            buf = bytearray()
            t0 = time.perf_counter()
            approved = False
            done = False
            while time.perf_counter() - t0 < 10.0:
                if select.select([master_fd], [], [], 0.05)[0]:
                    try:
                        chunk = os.read(master_fd, 65536)
                    except OSError:
                        break
                    if not chunk:
                        break
                    buf.extend(chunk)
                if not approved and (b"Approval required" in buf or b"Allow" in buf):
                    metric("live borg TUI OpenAI exec approval modal (ms)", round((time.perf_counter() - t0) * 1000, 1))
                    os.write(master_fd, b"y")
                    approved = True
                if approved and all(w in buf for w in (b"Received", b"tool", b"output", b"Done.")):
                    metric("live borg TUI OpenAI approved Round 2 completion (ms)", round((time.perf_counter() - t0) * 1000, 1))
                    done = True
                    break
            self.assertTrue(approved, "borg TUI surfaced ApprovalRequested modal for exec tool")
            self.assertTrue(done, "borg TUI rendered OpenAI Responses Round 2 completion after pressing y")
            reqs = mock_requests()
            self.assertEqual([r["path"] for r in reqs],
                             ["/v1/responses", "/v1/responses"])
            os.write(master_fd, b"\x03")
            time.sleep(0.1)
            os.write(master_fd, b"\x03")
            self.assertEqual(tui.wait(timeout=5), 0)
        finally:
            os.close(master_fd)
        st = subprocess.run([str(BIN_DIR / "borgd"), "status", "--socket", osock, "--json"], env=oenv,
                            capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=10, check=False)
        self.assertEqual(st.returncode, 0, st.stdout + st.stderr)
        self.assertEqual(json.loads(st.stdout)["turns_completed"], 1)


class CodeModeImageUndoAcpTest(LiveCase):
    """End-to-end live binary verification of:
    1) fs::current_dir() cwd propagation (with PWD unset), write_file + Python Code Mode
       borg.show_image() -> ImageRef -> RequestBlob/BlobChunkEvt -> half-block PTY render,
       UndoCheckpoint -> live PTY /undo and /redo CAS restoration, and 0-byte idle quiescence.
    2) Live borgd --provider gemini --acp-cmd -> borg PTY streaming.
    """

    def test_codemode_show_image_undo_redo_and_acp(self):
        import threading, zlib
        from http.server import BaseHTTPRequestHandler, HTTPServer

        def make_png(w=8, h=8):
            raw = b"".join(b"\x00" + b"\xff\x20\x40\xff" * w for _ in range(h))
            def chunk(tag, data):
                return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
            ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
            return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b"")

        # --- 1) Code Mode show_image + half-block PTY + UndoCheckpoint /undo /redo ---
        calls = []

        class MockToolHandler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(n).decode())
                calls.append(body)
                has_tool_result = any(
                    isinstance(m.get("content"), list)
                    and any(b.get("type") == "tool_result" for b in m["content"])
                    for m in body.get("messages", [])
                )
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()

                def ev(name, obj):
                    self.wfile.write(f"event: {name}\ndata: {json.dumps(obj)}\n\n".encode())
                    self.wfile.flush()

                ev("message_start", {"type": "message_start", "message": {
                    "id": "msg_img_undo", "type": "message", "role": "assistant",
                    "model": "mock-claude", "usage": {"input_tokens": 10, "output_tokens": 1},
                }})
                if not has_tool_result:
                    ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {
                        "type": "tool_use", "id": "tu_write", "name": "write_file", "input": {},
                    }})
                    ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {
                        "type": "input_json_delta",
                        "partial_json": json.dumps({"path": "demo.txt", "content": "after-edit\n"}),
                    }})
                    ev("content_block_stop", {"type": "content_block_stop", "index": 0})
                    ev("content_block_start", {"type": "content_block_start", "index": 1, "content_block": {
                        "type": "tool_use", "id": "tu_py", "name": "python", "input": {},
                    }})
                    ev("content_block_delta", {"type": "content_block_delta", "index": 1, "delta": {
                        "type": "input_json_delta",
                        "partial_json": json.dumps({"code": "res = borg.show_image('tiny.png', caption='live-preview')\nres"}),
                    }})
                    ev("content_block_stop", {"type": "content_block_stop", "index": 1})
                    ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}})
                else:
                    ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {
                        "type": "text", "text": "",
                    }})
                    ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {
                        "type": "text_delta", "text": "Edited demo.txt and showed tiny.png.",
                    }})
                    ev("content_block_stop", {"type": "content_block_stop", "index": 0})
                    ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 10}})
                ev("message_stop", {"type": "message_stop"})

        srv = HTTPServer(("127.0.0.1", 0), MockToolHandler)
        srv_port = srv.server_address[1]
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        try:
            ws = self.root / "ws_img"
            ws.mkdir()
            demo = ws / "demo.txt"
            demo.write_text("before-edit\n")
            (ws / "tiny.png").write_bytes(make_png(8, 8))
            pdir = self.root / "img_undo"
            for sub in ("rt", "cfg", "data"):
                (pdir / sub).mkdir(parents=True, exist_ok=True)
            (pdir / "cfg" / "borg" / "v2").mkdir(parents=True, exist_ok=True)
            (pdir / "cfg" / "borg" / "v2" / "agent.toml").write_text('permission_mode = "auto"\n')
            env = dict(self.env)
            env.pop("PWD", None)  # ensure borg uses fs::current_dir() / getcwd(2)
            env.update(
                ANTHROPIC_API_KEY="sk-ant-mock-test",
                XDG_RUNTIME_DIR=str(pdir / "rt"),
                XDG_CONFIG_HOME=str(pdir / "cfg"),
                XDG_DATA_HOME=str(pdir / "data"),
                BORG_IMAGE_PROTOCOL="halfblock",
                TERM="xterm-256color",
            )
            self.spawn("borgd_img_undo", [
                str(BIN_DIR / "borgd"),
                "--provider", "claude", "--model", "mock-claude",
                "--provider-base", f"http://127.0.0.1:{srv_port}",
                "--workspace", str(ws),
            ], env=env)
            self.wait_log("borgd_img_undo", "listening on")

            master_fd, slave_fd = pty.openpty()
            fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 100, 0, 0))
            tui = subprocess.Popen(
                [str(BIN_DIR / "borg"), "edit and show image"],
                env=env, cwd=str(ws),
                stdin=slave_fd, stdout=slave_fd, stderr=slave_fd,
                close_fds=True, start_new_session=True,
            )
            os.close(slave_fd)
            self.procs.append((tui, open(os.devnull, "rb")))
            try:
                buf = bytearray()
                def drain_until(pred, timeout=8.0):
                    end = time.perf_counter() + timeout
                    while time.perf_counter() < end:
                        if pred():
                            return True
                        if select.select([master_fd], [], [], 0.05)[0]:
                            try:
                                chunk = os.read(master_fd, 65536)
                            except OSError:
                                break
                            if not chunk:
                                break
                            buf.extend(chunk)
                    return pred()

                t0 = time.perf_counter()
                self.assertTrue(drain_until(lambda: b"Allow" in buf and b"python" in buf, 8.0),
                                "borg TUI surfaced approval modal for python Code Mode")
                os.write(master_fd, b"y")
                self.assertTrue(
                    drain_until(
                        lambda: b"live-preview" in buf and "\u2580".encode() in buf and b"Edited" in buf,
                        10.0,
                    ),
                    "borg TUI rendered half-block image, caption, and assistant reply",
                )
                # Streaming deltas arrive before message_stop commits the undo checkpoint; wait for
                # the turn to finish (`ready` after `Edited`) before invoking `/undo`.
                self.assertTrue(
                    drain_until(
                        lambda: b"ready" in buf[buf.rfind(b"Edited"):] or b"Checkpoint" in buf,
                        5.0,
                    ),
                    "turn finished and committed undo checkpoint before /undo",
                )
                metric("live borg TUI Code Mode show_image + halfblock (ms)",
                       round((time.perf_counter() - t0) * 1000, 1))
                self.assertEqual(demo.read_text(), "after-edit\n")

                os.write(master_fd, b"/undo\r")
                self.assertTrue(drain_until(lambda: b"Rewind to" in buf, 5.0),
                                "live PTY /undo opened the Rewind picker with the checkpoint")
                os.write(master_fd, b"\r")
                self.assertTrue(drain_until(lambda: demo.read_text() == "before-edit\n", 5.0),
                                "live PTY /undo restored exact pre-edit file bytes")
                os.write(master_fd, b"/redo\r")
                self.assertTrue(drain_until(lambda: demo.read_text() == "after-edit\n", 5.0),
                                "live PTY /redo re-applied exact post-edit file bytes")

                drain_until(lambda: False, 0.35)
                idle_start = len(buf)
                drain_until(lambda: False, 0.45)
                self.assertEqual(len(buf) - idle_start, 0, "borg TUI emitted 0 idle bytes after image + undo/redo")

                os.write(master_fd, b"\x03")
                time.sleep(0.08)
                os.write(master_fd, b"\x03")
                self.assertEqual(tui.wait(timeout=5), 0)
            finally:
                os.close(master_fd)
            self.assertEqual(len(calls), 2)
        finally:
            srv.shutdown()
            srv.server_close()

        # --- 2) Live borgd --provider gemini --acp-cmd -> live borg PTY ---
        acp_dir = self.root / "acp"
        for sub in ("ws", "rt", "cfg", "data"):
            (acp_dir / sub).mkdir(parents=True, exist_ok=True)
        mock_acp = acp_dir / "mock_acp.py"
        mock_acp.write_text(
            "import json, sys\n"
            "for line in sys.stdin:\n"
            "    line = line.strip()\n"
            "    if not line: continue\n"
            "    req = json.loads(line)\n"
            "    rid, m = req.get('id'), req.get('method', '')\n"
            "    if m == 'initialize':\n"
            "        print(json.dumps({'jsonrpc':'2.0','id':rid,'result':{'protocolVersion':1,'agentCapabilities':{'loadSession':False}}}), flush=True)\n"
            "    elif m == 'session/new':\n"
            "        print(json.dumps({'jsonrpc':'2.0','id':rid,'result':{'sessionId':'acp-1'}}), flush=True)\n"
            "    elif m == 'session/prompt':\n"
            "        print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':'acp-1','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'Hello from Gemini ACP live!'}}}}), flush=True)\n"
            "        print(json.dumps({'jsonrpc':'2.0','id':rid,'result':{'stopReason':'end_turn'}}), flush=True)\n"
        )
        acp_env = dict(self.env)
        acp_env.pop("PWD", None)
        acp_env.update(
            XDG_RUNTIME_DIR=str(acp_dir / "rt"),
            XDG_CONFIG_HOME=str(acp_dir / "cfg"),
            XDG_DATA_HOME=str(acp_dir / "data"),
            TERM="xterm-256color",
        )
        self.spawn("borgd_acp", [
            str(BIN_DIR / "borgd"),
            "--provider", "gemini", "--model", "gemini-4-neon",
            "--acp-cmd", f"python3 {mock_acp}",
            "--workspace", str(acp_dir / "ws"),
        ], env=acp_env)
        self.wait_log("borgd_acp", "listening on")
        master_fd, slave_fd = pty.openpty()
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 96, 0, 0))
        tui = subprocess.Popen(
            [str(BIN_DIR / "borg"), "say hi via acp"],
            env=acp_env, cwd=str(acp_dir / "ws"),
            stdin=slave_fd, stdout=slave_fd, stderr=slave_fd,
            close_fds=True, start_new_session=True,
        )
        os.close(slave_fd)
        self.procs.append((tui, open(os.devnull, "rb")))
        try:
            buf = bytearray()
            t0 = time.perf_counter()
            ok_acp = False
            while time.perf_counter() - t0 < 8.0:
                if all(w in buf for w in (b"Gemini", b"ACP", b"live!")):
                    ok_acp = True
                    break
                if select.select([master_fd], [], [], 0.05)[0]:
                    try:
                        chunk = os.read(master_fd, 65536)
                    except OSError:
                        break
                    if not chunk:
                        break
                    buf.extend(chunk)
            self.assertTrue(ok_acp, "live borg TUI streamed Gemini ACP reply")
            metric("live borg TUI Gemini ACP reply (ms)", round((time.perf_counter() - t0) * 1000, 1))
            os.write(master_fd, b"\x03")
            time.sleep(0.08)
            os.write(master_fd, b"\x03")
            self.assertEqual(tui.wait(timeout=5), 0)
        finally:
            os.close(master_fd)



class BorgCaptureLiveTest(LiveCase):
    """Live borg-capture <-> borgd JSON-RPC contract: target ranking, BORG_SOCKET,
    real PNG CAS blob persistence, sessions.list previews, and dictation guard.
    """

    def test_borg_capture_target_ranking_png_blob_and_dictation_guard(self):
        def chunk(tag: bytes, data: bytes) -> bytes:
            return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

        raw = b"".join(b"\x00" + b"\xff\x00\x88" * 4 for _ in range(4))
        png = (
            b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", 4, 4, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw))
            + chunk(b"IEND", b"")
        )

        alpha = self.root / "alpha"
        beta = self.root / "beta"
        shots = self.root / "shots"
        for p in (alpha, beta, shots):
            p.mkdir(parents=True, exist_ok=True)
        src_png = self.root / "capture_src.png"
        src_png.write_bytes(png)

        mock = self.start_mock()
        self.start_borgd(mock)

        s_alpha = self.rpc("session.create", {"cwd": str(alpha), "title": "Alpha Session"})["result"]["session_id"]
        time.sleep(0.02)
        self.rpc("session.create", {"cwd": str(beta), "title": "Beta Session"})

        sessions = self.rpc("sessions.list", {"live": True})["result"]
        self.assertEqual(len(sessions), 2)
        for item in sessions:
            for k in (
                "session_id", "parent_session_id", "workspace_label", "status",
                "pending_approval", "attached_viewers", "last_focus_at",
                "activity_at", "latest_prompt", "latest_response",
            ):
                self.assertIn(k, item)

        term_log = self.root / "term_args.txt"
        fake_term = self.root / "fake_term.sh"
        fake_term.write_text(f"#!/bin/sh\nprintf '%s\\n' \"$@\" > {term_log}\n", encoding="utf-8")
        fake_term.chmod(0o755)

        cap_env = dict(
            self.env,
            HOME=str(self.root),
            XDG_RUNTIME_DIR=str(self.root / "unrelated_rt"),
            BORG_SOCKET=str(self.sock),
            BORG_CAPTURE_SCREENSHOT_COMMAND=f"cp {src_png} {{output}}",
            BORG_CAPTURE_TERMINAL=str(fake_term),
            BORG_CAPTURE_SOUNDS="0",
            BORG_CAPTURE_NOTIFICATIONS="0",
        )
        cap_env.pop("NIRI_SOCKET", None)
        cap_env.pop("WAYLAND_DISPLAY", None)
        cap_env.pop("DISPLAY", None)
        t0 = time.perf_counter()
        rcap = subprocess.run(
            [
                str(BIN_DIR / "borg-capture"),
                "--mode", "still", "--target", "alpha",
                "--no-hud", "--no-dictation",
                "--dir", str(shots),
                "--note", "Inspect live capture",
                "--json",
            ],
            env=cap_env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=15, check=False,
        )
        self.assertEqual(rcap.returncode, 0, rcap.stdout + rcap.stderr)
        out = json.loads(rcap.stdout)
        # No matching session is attached, so borg-capture defaults to creating a new `alpha`
        # session and opens a terminal window attached to it.
        delivered_sid = out["session_id"]
        self.assertNotEqual(delivered_sid, s_alpha)
        self.assertTrue(out.get("window_opened"), f"expected window_opened=true, got {out}")
        deadline_term = time.monotonic() + 3.0
        while time.monotonic() < deadline_term and not term_log.exists():
            time.sleep(0.02)
        self.assertTrue(term_log.exists(), "expected fake terminal to be launched for unattached delivery")
        term_args = term_log.read_text(encoding="utf-8")
        self.assertIn("--session", term_args)
        self.assertIn(delivered_sid, term_args)
        metric("borg-capture live delivery (ms)", round((time.perf_counter() - t0) * 1000, 1))

        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            if self.status()["turns_completed"] >= 1:
                break
            time.sleep(0.03)
        self.assertGreaterEqual(self.status()["turns_completed"], 1)

        con = sqlite3.connect(str(self.root / "data" / "journal.db"))
        try:
            blobs = con.execute("SELECT sha256, raw_size, media_type FROM blobs").fetchall()
        finally:
            con.close()
        self.assertTrue(any(b[2] == "image/png" for b in blobs), f"missing image/png blob: {blobs}")

        after = [x for x in self.rpc("sessions.list", {"live": True})["result"] if x["session_id"] == delivered_sid][0]
        self.assertEqual(after["cwd"], str(alpha))
        self.assertIn("Inspect live capture", after["latest_prompt"])
        self.assertIn("image 4x4", after["latest_prompt"])
        self.assertIn("Hello from the Borg mock provider", after["latest_response"])

        rdict = subprocess.run(
            [
                str(BIN_DIR / "borg-capture"),
                "--mode", "still", "--target", "alpha",
                "--no-hud", "--dir", str(shots),
            ],
            env=cap_env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=10, check=False,
        )
        self.assertNotEqual(rdict.returncode, 0)
        self.assertIn("not ready", rdict.stderr.lower())

    def test_borg_capture_prefers_focused_tui_and_orders_image_after_prompt(self):
        import fcntl
        import pty
        import select
        import termios
        import uuid

        def chunk(tag: bytes, data: bytes) -> bytes:
            return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

        def drain_pty(fd: int):
            while select.select([fd], [], [], 0)[0]:
                try:
                    if not os.read(fd, 65536):
                        break
                except OSError:
                    break

        raw = b"".join(b"\x00" + b"\x11\xcc\x44" * 4 for _ in range(4))
        png = (
            b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", 4, 4, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw))
            + chunk(b"IEND", b"")
        )

        ws = self.root / "abundance"
        shots = self.root / "shots"
        ws.mkdir(parents=True, exist_ok=True)
        shots.mkdir(parents=True, exist_ok=True)
        src_png = self.root / "focus_src.png"
        src_png.write_bytes(png)

        mock = self.start_mock()
        cfg_v2 = self.root / "xdgcfg" / "borg" / "v2"
        cfg_v2.mkdir(parents=True, exist_ok=True)
        self.start_borgd(mock, "--config-dir", str(cfg_v2))

        # Create two sessions in the same workspace: an older one (A) and a newer detached one (B).
        s_a = self.rpc("session.create", {"cwd": str(ws), "title": "Focused TUI"})["result"]["session_id"]
        time.sleep(0.03)
        s_b = self.rpc("session.create", {"cwd": str(ws), "title": "Detached Newer"})["result"]["session_id"]

        tui_env = {**self.env, "TERM": "xterm-256color"}

        # Pre-seed a TUI that first visits B (persisting B as subscribed in client.db) and closes.
        mfd, sfd = pty.openpty()
        fcntl.ioctl(sfd, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 96, 0, 0))
        try:
            p = subprocess.Popen(
                [str(BIN_DIR / "borg"), "resume", s_b],
                env=tui_env,
                stdin=sfd, stdout=sfd, stderr=sfd, cwd=str(ws),
                close_fds=True, start_new_session=True,
            )
            os.close(sfd)
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                drain_pty(mfd)
                row = [x for x in self.rpc("sessions.list", {"live": True})["result"] if x["session_id"] == s_b][0]
                if row["attached_viewers"] == 1:
                    break
                time.sleep(0.04)
            self.assertEqual(row["attached_viewers"], 1)
            p.terminate()
            p.wait(timeout=5)
        finally:
            os.close(mfd)

        # Now open a live TUI attached ONLY to A (sharing client.db which still has B subscribed).
        master_fd, slave_fd = pty.openpty()
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 28, 96, 0, 0))
        tui = subprocess.Popen(
            [str(BIN_DIR / "borg"), "resume", s_a],
            env=tui_env,
            stdin=slave_fd, stdout=slave_fd, stderr=slave_fd, cwd=str(ws),
            close_fds=True, start_new_session=True,
        )
        os.close(slave_fd)
        try:
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                drain_pty(master_fd)
                rows = {x["session_id"]: x for x in self.rpc("sessions.list", {"live": True})["result"]}
                if rows[s_a]["attached_viewers"] == 1 and rows[s_b]["attached_viewers"] == 0:
                    break
                time.sleep(0.04)
            rows = {x["session_id"]: x for x in self.rpc("sessions.list", {"live": True})["result"]}
            self.assertEqual(rows[s_a]["attached_viewers"], 1)
            self.assertEqual(rows[s_b]["attached_viewers"], 0)
            self.assertTrue(len(rows[s_a]["last_focus_at"]) > 0)
            b_focus_before = rows[s_b]["last_focus_at"]

            # Drive new agent activity on detached B so B has strictly newer activity_at than A.
            time.sleep(0.03)
            self.rpc("session.prompt", {
                "session_id": s_b,
                "message_id": str(uuid.uuid4()),
                "text": "Background activity on B",
            })
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if self.status()["turns_completed"] >= 1:
                    break
                time.sleep(0.03)

            listed = self.rpc("sessions.list", {"live": True})["result"]
            by_id = {x["session_id"]: x for x in listed}
            self.assertEqual(by_id[s_a]["attached_viewers"], 1)
            self.assertEqual(by_id[s_b]["attached_viewers"], 0)
            # Agent output on B must NOT advance B's human last_focus_at.
            self.assertEqual(by_id[s_b]["last_focus_at"], b_focus_before)
            self.assertGreater(by_id[s_b]["activity_at"], by_id[s_a]["activity_at"])
            # sessions.list itself ranks focused attached A ahead of newer detached B.
            self.assertEqual(listed[0]["session_id"], s_a)

            cap_env = dict(
                self.env,
                HOME=str(self.root),
                XDG_RUNTIME_DIR=str(self.root / "unrelated_rt"),
                BORG_SOCKET=str(self.sock),
                BORG_CAPTURE_SCREENSHOT_COMMAND=f"cp {src_png} {{output}}",
                BORG_CAPTURE_SOUNDS="0",
                BORG_CAPTURE_NOTIFICATIONS="0",
            )
            rcap = subprocess.run(
                [
                    str(BIN_DIR / "borg-capture"),
                    "--mode", "still", "--target", "abundance",
                    "--no-hud", "--no-dictation",
                    "--dir", str(shots),
                    "--note", "Send to focused abundance TUI",
                    "--json",
                ],
                env=cap_env, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=15, check=False,
            )
            self.assertEqual(rcap.returncode, 0, rcap.stdout + rcap.stderr)
            out = json.loads(rcap.stdout)
            self.assertEqual(out["session_id"], s_a)
            self.assertFalse(out.get("window_opened"), f"attached target should not open a duplicate window: {out}")

            # Verify user_prompt notice precedes ImageRef block in journal.db.
            con = sqlite3.connect(str(self.root / "data" / "journal.db"))
            try:
                ev_rows = con.execute(
                    "SELECT seq, kind, payload FROM events WHERE session_id = ? ORDER BY seq ASC",
                    (s_a,),
                ).fetchall()
            finally:
                con.close()
            prompt_seq = None
            img_seq = None
            for seq, kind, payload in ev_rows:
                raw_p = payload.decode("utf-8", "ignore") if isinstance(payload, bytes) else str(payload)
                if "Send to focused abundance TUI" in raw_p and prompt_seq is None:
                    prompt_seq = seq
                if "image/png" in raw_p and img_seq is None:
                    img_seq = seq
            self.assertIsNotNone(prompt_seq, f"missing user_prompt event in {ev_rows}")
            self.assertIsNotNone(img_seq, f"missing image/png block event in {ev_rows}")
            self.assertLess(prompt_seq, img_seq, f"expected user_prompt ({prompt_seq}) before image ({img_seq})")
        finally:
            tui.terminate()
            try:
                tui.wait(timeout=5)
            except subprocess.TimeoutExpired:
                tui.kill()
            os.close(master_fd)

    def test_borg_agent_mcp_stdio_bridge(self):
        ws = self.root / "ws"
        ws.mkdir(parents=True, exist_ok=True)
        mock = self.start_mock()
        self.start_borgd(mock)
        parent_id = self.rpc(
            "session.create",
            {"cwd": str(ws), "title": "Gemini Parent", "provider": "gemini", "model": "gemini-4-neon"},
        )["result"]["session_id"]

        env = dict(
            self.env,
            BORG_AGENT_MCP_SOCKET=str(self.sock),
            BORG_AGENT_MCP_SESSION=parent_id,
        )
        proc = subprocess.Popen(
            [str(BIN_DIR / "borg"), "__agent-mcp"],
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            def call_mcp(obj):
                proc.stdin.write(json.dumps(obj) + "\n")
                proc.stdin.flush()
                line = proc.stdout.readline()
                if not line:
                    self.fail(f"MCP bridge exited early; stderr={proc.stderr.read()}")
                return json.loads(line)

            init_r = call_mcp({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
            self.assertEqual(init_r["result"]["serverInfo"]["name"], "borg_agent")

            tools_r = call_mcp({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
            names = {t["name"] for t in tools_r["result"]["tools"]}
            self.assertIn("runtime_exec", names)
            self.assertIn("send_user_message", names)
            self.assertNotIn("read_file", names)
            self.assertNotIn("exec", names)

            note_r = call_mcp({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {"name": "send_user_message", "arguments": {"message": "bridge ping"}},
            })
            self.assertFalse(note_r["result"].get("isError", False), note_r)

            spawn_r = call_mcp({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "runtime_exec",
                    "arguments": {
                        "action": "spawn subagent",
                        "code": "borg.spawn_agent(task_name='hud', message='audit hud', model='claude-opus-5-6')",
                    },
                },
            })
            self.assertFalse(spawn_r["result"].get("isError", False), spawn_r)
            outer = json.loads(spawn_r["result"]["content"][0]["text"])
            payload = outer.get("value") if isinstance(outer, dict) and isinstance(outer.get("value"), dict) else outer
            child_id = payload["session_id"]
            listed = {x["session_id"]: x for x in self.rpc("sessions.list", {"live": True})["result"]}
            self.assertEqual(listed[child_id]["provider"], "claude")
            self.assertEqual(listed[child_id]["model"], "claude-opus-5-6")
        finally:
            proc.stdin.close()
            proc.wait(timeout=5)
            proc.stdout.close()
            proc.stderr.close()


class CompactionCardsTest(LiveCase):
    """Auto-compaction shows a start and an end card in the live TUI for Claude, OpenAI and Gemini
    (Antigravity over ACP, which reports no compaction of its own)."""

    BIG = 195000
    FILLER = " ".join(f"filler{i}" for i in range(5000))

    def _mock_http(self):
        import http.server
        import threading
        sys.path.insert(0, str(MOCK_SERVER.parent))
        import server as mock_server  # noqa: E402 - the deterministic mock's Responses SSE encoder
        test = self

        def last_user(body):
            for m in reversed(body.get("messages") or body.get("input") or []):
                if isinstance(m, dict) and m.get("role") == "user":
                    return json.dumps(m.get("content"))
            return ""

        def tool_result(body):
            return "tool_result" in last_user(body) or any(
                isinstance(i, dict) and i.get("type") == "function_call_output" for i in (body.get("input") or [])[-3:])

        def reply(body):
            t = last_user(body)
            if tool_result(body):
                return "SECONDDONE", 2000
            if "SECOND" in t:
                names = [x.get("name") for x in body.get("tools") or [] if isinstance(x, dict)]
                return ("TOOL", names[0] if names else "runtime_exec"), test.BIG
            if "MID" in t:
                return test.FILLER + " MIDDONE", 2000
            return test.FILLER + " FIRSTDONE", 2000

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def do_GET(self):
                out = b'{"data": []}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)

            def sse(self, name, obj):
                self.wfile.write(f"event: {name}\ndata: {json.dumps(obj)}\n\n".encode())
                self.wfile.flush()

            def reply_anthropic(self, body):
                usage = lambda n: {"input_tokens": n, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}
                if "context_management" in body:
                    n, blocks, stop = test.BIG, [("compaction", "CHECKPOINT")], "compaction"
                else:
                    text, n = reply(body)
                    if isinstance(text, tuple):
                        blocks, stop = [("text", "Checking."), ("tool_use", text[1])], "tool_use"
                    else:
                        blocks, stop = [("text", text)], "end_turn"
                self.sse("message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "mock", "content": [], "stop_reason": None, "usage": dict(usage(n), output_tokens=1)}})
                for i, (kind, val) in enumerate(blocks):
                    if kind == "compaction":
                        self.sse("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "compaction", "content": ""}})
                        self.sse("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "compaction_delta", "content": val}})
                    elif kind == "tool_use":
                        self.sse("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "tool_use", "id": "toolu_1", "name": val, "input": {}}})
                        self.sse("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta", "partial_json": "{}"}})
                    else:
                        self.sse("content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}})
                        self.sse("content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": val}})
                    self.sse("content_block_stop", {"type": "content_block_stop", "index": i})
                self.sse("message_delta", {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": dict(usage(n), output_tokens=5)})
                self.sse("message_stop", {"type": "message_stop"})

            def reply_responses(self, body):
                text, n = reply(body)
                if isinstance(text, tuple):
                    output = [{"id": "fc_1", "type": "function_call", "status": "completed", "arguments": "{}", "call_id": "call_1", "name": text[1]}]
                else:
                    output = [{"id": "msg_1", "type": "message", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "annotations": [], "logprobs": [], "text": text}]}]
                resp = {"id": "resp_1", "object": "response", "created_at": 1, "status": "completed", "model": body.get("model"), "output": output,
                        "usage": {"input_tokens": n, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": n + 5}}
                for chunk in mock_server.responses_events(resp):
                    self.wfile.write(chunk if isinstance(chunk, bytes) else chunk.encode())
                    self.wfile.flush()

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))) or b"{}")
                if self.path.endswith("/v1/responses/compact"):
                    out = json.dumps({"id": "resp_c", "output": [{"type": "compaction", "id": "cmp_1", "encrypted_content": "gAAAAAmock"}]}).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(out)))
                    self.end_headers()
                    self.wfile.write(out)
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Connection", "close")
                self.end_headers()
                if self.path.endswith("/v1/messages"):
                    self.reply_anthropic(body)
                else:
                    self.reply_responses(body)
                self.close_connection = True

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        return f"http://127.0.0.1:{srv.server_address[1]}"

    def _mock_agy(self):
        # Antigravity's observed ACP behaviour: advertises /compact, reports usage of a 1M window,
        # and never sends a compaction update, not even for /compact.
        path = self.root / "mock_agy.py"
        path.write_text(
            "import sys, json\n"
            "state = {'compacted': False}\n"
            "def send(m):\n    sys.stdout.write(json.dumps(m) + '\\n'); sys.stdout.flush()\n"
            "def upd(u):\n    send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': 's1', 'update': u}})\n"
            "for line in sys.stdin:\n"
            "    try: m = json.loads(line)\n"
            "    except ValueError: continue\n"
            "    mid = m.get('id'); meth = m.get('method'); p = m.get('params') or {}\n"
            "    if mid is None or meth is None: continue\n"
            "    if meth == 'initialize':\n"
            "        send({'jsonrpc': '2.0', 'id': mid, 'result': {'protocolVersion': 1, 'agentInfo': {'name': 'Antigravity ACP Server', 'version': '1.5.29'}, 'agentCapabilities': {'promptCapabilities': {'image': True}}}})\n"
            "    elif meth == 'session/new':\n"
            "        send({'jsonrpc': '2.0', 'id': mid, 'result': {'sessionId': 's1'}})\n"
            "        upd({'sessionUpdate': 'available_commands_update', 'availableCommands': [{'name': 'compact', 'description': 'Compact'}]})\n"
            "        upd({'sessionUpdate': 'usage_update', 'used': 0, 'size': 1048576})\n"
            "    elif meth == 'session/prompt':\n"
            "        t = ' '.join(b.get('text', '') for b in p.get('prompt', []) if isinstance(b, dict))\n"
            "        if t.strip() == '/compact':\n"
            "            state['compacted'] = True; upd({'sessionUpdate': 'usage_update', 'used': 520000, 'size': 1048576})\n"
            "        else:\n"
            "            word = 'SECOND' if 'SECOND' in t else 'MID' if 'MID' in t else 'FIRST'\n"
            "            used = {'FIRST': 200000, 'MID': 500000, 'SECOND': 30000}[word]\n"
            "            upd({'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': word + 'DONE'}})\n"
            "            upd({'sessionUpdate': 'usage_update', 'used': used, 'size': 1048576})\n"
            "        send({'jsonrpc': '2.0', 'id': mid, 'result': {'stopReason': 'end_turn'}})\n"
            "    else:\n"
            "        send({'jsonrpc': '2.0', 'id': mid, 'result': {}})\n")
        return path

    def _run(self, provider, model, extra):
        url = self._mock_http()
        rt, cfg, data = self.root / f"rt-{provider}", self.root / f"cfg-{provider}", self.root / f"data-{provider}"
        for d in (rt, cfg, data):
            d.mkdir()
        borg_home = self.root / "home" / ".borg"
        borg_home.mkdir(parents=True, exist_ok=True)
        (borg_home / "credentials.json").write_text(json.dumps({"anthropic_key_account_default": "sk-ant-api-test", "openai_key_account_default": "sk-openai-test"}))
        env = dict(self.env, XDG_RUNTIME_DIR=str(rt), XDG_CONFIG_HOME=str(cfg), XDG_DATA_HOME=str(data),
                   TERM="xterm-kitty", BORG_IMAGE_PROTOCOL="kitty", BORG_NO_SELF_UPDATE="1")
        name = f"borgd-{provider}"
        self.spawn(name, [str(BIN_DIR / "borgd"), "--provider", provider, "--model", model, "--provider-base", url,
                          "--workspace", str(self.root / "ws"), "--no-warm-acp", *extra], env=env)
        self.wait_log(name, "listening on")
        master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 50, 140, 0, 0))
        tui = subprocess.Popen([str(BIN_DIR / "borg"), "FIRST message"], env=env, cwd=str(self.root / "ws"),
                               stdin=slave, stdout=slave, stderr=slave, close_fds=True, start_new_session=True)
        os.close(slave)
        self.procs.append((tui, open(os.devnull, "rb")))
        out = bytearray()

        def pump(until, secs):
            start = len(out)
            deadline = time.monotonic() + secs
            while time.monotonic() < deadline:
                if select.select([master], [], [], 0.05)[0]:
                    try:
                        chunk = os.read(master, 1 << 20)
                    except OSError:
                        return
                    out.extend(chunk)
                    if until in out[start:]:
                        return
            seen = bytes(out[-3000:]).decode("utf-8", "replace")
            self.fail(f"{provider}: TUI never showed {until!r}:\n{self.log_text(name)[-1500:]}\n--- TUI tail ---\n{seen}")

        pump(b"FIRSTDONE", 20)
        for word in (b"MID", b"SECOND"):
            time.sleep(0.4)
            os.write(master, word + b" message")
            time.sleep(0.2)
            os.write(master, b"\r")
            pump(word + b"DONE", 30)
        time.sleep(0.5)
        text = out.decode("utf-8", "replace")
        self.assertIn("Compacting context", text, f"{provider}: start card")
        self.assertIn("Compacted", text.split("Compacting context", 1)[1], f"{provider}: end card after the start card")

    def test_claude_compaction_cards(self):
        self._run("claude", "claude-mock", [])

    def test_openai_compaction_cards(self):
        self._run("openai", "gpt-mock", [])

    def test_gemini_antigravity_compaction_cards(self):
        self._run("gemini", "gemini-mock", ["--acp-cmd", f"python3 {self._mock_agy()}"])

class SelfUpdateTest(LiveCase):
    """11: borgd self-updates in place via execv when idle and defers while a turn is running."""

    def test_borgd_self_updates_when_idle_and_defers_active_turn(self):
        import http.server
        import shutil
        import threading

        gate = threading.Event()
        turn_started = threading.Event()

        class GatedHandler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def log_message(self, *a):
                pass
            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                if n:
                    self.rfile.read(n)
                turn_started.set()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Connection", "close")
                self.end_headers()
                def ev(name, obj):
                    return (f"event: {name}\ndata: {json.dumps(obj)}\n\n").encode()
                self.wfile.write(ev("message_start", {"type": "message_start", "message": {"id": "m1", "role": "assistant", "content": [], "model": "claude-opus-5-6", "usage": {"input_tokens": 5, "output_tokens": 1}}}))
                self.wfile.write(ev("content_block_start", {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}))
                self.wfile.write(ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Streaming "}}))
                self.wfile.flush()
                gate.wait(timeout=10.0)
                self.wfile.write(ev("content_block_delta", {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "complete."}}))
                self.wfile.write(ev("content_block_stop", {"type": "content_block_stop", "index": 0}))
                self.wfile.write(ev("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}}))
                self.wfile.write(ev("message_stop", {"type": "message_stop"}))
                self.wfile.flush()

        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), GatedHandler)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, daemon=True)
        t.start()
        self.addCleanup(srv.shutdown)
        self.addCleanup(srv.server_close)

        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        live_bin = bin_dir / "borgd"
        raw_bin = (BIN_DIR / "borgd").read_bytes()

        def atomic_install(marker: bytes) -> int:
            staging = bin_dir / f"borgd.new.{time.time_ns()}"
            staging.write_bytes(raw_bin + marker)
            os.chmod(staging, 0o755)
            os.replace(staging, live_bin)
            return os.stat(live_bin).st_ino

        ino1 = atomic_install(b"")
        env = dict(
            self.env,
            BORG_SELF_UPDATE_CHECK_MS="100",
            BORG_SELF_UPDATE_DEBOUNCE_MS="150",
        )
        args = self.borgd_args(f"http://127.0.0.1:{port}")
        args[0] = str(live_bin)
        proc = self.spawn("borgd-self", args, env=env)
        self.wait_log("borgd-self", "listening on")
        pid = proc.pid
        self.assertEqual(self.status()["pid"], pid)
        self.assertEqual(os.stat(f"/proc/{pid}/exe").st_ino, ino1)

        # 1. Idle binary replacement triggers in-place execv under the same PID and client reconnects.
        c = self.local_engine("client.db")
        c.start()
        self.assertTrue(c.wait(c.ready, 15))

        ino2 = atomic_install(b"\nBORG_SELF_UPDATE_V2\n")
        self.assertNotEqual(ino2, ino1)
        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline:
            try:
                if os.stat(f"/proc/{pid}/exe").st_ino == ino2:
                    break
            except OSError:
                pass
            time.sleep(0.05)
        self.assertEqual(proc.poll(), None, "borgd stayed alive in-place across execv")
        self.assertEqual(os.stat(f"/proc/{pid}/exe").st_ino, ino2)
        self.assertNotIn("(deleted)", os.readlink(f"/proc/{pid}/exe"))
        deadline = time.monotonic() + 5.0
        st = {}
        while time.monotonic() < deadline:
            st = self.status()
            if st.get("pid") == pid:
                break
            time.sleep(0.05)
        self.assertEqual(st.get("pid"), pid)
        self.assertTrue(c.wait(c.ready, 15), "idle client auto-reconnected after borgd self-update")

        # 2. Replacement during an active streaming turn defers until the turn finishes.
        sid = c.create_session(str(self.root / "ws"), "claude", "claude-opus-5-6")
        self.assertTrue(c.subscribe(sid))
        c.send_prompt(sid, "hold this turn open")
        self.assertTrue(c.wait(lambda: turn_started.is_set(), 10), "provider turn started")
        self.assertTrue(c.wait(lambda: b"Streaming " in c.deltas(), 10), "first delta received")

        ino3 = atomic_install(b"\nBORG_SELF_UPDATE_V3\n")
        self.assertNotEqual(ino3, ino2)
        time.sleep(0.6)
        self.assertEqual(os.stat(f"/proc/{pid}/exe").st_ino, ino2, "must not self-update mid-turn")

        gate.set()
        self.assertTrue(c.wait(lambda: b"complete." in c.commits() or b"complete." in c.deltas(), 15))
        ok, states = c.wait_turn_end(sid, 0)
        self.assertTrue(ok, f"turn completed cleanly before self-update ({states})")

        deadline = time.monotonic() + 6.0
        while time.monotonic() < deadline:
            try:
                if os.stat(f"/proc/{pid}/exe").st_ino == ino3:
                    break
            except OSError:
                pass
            time.sleep(0.05)
        self.assertEqual(proc.poll(), None)
        self.assertEqual(os.stat(f"/proc/{pid}/exe").st_ino, ino3)
        self.assertNotIn("(deleted)", os.readlink(f"/proc/{pid}/exe"))
        self.release(c)


if __name__ == "__main__":
    unittest.main()
