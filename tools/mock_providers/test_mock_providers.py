#!/usr/bin/env python3
"""Fast stdlib unittest suite for the mock providers, ACP agent and fixtures.

Run: python3 -m unittest discover -s tools/mock_providers -p 'test_*.py'
"""

import sys

sys.dont_write_bytecode = True

import ast  # noqa: E402
import base64  # noqa: E402
import html.parser  # noqa: E402
import http.client  # noqa: E402
import json  # noqa: E402
import os  # noqa: E402
import subprocess  # noqa: E402
import tempfile  # noqa: E402
import time  # noqa: E402
import unittest  # noqa: E402
import urllib.parse  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import fixtures  # noqa: E402
import mock_acp  # noqa: E402
from server import MockServer  # noqa: E402

MOCK_ACP = os.path.join(HERE, "mock_acp.py")
SERVER = os.path.join(HERE, "server.py")
ENV = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")


def sse_events(body):
    """Contract §1.6 framing: split on blank lines, ``event:`` name, joined ``data:``."""
    events = []
    for frame in body.replace("\r\n", "\n").split("\n\n"):
        name, data = None, []
        for line in frame.split("\n"):
            if line.startswith("event:"):
                name = line[6:].strip()
            elif line.startswith("data:"):
                data.append(line[5:].lstrip())
        payload = "\n".join(data)
        if not payload or payload == "[DONE]":
            continue
        obj = json.loads(payload)
        events.append((name or obj.get("type"), obj))
    return events


def assemble_anthropic(events):
    """Pure §1.6 assembler; raises AssertionError on any contract violation."""
    message, blocks, open_blocks, buffers, finished = None, [], set(), {}, False
    for name, data in events:
        assert not finished or name == "ping", f"event after message_stop: {name}"
        if name == "message_start":
            assert message is None, "duplicate message_start"
            message = data["message"]
            blocks = list(message["content"])
        elif name == "content_block_start":
            assert data["index"] == len(blocks), "content_block_start index must equal blocks.len()"
            blocks.append(dict(data["content_block"]))
            open_blocks.add(data["index"])
        elif name == "content_block_delta":
            index, delta = data["index"], data["delta"]
            assert index in open_blocks
            block = blocks[index]
            if delta["type"] == "text_delta":
                block["text"] += delta["text"]
            elif delta["type"] == "thinking_delta":
                block["thinking"] += delta["thinking"]
            elif delta["type"] == "signature_delta":
                block["signature"] += delta["signature"]
            elif delta["type"] == "input_json_delta":
                assert block["type"] == "tool_use"
                buffers[index] = buffers.get(index, "") + delta["partial_json"]
            else:
                raise AssertionError(f"unknown delta {delta['type']}")
        elif name == "content_block_stop":
            open_blocks.remove(data["index"])
            if buffers.get(data["index"]):
                blocks[data["index"]]["input"] = json.loads(buffers[data["index"]])
            if blocks[data["index"]]["type"] == "tool_use":
                assert blocks[data["index"]]["id"] and isinstance(blocks[data["index"]]["input"], dict)
        elif name == "message_delta":
            message.update(data["delta"])
            message["usage"].update(data.get("usage") or {})
        elif name == "message_stop":
            finished = True
        elif name == "error":
            raise RuntimeError(data["error"]["type"])
    complete = message is not None and finished and message.get("stop_reason") and not open_blocks
    return (dict(message, content=blocks) if message else None), bool(complete)


def assemble_responses(events):
    """§2.5: output_item.done is authoritative; function args keyed by item_id."""
    calls, output, text, reasoning, final = {}, {}, "", "", None
    for name, data in events:
        assert name == data["type"]
        if name == "response.output_item.added" and data["item"]["type"] == "function_call":
            calls[data["item"]["id"]] = ""
        elif name == "response.function_call_arguments.delta":
            calls[data["item_id"]] += data["delta"]
        elif name == "response.output_text.delta":
            text += data["delta"]
        elif name == "response.reasoning_summary_text.delta":
            reasoning += data["delta"]
        elif name == "response.output_item.done":
            output[data["output_index"]] = data["item"]
        elif name in ("response.completed", "response.failed"):
            final = data["response"]
    seqs = [data["sequence_number"] for _, data in events]
    assert seqs == list(range(len(seqs))), "sequence_number must be dense"
    return {"text": text, "reasoning": reasoning, "calls": calls, "output": [output[i] for i in sorted(output)],
            "final": final}


class HttpCase(unittest.TestCase):
    def setUp(self):
        self.mock = MockServer().start()
        self.host, self.port = self.mock.httpd.server_address[:2]

    def tearDown(self):
        self.mock.stop()

    def request(self, method, path, body=None, headers=None):
        conn = http.client.HTTPConnection(self.host, self.port, timeout=10)
        try:
            raw = json.dumps(body) if isinstance(body, (dict, list)) else body
            conn.request(method, path, raw, headers or {})
            resp = conn.getresponse()
            try:
                data = resp.read()
                complete = True
            except http.client.IncompleteRead as err:
                data, complete = err.partial, False
            return resp.status, {k.lower(): v for k, v in resp.getheaders()}, data.decode(), complete
        finally:
            conn.close()


class AnthropicTest(HttpCase):
    HEADERS = fixtures.ANTHROPIC_HEADERS

    def stream(self, scenario=None, body=None, headers=None):
        hdrs = dict(self.HEADERS, **(headers or {}))
        if scenario:
            hdrs["x-mock-scenario"] = scenario
        return self.request("POST", "/v1/messages", body or fixtures.ANTHROPIC_REQUEST, hdrs)

    def test_normal_stream_and_cache_usage(self):
        status, headers, body, complete = self.stream()
        self.assertEqual((status, complete), (200, True))
        self.assertTrue(headers["content-type"].startswith("text/event-stream"))
        self.assertEqual(headers["transfer-encoding"], "chunked")
        self.assertIn("anthropic-ratelimit-unified-5h-utilization", headers)
        message, done = assemble_anthropic(sse_events(body))
        self.assertTrue(done)
        self.assertEqual(message["stop_reason"], "end_turn")
        self.assertEqual(message["content"][0]["type"], "text")
        first = message["usage"]
        self.assertGreater(first["cache_creation_input_tokens"], 0)
        self.assertEqual(first["cache_read_input_tokens"], 0)
        message, _ = assemble_anthropic(sse_events(self.stream()[2]))
        self.assertEqual(message["usage"]["cache_read_input_tokens"], first["cache_creation_input_tokens"])
        self.assertEqual(message["usage"]["cache_creation_input_tokens"], 0)

    def test_multi_tool_turn_then_tool_results(self):
        message, done = assemble_anthropic(sse_events(self.stream("multi-tool")[2]))
        self.assertTrue(done)
        self.assertEqual(message["stop_reason"], "tool_use")
        tools = [b for b in message["content"] if b["type"] == "tool_use"]
        self.assertEqual([t["name"] for t in tools], ["read_file", "search_files"])
        self.assertEqual(tools[0]["input"], {"path": "README.md"})
        follow = dict(fixtures.ANTHROPIC_REQUEST, messages=fixtures.ANTHROPIC_REQUEST["messages"] + [
            {"role": "assistant", "content": message["content"]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": t["id"], "content": "ok"} for t in tools]}])
        message, _ = assemble_anthropic(sse_events(self.stream("tools", follow)[2]))
        self.assertEqual(message["stop_reason"], "end_turn")
        self.assertIn("Received 2 tool result(s)", message["content"][0]["text"])

    def test_extended_thinking_selected_by_prompt_marker(self):
        body = json.loads(json.dumps(fixtures.ANTHROPIC_REQUEST))
        body["messages"][0]["content"][0]["text"] += " [[mock:thinking]]"
        message, done = assemble_anthropic(sse_events(self.stream(body=body)[2]))
        self.assertTrue(done)
        self.assertEqual([b["type"] for b in message["content"]], ["thinking", "text"])
        self.assertTrue(base64.b64decode(message["content"][0]["signature"]))

    def test_http_errors(self):
        status, headers, body, _ = self.stream("rate_limit")
        self.assertEqual((status, headers["retry-after"]), (429, "7"))
        self.assertEqual(json.loads(body)["error"]["type"], "rate_limit_error")
        status, _, body, _ = self.stream("overloaded")
        self.assertEqual((status, json.loads(body)["error"]["type"]), (529, "overloaded_error"))
        status, _, body, _ = self.stream("auth")
        self.assertEqual((status, json.loads(body)["error"]["type"]), (401, "authentication_error"))
        status, _, _, _ = self.request("POST", "/v1/messages", fixtures.ANTHROPIC_REQUEST, {"anthropic-version": "2023-06-01"})
        self.assertEqual(status, 401)
        status, _, body, _ = self.stream("bogus")
        self.assertEqual(status, 400)
        self.assertIn("unknown scenario", body)

    def test_mid_stream_truncation_and_error_event(self):
        status, _, body, complete = self.stream("truncate")
        self.assertEqual((status, complete), (200, False))
        message, done = assemble_anthropic(sse_events(body))
        self.assertFalse(done)
        self.assertTrue(message["content"][0]["text"])
        with self.assertRaisesRegex(RuntimeError, "overloaded_error"):
            assemble_anthropic(sse_events(self.stream("stream_error")[2]))

    def test_non_streaming(self):
        body = dict(fixtures.ANTHROPIC_REQUEST, stream=False)
        status, _, data, _ = self.stream(body=body)
        self.assertEqual((status, json.loads(data)["type"]), (200, "message"))


class ResponsesTest(HttpCase):
    def stream(self, path="/backend-api/codex/responses", scenario=None, body=None, headers=None):
        hdrs = dict(fixtures.RESPONSES_HEADERS, **(headers or {}))
        if scenario:
            hdrs["x-mock-scenario"] = scenario
        return self.request("POST", path, body or fixtures.RESPONSES_REQUEST, hdrs)

    def test_normal_stream_cached_tokens_and_codex_headers(self):
        status, headers, body, complete = self.stream()
        self.assertEqual((status, complete), (200, True))
        self.assertTrue(headers["x-codex-turn-state"].startswith("ts_mock_"))
        result = assemble_responses(sse_events(body))
        self.assertEqual(result["final"]["status"], "completed")
        self.assertEqual(result["text"], result["output"][0]["content"][0]["text"])
        self.assertEqual(result["final"]["usage"]["input_tokens_details"]["cached_tokens"], 0)
        again = assemble_responses(sse_events(self.stream()[2]))
        self.assertGreater(again["final"]["usage"]["input_tokens_details"]["cached_tokens"], 0)

    def test_reasoning_and_function_call(self):
        result = assemble_responses(sse_events(self.stream(path="/v1/responses", scenario="reasoning-tool")[2]))
        self.assertTrue(result["reasoning"])
        kinds = [item["type"] for item in result["output"]]
        self.assertEqual(kinds, ["reasoning", "function_call"])
        call = result["output"][1]
        self.assertEqual(json.loads(call["arguments"]), json.loads(result["calls"][call["id"]]))
        self.assertTrue(call["call_id"] and call["name"])
        self.assertTrue(result["output"][0]["encrypted_content"])
        follow = dict(fixtures.RESPONSES_REQUEST, input=fixtures.RESPONSES_REQUEST["input"] + result["output"] + [
            {"type": "function_call_output", "call_id": call["call_id"], "output": "ok"}])
        done = assemble_responses(sse_events(self.stream(scenario="tools", body=follow)[2]))
        self.assertIn("Received 1 tool output(s)", done["text"])

    def test_errors_and_disconnect(self):
        status, headers, body, _ = self.stream(scenario="rate_limit")
        self.assertEqual((status, headers["retry-after"]), (429, "7"))
        self.assertEqual(json.loads(body)["error"]["type"], "usage_limit_reached")
        status, _, body, _ = self.stream(path="/v1/responses", scenario="rate_limit")
        self.assertEqual(json.loads(body)["error"]["code"], "rate_limit_exceeded")
        status, _, body, _ = self.stream(scenario="auth")
        self.assertEqual((status, json.loads(body)["error"]["code"]), (401, "token_expired"))
        status, _, _, _ = self.request("POST", "/backend-api/codex/responses", fixtures.RESPONSES_REQUEST,
                                       {"authorization": "Bearer t"})
        self.assertEqual(status, 400)  # missing ChatGPT-Account-Id
        status, _, body, complete = self.stream(scenario="truncate")
        self.assertFalse(complete)
        self.assertIsNone(assemble_responses(sse_events(body))["final"])
        failed = assemble_responses(sse_events(self.stream(scenario="failed")[2]))["final"]
        self.assertEqual((failed["status"], failed["error"]["code"]), ("failed", "server_error"))


class ChatCompletionsTest(HttpCase):
    def test_stream_tool_calls_by_index_and_perplexity_citations(self):
        status, _, body, _ = self.request("POST", "/v1/chat/completions", fixtures.CHAT_REQUEST,
                                          {"authorization": "Bearer k", "x-mock-scenario": "tools"})
        self.assertEqual(status, 200)
        lines = [line[5:].strip() for line in body.splitlines() if line.startswith("data:")]
        self.assertEqual(lines[-1], "[DONE]")
        calls, finish = {}, None
        for chunk in map(json.loads, lines[:-1]):
            for choice in chunk["choices"]:
                finish = choice["finish_reason"] or finish
                for tc in choice["delta"].get("tool_calls", []):
                    slot = calls.setdefault(tc["index"], {"id": "", "name": "", "arguments": ""})
                    slot["id"] = tc.get("id") or slot["id"]
                    slot["name"] += tc.get("function", {}).get("name", "")
                    slot["arguments"] += tc.get("function", {}).get("arguments", "")
        self.assertEqual(finish, "tool_calls")
        self.assertEqual([calls[i]["name"] for i in sorted(calls)], ["read_file", "search_files"])
        self.assertEqual(json.loads(calls[0]["arguments"]), {"path": "README.md"})
        status, _, body, _ = self.request("POST", "/chat/completions", dict(fixtures.CHAT_REQUEST, stream=False),
                                          {"authorization": "Bearer pplx"})
        data = json.loads(body)
        self.assertEqual(len(data["citations"]), 2)
        self.assertEqual(data["choices"][0]["finish_reason"], "stop")
        self.assertEqual(self.request("POST", "/chat/completions", fixtures.CHAT_REQUEST)[0], 401)


class DdgParser(html.parser.HTMLParser):
    def __init__(self):
        super().__init__()
        self.links = []

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        if tag == "a" and attrs.get("class") == "result__a":
            query = urllib.parse.urlsplit(attrs["href"]).query
            self.links.append(urllib.parse.parse_qs(query)["uddg"][0])


class SearchTest(HttpCase):
    def test_backends(self):
        for name, req in json.loads(fixtures.read_fixture("search/requests.json")).items():
            with self.subTest(name):
                status, _, body, _ = self.request(req["method"], req["path"], req["body"], req["headers"])
                self.assertEqual(status, 200)
                self.assertEqual(json.loads(body), json.loads(fixtures.read_fixture("search/" + name)))
        status, _, body, _ = self.request("GET", "/res/v1/web/search?q=x&count=4", headers={"x-subscription-token": "k"})
        self.assertEqual(len(json.loads(body)["web"]["results"]), 4)
        status, _, body, _ = self.request("POST", "/search", {"query": "x", "numResults": 2, "includeDomains": ["docs.rs"]},
                                          {"x-api-key": "k"})
        self.assertTrue(all(r["url"].startswith("https://docs.rs/") for r in json.loads(body)["results"]))

    def test_failures(self):
        self.assertEqual(self.request("GET", "/res/v1/web/search?q=x")[0], 401)
        self.assertEqual(self.request("POST", "/search", {"query": "x", "api_key": ""})[0], 401)
        status, headers, _, _ = self.request("POST", "/v2/search", {"query": "x"},
                                             {"authorization": "Bearer k", "x-mock-scenario": "rate_limit"})
        self.assertEqual((status, headers["retry-after"]), (429, "7"))
        status, _, body, _ = self.request("POST", "/v1/search", {"objective": "x"},
                                          {"x-api-key": "k", "x-mock-scenario": "empty"})
        self.assertEqual(json.loads(body)["results"], [])
        self.assertEqual(self.request("POST", "/search", {"query": "x"},
                                      {"x-api-key": "k", "x-mock-scenario": "server_error"})[0], 503)

    def test_exa_mcp_and_duckduckgo(self):
        rpc = {"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "web_search_exa", "arguments": {"query": "borg", "numResults": 2}}}
        status, _, body, _ = self.request("POST", "/mcp", rpc)
        self.assertEqual((status, body), (403, "error code: 1010"))
        status, _, body, _ = self.request("POST", "/mcp", rpc, {"user-agent": "borg/2.0.0"})
        text = sse_events(body)[0][1]["result"]["content"][0]["text"]
        self.assertEqual(text.count("Title: "), 2)
        self.assertIn("URL: https://example.com/borg/1", text)
        _, _, body, _ = self.request("POST", "/mcp", rpc, {"user-agent": "borg/2.0.0", "x-mock-scenario": "rate_limit"})
        self.assertIs(sse_events(body)[0][1]["result"]["_meta"]["ai.exa/rateLimited"], True)
        status, headers, body, _ = self.request("POST", "/html/", "q=borg+agent",
                                                {"content-type": "application/x-www-form-urlencoded"})
        self.assertTrue(headers["content-type"].startswith("text/html"))
        parser = DdgParser()
        parser.feed(body)
        self.assertEqual(len(parser.links), 10)
        self.assertEqual(parser.links[0], "https://example.com/borg-agent/1")
        self.assertEqual(self.request("POST", "/html/", "q=x", {"content-type": "application/x-www-form-urlencoded",
                                                                "x-mock-scenario": "rate_limit"})[0], 202)


def b64url(data):
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def jwt(header, claims, signature=b"\x01" * 64):
    return ".".join([b64url(json.dumps(header).encode()), b64url(json.dumps(claims).encode()), b64url(signature)])


class PushTest(HttpCase):
    TOKEN = "ab" * 32

    def apns(self, token=None, auth=None, topic="ml.borg.app", body=None, **headers):
        hdrs = {"apns-topic": topic} if topic else {}
        if auth is not False:
            hdrs["authorization"] = "bearer " + (auth or jwt({"alg": "ES256", "kid": "ABC123DEFG"},
                                                             {"iss": "TEAM123456", "iat": int(time.time())}))
        hdrs.update(headers)
        status, headers_out, data, _ = self.request("POST", "/3/device/" + (token or self.TOKEN),
                                                    {"aps": {"alert": "wake"}} if body is None else body, hdrs)
        return status, headers_out, json.loads(data) if data else None

    def test_apns(self):
        status, headers, body = self.apns(**{"apns-push-type": "alert", "apns-priority": "10", "apns-id": "id-1"})
        self.assertEqual((status, headers["apns-id"], body), (200, "id-1", None))
        self.assertEqual(self.apns(token="dead" + self.TOKEN[4:])[0:3:2], (410, {"reason": "Unregistered",
                                                                                 "timestamp": 1767225600000}))
        self.assertEqual(self.apns(auth=False)[2]["reason"], "MissingProviderToken")
        self.assertEqual(self.apns(auth=jwt({"alg": "HS256", "kid": "k"}, {"iss": "t", "iat": 1}))[2]["reason"],
                         "InvalidProviderToken")
        self.assertEqual(self.apns(auth=jwt({"alg": "ES256", "kid": "k"}, {"iss": "t", "iat": 1}))[2]["reason"],
                         "ExpiredProviderToken")
        self.assertEqual(self.apns(topic=None)[2]["reason"], "MissingTopic")
        self.assertEqual(self.apns(token="nothex")[2]["reason"], "BadDeviceToken")
        self.assertEqual(self.apns(**{"apns-push-type": "nope"})[2]["reason"], "InvalidPushType")
        self.assertEqual(self.apns(body={"aps": {"alert": "x" * 5000}})[0], 413)
        self.mock.state.unregistered.add(self.TOKEN)
        self.assertEqual(self.apns()[0], 410)

    def test_fcm_with_oauth_token(self):
        path = "/v1/projects/borg-mock/messages:send"
        message = {"message": {"token": "device-1", "data": {"wake": "1"}}}
        self.assertEqual(self.request("POST", path, message)[0], 401)
        assertion = jwt({"alg": "RS256", "typ": "JWT"}, {"iss": "svc@borg.iam.gserviceaccount.com",
                                                         "scope": "https://www.googleapis.com/auth/firebase.messaging",
                                                         "aud": "https://oauth2.googleapis.com/token",
                                                         "iat": 1, "exp": 3601}, b"\x02" * 256)
        form = urllib.parse.urlencode({"grant_type": "urn:ietf:params:oauth:grant-type:jwt-bearer", "assertion": assertion})
        status, _, body, _ = self.request("POST", "/token", form, {"content-type": "application/x-www-form-urlencoded"})
        self.assertEqual(status, 200)
        bearer = {"authorization": "Bearer " + json.loads(body)["access_token"]}
        status, _, body, _ = self.request("POST", path, message, bearer)
        self.assertEqual(status, 200)
        self.assertTrue(json.loads(body)["name"].startswith("projects/borg-mock/messages/"))
        self.assertEqual(self.request("POST", path, message, {"authorization": "Bearer ya29.mock-forged"})[0], 401)
        status, _, body, _ = self.request("POST", path, {"message": {"token": "dead-1"}}, bearer)
        self.assertEqual((status, json.loads(body)["error"]["details"][0]["errorCode"]), (404, "UNREGISTERED"))
        self.assertEqual(self.request("POST", path, {"message": {"token": "a", "topic": "b"}}, bearer)[0], 400)


class CliServerTest(unittest.TestCase):
    def test_cli_control_and_clean_exit(self):
        proc = subprocess.Popen([sys.executable, SERVER, "--watch-stdin", "--scenario", "rate_limit"],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=ENV, text=True)
        try:
            url = urllib.parse.urlsplit(json.loads(proc.stdout.readline())["url"])
            conn = http.client.HTTPConnection(url.hostname, url.port, timeout=5)
            conn.request("POST", "/search", json.dumps({"query": "x"}), {"x-api-key": "k"})
            resp = conn.getresponse()
            resp.read()
            self.assertEqual(resp.status, 429)
            conn.request("POST", "/_mock/scenario", json.dumps({"scenario": "normal"}))
            conn.getresponse().read()
            conn.request("POST", "/search", json.dumps({"query": "x"}), {"x-api-key": "k"})
            resp = conn.getresponse()
            resp.read()
            self.assertEqual(resp.status, 200)
            conn.request("GET", "/_mock/requests")
            self.assertEqual(len(json.loads(conn.getresponse().read())["requests"]), 2)
            conn.close()
        finally:
            proc.stdin.close()
            self.assertEqual(proc.wait(5), 0)
            proc.stdout.close()


class AcpCase(unittest.TestCase):
    def setUp(self):
        self.clients = []
        self.tmp = tempfile.TemporaryDirectory()

    def tearDown(self):
        for client in self.clients:
            client.close()
            self.assertIsNotNone(client.proc.returncode)
        self.tmp.cleanup()

    def agent(self, scenario="normal", *extra):
        client = mock_acp.AcpClient([sys.executable, MOCK_ACP, "acp", "--sandbox", "--scenario", scenario, *extra], ENV)
        self.clients.append(client)
        return client

    @staticmethod
    def updates(client, kind):
        return [m["msg"]["params"]["update"] for m in client.transcript
                if m["dir"] == "out" and m["msg"].get("method") == "session/update"
                and m["msg"]["params"]["update"]["sessionUpdate"] == kind]

    def reply_text(self, client, start):
        return "".join(m["msg"]["params"]["update"]["content"]["text"] for m in client.transcript[start:]
                       if m["dir"] == "out" and m["msg"].get("method") == "session/update"
                       and m["msg"]["params"]["update"]["sessionUpdate"] == "agent_message_chunk")


class AcpTest(AcpCase):
    def test_lifecycle(self):
        client = self.agent()
        init = client.call("initialize", {"protocolVersion": 1, "clientCapabilities": {},
                                          "clientInfo": {"name": "borg", "version": "2"}})
        self.assertEqual(init["protocolVersion"], 1)
        self.assertIs(init["agentCapabilities"]["promptCapabilities"]["image"], True)
        self.assertIs(init["agentCapabilities"]["_meta"]["antigravity"]["systemPrompt"]["append"], True)
        sid = fixtures.acp_setup(client)
        state = client.call("_mock/state", {})["sessions"][sid]
        self.assertEqual(state["mcpServers"][0]["args"], ["__agent-mcp"])
        self.assertEqual(state["_meta"]["antigravity"]["systemPrompt"]["append"], "You are Borg.")
        self.assertEqual(state["model"], "gemini-3-pro-high")
        client.call("session/set_mode", {"sessionId": sid, "modeId": "plan"})
        self.assertEqual(self.updates(client, "current_mode_update")[-1]["currentModeId"], "plan")
        with self.assertRaises(mock_acp.RpcError) as err:
            client.call("session/set_model", {"sessionId": sid, "modelId": "gpt-6"})
        self.assertEqual(err.exception.code, -32602)
        with self.assertRaises(mock_acp.RpcError) as err:
            client.call("fs/whatever", {})
        self.assertEqual(err.exception.code, -32601)
        start = len(client.transcript)
        result = client.call("session/prompt", {"sessionId": sid, "prompt": [
            {"type": "text", "text": "Hi"}, {"type": "image", "data": "AA==", "mimeType": "image/png"}]})
        self.assertEqual(result["stopReason"], "end_turn")
        self.assertEqual(self.reply_text(client, start), "Mock Antigravity reply to: Hi")
        self.assertTrue(self.updates(client, "agent_thought_chunk"))

    def test_permission_allow_reject_and_cancel(self):
        for answer, status, stop in (("proceed_once", "completed", "end_turn"), ("cancel", "failed", "end_turn"),
                                     (None, "failed", "cancelled")):
            with self.subTest(answer):
                client = self.agent("permission")
                sid = fixtures.acp_setup(client)
                seen = []

                def on(msg):
                    if msg.get("method") == "session/request_permission":
                        seen.append(msg["params"])
                        if answer is None:
                            return {"outcome": {"outcome": "cancelled"}}
                        return {"outcome": {"outcome": "selected", "optionId": answer}}
                    return None

                result = client.call("session/prompt", fixtures.text_prompt(sid, "ls"), on)
                self.assertEqual(result["stopReason"], stop)
                self.assertEqual({o["kind"] for o in seen[0]["options"]}, {"allow_once", "allow_always", "reject_once"})
                self.assertEqual(seen[0]["toolCall"]["rawInput"], {"command": "ls -la"})
                self.assertEqual(self.updates(client, "tool_call_update")[-1]["status"], status)

    def test_permission_during_setup_and_unsupported_client_method(self):
        client = self.agent("permission-during-setup")
        sid = fixtures.acp_setup(client)  # AcpClient answers unknown requests with -32601
        replies = client.call("_mock/state", {})["clientReplies"]
        self.assertEqual(replies[0]["method"], "session/request_permission")
        client = self.agent("unsupported-client-method")
        sid = fixtures.acp_setup(client)
        start = len(client.transcript)
        client.call("session/prompt", fixtures.text_prompt(sid, "read"))
        self.assertEqual(self.reply_text(client, start), "Client answered fs/read_text_file with error -32601.")

    def test_overlapping_prompt_rejected(self):
        client = self.agent("steer")
        sid = fixtures.acp_setup(client)
        first = client.start("session/prompt", fixtures.text_prompt(sid, "one"))
        with self.assertRaises(mock_acp.RpcError) as err:
            client.call("session/prompt", fixtures.text_prompt(sid, "two"))
        self.assertEqual(err.exception.code, -32000)
        client.send({"method": "session/cancel", "params": {"sessionId": sid}})
        self.assertEqual(client.wait(first)["stopReason"], "cancelled")


class AcpSteerTest(AcpCase):
    """Antigravity omits CANCELED planner steps; Borg's continuity block must prevent duplicates."""

    def steer(self, scenario, then):
        client = self.agent(scenario)
        sid = fixtures.acp_setup(client)
        rid = client.start("session/prompt", fixtures.text_prompt(sid, "Summarize the workspace."))
        while not any(u["content"]["text"].endswith("green.") for u in self.updates(client, "agent_message_chunk")):
            client.recv()
        client.send({"method": "session/cancel", "params": {"sessionId": sid}})
        self.assertEqual(client.wait(rid)["stopReason"], "cancelled")
        start = len(client.transcript)
        reply = client.call("session/prompt", fixtures.text_prompt(sid, then))
        self.assertEqual(reply["stopReason"], "end_turn")
        return client, self.reply_text(client, start)

    def test_omitted_step_is_repeated_without_continuity_block(self):
        client, text = self.steer("cancel-omit-history", "Also mention the tests.")
        self.assertTrue(text.startswith(mock_acp.STEER_STEP_TEXT))
        check = client.call("_mock/state", {})["continuity"][-1]
        self.assertFalse(check["deduplicated"])

    def test_continuity_block_prevents_duplicate(self):
        client, text = self.steer("cancel-omit-history",
                                  fixtures.continuity_block(mock_acp.STEER_STEP_TEXT) + "Also mention the tests.")
        self.assertEqual(text, "Mock Antigravity reply to: Also mention the tests.")
        self.assertTrue(client.call("_mock/state", {})["continuity"][-1]["deduplicated"])

    def test_block_with_pre_tool_text_is_not_accepted(self):
        wrong = fixtures.continuity_block(mock_acp.PRE_TOOL_TEXT + mock_acp.STEER_STEP_TEXT)
        _, text = self.steer("cancel-omit-history", wrong + "Also mention the tests.")
        self.assertTrue(text.startswith(mock_acp.STEER_STEP_TEXT))

    def test_retained_history_scenario_never_duplicates(self):
        client, text = self.steer("steer", "Also mention the tests.")
        self.assertEqual(text, "Mock Antigravity reply to: Also mention the tests.")
        history = client.call("_mock/state", {})["sessions"]["mock-session-1"]["history"]
        self.assertEqual(history[0]["steps"], [mock_acp.PRE_TOOL_TEXT, mock_acp.STEER_STEP_TEXT])


FAKE_MCP = r"""
import json, os, sys
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    if msg["method"] == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake"}}
    elif msg["method"] == "tools/list":
        result = {"tools": [{"name": "runtime_exec", "inputSchema": {"type": "object"}}]}
    else:
        text = json.dumps({"args": msg["params"]["arguments"], "provider": os.environ.get("BORG_AGENT_TOOL_PROVIDER")})
        result = {"content": [{"type": "text", "text": text}], "isError": False}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"""


class AcpMcpTest(AcpCase):
    def test_mcp_callback_into_borg_agent_and_record(self):
        script = os.path.join(self.tmp.name, "fake_mcp.py")
        record = os.path.join(self.tmp.name, "acp.ndjson")
        with open(script, "w") as fh:
            fh.write(FAKE_MCP)
        client = self.agent("mcp-callback", "--record", record, "--mcp-args", '{"code":"1+1"}')
        client.call("initialize", {"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": {"name": "borg"}})
        sid = client.call("session/new", {"cwd": self.tmp.name, "mcpServers": [
            {"name": "borg_agent", "command": sys.executable, "args": [script],
             "env": [{"name": "BORG_AGENT_TOOL_PROVIDER", "value": "antigravity"}]}]})["sessionId"]
        start = len(client.transcript)
        client.call("session/prompt", fixtures.text_prompt(sid, "use the tool"))
        done = self.updates(client, "tool_call_update")[-1]
        self.assertEqual(done["status"], "completed")
        payload = json.loads(done["content"][0]["content"]["text"])
        self.assertEqual(payload, {"args": {"code": "1+1"}, "provider": "antigravity"})
        self.assertIn("returned", self.reply_text(client, start))
        self.assertEqual(client.close(), 0)
        with open(record) as fh:
            frames = [json.loads(line) for line in fh]
        self.assertEqual(frames[0]["dir"], "in")
        self.assertEqual(frames[0]["msg"]["method"], "initialize")


class FixtureTest(unittest.TestCase):
    def test_golden_fixtures_match_mocks(self):
        self.assertEqual(fixtures.drift(fixtures.render()), [],
                         "regenerate with: python3 tools/mock_providers/fixtures.py")

    def test_golden_streams_satisfy_contract_assemblers(self):
        def read(rel):
            with open(os.path.join(fixtures.ROOT, rel), encoding="utf-8") as fh:
                return fh.read()

        for name in ("normal", "tools", "thinking"):
            self.assertTrue(assemble_anthropic(sse_events(read(f"anthropic/stream_{name}.sse")))[1], name)
        self.assertFalse(assemble_anthropic(sse_events(read("anthropic/stream_truncate.sse")))[1])
        for name in ("normal", "tools"):
            self.assertEqual(assemble_responses(sse_events(read(f"openai/responses_stream_{name}.sse")))["final"]["status"],
                             "completed")
        table = json.loads(read("tui/input_sequences.json"))
        for row in table["inputs"] + table["outputs"]:
            self.assertEqual(ast.literal_eval("b'" + row["escaped"] + "'"), bytes.fromhex(row["hex"]), row["name"])
        dup = [json.loads(line) for line in read("acp/cancel_omit_history_duplicate.ndjson").splitlines()]
        self.assertEqual(dup[-1]["msg"]["result"]["stopReason"], "end_turn")


if __name__ == "__main__":
    unittest.main()
