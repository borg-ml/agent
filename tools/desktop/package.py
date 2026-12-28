#!/usr/bin/env python3
"""Build and exercise both the single-file Rust upgrade and Grail update payload."""
import ctypes
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import uuid
import zipfile


def run(*args, env=None):
    print('+', *args, flush=True)
    return subprocess.check_output(args, text=True, timeout=45, env=env).strip()


def _sse(event, data):
    return f'event: {event}\ndata: {json.dumps(data, separators=(",", ":"))}\n\n'


def _anthropic_sse_payload(model, content, stop_reason):
    msg_id = 'msg_smoke_' + uuid.uuid4().hex[:16]
    start = {
        'id': msg_id,
        'type': 'message',
        'role': 'assistant',
        'model': model,
        'content': [],
        'stop_reason': None,
        'stop_sequence': None,
        'usage': {'input_tokens': 16, 'output_tokens': 1},
    }
    events = [_sse('message_start', {'type': 'message_start', 'message': start})]
    for idx, block in enumerate(content):
        if block['type'] == 'text':
            opening = {'type': 'text', 'text': ''}
            deltas = [{'type': 'text_delta', 'text': block['text']}]
        else:
            opening = {'type': 'tool_use', 'id': block['id'], 'name': block['name'], 'input': {}}
            raw_json = json.dumps(block['input'], separators=(',', ':'))
            deltas = [{'type': 'input_json_delta', 'partial_json': raw_json}]
        events.append(_sse('content_block_start', {'type': 'content_block_start', 'index': idx, 'content_block': opening}))
        for delta in deltas:
            events.append(_sse('content_block_delta', {'type': 'content_block_delta', 'index': idx, 'delta': delta}))
        events.append(_sse('content_block_stop', {'type': 'content_block_stop', 'index': idx}))
    events.append(_sse('message_delta', {
        'type': 'message_delta',
        'delta': {'stop_reason': stop_reason, 'stop_sequence': None},
        'usage': {'input_tokens': 16, 'output_tokens': 16},
    }))
    events.append(_sse('message_stop', {'type': 'message_stop'}))
    return ''.join(events).encode('utf-8')


def _tool_result_text(block):
    content = block.get('content', '')
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return '\n'.join(
            item.get('text', '') for item in content
            if isinstance(item, dict) and item.get('type') == 'text'
        )
    return json.dumps(content)


class _MockAnthropicServer:
    """Minimal local Anthropic Messages SSE mock that drives tool execution."""

    def __init__(self, tool_calls):
        self.tool_calls = tool_calls
        self.lock = threading.Lock()
        self.requests = []
        self.tool_results = {}
        self.got_results = threading.Event()
        self.errors = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = 'HTTP/1.1'

            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get('Content-Length', '0'))
                raw = self.rfile.read(length)
                try:
                    body = json.loads(raw.decode('utf-8'))
                except ValueError as exc:
                    with outer.lock:
                        outer.errors.append(f'invalid JSON request: {exc}')
                    self.send_response(400)
                    self.send_header('Content-Length', '0')
                    self.send_header('Connection', 'close')
                    self.end_headers()
                    return

                messages = body.get('messages') or []
                results = []
                if messages and messages[-1].get('role') == 'user' and isinstance(messages[-1].get('content'), list):
                    results = [
                        b for b in messages[-1]['content']
                        if isinstance(b, dict) and b.get('type') == 'tool_result'
                    ]

                with outer.lock:
                    outer.requests.append(body)
                    if results:
                        for block in results:
                            outer.tool_results[block.get('tool_use_id', '')] = block
                        outer.got_results.set()

                model = body.get('model') or 'mock-model'
                if results:
                    payload = _anthropic_sse_payload(
                        model,
                        [{'type': 'text', 'text': 'Smoke test completed.'}],
                        'end_turn',
                    )
                else:
                    payload = _anthropic_sse_payload(model, outer.tool_calls, 'tool_use')

                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream; charset=utf-8')
                self.send_header('Cache-Control', 'no-cache')
                self.send_header('Content-Length', str(len(payload)))
                self.send_header('Connection', 'close')
                self.end_headers()
                self.wfile.write(payload)
                self.wfile.flush()

        self.httpd = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.url = f'http://127.0.0.1:{self.httpd.server_address[1]}'
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *exc):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


def _local_rpc(sock_path, method, params=None, timeout=15.0):
    req = json.dumps({'id': 1, 'method': method, 'params': params or {}}, separators=(',', ':')).encode('utf-8') + b'\n'
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as conn:
        conn.settimeout(timeout)
        conn.connect(sock_path)
        conn.sendall(req)
        buf = bytearray()
        while b'\n' not in buf:
            chunk = conn.recv(65536)
            if not chunk:
                raise SystemExit(f'borgd closed local socket before answering {method}')
            buf += chunk
    line = bytes(buf.split(b'\n', 1)[0]).decode('utf-8')
    reply = json.loads(line)
    if 'error' in reply:
        raise SystemExit(f'borgd RPC {method} failed: {reply["error"]}')
    return reply['result']


def _stop_daemon(proc):
    if proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def _dump_log(log_path):
    try:
        text = log_path.read_text(encoding='utf-8', errors='replace').strip()
    except OSError:
        return ''
    return f'\n--- borgd.log ---\n{text}' if text else ''


def verify_tool_execution(daemon, version):
    """Start an isolated borgd against a local mock Anthropic server and verify storage + tool execution."""
    windows = sys.platform == 'win32'
    # Keep Unix domain socket paths short (macOS sun_path limit is 104 bytes).
    tmp_parent = '/tmp' if (not windows and Path('/tmp').is_dir()) else None
    tool_calls = [
        {
            'type': 'tool_use',
            'id': 'toolu_smoke_exec',
            'name': 'exec',
            'input': {'cmd': 'echo borg-smoke-exec-ok && df -h .'},
        },
        {
            'type': 'tool_use',
            'id': 'toolu_smoke_py',
            'name': 'runtime_exec',
            'input': {
                'action': 'smoke test',
                'blocking': True,
                'code': "r = borg.exec('echo borg-smoke-nested-ok')\nprint('borg-smoke-py', 2 + 2, r['stdout'].strip())",
            },
        },
    ]

    with tempfile.TemporaryDirectory(prefix='bs-', dir=tmp_parent) as tmp, _MockAnthropicServer(tool_calls) as mock:
        root = Path(tmp)
        home = root / 'h'
        cfg = root / 'c'
        data = root / 'd'
        ws = root / 'w'
        for d in (home, cfg, ws):
            d.mkdir(parents=True, exist_ok=True)
        sock_path = str(root / 'd.sock')
        log_path = root / 'borgd.log'

        env = dict(os.environ)
        for key in (
            'BORG_HOME', 'BORG_CLAUDE_CONFIG_DIR', 'CLAUDE_CONFIG_DIR',
            'CLAUDE_SECURESTORAGE_CONFIG_DIR', 'CODEX_HOME', 'BORG_OPENAI_AUTH_FILE',
            'BORG_SUBSCRIPTION', 'ANTHROPIC_BASE_URL', 'BORG_NO_WARM_ACP',
        ):
            env.pop(key, None)
        py_dir = str(Path(sys.executable).resolve().parent)
        cur_path = env.get('PATH', '')
        path_parts = cur_path.split(os.pathsep) if cur_path else []
        if py_dir not in path_parts:
            env['PATH'] = py_dir + (os.pathsep + cur_path if cur_path else '')
        env.update({
            'HOME': str(home),
            'USERPROFILE': str(home),
            'XDG_CONFIG_HOME': str(cfg),
            'XDG_DATA_HOME': str(data),
            'XDG_RUNTIME_DIR': str(root),
            'LOCALAPPDATA': str(root),
            'ANTHROPIC_API_KEY': 'sk-ant-smoke-test',
        })

        relay_bin = Path(daemon).with_name('borg-relay.exe' if windows else 'borg-relay')
        relay_proc = None
        relay_log = root / 'relay.log'
        relay_url = None
        if relay_bin.is_file():
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
                s.bind(('127.0.0.1', 0))
                relay_port = s.getsockname()[1]
            relay_url = f'ws://127.0.0.1:{relay_port}'

        daemon_cmd = [
            str(daemon),
            '--data-dir', str(data),
            '--config-dir', str(cfg),
            '--socket', sock_path,
            '--listen', '127.0.0.1:0',
            '--provider', 'claude',
            '--model', 'mock-model',
            '--provider-base', mock.url,
            '--workspace', str(ws),
            '--no-warm-acp',
            '--no-self-update',
        ]
        if relay_url:
            daemon_cmd.extend(['--relay', relay_url])

        with open(log_path, 'wb') as log_file, open(relay_log, 'wb') as relay_log_file:
            if relay_url:
                relay_proc = subprocess.Popen(
                    [str(relay_bin), '--no-tls', '--listen', f'127.0.0.1:{relay_port}'],
                    env=env, stdout=relay_log_file, stderr=subprocess.STDOUT,
                )
                ready_deadline = time.monotonic() + 5.0
                while time.monotonic() < ready_deadline:
                    if relay_proc.poll() is not None:
                        raise SystemExit(f'smoke borg-relay exited with {relay_proc.returncode}{_dump_log(relay_log)}')
                    try:
                        with socket.create_connection(('127.0.0.1', relay_port), timeout=0.2):
                            break
                    except OSError:
                        time.sleep(0.05)
                else:
                    _stop_daemon(relay_proc)
                    raise SystemExit(f'smoke borg-relay did not open port {relay_port}{_dump_log(relay_log)}')

            proc = subprocess.Popen(daemon_cmd, env=env, stdout=log_file, stderr=subprocess.STDOUT)
            try:
                status = None
                for _ in range(60):
                    if proc.poll() is not None:
                        raise SystemExit(f'smoke borgd exited with {proc.returncode}{_dump_log(log_path)}')
                    probe = subprocess.run(
                        [str(daemon), 'status', '--socket', sock_path, '--json'],
                        env=env, capture_output=True, text=True, timeout=10,
                    )
                    if probe.returncode == 0 and probe.stdout.strip():
                        status = json.loads(probe.stdout)
                        if not relay_url or status.get('relay_connected'):
                            break
                    time.sleep(0.25)
                if not status or not status.get('ok'):
                    raise SystemExit(f'smoke borgd did not become ready: {status!r}{_dump_log(log_path)}')
                if status.get('version') != version:
                    raise SystemExit(f'smoke borgd version mismatch: {status!r}')
                if status.get('storage_degraded') or status.get('memory_only') or status.get('disk_full'):
                    raise SystemExit(f'smoke borgd started in degraded/memory-only storage: {status!r}{_dump_log(log_path)}')
                if not status.get('direct_port'):
                    raise SystemExit(f'smoke borgd did not bind --listen TCP port: {status!r}{_dump_log(log_path)}')
                if relay_url and not status.get('relay_connected'):
                    raise SystemExit(f'smoke borgd did not connect to {relay_url}: {status!r}{_dump_log(log_path)}{_dump_log(relay_log)}')
                journal = data / 'journal.db'
                if not journal.is_file() or journal.stat().st_size == 0:
                    raise SystemExit(f'smoke borgd did not create on-disk journal.db in {data}{_dump_log(log_path)}')

                if windows:
                    print('smoke: verified durable storage, local IPC, direct TCP listener, and relay connection on Windows', flush=True)
                    return

                created = _local_rpc(sock_path, 'session.create', {
                    'cwd': str(ws),
                    'title': 'smoke',
                    'provider': 'claude',
                    'model': 'mock-model',
                })
                session_id = created['session_id']
                _local_rpc(sock_path, 'session.prompt', {
                    'session_id': session_id,
                    'message_id': str(uuid.uuid4()),
                    'text': 'Run the smoke test tools.',
                })

                deadline = time.monotonic() + 45.0
                while not mock.got_results.wait(timeout=0.2):
                    if proc.poll() is not None:
                        raise SystemExit(f'smoke borgd exited during tool execution ({proc.returncode}){_dump_log(log_path)}')
                    if time.monotonic() >= deadline:
                        raise SystemExit(
                            f'timed out waiting for tool results (requests={len(mock.requests)}, '
                            f'errors={mock.errors}){_dump_log(log_path)}'
                        )

                if mock.errors:
                    raise SystemExit(f'mock provider errors: {mock.errors}{_dump_log(log_path)}')

                exec_res = mock.tool_results.get('toolu_smoke_exec')
                if not exec_res or exec_res.get('is_error'):
                    raise SystemExit(f'exec tool failed: {exec_res!r}{_dump_log(log_path)}')
                exec_text = _tool_result_text(exec_res)
                exec_obj = json.loads(exec_text)
                exec_stdout = exec_obj.get('stdout', '')
                exec_lines = [ln for ln in exec_stdout.splitlines() if ln.strip()]
                if exec_obj.get('exit_code') != 0 or 'borg-smoke-exec-ok' not in exec_stdout or len(exec_lines) < 2:
                    raise SystemExit(f'unexpected exec tool output: {exec_obj!r}{_dump_log(log_path)}')

                py_res = mock.tool_results.get('toolu_smoke_py')
                if not py_res or py_res.get('is_error'):
                    raise SystemExit(f'runtime_exec tool failed: {py_res!r}{_dump_log(log_path)}')
                py_text = _tool_result_text(py_res)
                py_obj = json.loads(py_text)
                if not py_obj.get('ok') or 'borg-smoke-py 4 borg-smoke-nested-ok' not in py_obj.get('stdout', ''):
                    raise SystemExit(f'unexpected runtime_exec tool output: {py_obj!r}{_dump_log(log_path)}')

                done_deadline = time.monotonic() + 15.0
                final_status = None
                while time.monotonic() < done_deadline:
                    final_status = _local_rpc(sock_path, 'daemon.status')
                    sessions = _local_rpc(sock_path, 'sessions.list')
                    mine = next((s for s in sessions if s.get('session_id') == session_id), None)
                    if final_status.get('turns_completed', 0) >= 1 and mine and not mine.get('busy'):
                        break
                    time.sleep(0.1)
                else:
                    raise SystemExit(f'smoke turn did not finish cleanly: status={final_status!r}{_dump_log(log_path)}')

                if final_status.get('storage_degraded') or final_status.get('memory_only') or final_status.get('disk_full'):
                    raise SystemExit(f'smoke borgd degraded to memory-only during turn: {final_status!r}{_dump_log(log_path)}')
                if not journal.is_file() or journal.stat().st_size == 0:
                    raise SystemExit(f'journal.db missing after smoke turn{_dump_log(log_path)}')
                print('smoke: verified durable storage, exec (df -h), and runtime_exec (Python worker + borg.exec)', flush=True)
            finally:
                _stop_daemon(proc)
                if relay_proc is not None:
                    _stop_daemon(relay_proc)


def verify(cli, daemon, version):
    if run(cli, '--version') != f'borg {version}':
        raise SystemExit('launcher does not satisfy legacy updater version check')
    run(cli, 'update', '--handoff-only')
    with subprocess.Popen([daemon, '--no-warm-acp', '--no-self-update']) as proc:
        try:
            for _ in range(60):
                if proc.poll() is not None:
                    raise SystemExit(f'packaged daemon exited with {proc.returncode}')
                if subprocess.run([cli, 'status'], timeout=10).returncode == 0:
                    break
                time.sleep(0.25)
            else:
                raise SystemExit('packaged CLI cannot reach daemon')
            report = json.loads(run(cli, 'doctor', '--json'))
            if not report['ok'] or report['version'] != version:
                raise SystemExit(report)
            if not json.loads(run(cli, 'remote', 'status', '--json'))['host_id']:
                raise SystemExit('local IPC request failed')
        finally:
            _stop_daemon(proc)
    verify_tool_execution(daemon, version)


def _cli_version():
    match = re.search(r'^const VERSION: string = "([\d.]+)";',
                      Path('borg/src/bin/borg_main.grl').read_text(encoding='utf-8'), re.M)
    if not match:
        raise SystemExit('missing CLI version')
    return match[1]


def _build_macos_icns(src_png: Path, out_icns: Path) -> None:
    """Build a multi-resolution macOS .icns bundle from a 1024x1024 PNG using sips + iconutil."""
    with tempfile.TemporaryDirectory(prefix='borg-icns-') as tmp:
        iconset = Path(tmp) / 'Borg.iconset'
        iconset.mkdir()
        specs = [
            ('icon_16x16.png', 16),
            ('icon_16x16@2x.png', 32),
            ('icon_32x32.png', 32),
            ('icon_32x32@2x.png', 64),
            ('icon_128x128.png', 128),
            ('icon_128x128@2x.png', 256),
            ('icon_256x256.png', 256),
            ('icon_256x256@2x.png', 512),
            ('icon_512x512.png', 512),
            ('icon_512x512@2x.png', 1024),
        ]
        for fname, px in specs:
            subprocess.run(
                ['sips', '-z', str(px), str(px), str(src_png), '--out', str(iconset / fname)],
                check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
        subprocess.run(['iconutil', '-c', 'icns', str(iconset), '-o', str(out_icns)], check=True)


def _embed_windows_ico(exe_path: Path, ico_path: Path) -> None:
    """Embed a multi-resolution .ico file as RT_GROUP_ICON #1 in a Windows PE executable."""
    raw = ico_path.read_bytes()
    if len(raw) < 6:
        raise SystemExit(f'invalid .ico: {ico_path}')
    reserved, ico_type, count = struct.unpack_from('<HHH', raw, 0)
    if reserved != 0 or ico_type != 1 or count == 0:
        raise SystemExit(f'invalid .ico header: {ico_path}')

    kernel32 = ctypes.WinDLL('kernel32', use_last_error=True)
    kernel32.BeginUpdateResourceW.argtypes = [ctypes.c_wchar_p, ctypes.c_bool]
    kernel32.BeginUpdateResourceW.restype = ctypes.c_void_p
    kernel32.UpdateResourceW.argtypes = [
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p,
        ctypes.c_uint16, ctypes.c_void_p, ctypes.c_uint32,
    ]
    kernel32.UpdateResourceW.restype = ctypes.c_bool
    kernel32.EndUpdateResourceW.argtypes = [ctypes.c_void_p, ctypes.c_bool]
    kernel32.EndUpdateResourceW.restype = ctypes.c_bool

    h = kernel32.BeginUpdateResourceW(str(exe_path), False)
    if not h:
        raise ctypes.WinError(ctypes.get_last_error())
    discard = True
    try:
        grp = bytearray(struct.pack('<HHH', 0, 1, count))
        rt_icon = ctypes.c_void_p(3)
        rt_group_icon = ctypes.c_void_p(14)
        lang_en_us = 0x0409
        for idx in range(count):
            w, ht, colors, resv, planes, bpp, size, offset = struct.unpack_from('<BBBBHHII', raw, 6 + idx * 16)
            frame = raw[offset:offset + size]
            if len(frame) != size:
                raise SystemExit(f'truncated .ico frame {idx} in {ico_path}')
            icon_id = idx + 1
            buf = ctypes.create_string_buffer(frame, size)
            if not kernel32.UpdateResourceW(h, rt_icon, ctypes.c_void_p(icon_id), lang_en_us, buf, size):
                raise ctypes.WinError(ctypes.get_last_error())
            grp += struct.pack('<BBBBHHIH', w, ht, colors, resv, planes, bpp, size, icon_id)
        grp_buf = ctypes.create_string_buffer(bytes(grp), len(grp))
        if not kernel32.UpdateResourceW(h, rt_group_icon, ctypes.c_void_p(1), lang_en_us, grp_buf, len(grp)):
            raise ctypes.WinError(ctypes.get_last_error())
        discard = False
    finally:
        if not kernel32.EndUpdateResourceW(h, discard) and not discard:
            raise ctypes.WinError(ctypes.get_last_error())


def main(target):
    windows = sys.platform == 'win32'
    suffix = '.exe' if windows else ''
    version = _cli_version()
    stage = Path('stage').resolve()
    workers = stage / 'share/borg/python'
    workers.mkdir(parents=True)
    for name in ('borg_worker.py', 'borg_sdk.py', 'borg_sound.py', 'borg_preview.py', 'protocol.py', 'borg_worker_bun.js'):
        shutil.copyfile(Path('python') / name, workers / name)

    # Bundle platform app icons into share/borg/ and embed Windows PE icons directly in the executables.
    share_borg = stage / 'share/borg'
    if windows:
        ico_src = Path('assets/borg-logo.ico')
        png_src = Path('assets/borg-logo-solid.png')
        if ico_src.is_file():
            shutil.copyfile(ico_src, share_borg / 'borg.ico')
            ui_exe = stage / 'bin/borg-ui.exe'
            if ui_exe.is_file():
                _embed_windows_ico(ui_exe, ico_src)
        if png_src.is_file():
            shutil.copyfile(png_src, share_borg / 'borg-icon.png')
    elif sys.platform == 'darwin':
        mac_png = Path('assets/borg-logo-macos.png')
        if not mac_png.is_file():
            mac_png = Path('assets/borg-logo-solid.png')
        if mac_png.is_file():
            shutil.copyfile(mac_png, share_borg / 'borg-icon.png')
            _build_macos_icns(mac_png, share_borg / 'Borg.icns')

    bins = ['borg', 'borgd', 'borg-relay']
    if (stage / 'bin' / ('borg-ui' + suffix)).is_file():
        bins.append('borg-ui')
    for name in bins:
        actual = run(stage / 'bin' / (name + suffix), '--version')
        if actual.split()[:2] != [name, version]:
            raise SystemExit(f'wrong {name} build: {actual}')

    launcher = Path('borg' + suffix).resolve() if windows else Path('launcher/borg').resolve()
    launcher.parent.mkdir(exist_ok=True)
    for source in Path('tools/desktop/launcher').glob('*.go'):
        shutil.copyfile(source, stage / source.name)
    env = dict(os.environ, CGO_ENABLED='0', GO111MODULE='off',
               GOARCH='arm64' if target.startswith('aarch64') else 'amd64')
    subprocess.run(['go', 'build', '-trimpath', '-o', launcher, '.'], cwd=stage, env=env, check=True)
    if windows and Path('assets/borg-logo.ico').is_file():
        _embed_windows_ico(launcher, Path('assets/borg-logo.ico'))
    dist = Path('packages')
    dist.mkdir(exist_ok=True)
    asset = dist / ('borg-' + target + ('.zip' if windows else '.tar.gz'))
    if windows:
        # The old updater searches recursively for a unique borg.exe.
        (stage / 'bin/borg.exe').rename(stage / 'bin/borg-cli.exe')
        with zipfile.ZipFile(asset, 'w', zipfile.ZIP_DEFLATED) as archive:
            archive.write(launcher, launcher.name)
            for directory in (stage / 'bin', stage / 'share'):
                for path in directory.rglob('*'):
                    if path.is_file():
                        archive.write(path, path.relative_to(stage))
    else:
        with tarfile.open(asset, 'w:gz') as archive:
            archive.add(launcher, 'borg')
            for directory in ('bin', 'share'):
                archive.add(stage / directory, directory)
    if asset.stat().st_size > 134217728:
        raise SystemExit('archive exceeds legacy download limit')
    digest = hashlib.sha256(asset.read_bytes()).hexdigest()
    Path(str(asset) + '.sha256').write_bytes(f'{digest}  {asset.name}\n'.encode())
    with tempfile.TemporaryDirectory(prefix='borg test ') as temp:
        prefix = Path(temp)
        shutil.unpack_archive(asset, prefix)
        if windows:
            (prefix / 'bin/borg-cli.exe').rename(prefix / 'bin/borg.exe')
        # Isolate the launcher from the extracted tree, as v0.24 does.
        standalone = prefix / 'legacy' / launcher.name
        standalone.parent.mkdir()
        (prefix / launcher.name).rename(standalone)
        verify(standalone, prefix / 'bin' / ('borgd' + suffix), version)


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--smoke-only':
        verify_tool_execution(Path(sys.argv[2]).resolve(), _cli_version())
    else:
        main(sys.argv[1])
