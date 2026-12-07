"""End-to-end check of tools/migrate_v1_to_v2.py against the real Borg v0.25 C store.

Failure modes guarded: a v1 journal that does not survive migration (lost or duplicated
sessions/events on re-run, mutated source), and a v2 store the C engine cannot read
(schema drift from borg_store.c, broken blobs, an FTS index the tailer disagrees with).
"""

import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unittest
import uuid
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
TOOL = REPO / "tools" / "migrate_v1_to_v2.py"
sys.path.insert(0, str(TOOL.parent))
import migrate_v1_to_v2 as mig

# The retired v1 SQLite session schema (crates/borg-agent-runtime/src/session_store.rs
# before 02d4bc32), reduced to the tables the migration reads.
V1_SCHEMA = """
create table sessions (
    id text primary key,
    parent_session_id text references sessions(id),
    parent_cut_sequence integer,
    owner_session_id text references sessions(id),
    inherited_event_count integer not null default 0,
    next_sequence integer not null default 1,
    live_revision integer not null default 0,
    state_json text not null,
    projection_version integer not null default 3,
    created_at text not null,
    updated_at text not null,
    archive_ref text
);
create table session_events (
    session_id text not null references sessions(id) on delete cascade,
    sequence integer not null,
    event_id text not null,
    event_kind text not null,
    event_json text not null,
    projection_json text not null,
    fork_inheritable integer not null,
    recovery_relevant integer not null,
    message_id text,
    created_at text not null,
    primary key (session_id, sequence),
    unique (session_id, event_id)
);
create table session_payloads (
    id text primary key,
    session_id text not null references sessions(id) on delete cascade,
    event_id text not null,
    payload_kind text not null,
    payload blob not null,
    byte_len integer not null,
    created_at text not null
);
"""

PARENT = "11111111-1111-4111-8111-111111111111"
CHILD = "22222222-2222-4222-8222-222222222222"
ARCHIVED = "33333333-3333-4333-8333-333333333333"
TURN = "44444444-4444-4444-8444-444444444444"
OUTPUT_REF = "55555555-5555-4555-8555-555555555555"
PROVIDER_REF = "66666666-6666-4666-8666-666666666666"
PLAN_ITEM = "77777777-7777-4777-8777-777777777777"
FULL_OUTPUT = "full tool output " + "x" * 70000 + " zygomorphic"
PROVIDER_BLOB = b"exact provider prompt " * 100


def ts(n):
    return f"2026-09-01T10:00:{n:02d}.123456789Z"


def parent_events():
    ref = {"id": OUTPUT_REF, "kind": "tool_output", "byte_len": len(FULL_OUTPUT)}
    return [
        {"type": "session_started"},
        {
            "type": "session_configured",
            "cwd": "/home/u/proj",
            "provider": "claude",
            "model": "claude-opus-5-5",
            "effort": None,
            "permission_mode": "default",
        },
        {
            "type": "session_titled",
            "title": "Fix the flux capacitor",
            "generated": False,
        },
        {
            "type": "message",
            "message_id": TURN,
            "actor": "user",
            "text": "please fix the flux capacitor",
            "status": "complete",
            "delivery": None,
        },
        {
            "type": "turn_started",
            "message_id": TURN,
            "provider": "claude",
            "model": "claude-opus-5-5",
            "effort": None,
        },
        {"type": "status_changed", "status": "running", "detail": None},
        {
            "type": "reasoning_block_snapshot",
            "reasoning_id": str(uuid.uuid4()),
            "text": "thinking about plutonium",
        },
        {
            "type": "tool_started",
            "tool_call_id": "call_1",
            "name": "exec",
            "input": {"cmd": "ls"},
        },
        {
            "type": "tool_completed",
            "tool_call_id": "call_1",
            "output": "full tool output (truncated)",
            "output_ref": ref,
            "is_error": False,
        },
        {"type": "message_delta", "message_id": str(uuid.uuid4()), "delta": "Fix"},
        {
            "type": "message",
            "message_id": str(uuid.uuid4()),
            "actor": "assistant",
            "text": "Fixed the flux capacitor gigawatt regulator",
            "status": "complete",
            "delivery": None,
        },
        {
            "type": "provider_event",
            "provider": "claude",
            "kind": "prompt",
            "payload": {
                "deferred": {
                    "id": PROVIDER_REF,
                    "kind": "provider_prompt",
                    "byte_len": len(PROVIDER_BLOB),
                }
            },
        },
        {
            "type": "subagent_registered",
            "agent": {
                "session_id": CHILD,
                "parent_session_id": PARENT,
                "task_name": "helper",
                "provider": "claude",
            },
        },
        {
            "type": "turn_completed",
            "message_id": TURN,
            "provider_session_id": None,
            "final_text": "Fixed",
            "error": None,
        },
        {"type": "status_changed", "status": "completed", "detail": None},
    ]


def child_events():
    return [
        {"type": "session_started"},
        {
            "type": "session_configured",
            "cwd": "/home/u/proj",
            "provider": "codex",
            "model": "gpt-6",
            "effort": "high",
            "permission_mode": "default",
        },
        {
            "type": "message",
            "message_id": str(uuid.uuid4()),
            "actor": "user",
            "text": "child task helper",
            "status": "complete",
            "delivery": None,
        },
    ]


def archived_events():
    return [
        {"type": "session_started"},
        {
            "type": "message",
            "message_id": str(uuid.uuid4()),
            "actor": "user",
            "text": "old archived chat",
            "status": "complete",
            "delivery": None,
        },
    ]


def session_events(sid, kinds, start=1):
    return [
        {
            "id": str(uuid.uuid5(uuid.NAMESPACE_URL, f"{sid}/{i}")),
            "session_id": sid,
            "sequence": i,
            "created_at": ts(i),
            "kind": k,
        }
        for i, k in enumerate(kinds, start)
    ]


SESSIONS = {
    PARENT: {
        "parent": None,
        "owner": None,
        "events": parent_events,
        "archive": None,
        "state": {
            "configuration": {
                "cwd": "/home/u/proj",
                "provider": "claude",
                "model": "claude-opus-5-5",
            },
            "title": "Fix the flux capacitor",
            "title_generated": False,
            "todos": [{"id": PLAN_ITEM, "content": "fix it", "status": "in_progress"}],
            "provider_capabilities": [{"provider": "claude", "auth": "subscription"}],
        },
    },
    CHILD: {
        "parent": None,
        "owner": PARENT,
        "events": child_events,
        "archive": None,
        "state": {
            "configuration": {
                "cwd": "/home/u/proj",
                "provider": "codex",
                "model": "gpt-6",
            },
            "subagent_registration": {"task_name": "helper"},
        },
    },
    ARCHIVED: {
        "parent": None,
        "owner": None,
        "events": archived_events,
        "archive": "archive/abc.jsonl.zst",
        "state": {"title": "old chat", "title_generated": True},
    },
}


def write_v1_db(path):
    con = sqlite3.connect(path)
    con.executescript(V1_SCHEMA)
    for sid, spec in SESSIONS.items():
        con.execute(
            "insert into sessions(id,parent_session_id,owner_session_id,state_json,created_at,updated_at,"
            "archive_ref) values(?,?,?,?,?,?,?)",
            (
                sid,
                spec["parent"],
                spec["owner"],
                json.dumps(spec["state"]),
                ts(0),
                ts(59),
                spec["archive"],
            ),
        )
        for e in session_events(sid, spec["events"]()):
            con.execute(
                "insert into session_events values(?,?,?,?,?,'',1,1,null,?)",
                (
                    sid,
                    e["sequence"],
                    e["id"],
                    e["kind"]["type"],
                    json.dumps(e),
                    e["created_at"],
                ),
            )
    con.execute(
        "insert into session_payloads values(?,?,?,?,?,?,?)",
        (
            OUTPUT_REF,
            PARENT,
            "e",
            "tool_output",
            FULL_OUTPUT.encode(),
            len(FULL_OUTPUT),
            ts(9),
        ),
    )
    con.execute(
        "insert into session_payloads values(?,?,?,?,?,?,?)",
        (
            PROVIDER_REF,
            PARENT,
            "e",
            "provider_prompt",
            PROVIDER_BLOB,
            len(PROVIDER_BLOB),
            ts(12),
        ),
    )
    con.commit()
    con.close()


def write_v1_jsonl(directory):
    directory.mkdir()
    for sid, spec in SESSIONS.items():
        lines = [json.dumps(e) for e in session_events(sid, spec["events"]())]
        (directory / f"{sid}.jsonl").write_text("\n".join(lines) + "\n")


def build_library(tmp):
    lib = mig.find_store_library()
    if lib:
        return lib
    if not shutil.which("gcc"):
        return None
    out = Path(tmp) / "libborg_store.so"
    src = REPO / "native" / "borg_store" / "borg_store.c"
    subprocess.run(
        [
            "gcc",
            "-std=c11",
            "-O2",
            "-fPIC",
            "-shared",
            "-fvisibility=hidden",
            str(src),
            "-o",
            str(out),
            "-lsqlite3",
            "-lzstd",
            "-lcrypto",
            "-lpthread",
        ],
        check=True,
    )
    return out


def c_string_literal(source, name):
    body = re.search(rf"{name} =\s*((?:\s*\"(?:[^\"\\]|\\.)*\")+);", source).group(1)
    return "".join(
        json.loads(part) for part in re.findall(r"\"(?:[^\"\\]|\\.)*\"", body)
    )


class MigrateV1ToV2(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp(prefix="borg-migrate-test-")
        cls.lib = build_library(cls.tmp)
        if cls.lib:
            os.environ["BORG_STORE_LIB"] = str(cls.lib)

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.tmp)

    def setUp(self):
        self.dir = Path(tempfile.mkdtemp(dir=self.tmp))

    def run_tool(self, *args, expect=0):
        proc = subprocess.run(
            [sys.executable, str(TOOL), *args],
            capture_output=True,
            text=True,
            check=False,
            env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        )
        self.assertEqual(proc.returncode, expect, proc.stdout + proc.stderr)
        return json.loads(proc.stdout)

    def rows(self, v2, sql):
        con = sqlite3.connect(v2 / "journal.db")
        try:
            return con.execute(sql).fetchall()
        finally:
            con.close()

    def test_schema_matches_c_engine(self):
        source = (REPO / "native" / "borg_store" / "borg_store.c").read_text()
        self.assertEqual(mig.JOURNAL_SCHEMA, c_string_literal(source, "JOURNAL_SCHEMA"))
        self.assertEqual(mig.SEARCH_SCHEMA, c_string_literal(source, "SEARCH_SCHEMA"))

    def test_sqlite_source_migrates_idempotently_and_reads_back_through_engine(self):
        v1, v2 = self.dir / "sessions.sqlite3", self.dir / "v2"
        write_v1_db(v1)
        before = hashlib.sha256(v1.read_bytes()).hexdigest()

        dry = self.run_tool("--v1-db", str(v1), "--v2-dir", str(v2), "--dry-run")
        self.assertFalse(v2.exists(), "a dry run must not write anything")
        self.assertEqual(dry["events_migrated"], 19)

        first = self.run_tool("--v1-db", str(v1), "--v2-dir", str(v2), "--verify")
        self.assertEqual(
            (
                first["sessions_migrated"],
                first["events_migrated"],
                first["skipped_live_deltas"],
            ),
            (3, 19, 1),
        )
        self.assertTrue(first["verify"]["ok"], first["verify"])
        counts = first["verify"]["sqlite"]

        second = self.run_tool("--v1-db", str(v1), "--v2-dir", str(v2), "--verify")
        self.assertEqual(
            (
                second["sessions_migrated"],
                second["events_migrated"],
                second["skipped_duplicates"],
            ),
            (0, 0, 19),
        )
        self.assertEqual(second["verify"]["sqlite"], counts)
        self.assertEqual(
            hashlib.sha256(v1.read_bytes()).hexdigest(), before, "v1 source was mutated"
        )
        self.assertEqual(
            sorted(p.name for p in self.dir.iterdir()), ["sessions.sqlite3", "v2"]
        )

        sessions = {
            r[0]: r[1:]
            for r in self.rows(
                v2,
                "SELECT session_id, parent_session_id, team_path, cwd,"
                " provider, model, phase, title, title_frozen FROM sessions",
            )
        }
        self.assertEqual(
            sessions[PARENT],
            (
                None,
                "/root",
                "/home/u/proj",
                "claude",
                "claude-opus-5-5",
                "idle",
                "Fix the flux capacitor",
                1,
            ),
        )
        self.assertEqual(sessions[CHILD][:2], (PARENT, "/root/helper"))
        self.assertEqual(sessions[ARCHIVED][5:], ("closed", "old chat", 0))
        self.assertEqual(
            self.rows(v2, "SELECT item_id, status FROM plan_items"),
            [(PLAN_ITEM, "in_progress")],
        )

        # A later v1 event is appended once; everything already migrated is skipped.
        con = sqlite3.connect(v1)
        e = session_events(
            CHILD,
            [
                {
                    "type": "message",
                    "message_id": str(uuid.uuid4()),
                    "actor": "assistant",
                    "text": "late answer",
                    "status": "complete",
                    "delivery": None,
                }
            ],
            start=4,
        )[0]
        con.execute(
            "insert into session_events values(?,?,?,?,?,'',1,1,null,?)",
            (CHILD, 4, e["id"], "message", json.dumps(e), e["created_at"]),
        )
        con.commit()
        con.close()
        third = self.run_tool("--v1-db", str(v1), "--v2-dir", str(v2), "--verify")
        self.assertEqual(
            (
                third["events_migrated"],
                third["sessions_updated"],
                third["fts_rows_indexed"],
            ),
            (1, 1, 1),
        )
        self.assertTrue(third["verify"]["ok"], third["verify"])

        if not self.lib:
            self.skipTest("libborg_store.so unavailable and gcc missing")
        self.assertEqual(third["verify"]["engine"]["events"], 20)
        store = mig.Store(self.lib, v2)
        try:
            listed = {s["session_id"]: s for s in store.sessions()}
            self.assertEqual(set(listed), {PARENT, CHILD, ARCHIVED})
            events = store.events(PARENT)
            texts = [
                (e["kind"], e["payload"].decode())
                for e in events
                if e["kind"] <= mig.EV_TEXT_MAX
            ]
            self.assertEqual(
                texts,
                [
                    (1, "please fix the flux capacitor"),
                    (3, "thinking about plutonium"),
                    (4, FULL_OUTPUT),
                    (2, "Fixed the flux capacitor gigawatt regulator"),
                ],
            )
            self.assertTrue(
                all(e["turn_id"] == TURN for e in events if e["kind"] in (1, 3, 4))
            )
            provider = next(
                json.loads(e["payload"])
                for e in events
                if e["kind"] == mig.EV_V1_EVENT
                and json.loads(e["payload"])["v1"]["kind"]["type"] == "provider_event"
            )
            self.assertEqual(store.blob(provider["blobs"][PROVIDER_REF]), PROVIDER_BLOB)
            store.call("search_wait", store.st, mig.ctypes.c_uint32(10000))
            self.assertEqual(
                store.fts_rows_indexed(),
                0,
                "the engine had to re-index migrated events",
            )
            hits = store.search("zygomorphic")
            self.assertEqual(
                [(h["session_id"], h["kind"]) for h in hits], [(PARENT, 4)]
            )
            self.assertEqual(
                {h["session_id"] for h in store.search("gigawatt OR late")},
                {PARENT, CHILD},
            )
        finally:
            store.close()

    def test_jsonl_export_migrates_idempotently(self):
        src, v2 = self.dir / "export", self.dir / "v2"
        write_v1_jsonl(src)
        first = self.run_tool("--v1-jsonl", str(src), "--v2-dir", str(v2), "--verify")
        self.assertEqual(
            (first["sessions_migrated"], first["events_migrated"]), (3, 19)
        )
        self.assertTrue(first["verify"]["ok"], first["verify"])
        second = self.run_tool("--v1-jsonl", str(src), "--v2-dir", str(v2), "--verify")
        self.assertEqual(
            (second["events_migrated"], second["skipped_duplicates"]), (0, 19)
        )
        self.assertEqual(second["verify"]["sqlite"], first["verify"]["sqlite"])
        parent, path, provider = self.rows(
            v2,
            f"SELECT parent_session_id, team_path, provider FROM sessions"
            f" WHERE session_id='{CHILD}'",
        )[0]
        self.assertEqual((parent, path, provider), (PARENT, "/root/helper", "codex"))


if __name__ == "__main__":
    unittest.main()
