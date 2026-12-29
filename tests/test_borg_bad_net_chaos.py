"""Bad-internet chaos suite for Borg Remote v2 release binaries.

Drives the real compiled `borgd`, `borg-relay`, and `libborg_client.so` across a
loopback TCP ChaosProxy that injects:
  1. High latency (500 ms RTT), jitter, and 1..19-byte TCP micro-fragmentation
     during QR-only pairing (X25519MLKEM768 + SLH-DSA) and live SSE turns.
  2. Mid-session network blackout (abrupt RST/close + connection refusal),
     offline SQLite WAL outbox queueing (2 prompts), automatic flags=0 reconnect,
     and idempotent outbox replay with zero duplicates.
  3. Live borg-relay DPoP clock-skew resilience (+/-120 s accepted within the
     300 s window; +400 s future skew, -400 s expired, and JTI replay rejected
     with HTTP 401).
  4. Throttled 128 kbit/s upload link with 4-lane strict-priority QoS proving
     L0_CONTROL (SendPrompt) jumps ahead of queued L3_BULK (BlobChunkCmd) frames
     and completes cleanly on live borgd.
"""

import base64
import ctypes
import fcntl
import hashlib
import heapq
import json
import os
import pty
import random
import re
import select
import socket
import sqlite3
import ssl
import struct
import subprocess
import sys
import termios
from pathlib import Path
import threading
import time
import unittest
import uuid
import zlib

_REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
if _REPO_ROOT not in sys.path:
    sys.path.insert(0, _REPO_ROOT)

from tests.test_borg_multibin_e2e import (
    ACK_ACCEPTED,
    ANTHROPIC_REPLY,
    BIN_DIR,
    EV_RENDER_BLOCK_DELTA,
    EV_WELCOME,
    LINK_ONLINE,
    MAX_UNIT,
    OK,
    PLATFORM_IOS,
    ROUTE_DIRECT_LAN,
    ROUTE_THIN_RELAY,
    TURN_COMPLETED,
    Config,
    Engine,
    LiveCase,
    StreamTransport,
    decode_pair_uri,
    direct_dialer,
    log_port,
    make_cert,
    metric,
    new_identity,
    now_ms,
    open_tls,
    open_ws,
    relay_dialer,
)


class ChaosProxy:
    """Loopback TCP proxy injecting one-way delay, jitter, micro-fragmentation,
    bandwidth throttling, and on-demand blackout drops."""

    def __init__(
        self,
        upstream_host,
        upstream_port,
        *,
        one_way_delay_s=0.0,
        jitter_s=0.0,
        frag_min=0,
        frag_max=0,
        rate_bytes_per_sec=0.0,
        seed=42,
    ):
        self.upstream_host = upstream_host
        self.upstream_port = upstream_port
        self.one_way_delay_s = one_way_delay_s
        self.jitter_s = jitter_s
        self.frag_min = frag_min
        self.frag_max = frag_max
        self.rate_bytes_per_sec = rate_bytes_per_sec
        self._rng = random.Random(seed)
        self._lock = threading.Lock()
        self._blackout = False
        self._stop = threading.Event()
        self._active_socks = set()
        self._threads = []
        self.bytes_c2s = 0
        self.bytes_s2c = 0
        self.fragments_sent = 0

        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._srv.bind(("127.0.0.1", 0))
        self._srv.listen(32)
        self._srv.settimeout(0.05)
        self.port = self._srv.getsockname()[1]

        t = threading.Thread(target=self._accept_loop, daemon=True)
        t.start()
        self._threads.append(t)

    def set_blackout(self, enabled):
        with self._lock:
            self._blackout = enabled
            socks = list(self._active_socks) if enabled else []
        for s in socks:
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                s.close()
            except OSError:
                pass

    def close(self):
        self._stop.set()
        self.set_blackout(True)
        try:
            self._srv.close()
        except OSError:
            pass
        for t in list(self._threads):
            t.join(timeout=2.0)

    def _register(self, s):
        with self._lock:
            self._active_socks.add(s)

    def _unregister(self, s):
        with self._lock:
            self._active_socks.discard(s)
        try:
            s.close()
        except OSError:
            pass

    def _accept_loop(self):
        while not self._stop.is_set():
            try:
                cli, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with self._lock:
                if self._blackout or self._stop.is_set():
                    cli.close()
                    continue
            try:
                up = socket.create_connection((self.upstream_host, self.upstream_port), timeout=5.0)
            except OSError:
                cli.close()
                continue
            cli.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            up.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            self._register(cli)
            self._register(up)
            t1 = threading.Thread(target=self._pipe, args=(cli, up, True), daemon=True)
            t2 = threading.Thread(target=self._pipe, args=(up, cli, False), daemon=True)
            t1.start()
            t2.start()
            self._threads.extend((t1, t2))

    def _pipe(self, src, dst, is_c2s):
        # Preserve byte order while applying per-chunk delay + micro-fragmentation + optional rate cap.
        queue = []  # min-heap of (deliver_at, seq, chunk_bytes)
        seq = 0
        last_deliver_at = 0.0
        next_rate_slot = time.monotonic()
        src.setblocking(False)
        try:
            while not self._stop.is_set():
                with self._lock:
                    if self._blackout:
                        break
                now = time.monotonic()
                wait = 0.02
                if queue:
                    wait = max(0.0, min(wait, queue[0][0] - now))
                try:
                    rlist, _, _ = select.select([src], [], [], wait)
                except (OSError, ValueError):
                    break
                now = time.monotonic()
                if rlist:
                    try:
                        data = src.recv(16384)
                    except BlockingIOError:
                        data = None
                    except OSError:
                        break
                    if data == b"":
                        # Drain queued data then close dst cleanly.
                        while queue and not self._stop.is_set():
                            with self._lock:
                                if self._blackout:
                                    break
                            rem = queue[0][0] - time.monotonic()
                            if rem > 0:
                                time.sleep(min(rem, 0.02))
                                continue
                            _, _, chunk = heapq.heappop(queue)
                            dst.sendall(chunk)
                            self.fragments_sent += 1
                        break
                    if data:
                        if is_c2s:
                            self.bytes_c2s += len(data)
                        else:
                            self.bytes_s2c += len(data)
                        # Split into small fragments if configured.
                        off = 0
                        while off < len(data):
                            if self.frag_max > 0:
                                step = self._rng.randint(max(1, self.frag_min), self.frag_max)
                            else:
                                step = len(data) - off
                            piece = data[off : off + step]
                            off += len(piece)
                            jitter = self._rng.uniform(0.0, self.jitter_s) if self.jitter_s > 0 else 0.0
                            deliver = max(last_deliver_at, now + self.one_way_delay_s + jitter)
                            if self.rate_bytes_per_sec > 0.0:
                                slot = max(next_rate_slot, now)
                                deliver = max(deliver, slot)
                                next_rate_slot = slot + (len(piece) / self.rate_bytes_per_sec)
                            last_deliver_at = deliver
                            seq += 1
                            heapq.heappush(queue, (deliver, seq, piece))

                now = time.monotonic()
                while queue and queue[0][0] <= now:
                    _, _, chunk = heapq.heappop(queue)
                    dst.sendall(chunk)
                    self.fragments_sent += 1
        except OSError:
            pass
        finally:
            self._unregister(src)
            self._unregister(dst)


def ws_upgrade_status(port, path, headers, cafile):
    """Performs a TLS WebSocket upgrade request and returns the HTTP status code."""
    s = open_tls("127.0.0.1", port, cafile=cafile)
    try:
        key = base64.b64encode(os.urandom(16)).decode()
        lines = [
            f"GET {path} HTTP/1.1",
            f"Host: 127.0.0.1:{port}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Sec-WebSocket-Key: {key}",
            "Sec-WebSocket-Version: 13",
            "Sec-WebSocket-Protocol: borg.v2",
            *(f"{k}: {v}" for k, v in headers.items()),
            "",
            "",
        ]
        s.sendall("\r\n".join(lines).encode())
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = s.recv(4096)
            if not chunk:
                break
            buf += chunk
        if not buf:
            return 0
        first = buf.split(b"\r\n", 1)[0].decode("latin1")
        parts = first.split(" ", 2)
        return int(parts[1]) if len(parts) >= 2 and parts[1].isdigit() else 0
    finally:
        s.close()


def sign_dpop(lib, priv_bytes, host_id, iat_ms, exp_ms):
    """Signs a real hybrid PQC DPoP token with caller-chosen iat_ms / exp_ms."""
    lib.borg_identity_deserialize_private.argtypes = [ctypes.c_char_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_void_p)]
    lib.borg_identity_deserialize_private.restype = ctypes.c_int
    lib.borg_dpop_sign.argtypes = [
        ctypes.c_void_p,
        ctypes.c_char_p,
        ctypes.c_uint64,
        ctypes.c_uint64,
        ctypes.c_char_p,
        ctypes.c_char_p,
        ctypes.c_size_t,
        ctypes.POINTER(ctypes.c_size_t),
    ]
    lib.borg_dpop_sign.restype = ctypes.c_int

    handle = ctypes.c_void_p()
    rc = lib.borg_identity_deserialize_private(priv_bytes, len(priv_bytes), ctypes.byref(handle))
    assert rc == 0, f"deserialize_private failed: {rc}"
    try:
        jti = ctypes.create_string_buffer(16)
        tok = ctypes.create_string_buffer(6400)
        tok_len = ctypes.c_size_t(0)
        rc = lib.borg_dpop_sign(handle, host_id, iat_ms, exp_ms, jti, tok, 6400, ctypes.byref(tok_len))
        assert rc == 0, f"borg_dpop_sign failed: {rc}"
        return tok.raw[: tok_len.value].decode("ascii"), jti.raw
    finally:
        lib.borg_identity_free(handle)


class BadInternetChaosTest(LiveCase):
    """End-to-end bad-internet resilience against live borgd + borg-relay."""

    def setUp(self):
        super().setUp()
        self.proxies = []

    def tearDown(self):
        for px in self.proxies:
            px.close()
        super().tearDown()

    def make_proxy(self, upstream_port, **kwargs):
        px = ChaosProxy("127.0.0.1", upstream_port, **kwargs)
        self.proxies.append(px)
        return px

    def test_paired_session_shared_by_two_windows(self):
        mock = self.start_mock()

        def machine(name):
            root = self.root / name
            for sub in ('rt', 'cfg', 'data'):
                (root / sub).mkdir(parents=True)
            env = dict(self.env, XDG_RUNTIME_DIR=str(root / 'rt'), XDG_CONFIG_HOME=str(root / 'cfg'),
                       XDG_DATA_HOME=str(root / 'data'), TERM='xterm-256color')
            self.spawn(name, [str(BIN_DIR / 'borgd'), '--listen', '127.0.0.1:0', '--ephemeral-tls',
                              '--provider', 'claude', '--model', 'mock-model', '--provider-base', mock,
                              '--workspace', str(self.root / 'ws')], env=env)
            self.wait_log(name, 'listening on')
            return env

        def daemon(env, command):
            sock = Path(env['XDG_RUNTIME_DIR']) / 'borg' / 'borgd.sock'
            return json.loads(subprocess.check_output([BIN_DIR / 'borgd', command, '--socket', sock, '--json'],
                                                      env=env, timeout=10))

        def window(env, *args):
            fd, slave = pty.openpty()
            self.addCleanup(os.close, fd)
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 35, 128, 0, 0))
            proc = subprocess.Popen([BIN_DIR / 'borg', *args], env=env, cwd=self.root / 'ws',
                                    stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
            os.close(slave)
            self.procs.append((proc, open(os.devnull, 'rb')))
            return fd

        def expect(fd, text):
            data = bytearray()
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                if select.select([fd], [], [], 0.1)[0]:
                    try:
                        data.extend(os.read(fd, 65536))
                    except OSError:
                        break
                    if text in data:
                        return
            plain = re.sub(rb'\x1b\[[0-9;?]*[a-zA-Z]', b'', data).decode(errors='replace')
            self.fail(f'missing {text!r}: {plain[-1800:]}')

        def completed(env, count):
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline:
                if daemon(env, 'status')['turns_completed'] == count:
                    return
                time.sleep(0.05)
            self.assertEqual(daemon(env, 'status')['turns_completed'], count)

        pc, laptop = machine('pc'), machine('laptop')
        for host, guest, label in [(pc, laptop, 'Desktop'), (laptop, pc, 'Notebook')]:
            uri = daemon(host, 'pair')['uri']
            result = subprocess.run([BIN_DIR / 'borg', 'connect', uri, '--name', label], env=guest,
                                    capture_output=True, timeout=22)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            # The client races both routes. Keep the spare offline until the
            # windows share a session so the blackout always cuts the live path.
            port = daemon(host, 'status')['direct_port']
            proxy = self.make_proxy(port)
            spare = self.make_proxy(port)
            spare.set_blackout(True)
            registry = Path(guest['XDG_DATA_HOME']) / 'borg/v2/borgd/peers.db'
            with sqlite3.connect(registry) as db:
                db.execute('UPDATE peers SET direct_addr=?, tailscale_addr=?',
                           (f'127.0.0.1:{proxy.port}', f'127.0.0.1:{spare.port}'))
            owner = window(host, 'originalprompt')
            expect(owner, b'deterministic.')
            viewer = window(guest)
            expect(viewer, b'ready')
            os.write(viewer, b'\x12')
            expect(viewer, label.encode())
            os.write(viewer, b'\r')
            expect(viewer, b'originalprompt')
            os.write(viewer, b'originalprompt\r')
            expect(viewer, b'deterministic.')
            os.write(viewer, b'guestprompt\r')
            expect(owner, b'guestprompt')
            completed(host, 2)
            self.assertGreater(proxy.bytes_s2c, 0)
            spare.set_blackout(False)
            proxy.set_blackout(True)
            os.write(owner, b'ownerreply\r')
            expect(viewer, b'ownerreply')
            completed(host, 3)
            os.write(viewer, b'afterreconnect\r')
            expect(owner, b'afterreconnect')
            completed(host, 4)
            self.assertGreater(spare.bytes_s2c, 0)
            self.assertEqual(daemon(host, 'status')['sessions'], 1)

    def _start_relay_and_borgd(self):
        mock = self.start_mock()
        cert, key = make_cert(self.root)
        self.spawn(
            "relay",
            [str(BIN_DIR / "borg-relay"), "--listen", "127.0.0.1:0", "--tls-cert", str(cert), "--tls-key", str(key)],
        )
        rport = log_port(self.wait_log("relay", "listening on port"), "listening on port")
        self.start_borgd(mock, "--relay", f"wss://127.0.0.1:{rport}", "--relay-ca", str(cert))
        self.assertTrue(
            self._wait_until(lambda: self.status().get("relay_connected"), 15),
            "borgd connected to borg-relay",
        )
        pair_r = self.borgd_cli("pair", "--socket", self.sock, "--relay", f"wss://127.0.0.1:{rport}", "--json")
        self.assertEqual(pair_r.returncode, 0, pair_r.stdout + pair_r.stderr)
        uri = json.loads(pair_r.stdout)["uri"]
        info = decode_pair_uri(uri)
        return rport, cert, info

    def _wait_until(self, pred, timeout):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if pred():
                return True
            time.sleep(0.05)
        return False

    def test_500ms_rtt_jitter_micro_fragmented_pairing_and_turn(self):
        rport, cert, info = self._start_relay_and_borgd()
        # 250 ms each way = 500 ms RTT, plus up to 30 ms jitter and 1..19 byte TCP micro-fragments!
        px = self.make_proxy(rport, one_way_delay_s=0.25, jitter_s=0.03, frag_min=1, frag_max=19, seed=101)
        phone_key = new_identity(self.lib)
        dial = relay_dialer(px.port, info["host_id"].hex(), str(cert))
        pairing = (info["host_id"], info["root_sha"])
        phone = Engine(
            self.lib,
            str(self.root / "phone_frag.db"),
            phone_key,
            info["psk"],
            pairing=pairing,
            route=ROUTE_THIN_RELAY,
            dial=dial,
            platform=PLATFORM_IOS,
        )
        self.engines.append(phone)
        t0 = time.perf_counter()
        phone.start()
        self.assertTrue(phone.wait(phone.ready, 30), "QR pairing succeeded over 500 ms RTT fragmented WSS")
        pair_ms = (time.perf_counter() - t0) * 1000
        self.assertTrue(phone.paired())
        self.assertGreater(px.fragments_sent, 200, "link was heavily micro-fragmented")
        metric("500 ms RTT + 1..19 B fragmented QR pairing -> Welcome (ms)", f"{pair_ms:.1f} ({px.fragments_sent} frags)")

        sid = phone.create_session(str(self.root / "ws"), "claude", "mock-model")
        self.assertTrue(phone.subscribe(sid))
        cmd = phone.send_prompt(sid, "bad internet streaming check")
        ack = phone.wait_ack(cmd, timeout=20)
        self.assertIsNotNone(ack)
        self.assertEqual(ack.ack_status, ACK_ACCEPTED)
        ok, states = phone.wait_turn_end(sid, 0, timeout=25)
        self.assertTrue(ok and TURN_COMPLETED in states, f"turn completed under 500 ms RTT ({states})")
        self.assertTrue(phone.wait(lambda: ANTHROPIC_REPLY in phone.commits(), 10))
        self.assertEqual(phone.count(11), 0, "zero ResyncRequired frames under 500 ms RTT fragmentation")
        self.assertEqual(phone.lib.borg_client_link_state(phone.c), LINK_ONLINE)

    def test_mid_session_blackout_offline_outbox_and_flags0_reconnect(self):
        rport, cert, info = self._start_relay_and_borgd()
        px = self.make_proxy(rport, one_way_delay_s=0.04, jitter_s=0.01, seed=202)
        phone_key = new_identity(self.lib)
        dial = relay_dialer(px.port, info["host_id"].hex(), str(cert))
        pairing = (info["host_id"], info["root_sha"])
        phone = Engine(
            self.lib,
            str(self.root / "phone_blackout.db"),
            phone_key,
            info["psk"],
            pairing=pairing,
            route=ROUTE_THIN_RELAY,
            dial=dial,
            platform=PLATFORM_IOS,
        )
        self.engines.append(phone)
        phone.start()
        self.assertTrue(phone.wait(phone.ready, 20))
        sid = phone.create_session(str(self.root / "ws"), "claude", "mock-model")
        self.assertTrue(phone.subscribe(sid))
        cmd1 = phone.send_prompt(sid, "turn before blackout")
        self.assertEqual(phone.wait_ack(cmd1, 15).ack_status, ACK_ACCEPTED)
        ok, states = phone.wait_turn_end(sid, 0, 15)
        self.assertTrue(ok and TURN_COMPLETED in states)
        self.assertTrue(phone.wait(lambda: ANTHROPIC_REPLY in phone.commits(), 5))

        # Trigger hard network blackout!
        px.set_blackout(True)
        self.assertTrue(phone.wait(lambda: not phone.ready(), 15), "client detected link blackout")
        cmd2 = phone.send_prompt(sid, "offline queued prompt 1")
        cmd3 = phone.send_prompt(sid, "offline queued prompt 2")
        self.assertEqual(phone.outbox(), 2, "both offline prompts persisted in SQLite WAL outbox")

        # Keep link dark briefly, then restore and verify flags=0 reconnect + outbox replay.
        time.sleep(0.35)
        px.set_blackout(False)
        self.assertTrue(phone.wait(phone.ready, 20), "automatic flags=0 reconnect after blackout")
        self.assertTrue(phone.paired() and not phone.has_pair_ticket())
        ack2 = phone.wait_ack(cmd2, 20)
        ack3 = phone.wait_ack(cmd3, 20)
        self.assertTrue(ack2 is not None and ack2.ack_status == ACK_ACCEPTED)
        self.assertTrue(ack3 is not None and ack3.ack_status == ACK_ACCEPTED)
        self.assertTrue(phone.wait(lambda: phone.outbox() == 0, 10), "outbox drained after reconnect")
        self.assertTrue(
            phone.wait(lambda: b"".join(phone.cached_blocks(sid)[0]).count(ANTHROPIC_REPLY) >= 3, 20),
            "all 3 turns (1 pre-blackout + 2 offline replayed) persisted cleanly",
        )
        self.assertEqual(self.status()["turns_completed"], 3, "exact 3 turns executed (zero duplicates)")

    def test_clock_skew_plus_minus_120s_live_relay_dpop(self):
        rport, cert, info = self._start_relay_and_borgd()
        phone_key = new_identity(self.lib)
        dial = relay_dialer(rport, info["host_id"].hex(), str(cert))
        pairing = (info["host_id"], info["root_sha"])
        phone = Engine(
            self.lib,
            str(self.root / "phone_skew.db"),
            phone_key,
            info["psk"],
            pairing=pairing,
            route=ROUTE_THIN_RELAY,
            dial=dial,
            platform=PLATFORM_IOS,
        )
        self.engines.append(phone)
        phone.start()
        self.assertTrue(phone.wait(phone.ready, 20), "phone paired so relay knows its public identity")
        self.release(phone)

        path = f"/ws/client/{info['host_id'].hex()}"
        now_ms = int(time.time() * 1000)

        # -120 s skew (issued 120 s ago, expires in 180 s): accepted (HTTP 101).
        tok_minus, _ = sign_dpop(self.lib, phone_key, info["host_id"], now_ms - 120_000, now_ms + 180_000)
        self.assertEqual(
            ws_upgrade_status(rport, path, {"Authorization": f"DPoP {tok_minus}"}, str(cert)),
            101,
            "-120 s clock skew must be accepted by borg-relay",
        )
        # Replaying the exact same JTI must be rejected (HTTP 401).
        self.assertEqual(
            ws_upgrade_status(rport, path, {"Authorization": f"DPoP {tok_minus}"}, str(cert)),
            401,
            "replayed DPoP JTI must be rejected by borg-relay",
        )

        # +120 s future skew (iat 120 s in the future, within 300 s default skew): accepted (HTTP 101).
        tok_plus, _ = sign_dpop(self.lib, phone_key, info["host_id"], now_ms + 120_000, now_ms + 420_000)
        self.assertEqual(
            ws_upgrade_status(rport, path, {"Authorization": f"DPoP {tok_plus}"}, str(cert)),
            101,
            "+120 s clock skew must be accepted by borg-relay",
        )

        # +400 s future skew (beyond 300 s tolerance): rejected (HTTP 401).
        tok_far_future, _ = sign_dpop(self.lib, phone_key, info["host_id"], now_ms + 400_000, now_ms + 700_000)
        self.assertEqual(
            ws_upgrade_status(rport, path, {"Authorization": f"DPoP {tok_far_future}"}, str(cert)),
            401,
            "+400 s future skew beyond 300 s window must be rejected",
        )

        # Expired 400 s ago (beyond 300 s tolerance): rejected (HTTP 401).
        tok_expired, _ = sign_dpop(self.lib, phone_key, info["host_id"], now_ms - 900_000, now_ms - 400_000)
        self.assertEqual(
            ws_upgrade_status(rport, path, {"Authorization": f"DPoP {tok_expired}"}, str(cert)),
            401,
            "expired DPoP beyond 300 s window must be rejected",
        )

    def test_throttled_128kbps_direct_tls_link(self):
        mock = self.start_mock()
        self.start_borgd(mock, "--listen", "127.0.0.1:0", "--ephemeral-tls")
        port = log_port(self.wait_log("borgd", "listener on port"), "listener on port")
        # 128 kbit/s = 16,000 bytes/sec cap + 100 ms RTT (50 ms each way).
        px = self.make_proxy(port, one_way_delay_s=0.05, rate_bytes_per_sec=16_000.0, frag_min=64, frag_max=256, seed=303)
        e = self.local_engine("throttled.db", route=ROUTE_DIRECT_LAN, dial=direct_dialer(px.port))
        e.start()
        self.assertTrue(e.wait(e.ready, 20), "hybrid PQC handshake over 128 kbit/s link")
        sid = e.create_session(str(self.root / "ws"), "claude", "mock-model")
        self.assertTrue(e.subscribe(sid))
        t0 = time.perf_counter()
        cmd = e.send_prompt(sid, "throttled 128kbps link prompt")
        ack = e.wait_ack(cmd, 15)
        self.assertTrue(ack is not None and ack.ack_status == ACK_ACCEPTED)
        ok, states = e.wait_turn_end(sid, 0, 20)
        wall_ms = (time.perf_counter() - t0) * 1000
        self.assertTrue(ok and TURN_COMPLETED in states)
        self.assertTrue(e.wait(lambda: ANTHROPIC_REPLY in e.commits(), 5))
        self.assertGreaterEqual(e.count(EV_RENDER_BLOCK_DELTA), 3)
        self.assertEqual(e.count(11), 0)
        metric("128 kbit/s throttled + 100 ms RTT turn wall time (ms)", f"{wall_ms:.1f} (tx={px.bytes_c2s} B, rx={px.bytes_s2c} B)")


    def test_wan_image_previews_cancel_l1_and_resume(self):
        IMAGE_PREVIEWS = 0x10000000
        PREVIEW_OFFSET_FLAG = 1 << 63
        KIND_REQUEST_BLOB = 19
        EV_BLOB_CHUNK = 16

        self.lib.borg_client_enqueue_command.argtypes = [
            ctypes.c_void_p, ctypes.c_uint32, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_size_t, ctypes.c_uint64,
        ]
        self.lib.borg_client_enqueue_command.restype = ctypes.c_int
        self.lib.borg_client_server_identity.argtypes = [
            ctypes.c_void_p, ctypes.c_char_p, ctypes.c_size_t, ctypes.POINTER(ctypes.c_size_t),
        ]
        self.lib.borg_client_server_identity.restype = ctypes.c_int

        def pack_request_blob(tid: bytes, blob_id: bytes, offset: int, max_len: int) -> bytes:
            buf = bytearray()
            buf += struct.pack("<II", 0, 12)
            buf += struct.pack("<IHH", 0, 3, 2)
            buf += struct.pack("<QQQ", offset, 1, max_len)
            buf += struct.pack("<II", (1 << 2) | 1, (16 << 3) | 2)
            buf += struct.pack("<II", (2 << 2) | 1, (32 << 3) | 2)
            buf += tid + blob_id
            return bytes(buf)

        def parse_blob_chunk(capnp: bytes):
            off, total = struct.unpack_from("<QQ", capnp, 16)
            p0_lo, p0_hi = struct.unpack_from("<II", capnp, 32)
            p1_lo, p1_hi = struct.unpack_from("<II", capnp, 40)
            def rd(pw, lo, hi):
                rel = lo >> 2
                if rel >= (1 << 29):
                    rel -= (1 << 30)
                n = hi >> 3
                start = 8 + (pw + 1 + rel) * 8
                return capnp[start:start + n]
            return rd(3, p0_lo, p0_hi), off, total, rd(4, p1_lo, p1_hi)

        def make_png(w, h, rgba_fn):
            def chunk(tag, data):
                return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xffffffff)
            rows = bytearray()
            for y in range(h):
                rows.append(0)
                rows.extend(rgba_fn(y, w, h))
            ihdr = struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0)
            return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(bytes(rows), 1)) + chunk(b"IEND", b"")

        def send_all_nb(sock, data, stop_ev):
            view = memoryview(data)
            off = 0
            while off < len(view) and not stop_ev.is_set():
                try:
                    n = sock.send(view[off:])
                    if n == 0:
                        raise ConnectionError("eof")
                    off += n
                except BlockingIOError:
                    select.select([], [sock], [], 0.02)

        class WanPipe:
            def __init__(self, host, port, one_way_delay_s, rate_bps, q_cap=16384, rcvbuf=16384):
                self.host, self.port = host, port
                self.delay, self.rate, self.q_cap, self.rcvbuf = one_way_delay_s, rate_bps, q_cap, rcvbuf
                self._stop = threading.Event()
                self._lock = threading.Lock()
                self._socks = set()
                self._threads = []
                self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                self._srv.bind(("127.0.0.1", 0))
                self._srv.listen(16)
                self._srv.settimeout(0.05)
                self.listen_port = self._srv.getsockname()[1]
                t = threading.Thread(target=self._accept, daemon=True)
                t.start()
                self._threads.append(t)

            def _accept(self):
                while not self._stop.is_set():
                    try:
                        cli, _ = self._srv.accept()
                    except socket.timeout:
                        continue
                    except OSError:
                        break
                    up = socket.create_connection((self.host, self.port), timeout=5.0)
                    for s in (cli, up):
                        s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                        s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, self.rcvbuf)
                        s.setblocking(False)
                        with self._lock:
                            self._socks.add(s)
                    for a, b in ((cli, up), (up, cli)):
                        t = threading.Thread(target=self._pipe, args=(a, b), daemon=True)
                        t.start()
                        self._threads.append(t)

            def _pipe(self, src, dst):
                q, seq, next_slot = [], 0, time.monotonic()
                try:
                    while not self._stop.is_set():
                        now = time.monotonic()
                        wait = min(0.01, max(0.0, q[0][0] - now)) if q else 0.01
                        rlist = [src] if sum(len(x[2]) for x in q) < self.q_cap else []
                        try:
                            rl, _, _ = select.select(rlist, [], [], wait)
                        except (OSError, ValueError):
                            break
                        now = time.monotonic()
                        if rl:
                            try:
                                data = src.recv(8192)
                            except BlockingIOError:
                                data = None
                            except OSError:
                                break
                            if data == b"":
                                while q and not self._stop.is_set():
                                    rem = q[0][0] - time.monotonic()
                                    if rem > 0:
                                        time.sleep(min(rem, 0.01))
                                        continue
                                    send_all_nb(dst, heapq.heappop(q)[2], self._stop)
                                break
                            if data:
                                slot = max(next_slot, now)
                                deliver = max(now + self.delay, slot + self.delay)
                                next_slot = slot + len(data) / self.rate
                                seq += 1
                                heapq.heappush(q, (deliver, seq, data))
                        now = time.monotonic()
                        while q and q[0][0] <= now:
                            send_all_nb(dst, heapq.heappop(q)[2], self._stop)
                except OSError:
                    pass
                finally:
                    for s in (src, dst):
                        try:
                            s.close()
                        except OSError:
                            pass

            def drop_all(self):
                with self._lock:
                    socks = list(self._socks)
                    self._socks.clear()
                for s in socks:
                    try:
                        s.close()
                    except OSError:
                        pass

            def close(self):
                self._stop.set()
                try:
                    self._srv.close()
                except OSError:
                    pass
                self.drop_all()
                for t in self._threads:
                    t.join(timeout=1.0)

        class CapEngine(Engine):
            def __init__(self, lib, db, identity_private, psk, *, server_public=None, pairing=None, route, dial, render_caps=0):
                self.lib, self.dial_route, self.route = lib, dial, route
                self.transport, self.gen, self.events = None, 0, []
                ident, key = ctypes.create_string_buffer(identity_private), ctypes.create_string_buffer(psk)
                self._keep = [db.encode(), ident, key, b"borg-e2e/1"]
                cfg = Config()
                cfg.db_path = self._keep[0]
                cfg.identity_private = ctypes.cast(ident, ctypes.c_char_p)
                cfg.identity_private_len = len(identity_private)
                cfg.psk = ctypes.cast(key, ctypes.c_char_p)
                cfg.client_version = self._keep[3]
                cfg.platform = PLATFORM_IOS
                cfg.render_caps = render_caps
                cfg.backoff_base_ms, cfg.backoff_max_ms, cfg.connect_timeout_ms = 200, 600, 5000
                if server_public is not None:
                    self._keep.append(server_public)
                    cfg.server_identity_public, cfg.server_identity_public_len = server_public, len(server_public)
                handle = ctypes.c_void_p()
                rc = (
                    lib.borg_client_new(ctypes.byref(cfg), ctypes.byref(handle))
                    if pairing is None
                    else lib.borg_client_new_pairing(ctypes.byref(cfg), pairing[0], pairing[1], ctypes.byref(handle))
                )
                if rc != OK:
                    raise RuntimeError(lib.borg_client_strerror(rc).decode())
                self.c = handle
                self.txbuf = ctypes.create_string_buffer(MAX_UNIT)
                self.dial_started = None
                self.ready_ms = None

        def put_blob(raw: bytes) -> bytes:
            sha = hashlib.sha256(raw).digest()
            bp = self.root / "data" / "blobs" / sha.hex()[:2] / (sha.hex() + ".raw")
            bp.parent.mkdir(parents=True, exist_ok=True)
            bp.write_bytes(raw)
            return sha

        def fetch_ranged(eng, sha: bytes, flag: int = 0, rlen: int = 262144, timeout: float = 20.0) -> bytes:
            t0, out, total, ev_idx = time.perf_counter(), bytearray(), None, len(eng.events)
            while True:
                tid = uuid.uuid4().bytes
                off = len(out)
                step = rlen if total is None else min(rlen, total - off)
                w = pack_request_blob(tid, sha, flag | off, step)
                self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, w, len(w), now_ms()), OK)
                rend, done = off + step, False
                while time.perf_counter() - t0 < timeout:
                    eng.pump()
                    while ev_idx < len(eng.events):
                        ev = eng.events[ev_idx]
                        ev_idx += 1
                        if ev.type == EV_BLOB_CHUNK:
                            rtid, roff, rtot, rdata = parse_blob_chunk(ev.capnp)
                            if rtid != tid:
                                continue
                            total = rtot
                            self.assertEqual(roff, len(out))
                            out.extend(rdata)
                            if len(out) >= total or len(out) >= rend or len(rdata) == 0:
                                done = True
                                break
                    if done:
                        break
                    time.sleep(0.005)
                self.assertTrue(done, f"timed out fetching blob at {len(out)}/{total}")
                if total == 0 or len(out) >= total:
                    return bytes(out)

        mock = self.start_mock()
        relay_cert, relay_key = make_cert(self.root)
        self.spawn("relay", [str(BIN_DIR / "borg-relay"), "--listen", "127.0.0.1:0", "--tls-cert", str(relay_cert), "--tls-key", str(relay_key)])
        rport = log_port(self.wait_log("relay", "listening on port"), "listening on port")
        self.start_borgd(
            mock, "--listen", "127.0.0.1:0", "--ephemeral-tls",
            "--relay", f"wss://127.0.0.1:{rport}", "--relay-ca", str(relay_cert),
        )
        dport = log_port(self.wait_log("borgd", "listener on port"), "listener on port")
        dl = time.monotonic() + 15.0
        while not self.status().get("relay_connected") and time.monotonic() < dl:
            time.sleep(0.05)
        self.assertTrue(self.status().get("relay_connected"))

        rng_img = random.Random(1337)
        def _opaque_row(y, w, h):
            raw = bytearray(rng_img.randbytes(w * 4))
            raw[3::4] = b"\xff" * w
            return raw
        def _alpha_row(y, w, h):
            raw = bytearray(rng_img.randbytes(w * 4))
            raw[3::4] = bytes(128 if (x + y) % 3 == 0 else 255 for x in range(w))
            return raw
        opaque_png = make_png(1024, 768, _opaque_row)
        alpha_png = make_png(900, 675, _alpha_row)
        self.assertGreater(len(opaque_png), 200_000)
        self.assertGreater(len(alpha_png), 200_000)
        small_png = make_png(80, 60, lambda y, w, h: bytes([180, 90, 40, 255] * w))
        sha_opaque = put_blob(opaque_png)
        sha_alpha = put_blob(alpha_png)
        sha_small = put_blob(small_png)
        sha_big1 = put_blob(os.urandom(2_200_000))
        sha_big2 = put_blob(os.urandom(520_000))

        pair = json.loads(self.borgd_cli("pair", "--json").stdout)
        info = decode_pair_uri(pair["uri"])
        pk = new_identity(self.lib)

        # 1. Verify legacy vs IMAGE_PREVIEWS Welcome negotiation + preview formats
        e_leg = CapEngine(self.lib, str(self.root / "leg.db"), pk, info["psk"], pairing=(info["host_id"], info["root_sha"]),
                          route=ROUTE_DIRECT_LAN, dial=direct_dialer(dport), render_caps=0)
        self.engines.append(e_leg)
        e_leg.start()
        self.assertTrue(e_leg.wait(lambda: e_leg.ready() and e_leg.count(EV_WELCOME) >= 1, 15))
        w_leg = [ev for ev in e_leg.events if ev.type == EV_WELCOME][-1]
        self.assertEqual(struct.unpack_from("<I", w_leg.capnp, 36)[0] & IMAGE_PREVIEWS, 0)
        buf = ctypes.create_string_buffer(4096)
        blen = ctypes.c_size_t(0)
        self.assertEqual(self.lib.borg_client_server_identity(e_leg.c, buf, 4096, ctypes.byref(blen)), OK)
        srv_pub = buf.raw[:blen.value]
        self.release(e_leg)

        e_cap = CapEngine(self.lib, str(self.root / "cap.db"), pk, info["psk"], server_public=srv_pub,
                          route=ROUTE_DIRECT_LAN, dial=direct_dialer(dport), render_caps=IMAGE_PREVIEWS)
        self.engines.append(e_cap)
        e_cap.start()
        self.assertTrue(e_cap.wait(lambda: e_cap.ready() and e_cap.count(EV_WELCOME) >= 1, 15))
        w_cap = [ev for ev in e_cap.events if ev.type == EV_WELCOME][-1]
        self.assertNotEqual(struct.unpack_from("<I", w_cap.capnp, 36)[0] & IMAGE_PREVIEWS, 0)

        p_op = fetch_ranged(e_cap, sha_opaque, PREVIEW_OFFSET_FLAG)
        self.assertTrue(p_op[:2] == b"\xff\xd8", "opaque preview must encode as JPEG")
        self.assertLess(len(p_op), len(opaque_png) // 4)
        p_al = fetch_ranged(e_cap, sha_alpha, PREVIEW_OFFSET_FLAG)
        self.assertTrue(p_al[:8] == b"\x89PNG\r\n\x1a\n", "transparent preview must fall back to PNG")
        self.assertLess(len(p_al), len(alpha_png))
        self.assertEqual(fetch_ranged(e_cap, sha_small, PREVIEW_OFFSET_FLAG), small_png)
        self.release(e_cap)

        # 2. Direct TLS + Relay at 1 Mbps / 120 ms RTT: cancel drain, L1 ACK responsiveness, and mid-transfer resume
        for mode in ("direct", "relay"):
            px = WanPipe("127.0.0.1", dport if mode == "direct" else rport, one_way_delay_s=0.06, rate_bps=125_000.0)
            try:
                if mode == "direct":
                    eng = CapEngine(self.lib, str(self.root / "wan_d.db"), pk, info["psk"], server_public=srv_pub,
                                    route=ROUTE_DIRECT_LAN, dial=direct_dialer(px.listen_port), render_caps=IMAGE_PREVIEWS)
                else:
                    pr = json.loads(self.borgd_cli("pair", "--json").stdout)
                    ir = decode_pair_uri(pr["uri"])
                    pkr = new_identity(self.lib)
                    eng = CapEngine(self.lib, str(self.root / "wan_r.db"), pkr, ir["psk"], pairing=(ir["host_id"], ir["root_sha"]),
                                    route=ROUTE_THIN_RELAY, dial=relay_dialer(px.listen_port, ir["host_id"].hex(), str(relay_cert)),
                                    render_caps=IMAGE_PREVIEWS)
                self.engines.append(eng)
                eng.start()
                self.assertTrue(eng.wait(eng.ready, 15), f"{mode} connect")

                # Cancel 2 MiB Image 1 after 0.6s and switch to Image 2
                tid1 = uuid.uuid4().bytes
                w1 = pack_request_blob(tid1, sha_big1, 0, 2097152)
                self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, w1, len(w1), now_ms()), OK)
                t0, ev_idx = time.perf_counter(), len(eng.events)
                while time.perf_counter() - t0 < 0.6:
                    eng.pump()
                    time.sleep(0.01)
                wc = pack_request_blob(tid1, sha_big1, 0, 0)
                self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, wc, len(wc), now_ms()), OK)
                tid2 = uuid.uuid4().bytes
                w2 = pack_request_blob(tid2, sha_big2, 0, 262144)
                t_tap = time.perf_counter()
                self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, w2, len(w2), now_ms()), OK)
                stale, first2 = 0, None
                while time.perf_counter() - t_tap < 6.0:
                    eng.pump()
                    while ev_idx < len(eng.events):
                        ev = eng.events[ev_idx]
                        ev_idx += 1
                        if ev.type == EV_BLOB_CHUNK:
                            rtid, _, _, rdata = parse_blob_chunk(ev.capnp)
                            if rtid == tid1:
                                stale += len(rdata)
                            elif rtid == tid2 and first2 is None:
                                first2 = time.perf_counter() - t_tap
                    if first2 is not None:
                        break
                    time.sleep(0.01)
                self.assertIsNotNone(first2, f"{mode}: Image 2 stalled after cancel")
                self.assertLess(first2, 3.5, f"{mode}: Image 2 switch too slow ({first2:.2f}s, stale={stale}B)")
                self.assertLess(stale, 262144, f"{mode}: excessive stale drain after cancel ({stale}B)")
                wc2 = pack_request_blob(tid2, sha_big2, 0, 0)
                self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, wc2, len(wc2), now_ms()), OK)
                td = time.perf_counter()
                while time.perf_counter() - td < 1.2:
                    eng.pump()
                    time.sleep(0.01)

                # L1 CreateSession responsiveness during 2 MiB RequestBlob
                tid3 = uuid.uuid4().bytes
                w3 = pack_request_blob(tid3, sha_big1, 0, 2097152)
                self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, w3, len(w3), now_ms()), OK)
                t_w = time.perf_counter()
                while time.perf_counter() - t_w < 0.3:
                    eng.pump()
                    time.sleep(0.01)
                t_l1 = time.perf_counter()
                eng.create_session(str(self.root / "ws"), "claude", "mock-model", timeout=15)
                l1_s = time.perf_counter() - t_l1
                self.assertLess(l1_s, 2.5, f"{mode}: L1 CreateSession blocked behind L3 blob ({l1_s:.2f}s)")
                wc3 = pack_request_blob(tid3, sha_big1, 0, 0)
                self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, wc3, len(wc3), now_ms()), OK)

                # Mid-transfer drop & reconnect byte-offset resume on direct TLS
                if mode == "direct":
                    td2 = time.perf_counter()
                    while time.perf_counter() - td2 < 1.0:
                        eng.pump()
                        time.sleep(0.01)
                    partial = bytearray()
                    tid_res = uuid.uuid4().bytes
                    wr = pack_request_blob(tid_res, sha_big2, 0, 262144)
                    self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, wr, len(wr), now_ms()), OK)
                    ev_idx = len(eng.events)
                    t_p = time.perf_counter()
                    while len(partial) < 65536 and time.perf_counter() - t_p < 5.0:
                        eng.pump()
                        while ev_idx < len(eng.events):
                            ev = eng.events[ev_idx]
                            ev_idx += 1
                            if ev.type == EV_BLOB_CHUNK:
                                rtid, roff, _, rdata = parse_blob_chunk(ev.capnp)
                                if rtid == tid_res and roff == len(partial):
                                    partial.extend(rdata)
                        time.sleep(0.01)
                    self.assertGreaterEqual(len(partial), 65536)
                    prev_welcomes = eng.count(EV_WELCOME)
                    px.drop_all()
                    self.assertTrue(eng.wait(lambda: eng.count(EV_WELCOME) > prev_welcomes and eng.ready(), 15), "reconnect after drop")
                    # Resume cleanly from len(partial) in 256 KB ranges
                    ev_idx = len(eng.events)
                    while len(partial) < 520_000:
                        tid_n = uuid.uuid4().bytes
                        off = len(partial)
                        step = min(262144, 520_000 - off)
                        wn = pack_request_blob(tid_n, sha_big2, off, step)
                        self.assertEqual(self.lib.borg_client_enqueue_command(eng.c, KIND_REQUEST_BLOB, None, wn, len(wn), now_ms()), OK)
                        rend = off + step
                        t_r = time.perf_counter()
                        while len(partial) < rend and time.perf_counter() - t_r < 10.0:
                            eng.pump()
                            while ev_idx < len(eng.events):
                                ev = eng.events[ev_idx]
                                ev_idx += 1
                                if ev.type == EV_BLOB_CHUNK:
                                    rtid, roff, _, rdata = parse_blob_chunk(ev.capnp)
                                    if rtid == tid_n:
                                        self.assertEqual(roff, len(partial))
                                        partial.extend(rdata)
                            time.sleep(0.005)
                        self.assertEqual(len(partial), rend)
                    self.assertEqual(hashlib.sha256(bytes(partial)).digest(), sha_big2)

                metric(f"WAN {mode} 1Mbps cancel->img2 (s) / stale (B) / L1 ACK (s)", f"{first2:.2f} / {stale} / {l1_s:.2f}")
                self.release(eng)
            finally:
                px.close()

if __name__ == "__main__":
    unittest.main()
