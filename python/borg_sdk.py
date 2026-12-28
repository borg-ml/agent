"""The `borg` and `cua` objects installed in the Code Mode namespace.

Every method is a thin request to the host over a bridge supplied by the
worker. The bridge provides:

    call(operation, arguments) -> result           (raises BorgError)
    call_async(operation, arguments) -> Future     (inside a running loop)
    call_many([(operation, arguments), ...]) -> [(ok, result_or_error), ...]
    run_async(coroutine) -> result
    checkpoints: dict                              (worker-local checkpoint store)

Host operation names match the Rust Borg runtime so borgd can serve both.
"""

import os

__all__ = ["BorgCancelledError", "BorgError", "BorgSDK", "CuaProxy"]


class BorgError(RuntimeError):
    """A Borg capability refused or failed the call."""


class BorgCancelledError(BaseException):
    """The host cancelled the running cell. Derives from BaseException so a
    user's `except Exception:` cannot swallow the cancellation."""


_BATCH_ALIASES = {
    "read": "read_file",
    "write": "write_file",
    "edit": "edit_file",
    "search": "search_files",
    "list": "list_files",
    "ls": "list_files",
    "sh": "exec",
}
# Batch entries naming these host operations go straight to the host; any
# other name is a Borg tool routed through `borg_tool`.
_HOST_OPERATIONS = frozenset({
    "read_file", "write_file", "edit_file", "search_files", "list_files",
    "inspect_image", "show_preview", "capabilities", "mcp_call", "mcp_tools", "history",
    "runtime_status", "runtime_checkpoint", "runtime_restore",
    "retrieval_adapter", "plugin_store", "borg_tool",
})


def _tool_arguments(arguments=None, fields=None):
    if arguments is not None and not isinstance(arguments, dict):
        raise TypeError("Borg tool arguments must be an object")
    merged = {**({} if arguments is None else arguments), **(fields or {})}
    if "async_" in merged:
        if "async" in merged:
            raise TypeError("use either async_ or async, not both")
        merged["async"] = merged.pop("async_")
    return merged


def _flat_paths(paths):
    flat = []
    for item in paths:
        if isinstance(item, (list, tuple)):
            flat.extend(str(p) for p in item)
        else:
            flat.append(str(item))
    return flat


def _exec_arguments(command, kwargs):
    arguments = {"cmd": command} if isinstance(command, str) else command
    return _tool_arguments(arguments, kwargs)


def _route(operation, arguments):
    """Map a `borg.batch` entry to the host operation that serves it."""
    operation = _BATCH_ALIASES.get(operation, operation)
    if operation == "exec" and isinstance(arguments, str):
        arguments = {"cmd": arguments}
    arguments = _tool_arguments(arguments)
    if operation in _HOST_OPERATIONS:
        return operation, arguments
    return "borg_tool", {"name": operation, "arguments": arguments}


class _Calls:
    """Convenience methods shared by the sync `borg` and async `borg.aio`."""

    def call(self, operation, arguments=None, /, **fields):
        raise NotImplementedError

    def tool(self, name, arguments=None, /, **fields):
        return self.call("borg_tool", {"name": name, "arguments": _tool_arguments(arguments, fields)})

    def exec(self, command=None, **kwargs):
        """Run a shell command locally, or on a paired peer via `host="BigBorgus"` (optional `shell`, `cwd`, `timeout_ms`)."""
        return self.tool("exec", _exec_arguments(command, kwargs))

    sh = exec

    def list(self, path=".", limit=200):
        return self.call("list_files", {"path": path, "limit": limit})

    ls = list

    def read(self, path, **kwargs):
        return self.call("read_file", {"path": path, **kwargs})

    def search(self, pattern, **kwargs):
        return self.call("search_files", {"pattern": pattern, **kwargs})

    def write(self, path, content, overwrite=True, **kwargs):
        return self.call("write_file", {"path": path, "content": content, "overwrite": overwrite, **kwargs})

    def edit(self, path, old_text, new_text, **kwargs):
        return self.call("edit_file", {"path": path, "old_text": old_text, "new_text": new_text, **kwargs})

    def image(self, *paths, show=None, caption=None, **kwargs):
        """Inspect PNG/JPEG/WebP/GIF pixels. Defaults to show=True on top-level sessions (also displays in the human's transcript) and show=False in subagents; pass show=False to inspect privately."""
        extra = kwargs.pop("paths", ())
        extra_paths = (extra,) if isinstance(extra, str) else tuple(extra)
        arguments = {**kwargs, "paths": _flat_paths(paths + extra_paths)}
        if show is not None:
            arguments["show"] = bool(show)
        if caption is not None:
            arguments["caption"] = caption
        return self.call("inspect_image", arguments)

    def show_code(self, code, runtime="python"):
        """Publish source for review without executing it."""
        return self.tool("show_code", {"runtime": runtime, "code": code})

    def preview_html(self, html):
        """Inspect an isolated screenshot and return document height and untrusted console messages. Does not publish."""
        return self.call("preview_html", {"html": html})

    def show_html(self, html, *, snapshot=False):
        """Publish HTML source. Opt into a separate rendered PNG with snapshot=True."""
        if snapshot is True:
            return self.call("snapshot_html", {"html": html})
        return self.tool("show_html", {"html": html})

    def show_preview(self, path, *, caption=None):
        """Publish a read-only file preview for the human. Returns metadata, not the file."""
        arguments = {"path": os.fspath(path)}
        if caption is not None:
            arguments["caption"] = caption
        return self.call("show_preview", arguments)

    def show_image(self, *paths, caption=None, **kwargs):
        """Show images in the human's transcript and attach their pixels for you to inspect: show_image('a.png') or show_image(paths=[...])."""
        extra = kwargs.pop("paths", ())
        extra_paths = (extra,) if isinstance(extra, str) else tuple(extra)
        arguments = {**kwargs, "paths": _flat_paths(paths + extra_paths)}
        if caption is not None:
            arguments["caption"] = caption
        return self.tool("show_image", arguments)

    def tools(self, query=None, limit=10):
        """All available catalog/native tools, or ranked matches with schemas."""
        return self.call("capabilities", {} if query is None else {"query": query, "limit": limit})

    def mcp(self, name, arguments=None):
        return self.call("mcp_call", {"name": name, "arguments": {} if arguments is None else arguments})

    def mcp_tools(self):
        return self.call("mcp_tools", {})

    def __getattr__(self, name):
        # Any other attribute is a Borg capability: borg.<name>(**kwargs).
        if name.startswith("__"):
            raise AttributeError(name)
        return lambda arguments=None, /, **fields: self.tool(name, _tool_arguments(arguments, fields))


class AsyncBorg(_Calls):
    """Async mirror of `borg` for `await asyncio.gather(borg.aio.read(a), ...)`."""

    def __init__(self, bridge):
        self._bridge = bridge

    def call(self, operation, arguments=None, /, **fields):
        return self._bridge.call_async(operation, _tool_arguments(arguments, fields))

    async def batch(self, calls, *, return_exceptions=False):
        import asyncio
        return await asyncio.gather(*(self.call(*_route(*_batch_entry(item))) for item in calls),
                                    return_exceptions=return_exceptions)


def _batch_entry(item):
    if isinstance(item, dict):
        operation = item.get("operation") or item.get("name")
        arguments = item.get("arguments")
    elif isinstance(item, (tuple, list)) and 1 <= len(item) <= 2:
        operation = item[0]
        arguments = item[1] if len(item) == 2 else {}
    else:
        raise TypeError("each batch entry must be (name, arguments_dict), (name,), or {'name': ..., 'arguments': ...}")
    if not isinstance(operation, str) or not operation:
        raise TypeError("batch call name must be a non-empty string")
    return operation, arguments


class BorgSDK(_Calls):
    BorgError = BorgError
    CancelledError = BorgCancelledError

    def __init__(self, bridge):
        self._bridge = bridge
        self.aio = AsyncBorg(bridge)
        self.rlm = Rlm(self)

    def call(self, operation, arguments=None, /, **fields):
        return self._bridge.call(operation, _tool_arguments(arguments, fields))

    _call = call

    def batch(self, calls, *, return_exceptions=False, max_concurrency=32):
        """Dispatch `(name, arguments)` calls concurrently; results keep order.

        Names may be host operations or aliases (read, write, edit, search,
        list/ls, exec/sh) or any Borg tool. With return_exceptions=True a
        failed call yields its BorgError in place instead of raising.
        """
        routed = [_route(*_batch_entry(item)) for item in calls]
        wave = max(1, min(int(max_concurrency), 64))
        results = []
        for start in range(0, len(routed), wave):
            outcomes = self._bridge.call_many(routed[start:start + wave])
            for ok, payload in outcomes:
                if ok:
                    results.append(payload)
                elif return_exceptions:
                    results.append(BorgError(payload))
                else:
                    raise BorgError(payload)
        return results

    def generate_audio(self, prompt, seconds, out, *, seed=None, resume=False):
        """Use OpenAI Sound on the local Codex subscription. Save WAV, .dat and JSON without playback."""
        import borg_sound
        try:
            return borg_sound.generate(prompt, seconds, out, seed=seed, resume=resume)
        except borg_sound.SoundError as exc:
            raise BorgError(str(exc)) from None
        except Exception:
            # Never include temporary download URLs in a failed cell.
            raise BorgError("OpenAI Sound request or file verification failed; no automatic retry") from None

    def history(self, text=None, **kwargs):
        return self.call("history", {**({} if text is None else {"text": text}), **kwargs})

    def history_index(self, after_sequence=None, limit=None, **fields):
        arguments = after_sequence if isinstance(after_sequence, dict) else {
            **({} if after_sequence is None else {"after_sequence": after_sequence}),
            **({} if limit is None else {"limit": limit}),
        }
        return self.tool("history_index", _tool_arguments(arguments, fields))

    def semantic_search(self, query, **kwargs):
        """Read-only BorgSearch retrieval; hits are candidates, not evidence."""
        return self.call("mcp_call", {"name": "mcp__borg__search_documents",
                                      "arguments": {"query": query, **kwargs}})

    def _load_adapter(self, adapter_id, label):
        spec = self.call("retrieval_adapter", {"id": adapter_id})
        language = spec.get("manifest", {}).get("language")
        if language != "python":
            raise RuntimeError(f"retrieval adapter {adapter_id!r} uses {language!r}; execute it from a matching runtime")
        namespace = {"borg": self, "__name__": f"__borg_{label}_{adapter_id}__"}
        exec(compile(spec["source"], f"<retrieval-adapter:{adapter_id}>", "exec"), namespace, namespace)
        return spec, namespace

    def _settle(self, value):
        import inspect
        return self._bridge.run_async(value) if inspect.iscoroutine(value) else value

    def retrieval_adapter(self, adapter_id, query=None):
        _, namespace = self._load_adapter(adapter_id, "retriever")
        retrieve = namespace.get("retrieve")
        if not callable(retrieve):
            raise RuntimeError(f"retrieval adapter {adapter_id!r} has no retrieve(query) entrypoint")
        return self._settle(retrieve(query))

    def test_retrieval_adapter(self, adapter_id):
        spec, namespace = self._load_adapter(adapter_id, "retriever_test")
        tests = spec.get("tests")
        if not tests:
            return {"id": adapter_id, "tested": False, "reason": "no tests.source"}
        exec(compile(tests, f"<retrieval-adapter-tests:{adapter_id}>", "exec"), namespace, namespace)
        retrieve, test = namespace.get("retrieve"), namespace.get("test")
        if not callable(retrieve) or not callable(test):
            raise RuntimeError(f"retrieval adapter {adapter_id!r} must define retrieve and test")
        return {"id": adapter_id, "tested": True, "passed": True, "result": self._settle(test(retrieve, self))}

    def runtime_status(self):
        return self.call("runtime_status", {})

    def checkpoint(self, key, state):
        """Save `state` under `key`: in the worker (so worker checkpoints carry
        it across eviction) and durably with the host."""
        self._bridge.checkpoints[key] = state
        return self.call("runtime_checkpoint", {"key": key, "state": state})

    def restore(self, key=None):
        if key is not None and key in self._bridge.checkpoints:
            return self._bridge.checkpoints[key]
        return self.call("runtime_restore", {} if key is None else {"key": key})

    def extensions(self):
        return self.tool("list_extensions")

    def reload_extensions(self):
        return self.tool("reload_extensions")

    def workflows(self):
        return self.tool("list_workflows")

    def run_workflow(self, workflow, arguments=None, /, **fields):
        payload = _tool_arguments(arguments, fields)
        return self.tool("run_workflow", {"workflow": str(workflow), "arguments": payload})

    def ext(self, extension_id):
        return ExtensionHandle(self, extension_id)

    def environment(self, extension_id, server=None):
        return ExtensionEnvironment(self, extension_id, server)

    def storage(self, extension_id):
        return PluginStorage(self, extension_id)


def _identifier(value):
    return "".join(c if c.isalnum() or c == "_" else "_" for c in value)


class ExtensionHandle:
    def __init__(self, borg, extension_id):
        self.borg = borg
        self.extension_id = str(extension_id)

    def _wire(self, tool):
        name = str(tool)
        prefix = f"ext__{self.extension_id}__"
        return name if name.startswith(prefix) else f"{prefix}{name}"

    def call(self, tool, arguments=None, /, **fields):
        return self.borg.tool(self._wire(tool), _tool_arguments(arguments, fields))

    def workflow(self, name, arguments=None, /, **fields):
        wf = str(name)
        if ":" not in wf:
            wf = f"{self.extension_id}:{wf}"
        return self.borg.run_workflow(wf, _tool_arguments(arguments, fields))

    def __getattr__(self, name):
        if name.startswith("__"):
            raise AttributeError(name)
        return lambda arguments=None, /, **fields: self.call(name, arguments, **fields)


class ExtensionEnvironment:
    def __init__(self, borg, extension_id, server=None):
        self.borg = borg
        self.extension_id = str(extension_id)
        self.server = None if server is None else str(server)

    def _prefix(self):
        prefix = f"mcp__{_identifier(self.extension_id)}__"
        if self.server:
            prefix += f"{_identifier(self.server)}__"
        return prefix

    @staticmethod
    def _normalize_tool_name(value):
        return "".join(c if ("A" <= c <= "Z" or "a" <= c <= "z" or "0" <= c <= "9" or c in "_-") else "_"
                       for c in str(value))

    def tools(self):
        return [tool for tool in self.borg.mcp_tools() if tool.get("name", "").startswith(self._prefix())]

    def call(self, tool, arguments=None):
        name = str(tool)
        if not name.startswith("mcp__"):
            normalized = self._normalize_tool_name(name)
            matches = [c["name"] for c in self.tools()
                       if c["name"].endswith(f"__{name}") or c["name"].endswith(f"__{normalized}")]
            if len(matches) != 1:
                raise RuntimeError(f"environment tool {name!r} resolved to {len(matches)} tools")
            name = matches[0]
        else:
            name = self._normalize_tool_name(name)
            if not name.startswith(self._prefix()):
                raise RuntimeError(f"tool {tool!r} is outside this environment")
        return self.borg.mcp(name, arguments)

    def __getattr__(self, name):
        if name.startswith("__"):
            raise AttributeError(name)
        return lambda arguments=None: self.call(name, arguments)


class PluginStorage:
    def __init__(self, borg, extension_id):
        self.borg = borg
        self.extension_id = str(extension_id)

    def _op(self, operation, scope="session", **arguments):
        return self.borg.call("plugin_store", {"extension_id": self.extension_id, "scope": scope,
                                               "op": operation, **arguments})

    def get(self, key, scope="session"):
        return self._op("get", scope, key=key).get("entry")

    def list(self, prefix=None, scope="session", limit=200):
        arguments = {"limit": limit}
        if prefix is not None:
            arguments["prefix"] = prefix
        return self._op("list", scope, **arguments).get("entries", [])

    def commit(self, idempotency_key, writes=None, artifacts=None, provenance=None, scope="session"):
        return self._op("commit", scope, idempotency_key=idempotency_key,
                        writes=[] if writes is None else list(writes),
                        artifacts=[] if artifacts is None else list(artifacts),
                        provenance={} if provenance is None else provenance)

    def verify_artifact(self, artifact_id, scope="session"):
        return self._op("verify_artifact", scope, artifact_id=artifact_id)


class RlmHandle:
    def __init__(self, borg, snapshot):
        self.borg = borg
        self.snapshot = snapshot
        self.session_id = snapshot.get("session_id")
        self.task_name = snapshot.get("task_name")

    def __await__(self):
        async def ready():
            return self
        return ready().__await__()

    @property
    def _target(self):
        return self.task_name or self.session_id

    def refresh(self):
        for agent in self.borg.rlm.list():
            if agent.get("session_id") == self.session_id:
                self.snapshot = agent
                break
        return self

    def followup(self, message):
        return self.borg.tool("followup_task", {"target": self._target, "message": message})

    def interrupt(self):
        return self.borg.tool("interrupt_agent", {"target": self._target})

    def send(self, message):
        return self.borg.tool("send_message", {"target": self._target, "message": message})

    def wait(self, timeout_ms=None):
        return self.borg.tool("wait_agent", {} if timeout_ms is None else {"timeout_ms": timeout_ms})


class Rlm:
    def __init__(self, borg):
        self.borg = borg

    def __call__(self, message, task_name=None, **options):
        arguments = {"task_name": task_name or f"runtime-{os.urandom(6).hex()}", "message": str(message)}
        for key in ("provider", "model", "reasoning_effort"):
            if options.get(key) is not None:
                arguments[key] = options[key]
        return RlmHandle(self.borg, self.borg.tool("spawn_agent", arguments))

    def list(self, path_prefix=None):
        return self.borg.tool("list_agents", {} if path_prefix is None else {"path_prefix": path_prefix}).get("agents", [])

    run = __call__
    list_subagents = list


def _present(**options):
    return {key: value for key, value in options.items() if value is not None}


class CuaProxy:
    """`cua.<op>(...)` forwards to the host `computer_use` tool. Unlisted ops
    work too: `cua.start_display(...)` sends op="start_display"."""

    def __init__(self, borg):
        self._borg = borg

    def __call__(self, op, **arguments):
        return self._borg.tool("computer_use", {**arguments, "op": op})

    def __getattr__(self, op):
        if op.startswith("_"):
            raise AttributeError(op)
        return lambda **arguments: self(op, **arguments)

    def capabilities(self):
        return self("capabilities")

    def list_windows(self, display=None):
        return self("list_windows", **_present(display=display))

    def screenshot(self, scope, window_id=None, display=None):
        return self("screenshot", scope=scope, **_present(window_id=window_id, display=display))

    def launch(self, argv, **options):
        return self("launch", argv=list(argv), **options)

    def attach_display(self, display_id):
        return self("attach_display", display_id=display_id)

    def observe(self, window_id, **options):
        return self("observe", window_id=window_id, **options)

    def click(self, window_id, element_id, observation_id, confirmed=False):
        return self("click", window_id=window_id, element_id=element_id, observation_id=observation_id,
                    **({"confirmed": True} if confirmed else {}))

    def set_value(self, window_id, element_id, observation_id, text, confirmed=False):
        return self("set_value", window_id=window_id, element_id=element_id, observation_id=observation_id,
                    text=text, **({"confirmed": True} if confirmed else {}))

    def type_text(self, window_id, text):
        return self("type_text", window_id=window_id, text=text)

    def key(self, window_id, keys, **options):
        return self("key", window_id=window_id, keys=keys, **options)

    def pointer_click(self, window_id, **options):
        return self("pointer_click", window_id=window_id, **options)

    def pointer_move(self, window_id, dx=0, dy=0, **options):
        return self("pointer_move", window_id=window_id, dx=dx, dy=dy, **options)

    def scroll(self, window_id, dx=0, dy=0, **options):
        return self("scroll", window_id=window_id, dx=dx, dy=dy, **options)

    def drag(self, window_id, from_x, from_y, to_x, to_y, **options):
        return self("drag", window_id=window_id, from_x=from_x, from_y=from_y, to_x=to_x, to_y=to_y, **options)
