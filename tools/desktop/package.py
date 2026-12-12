#!/usr/bin/env python3
"""Build and exercise both the single-file Rust upgrade and Grail update payload."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import zipfile


def run(*args):
    print('+', *args, flush=True)
    return subprocess.check_output(args, text=True, timeout=45).strip()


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
            proc.terminate()


def main(target):
    windows = sys.platform == 'win32'
    suffix = '.exe' if windows else ''
    match = re.search(r'^const VERSION: string = "([\d.]+)";',
                      Path('borg/src/bin/borg_main.grl').read_text(encoding='utf-8'), re.M)
    if not match:
        raise SystemExit('missing CLI version')
    version = match[1]
    stage = Path('stage').resolve()
    workers = stage / 'share/borg/python'
    workers.mkdir(parents=True)
    for name in ('borg_worker.py', 'borg_sdk.py', 'protocol.py', 'borg_worker_bun.js'):
        shutil.copyfile(Path('python') / name, workers / name)
    for name in ('borg', 'borgd', 'borg-relay'):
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
    main(sys.argv[1])
