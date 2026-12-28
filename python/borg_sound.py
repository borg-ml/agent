"""OpenAI Sound transport for Borg. Only Codex's signed-in MCP connector, never an agent turn."""

import argparse
from contextlib import contextmanager
import hashlib
import io
import json
import os
from pathlib import Path
import queue
import re
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import wave


class SoundError(RuntimeError):
    pass


CONNECTOR = "connector_openai_audiogen"
GENERATE = "sound.generate_audio"
RESULT = "sound.get_audio_result"
TASK = re.compile(r"\b(?:ag|audiogen)_[0-9a-f]{32}\b")


def digest(data):
    return hashlib.sha256(data).hexdigest()


@contextmanager
def sound():
    # The plugin is a subscription entitlement, not an OpenAI API model. Let the official
    # client own its login. Start in an empty directory, with no project context or turn.
    env = {k: v for k, v in os.environ.items() if k not in ("OPENAI_API_KEY", "CODEX_API_KEY")}
    with tempfile.TemporaryDirectory() as work:
        try:
            proc = subprocess.Popen(
                ["codex", "app-server", "--listen", "stdio://"], cwd=work, env=env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            )
        except OSError:
            raise SoundError("Install the Codex CLI and sign in with ChatGPT") from None
        try:
            client = SoundClient(proc)
            client.connect(work)
            yield client
        finally:
            proc.stdin.close()
            if proc.poll() is None:
                proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
            proc.stdout.close()


class SoundClient:
    def __init__(self, process):
        self.process = process
        self.replies = queue.Queue()
        self.counter = 0
        self.deadline = time.monotonic() + 260
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        # Never log incoming JSON: app inventory and temporary download links are private.
        try:
            for line in self.process.stdout:
                msg = json.loads(line)
                if "id" in msg:
                    self.replies.put(msg)
        except (ValueError, OSError):
            pass
        finally:
            self.replies.put(None)

    def rpc(self, method, params, *, notify=False):
        self.counter += 1
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            request["id"] = self.counter
        self.process.stdin.write(json.dumps(request).encode() + b"\n")
        self.process.stdin.flush()
        if notify:
            return
        try:
            reply = self.replies.get(timeout=max(0, self.deadline - time.monotonic()))
        except queue.Empty:
            raise SoundError(f"Timed out during {method}; no automatic resubmission") from None
        if not reply or "method" in reply or reply.get("id") != self.counter or "result" not in reply:
            raise SoundError(f"Codex did not complete {method}; check login and Sound plugin access")
        return reply["result"]

    def connect(self, work):
        self.rpc("initialize", {"clientInfo": {"name": "borg", "version": "1"},
                                "capabilities": {"experimentalApi": True}})
        self.rpc("initialized", {}, notify=True)
        account = self.rpc("account/read", {"refreshToken": False}).get("account")
        if not account or account.get("type") != "chatgpt":
            raise SoundError("Sign in to Codex with ChatGPT; no API-key fallback")
        thread = self.rpc("thread/start", {"ephemeral": True, "cwd": work, "sandbox": "read-only",
                                           "approvalPolicy": "never", "modelProvider": "openai"})
        if thread["modelProvider"] != "openai":
            raise SoundError("Expected the OpenAI subscription provider")
        self.thread = thread["thread"]["id"]
        servers = self.rpc("mcpServerStatus/list", {"threadId": self.thread, "limit": 1000})
        tools = next((s["tools"] for s in servers["data"] if s["name"] == "codex_apps"), {})
        for name in (GENERATE, RESULT):
            if tools.get(name, {}).get("_meta", {}).get("connector_id") != CONNECTOR:
                raise SoundError("Enable the official Sound plugin in the signed-in Codex account")

    def call(self, tool, args):
        result = self.rpc("mcpServer/tool/call", {"threadId": self.thread, "server": "codex_apps",
                                                  "tool": tool, "arguments": args})
        if result.get("isError"):
            raise SoundError(f"OpenAI Sound rejected {tool}; stopped without retrying")
        return result["content"]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def download(link):
    url = link["_meta"]["openai/downloadUrl"]
    parsed = urllib.parse.urlsplit(url)
    if not (parsed.scheme == "https" and parsed.hostname and parsed.hostname.endswith(".oaiusercontent.com")
            and parsed.username is None and parsed.port in (None, 443)):
        raise SoundError("Unexpected Sound file origin")
    size = link["size"]
    if type(size) is not int or not 1 <= size <= 40 * 1024**2:
        raise SoundError("Invalid Sound file size")
    # The URL is short-lived and already authorized. No cookies, provider headers or redirects.
    with urllib.request.build_opener(NoRedirect()).open(url, timeout=30) as response:
        data = response.read(size + 1)
    if len(data) != size:
        raise SoundError("Incomplete Sound file")
    return data


def pair(links, seconds):
    by_type = {b["mimeType"]: b for b in links}
    wav = by_type.get("audio/wav")
    dat = by_type.get("application/octet-stream")
    if (len(links) != 2 or not wav or not dat or not wav["name"].endswith(".wav")
            or dat["name"] != wav["name"][:-4] + ".dat"):
        raise SoundError("Expected a single matching WAV and state pair")
    data = download(wav)
    with wave.open(io.BytesIO(data), "rb") as clip:
        frames = clip.getnframes()
        if (clip.getnchannels() != 2 or clip.getsampwidth() != 2 or clip.getframerate() != 48000
                or frames != round(seconds * 48000) or len(clip.readframes(frames + 1)) != frames * 4
                or int.from_bytes(data[4:8], "little") + 8 != len(data)):
            raise SoundError("Unexpected or incomplete Sound PCM")
    return data, download(dat), frames


def encode(obj):
    return (json.dumps(obj, sort_keys=True) + "\n").encode()


def publish(files):
    # Create without replacement; publish the JSON last as the commit marker.
    with tempfile.TemporaryDirectory(dir=files[0][0].parent) as tmp:
        links = []
        try:
            for path, data in files:
                src = Path(tmp, path.name)
                src.write_bytes(data)
                src.chmod(0o600)
                os.link(src, path)
                links.append((src, path))
        except BaseException:
            for src, path in links:
                if path.exists() and not path.is_symlink() and path.samefile(src):
                    path.unlink()
            raise


def generate(prompt, seconds, out, *, seed=None, resume=False):
    """Use the local ChatGPT subscription. Write a new WAV, signed state and receipt; never play."""
    if not isinstance(prompt, str) or not prompt.strip() or len(prompt) > 4000:
        raise SoundError("Expected a prompt of 1–4000 characters")
    if type(seconds) not in (int, float) or not 0.1 <= seconds <= 180 or round(seconds, 1) != seconds:
        raise SoundError("Seconds must be 0.1 to 180 in tenths")
    if seed is not None and (type(seed) is not int or not 0 <= seed < 2**53):
        raise SoundError("Seed must be an integer in [0, 2^53)")
    path = Path(out)
    if path.suffix != '.wav':
        raise SoundError("Choose a new .wav output path")
    state, receipt, pending = (path.with_suffix(ext) for ext in (".dat", ".json", ".pending"))
    path.parent.mkdir(parents=True, exist_ok=True)
    if any(os.path.lexists(f) for f in (path, state, receipt)):
        raise SoundError("Output exists; not overwriting or submitting")
    request = {"seconds": seconds, "seed": seed, "prompt_sha256": digest(prompt.encode())}
    task_id = None
    if resume:
        if pending.is_symlink() or not pending.is_file() or pending.stat().st_size > 1024:
            raise SoundError("No recoverable task at this path")
        record = json.loads(pending.read_bytes())
        task_id = record.pop("task_id", "")
        if record != request or not TASK.fullmatch(task_id):
            raise SoundError("Recovery requires a known task and identical inputs")
    elif os.path.lexists(pending):
        raise SoundError("A prior request may be pending. Use --resume for a known task")
    with sound() as client:
        if not resume:
            # Claim the path before calling the service. A lost response must not trigger a second generation.
            args = {"caption": {"description": prompt}, "seconds": seconds}
            if seed is not None:
                args["seed"] = seed
            with pending.open("xb") as marker:
                content = client.call(GENERATE, args)
                task_id = task(content)
                marker.write(encode({**request, "task_id": task_id}))
        else:
            content = client.call(RESULT, {"task_id": task_id})
        while True:
            if task(content) != task_id:
                raise SoundError("Mismatched Sound task")
            links = [b for b in content if b["type"] == "resource_link"]
            if links:
                break
            status = " ".join(b["text"] for b in content if b["type"] == "text").lower()
            if not re.search(r"\bpending\b|\bin progress\b|\bprocessing\b", status) or re.search(
                r"\berror\b|\bfailed\b|\bbusy\b|rate.limit|\bblocked\b", status
            ):
                raise SoundError("Sound did not return a pending or completed clip; stopped")
            if time.monotonic() + 10 >= client.deadline:
                raise SoundError("Still pending; --resume retrieves this task without resubmitting")
            time.sleep(10)
            content = client.call(RESULT, {"task_id": task_id})
    data, latents, frames = pair(links, seconds)
    result = {
        "schema": "borg.sound.v1", "provider": "openai", "billing": "subscription",
        "model": "audiogen", "tool": GENERATE, "task_id": task_id, **request,
        "path": path.name, "sha256": digest(data), "bytes": len(data), "media_type": "audio/wav",
        "sample_format": "s16le", "sample_rate_hz": 48000, "channels": 2, "frames": frames,
        "state": {"path": state.name, "sha256": digest(latents), "bytes": len(latents)},
    }
    publish([(state, latents), (path, data), (receipt, encode(result))])
    pending.unlink()
    return result


def task(content):
    ids = {i for b in content if b["type"] == "text" for i in TASK.findall(b["text"])}
    if len(ids) != 1:
        raise SoundError("Missing or ambiguous Sound task; not resubmitting")
    return ids.pop()


def main():
    parser = argparse.ArgumentParser(prog="borg sound", allow_abbrev=False,
        usage="borg sound --subscription --seconds N --out FILE.wav [--seed N] [--resume] -- PROMPT",
        description="Create an original sound via OpenAI Sound in signed-in Codex. Sends the prompt; no playback.")
    parser.add_argument("--subscription", action="store_true", required=True)
    parser.add_argument("--seconds", type=float, required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--seed", type=int)
    parser.add_argument("--resume", action="store_true", help="Retrieve an existing task only; repeat the same arguments")
    parser.add_argument("prompt")
    args = parser.parse_args()
    try:
        print(json.dumps(generate(args.prompt, args.seconds, args.out, seed=args.seed, resume=args.resume), sort_keys=True))
    except SoundError as exc:
        parser.exit(1, f"borg sound: {exc}\n")
    except Exception:
        # Never pass a signed URL, app-server data or provider exception to the transcript.
        parser.exit(1, "borg sound: could not complete the request or verify its files; no automatic retry\n")


if __name__ == "__main__":
    main()
