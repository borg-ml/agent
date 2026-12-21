#!/usr/bin/env python3
"""Managed dictation installer for Borg (parakeet.cpp runtime + GGUF models).

Installs into <XDG_DATA_HOME>/borg/dictation/<model-id>/ :
  <model-file>.gguf            the model weights
  <model-file>.gguf.sha256     verification marker(text = sha256)
  runtime/            parakeet-server (+ parakeet-cli) for the CPU (auto) build
  runtime-nvidia/     CUDA 12 build
  runtime-vulkan/     Vulkan build

Usage:
  dictation-install.py [--model parakeet-v2|parakeet-v3|lightweight]
                       [--accel auto|nvidia|vulkan|all]   (default: all)
                       [--json]

Pinned to parakeet.cpp v0.5.0 and a fixed Hugging Face commit.
"""
import argparse, hashlib, json, os, platform, re, shutil, sys, tarfile, tempfile, urllib.request, zipfile

HF_COMMIT = "bf0af9f425fa01809cadec671b3cb672709d13e9"
HF_BASE = "https://huggingface.co/mudler/parakeet-cpp-gguf/resolve/" + HF_COMMIT + "/"
RT_BASE = "https://github.com/mudler/parakeet.cpp/releases/download/v0.5.0/"

MODELS = {
    "parakeet-v2": dict(name="parakeet-tdt-0.6b-v2", file="tdt-0.6b-v2-q4_k.gguf", size=638373152,
                        sha256="417e8a8e994ec4bcce7010ab1e205f8b88291a4535ddd3152d24d0e19517bfc8"),
    "parakeet-v3": dict(name="parakeet-tdt-0.6b-v3", file="tdt-0.6b-v3-q4_k.gguf", size=675200864,
                        sha256="993d73feb4206dadda865ab25bd64b50c48dc4d013c3bf6126a721f28b1d5ee8"),
    "lightweight": dict(name="parakeet-ctc-0.6b", file="ctc-0.6b-q4_k.gguf", size=609898048,
                        sha256="439499ecceacae8309f6581f45dc2decb17e3d61e5112de4b4e4fece7483fc0e"),
}

# accelerator id -> (runtime subdir, {platform-key: (archive, sha256, size)})
def _assets():
    return {
        "auto": ("runtime", {
            "linux-x64": ("parakeet-v0.5.0-bin-linux-cpu-x64.tar.gz", "636a9fc48ac023096037790f9b77d7e5043b200dd6399ec0438bd648c35d79b9", 2103219),
            "linux-arm64": ("parakeet-v0.5.0-bin-linux-cpu-arm64.tar.gz", "a7c9064c64b84f6b041252d5d2334d4a47693636e9c7c6ab2c535fcef11cf88b", 1931531),
            "darwin-x64": ("parakeet-v0.5.0-bin-macos-cpu-x64.tar.gz", "7acddf9cc47684f6e3fba54d50768f8b301947fcb6a9ec65c64443704cc4896f", 2159847),
            "darwin-arm64": ("parakeet-v0.5.0-bin-macos-metal-arm64.tar.gz", "819999afb74cfcbb2c8bf4cfff398ef35616c016bca1a311e0ef9660bb4708ee", 2128797),
            "win32-x64": ("parakeet-v0.5.0-bin-win-cpu-x64.zip", "df25af4095807d83957f6e135950120e7954fd2d4aca8ad0a5de248ada6287e0", 1421017),
        }),
        "nvidia": ("runtime-nvidia", {
            "linux-x64": ("parakeet-v0.5.0-bin-linux-cuda12-x64.tar.gz", "098abf4f2f065523749efdbc5abef2c8f2d14dc10bc3db1cd5aa603b0b98b684", 934327741),
            "win32-x64": ("parakeet-v0.5.0-bin-win-cuda-x64.zip", "0c90f619a368e67418596231470e916fda60118180879e4334d29d9b0df93b21", 312914549),
        }),
        "vulkan": ("runtime-vulkan", {
            "linux-x64": ("parakeet-v0.5.0-bin-linux-vulkan-x64.tar.gz", "36c8d4b93594ec18928c9c76b02e04b2d738e859deda8b5e3944bb34fc0646eb", 36864577),
            "win32-x64": ("parakeet-v0.5.0-bin-win-vulkan-x64.zip", "717c416fab299755e8140137e3a0115121ce1acb6379d13c60f2f0613f6c13a3", 35828324),
        }),
    }

def platform_key():
    sysname = sys.platform
    mach = platform.machine().lower()
    if mach in ("x86_64", "amd64"): arch = "x64"
    elif mach in ("aarch64", "arm64"): arch = "arm64"
    else: arch = mach
    return f"{sysname}-{arch}"

def server_name():
    return "parakeet-server.exe" if os.name == "nt" else "parakeet-server"

def data_dir(model_id):
    base = os.environ.get("XDG_DATA_HOME") or os.path.join(os.path.expanduser("~"), ".local", "share")
    return os.path.join(base, "borg", "dictation", model_id)

def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()

def download(url, dest, size, sha, label):
    os.makedirs(os.path.dirname(dest), exist_ok=True)
    part = dest + ".part"
    req = urllib.request.Request(url, headers={"User-Agent": "borg-dictation-installer/1.0"})
    print(f"downloading {label} ({size // (1024*1024)} MiB)...", file=sys.stderr, flush=True)
    with urllib.request.urlopen(req, timeout=120) as r, open(part, "wb") as f:
        shutil.copyfileobj(r, f, 1 << 20)
    got = os.path.getsize(part)
    digest = sha256_file(part)
    if got != size or digest != sha:
        os.remove(part)
        raise SystemExit(f"checksum/size mismatch for {label}: got {got} bytes {digest}")
    os.replace(part, dest)
    print(f"verified {label}", file=sys.stderr, flush=True)

def find_file(root, name, depth=0):
    if depth > 6 or not os.path.isdir(root):
        return None
    for entry in sorted(os.listdir(root)):
        p = os.path.join(root, entry)
        if os.path.isdir(p):
            got = find_file(p, name, depth + 1)
            if got: return got
        elif entry == name:
            return p
    return None

def extract(archive, dest):
    os.makedirs(dest, exist_ok=True)
    if archive.endswith(".zip"):
        with zipfile.ZipFile(archive) as z:
            for info in z.infolist():
                if info.is_dir(): continue
                target = os.path.realpath(os.path.join(dest, info.filename))
                if not target.startswith(os.path.realpath(dest) + os.sep): continue
                os.makedirs(os.path.dirname(target), exist_ok=True)
                with z.open(info) as src, open(target, "wb") as out:
                    shutil.copyfileobj(src, out)
                mode = info.external_attr >> 16
                if mode & 0o111: os.chmod(target, 0o755)
    else:
        with tarfile.open(archive, "r:*") as t:
            root = os.path.realpath(dest)
            symlinks = []
            for m in t.getmembers():
                if not (m.isfile() or m.isdir() or m.issym()): continue
                if m.issym():
                    symlinks.append(m)
                    continue
                target = os.path.realpath(os.path.join(dest, m.name))
                if not (target == root or target.startswith(root + os.sep)): continue
                if m.isdir():
                    os.makedirs(target, exist_ok=True); continue
                os.makedirs(os.path.dirname(target), exist_ok=True)
                with t.extractfile(m) as src, open(target, "wb") as out:
                    shutil.copyfileobj(src, out)
                os.chmod(target, (m.mode | 0o600) & 0o777)
            for m in symlinks:
                if not m.linkname or os.path.isabs(m.linkname): continue
                target = os.path.normpath(os.path.join(root, m.name))
                parent = os.path.realpath(os.path.dirname(target))
                if not (parent == root or parent.startswith(root + os.sep)): continue
                if not target.startswith(root + os.sep): continue
                resolved = os.path.realpath(os.path.join(parent, m.linkname))
                if not (resolved == root or resolved.startswith(root + os.sep)): continue
                os.makedirs(os.path.dirname(target), exist_ok=True)
                if os.path.lexists(target):
                    os.unlink(target)
                os.symlink(m.linkname, target)

def install_model(install_dir, model_id):
    m = MODELS[model_id]
    path = os.path.join(install_dir, m["file"])
    marker = path + ".sha256"
    if os.path.isfile(path) and os.path.getsize(path) == m["size"] and os.path.isfile(marker) \
            and open(marker).read().strip() == m["sha256"]:
        return path, False
    download(HF_BASE + m["file"], path, m["size"], m["sha256"], m["name"])
    with open(marker + ".tmp", "w") as f: f.write(m["sha256"] + "\n")
    os.replace(marker + ".tmp", marker)
    return path, True

_SO_VERSIONED_RE = re.compile(r"^(lib.+\.so\.\d+)\..+$")

def ensure_soname_symlinks(rt_dir):
    if os.name == "nt" or not os.path.isdir(rt_dir):
        return 0
    created = 0
    for root, dirs, files in os.walk(rt_dir):
        for name in sorted(files):
            m = _SO_VERSIONED_RE.match(name)
            if not m:
                continue
            link_path = os.path.join(root, m.group(1))
            if not os.path.lexists(link_path):
                os.symlink(name, link_path)
                created += 1
    return created

def install_runtime(install_dir, accel, pk):
    subdir, table = _assets()[accel]
    if pk not in table:
        return None, f"no {accel} dictation runtime is published for {pk}"
    archive_name, sha, size = table[pk]
    rt_dir = os.path.join(install_dir, subdir)
    if find_file(rt_dir, server_name()) is not None:
        repaired = ensure_soname_symlinks(rt_dir)
        return rt_dir, ("repaired" if repaired else "already installed")
    with tempfile.TemporaryDirectory(dir=install_dir) as tmp:
        archive = os.path.join(tmp, archive_name)
        download(RT_BASE + archive_name, archive, size, sha, f"parakeet {accel} runtime")
        stage = rt_dir + ".partial"
        shutil.rmtree(stage, ignore_errors=True)
        extract(archive, stage)
        if find_file(stage, server_name()) is None:
            shutil.rmtree(stage, ignore_errors=True)
            raise SystemExit(f"the downloaded {accel} runtime did not contain {server_name()}")
        ensure_soname_symlinks(stage)
        for root, dirs, files in os.walk(stage):
            for name in files:
                p = os.path.join(root, name)
                if os.path.islink(p):
                    continue
                if name in (server_name(), "parakeet-cli", "parakeet-cli.exe") or name.endswith(".so") or ".so." in name:
                    os.chmod(p, 0o755)
        shutil.rmtree(rt_dir, ignore_errors=True)
        os.replace(stage, rt_dir)
    return rt_dir, "installed"

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", default="parakeet-v2")
    ap.add_argument("--accel", default="all")
    ap.add_argument("--json", action="store_true")
    a = ap.parse_args()
    if a.model not in MODELS:
        raise SystemExit(f"unknown model {a.model}; choose from {', '.join(MODELS)}")
    pk = platform_key()
    assets = _assets()
    if a.accel == "all":
        accels = [x for x in ("auto", "nvidia", "vulkan") if pk in assets[x][1]] or ["auto"]
    else:
        accels = [a.accel]
    for x in accels:
        if x not in ("auto", "nvidia", "vulkan"):
            raise SystemExit("accel must be auto|nvidia|vulkan|all")
    d = data_dir(a.model)
    os.makedirs(d, exist_ok=True)
    model_path, model_new = install_model(d, a.model)
    runtimes = {}
    errors = {}
    for accel in accels:
        try:
            rt_dir, state = install_runtime(d, accel, pk)
            if rt_dir: runtimes[accel] = {"dir": rt_dir, "state": state}
            else: errors[accel] = state
        except SystemExit as e:
            errors[accel] = str(e)
    out = {"ok": len(errors) == 0, "model": a.model, "model_path": model_path,
           "model_downloaded": model_new, "install_dir": d, "platform": pk,
           "runtimes": runtimes, "errors": errors}
    print(json.dumps(out, indent=2) if not a.json else json.dumps(out))
    return 0 if not errors else 1

if __name__ == "__main__":
    sys.exit(main())
