"""Borg Code Mode persistent Python worker.

Started by borgd with a bidirectional control fd (a socketpair end) named by
`--control-fd N` or BORG_CONTROL_FD. Without one, the worker takes over its
original stdin/stdout as the control pair. Either way fd 0 becomes /dev/null,
and user output is captured per cell, so frames stay clean. See protocol.py for
the framing and README.md for the message set.

Threads: a reader thread owns the control fd. It routes host_result frames to
waiting calls, answers ping/stats while a cell runs, turns cancel frames into
SIGUSR1, and exits the process on EOF. The main thread runs commands in order.
"""

import ast
import base64
import builtins
import contextlib
import contextvars
import io
import json
import os
import pickle
import queue
import signal
import sys
import threading
import time
import traceback
import types

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from borg_sdk import BorgCancelledError, BorgError, BorgSDK, CuaProxy
from protocol import FrameReader, FrameWriter, ProtocolError

OUTPUT_LIMIT = 1024 * 1024
LIVE_OUTPUT_LIMIT = 64 * 1024
CHECKPOINT_VERSION = 1
_STARTED = time.monotonic()
_EXCEPTION_GROUP = getattr(builtins, "BaseExceptionGroup", None)


def _set_parent_death_signal():
    """Die with SIGTERM when borgd dies, so a crashed host never orphans us."""
    if not sys.platform.startswith("linux"):
        return
    parent = os.getppid()
    try:
        import ctypes
        libc = ctypes.CDLL(None, use_errno=True)
        libc.prctl(1, signal.SIGTERM, 0, 0, 0)  # PR_SET_PDEATHSIG
    except (OSError, AttributeError):
        return
    if os.getppid() != parent:  # the parent died before prctl took effect
        os._exit(0)


def rss_bytes():
    try:
        with open("/proc/self/statm", "rb") as statm:
            return int(statm.read().split()[1]) * os.sysconf("SC_PAGE_SIZE")
    except (OSError, ValueError, IndexError):
        pass
    try:
        import resource
        peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
        return peak if sys.platform == "darwin" else peak * 1024
    except (ImportError, OSError):
        return 0


# --- cooperative cancellation -------------------------------------------------

class _Cancel:
    """Raises BorgCancelledError in the main thread, only inside user code.

    Signals that arrive while the worker writes a frame are deferred until
    the frame is complete, so cancellation never leaves half a frame.
    """

    def __init__(self):
        self.in_user = False
        self.critical = 0
        self.deferred = False

    def handler(self, signum, frame):
        if not self.in_user:
            return
        if self.critical:
            self.deferred = True
            return
        self.in_user = False
        raise BorgCancelledError(f"cancelled by {signal.Signals(signum).name}")

    @contextlib.contextmanager
    def guard(self):
        if threading.current_thread() is not threading.main_thread():
            yield
            return
        self.critical += 1
        try:
            yield
        finally:
            self.critical -= 1
            if not self.critical and self.deferred:
                self.deferred = False
                if self.in_user:
                    self.in_user = False
                    raise BorgCancelledError("cancelled")


# --- host bridge ----------------------------------------------------------------

class HostBridge:
    """Correlates host_call frames with host_result frames from the reader."""

    def __init__(self, writer):
        self.writer = writer
        self.checkpoints = {}
        self._lock = threading.Lock()
        self._next_id = 0
        self._waiters = {}

    def _register(self, waiter):
        with self._lock:
            self._next_id += 1
            call_id = f"c{self._next_id}"
            self._waiters[call_id] = waiter
            return call_id

    def _send(self, call_id, operation, arguments):
        try:
            self.writer.write({"type": "host_call", "id": call_id, "operation": operation, "arguments": arguments})
        except BaseException:
            with self._lock:
                self._waiters.pop(call_id, None)
            raise

    def call(self, operation, arguments):
        return _unwrap(self.call_many([(operation, arguments)])[0])

    def call_many(self, calls):
        slots = [_Slot() for _ in calls]
        ids = [self._register(slot) for slot in slots]
        try:
            for call_id, (operation, arguments) in zip(ids, calls):
                self._send(call_id, operation, arguments)
            for slot in slots:
                slot.event.wait()
            return [slot.outcome for slot in slots]
        finally:
            with self._lock:
                for call_id in ids:
                    self._waiters.pop(call_id, None)

    def call_async(self, operation, arguments):
        import asyncio
        loop = asyncio.get_running_loop()
        future = loop.create_future()
        call_id = self._register((loop, future))
        self._send(call_id, operation, arguments)
        return future

    def run_async(self, coroutine):
        return _run_async(coroutine)

    def deliver(self, message):
        with self._lock:
            waiter = self._waiters.pop(message.get("id"), None)
        if waiter is None:
            return  # the caller was cancelled; drop the late result
        outcome = (True, message.get("result")) if message.get("ok") \
            else (False, message.get("error", "Borg host call failed"))
        if isinstance(waiter, _Slot):
            waiter.outcome = outcome
            waiter.event.set()
        else:
            loop, future = waiter
            loop.call_soon_threadsafe(_settle_future, future, outcome)


class _Slot:
    __slots__ = ("event", "outcome")

    def __init__(self):
        self.event = threading.Event()
        self.outcome = None


def _unwrap(outcome):
    ok, payload = outcome
    if ok:
        return payload
    raise BorgError(payload)


def _settle_future(future, outcome):
    if future.done():
        return
    ok, payload = outcome
    if ok:
        future.set_result(payload)
    else:
        future.set_exception(BorgError(payload))


# --- output capture ---------------------------------------------------------------

class _Capture(io.TextIOBase):
    """Bounded per-cell buffer for one stream, mirrored live as output frames."""

    def __init__(self, stream, cell_id, emit, limit=OUTPUT_LIMIT):
        self.stream = stream
        self.cell_id = cell_id
        self.emit = emit
        self.limit = limit
        self.parts = []
        self.size = 0
        self.dropped = 0
        self.live_left = LIVE_OUTPUT_LIMIT
        self.pending = ""
        self._lock = threading.Lock()

    def writable(self):
        return True

    @property
    def encoding(self):
        return "utf-8"

    def isatty(self):
        return False

    def write(self, text):
        if not isinstance(text, str):
            raise TypeError(f"write() argument must be str, not {type(text).__name__}")
        with self._lock:
            room = self.limit - self.size
            kept = text[:room] if room > 0 else ""
            if kept:
                self.parts.append(kept)
                self.size += len(kept)
            self.dropped += len(text) - len(kept)
            if self.live_left > 0:
                preview = text[:self.live_left]
                self.live_left -= len(preview)
                self.pending += preview
                flush = "\n" in preview or len(self.pending) >= 4096 or self.live_left <= 0
            else:
                flush = False
            if flush:
                self._flush_live()
        return len(text)

    def _flush_live(self):
        if self.pending:
            text, self.pending = self.pending, ""
            self.emit({"type": "output", "id": self.cell_id, "stream": self.stream, "text": text})

    def flush(self):
        with self._lock:
            self._flush_live()

    def result(self):
        text = "".join(self.parts)
        if self.dropped:
            text += f"\n[borg: {self.stream} truncated, {self.dropped} characters dropped]\n"
        return text, bool(self.dropped)


# --- code execution ----------------------------------------------------------------

def _fresh_namespace():
    namespace = {"__name__": "__borg_runtime__", "__builtins__": __builtins__}
    sdk = BorgSDK(BRIDGE)
    namespace["borg"] = sdk
    namespace["cua"] = CuaProxy(sdk)
    namespace["BorgError"] = BorgError
    namespace["BorgCancelledError"] = BorgCancelledError
    return namespace


_EVENT_LOOP = None


def _run_async(coroutine):
    global _EVENT_LOOP
    import asyncio
    if _EVENT_LOOP is None or _EVENT_LOOP.is_closed():
        _EVENT_LOOP = asyncio.new_event_loop()
    asyncio.set_event_loop(_EVENT_LOOP)
    try:
        return _EVENT_LOOP.run_until_complete(coroutine)
    except BorgCancelledError:
        # The signal may have landed inside loop internals; start the next
        # cell on a clean loop rather than trusting this one.
        loop, _EVENT_LOOP = _EVENT_LOOP, None
        for task in asyncio.all_tasks(loop):
            task.cancel()
        with contextlib.suppress(BaseException):
            loop.close()
        coroutine.close()
        raise


def _run_code(source):
    """Run a cell; the value of a trailing expression is returned.

    Top-level await is allowed, and a coroutine value is awaited, as in the
    Rust worker (`async_fn()` on the last line returns its result).
    """
    flags = ast.PyCF_ALLOW_TOP_LEVEL_AWAIT
    # compile(), not ast.parse(): its frame would show in SyntaxError tracebacks.
    tree = compile(source, "<borg-runtime>", "exec", flags=ast.PyCF_ONLY_AST)
    tail = None
    if tree.body and isinstance(tree.body[-1], ast.Expr):
        tail = ast.Expression(tree.body.pop().value)
    value = None
    if tree.body:
        value = eval(compile(tree, "<borg-runtime>", "exec", flags=flags), NAMESPACE, NAMESPACE)
        if isinstance(value, types.CoroutineType):
            _run_async(value)
        value = None
    if tail is not None:
        value = eval(compile(tail, "<borg-runtime>", "eval", flags=flags), NAMESPACE, NAMESPACE)
        if isinstance(value, types.CoroutineType):
            value = _run_async(value)
    return value


_WORKER_GLOBALS = {id(globals())}


def _user_traceback(tb):
    """Keep user frames: from the first frame in NAMESPACE, minus worker frames."""
    import borg_sdk
    internal = _WORKER_GLOBALS | {id(vars(borg_sdk))}
    entries = []
    while tb is not None:
        entries.append(tb)
        tb = tb.tb_next
    start = next((i for i, entry in enumerate(entries) if entry.tb_frame.f_globals is NAMESPACE), 0)
    head = None
    for entry in reversed(entries[start:]):
        if id(entry.tb_frame.f_globals) not in internal:
            head = types.TracebackType(head, entry.tb_frame, entry.tb_lasti, entry.tb_lineno)
    return head


def _format_exception(error):
    pending, seen = [error], set()
    while pending:
        current = pending.pop()
        if current is None or id(current) in seen:
            continue
        seen.add(id(current))
        current.__traceback__ = None if isinstance(current, (BorgError, BorgCancelledError)) \
            else _user_traceback(current.__traceback__)
        pending += [current.__cause__, current.__context__]
        if _EXCEPTION_GROUP is not None and isinstance(current, _EXCEPTION_GROUP):
            pending += current.exceptions
    return "".join(traceback.format_exception(type(error), error, error.__traceback__))


def _json_value(value):
    try:
        json.dumps(value)
        return value
    except (TypeError, ValueError):
        return repr(value)


# User cells publish only inline PNGs, never the agent SDK's path-based host call.
_CELL_IMAGES: "contextvars.ContextVar[list | None]" = contextvars.ContextVar("cell_images", default=None)


def _show_image(data, caption=""):
    images = _CELL_IMAGES.get()
    if images is None:
        raise RuntimeError("show_image requires a running user cell")
    if isinstance(data, io.BytesIO):
        data = data.getbuffer()
    if not isinstance(data, (bytes, bytearray, memoryview)):
        raise TypeError("show_image expects PNG bytes, not a path")
    if not isinstance(caption, str) or len(caption.encode()) > 512:
        raise ValueError("image caption must be a string up to 512 UTF-8 bytes")
    size = memoryview(data).nbytes
    if len(images) >= 4 or size + sum(i[0] for i in images) > 4 * 1024 * 1024:
        raise ValueError("cell images exceed 4 images or 4 MiB")
    images.append((size, {"data": base64.b64encode(bytes(data)).decode("ascii"), "caption": caption}))


def cmd_eval(message):
    global EXECUTION_COUNT
    cell_id = message.get("id")
    out = _Capture("stdout", cell_id, _emit_quietly)
    err = _Capture("stderr", cell_id, _emit_quietly)
    previous = sys.stdout, sys.stderr
    sys.stdout, sys.stderr = out, err
    started = time.monotonic()
    EXECUTION_COUNT += 1
    response = {"ok": True, "value": None}
    runtime = message.get("runtime") or "python"
    if runtime != "python":
        sys.stdout, sys.stderr = previous
        return {"ok": False, "error_type": "RuntimeMismatch", "stdout": "", "stderr": "", "duration_ms": 0,
                "error": f"runtime {runtime!r} needs the Bun worker; this is the Python worker"}
    images = []
    if message.get("user_cell"):
        NAMESPACE["show_image"] = _show_image
        _CELL_IMAGES.set(images)
    try:
        try:
            CANCEL.in_user = True
            response["value"] = _run_code(message.get("code", ""))
        finally:
            CANCEL.in_user = False
    except BorgCancelledError as error:
        response = {"ok": False, "cancelled": True, "error_type": "cancelled", "error": _format_exception(error)}
    except BaseException as error:
        response = {"ok": False, "error_type": type(error).__name__, "error": _format_exception(error)}
    finally:
        if message.get("user_cell"):
            _CELL_IMAGES.set(None)
            NAMESPACE.pop("show_image", None)
        sys.stdout, sys.stderr = previous
    for capture in (out, err):
        capture.flush()
    response["stdout"], response["stdout_truncated"] = out.result()
    response["stderr"], response["stderr_truncated"] = err.result()
    response["duration_ms"] = int((time.monotonic() - started) * 1000)
    if response["ok"]:
        response["value"] = _json_value(response["value"])
        if images:
            response["cell_images"] = [image for _, image in images]
    images.clear()
    return response


def _emit_quietly(frame):
    try:
        WRITER.write(frame)
    except (OSError, ProtocolError):
        pass


def _json_exact(value):
    try:
        return json.loads(json.dumps(value, allow_nan=False)) == value
    except (TypeError, ValueError, RecursionError):
        return False


def cmd_checkpoint(message):
    """Snapshot user variables so an evicted worker can resume elsewhere.

    JSON-exact values travel as JSON, other picklable values as one pickle,
    modules as import names; everything else is skipped and reported.
    """
    plain, pickled, modules, saved, skipped = {}, {}, {}, [], []
    for name, value in NAMESPACE.items():
        if name.startswith("_") or name in RESERVED:
            continue
        if isinstance(value, types.ModuleType):
            modules[name] = value.__name__
        elif _json_exact(value):
            plain[name] = value
        else:
            try:
                pickle.dumps(value)
                pickled[name] = value
            except Exception as error:
                skipped.append({"name": name, "reason": f"{type(error).__name__}: {error}"[:200]})
                continue
        saved.append(name)
    checkpoints = {}
    for key, value in BRIDGE.checkpoints.items():
        if _json_exact(value):
            checkpoints[key] = value
        else:
            skipped.append({"name": f"checkpoint:{key}", "reason": "checkpoint state is not JSON"})
    state = {
        "version": CHECKPOINT_VERSION,
        "json": plain,
        "pickle": base64.b64encode(pickle.dumps(pickled)).decode("ascii") if pickled else None,
        "modules": modules,
        "checkpoints": checkpoints,
        "execution_count": EXECUTION_COUNT,
    }
    return {"ok": True, "state": state, "saved": sorted(saved), "skipped": skipped}


def cmd_restore(message):
    global EXECUTION_COUNT
    state = message.get("state")
    if not isinstance(state, dict) or state.get("version") != CHECKPOINT_VERSION:
        return {"ok": False, "error": "restore needs a version 1 checkpoint state object"}
    restored, skipped = [], []

    def bind(name, value):
        if isinstance(name, str) and name.isidentifier() and not name.startswith("_") and name not in RESERVED:
            NAMESPACE[name] = value
            restored.append(name)
        else:
            skipped.append({"name": str(name), "reason": "not a public identifier"})

    for name, module in (state.get("modules") or {}).items():
        try:
            bind(name, __import__(module, fromlist=["_"]))
        except Exception as error:
            skipped.append({"name": name, "reason": f"import {module}: {error}"[:200]})
    for name, value in (state.get("json") or {}).items():
        bind(name, value)
    if state.get("pickle"):
        if message.get("allow_pickle", True):
            for name, value in pickle.loads(base64.b64decode(state["pickle"])).items():
                bind(name, value)
        else:
            skipped.append({"name": "*pickle*", "reason": "allow_pickle is false"})
    BRIDGE.checkpoints.update(state.get("checkpoints") or {})
    EXECUTION_COUNT = max(EXECUTION_COUNT, int(state.get("execution_count") or 0))
    return {"ok": True, "restored": sorted(restored), "skipped": skipped}


def cmd_reset(message):
    global NAMESPACE
    NAMESPACE = _fresh_namespace()
    BRIDGE.checkpoints.clear()
    return {"ok": True}


def stats():
    return {
        "pid": os.getpid(),
        "rss_bytes": rss_bytes(),
        "execution_count": EXECUTION_COUNT,
        "busy": BUSY.is_set(),
        "uptime_ms": int((time.monotonic() - _STARTED) * 1000),
        "namespace_size": sum(1 for name in NAMESPACE if not name.startswith("_")),
        "python": sys.version.split()[0],
    }


COMMANDS = {"eval": cmd_eval, "checkpoint": cmd_checkpoint, "restore": cmd_restore, "reset": cmd_reset}
RESERVED = frozenset({"borg", "cua", "BorgError", "BorgCancelledError"})


def respond(message, body):
    frame = {"type": "result", "id": message.get("id"), "command": message.get("type"), **body,
             "rss_bytes": rss_bytes(), "execution_count": EXECUTION_COUNT}
    try:
        WRITER.write(frame)
    except ProtocolError as error:  # e.g. a 20 MiB return value
        WRITER.write({"type": "result", "id": message.get("id"), "command": message.get("type"),
                      "ok": False, "error_type": "ProtocolError", "error": str(error),
                      "rss_bytes": frame["rss_bytes"], "execution_count": EXECUTION_COUNT})


# --- reader thread and main loop -----------------------------------------------------

def reader_loop(reader, inbox):
    try:
        while True:
            message = reader.read()
            if message is None:
                break
            kind = message.get("type")
            if kind == "host_result":
                BRIDGE.deliver(message)
            elif kind == "ping":
                respond(message, {"ok": True, "pong": True})
            elif kind == "stats":
                respond(message, {"ok": True, **stats()})
            elif kind == "cancel":
                target = message.get("target")
                if BUSY.is_set() and (target is None or target == CURRENT.get("id")):
                    os.kill(os.getpid(), signal.SIGUSR1)
            else:
                inbox.put(message)
    except ProtocolError as error:
        print(f"borg_worker: control protocol error: {error}", file=sys.__stderr__, flush=True)
        os._exit(2)
    except OSError:
        pass
    # EOF: borgd is gone or dropped us. Exit now, even mid-cell.
    os._exit(0)


def main_loop(inbox):
    while True:
        message = inbox.get()
        kind = message.get("type")
        if kind == "shutdown":
            respond(message, {"ok": True})
            return
        command = COMMANDS.get(kind)
        if command is None:
            respond(message, {"ok": False, "error": f"unknown command {kind!r}"})
            continue
        CURRENT["id"] = message.get("id")
        BUSY.set()
        try:
            body = command(message)
        except BaseException as error:  # a stray cancel or a failing restore
            body = {"ok": False, "error_type": type(error).__name__, "error": _format_exception(error)}
        finally:
            BUSY.clear()
            CURRENT["id"] = None
        respond(message, body)


def _control_fd(argv):
    if "--control-fd" in argv:
        return int(argv[argv.index("--control-fd") + 1])
    if os.environ.get("BORG_CONTROL_FD"):
        return int(os.environ["BORG_CONTROL_FD"])
    return None


def _open_control(argv):
    """Return (read_fd, write_fd), keeping both away from fds 0/1/2."""
    fd = _control_fd(argv)
    if fd is not None:
        os.environ.pop("BORG_CONTROL_FD", None)
        os.set_inheritable(fd, False)
        read_fd = write_fd = fd
    else:
        read_fd, write_fd = os.dup(0), os.dup(1)
        with open(os.devnull, "wb") as sink:
            os.dup2(sink.fileno(), 1)
    with open(os.devnull, "rb") as source:
        os.dup2(source.fileno(), 0)
    return read_fd, write_fd


EXECUTION_COUNT = 0
BUSY = threading.Event()
CURRENT = {"id": None}
CANCEL = _Cancel()
WRITER = BRIDGE = None
NAMESPACE = {}


def main(argv=None):
    global WRITER, BRIDGE, NAMESPACE
    _set_parent_death_signal()
    read_fd, write_fd = _open_control(sys.argv[1:] if argv is None else argv)
    WRITER = FrameWriter(write_fd, guard=CANCEL.guard)
    BRIDGE = HostBridge(WRITER)
    NAMESPACE = _fresh_namespace()
    signal.signal(signal.SIGUSR1, CANCEL.handler)
    signal.signal(signal.SIGINT, CANCEL.handler)
    inbox = queue.Queue()
    threading.Thread(target=reader_loop, args=(FrameReader(read_fd), inbox), name="borg-control-reader",
                     daemon=True).start()
    WRITER.write({"type": "hello", "pid": os.getpid(), "protocol": 1, "python": sys.version.split()[0],
                  "rss_bytes": rss_bytes(), "execution_count": 0})
    main_loop(inbox)
    os._exit(0)


if __name__ == "__main__":
    main()
