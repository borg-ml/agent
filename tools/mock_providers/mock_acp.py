#!/usr/bin/env python3
"""Deterministic, stdlib-only mock of the Antigravity ACP CLI (``agy acp``).

Speaks ACP v1 JSON-RPC 2.0 as NDJSON over stdio exactly as
docs/borg/providers_tools_contract.md §4.2/§4.4 describes: ``initialize``
(advertising ``promptCapabilities.image`` and
``_meta.antigravity.systemPrompt.append``), ``session/new`` (recording
``mcpServers`` and ``_meta``), ``session/set_mode``, ``session/set_model``,
``session/prompt``, the ``session/cancel`` notification, agent→client
``session/request_permission`` and an optional MCP client callback into the
``borg_agent`` MCP server passed in ``session/new``.

Scenarios (``--scenario`` or ``MOCK_ACP_SCENARIO``; a ``[[mock:<name>]]``
marker in a prompt overrides it for that turn):

``normal``                 thought + reply, ``end_turn``.
``permission``             tool_call → session/request_permission → result.
``steer``                  streams a pre-tool step, a tool call, then a second
                           step and holds it open until ``session/cancel``
                           (``cancelled``). The canceled step stays in history.
                           Only a session's first prompt holds; later prompts
                           (the steer) answer normally.
``cancel-omit-history``    same turn, but like real Antigravity the CANCELED
                           planner step is omitted from history. The next
                           prompt repeats the omitted reply unless the prompt
                           carries ``<already-shown-assistant-reply>`` holding
                           exactly that text.
``unsupported-client-method``  sends ``fs/read_text_file`` and reports the reply.
``mcp-callback``           calls ``--mcp-tool`` on the session's MCP server.
``permission-during-setup``    asks permission before answering session/new.

``_mock/state`` (agent extension method) returns recorded sessions, client
replies and continuity checks. ``--record PATH`` appends every frame as
``{"dir": "in"|"out", "msg": ...}`` NDJSON for tests that drive Borg itself.
The process exits 0 on stdin EOF and terminates any MCP children.
"""

import argparse
import json
import os
import queue
import re
import subprocess
import sys
import threading

SCENARIOS = ("normal", "permission", "steer", "cancel-omit-history", "unsupported-client-method",
             "mcp-callback", "permission-during-setup")
MARKER = re.compile(r"\[\[mock:([A-Za-z0-9_-]+)\]\]")
CONTINUITY = re.compile(r"<already-shown-assistant-reply>\n?(.*?)\n?</already-shown-assistant-reply>", re.S)
MODES = [{"id": "default", "name": "Default", "description": "Ask before acting"},
         {"id": "plan", "name": "Plan", "description": "Read-only planning"},
         {"id": "yolo", "name": "Full access", "description": "Never ask"}]
MUSE_MODES = [{"id": "allowAll", "name": "Allow all", "description": "Run every action without asking for approval"},
              {"id": "promptUnmatched", "name": "Ask before unmatched actions", "description": "Ask for approval when no permission rule covers the action"},
              {"id": "onRequest", "name": "Ask on request", "description": "Ask for approval only when the action requires it"},
              {"id": "denyUnmatched", "name": "Deny unmatched actions", "description": "Refuse any action no permission rule covers"}]
MUSE_MODELS = ["muse-wonder-1.0", "muse-wonder-full-1.0", "muse-ember-1.1", "muse-ember-1.0", "muse-spark-1.3", "muse-spark-1.2"]


def muse_config_options(session):
    return [{"category": "mode", "currentValue": session["mode"], "id": "mode", "name": "Mode",
             "options": MUSE_MODES, "type": "select"},
            {"category": "model", "currentValue": session["model"], "id": "model", "name": "Model",
             "options": [{"name": m, "value": m} for m in MUSE_MODELS], "type": "select"}]
MODELS = [{"modelId": m, "name": m} for m in
          ("gemini-3-pro", "gemini-3-pro-low", "gemini-3-pro-high", "gemini-3-flash",
           "gemini-4-neon", "gemini-4-neon-low", "gemini-4-neon-medium", "gemini-4-neon-high", "gemini-4-neon-xhigh")]
IMAGE_TYPES = {"image/png", "image/jpeg", "image/gif", "image/webp"}
PERMISSION_OPTIONS = [{"optionId": "proceed_once", "name": "Allow", "kind": "allow_once"},
                      {"optionId": "proceed_always", "name": "Always allow", "kind": "allow_always"},
                      {"optionId": "cancel", "name": "Reject", "kind": "reject_once"}]
PRE_TOOL_TEXT = "Let me look at the workspace first. "
STEER_STEP_TEXT = "The workspace has three files and the build is green."


class RpcError(Exception):
    def __init__(self, code, message, data=None):
        super().__init__(message)
        self.code, self.message, self.data = code, message, data


def dumps(obj):
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False)


class Agent:
    def __init__(self, args, out=sys.stdout):
        self.args = args
        self.out = out
        self.write_lock = threading.Lock()
        self.lock = threading.Lock()
        self.record = open(args.record, "a", encoding="utf-8") if args.record else None
        self.next_out_id = 0
        self.waiters = {}
        self.sessions = {}
        self.client_replies = []
        self.continuity = []
        self.children = []
        self.initialized = False

    # ---------------------------------------------------------------- framing
    def send(self, msg):
        line = dumps(msg)
        with self.write_lock:
            self.out.write(line + "\n")
            self.out.flush()
            if self.record:
                self.record.write(dumps({"dir": "out", "msg": msg}) + "\n")
                self.record.flush()

    def notify(self, sid, update):
        self.send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": update}})

    def chunk(self, sid, kind, text):
        self.notify(sid, {"sessionUpdate": kind, "content": {"type": "text", "text": text}})

    def ask(self, method, params, timeout=60):
        """Send an agent→client request and wait for the client's response."""
        with self.lock:
            rid = self.next_out_id
            self.next_out_id += 1
            box = self.waiters[rid] = queue.Queue(1)
        self.send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
        try:
            reply = box.get(timeout=timeout)
        except queue.Empty:
            reply = {"error": {"code": -32603, "message": "mock: client did not answer"}}
        with self.lock:
            self.waiters.pop(rid, None)
            self.client_replies.append({"method": method, "reply": reply})
        return reply

    def serve(self, stdin=sys.stdin):
        for line in stdin:
            line = line.strip()
            if not line:
                continue
            try:
                msg = json.loads(line)
            except ValueError:
                self.send({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}})
                continue
            if self.record:
                with self.write_lock:
                    self.record.write(dumps({"dir": "in", "msg": msg}) + "\n")
                    self.record.flush()
            if not isinstance(msg, dict) or msg.get("jsonrpc") != "2.0":
                self.send({"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "Invalid Request"}})
                continue
            if "method" not in msg:
                box = self.waiters.get(msg.get("id"))
                if box:
                    box.put({k: msg[k] for k in ("result", "error") if k in msg})
                continue
            if "id" not in msg:
                self.on_notification(msg["method"], msg.get("params") or {})
                continue
            threading.Thread(target=self.on_request, args=(msg,), daemon=True).start()
        self.shutdown()

    def shutdown(self):
        with self.lock:
            for session in self.sessions.values():
                session["cancel"].set()
            children, self.children = self.children, []
        for child in children:
            stop_child(child)
        if self.record:
            self.record.close()

    # ---------------------------------------------------------------- dispatch
    def on_notification(self, method, params):
        if method == "session/cancel":
            session = self.sessions.get(params.get("sessionId"))
            if session:
                session["cancel"].set()
                session["cancels"] += 1

    def on_request(self, msg):
        handler = {"initialize": self.initialize, "session/new": self.session_new,
                   "session/set_mode": self.set_mode, "session/set_model": self.set_model,
                   "session/set_config_option": self.set_config_option,
                   "session/prompt": self.prompt, "_mock/state": self.state}.get(msg["method"])
        try:
            if handler is None:
                raise RpcError(-32601, "Method not found", {"method": msg["method"]})
            if msg["method"] not in ("initialize", "_mock/state") and not self.initialized:
                raise RpcError(-32002, "not initialized")
            result = handler(msg.get("params") or {})
            self.send({"jsonrpc": "2.0", "id": msg["id"], "result": result})
        except RpcError as err:
            error = {"code": err.code, "message": err.message}
            if err.data is not None:
                error["data"] = err.data
            self.send({"jsonrpc": "2.0", "id": msg["id"], "error": error})

    def session(self, params):
        session = self.sessions.get(params.get("sessionId"))
        if session is None:
            raise RpcError(-32602, "Unknown session", {"sessionId": params.get("sessionId")})
        return session

    # ---------------------------------------------------------------- methods
    def initialize(self, params):
        if not isinstance(params.get("protocolVersion"), int):
            raise RpcError(-32602, "protocolVersion is required")
        self.initialized = True
        if self.args.vendor == "muse":
            return {"protocolVersion": 1,
                    "agentCapabilities": {"loadSession": True,
                                          "promptCapabilities": {"image": True, "audio": False, "embeddedContext": True},
                                          "mcpCapabilities": {"http": True, "sse": False}},
                    "authMethods": [],
                    "agentInfo": {"name": "mock-muse", "version": "1.0.0"}}
        return {"protocolVersion": 1,
                "agentCapabilities": {"loadSession": False,
                                      "promptCapabilities": {"image": True, "audio": False, "embeddedContext": True},
                                      "mcpCapabilities": {"http": False, "sse": False},
                                      "_meta": {"antigravity": {"systemPrompt": {"append": True}}}},
                "authMethods": [],
                "agentInfo": {"name": "mock-antigravity", "version": "1.0.0"}}

    def session_new(self, params):
        cwd = params.get("cwd")
        if not isinstance(cwd, str) or not os.path.isabs(cwd):
            raise RpcError(-32602, "cwd must be an absolute path")
        servers = params.get("mcpServers")
        if not isinstance(servers, list):
            raise RpcError(-32602, "mcpServers must be an array")
        for server in servers:
            if not isinstance(server, dict) or not server.get("name") or not server.get("command") \
                    or not isinstance(server.get("args", []), list) or not isinstance(server.get("env", []), list):
                raise RpcError(-32602, "invalid mcpServers entry", server)
        if self.args.scenario == "permission-during-setup":
            self.ask("session/request_permission", {"sessionId": "", "toolCall": {
                "toolCallId": "setup-1", "title": "Trust workspace", "kind": "other", "status": "pending"},
                "options": PERMISSION_OPTIONS})
        with self.lock:
            sid = f"mock-session-{len(self.sessions) + 1}"
            muse = self.args.vendor == "muse"
            self.sessions[sid] = {"cwd": cwd, "mcpServers": servers, "_meta": params.get("_meta"),
                                  "mode": "onRequest" if muse else self.args.initial_mode,
                                  "model": "muse-ember-1.1" if muse else MODELS[0]["modelId"],
                                  "configSets": [],
                                  "history": [], "prompts": [], "cancels": 0, "busy": False,
                                  "cancel": threading.Event()}
            session = self.sessions[sid]
        if muse:
            return {"sessionId": sid, "configOptions": muse_config_options(session),
                    "modes": {"currentModeId": "onRequest", "availableModes": MUSE_MODES}}
        return {"sessionId": sid,
                "modes": {"currentModeId": self.args.initial_mode, "availableModes": MODES},
                "models": {"currentModelId": MODELS[0]["modelId"], "availableModels": MODELS}}

    def set_mode(self, params):
        session = self.session(params)
        modes = MUSE_MODES if self.args.vendor == "muse" else MODES
        if params.get("modeId") not in {m["id"] for m in modes}:
            raise RpcError(-32602, "Unknown mode", {"modeId": params.get("modeId")})
        session["mode"] = params["modeId"]
        self.notify(params["sessionId"], {"sessionUpdate": "current_mode_update", "currentModeId": params["modeId"]})
        if self.args.vendor == "muse":
            self.notify(params["sessionId"], {"sessionUpdate": "config_option_update",
                                              "configOptions": muse_config_options(session)})
        return {}

    def set_model(self, params):
        if self.args.vendor == "muse":
            raise RpcError(-32601, "Method not found: `session/set_model`")
        session = self.session(params)
        if params.get("modelId") not in {m["modelId"] for m in MODELS}:
            raise RpcError(-32602, "Unknown model", {"modelId": params.get("modelId")})
        session["model"] = params["modelId"]
        return {}

    def set_config_option(self, params):
        if self.args.vendor != "muse":
            raise RpcError(-32601, "Method not found: `session/set_config_option`")
        session = self.session(params)
        config_id, value = params.get("configId"), params.get("value")
        if config_id == "model":
            if value not in MUSE_MODELS:
                raise RpcError(-32602, f"Invalid params: unknown model `{value}`")
            session["model"] = value
        elif config_id == "mode":
            if value not in {m["id"] for m in MUSE_MODES}:
                raise RpcError(-32602, f"Invalid params: this session offers no mode `{value}`")
            session["mode"] = value
            self.notify(params["sessionId"], {"sessionUpdate": "current_mode_update", "currentModeId": value})
        else:
            raise RpcError(-32602, f"Invalid params: this session offers no option `{config_id}`")
        session["configSets"].append({"configId": config_id, "value": value})
        return {"configOptions": muse_config_options(session)}

    def state(self, params):
        with self.lock:
            sessions = {sid: {k: v for k, v in s.items() if k not in ("cancel", "busy")}
                        for sid, s in self.sessions.items()}
            return {"scenario": self.args.scenario, "sessions": sessions,
                    "clientReplies": list(self.client_replies), "continuity": list(self.continuity)}

    def prompt(self, params):
        session = self.session(params)
        blocks = params.get("prompt")
        if not isinstance(blocks, list) or not blocks:
            raise RpcError(-32602, "prompt must be a non-empty array")
        texts = []
        for block in blocks:
            kind = block.get("type") if isinstance(block, dict) else None
            if kind == "text" and isinstance(block.get("text"), str):
                texts.append(block["text"])
            elif kind == "image":
                if block.get("mimeType") not in IMAGE_TYPES or not isinstance(block.get("data"), str):
                    raise RpcError(-32602, "invalid image block")
            elif kind not in ("resource_link", "resource"):
                raise RpcError(-32602, "unsupported content block", block)
        text = "\n".join(texts)
        with self.lock:
            if session["busy"]:
                raise RpcError(-32000, "a prompt is already running for this session")
            session["busy"] = True
            session["cancel"].clear()
            session["prompts"].append(blocks)
        try:
            found = MARKER.findall(text)
            scenario = found[-1] if found else self.args.scenario
            if scenario not in SCENARIOS:
                raise RpcError(-32602, f"unknown mock scenario {scenario!r}")
            return {"stopReason": self.turn(params["sessionId"], session, scenario, text)}
        finally:
            session["busy"] = False

    # ---------------------------------------------------------------- turns
    def turn(self, sid, session, scenario, text):
        history = session["history"]
        shown = CONTINUITY.search(text)
        request = MARKER.sub("", CONTINUITY.sub("", text)).strip()
        request = request.splitlines()[-1].strip() if request else ""
        entry = {"user": request, "steps": []}
        history.append(entry)
        omitted = next((h["omitted"] for h in reversed(history[:-1]) if h.get("omitted")), None)
        if omitted is not None:
            matched = bool(shown) and shown.group(1).strip() == omitted.strip()
            self.continuity.append({"omitted": omitted, "shown": shown.group(1) if shown else None,
                                    "deduplicated": matched})
            for h in history[:-1]:
                h.pop("omitted", None)
            if not matched:
                # The model never saw its canceled step, so it answers the old request again.
                self.chunk(sid, "agent_message_chunk", omitted)
                entry["steps"].append(omitted)
        self.chunk(sid, "agent_thought_chunk", "Considering the request.")
        reply = f"Mock {'Muse' if self.args.vendor == 'muse' else 'Antigravity'} reply to: {request[:80]}"
        if scenario in ("normal", "permission-during-setup", "steer", "cancel-omit-history"):
            if scenario == "normal" or len(history) > 1 or scenario == "permission-during-setup":
                return self.say(sid, entry, reply)
        if scenario == "permission":
            return self.permission_turn(sid, session, entry)
        if scenario in ("steer", "cancel-omit-history") and len(history) == 1:
            return self.steer_turn(sid, session, entry, omit=scenario == "cancel-omit-history")
        if scenario == "unsupported-client-method":
            answer = self.ask("fs/read_text_file", {"sessionId": sid, "path": os.path.join(session["cwd"], "README.md")})
            code = (answer.get("error") or {}).get("code")
            return self.say(sid, entry, f"Client answered fs/read_text_file with error {code}.")
        return self.mcp_turn(sid, session, entry)

    def say(self, sid, entry, text):
        for piece in re.findall(r"\S+\s*", text):
            self.chunk(sid, "agent_message_chunk", piece)
        entry["steps"].append(text)
        return "end_turn"

    def tool(self, sid, call_id, title, kind, raw_input):
        self.notify(sid, {"sessionUpdate": "tool_call", "toolCallId": call_id, "title": title, "kind": kind,
                          "status": "pending", "rawInput": raw_input, "locations": []})

    def tool_done(self, sid, call_id, status, text):
        self.notify(sid, {"sessionUpdate": "tool_call_update", "toolCallId": call_id, "status": status,
                          "content": [{"type": "content", "content": {"type": "text", "text": text}}]})

    def permission_turn(self, sid, session, entry):
        call = {"toolCallId": "call-1", "title": "Run `ls -la`", "kind": "execute", "status": "pending",
                "rawInput": {"command": "ls -la"}}
        self.tool(sid, call["toolCallId"], call["title"], call["kind"], call["rawInput"])
        if self.args.dangerously_skip_permissions:
            outcome = {"outcome": "selected", "optionId": "proceed_once"}
        else:
            answer = self.ask("session/request_permission",
                              {"sessionId": sid, "toolCall": call, "options": PERMISSION_OPTIONS})
            outcome = (answer.get("result") or {}).get("outcome") or {}
        if session["cancel"].is_set() or outcome.get("outcome") == "cancelled":
            self.tool_done(sid, "call-1", "failed", "Canceled.")
            return "cancelled"
        allowed = outcome.get("outcome") == "selected" and outcome.get("optionId") in ("proceed_once", "proceed_always")
        if allowed:
            self.tool_done(sid, "call-1", "completed", "README.md\nsrc\ntests")
            return self.say(sid, entry, "The command ran and listed three entries.")
        self.tool_done(sid, "call-1", "failed", "Permission denied by the user.")
        return self.say(sid, entry, "Permission was denied, so I did not run the command.")

    def steer_turn(self, sid, session, entry, omit):
        self.say(sid, entry, PRE_TOOL_TEXT)
        self.tool(sid, "call-1", "Read README.md", "read", {"path": "README.md"})
        self.tool_done(sid, "call-1", "completed", "# README")
        for piece in re.findall(r"\S+\s*", STEER_STEP_TEXT):
            self.chunk(sid, "agent_message_chunk", piece)
        if not session["cancel"].wait(self.args.hold_ms / 1000):
            entry["steps"].append(STEER_STEP_TEXT)
            return "end_turn"
        if omit:
            entry["omitted"] = STEER_STEP_TEXT  # CANCELED planner step: absent from history
        else:
            entry["steps"].append(STEER_STEP_TEXT)
        return "cancelled"

    def mcp_turn(self, sid, session, entry):
        servers = session["mcpServers"]
        server = next((s for s in servers if s["name"] == "borg_agent"), servers[0] if servers else None)
        call_id = "call-mcp-1"
        title = f"mcp__{server['name'] if server else 'none'}__{self.args.mcp_tool}"
        self.tool(sid, call_id, title, "other", self.args.mcp_args)
        if server is None:
            self.tool_done(sid, call_id, "failed", "no MCP server configured")
            return self.say(sid, entry, "No MCP server was available.")
        try:
            result = McpClient(server, self).call(self.args.mcp_tool, json.loads(self.args.mcp_args))
        except Exception as err:  # report any MCP failure as a failed tool call
            self.tool_done(sid, call_id, "failed", f"MCP error: {err}")
            return self.say(sid, entry, "The MCP tool call failed.")
        text = "".join(c.get("text", "") for c in result.get("content", []) if isinstance(c, dict))
        failed = bool(result.get("isError"))
        self.tool_done(sid, call_id, "failed" if failed else "completed", text)
        return self.say(sid, entry, f"MCP tool {self.args.mcp_tool} returned: {text[:200]}")


def stop_child(child):
    if child.poll() is None:
        try:
            child.stdin.close()
        except OSError:
            pass
        try:
            child.wait(2)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()


class McpClient:
    """Legacy (2024-11-05) stdio MCP client used for the borg_agent callback."""

    def __init__(self, server, agent):
        env = dict(os.environ)
        env.update({e["name"]: e["value"] for e in server.get("env", [])})
        self.proc = subprocess.Popen([server["command"], *server.get("args", [])], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, text=True)
        agent.children.append(self.proc)
        self.agent = agent
        self.next_id = 1

    def request(self, method, params):
        rid = self.next_id
        self.next_id += 1
        self.proc.stdin.write(dumps({"jsonrpc": "2.0", "id": rid, "method": method, "params": params}) + "\n")
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                raise RuntimeError(f"MCP server exited during {method}")
            msg = json.loads(line)
            if msg.get("id") == rid and "method" not in msg:
                if "error" in msg:
                    raise RuntimeError(f"{method}: {msg['error'].get('message')} ({msg['error'].get('code')})")
                return msg["result"]

    def call(self, tool, arguments):
        try:
            self.request("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                        "clientInfo": {"name": "mock-antigravity", "version": "1.0.0"}})
            self.proc.stdin.write(dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
            self.proc.stdin.flush()
            names = [t.get("name") for t in self.request("tools/list", {}).get("tools", [])]
            if tool not in names:
                raise RuntimeError(f"tool {tool!r} not advertised (have {names})")
            return self.request("tools/call", {"name": tool, "arguments": arguments})
        finally:
            stop_child(self.proc)
            if self.proc in self.agent.children:
                self.agent.children.remove(self.proc)


class AcpClient:
    """Minimal ACP client for driving this mock (or a real agent) from Python tests."""

    def __init__(self, argv, env=None):
        self.proc = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                     env=env, text=True)
        self.inbox = queue.Queue()
        self.transcript = []
        self.next_id = 1
        self.reader = threading.Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        for line in self.proc.stdout:
            self.inbox.put(json.loads(line))
        self.inbox.put(None)

    def send(self, msg):
        msg = dict({"jsonrpc": "2.0"}, **msg)
        self.transcript.append({"dir": "in", "msg": msg})
        self.proc.stdin.write(dumps(msg) + "\n")
        self.proc.stdin.flush()

    def recv(self, timeout=10):
        msg = self.inbox.get(timeout=timeout)
        if msg is None:
            raise EOFError("agent closed stdout")
        self.transcript.append({"dir": "out", "msg": msg})
        return msg

    def start(self, method, params):
        rid = self.next_id
        self.next_id += 1
        self.send({"id": rid, "method": method, "params": params})
        return rid

    def wait(self, rid, on_message=None, timeout=10):
        """Read until the response to ``rid``; ``on_message`` sees everything else and
        must return the result for agent→client requests (default: -32601)."""
        while True:
            msg = self.recv(timeout)
            if msg.get("id") == rid and "method" not in msg:
                if "error" in msg:
                    raise RpcError(msg["error"]["code"], msg["error"]["message"], msg["error"].get("data"))
                return msg["result"]
            answer = on_message(msg) if on_message else None
            if "method" in msg and "id" in msg:
                if answer is None:
                    self.send({"id": msg["id"], "error": {"code": -32601, "message": "Unsupported client method"}})
                else:
                    self.send({"id": msg["id"], "result": answer})

    def call(self, method, params, on_message=None, timeout=10):
        return self.wait(self.start(method, params), on_message, timeout)

    def close(self):
        if self.proc.stdin and not self.proc.stdin.closed:
            self.proc.stdin.close()
        try:
            return self.proc.wait(5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            return self.proc.wait()
        finally:
            self.reader.join(5)
            self.proc.stdout.close()


def main(argv=None):
    parser = argparse.ArgumentParser(description="Mock Antigravity ACP agent (NDJSON over stdio)")
    parser.add_argument("command", nargs="*", help="ignored (accepts `acp`, as in `agy acp`)")
    parser.add_argument("--scenario", default=os.environ.get("MOCK_ACP_SCENARIO", "normal"), choices=SCENARIOS)
    parser.add_argument("--vendor", default="antigravity", choices=("antigravity", "muse"))
    parser.add_argument("--sandbox", action="store_true")
    parser.add_argument("--dangerously-skip-permissions", action="store_true")
    parser.add_argument("--initial-mode", default=os.environ.get("MOCK_ACP_INITIAL_MODE", "default"),
                        choices=[m["id"] for m in MODES])
    parser.add_argument("--hold-ms", type=int, default=30000, help="steer scenarios: how long a step waits for cancel")
    parser.add_argument("--mcp-tool", default="runtime_exec")
    parser.add_argument("--mcp-args", default='{"code":"print(\\"mock\\")"}')
    parser.add_argument("--record", default=os.environ.get("MOCK_ACP_RECORD"))
    args = parser.parse_args(argv)
    Agent(args).serve()
    return 0


if __name__ == "__main__":
    sys.exit(main())
