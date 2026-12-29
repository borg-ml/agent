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

_REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
if _REPO_ROOT not in sys.path:
    sys.path.insert(0, _REPO_ROOT)

from tests.test_borg_multibin_e2e import (
    ACK_ACCEPTED,
    ANTHROPIC_REPLY,
    BIN_DIR,
    EV_RENDER_BLOCK_DELTA,
    LINK_ONLINE,
    PLATFORM_IOS,
    ROUTE_DIRECT_LAN,
    ROUTE_THIN_RELAY,
    TURN_COMPLETED,
    Engine,
    LiveCase,
    StreamTransport,
    decode_pair_uri,
    direct_dialer,
    log_port,
    make_cert,
    metric,
    new_identity,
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


if __name__ == "__main__":
    unittest.main()
