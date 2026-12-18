#!/usr/bin/env python3
"""Render the golden fixtures in tests/fixtures from the mocks.

    python3 tools/mock_providers/fixtures.py           # rewrite tests/fixtures
    python3 tools/mock_providers/fixtures.py --check   # exit 1 if any file drifted

Every provider/search/push fixture is produced by ``server.route`` on a fresh
state from the canonical requests below (also written next to the responses),
and ACP transcripts by driving ``mock_acp.py`` with ``mock_acp.AcpClient``.
The TUI input table is hand-authored data kept here so hex and escaped forms
cannot disagree.
"""

import json
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import mock_acp  # noqa: E402
import server  # noqa: E402

ROOT = os.path.normpath(os.path.join(HERE, "..", "..", "tests", "fixtures"))
APNS_TOKEN = "a1" * 32

ANTHROPIC_HEADERS = {"authorization": "Bearer mock-oauth-token", "anthropic-version": "2023-06-01",
                     "anthropic-beta": "claude-code-20250219,oauth-2025-04-20", "content-type": "application/json"}
ANTHROPIC_REQUEST = {
    "model": "claude-opus-5-5", "max_tokens": 16384, "stream": True,
    "system": [{"type": "text", "text": "You are Borg.", "cache_control": {"type": "ephemeral"}}],
    "tools": [{"name": "read_file", "description": "Read a file", "cache_control": {"type": "ephemeral"},
               "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}}],
    "thinking": {"type": "adaptive", "display": "summarized"},
    "messages": [{"role": "user", "content": [{"type": "text", "text": "List the workspace.",
                                               "cache_control": {"type": "ephemeral"}}]}],
}
RESPONSES_HEADERS = {"authorization": "Bearer mock-access-token", "chatgpt-account-id": "acct-mock",
                     "originator": "borg", "accept": "text/event-stream", "session-id": "cache-key-1"}
RESPONSES_REQUEST = {
    "model": "gpt-6.1", "instructions": "You are Borg.", "stream": True, "store": False,
    "input": [{"role": "user", "content": [{"type": "input_text", "text": "List the workspace."}]}],
    "tools": [{"type": "function", "name": "exec", "description": "Run a command", "strict": False,
               "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}}],
    "tool_choice": "auto", "parallel_tool_calls": True, "reasoning": {"effort": "high", "summary": "detailed"},
    "include": ["reasoning.encrypted_content"], "prompt_cache_key": "cache-key-1",
}
CHAT_REQUEST = {"model": "sonar", "stream": True, "stream_options": {"include_usage": True},
                "messages": [{"role": "user", "content": "borg agent"}]}
SEARCH_QUERY = "borg agent"


def call(method, path, headers=None, body=None, scenario=None):
    headers = dict(headers or {})
    if scenario:
        headers["x-mock-scenario"] = scenario
    if isinstance(body, (dict, list)):
        raw = json.dumps(body).encode()
    else:
        raw = (body or "").encode()
    return server.route(server.Request(method, path, headers, raw), server.State())


def as_record(resp):
    body = resp.body() if isinstance(resp, server.Stream) else resp.body
    try:
        parsed = json.loads(body) if body else None
    except ValueError:
        parsed = body.decode()
    keep = {k: v for k, v in resp.headers.items() if k not in ("content-type",)}
    return {"status": resp.status, "headers": keep, "body": parsed}


def pretty(obj):
    return json.dumps(obj, indent=2, ensure_ascii=False) + "\n"


def http_fixtures():
    out = {}

    def stream(name, resp):
        assert isinstance(resp, server.Stream), name
        out[name] = resp.body()

    out["anthropic/request.json"] = pretty({"headers": ANTHROPIC_HEADERS, "body": ANTHROPIC_REQUEST})
    for scenario in ("normal", "tools", "thinking", "truncate", "stream_error"):
        stream(f"anthropic/stream_{scenario.replace('stream_', '')}.sse", call("POST", "/v1/messages", ANTHROPIC_HEADERS, ANTHROPIC_REQUEST, scenario))
    for scenario, status in (("rate_limit", 429), ("overloaded", 529), ("auth", 401)):
        out[f"anthropic/error_{status}.json"] = pretty(as_record(
            call("POST", "/v1/messages", ANTHROPIC_HEADERS, ANTHROPIC_REQUEST, scenario)))

    out["openai/request.json"] = pretty({"headers": RESPONSES_HEADERS, "body": RESPONSES_REQUEST})
    for scenario in ("normal", "tools", "truncate", "failed"):
        stream(f"openai/responses_stream_{scenario}.sse",
               call("POST", "/backend-api/codex/responses", RESPONSES_HEADERS, RESPONSES_REQUEST, scenario))
    for path, prefix in (("/backend-api/codex/responses", "codex"), ("/v1/responses", "responses")):
        for scenario, status in (("rate_limit", 429), ("auth", 401)):
            out[f"openai/{prefix}_error_{status}.json"] = pretty(as_record(
                call("POST", path, RESPONSES_HEADERS, RESPONSES_REQUEST, scenario)))

    chat_headers = {"authorization": "Bearer pplx-mock"}
    stream("chat/chat_completions_stream_normal.sse", call("POST", "/chat/completions", chat_headers, CHAT_REQUEST))
    stream("chat/chat_completions_stream_tools.sse",
           call("POST", "/chat/completions", chat_headers, CHAT_REQUEST, "tools"))
    out["search/perplexity.json"] = pretty(json.loads(call(
        "POST", "/chat/completions", chat_headers, dict(CHAT_REQUEST, stream=False)).body))

    q = SEARCH_QUERY
    cases = {
        "brave.json": ("GET", "/res/v1/web/search?q=borg+agent&count=3&result_filter=web",
                       {"x-subscription-token": "brave-mock", "accept": "application/json"}, None),
        "exa.json": ("POST", "/search", {"x-api-key": "exa-mock"},
                     {"query": q, "numResults": 3, "contents": {"highlights": True}}),
        "tavily.json": ("POST", "/search", {"authorization": "Bearer tvly-mock"}, {"query": q, "max_results": 3}),
        "firecrawl.json": ("POST", "/v2/search", {"authorization": "Bearer fc-mock"},
                           {"query": q, "limit": 3, "sources": ["web"], "highlights": True}),
        "parallel.json": ("POST", "/v1/search", {"x-api-key": "par-mock"},
                          {"objective": q, "search_queries": [q], "mode": "turbo", "max_chars_total": 6000}),
    }
    requests = {}
    for name, (method, path, headers, body) in cases.items():
        requests[name] = {"method": method, "path": path, "headers": headers, "body": body}
        out["search/" + name] = pretty(json.loads(call(method, path, headers, body).body))
    out["search/requests.json"] = pretty(requests)
    out["search/exa_mcp.sse"] = call("POST", "/mcp", {"user-agent": "borg/0.0.0", "accept": "application/json, text/event-stream"},
                                     {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                      "params": {"name": "web_search_exa", "arguments": {"query": q, "numResults": 3}}}).body()
    out["search/exa_mcp_rate_limited.sse"] = call(
        "POST", "/mcp", {"user-agent": "borg/0.0.0"},
        {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
         "params": {"name": "web_search_exa", "arguments": {"query": q}}}, "rate_limit").body()
    out["search/duckduckgo.html"] = call("POST", "/html/", {"content-type": "application/x-www-form-urlencoded"},
                                         "q=borg+agent").body
    out["search/duckduckgo_anomaly.html"] = call("POST", "/html/", {"content-type": "application/x-www-form-urlencoded"},
                                                 "q=borg+agent", "rate_limit").body

    jwt = "eyJhbGciOiJFUzI1NiIsImtpZCI6IkFCQzEyM0RFRkcifQ.eyJpc3MiOiJURUFNMTIzNDU2In0." + "A" * 86
    push = {}
    for name, token in (("unregistered", "dead" + APNS_TOKEN[4:]), ("bad_device_token", "xyz")):
        push["apns_" + name] = as_record(call("POST", "/3/device/" + token,
                                               {"authorization": "bearer " + jwt, "apns-topic": "ml.borg.app"},
                                               {"aps": {"alert": "hi"}}))
    push["apns_missing_provider_token"] = as_record(call("POST", "/3/device/" + APNS_TOKEN, {"apns-topic": "ml.borg.app"},
                                                         {"aps": {}}))
    push["fcm_unregistered"] = as_record(call("POST", "/v1/projects/borg-mock/messages:send",
                                              {"authorization": "Bearer ya29.test"},
                                              {"message": {"token": "dead-token", "data": {"k": "v"}}}))
    push["fcm_unauthenticated"] = as_record(call("POST", "/v1/projects/borg-mock/messages:send", {},
                                                 {"message": {"token": "t"}}))
    out["push/responses.json"] = pretty(push)
    return out


def acp_transcript(scenario, script, vendor="antigravity"):
    argv = [sys.executable, os.path.join(HERE, "mock_acp.py"), "acp", "--scenario", scenario]
    if vendor != "antigravity":
        argv += ["--vendor", vendor]
    client = mock_acp.AcpClient(argv)
    try:
        script(client)
    finally:
        client.close()
    return "".join(json.dumps(entry, separators=(",", ":"), ensure_ascii=False) + "\n" for entry in client.transcript)


def acp_setup(client, append=True):
    client.call("initialize", {"protocolVersion": 1, "clientCapabilities": {"session": {"compaction": {}}},
                               "clientInfo": {"name": "borg", "version": "2.0.0"}})
    params = {"cwd": "/workspace", "mcpServers": [{"name": "borg_agent", "command": "/usr/bin/borg",
                                                     "args": ["__agent-mcp"],
                                                     "env": [{"name": "BORG_AGENT_TOOL_PROVIDER", "value": "antigravity"}]}]}
    if append:
        params["_meta"] = {"antigravity": {"systemPrompt": {"append": "You are Borg."}}}
    sid = client.call("session/new", params)["sessionId"]
    client.call("session/set_model", {"sessionId": sid, "modelId": "gemini-3-pro-high"})
    return sid


def text_prompt(sid, text):
    return {"sessionId": sid, "prompt": [{"type": "text", "text": text}]}


def steer(client, sid, first, then):
    """Prompt, wait until the held step is fully shown, cancel, then send ``then``."""
    rid = client.start("session/prompt", text_prompt(sid, first))
    while True:
        msg = client.recv()
        update = (msg.get("params") or {}).get("update") or {}
        if update.get("sessionUpdate") == "agent_message_chunk" and update["content"]["text"].endswith("green."):
            break
    client.send({"method": "session/cancel", "params": {"sessionId": sid}})
    assert client.wait(rid)["stopReason"] == "cancelled"
    return client.call("session/prompt", text_prompt(sid, then))


def continuity_block(text):
    return ("Before the user's message below interrupted your previous turn, the assistant reply below was already "
            "shown to the user:\n<already-shown-assistant-reply>\n" + text + "\n</already-shown-assistant-reply>\n\n")


def acp_fixtures():
    def normal(client):
        sid = acp_setup(client)
        client.call("session/set_mode", {"sessionId": sid, "modeId": "plan"})
        client.call("session/prompt", {"sessionId": sid, "prompt": [
            {"type": "text", "text": "Describe this image."},
            {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}]})

    def permission(client):
        sid = acp_setup(client)
        client.call("session/prompt", text_prompt(sid, "List files."),
                    lambda m: {"outcome": {"outcome": "selected", "optionId": "proceed_once"}}
                    if m.get("method") == "session/request_permission" else None)

    def omit_without_block(client):
        steer(client, acp_setup(client), "Summarize the workspace.", "Also mention the tests.")

    def omit_with_block(client):
        sid = acp_setup(client)
        steer(client, sid, "Summarize the workspace.",
              continuity_block(mock_acp.STEER_STEP_TEXT) + "Also mention the tests.")

    def muse(client):
        client.call("initialize", {"protocolVersion": 1, "clientCapabilities": {"session": {"compaction": {}}},
                                   "clientInfo": {"name": "borg", "version": "2.0.0"}})
        sid = client.call("session/new", {"cwd": "/workspace", "mcpServers": [
            {"name": "borg_agent", "command": "/usr/bin/borg", "args": ["__agent-mcp"],
             "env": [{"name": "BORG_AGENT_TOOL_PROVIDER", "value": "antigravity"}]}]})["sessionId"]
        client.call("session/set_config_option", {"sessionId": sid, "configId": "model", "value": "muse-spark-1.3"})
        # No systemPrompt append support: the Borg client prepends its system prompt itself.
        client.call("session/prompt", text_prompt(sid, "You are Borg.\n\nDescribe this image."))

    return {"acp/session_muse.ndjson": acp_transcript("normal", muse, vendor="muse"),
            "acp/session_normal.ndjson": acp_transcript("normal", normal),
            "acp/session_permission.ndjson": acp_transcript("permission", permission),
            "acp/cancel_omit_history_duplicate.ndjson": acp_transcript("cancel-omit-history", omit_without_block),
            "acp/cancel_omit_history_continuity.ndjson": acp_transcript("cancel-omit-history", omit_with_block)}


ESC = b"\x1b"
TUI_INPUTS = [
    # (name, protocol, bytes, decoded event)
    ("enter", "legacy", b"\r", {"key": "Enter"}),
    ("ctrl_j_newline", "legacy", b"\n", {"key": "j", "mods": ["ctrl"]}),
    ("tab", "legacy", b"\t", {"key": "Tab"}),
    ("shift_tab", "legacy", ESC + b"[Z", {"key": "Tab", "mods": ["shift"]}),
    ("backspace", "legacy", b"\x7f", {"key": "Backspace"}),
    ("ctrl_h", "legacy", b"\x08", {"key": "h", "mods": ["ctrl"]}),
    ("escape", "legacy", ESC, {"key": "Escape"}),
    ("ctrl_c", "legacy", b"\x03", {"key": "c", "mods": ["ctrl"]}),
    ("ctrl_d", "legacy", b"\x04", {"key": "d", "mods": ["ctrl"]}),
    ("ctrl_u", "legacy", b"\x15", {"key": "u", "mods": ["ctrl"]}),
    ("ctrl_v", "legacy", b"\x16", {"key": "v", "mods": ["ctrl"]}),
    ("ctrl_w", "legacy", b"\x17", {"key": "w", "mods": ["ctrl"]}),
    ("alt_b", "legacy", ESC + b"b", {"key": "b", "mods": ["alt"]}),
    ("alt_enter", "legacy", ESC + b"\r", {"key": "Enter", "mods": ["alt"]}),
    ("up", "legacy", ESC + b"[A", {"key": "Up"}),
    ("down", "legacy", ESC + b"[B", {"key": "Down"}),
    ("right", "legacy", ESC + b"[C", {"key": "Right"}),
    ("left", "legacy", ESC + b"[D", {"key": "Left"}),
    ("up_ss3", "legacy", ESC + b"OA", {"key": "Up"}),
    ("home", "legacy", ESC + b"[H", {"key": "Home"}),
    ("end", "legacy", ESC + b"[F", {"key": "End"}),
    ("page_up", "legacy", ESC + b"[5~", {"key": "PageUp"}),
    ("page_down", "legacy", ESC + b"[6~", {"key": "PageDown"}),
    ("delete", "legacy", ESC + b"[3~", {"key": "Delete"}),
    ("f1", "legacy", ESC + b"OP", {"key": "F1"}),
    ("f12", "legacy", ESC + b"[24~", {"key": "F12"}),
    ("shift_up", "legacy", ESC + b"[1;2A", {"key": "Up", "mods": ["shift"]}),
    ("alt_up", "legacy", ESC + b"[1;3A", {"key": "Up", "mods": ["alt"]}),
    ("ctrl_left", "legacy", ESC + b"[1;5D", {"key": "Left", "mods": ["ctrl"]}),
    ("ctrl_shift_right", "legacy", ESC + b"[1;6C", {"key": "Right", "mods": ["shift", "ctrl"]}),
    ("utf8_char", "legacy", "é".encode(), {"key": "é"}),
    ("kitty_enter", "kitty", ESC + b"[13u", {"key": "Enter", "kind": "press"}),
    ("kitty_shift_enter", "kitty", ESC + b"[13;2u", {"key": "Enter", "mods": ["shift"], "kind": "press"}),
    ("kitty_alt_enter", "kitty", ESC + b"[13;3u", {"key": "Enter", "mods": ["alt"], "kind": "press"}),
    ("kitty_ctrl_enter", "kitty", ESC + b"[13;5u", {"key": "Enter", "mods": ["ctrl"], "kind": "press"}),
    ("kitty_escape", "kitty", ESC + b"[27u", {"key": "Escape", "kind": "press"}),
    ("kitty_tab", "kitty", ESC + b"[9u", {"key": "Tab", "kind": "press"}),
    ("kitty_backspace", "kitty", ESC + b"[127u", {"key": "Backspace", "kind": "press"}),
    ("kitty_a", "kitty", ESC + b"[97u", {"key": "a", "kind": "press"}),
    ("kitty_a_repeat", "kitty", ESC + b"[97;1:2u", {"key": "a", "kind": "repeat"}),
    ("kitty_a_release", "kitty", ESC + b"[97;1:3u", {"key": "a", "kind": "release"}),
    ("kitty_ctrl_c", "kitty", ESC + b"[99;5u", {"key": "c", "mods": ["ctrl"], "kind": "press"}),
    ("kitty_ctrl_c_release", "kitty", ESC + b"[99;5:3u", {"key": "c", "mods": ["ctrl"], "kind": "release"}),
    ("kitty_ctrl_shift_c_alternate", "kitty", ESC + b"[99:67;6u",
     {"key": "c", "shifted": "C", "mods": ["shift", "ctrl"], "kind": "press"}),
    ("kitty_ctrl_j", "kitty", ESC + b"[106;5u", {"key": "j", "mods": ["ctrl"], "kind": "press"}),
    ("kitty_left_ctrl_press", "kitty", ESC + b"[57442;5u", {"key": "LeftControl", "mods": ["ctrl"], "kind": "press"}),
    ("kitty_left_ctrl_release", "kitty", ESC + b"[57442;1:3u", {"key": "LeftControl", "kind": "release"}),
    ("kitty_up_release", "kitty", ESC + b"[1;1:3A", {"key": "Up", "kind": "release"}),
    ("kitty_f12", "kitty", ESC + b"[24~", {"key": "F12", "kind": "press"}),
    ("kitty_flags_reply", "kitty", ESC + b"[?15u", {"reply": "keyboard_flags", "flags": 15}),
    ("sgr_left_press", "sgr-mouse", ESC + b"[<0;10;5M", {"mouse": "press", "button": "left", "col": 10, "row": 5}),
    ("sgr_left_release", "sgr-mouse", ESC + b"[<0;10;5m", {"mouse": "release", "button": "left", "col": 10, "row": 5}),
    ("sgr_right_press", "sgr-mouse", ESC + b"[<2;10;5M", {"mouse": "press", "button": "right", "col": 10, "row": 5}),
    ("sgr_shift_left_press", "sgr-mouse", ESC + b"[<4;10;5M",
     {"mouse": "press", "button": "left", "mods": ["shift"], "col": 10, "row": 5}),
    ("sgr_left_drag", "sgr-mouse", ESC + b"[<32;11;5M", {"mouse": "drag", "button": "left", "col": 11, "row": 5}),
    ("sgr_motion", "sgr-mouse", ESC + b"[<35;12;6M", {"mouse": "move", "col": 12, "row": 6}),
    ("sgr_wheel_up", "sgr-mouse", ESC + b"[<64;10;5M", {"mouse": "scroll_up", "col": 10, "row": 5}),
    ("sgr_wheel_down", "sgr-mouse", ESC + b"[<65;10;5M", {"mouse": "scroll_down", "col": 10, "row": 5}),
    ("sgr_ctrl_wheel_up", "sgr-mouse", ESC + b"[<80;10;5M",
     {"mouse": "scroll_up", "mods": ["ctrl"], "col": 10, "row": 5}),
    ("bracketed_paste", "paste", ESC + b"[200~hello\nworld" + ESC + b"[201~", {"paste": "hello\nworld"}),
    ("focus_in", "focus", ESC + b"[I", {"focus": True}),
    ("focus_out", "focus", ESC + b"[O", {"focus": False}),
    ("cursor_position_report", "reply", ESC + b"[24;80R", {"reply": "cursor_position", "row": 24, "col": 80}),
]
TUI_OUTPUTS = [
    ("enter_alt_screen", ESC + b"[?1049h"), ("leave_alt_screen", ESC + b"[?1049l"),
    ("enable_bracketed_paste", ESC + b"[?2004h"), ("disable_bracketed_paste", ESC + b"[?2004l"),
    ("enable_mouse_sgr", ESC + b"[?1000h" + ESC + b"[?1002h" + ESC + b"[?1003h" + ESC + b"[?1006h"),
    ("disable_mouse_sgr", ESC + b"[?1006l" + ESC + b"[?1003l" + ESC + b"[?1002l" + ESC + b"[?1000l"),
    ("enable_focus_change", ESC + b"[?1004h"), ("steady_underscore_cursor", ESC + b"[4 q"),
    ("kitty_push_flags_15", ESC + b"[>15u"), ("kitty_pop_flags", ESC + b"[<1u"), ("kitty_query_flags", ESC + b"[?u"),
    ("sgr_reset", ESC + b"[0m"), ("sgr_bold_ansi_red", ESC + b"[1;31m"), ("sgr_truecolor_fg", ESC + b"[38;2;255;128;0m"),
    ("sgr_indexed_bg", ESC + b"[48;5;236m"),
    ("osc52_copy", ESC + b"]52;c;aGVsbG8=\x07"),
    ("osc52_copy_tmux", ESC + b"Ptmux;" + ESC + ESC + b"]52;c;aGVsbG8=\x07" + ESC + b"\\"),
]


def tui_fixture():
    def row(name, raw):
        return {"name": name, "hex": raw.hex(), "escaped": repr(raw)[2:-1]}

    return pretty({"inputs": [dict(row(n, raw), protocol=p, event=e) for n, p, raw, e in TUI_INPUTS],
                   "outputs": [row(n, raw) for n, raw in TUI_OUTPUTS]})


def render():
    files = http_fixtures()
    files.update(acp_fixtures())
    files["tui/input_sequences.json"] = tui_fixture()
    return {path: data.encode() if isinstance(data, str) else data for path, data in files.items()}


def read_fixture(path):
    full = os.path.join(ROOT, path)
    if not os.path.isfile(full):
        return None
    with open(full, "rb") as fh:
        return fh.read()


def drift(files):
    """Paths whose on-disk content differs from ``files`` (plus unexpected extras)."""
    bad = [p for p, data in files.items() if read_fixture(p) != data]
    for dirpath, _, names in os.walk(ROOT):
        for name in names:
            rel = os.path.relpath(os.path.join(dirpath, name), ROOT)
            if rel not in files and rel != "README.md":
                bad.append(rel)
    return sorted(bad)


def main(argv):
    files = render()
    if "--check" in argv:
        bad = drift(files)
        for path in bad:
            print("drifted:", path)
        return 1 if bad else 0
    for path, data in files.items():
        full = os.path.join(ROOT, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "wb") as fh:
            fh.write(data)
    print(f"wrote {len(files)} fixtures to {ROOT}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
