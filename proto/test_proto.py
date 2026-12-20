#!/usr/bin/env python3
"""Borg Protocol v2 verification against the official C++ libcapnp (via pycapnp).

  uv run --with pycapnp python3 proto/test_proto.py

The C11 (ASan+UBSan) and TypeScript (bun, node) harnesses always run. The Kotlin and Swift 6
harnesses join every interop/adversarial check when kotlinc+java (or $KOTLINC) and swiftc (or
$SWIFTC, or $SWIFT_DOCKER_IMAGE=swift:6.0 with docker) are available.

Covers: schema/kind catalogue, deterministic codegen, byte-for-byte bidirectional interop of the C11
and TypeScript codecs with libcapnp for every message and RenderBlock variant (unpacked and
packed), forward compatibility, adversarial inputs, and static checks of the Swift, Kotlin and
Grail 0.4.0 targets (no toolchains for those on the reference host)."""
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import capnp

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
sys.path.insert(0, str(ROOT / "tools"))
import gen_capnp as g  # noqa: E402

capnp.remove_import_hook()
SCHEMA = capnp.load(str(g.SCHEMA))
MODEL = g.Model(g.extract_layout())
VECS = g.samples(MODEL)

# The Borg Protocol v2 frame kind catalogue: kind -> (root struct, lane, mutating).
C, F, S, B = "l0Control", "l1Focused", "l2BgSummary", "l3Bulk"
CATALOGUE = {
    1: ("Hello", C, False), 2: ("SubscribeSession", C, False), 3: ("FocusSession", C, False),
    4: ("SendPrompt", F, True), 5: ("SteerTurn", C, True), 6: ("CancelTurn", C, True),
    7: ("ApproveAction", C, True), 8: ("AnswerQuestion", F, True), 9: ("ProvideSecret", C, True),
    10: ("UndoTo", F, True), 11: ("RedoTo", F, True), 12: ("ForkSession", F, True),
    13: ("SpawnSubagent", F, True), 14: ("ControlGoal", F, True), 15: ("UpdatePlan", F, True),
    16: ("StartBlobUpload", B, True), 17: ("BlobChunkCmd", B, True), 18: ("FinishBlobUpload", B, True),
    19: ("RequestBlob", B, False), 20: ("TranscribeAudio", F, True), 21: ("CaptureInject", F, True),
    22: ("InvokeExtension", F, True), 23: ("RegisterPushToken", C, True), 24: ("GrantCredit", C, False),
    25: ("Ping", C, False), 26: ("CreateSession", F, True), 27: ("ListSessions", C, False),
    28: ("ConfigureSession", C, True), 29: ("UnsubscribeSession", C, False), 30: ("SearchSessions", F, False),
    31: ("TokenRefresh", C, False),
    64: ("Welcome", C, False), 65: ("SessionSummary", S, False), 66: ("RenderBlockDelta", F, False),
    67: ("RenderBlockCommit", F, False), 68: ("SnapshotBegin", F, False), 69: ("SnapshotChunk", F, False),
    70: ("SnapshotEnd", F, False), 71: ("ResyncRequired", C, False), 72: ("ApprovalRequested", C, False),
    73: ("TurnStateChanged", C, False), 74: ("SubagentTreeDelta", S, False), 75: ("BlobChunkEvt", B, False),
    76: ("TranscriptResult", F, False), 77: ("CommandAck", C, False), 78: ("PushWakeEvent", C, False),
    79: ("Pong", C, False), 80: ("ProtocolError", C, False), 81: ("SearchResults", F, False),
}
BLOCKS = ["markdown", "thinking", "toolCallCard", "diffHunk", "imageRef", "approvalCard", "subagentTree",
          "undoCheckpoint", "dictationStatus", "connectionHealth", "extensionWidget", "systemNotice"]
EXPECTED_FILES = {
    "borg_proto_v2.capnp", "schema_layout.json", "build.sh", "test_proto.py", "gen/c/borg_proto.h",
    "gen/c/borg_proto.c", "gen/c/test_borg_proto.c", "gen/ts/borg_proto.ts", "gen/ts/test_borg_proto.ts",
    "gen/swift/BorgProto.swift", "gen/swift/TestBorgProto.swift", "gen/kotlin/BorgProto.kt", "gen/kotlin/TestBorgProto.kt", "gen/grail/proto.grl",
}


def run(cmd, **kw):
    return subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, **kw)


def lane_of(kind):
    return MODEL.lanes.index(CATALOGUE[kind][1])


def encode(name, value):
    cls = getattr(SCHEMA, name)
    return cls.new_message(**value).to_bytes(), cls.new_message(**value).to_bytes_packed()


def capnp_json(st, r):
    """Canonical JSON (see gen_capnp.expected_json) of a message as decoded by libcapnp."""
    out = {}
    if st.union_fields:
        out["which"] = r.which.raw
        active = [f for f in st.union_fields if f.disc == out["which"]]
    else:
        active = []
    for f in active + [f for f in st.fields if f.disc is None]:
        out[f.name] = _capnp_value(f, f.type, getattr(r, f.name), r._has(f.name) if f.is_ptr else True)
    return out


def _capnp_value(f, ty, v, present=True):
    k = ty["kind"]
    if not present:
        return None
    if k == "enum":
        return getattr(v, "raw", v)
    if k == "data":
        return bytes(v).hex()
    if k == "struct":
        return capnp_json(MODEL.structs[ty["name"]], v)
    if k == "list":
        return [_capnp_value(f, ty["elem"], x) for x in v]
    return v


class Runners:
    """C11 (ASan/UBSan) and TypeScript (bun, node) interop harnesses."""
    tmp = None
    cmds = {}

    @classmethod
    def setup(cls):
        if cls.tmp:
            return
        cls.tmp = tempfile.mkdtemp(prefix="borg_proto_")
        cc = os.environ.get("CC", "cc")
        proc = run(["sh", str(HERE / "build.sh"), cls.tmp], env={**os.environ, "CC": cc})
        if proc.returncode:
            raise AssertionError(proc.stdout + proc.stderr)
        cls.cmds = {"c11": [os.path.join(cls.tmp, "test_borg_proto_asan")]}
        for rt in ("bun", "node"):
            if shutil.which(rt):
                cls.cmds[f"ts-{rt}"] = [rt, str(HERE / "gen" / "ts" / "test_borg_proto.ts")]
        kotlinc = os.environ.get("KOTLINC") or shutil.which("kotlinc")
        if kotlinc and shutil.which("java"):
            jar = os.path.join(cls.tmp, "borg_proto.jar")
            proc = run([kotlinc, "-Werror", "-include-runtime", "-d", jar, "proto/gen/kotlin/BorgProto.kt",
                        "proto/gen/kotlin/TestBorgProto.kt"])
            if proc.returncode:
                raise AssertionError("kotlinc: " + proc.stdout + proc.stderr)
            cls.cmds["kotlin"] = ["java", "-cp", jar, "borg.proto.TestBorgProtoKt"]
        swift_src = ["BorgProto.swift", "TestBorgProto.swift"]
        swift_flags = ["-swift-version", "6", "-O", "-warnings-as-errors"]
        swiftc = os.environ.get("SWIFTC") or shutil.which("swiftc")
        image = os.environ.get("SWIFT_DOCKER_IMAGE")  # e.g. swift:6.0 on hosts without a toolchain
        exe = os.path.join(cls.tmp, "test_borg_proto_swift")
        if swiftc:
            proc = run([swiftc, *swift_flags, *(f"proto/gen/swift/{s}" for s in swift_src), "-o", exe])
        elif image and shutil.which("docker"):
            for s in swift_src:
                shutil.copy(HERE / "gen" / "swift" / s, cls.tmp)
            proc = run(["docker", "run", "--rm", "-u", f"{os.getuid()}:{os.getgid()}", "-v", f"{cls.tmp}:/w", "-w", "/w",
                        image, "swiftc", *swift_flags, "-static-stdlib", *swift_src, "-o", os.path.basename(exe)])
        else:
            proc = None
        if proc is not None:
            if proc.returncode:
                raise AssertionError("swiftc: " + proc.stdout + proc.stderr)
            cls.cmds["swift"] = [exe]

    @classmethod
    def decode(cls, name, lines):
        proc = subprocess.run(cls.cmds[name] + ["decode"], input="\n".join(lines) + "\n", capture_output=True,
                              text=True, cwd=ROOT)
        assert proc.returncode == 0, proc.stderr
        out = proc.stdout.splitlines()
        assert len(out) == len(lines), (name, proc.stdout[-2000:], proc.stderr[-2000:])
        return out

    @classmethod
    def encode(cls, name):
        proc = subprocess.run(cls.cmds[name] + ["encode"], capture_output=True, text=True, cwd=ROOT)
        assert proc.returncode == 0, proc.stderr
        return [ln.split() for ln in proc.stdout.splitlines()]


def tearDownModule():
    if Runners.tmp:
        shutil.rmtree(Runners.tmp, ignore_errors=True)


class Schema(unittest.TestCase):
    def test_libcapnp_loads_schema(self):
        self.assertEqual(MODEL.file_id, f"0x{SCHEMA.schema.node.id:016x}")
        self.assertEqual(json.loads((HERE / "schema_layout.json").read_text()), MODEL.layout)

    def test_kind_catalogue(self):
        got = {m.kind: (m.name, MODEL.lane_name(m), m.mutating) for m in MODEL.messages}
        self.assertEqual(got, CATALOGUE)
        for m in MODEL.messages:
            self.assertEqual(MODEL.direction_values[m.direction], "clientToDaemon" if m.kind < 64 else "daemonToClient")
            if m.mutating:
                f = m.fields[0]
                self.assertEqual((f.name, f.ordinal, f.kind, f.fixed_len, f.uuid_v7), ("clientCmdId", 0, "data", 16, True))
        self.assertEqual([f.name for f in MODEL.structs["RenderBlock"].union_fields], BLOCKS)

    def test_lanes_and_limits_match_borg_crypto(self):
        text = (ROOT / "native" / "borg_crypto" / "borg_crypto.h").read_text()
        for name, val in (("CONTROL", 0), ("FOCUSED", 1), ("BG_SUMMARY", 2), ("BULK", 3)):
            self.assertRegex(text, rf"#define BORG_LANE_{name} {val}u")
        self.assertRegex(text, rf"#define BORG_FRAME_BULK_MAX_PAYLOAD {MODEL.bulk_max}u")
        self.assertRegex(text, rf"#define BORG_FRAME_MAX_PAYLOAD {MODEL.max_payload}u")

    def test_invalid_schema_rejected(self):
        layout = json.loads(json.dumps(MODEL.layout))
        send = next(s for s in layout["structs"] if s["name"] == "SendPrompt")
        send["fields"][0]["annotations"].pop("uuidV7")
        with self.assertRaisesRegex(g.SchemaError, "clientCmdId"):
            g.Model(layout)
        layout = json.loads(json.dumps(MODEL.layout))
        chunk = next(s for s in layout["structs"] if s["name"] == "BlobChunkCmd")
        next(f for f in chunk["fields"] if f["name"] == "data")["annotations"]["maxLen"] = 4096
        with self.assertRaisesRegex(g.SchemaError, "lane cap 4096"):
            g.Model(layout)


class Codegen(unittest.TestCase):
    def test_check_with_libcapnp_and_from_snapshot(self):
        for seed in ("1", "2"):
            proc = run([sys.executable, "tools/gen_capnp.py", "--check"], env={**os.environ, "PYTHONHASHSEED": seed})
            self.assertEqual(proc.returncode, 0, proc.stderr)
        snap = ("import sys; sys.modules['capnp'] = None; sys.argv = ['gen_capnp.py', '--check']; "
                "exec(compile(open('tools/gen_capnp.py').read(), 'gen_capnp.py', 'exec'), "
                "{'__file__': 'tools/gen_capnp.py', '__name__': '__main__'})")
        proc = run([sys.executable, "-c", snap])
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertEqual(g.generate(MODEL), g.generate(g.Model(g.extract_layout())))

    def test_no_stray_files(self):
        found = {p.relative_to(HERE).as_posix() for p in HERE.rglob("*") if p.is_file() and "__pycache__" not in p.parts}
        self.assertEqual(found, EXPECTED_FILES)
        self.assertFalse((ROOT / "proto" / "borg_proto_v2.json").exists())
        self.assertFalse((ROOT / "tools" / "gen_proto.py").exists())


class Interop(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        Runners.setup()
        cls.wire = [encode(v["struct"], v["value"]) for v in VECS]
        cls.expected = [g.expected_json(MODEL, MODEL.structs[v["struct"]], v["value"]) for v in VECS]

    def test_libcapnp_encodes_targets_decode(self):
        lines = []
        for v, (raw, packed) in zip(VECS, self.wire):
            lines.append(f"{v['kind']} {lane_of(v['kind'])} 0 {raw.hex()}")
            lines.append(f"{v['kind']} {lane_of(v['kind'])} 1 {packed.hex()}")
        for name in Runners.cmds:
            out = Runners.decode(name, lines)
            for i, v in enumerate(VECS):
                for got in out[2 * i:2 * i + 2]:
                    status, _, js = got.partition(" ")
                    self.assertEqual(status, "OK", f"{name} {v['name']}")
                    self.assertEqual(json.loads(js), self.expected[i], f"{name} {v['name']}")

    def test_targets_encode_libcapnp_decodes(self):
        for name in Runners.cmds:
            rows = Runners.encode(name)
            self.assertEqual([r[0] for r in rows], [v["name"] for v in VECS])
            for v, (raw, packed), exp, row in zip(VECS, self.wire, self.expected, rows):
                mine, mine_packed = bytes.fromhex(row[2]), bytes.fromhex(row[3])
                self.assertEqual(mine, raw, f"{name} {v['name']}: bytes differ from libcapnp")
                self.assertEqual(mine_packed, packed, f"{name} {v['name']}: packed bytes differ from libcapnp")
                cls = getattr(SCHEMA, v["struct"])
                with cls.from_bytes(mine) as r:
                    self.assertEqual(capnp_json(MODEL.structs[v["struct"]], r), exp, f"{name} {v['name']}")
                r = cls.from_bytes_packed(mine_packed)
                self.assertEqual(capnp_json(MODEL.structs[v["struct"]], r), exp, f"{name} {v['name']} packed")

    def test_self_tests(self):
        for name, cmd in Runners.cmds.items():
            proc = subprocess.run(cmd, capture_output=True, text=True, cwd=ROOT)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn(" 0 failures", proc.stdout)
            print(f"\n[{name}] {proc.stdout.strip()}", file=sys.stderr)


# ---- crafted messages --------------------------------------------------------------------------

def frame(*segments):
    hdr = struct.pack("<I", len(segments) - 1) + b"".join(struct.pack("<I", len(s) // 8) for s in segments)
    hdr += b"\0" * (-len(hdr) % 8)
    return hdr + b"".join(segments)


def sptr(off, dw, pc):
    return struct.pack("<iHH", off << 2, dw, pc)


def lptr(off, es, n):
    return struct.pack("<iI", (off << 2) | 1, (n << 3) | es)


def fptr(pad, seg, double=False):
    return struct.pack("<II", (pad << 3) | (4 if double else 0) | 2, seg)


def segment(msg):
    """The single segment of a libcapnp-encoded message."""
    assert struct.unpack_from("<I", msg)[0] == 0
    return bytearray(msg[8:])


def target(seg, at):
    lo, = struct.unpack_from("<i", seg, at * 8)
    return at + 1 + (lo >> 2)


def ptr_slot(name, field):
    st = MODEL.structs[name]
    return 1 + st.data_words + next(f.offset for f in st.fields if f.name == field)


def value_of(name):
    return dict(next(v["value"] for v in VECS if v["name"] == name))


def ping_with_extra(extra_words, ptr=None):
    """Ping (kind 25) whose root carries one pointer unknown to this schema version."""
    seg = sptr(0, 2, 1) + struct.pack("<QQ", 7, 9) + (ptr if ptr is not None else lptr(0, 6, 0)) + extra_words
    return frame(seg)


class Adversarial(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        Runners.setup()

    def expect(self, cases):
        """cases: (label, kind, lane, packed, bytes, expected status or expected json)."""
        lines = [f"{k} {lane} {int(p)} {b.hex()}" for _, k, lane, p, b, _ in cases]
        for name in Runners.cmds:
            out = Runners.decode(name, lines)
            for (label, *_, want), got in zip(cases, out):
                if isinstance(want, str):
                    self.assertEqual(got, want, f"{name}: {label}")
                else:
                    status, _, js = got.partition(" ")
                    self.assertEqual(status, "OK", f"{name}: {label}")
                    self.assertEqual(json.loads(js), want, f"{name}: {label}")

    def test_security(self):
        n = 3000
        blob_at = 4 + n
        bomb = b"".join(lptr(blob_at - (4 + i + 1), 2, 4096) for i in range(n)) + bytes(4096)
        chain = sptr(-1, 0, 1)
        hello_raw, _ = encode("Hello", value_of("Hello"))
        seg = segment(hello_raw)
        text_at = target(seg, ptr_slot("Hello", "clientVersion"))
        bad_utf8 = bytearray(seg)
        bad_utf8[text_at * 8 + 1] = 0xFF
        no_nul = bytearray(seg)
        tlen = struct.unpack_from("<I", seg, ptr_slot("Hello", "clientVersion") * 8 + 4)[0] >> 3
        no_nul[text_at * 8 + tlen - 1] = 0x41
        long_text = dict(value_of("Hello"), clientVersion="v" * 65)

        send = value_of("SendPrompt")
        send_seg = segment(encode("SendPrompt", send)[0])
        overflow = bytearray(send_seg)
        at = ptr_slot("SendPrompt", "attachments") * 8
        overflow[at:at + 8] = lptr(0, 6, (1 << 29) - 1)
        too_many = dict(send, attachments=[bytes(32)] * 17)
        bad_cmd = dict(send, clientCmdId=bytes(16))
        short_cmd = dict(send, clientCmdId=send["clientCmdId"][:15])

        plan = value_of("UpdatePlan")
        plan_seg = segment(encode("UpdatePlan", plan)[0])
        tag_at = target(plan_seg, ptr_slot("UpdatePlan", "items"))
        composite = bytearray(plan_seg)
        composite[tag_at * 8:tag_at * 8 + 4] = struct.pack("<I", 1000 << 2)

        grant = segment(encode("GrantCredit", value_of("GrantCredit"))[0])
        lane_field = next(f for f in MODEL.structs["GrantCredit"].fields if f.name == "lane")
        grant[8 + lane_field.byte_offset:8 + lane_field.byte_offset + 2] = struct.pack("<H", 7)

        bulk = dict(value_of("BlobChunkCmd"), data=bytes(4500))
        ping = ping_with_extra(b"")
        cases = [
            ("DAG amplification bomb", 25, 0, 0, ping_with_extra(bomb, lptr(0, 6, n)), "ERR_TRAVERSAL"),
            ("recursive pointer chain", 25, 0, 0, ping_with_extra(chain, sptr(0, 0, 1)), "ERR_NESTING"),
            ("truncated segment table", 25, 0, 0, struct.pack("<II", 1, 1), "ERR_TRUNCATED"),
            ("short message", 25, 0, 0, b"\0\0\0", "ERR_TRUNCATED"),
            ("segment past end", 25, 0, 0, struct.pack("<II", 0, 4) + bytes(16), "ERR_TRUNCATED"),
            ("trailing bytes", 25, 0, 0, ping + bytes(8), "ERR_FORMAT"),
            ("too many segments", 25, 0, 0, struct.pack("<I", 64) + bytes(4 * 65 + 4), "ERR_LIMIT"),
            ("out-of-bounds root offset", 25, 0, 0, frame(sptr(100, 2, 0) + bytes(16)), "ERR_BOUNDS"),
            ("negative root offset", 25, 0, 0, frame(sptr(-5, 2, 0) + bytes(16)), "ERR_BOUNDS"),
            ("list size integer overflow", 4, 1, 0, frame(overflow), "ERR_BOUNDS"),
            ("composite count overflow", 15, 1, 0, frame(composite), "ERR_BOUNDS"),
            ("far pointer to missing segment", 25, 0, 0, frame(fptr(0, 5)), "ERR_BOUNDS"),
            ("far landing pad out of bounds", 25, 0, 0, frame(fptr(3, 1), bytes(8)), "ERR_BOUNDS"),
            ("far landing pad is far", 25, 0, 0, frame(fptr(0, 1), fptr(0, 0)), "ERR_FORMAT"),
            ("double-far pad not far", 25, 0, 0, frame(fptr(0, 1, True), sptr(0, 2, 0) * 2), "ERR_FORMAT"),
            ("capability pointer", 25, 0, 0, ping_with_extra(b"", b"\x03" + bytes(7)), "ERR_FORMAT"),
            ("struct where list expected", 4, 1, 0, frame(bytes(send_seg[:ptr_slot("SendPrompt", "text") * 8])
                                                          + sptr(0, 1, 0) + bytes(send_seg[ptr_slot("SendPrompt", "text") * 8 + 8:])), "ERR_FORMAT"),
            ("malformed packed: truncated literal", 25, 0, 1, bytes([0xFF, 1, 2, 3]), "ERR_PACKED"),
            ("malformed packed: missing run count", 25, 0, 1, bytes([0x00]), "ERR_PACKED"),
            ("malformed packed: short raw run", 25, 0, 1, bytes([0xFF]) + bytes(range(1, 9)) + bytes([2, 1]), "ERR_PACKED"),
            ("packed zero-run decompression bomb", 25, 0, 1, bytes([0, 255]) * 200, "ERR_LIMIT"),
            ("invalid UTF-8 in Text", 1, 0, 0, frame(bad_utf8), "ERR_UTF8"),
            ("Text without NUL", 1, 0, 0, frame(no_nul), "ERR_FORMAT"),
            ("Text over maxLen", 1, 0, 0, encode("Hello", long_text)[0], "ERR_LIMIT"),
            ("list over maxCount", 4, 1, 0, encode("SendPrompt", too_many)[0], "ERR_LIMIT"),
            ("clientCmdId not UUIDv7", 4, 1, 0, encode("SendPrompt", bad_cmd)[0], "ERR_VALUE"),
            ("clientCmdId wrong length", 4, 1, 0, encode("SendPrompt", short_cmd)[0], "ERR_VALUE"),
            ("missing clientCmdId", 4, 1, 0, encode("SendPrompt", {k: v for k, v in send.items() if k != "clientCmdId"})[0], "ERR_VALUE"),
            ("closed enum out of range", 24, 0, 0, frame(grant), "ERR_VALUE"),
            ("L3_BULK payload over 4096 B", 17, 3, 0, encode("BlobChunkCmd", bulk)[0], "ERR_LIMIT"),
            ("frame over 65535 B", 1, 0, 0, bytes(65536), "ERR_LIMIT"),
            ("wrong lane", 1, 1, 0, hello_raw, "ERR_LANE"),
            ("bulk kind on control lane", 17, 0, 0, encode("BlobChunkCmd", value_of("BlobChunkCmd"))[0], "ERR_LANE"),
            ("unknown kind", 200, 0, 0, hello_raw, "ERR_KIND"),
        ]
        self.expect(cases)

    def test_far_pointers(self):
        cases = []
        for name in ("Hello", "RenderBlockCommit.subagentTree", "SubagentTreeDelta"):
            v = next(x for x in VECS if x["name"] == name)
            raw, _ = encode(v["struct"], v["value"])
            seg = segment(raw)
            exp = g.expected_json(MODEL, MODEL.structs[v["struct"]], v["value"])
            single = frame(fptr(0, 1), bytes(seg))
            root_off = target(seg, 0) - 1
            tag = bytearray(seg[:8])
            tag[0:4] = struct.pack("<I", struct.unpack_from("<I", tag)[0] & 3)
            double = frame(fptr(0, 2, True), bytes(seg[8:]), fptr(root_off, 1) + bytes(tag))
            for label, msg in (("single far", single), ("double far", double)):
                with getattr(SCHEMA, v["struct"]).from_bytes(msg) as r:
                    self.assertEqual(capnp_json(MODEL.structs[v["struct"]], r), exp, f"libcapnp {label} {name}")
                cases.append((f"{label} {name}", v["kind"], lane_of(v["kind"]), 0, msg, exp))
        self.expect(cases)

    def test_forward_compatibility(self):
        src = g.SCHEMA.read_text().replace("@0xd4a1c3e2b7f60519;", "@0xd4a1c3e2b7f6051a;")
        src = src.replace("  lastEventSeq @8 :UInt64;\n}",
                          "  lastEventSeq @8 :UInt64;\n  futureCount @9 :UInt64;\n  futureNote @10 :Text;\n"
                          "  futureBlock @11 :Markdown;\n  futureList @12 :List(Text);\n}")
        src = src.replace("  cancelled @8;\n}", "  cancelled @8;\n  futureState @9;\n}", 1)
        src = src.replace("    systemNotice @11 :SystemNotice;\n", "    systemNotice @11 :SystemNotice;\n    futureVariant @12 :Markdown;\n")
        with tempfile.TemporaryDirectory() as d:
            path = Path(d) / "borg_proto_v3.capnp"
            path.write_text(src)
            newer = capnp.load(str(path))
            self.assertGreater(newer.Hello.schema.node.struct.dataWordCount + newer.Hello.schema.node.struct.pointerCount,
                               MODEL.structs["Hello"].data_words + MODEL.structs["Hello"].pointers)
            hello = value_of("Hello")
            future = dict(hello, futureCount=12345, futureNote="from the future", futureBlock={"text": "x"},
                          futureList=["a", "b"])
            summary = dict(value_of("SessionSummary"), state="futureState")
            commit = dict(value_of("RenderBlockCommit"), block={"futureVariant": {"text": "new block"}})
            exp_commit = g.expected_json(MODEL, MODEL.structs["RenderBlockCommit"], dict(commit, block={"which": 12}))
            exp_summary = g.expected_json(MODEL, MODEL.structs["SessionSummary"], dict(summary, state=9))
            cases = [
                ("larger struct with unknown fields", 1, 0, 0, newer.Hello.new_message(**future).to_bytes(),
                 g.expected_json(MODEL, MODEL.structs["Hello"], hello)),
                ("unknown enum value", 65, 2, 0, newer.SessionSummary.new_message(**summary).to_bytes(), exp_summary),
                ("unknown RenderBlock variant", 67, 1, 0, newer.RenderBlockCommit.new_message(**commit).to_bytes(), exp_commit),
                ("unknown RenderBlock variant (packed)", 67, 1, 1,
                 newer.RenderBlockCommit.new_message(**commit).to_bytes_packed(), exp_commit),
            ]
        # An older peer's smaller struct: drop Hello's pointer section entirely.
        seg = segment(encode("Hello", {"protoMin": 3, "platform": "ios"})[0])
        older = sptr(0, MODEL.structs["Hello"].data_words, 0) + bytes(seg[8:8 + 8 * MODEL.structs["Hello"].data_words])
        cases.append(("smaller struct from older peer", 1, 0, 0, frame(older),
                      g.expected_json(MODEL, MODEL.structs["Hello"], {"protoMin": 3, "platform": 1})))
        self.expect(cases)


def _strip_comments_and_strings(text):
    text = re.sub(r'"(\\.|[^"\\])*"', '""', text)
    return re.sub(r"//[^\n]*", "", text)


class OtherTargets(unittest.TestCase):
    def test_ts_strict_typecheck(self):
        tsc = os.environ.get("TSC") or shutil.which("tsc")
        local = ROOT.parent / "borg" / "node_modules" / ".bin" / "tsc"
        tsc = tsc or (str(local) if local.exists() else None)
        if not tsc:
            self.skipTest("tsc not available")
        proc = run([tsc, "--strict", "--noEmit", "--target", "es2022", "--lib", "es2022,dom",
                    "--noUncheckedIndexedAccess", "--exactOptionalPropertyTypes", "proto/gen/ts/borg_proto.ts"])
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)

    def test_grail_locked_syntax(self):
        src = _strip_comments_and_strings((HERE / "gen" / "grail" / "proto.grl").read_text())
        banned = {
            "Box<T>": r"\bBox\s*<|Box::new", "record": r"\brecord\b", "unit": r"\bunit\b",
            "prefix cast": r"(?<![\w.:])(u8|u16|u32|u64|usize|i8|i16|i32|i64|isize|f32|f64|char)\(",
            "[T; N] type": r":\s*\[[^\]]*;\s*\d+\]\s*[,;=)]", "mut x = e": r"\bmut\s+\w+\s*=",
            "x: T := e": r"\w+\s*:\s*[\w\[\]?<>&]+\s*:=", "prefix deref": r"(?<![\w)\].*])\*[a-z_]\w*\s*[.=;)]",
            "load()": r"\bload\(", "wrapping_*": r"\bwrapping_\w+\(", "Vec<>/Map<>/Option<>": r"\b(Vec|Map|Option)<",
            "anonymous fn": r"\bfn\s*\(", "@derive": r"@derive", "T | Error": r"->\s*[\w\[\]&]+\s*\|\s*\w+",
            "-> ()": r"->\s*\(\)", "size_of(T)": r"\b(size_of|offset_of)\(",
        }
        for name, pat in banned.items():
            m = re.search(pat, src)
            self.assertIsNone(m, f"Grail 0.4.0 forbids {name}: {m and src[max(0, m.start() - 60):m.end() + 20]!r}")
        for required in (r"\$c struct FrameHeader", r"pub enum Lane: u8", r"pub enum Kind: u8", r"pub distinct \w+ = u16;",
                         r"\?\? return", r"mut \w+ := ", r"\bu8\[\]", r"&\[u8\]", r"\w+!\w+"):
            self.assertRegex(src, required)
        for s in MODEL.structs.values():
            self.assertRegex(src, rf"pub struct {s.name}\b")
            self.assertRegex(src, rf"pub struct {s.name}Builder\b")

    def test_balanced_sources(self):
        # Grail has no 0.4.0 toolchain yet; the other targets are compiled by their own tests.
        src = _strip_comments_and_strings((HERE / "gen" / "grail" / "proto.grl").read_text())
        for a, b in ("{}", "()", "[]"):
            self.assertEqual(src.count(a), src.count(b), f"proto.grl: unbalanced {a}{b}")

    def test_swift_kotlin_cover_schema(self):
        swift = (HERE / "gen" / "swift" / "BorgProto.swift").read_text()
        kotlin = (HERE / "gen" / "kotlin" / "BorgProto.kt").read_text()
        for s in MODEL.structs.values():
            self.assertRegex(swift, rf"public struct {s.name}: ProtoStruct\b")
            self.assertRegex(swift, rf"\b{s.name}Builder\b")
            self.assertRegex(kotlin, rf"class {s.name}\(")
            self.assertRegex(kotlin, rf"class {s.name}Builder\(")
            for f in s.fields:
                self.assertIn(f.name, swift, f"swift {s.name}.{f.name}")
                self.assertIn(f.name, kotlin, f"kotlin {s.name}.{f.name}")
        self.assertRegex(swift, r"public protocol ProtoStruct: Sendable")
        for src in (swift, kotlin):
            for m in MODEL.messages:
                self.assertRegex(src, rf"\b{m.kind}\b.*\b{m.name}\b|\b{m.name}\b.*\b{m.kind}\b")
            for word in ("unpack", "pack", "traversal", "nesting", "far", "utf", "decodeFrame"):
                self.assertRegex(src, rf"(?i){word}")




if __name__ == "__main__":
    unittest.main(verbosity=2)
