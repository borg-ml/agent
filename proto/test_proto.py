#!/usr/bin/env python3
"""Borg Protocol v2 verification: deterministic codegen, schema contracts, and golden-vector
compatibility between the Python reference codec, the C11 codec (ASan/UBSan) and the TypeScript
codec. Run: python3 proto/test_proto.py"""
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import unittest
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
GEN_TOOL = ROOT / "tools" / "gen_proto.py"
spec = importlib.util.spec_from_file_location("gen_proto", GEN_TOOL)
gp = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gp)

SCH = gp.load_schema()
VEC = json.loads((HERE / "gen" / "vectors.json").read_text())

COMMANDS = ["Hello", "SubscribeSession", "FocusSession", "SendPrompt", "SteerTurn", "CancelTurn", "ApproveAction",
            "AnswerQuestion", "ProvideSecret", "UndoTo", "RedoTo", "ForkSession", "SpawnSubagent", "ControlGoal",
            "UpdatePlan", "StartBlobUpload", "BlobChunk", "FinishBlobUpload", "RequestBlob", "TranscribeAudio",
            "CaptureInject", "InvokeExtension", "RegisterPushToken", "GrantCredit", "Ping"]
EVENTS = ["Welcome", "SessionSummary", "RenderBlockDelta", "RenderBlockCommit", "SnapshotBegin", "SnapshotChunk",
          "SnapshotEnd", "ResyncRequired", "ApprovalRequested", "TurnStateChanged", "SubagentTreeDelta", "BlobChunk",
          "TranscriptResult", "CommandAck", "PushWakeEvent", "Pong", "ProtocolError"]
BLOCKS = ["Markdown", "Thinking", "ToolCallCard", "DiffHunk", "ImageRef", "ApprovalCard", "SubagentTree",
          "UndoCheckpoint", "DictationStatus", "ConnectionHealth", "ExtensionWidget", "SystemNotice"]
EXPECTED_FILES = {
    "borg_proto_v2.json", "build.sh", "test_proto.py", "gen/vectors.json", "gen/c/borg_proto.h",
    "gen/c/borg_proto.c", "gen/c/test_borg_proto.c", "gen/grail/proto.grl", "gen/ts/borg_proto.ts",
    "gen/ts/test_borg_proto.ts", "gen/swift/BorgProto.swift", "gen/kotlin/BorgProto.kt",
}


def run(cmd, **kw):
    return subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, **kw)


def report(label, proc):
    out = (proc.stdout + proc.stderr).strip()
    print(f"\n[{label}] {out.splitlines()[-1] if out else '(no output)'}", file=sys.stderr)
    return out


class Codegen(unittest.TestCase):
    def test_generated_files_are_current_and_deterministic(self):
        for seed in ("1", "2"):
            proc = run([sys.executable, str(GEN_TOOL), "--check"], env={**os.environ, "PYTHONHASHSEED": seed})
            self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(gp.generate(SCH), gp.generate(gp.load_schema()))

    def test_no_stray_files(self):
        found = {p.relative_to(HERE).as_posix() for p in HERE.rglob("*") if p.is_file()}
        found = {f for f in found if "__pycache__" not in f}
        self.assertEqual(found, EXPECTED_FILES)


class Schema(unittest.TestCase):
    def test_message_catalogue(self):
        wire = lambda d: [m["wire_name"] for m in SCH.messages if m["direction"] == d]
        self.assertEqual(wire("client_to_daemon"), COMMANDS)
        self.assertEqual(wire("daemon_to_client"), EVENTS)
        self.assertEqual([v["name"] for v in SCH.unions["RenderBlock"]["variants"]], BLOCKS)

    def test_lanes_match_borg_crypto(self):
        header = (ROOT / "native" / "borg_crypto" / "borg_crypto.h")
        if header.exists():
            text = header.read_text()
            for name, val in (("CONTROL", 0), ("FOCUSED", 1), ("BG_SUMMARY", 2), ("BULK", 3)):
                self.assertRegex(text, rf"#define BORG_LANE_{name} {val}u")
            self.assertRegex(text, rf"#define BORG_FRAME_BULK_MAX_PAYLOAD {SCH.bulk_max}u")
            self.assertRegex(text, rf"#define BORG_FRAME_MAX_PAYLOAD {SCH.max_message_len}u")
        self.assertEqual(SCH.lanes, {"L0_CONTROL": 0, "L1_FOCUSED": 1, "L2_BG_SUMMARY": 2, "L3_BULK": 3})

    def test_mutating_commands_carry_client_cmd_id(self):
        for m in SCH.messages:
            first = SCH.structs[m["type"]][0]
            if m["mutating"]:
                self.assertEqual((first.id, first.name, first.type, first.required), (1, "client_cmd_id", "[16]u8", True))
        self.assertTrue(SCH.by_type["ApproveAction"]["mutating"])
        token = next(f for f in SCH.structs["ApproveAction"] if f.name == "confirmation_token")
        self.assertEqual((token.cat, token.min_len), ("bytes", 16))

    def test_invalid_schema_rejected(self):
        raw = json.loads(gp.SCHEMA_PATH.read_text())
        raw["structs"]["BlobChunkCmd"]["fields"][3]["max_len"] = 4096
        with self.assertRaisesRegex(gp.SchemaError, "exceeds lane cap 4096"):
            gp.Schema(raw)
        raw = json.loads(gp.SCHEMA_PATH.read_text())
        raw["structs"]["SendPrompt"]["fields"].pop(0)
        for i, f in enumerate(raw["structs"]["SendPrompt"]["fields"], 1):
            f["id"] = i
        with self.assertRaisesRegex(gp.SchemaError, "client_cmd_id"):
            gp.Schema(raw)


class PythonReference(unittest.TestCase):
    def test_vectors(self):
        for v in VEC["vectors"]:
            data = bytes.fromhex(v["hex"])
            t, value = gp.decode_message(SCH, data)
            self.assertEqual(t, v["type"], v["name"])
            self.assertEqual(gp.encode_message(SCH, t, value), data, v["name"])
            self.assertEqual(gp.to_json(SCH, t, value), v["json"], v["name"])
            self.assertEqual(gp.decode_message(SCH, bytes.fromhex(v["ext_hex"]))[1], value, v["name"])

    def test_negatives_and_frames(self):
        for n in VEC["negatives"]:
            with self.assertRaises(gp.ProtoError, msg=n["name"]) as cm:
                gp.decode_message(SCH, bytes.fromhex(n["hex"]))
            self.assertEqual(cm.exception.status, n["status"], n["name"])
        for f in VEC["frames"]:
            self.assertEqual(gp.check_frame(SCH, f["kind"], f["lane"], f["len"]), f["status"])
        with self.assertRaises(gp.ProtoError) as cm:
            gp.decode_message(SCH, bytes([2, 0x19]) + bytes(SCH.max_message_len))
        self.assertEqual(cm.exception.status, "ERR_LIMIT")


class C11(unittest.TestCase):
    def test_c_codec_asan_ubsan(self):
        compilers = [c for c in dict.fromkeys([os.environ.get("CC", "cc"), "clang", "gcc"]) if shutil.which(c)]
        self.assertTrue(compilers, "no C compiler")
        for cc in compilers:
            proc = run(["sh", str(HERE / "build.sh")], env={**os.environ, "CC": cc})
            out = report(f"c11 {cc}", proc)
            self.assertEqual(proc.returncode, 0, out)
            self.assertIn(" 0 failures", out)


class TypeScript(unittest.TestCase):
    def test_ts_codec(self):
        runners = [[r, "proto/gen/ts/test_borg_proto.ts"] for r in ("bun", "node") if shutil.which(r)]
        if not runners:
            self.skipTest("neither bun nor node installed")
        for cmd in runners:
            proc = run(cmd)
            out = report(f"ts {cmd[0]}", proc)
            self.assertEqual(proc.returncode, 0, out)
            self.assertIn(" 0 failures", out)

    def test_ts_strict_typecheck(self):
        tsc = os.environ.get("TSC") or shutil.which("tsc")
        local = ROOT.parent / "borg" / "node_modules" / ".bin" / "tsc"
        tsc = tsc or (str(local) if local.exists() else None)
        if not tsc:
            self.skipTest("tsc not available")
        proc = run([tsc, "--strict", "--noEmit", "--target", "es2022", "--lib", "es2022,dom",
                    "--noUncheckedIndexedAccess", "--exactOptionalPropertyTypes", "proto/gen/ts/borg_proto.ts"])
        report("tsc --strict", proc)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)


def _strip_comments_and_strings(text):
    text = re.sub(r'"(\\.|[^"\\])*"', '""', text)
    return re.sub(r"//[^\n]*", "", text)


class OtherTargets(unittest.TestCase):
    """Grail 0.4.0, Swift 6 and Kotlin are compiled when their toolchains exist; otherwise their
    structure and the locked Grail syntax rules are checked statically."""

    def test_grail_locked_syntax(self):
        src = _strip_comments_and_strings((HERE / "gen" / "grail" / "proto.grl").read_text())
        banned = {
            "Box<T>": r"\bBox\s*<|Box::new", "record": r"\brecord\b", "unit": r"\bunit\b",
            "prefix cast": r"(?<![\w.:])(u8|u16|u32|u64|usize|i8|i16|i32|i64|isize|f32|f64|char)\(",
            "[T; N] type": r":\s*\[[^\]]*;\s*\d+\]\s*[,;=)]", "mut x = e": r"\bmut\s+\w+\s*=",
            "x: T := e": r"\w+\s*:\s*[\w\[\]?<>]+\s*:=", "prefix deref": r"(?<![\w)\].*])\*[a-z_]\w*\s*[.=;)]",
            "load()": r"\bload\(", "wrapping_*": r"\bwrapping_\w+\(", "Vec<>/Map<>": r"\b(Vec|Map|Option)<",
            "anonymous fn": r"\bfn\s*\(", "@derive": r"@derive", "T | Error": r"->\s*[\w\[\]]+\s*\|\s*\w+",
            "-> ()": r"->\s*\(\)", "size_of(T)": r"\b(size_of|offset_of)\(",
        }
        for name, pat in banned.items():
            self.assertIsNone(re.search(pat, src), f"Grail 0.4.0 forbids {name}")
        for required in (r"@c struct FrameHeader", r"pub enum Lane: u8", r"pub enum MsgKind: u8", r"pub distinct \w+ = u64;",
                         r"\?\? return", r"mut \w+ := ", r"\.wrap_u8\(\)", r"\bu8\[\]", r"\[16\]u8", r"\(\[16\]u8\)\[\]"):
            self.assertRegex(src, required)
        self.assertNotRegex(src, r"\bpub struct \w+ \{\n    (?!pub )\w+:", "struct fields must be explicitly pub")

    def test_balanced_sources(self):
        for rel in ("gen/grail/proto.grl", "gen/swift/BorgProto.swift", "gen/kotlin/BorgProto.kt"):
            src = _strip_comments_and_strings((HERE / rel).read_text())
            for a, b in ("{}", "()", "[]"):
                self.assertEqual(src.count(a), src.count(b), f"{rel}: unbalanced {a}{b}")

    def test_swift_kotlin_cover_schema(self):
        swift = (HERE / "gen" / "swift" / "BorgProto.swift").read_text()
        kotlin = (HERE / "gen" / "kotlin" / "BorgProto.kt").read_text()
        for t in list(SCH.structs) + list(SCH.unions):
            self.assertRegex(swift, rf"public (struct|enum) {t}: Sendable, Hashable")
            self.assertRegex(kotlin, rf"(data class|sealed interface) {t}\b")
        self.assertIn("sealed interface Message", kotlin)

    def test_swift_compiles(self):
        if not shutil.which("swiftc"):
            self.skipTest("swiftc not installed")
        proc = run(["swiftc", "-swift-version", "6", "-typecheck", "proto/gen/swift/BorgProto.swift"])
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_kotlin_compiles(self):
        if not shutil.which("kotlinc"):
            self.skipTest("kotlinc not installed")
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            proc = run(["kotlinc", "proto/gen/kotlin/BorgProto.kt", "-d", d])
        self.assertEqual(proc.returncode, 0, proc.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
