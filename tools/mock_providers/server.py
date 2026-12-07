#!/usr/bin/env python3
"""Deterministic, stdlib-only mock of the HTTP endpoints Borg talks to.

Serves Anthropic Messages, OpenAI Responses / ChatGPT Codex, Chat Completions
(Perplexity / OpenAI-compatible), web search backends (Brave, Exa, Exa MCP,
Tavily, Firecrawl, Parallel, DuckDuckGo HTML) and push endpoints (APNs, FCM,
Google OAuth token) over HTTP/1.1 on 127.0.0.1.

Wire shapes follow docs/borg2/providers_tools_contract.md. Streams use chunked
transfer encoding; the ``truncate`` scenario drops the socket without the
terminating chunk so clients observe a mid-stream disconnect.

Scenario selection (first match wins):
  1. request header ``x-mock-scenario: <name>``
  2. the last ``[[mock:<name>]]`` marker anywhere in the request body
  3. the server default (``MockServer(scenario=...)``, ``--scenario``,
     ``POST /_mock/scenario {"scenario": ...}``)
  4. ``normal``

Control endpoints: ``GET /_mock/health``, ``GET /_mock/requests``,
``POST /_mock/reset``, ``POST /_mock/scenario``, ``POST /_mock/unregister``.

Programmatic use::

    with MockServer() as mock:
        url = mock.url            # http://127.0.0.1:<port>
        ...
        mock.requests             # recorded requests

CLI: ``python3 server.py [--port 0] [--scenario NAME] [--delay-ms N]
[--watch-stdin]`` prints one JSON line ``{"url": ..., "pid": ...}`` and serves
until SIGTERM/SIGINT (or stdin EOF with ``--watch-stdin``).
"""

import argparse
import base64
import hashlib
import html
import http.server
import json
import re
import signal
import socket
import sys
import threading
import time
import urllib.parse

CREATED_AT = 1767225600  # fixed epoch so every body is byte-stable
MARKER = re.compile(r"\[\[mock:([A-Za-z0-9_-]+)\]\]")
ALIASES = {
    "multi_tool": "tools", "tool": "tools", "reasoning_tool": "tools",
    "disconnect": "truncate", "429": "rate_limit", "529": "overloaded", "401": "auth",
}
ANTHROPIC_SCENARIOS = ("normal", "tools", "thinking", "rate_limit", "overloaded", "truncate", "auth", "stream_error")
RESPONSES_SCENARIOS = ("normal", "tools", "rate_limit", "auth", "truncate", "failed")
CHAT_SCENARIOS = ("normal", "tools", "rate_limit", "auth", "truncate")
SEARCH_SCENARIOS = ("normal", "empty", "rate_limit", "auth", "server_error")
NORMAL_TEXT = "Hello from the Borg mock provider. This reply is deterministic."
THINKING_TEXT = "The user wants a deterministic answer, so I will reply with the fixed text."
REASONING_SUMMARY = "**Planning**\n\nI should inspect the workspace before answering."
APNS_PUSH_TYPES = {"alert", "background", "voip", "complication", "fileprovider", "mdm",
                   "liveactivity", "pushtotalk", "location", "widgets"}


def dumps(obj):
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False)


def digest(*parts):
    h = hashlib.sha256()
    for part in parts:
        h.update(part if isinstance(part, bytes) else str(part).encode())
        h.update(b"\0")
    return h.hexdigest()


def tokens(text):
    return max(1, (len(text) + 3) // 4)


def words(text):
    return re.findall(r"\S+\s*", text) or [text]


def pieces(text, size):
    return [text[i:i + size] for i in range(0, len(text), size)] or [""]


def b64url_decode(part):
    return base64.urlsafe_b64decode(part + "=" * (-len(part) % 4))


def decode_jwt(token):
    """Return (header, claims, signature bytes) or None when malformed."""
    parts = token.split(".")
    if len(parts) != 3 or not all(parts):
        return None
    try:
        header = json.loads(b64url_decode(parts[0]))
        claims = json.loads(b64url_decode(parts[1]))
        signature = b64url_decode(parts[2])
    except ValueError:
        return None
    if not isinstance(header, dict) or not isinstance(claims, dict):
        return None
    return header, claims, signature


class Request:
    def __init__(self, method, target, headers=None, body=b""):
        split = urllib.parse.urlsplit(target)
        self.method = method
        self.path = split.path
        self.query = {k: v[-1] for k, v in urllib.parse.parse_qs(split.query, keep_blank_values=True).items()}
        self.headers = {k.lower(): v for k, v in (headers or {}).items()}
        self.raw = body if isinstance(body, bytes) else body.encode()
        self.text = self.raw.decode("utf-8", "replace")
        try:
            self.json = json.loads(self.text) if self.raw else None
        except ValueError:
            self.json = None
        self.form = {k: v[-1] for k, v in urllib.parse.parse_qs(self.text).items()} \
            if "x-www-form-urlencoded" in self.headers.get("content-type", "") else {}

    def bearer(self):
        value = self.headers.get("authorization", "")
        scheme, _, token = value.partition(" ")
        return token.strip() if scheme.lower() == "bearer" else ""

    def record(self):
        return {"method": self.method, "path": self.path, "query": self.query,
                "headers": self.headers, "body": self.json if self.json is not None else self.text}


class Reply:
    def __init__(self, status, body=b"", headers=None, content_type="application/json"):
        self.status = status
        self.body = body.encode() if isinstance(body, str) else body
        self.headers = dict(headers or {})
        self.headers.setdefault("content-type", content_type)


class Stream:
    """An SSE response. ``cut`` = number of chunks sent before the socket drops."""

    def __init__(self, chunks, headers=None, cut=None, status=200):
        self.status = status
        self.chunks = chunks
        self.cut = cut
        self.headers = dict(headers or {})
        self.headers.setdefault("content-type", "text/event-stream; charset=utf-8")
        self.headers.setdefault("cache-control", "no-cache")

    def body(self):
        return "".join(self.chunks[:self.cut]).encode()


def json_reply(status, obj, headers=None):
    return Reply(status, dumps(obj), headers)


class State:
    def __init__(self, scenario=None, delay_ms=0):
        self.lock = threading.Lock()
        self.scenario = scenario
        self.delay_ms = delay_ms
        self.requests = []
        self.cache_keys = set()
        self.unregistered = set()
        self.fcm_tokens = set()

    def cached(self, key):
        """True when this cache prefix was already seen (then a later read hits)."""
        with self.lock:
            hit = key in self.cache_keys
            self.cache_keys.add(key)
            return hit


class ScenarioError(Exception):
    pass


def scenario_for(req, state, allowed):
    name = req.headers.get("x-mock-scenario")
    if not name:
        found = MARKER.findall(req.text)
        name = found[-1] if found else state.scenario
    name = (name or "normal").strip().lower().replace("-", "_")
    name = ALIASES.get(name, name)
    if name not in allowed:
        raise ScenarioError(f"unknown scenario {name!r} for {req.path}; expected one of {', '.join(allowed)}")
    return name


# --------------------------------------------------------------------------- Anthropic

def anthropic_error(status, kind, message, rid, headers=None):
    hdrs = {"request-id": rid, "x-should-retry": "true" if status in (429, 529) else "false"}
    hdrs.update(headers or {})
    return json_reply(status, {"type": "error", "error": {"type": kind, "message": message}, "request_id": rid}, hdrs)


def anthropic_tool_results(messages):
    if not messages or messages[-1].get("role") != "user" or not isinstance(messages[-1].get("content"), list):
        return 0
    return sum(1 for block in messages[-1]["content"] if isinstance(block, dict) and block.get("type") == "tool_result")


def anthropic_message(body, scenario, state):
    raw = dumps(body)
    h = digest(raw, scenario)
    messages = body.get("messages") or []
    answered = anthropic_tool_results(messages)
    content, stop = [], "end_turn"
    if scenario == "thinking":
        signature = base64.b64encode(hashlib.sha256(("sig" + h).encode()).digest() * 2).decode()
        content.append({"type": "thinking", "thinking": THINKING_TEXT, "signature": signature})
    if answered:
        content.append({"type": "text", "text": f"Received {answered} tool result(s). Done."})
    elif scenario == "tools":
        content += [
            {"type": "text", "text": "I'll inspect both locations."},
            {"type": "tool_use", "id": "toolu_mock_" + h[:20], "name": "read_file", "input": {"path": "README.md"}},
            {"type": "tool_use", "id": "toolu_mock_" + h[20:40], "name": "search_files",
             "input": {"pattern": "TODO", "path": "src"}},
        ]
        stop = "tool_use"
    else:
        content.append({"type": "text", "text": NORMAL_TEXT})
    prefix = dumps([body.get("system"), body.get("tools")])
    prefix_tokens = tokens(prefix) if "cache_control" in raw else 0
    hit = prefix_tokens and state.cached(("anthropic", digest(body.get("model"), prefix)))
    out_text = "".join(b.get("text", b.get("thinking", "")) + (dumps(b["input"]) if "input" in b else "") for b in content)
    usage = {
        "input_tokens": tokens(dumps(messages)),
        "cache_creation_input_tokens": 0 if hit else prefix_tokens,
        "cache_read_input_tokens": prefix_tokens if hit else 0,
        "cache_creation": {"ephemeral_5m_input_tokens": 0 if hit else prefix_tokens, "ephemeral_1h_input_tokens": 0},
        "output_tokens": tokens(out_text),
        "service_tier": "standard",
    }
    return {"id": "msg_mock_" + h[:24], "type": "message", "role": "assistant", "model": body.get("model"),
            "content": content, "stop_reason": stop, "stop_sequence": None, "usage": usage}


def sse(event, data):
    return f"event: {event}\ndata: {dumps(data)}\n\n"


def anthropic_events(message):
    usage = message["usage"]
    start = dict(message, content=[], stop_reason=None, stop_sequence=None, usage=dict(usage, output_tokens=1))
    events = [sse("message_start", {"type": "message_start", "message": start}), sse("ping", {"type": "ping"})]
    for index, block in enumerate(message["content"]):
        kind = block["type"]
        if kind == "text":
            opening, deltas = {"type": "text", "text": ""}, [{"type": "text_delta", "text": w} for w in words(block["text"])]
        elif kind == "thinking":
            opening = {"type": "thinking", "thinking": "", "signature": ""}
            deltas = [{"type": "thinking_delta", "thinking": w} for w in words(block["thinking"])]
            deltas.append({"type": "signature_delta", "signature": block["signature"]})
        else:
            opening = {"type": "tool_use", "id": block["id"], "name": block["name"], "input": {}}
            deltas = [{"type": "input_json_delta", "partial_json": p} for p in [""] + pieces(dumps(block["input"]), 12)]
        events.append(sse("content_block_start", {"type": "content_block_start", "index": index, "content_block": opening}))
        events += [sse("content_block_delta", {"type": "content_block_delta", "index": index, "delta": d}) for d in deltas]
        events.append(sse("content_block_stop", {"type": "content_block_stop", "index": index}))
    events.append(sse("message_delta", {"type": "message_delta",
                                        "delta": {"stop_reason": message["stop_reason"], "stop_sequence": None},
                                        "usage": {k: usage[k] for k in ("input_tokens", "cache_creation_input_tokens",
                                                                        "cache_read_input_tokens", "output_tokens")}}))
    events.append(sse("message_stop", {"type": "message_stop"}))
    return events


def anthropic(req, state):
    rid = "req_mock_" + digest(req.raw)[:24]
    try:
        scenario = scenario_for(req, state, ANTHROPIC_SCENARIOS)
    except ScenarioError as err:
        return anthropic_error(400, "invalid_request_error", str(err), rid)
    if not req.headers.get("x-api-key") and not req.bearer():
        return anthropic_error(401, "authentication_error", "x-api-key header is required", rid)
    if scenario == "auth":
        return anthropic_error(401, "authentication_error", "OAuth token has expired", rid)
    if not req.headers.get("anthropic-version"):
        return anthropic_error(400, "invalid_request_error", "anthropic-version: header is required", rid)
    body = req.json
    if not isinstance(body, dict) or not body.get("model") or not isinstance(body.get("messages"), list) \
            or not isinstance(body.get("max_tokens"), int):
        return anthropic_error(400, "invalid_request_error", "model, messages and max_tokens are required", rid)
    if scenario == "rate_limit":
        return anthropic_error(429, "rate_limit_error", "Number of request tokens has exceeded your rate limit.",
                               rid, {"retry-after": "7", "anthropic-ratelimit-unified-status": "rejected"})
    if scenario == "overloaded":
        return anthropic_error(529, "overloaded_error", "Overloaded", rid)
    message = anthropic_message(body, scenario, state)
    headers = {"request-id": rid,
               "anthropic-ratelimit-unified-5h-utilization": "0.25",
               "anthropic-ratelimit-unified-5h-reset": str(CREATED_AT + 18000),
               "anthropic-ratelimit-unified-7d-utilization": "0.1",
               "anthropic-ratelimit-unified-7d-reset": str(CREATED_AT + 604800)}
    if not body.get("stream"):
        return json_reply(200, message, headers)
    events = anthropic_events(message)
    if scenario == "stream_error":
        events = events[:2] + [sse("error", {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}})]
    cut = None
    if scenario == "truncate":
        cut = next(i for i, e in enumerate(events) if '"text_delta"' in e) + 2
    return Stream(events, headers, cut)


# --------------------------------------------------------------------------- OpenAI Responses / Codex

def responses_error(status, error, headers=None):
    return json_reply(status, {"error": error}, headers)


def response_input_outputs(body):
    items = body.get("input")
    return sum(1 for i in items if isinstance(i, dict) and i.get("type") == "function_call_output") \
        if isinstance(items, list) else 0


def responses_object(body, scenario, state):
    h = digest(dumps(body), scenario)
    answered = response_input_outputs(body)
    output = []
    if scenario == "tools" and not answered:
        output.append({"id": "rs_mock_" + h[:24], "type": "reasoning",
                       "summary": [{"type": "summary_text", "text": REASONING_SUMMARY}],
                       "encrypted_content": "gAAAAAmock" + h[:32]})
        output.append({"id": "fc_mock_" + h[:24], "type": "function_call", "status": "completed",
                       "arguments": dumps({"cmd": "ls -la", "workdir": "."}), "call_id": "call_mock_" + h[24:44],
                       "name": "exec"})
    else:
        text = f"Received {answered} tool output(s). Done." if answered else NORMAL_TEXT
        output.append({"id": "msg_mock_" + h[:24], "type": "message", "status": "completed", "role": "assistant",
                       "content": [{"type": "output_text", "annotations": [], "logprobs": [], "text": text}]})
    prefix = dumps([body.get("instructions"), body.get("tools")])
    prefix_tokens = tokens(prefix)
    hit = state.cached(("responses", body.get("prompt_cache_key") or digest(body.get("model"), prefix)))
    input_tokens = tokens(dumps(body.get("input"))) + prefix_tokens
    reasoning_tokens = tokens(REASONING_SUMMARY) if scenario == "tools" and not answered else 0
    output_tokens = tokens(dumps(output)) + reasoning_tokens
    return {
        "id": "resp_mock_" + h[:24], "object": "response", "created_at": CREATED_AT, "status": "completed",
        "error": None, "incomplete_details": None, "instructions": body.get("instructions"),
        "model": body.get("model"), "output": output, "parallel_tool_calls": body.get("parallel_tool_calls", True),
        "reasoning": body.get("reasoning"), "store": body.get("store", False), "tool_choice": body.get("tool_choice", "auto"),
        "tools": body.get("tools", []), "prompt_cache_key": body.get("prompt_cache_key"),
        "usage": {"input_tokens": input_tokens, "input_tokens_details": {"cached_tokens": prefix_tokens if hit else 0},
                  "output_tokens": output_tokens, "output_tokens_details": {"reasoning_tokens": reasoning_tokens},
                  "total_tokens": input_tokens + output_tokens},
    }


def responses_events(resp, failed=False):
    seq = [0]

    def ev(kind, **fields):
        data = {"type": kind, "sequence_number": seq[0]}
        data.update(fields)
        seq[0] += 1
        return sse(kind, data)

    pending = dict(resp, status="in_progress", output=[], usage=None)
    events = [ev("response.created", response=pending), ev("response.in_progress", response=pending)]
    if failed:
        error = {"code": "server_error", "message": "The model failed to generate a response."}
        events.append(ev("response.failed", response=dict(pending, status="failed", error=error)))
        return events
    for oi, item in enumerate(resp["output"]):
        iid = item["id"]
        if item["type"] == "message":
            text = item["content"][0]["text"]
            part = {"type": "output_text", "annotations": [], "logprobs": [], "text": ""}
            events.append(ev("response.output_item.added", output_index=oi,
                             item=dict(item, status="in_progress", content=[])))
            events.append(ev("response.content_part.added", item_id=iid, output_index=oi, content_index=0, part=part))
            events += [ev("response.output_text.delta", item_id=iid, output_index=oi, content_index=0, delta=w, logprobs=[])
                       for w in words(text)]
            events.append(ev("response.output_text.done", item_id=iid, output_index=oi, content_index=0, text=text, logprobs=[]))
            events.append(ev("response.content_part.done", item_id=iid, output_index=oi, content_index=0,
                             part=dict(part, text=text)))
        elif item["type"] == "reasoning":
            text = item["summary"][0]["text"]
            events.append(ev("response.output_item.added", output_index=oi,
                             item={"id": iid, "type": "reasoning", "summary": []}))
            events.append(ev("response.reasoning_summary_part.added", item_id=iid, output_index=oi, summary_index=0,
                             part={"type": "summary_text", "text": ""}))
            events += [ev("response.reasoning_summary_text.delta", item_id=iid, output_index=oi, summary_index=0, delta=w)
                       for w in words(text)]
            events.append(ev("response.reasoning_summary_text.done", item_id=iid, output_index=oi, summary_index=0, text=text))
            events.append(ev("response.reasoning_summary_part.done", item_id=iid, output_index=oi, summary_index=0,
                             part={"type": "summary_text", "text": text}))
        else:
            events.append(ev("response.output_item.added", output_index=oi,
                             item=dict(item, status="in_progress", arguments="")))
            events += [ev("response.function_call_arguments.delta", item_id=iid, output_index=oi, delta=p)
                       for p in pieces(item["arguments"], 10)]
            events.append(ev("response.function_call_arguments.done", item_id=iid, output_index=oi,
                             arguments=item["arguments"]))
        events.append(ev("response.output_item.done", output_index=oi, item=item))
    events.append(ev("response.completed", response=resp))
    return events


def responses(req, state):
    codex = req.path.startswith("/backend-api/")
    try:
        scenario = scenario_for(req, state, RESPONSES_SCENARIOS)
    except ScenarioError as err:
        return responses_error(400, {"message": str(err), "type": "invalid_request_error", "param": None, "code": None})
    token = req.bearer()
    if not token or scenario == "auth":
        if codex:
            return responses_error(401, {"message": "Provided authentication token is expired. Please try signing in again.",
                                         "type": "invalid_request_error", "param": None, "code": "token_expired"})
        return responses_error(401, {"message": "Incorrect API key provided.", "type": "invalid_request_error",
                                     "param": None, "code": "invalid_api_key"})
    if codex and not req.headers.get("chatgpt-account-id"):
        return responses_error(400, {"message": "Missing ChatGPT-Account-Id header", "type": "invalid_request_error",
                                     "param": None, "code": None})
    body = req.json
    if not isinstance(body, dict) or not body.get("model") or "input" not in body:
        return responses_error(400, {"message": "model and input are required", "type": "invalid_request_error",
                                     "param": None, "code": None})
    if scenario == "rate_limit":
        if codex:
            return responses_error(429, {"type": "usage_limit_reached", "message": "The usage limit has been reached",
                                         "plan_type": "pro", "resets_in_seconds": 7}, {"retry-after": "7"})
        return responses_error(429, {"message": "Rate limit reached for requests.", "type": "requests", "param": None,
                                     "code": "rate_limit_exceeded"}, {"retry-after": "7"})
    resp = responses_object(body, scenario, state)
    headers = {"x-request-id": "req_mock_" + resp["id"][10:30]}
    if codex:
        headers.update({"x-codex-turn-state": "ts_mock_" + resp["id"][10:26],
                        "x-codex-primary-used-percent": "25", "x-codex-primary-window-minutes": "300",
                        "x-codex-secondary-used-percent": "10", "x-codex-secondary-window-minutes": "10080"})
    if not body.get("stream"):
        return json_reply(200, resp, headers)
    events = responses_events(resp, failed=scenario == "failed")
    cut = None
    if scenario == "truncate":
        cut = next(i for i, e in enumerate(events) if "output_text.delta" in e or "arguments.delta" in e) + 2
    return Stream(events, headers, cut)


# --------------------------------------------------------------------------- Chat Completions (Perplexity / compatible)

def chat_completions(req, state):
    try:
        scenario = scenario_for(req, state, CHAT_SCENARIOS)
    except ScenarioError as err:
        return json_reply(400, {"error": {"message": str(err), "type": "invalid_request_error", "code": 400}})
    if not req.bearer() or scenario == "auth":
        return json_reply(401, {"error": {"message": "Invalid API key", "type": "authentication_error", "code": 401}})
    body = req.json
    if not isinstance(body, dict) or not body.get("model") or not isinstance(body.get("messages"), list):
        return json_reply(400, {"error": {"message": "model and messages are required", "type": "invalid_request_error",
                                          "code": 400}})
    if scenario == "rate_limit":
        return json_reply(429, {"error": {"message": "Rate limit exceeded", "type": "rate_limit_error", "code": 429}},
                          {"retry-after": "7"})
    h = digest(dumps(body))
    question = next((m.get("content") for m in reversed(body["messages"])
                     if m.get("role") == "user" and isinstance(m.get("content"), str)), "")
    results = search_results(question or "query", 2, [])
    answered = any(m.get("role") == "tool" for m in body["messages"])
    calls = []
    text = f"Mock answer for: {question.strip()[:80]} [1][2]"
    if scenario == "tools" and not answered:
        text = ""
        calls = [{"index": 0, "id": "call_mock_" + h[:20], "type": "function",
                  "function": {"name": "read_file", "arguments": dumps({"path": "README.md"})}},
                 {"index": 1, "id": "call_mock_" + h[20:40], "type": "function",
                  "function": {"name": "search_files", "arguments": dumps({"pattern": "TODO"})}}]
    elif answered:
        text = "Tool results received. Done."
    finish = "tool_calls" if calls else "stop"
    usage = {"prompt_tokens": tokens(dumps(body["messages"])), "completion_tokens": tokens(text + dumps(calls))}
    usage["total_tokens"] = usage["prompt_tokens"] + usage["completion_tokens"]
    base = {"id": "chatcmpl-mock-" + h[:24], "created": CREATED_AT, "model": body["model"]}
    extra = {"citations": [r["url"] for r in results],
             "search_results": [{"title": r["title"], "url": r["url"], "date": r["published"]} for r in results]}
    if not body.get("stream"):
        message = {"role": "assistant", "content": text or None}
        if calls:
            message["tool_calls"] = [{k: c[k] for k in ("id", "type", "function")} for c in calls]
        return json_reply(200, dict(base, object="chat.completion", usage=usage,
                                    choices=[{"index": 0, "message": message, "finish_reason": finish}], **extra))

    def chunk(delta, finish_reason=None, **more):
        return "data: " + dumps(dict(base, object="chat.completion.chunk",
                                     choices=[{"index": 0, "delta": delta, "finish_reason": finish_reason}], **more)) + "\n\n"

    chunks = [chunk({"role": "assistant", "content": ""})]
    chunks += [chunk({"content": w}) for w in words(text)] if text else []
    for call in calls:
        args = call["function"]["arguments"]
        chunks.append(chunk({"tool_calls": [{"index": call["index"], "id": call["id"], "type": "function",
                                             "function": {"name": call["function"]["name"], "arguments": ""}}]}))
        chunks += [chunk({"tool_calls": [{"index": call["index"], "function": {"arguments": p}}]}) for p in pieces(args, 8)]
    chunks.append(chunk({}, finish, **extra))
    chunks.append("data: " + dumps(dict(base, object="chat.completion.chunk", choices=[], usage=usage)) + "\n\n")
    chunks.append("data: [DONE]\n\n")
    return Stream(chunks, cut=3 if scenario == "truncate" else None)


# --------------------------------------------------------------------------- Web search

def search_results(query, count, domains):
    query = " ".join(query.split()) or "query"
    slug = re.sub(r"[^a-z0-9]+", "-", query.lower()).strip("-")[:48] or "q"
    host = (domains[0].lstrip("*.") if domains else "example.com")
    return [{"title": f"{query} - result {i}", "url": f"https://{host}/{slug}/{i}",
             "snippet": f"Deterministic mock snippet {i} about {query}.", "published": f"2025-01-{i:02d}"}
            for i in range(1, max(1, min(int(count), 20)) + 1)]


def clamp_count(value, default=5):
    try:
        return max(1, min(int(value), 20))
    except (TypeError, ValueError):
        return default


def search(req, state):
    try:
        scenario = scenario_for(req, state, SEARCH_SCENARIOS)
    except ScenarioError as err:
        return json_reply(400, {"error": str(err)})
    body = req.json if isinstance(req.json, dict) else {}
    path = req.path
    if path == "/res/v1/web/search":
        provider, key = "brave", req.headers.get("x-subscription-token")
        query, count, domains = req.query.get("q", ""), clamp_count(req.query.get("count")), []
    elif path == "/search" and ("api_key" in body or req.bearer().startswith("tvly-")
                                or ("x-api-key" not in req.headers and "numResults" not in body)):
        provider, key = "tavily", body.get("api_key") or req.bearer()
        query, count, domains = body.get("query", ""), clamp_count(body.get("max_results")), body.get("include_domains") or []
    elif path == "/search":
        provider, key = "exa", req.headers.get("x-api-key") or req.bearer()
        query, count, domains = body.get("query", ""), clamp_count(body.get("numResults"), 10), body.get("includeDomains") or []
    elif path == "/v2/search":
        provider, key = "firecrawl", req.bearer()
        query, count, domains = body.get("query", ""), clamp_count(body.get("limit")), body.get("includeDomains") or []
    elif path == "/v1/search":
        provider, key = "parallel", req.headers.get("x-api-key")
        query = body.get("objective") or " ".join(body.get("search_queries") or [])
        count, domains = clamp_count((body.get("max_chars_total") or 10000) // 2000), []
    else:
        provider, key = "duckduckgo", "keyless"
        query, count, domains = (req.form.get("q") or req.query.get("q", "")), 10, []
    if provider != "duckduckgo" and (not key or scenario == "auth"):
        return json_reply(401, {"error": f"{provider}: missing or invalid API key"})
    if not str(query).strip():
        return json_reply(400, {"error": f"{provider}: query is required"})
    if scenario == "rate_limit":
        if provider == "duckduckgo":
            return Reply(202, "<html><body><div class=\"anomaly-modal__title\">Unfortunately, bots use DuckDuckGo too.</div>"
                              "</body></html>", content_type="text/html; charset=UTF-8")
        return json_reply(429, {"error": f"{provider}: rate limited"}, {"retry-after": "7"})
    if scenario == "server_error":
        return json_reply(503, {"error": f"{provider}: service unavailable"})
    rows = [] if scenario == "empty" else search_results(query, count, domains)
    rid = digest(provider, query, count)[:24]
    if provider == "brave":
        return json_reply(200, {"type": "search", "query": {"original": query, "more_results_available": False},
                                "web": {"type": "search", "family_friendly": True, "results": [
                                    {"type": "search_result", "title": r["title"], "url": r["url"],
                                     "description": r["snippet"], "page_age": r["published"] + "T00:00:00",
                                     "age": "January 1, 2025", "language": "en"} for r in rows]}})
    if provider == "tavily":
        return json_reply(200, {"query": query, "follow_up_questions": None, "answer": None, "images": [],
                                "results": [{"title": r["title"], "url": r["url"], "content": r["snippet"],
                                             "score": round(0.9 - i * 0.05, 2), "raw_content": None}
                                            for i, r in enumerate(rows)],
                                "response_time": 0.42, "request_id": rid})
    if provider == "exa":
        return json_reply(200, {"requestId": rid, "resolvedSearchType": "neural", "results": [
            {"id": r["url"], "title": r["title"], "url": r["url"], "publishedDate": r["published"] + "T00:00:00.000Z",
             "author": None, "highlights": [r["snippet"]], "highlightScores": [0.9]} for r in rows],
            "costDollars": {"total": 0.005}})
    if provider == "firecrawl":
        return json_reply(200, {"success": True, "data": {"web": [
            {"title": r["title"], "url": r["url"], "description": r["snippet"], "position": i + 1}
            for i, r in enumerate(rows)]}, "warning": None, "id": rid, "creditsUsed": len(rows)})
    if provider == "parallel":
        return json_reply(200, {"search_id": "search_" + rid, "results": [
            {"url": r["url"], "title": r["title"], "publish_date": r["published"], "excerpts": [r["snippet"]]}
            for r in rows], "warnings": []})
    out = ["<!DOCTYPE html><html><head><title>" + html.escape(query) + " at DuckDuckGo</title></head><body>"]
    if not rows:
        out.append('<div class="no-results">No results.</div>')
    for r in rows:
        href = "//duckduckgo.com/l/?uddg=" + urllib.parse.quote(r["url"], safe="") + "&amp;rut=" + digest(r["url"])[:16]
        out.append('<div class="result results_links results_links_deep web-result"><div class="links_main links_deep '
                   'result__body"><h2 class="result__title"><a rel="nofollow" class="result__a" href="' + href + '">'
                   + html.escape(r["title"]) + '</a></h2><a class="result__url" href="' + href + '">'
                   + html.escape(r["url"][8:]) + '</a><a class="result__snippet" href="' + href + '">'
                   + html.escape(r["snippet"]) + "</a></div></div>")
    out.append("</body></html>\n")
    return Reply(200, "\n".join(out), content_type="text/html; charset=UTF-8")


def exa_mcp(req, state):
    if not req.headers.get("user-agent"):
        return Reply(403, "error code: 1010", content_type="text/plain; charset=UTF-8")
    try:
        scenario = scenario_for(req, state, SEARCH_SCENARIOS)
    except ScenarioError as err:
        return json_reply(400, {"error": str(err)})
    body = req.json if isinstance(req.json, dict) else {}
    rpc_id = body.get("id")
    if body.get("method") != "tools/call" or (body.get("params") or {}).get("name") != "web_search_exa":
        message = {"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32601, "message": "Method not found"}}
    elif scenario == "rate_limit":
        message = {"jsonrpc": "2.0", "id": rpc_id, "result": {
            "content": [{"type": "text", "text": "Rate limit exceeded for keyless search."}], "isError": True,
            "_meta": {"ai.exa/rateLimited": True}}}
    else:
        args = body["params"].get("arguments") or {}
        rows = [] if scenario == "empty" else search_results(args.get("query", ""), clamp_count(args.get("numResults")), [])
        text = "".join(f"Title: {r['title']}\nURL: {r['url']}\nPublished: {r['published']}T00:00:00.000Z\n"
                       f"Author: N/A\nHighlights:\n{r['snippet']}\n\n" for r in rows)
        message = {"jsonrpc": "2.0", "id": rpc_id, "result": {"content": [{"type": "text", "text": text}]}}
    return Stream(["event: message\ndata: " + dumps(message) + "\n\n"])


# --------------------------------------------------------------------------- Push

def apns(req, state):
    token = req.path[len("/3/device/"):]
    apns_id = req.headers.get("apns-id") or "%s-%s-%s-%s-%s" % tuple(
        (lambda d: (d[:8], d[8:12], d[12:16], d[16:20], d[20:32]))(digest(req.raw, token).upper()))

    def fail(status, reason, **extra):
        return json_reply(status, dict({"reason": reason}, **extra), {"apns-id": apns_id})

    if req.method != "POST":
        return fail(405, "MethodNotAllowed")
    if not re.fullmatch(r"[0-9a-fA-F]{64}", token):
        return fail(400, "BadDeviceToken")
    scheme, _, jwt = req.headers.get("authorization", "").partition(" ")
    if scheme.lower() != "bearer" or not jwt.strip():
        return fail(403, "MissingProviderToken")
    decoded = decode_jwt(jwt.strip())
    if not decoded:
        return fail(403, "InvalidProviderToken")
    header, claims, signature = decoded
    if header.get("alg") != "ES256" or not header.get("kid") or not isinstance(claims.get("iss"), str) \
            or not claims["iss"] or not isinstance(claims.get("iat"), int) or len(signature) != 64:
        return fail(403, "InvalidProviderToken")
    if claims["iat"] < time.time() - 3600:
        return fail(403, "ExpiredProviderToken")
    if not req.headers.get("apns-topic"):
        return fail(400, "MissingTopic")
    push_type = req.headers.get("apns-push-type")
    if push_type is not None and push_type not in APNS_PUSH_TYPES:
        return fail(400, "InvalidPushType")
    if req.headers.get("apns-priority", "10") not in ("1", "5", "10"):
        return fail(400, "BadPriority")
    if not req.raw:
        return fail(400, "PayloadEmpty")
    if len(req.raw) > 4096:
        return fail(413, "PayloadTooLarge")
    if not isinstance(req.json, dict):
        return fail(400, "BadPayload")  # mock-only reason: APNs rejects non-object JSON payloads
    if token.lower() in state.unregistered or token.lower().startswith("dead"):
        return fail(410, "Unregistered", timestamp=CREATED_AT * 1000)
    return Reply(200, b"", {"apns-id": apns_id, "apns-unique-id": apns_id.lower()})


def fcm(req, state):
    match = re.fullmatch(r"/v1/projects/([A-Za-z0-9_.:-]+)/messages:send", req.path)

    def fail(code, status, message, details=None):
        error = {"code": code, "message": message, "status": status}
        if details:
            error["details"] = details
        return json_reply(code, {"error": error})

    token = req.bearer()
    if not token or token in ("expired", "invalid") or (state.fcm_tokens and token.startswith("ya29.mock-")
                                                         and token not in state.fcm_tokens):
        return fail(401, "UNAUTHENTICATED", "Request had invalid authentication credentials.")
    body = req.json
    message = body.get("message") if isinstance(body, dict) else None
    targets = [k for k in ("token", "topic", "condition") if isinstance(message, dict) and message.get(k)]
    if len(targets) != 1:
        return fail(400, "INVALID_ARGUMENT", "Request contains an invalid argument.",
                    [{"@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError", "errorCode": "INVALID_ARGUMENT"}])
    target = message.get("token", "")
    if target.lower() in state.unregistered or target.lower().startswith("dead"):
        return fail(404, "NOT_FOUND", "Requested entity was not found.",
                    [{"@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError", "errorCode": "UNREGISTERED"}])
    return json_reply(200, {"name": f"projects/{match.group(1)}/messages/0:{int(digest(req.raw)[:12], 16)}"})


def google_token(req, state):
    if req.form.get("grant_type") != "urn:ietf:params:oauth:grant-type:jwt-bearer":
        return json_reply(400, {"error": "unsupported_grant_type", "error_description": "Invalid grant_type"})
    decoded = decode_jwt(req.form.get("assertion", ""))
    if not decoded:
        return json_reply(400, {"error": "invalid_grant", "error_description": "Invalid JWT"})
    header, claims, signature = decoded
    if header.get("alg") != "RS256" or not signature or not all(
            claims.get(k) for k in ("iss", "scope", "aud", "iat", "exp")) or claims["exp"] <= claims["iat"]:
        return json_reply(400, {"error": "invalid_grant", "error_description": "Invalid JWT Signature."})
    token = "ya29.mock-" + digest(req.form["assertion"])[:32]
    with state.lock:
        state.fcm_tokens.add(token)
    return json_reply(200, {"access_token": token, "expires_in": 3599, "token_type": "Bearer"})


# --------------------------------------------------------------------------- routing

def control(req, state):
    if req.path == "/_mock/health":
        return json_reply(200, {"ok": True})
    if req.path == "/_mock/requests":
        with state.lock:
            return json_reply(200, {"requests": list(state.requests)})
    if req.method != "POST":
        return json_reply(405, {"error": "POST required"})
    body = req.json if isinstance(req.json, dict) else {}
    with state.lock:
        if req.path == "/_mock/reset":
            state.requests.clear()
            state.cache_keys.clear()
            state.unregistered.clear()
            state.fcm_tokens.clear()
            state.scenario = None
        elif req.path == "/_mock/scenario":
            state.scenario = body.get("scenario")
        elif req.path == "/_mock/unregister":
            state.unregistered.add(str(body.get("token", "")).lower())
        else:
            return json_reply(404, {"error": "unknown control endpoint"})
    return json_reply(200, {"ok": True})


def route(req, state):
    """Pure request → response mapping (also used to render golden fixtures)."""
    path, method = req.path, req.method
    if path.startswith("/_mock/"):
        return control(req, state)
    with state.lock:
        state.requests.append(req.record())
    if path.startswith("/3/device/"):
        return apns(req, state)
    if path == "/res/v1/web/search" and method == "GET":
        return search(req, state)
    if path == "/html/" and method in ("GET", "POST"):
        return search(req, state)
    if method != "POST":
        return json_reply(405 if path in ROUTES else 404, {"error": f"no mock for {method} {path}"})
    if path.startswith("/v1/projects/") and path.endswith("/messages:send"):
        return fcm(req, state)
    handler = ROUTES.get(path)
    if handler is None:
        return json_reply(404, {"error": f"no mock for {method} {path}"})
    return handler(req, state)


ROUTES = {
    "/v1/messages": anthropic,
    "/v1/responses": responses,
    "/backend-api/codex/responses": responses,
    "/chat/completions": chat_completions,
    "/v1/chat/completions": chat_completions,
    "/search": search,
    "/v2/search": search,
    "/v1/search": search,
    "/mcp": exa_mcp,
    "/token": google_token,
}


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "borg-mock/1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        self.dispatch()

    do_POST = do_PUT = do_DELETE = do_GET

    def read_body(self):
        if "chunked" in self.headers.get("transfer-encoding", "").lower():
            data = b""
            while True:
                size = int(self.rfile.readline().split(b";")[0].strip() or b"0", 16)
                if size == 0:
                    while self.rfile.readline() not in (b"\r\n", b"\n", b""):
                        pass
                    return data
                data += self.rfile.read(size)
                self.rfile.readline()
        length = int(self.headers.get("content-length") or 0)
        return self.rfile.read(length) if length else b""

    def dispatch(self):
        state = self.server.state
        req = Request(self.command, self.path, dict(self.headers.items()), self.read_body())
        resp = route(req, state)
        self.send_response(resp.status)
        for key, value in resp.headers.items():
            self.send_header(key, value)
        if isinstance(resp, Reply):
            self.send_header("content-length", str(len(resp.body)))
            self.end_headers()
            self.wfile.write(resp.body)
            return
        self.send_header("transfer-encoding", "chunked")
        self.end_headers()
        delay = float(req.headers.get("x-mock-delay-ms") or state.delay_ms or 0) / 1000
        try:
            for index, chunk in enumerate(resp.chunks):
                if resp.cut is not None and index >= resp.cut:
                    self.wfile.flush()
                    self.close_connection = True
                    self.connection.shutdown(socket.SHUT_RDWR)
                    return
                data = chunk.encode()
                self.wfile.write(b"%x\r\n%s\r\n" % (len(data), data))
                self.wfile.flush()
                if delay:
                    time.sleep(delay)
            self.wfile.write(b"0\r\n\r\n")
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True


class MockServer:
    def __init__(self, host="127.0.0.1", port=0, scenario=None, delay_ms=0):
        self.httpd = http.server.ThreadingHTTPServer((host, port), Handler)
        self.httpd.daemon_threads = True
        self.httpd.state = self.state = State(scenario, delay_ms)
        self.thread = None

    @property
    def url(self):
        host, port = self.httpd.server_address[:2]
        return f"http://{host}:{port}"

    @property
    def requests(self):
        with self.state.lock:
            return list(self.state.requests)

    def set_scenario(self, scenario):
        self.state.scenario = scenario

    def start(self):
        self.thread = threading.Thread(target=self.httpd.serve_forever, args=(0.05,), name="borg-mock-http",
                                       daemon=True)
        self.thread.start()
        return self

    def stop(self):
        if self.thread:
            self.httpd.shutdown()
            self.thread.join(5)
            self.thread = None
        self.httpd.server_close()

    def __enter__(self):
        return self.start()

    def __exit__(self, *exc):
        self.stop()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--scenario")
    parser.add_argument("--delay-ms", type=int, default=0)
    parser.add_argument("--watch-stdin", action="store_true", help="exit when stdin reaches EOF")
    args = parser.parse_args(argv)
    server = MockServer(args.host, args.port, args.scenario, args.delay_ms).start()
    done = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: done.set())
    signal.signal(signal.SIGINT, lambda *_: done.set())
    if args.watch_stdin:
        threading.Thread(target=lambda: (sys.stdin.read(), done.set()), daemon=True).start()
    print(dumps({"url": server.url, "pid": __import__("os").getpid()}), flush=True)
    done.wait()
    server.stop()
    return 0


if __name__ == "__main__":
    sys.exit(main())
