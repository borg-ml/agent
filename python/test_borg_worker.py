"""End-to-end tests: a fake borgd drives real worker processes over a socketpair."""

import os
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

from protocol import MAX_FRAME, FrameReader, ProtocolError, decode_body, encode_frame

WORKER = os.path.join(HERE, "borg_worker.py")


class Worker:
    """A worker process plus a minimal fake host speaking the frame protocol."""

    def __init__(self):
        self.sock, child = socket.socketpair()
        self.fd_log = tempfile.TemporaryFile()
        self.proc = subprocess.Popen([sys.executable, WORKER, "--control-fd", str(child.fileno())],
                                     pass_fds=[child.fileno()], stdout=self.fd_log, stderr=self.fd_log)
        child.close()
        self.sock.settimeout(15)
        self.next_id = 0
        self.host_calls = []
        self.outputs = []
        self.hello = self.recv()
        assert self.hello["type"] == "hello", self.hello

    def send(self, message):
        self.sock.sendall(encode_frame(message))

    def _exact(self, size):
        data = bytearray()
        while len(data) < size:
            chunk = self.sock.recv(size - len(data))
            if not chunk:
                raise EOFError("worker closed the control channel")
            data += chunk
        return bytes(data)

    def recv(self):
        (length,) = struct.unpack(">I", self._exact(4))
        return decode_body(self._exact(length))

    def request(self, kind, host=None, hold=1, **fields):
        """Send a command and serve host calls until its result arrives.

        Host calls are answered once `hold` of them are outstanding, in
        reverse order, which proves concurrent dispatch and id correlation.
        """
        self.next_id += 1
        request_id = f"r{self.next_id}"
        self.send({"type": kind, "id": request_id, **fields})
        held = []
        while True:
            message = self.recv()
            if message["type"] == "host_call":
                self.host_calls.append(message)
                held.append(message)
                if len(held) >= hold:
                    for call in reversed(held):
                        self.answer(call, host)
                    held = []
            elif message["type"] == "output":
                self.outputs.append(message)
            elif message["type"] == "result" and message["id"] == request_id:
                return message

    def answer(self, call, host):
        try:
            result = (host or default_host)(call["operation"], call["arguments"])
            self.send({"type": "host_result", "id": call["id"], "ok": True, "result": result})
        except Exception as error:
            self.send({"type": "host_result", "id": call["id"], "ok": False, "error": str(error)})

    def eval(self, code, host=None, hold=1):
        return self.request("eval", host=host, hold=hold, code=textwrap.dedent(code))

    def value(self, code, host=None, hold=1):
        result = self.eval(code, host, hold)
        assert result["ok"], result.get("error")
        return result["value"]

    def close(self):
        self.sock.close()
        try:
            self.proc.wait(5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.fd_log.close()


def default_host(operation, arguments):
    if operation == "read_file":
        if arguments["path"] == "missing":
            raise RuntimeError("read_file: NotFound: missing")
        return {"text": f"contents of {arguments['path']}"}
    if operation in ("runtime_checkpoint", "runtime_restore"):
        return {"stored": True}
    return {"operation": operation, "arguments": arguments}


class WorkerTest(unittest.TestCase):
    def setUp(self):
        self.worker = Worker()

    def tearDown(self):
        self.worker.close()

    def test_namespace_persists_across_cells(self):
        w = self.worker
        w.value("""
            import math
            counter = 41
            def bump(n):
                return n + 1
        """)
        self.assertEqual(w.value("bump(counter)"), 42)
        self.assertEqual(w.value("math.sqrt(16)"), 4.0)
        reply = w.request("stats")
        self.assertEqual(reply["execution_count"], 3)

    def test_top_level_await_and_gather(self):
        w = self.worker
        value = w.value("""
            import asyncio
            async def double(x):
                await asyncio.sleep(0.01)
                return 2 * x
            results = await asyncio.gather(*(double(i) for i in range(5)))
            sum(results)
        """)
        self.assertEqual(value, 20)
        texts = w.value("""
            pair = await asyncio.gather(borg.aio.read("a"), borg.aio.read("b"))
            [item["text"] for item in pair]
        """, hold=2)
        self.assertEqual(texts, ["contents of a", "contents of b"])
        self.assertEqual(w.value("double(4)"), 8)  # a coroutine value is awaited

    def test_output_is_captured_and_never_corrupts_frames(self):
        w = self.worker
        result = w.eval("""
            import os, subprocess, sys
            print("hello out")
            print("hello err", file=sys.stderr)
            os.write(1, b"\\x00\\x00\\x00\\x05raw fd bytes")
            subprocess.run(["sh", "-c", "echo child; echo child-err >&2"])
            'done'
        """)
        self.assertTrue(result["ok"], result.get("error"))
        self.assertEqual(result["value"], "done")
        self.assertEqual(result["stdout"], "hello out\n")
        self.assertEqual(result["stderr"], "hello err\n")
        self.assertIn({"type": "output", "id": result["id"], "stream": "stdout", "text": "hello out\n"},
                      w.outputs)
        w.fd_log.seek(0)
        self.assertIn(b"raw fd bytes", w.fd_log.read())
        big = w.eval("print('x' * (2 * 1024 * 1024))")
        self.assertTrue(big["stdout_truncated"])
        self.assertLess(len(big["stdout"]), 1024 * 1024 + 200)
        self.assertIn("[borg: stdout truncated", big["stdout"])
        self.assertEqual(w.value("1 + 1"), 2)

    def test_borg_capabilities_round_trip(self):
        w = self.worker
        self.assertEqual(w.value("borg.read('notes.md')['text']"), "contents of notes.md")
        echoed = w.value("borg.spawn_agent(task_name='t', message='hi', async_=True)")
        self.assertEqual(echoed, {"operation": "borg_tool", "arguments": {
            "name": "spawn_agent", "arguments": {"task_name": "t", "message": "hi", "async": True}}})
        w.value("cua.click('w1', 'e7', 'obs3', confirmed=True)")
        self.assertEqual(w.host_calls[-1]["arguments"], {"name": "computer_use", "arguments": {
            "window_id": "w1", "element_id": "e7", "observation_id": "obs3", "confirmed": True, "op": "click"}})
        w.value("borg.show_image('a.png', caption='c')")
        self.assertEqual(w.host_calls[-1]["arguments"]["name"], "show_image")
        # The Code Mode prompt documents the keyword form.
        w.value("borg.show_image(paths=['b.png'])")
        self.assertEqual(w.host_calls[-1]["arguments"]["arguments"], {"paths": ["b.png"]})
        w.value("borg.show_image(paths='single.png')")
        self.assertEqual(w.host_calls[-1]["arguments"]["arguments"], {"paths": ["single.png"]})
        # borg.image omits `show` when unspecified so daemon applies depth-based default.
        w.value("borg.image('a.png')")
        self.assertEqual(w.host_calls[-1]["operation"], "inspect_image")
        self.assertEqual(w.host_calls[-1]["arguments"], {"paths": ["a.png"]})
        w.value("borg.image('a.png', show=None)")
        self.assertEqual(w.host_calls[-1]["arguments"], {"paths": ["a.png"]})
        w.value("borg.image('a.png', show=False)")
        self.assertEqual(w.host_calls[-1]["arguments"], {"paths": ["a.png"], "show": False})
        w.value("borg.image('a.png', show=True, caption='cap')")
        self.assertEqual(w.host_calls[-1]["arguments"], {"paths": ["a.png"], "show": True, "caption": "cap"})
        w.value("borg.image(paths='single.png', show=False)")
        self.assertEqual(w.host_calls[-1]["arguments"], {"paths": ["single.png"], "show": False})

    def test_batch_dispatches_concurrently_and_propagates_errors(self):
        w = self.worker
        before = len(w.host_calls)
        results = w.value("""
            out = borg.batch([("read", {"path": "a"}), ("read", {"path": "missing"}),
                              ("exec", "ls")], return_exceptions=True)
            [r if not isinstance(r, BorgError) else "error: " + str(r) for r in out]
        """, hold=3)
        self.assertEqual(len(w.host_calls) - before, 3)
        self.assertEqual(results[0], {"text": "contents of a"})
        self.assertEqual(results[1], "error: read_file: NotFound: missing")
        self.assertEqual(results[2]["arguments"], {"name": "exec", "arguments": {"cmd": "ls"}})
        caught = w.value("""
            try:
                borg.read("missing")
            except borg.BorgError as error:
                caught = str(error)
            caught
        """)
        self.assertEqual(caught, "read_file: NotFound: missing")
        failed = w.eval("borg.read('missing')")
        self.assertFalse(failed["ok"])
        self.assertIn("BorgError: read_file: NotFound: missing", failed["error"])
        self.assertNotIn("borg_worker.py", failed["error"])

    def assert_cancel_preserves_namespace(self, code, cancel):
        w = self.worker
        w.value("kept = 'still here'")
        w.send({"type": "eval", "id": "long", "code": code})
        time.sleep(0.4)
        w.send({"type": "ping", "id": "p"})
        pong = w.recv()  # answered by the reader thread mid-cell
        self.assertEqual((pong["id"], pong["pong"]), ("p", True))
        cancel()
        result = w.recv()
        self.assertEqual(result["id"], "long")
        self.assertTrue(result["cancelled"], result)
        self.assertEqual(w.value("kept"), "still here")
        self.assertIsNone(w.proc.poll())

    def test_sigusr1_cancels_busy_loop(self):
        self.assert_cancel_preserves_namespace("while True:\n    pass",
                                               lambda: os.kill(self.worker.proc.pid, signal.SIGUSR1))

    def test_sigint_cancels_sleep_and_cannot_be_swallowed(self):
        code = "while True:\n    try:\n        import time; time.sleep(30)\n    except Exception:\n        pass"
        self.assert_cancel_preserves_namespace(code, lambda: os.kill(self.worker.proc.pid, signal.SIGINT))

    def test_cancel_frame_interrupts_async_cell(self):
        self.assert_cancel_preserves_namespace(
            "import asyncio\nawait asyncio.sleep(30)",
            lambda: self.worker.send({"type": "cancel"}))
        self.assertEqual(self.worker.value("await asyncio.sleep(0, 'loop ok')"), "loop ok")

    def test_cancel_while_waiting_on_host(self):
        w = self.worker
        w.value("kept = 1")
        w.send({"type": "eval", "id": "slow", "code": "borg.slow_tool()"})
        call = w.recv()
        self.assertEqual(call["type"], "host_call")
        os.kill(w.proc.pid, signal.SIGUSR1)
        result = w.recv()
        self.assertTrue(result["cancelled"])
        w.send({"type": "host_result", "id": call["id"], "ok": True, "result": "late"})  # dropped
        self.assertEqual(w.value("kept + 1"), 2)

    def test_checkpoint_restores_into_new_process(self):
        w = self.worker
        w.value("""
            import json as js
            numbers = [1, 2, 3]
            config = {"name": "borg", "nested": {"ok": True}}
            pair = (1, "two")
            keys = {1: "int key"}
            fn = lambda: 1
            handle = open(__import__("os").devnull)
            borg.checkpoint("progress", {"step": 7})
        """)
        snapshot = w.request("checkpoint")
        self.assertTrue(snapshot["ok"])
        self.assertEqual({s["name"] for s in snapshot["skipped"]}, {"fn", "handle"})
        fresh = Worker()
        try:
            restored = fresh.request("restore", state=snapshot["state"])
            self.assertTrue(restored["ok"], restored)
            self.assertEqual(set(restored["restored"]), {"js", "numbers", "config", "pair", "keys"})
            self.assertEqual(fresh.value("[numbers, config, pair, keys[1], js.dumps(1)]"),
                             [[1, 2, 3], {"name": "borg", "nested": {"ok": True}}, [1, "two"], "int key", "1"])
            self.assertEqual(fresh.value("type(pair).__name__"), "tuple")
            calls = len(fresh.host_calls)
            self.assertEqual(fresh.value("borg.restore('progress')"), {"step": 7})
            self.assertEqual(len(fresh.host_calls), calls)  # served from the worker
            self.assertGreaterEqual(restored["execution_count"], snapshot["execution_count"])
            refused = fresh.request("restore", state=snapshot["state"], allow_pickle=False)
            self.assertIn("*pickle*", {s["name"] for s in refused["skipped"]})
        finally:
            fresh.close()

    def test_reset_clears_namespace(self):
        w = self.worker
        w.value("gone = 1")
        self.assertTrue(w.request("reset")["ok"])
        self.assertIn("NameError", w.eval("gone")["error"])
        self.assertEqual(w.value("type(borg).__name__"), "BorgSDK")

    def test_every_response_reports_rss(self):
        w = self.worker
        self.assertGreater(w.hello["rss_bytes"], 1024 * 1024)
        result = w.eval("1")
        self.assertGreater(result["rss_bytes"], 1024 * 1024)
        self.assertEqual(result["execution_count"], 1)
        grown = w.eval("blob = bytearray(64 * 1024 * 1024)")
        self.assertGreater(grown["rss_bytes"], result["rss_bytes"] + 32 * 1024 * 1024)

    def test_oversized_result_is_refused_without_killing_worker(self):
        w = self.worker
        result = w.eval(f"'x' * {MAX_FRAME + 1}")
        self.assertFalse(result["ok"])
        self.assertEqual(result["error_type"], "ProtocolError")
        self.assertEqual(w.value("2 + 2"), 4)

    def test_shutdown_exits_cleanly(self):
        w = self.worker
        self.assertTrue(w.request("shutdown")["ok"])
        self.assertEqual(w.proc.wait(5), 0)


class LifecycleTest(unittest.TestCase):
    def test_eof_on_control_fd_exits_even_mid_cell(self):
        w = Worker()
        w.send({"type": "eval", "id": "spin", "code": "while True: pass"})
        time.sleep(0.3)
        w.sock.close()
        self.assertEqual(w.proc.wait(5), 0)
        w.fd_log.close()

    def test_oversized_incoming_frame_is_fatal(self):
        w = Worker()
        w.sock.sendall(struct.pack(">I", MAX_FRAME + 1))
        self.assertEqual(w.proc.wait(5), 2)
        w.close()

    def test_parent_death_kills_worker(self):
        # The control socket stays open here, so only PR_SET_PDEATHSIG can end the worker.
        if not sys.platform.startswith("linux"):
            self.skipTest("PR_SET_PDEATHSIG is Linux-only")
        ours, theirs = socket.socketpair()
        launcher = subprocess.Popen([sys.executable, "-c", textwrap.dedent(f"""
            import subprocess, sys, time
            subprocess.Popen([sys.executable, {WORKER!r}, "--control-fd", "{theirs.fileno()}"],
                             pass_fds=[{theirs.fileno()}])
            time.sleep(60)
        """)], pass_fds=[theirs.fileno()])
        theirs.close()
        try:
            self.assertTrue(select.select([ours], [], [], 10)[0])
            self.assertEqual(FrameReader(ours.fileno()).read()["type"], "hello")
        finally:
            launcher.kill()
            launcher.wait()
        ready = select.select([ours], [], [], 5)[0]
        self.assertTrue(ready, "worker outlived its parent")
        self.assertEqual(ours.recv(1), b"")
        ours.close()


class SoundTest(unittest.TestCase):
    def test_only_the_expected_files_and_origin(self):
        import borg_sound as sound

        with self.assertRaises(sound.SoundError):
            sound.pair([{"mimeType": "audio/wav", "name": "one.wav"},
                        {"mimeType": "application/octet-stream", "name": "two.dat"}], 1)
        for url in ("http://a.oaiusercontent.com/x", "https://a.oaiusercontent.com.evil.example/x",
                    "https://a.oaiusercontent.com@localhost/x", "file:///etc/hosts"):
            with self.assertRaises(sound.SoundError):
                sound.download({"_meta": {"openai/downloadUrl": url}, "size": 1})

    def test_ambiguous_submission_must_not_generate_twice(self):
        import borg_sound as sound
        from unittest.mock import patch

        with tempfile.TemporaryDirectory() as tmp, patch.object(sound, "sound") as session:
            out = os.path.join(tmp, "clip.wav")
            submit = session.return_value.__enter__.return_value.call
            submit.side_effect = TimeoutError
            with self.assertRaises(TimeoutError):
                sound.generate("rain", 1, out)
            with self.assertRaises(sound.SoundError):
                sound.generate("rain", 1, out)
            submit.assert_called_once()
            self.assertFalse(os.path.exists(out))


class ProtocolTest(unittest.TestCase):
    def read_from(self, data):
        r, w = os.pipe()
        os.write(w, data)
        os.close(w)
        try:
            return FrameReader(r).read()
        finally:
            os.close(r)

    def test_round_trip_and_clean_eof(self):
        self.assertEqual(self.read_from(encode_frame({"a": "ü"})), {"a": "ü"})
        self.assertIsNone(self.read_from(b""))

    def test_guards(self):
        with self.assertRaises(ProtocolError):
            encode_frame({"x": "y" * MAX_FRAME})
        with self.assertRaises(ProtocolError):
            self.read_from(struct.pack(">I", MAX_FRAME + 1))
        with self.assertRaises(ProtocolError):
            self.read_from(struct.pack(">I", 10) + b"{}")
        with self.assertRaises(ProtocolError):
            self.read_from(struct.pack(">I", 2) + b"[]")


if __name__ == "__main__":
    unittest.main()
