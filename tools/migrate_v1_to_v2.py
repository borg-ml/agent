#!/usr/bin/env python3
"""Migrate a Borg v1 session journal into a Borg 2.0 durable store.

Sources (read only; SQLite is opened with mode=ro):
  --v1-db PATH     the v1 SQLite journal (~/.borg/sessions.sqlite3)
  --v1-jsonl PATH  a v1 journal export: <session_id>.jsonl (one SessionEvent per
                   line), or a directory of them

Target: --v2-dir DIR holds journal.db, search.db and blobs/ in the exact layout
native/borg_store/borg_store.c creates and reads.

Mapping
  sessions      id kept; cwd/provider/model/title/todos from state_json (or folded
                from the events); parent = fork parent or owning session; team_path
                /root, children /<parent path>/<task_name>; archived -> phase closed,
                otherwise idle (nothing is running after a migration).
  events        appended in v1 order. Message text becomes USER_TEXT/ASSISTANT_TEXT/
                TOOL_TEXT, reasoning snapshots REASONING_TEXT and tool results
                TOOL_TEXT (full output, out-of-line payloads resolved), all indexed
                into search.db. Every other durable event (tool calls, status
                transitions, turns, usage, ...) is kept verbatim as kind 100 with
                payload {"v1": event[, "blobs": {payload_id: sha256}]}; out-of-line
                payloads it references go to the CAS blob store. Live-only deltas
                (message_delta, reasoning_*_delta) are skipped: the snapshots that
                follow them are authoritative. turn_id is the v1 turn's message id.
  idempotency   each migrated event records commands(idempotency_key =
                "borg-v1:<session>:<event_id>") -- the engine's own idempotency
                table -- so re-runs skip it. JSONL events without an id get a
                UUIDv5. Existing v2 sessions only receive new events.
  plan          state todos -> plan_items.
  not migrated  v1 has no undo checkpoints. Credentials, auth and account
                identities (credentials.json, provider tokens, session_model_access,
                provider_capabilities) are never copied: Borg 2.0 keeps secrets in
                the OS keychain (devices.psk_keychain_ref), so sign in again after
                cutover and remove the v1 files once satisfied.

The whole journal migration is one SQLite transaction; search.db is then brought
up to date exactly as the engine's FTS tailer would. --verify checks the result
with SQLite assertions and, when libborg_store.so is available, by opening it with
the C engine and reading every session, event, blob and search hit back.
"""

import argparse
import ctypes
import hashlib
import json
import os
import re
import sqlite3
import sys
import tempfile
import time
import uuid
from datetime import UTC, datetime
from pathlib import Path

try:
    from compression import zstd
except ImportError:  # Python < 3.14: blobs are stored raw, which the engine reads too.
    zstd = None

REPO = Path(__file__).resolve().parent.parent

# Verbatim from native/borg_store/borg_store.c (JOURNAL_SCHEMA / SEARCH_SCHEMA).
JOURNAL_SCHEMA = (
    "CREATE TABLE IF NOT EXISTS sessions ("
    " session_id TEXT PRIMARY KEY,"
    " parent_session_id TEXT NULL REFERENCES sessions(session_id),"
    " team_path TEXT NOT NULL, cwd TEXT NOT NULL, provider TEXT NOT NULL, model TEXT NOT NULL,"
    " phase TEXT NOT NULL CHECK(phase IN ('idle','running','waiting_approval','compacting','recovering','closed')),"
    " head_seq INTEGER NOT NULL DEFAULT 0, catalog_seq INTEGER NOT NULL DEFAULT 0,"
    " snapshot_seq INTEGER NOT NULL DEFAULT 0, snapshot_blob BLOB NULL,"
    " title TEXT NULL, title_frozen INTEGER NOT NULL DEFAULT 0,"
    " created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);"
    "CREATE INDEX IF NOT EXISTS idx_sessions_catalog ON sessions(catalog_seq DESC, updated_ms DESC);"
    "CREATE TABLE IF NOT EXISTS events ("
    " session_id TEXT NOT NULL REFERENCES sessions(session_id), seq INTEGER NOT NULL,"
    " kind INTEGER NOT NULL, turn_id TEXT NULL, created_ms INTEGER NOT NULL, payload BLOB NOT NULL,"
    " PRIMARY KEY (session_id, seq)) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS commands ("
    " idempotency_key TEXT PRIMARY KEY, session_id TEXT NOT NULL, committed_seq INTEGER NOT NULL,"
    " status INTEGER NOT NULL, reply_blob BLOB NOT NULL, created_ms INTEGER NOT NULL);"
    "CREATE TABLE IF NOT EXISTS effects ("
    " effect_id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(session_id),"
    " turn_id TEXT NOT NULL, tool_name TEXT NOT NULL,"
    " replay_class TEXT NOT NULL CHECK(replay_class IN ('pure','idempotent','external_effect')),"
    " state TEXT NOT NULL CHECK(state IN ('intent','executing','settled','in_doubt')),"
    " intent_seq INTEGER NOT NULL, outcome_seq INTEGER NULL,"
    " pre_snapshot_blob BLOB NULL, post_snapshot_blob BLOB NULL,"
    " child_pid INTEGER NULL, child_start_ticks INTEGER NULL, child_boot_id TEXT NULL,"
    " created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);"
    "CREATE INDEX IF NOT EXISTS idx_effects_inflight ON effects(session_id)"
    " WHERE state IN ('intent','executing');"
    "CREATE TABLE IF NOT EXISTS undo_checkpoints ("
    " session_id TEXT NOT NULL REFERENCES sessions(session_id), checkpoint_id INTEGER NOT NULL,"
    " turn_id TEXT NOT NULL, journal_seq INTEGER NOT NULL, manifest_blob BLOB NOT NULL,"
    " active INTEGER NOT NULL DEFAULT 1, PRIMARY KEY (session_id, checkpoint_id)) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS plan_items ("
    " session_id TEXT NOT NULL REFERENCES sessions(session_id), item_id TEXT NOT NULL,"
    " position INTEGER NOT NULL, content TEXT NOT NULL,"
    " status TEXT NOT NULL CHECK(status IN ('pending','in_progress','blocked','awaiting_review','completed')),"
    " updated_ms INTEGER NOT NULL, PRIMARY KEY (session_id, item_id)) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS leases ("
    " lease_key TEXT PRIMARY KEY, owner_id TEXT NOT NULL, fence_token INTEGER NOT NULL,"
    " expires_ms INTEGER NOT NULL);"
    "CREATE TABLE IF NOT EXISTS blobs ("
    " sha256 TEXT PRIMARY KEY, raw_size INTEGER NOT NULL, stored_size INTEGER NOT NULL,"
    " codec INTEGER NOT NULL, media_type TEXT NOT NULL, ref_count INTEGER NOT NULL DEFAULT 1,"
    " created_ms INTEGER NOT NULL);"
    "CREATE TABLE IF NOT EXISTS devices ("
    " device_id TEXT PRIMARY KEY, name TEXT NOT NULL, suite_id INTEGER NOT NULL DEFAULT 1,"
    " root_slh_pub BLOB NULL, root_cert_blob BLOB NULL, ed25519_pub BLOB NOT NULL,"
    " mldsa_pub BLOB NOT NULL, psk_keychain_ref TEXT NOT NULL,"
    " role TEXT NOT NULL CHECK(role IN ('owner','viewer')), revoked INTEGER NOT NULL DEFAULT 0,"
    " last_seen_ms INTEGER NOT NULL);"
    "PRAGMA user_version = 1;"
)
SEARCH_SCHEMA = (
    "CREATE VIRTUAL TABLE IF NOT EXISTS fts_messages USING fts5("
    " session_id UNINDEXED, seq UNINDEXED, kind UNINDEXED, body,"
    " tokenize='unicode61 remove_diacritics 2');"
    "CREATE TABLE IF NOT EXISTS fts_progress (session_id TEXT PRIMARY KEY,"
    " indexed_seq INTEGER NOT NULL) WITHOUT ROWID;"
    "CREATE TABLE IF NOT EXISTS fts_meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL) WITHOUT ROWID;"
)

EV_USER_TEXT, EV_ASSISTANT_TEXT, EV_REASONING_TEXT, EV_TOOL_TEXT = 1, 2, 3, 4
EV_TEXT_MAX = 15
EV_V1_EVENT = 100  # opaque JSON: {"v1": <v1 SessionEvent>[, "blobs": {...}]}
CODEC_RAW, CODEC_ZSTD = 0, 1
KEY_PREFIX = "borg-v1:"
ID_NAMESPACE = uuid.UUID("6f1c2a4e-9b0d-5e57-8a43-b0f9e2d1c7a5")
LIVE_DELTAS = {"message_delta", "reasoning_block_delta", "reasoning_text_delta"}
PLAN_STATUSES = {"pending", "in_progress", "blocked", "awaiting_review", "completed"}
ACTOR_KINDS = {
    "user": EV_USER_TEXT,
    "assistant": EV_ASSISTANT_TEXT,
    "tool": EV_TOOL_TEXT,
}


def to_ms(value):
    if value is None:
        return 0
    if isinstance(value, (int, float)):
        return int(value)
    m = re.match(r"^(.*T\d\d:\d\d:\d\d)(\.\d+)?(Z|[+-]\d\d:?\d\d)?$", value.strip())
    if not m:
        raise ValueError(f"unparseable timestamp {value!r}")
    frac = (m.group(2) or ".0")[:7]
    tz = m.group(3) or "Z"
    stamp = datetime.fromisoformat(m.group(1) + frac + ("+00:00" if tz == "Z" else tz))
    if stamp.tzinfo is None:
        stamp = stamp.replace(tzinfo=UTC)
    return int(stamp.timestamp() * 1000)


def canonical(value):
    return json.dumps(
        value, ensure_ascii=False, sort_keys=True, separators=(",", ":")
    ).encode()


# ---- v1 sources -------------------------------------------------------------------------


class V1Session:
    def __init__(self, session_id):
        self.id = session_id
        self.parent = None
        self.state = {}
        self.created_ms = 0
        self.updated_ms = 0
        self.archived = False
        self.task_name = None
        self.events = []  # (event_id, sequence, event dict)

    def metadata(self):
        """cwd/provider/model/title/todos/task, preferring state_json over folded events."""
        meta = {
            "cwd": "",
            "provider": "",
            "model": "",
            "title": None,
            "title_generated": False,
            "todos": [],
            "task_name": self.task_name,
        }
        for _, _, event in self.events:
            kind = event.get("kind") or {}
            t = kind.get("type")
            if t == "session_configured":
                meta.update(
                    cwd=kind.get("cwd") or "",
                    provider=kind.get("provider") or "",
                    model=kind.get("model") or "",
                )
            elif t == "session_titled" and not meta["title_generated"]:
                meta.update(
                    title=kind.get("title"), title_generated=bool(kind.get("generated"))
                )
            elif t == "plan_updated":
                meta["todos"] = kind.get("items") or []
        st = self.state
        config = st.get("configuration") or {}
        if config:
            meta.update(
                cwd=config.get("cwd") or "",
                provider=config.get("provider") or "",
                model=config.get("model") or "",
            )
        if st.get("title"):
            meta.update(
                title=st["title"], title_generated=bool(st.get("title_generated"))
            )
        if "todos" in st:
            meta["todos"] = st.get("todos") or []
        if (st.get("subagent_registration") or {}).get("task_name"):
            meta["task_name"] = st["subagent_registration"]["task_name"]
        return meta


def read_v1_db(path):
    con = sqlite3.connect(f"file:{Path(path).resolve()}?mode=ro", uri=True)
    con.row_factory = sqlite3.Row
    cols = {r["name"] for r in con.execute("PRAGMA table_info(sessions)")}
    if "state_json" not in cols:
        raise SystemExit(
            f"{path}: not a Borg v1 session journal (no sessions.state_json)"
        )
    archive = "archive_ref" if "archive_ref" in cols else "NULL"
    sessions = {}
    for r in con.execute(
        f"SELECT id, parent_session_id, owner_session_id, state_json, created_at, updated_at,"
        f" {archive} AS archive_ref FROM sessions ORDER BY created_at, id"
    ):
        s = V1Session(r["id"])
        s.parent = r["parent_session_id"] or r["owner_session_id"]
        s.state = json.loads(r["state_json"] or "{}")
        s.created_ms, s.updated_ms = to_ms(r["created_at"]), to_ms(r["updated_at"])
        s.archived = bool(r["archive_ref"])
        sessions[s.id] = s
    for r in con.execute(
        "SELECT session_id, sequence, event_id, event_json FROM session_events ORDER BY session_id, sequence"
    ):
        if r["session_id"] in sessions:
            sessions[r["session_id"]].events.append(
                (r["event_id"], r["sequence"], json.loads(r["event_json"]))
            )
    has_payloads = con.execute(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_payloads'"
    ).fetchone()

    def payload(payload_id):
        if not has_payloads:
            return None
        row = con.execute(
            "SELECT payload FROM session_payloads WHERE id=?", (payload_id,)
        ).fetchone()
        return None if row is None else bytes(row[0])

    return list(sessions.values()), payload, con


def read_v1_jsonl(path):
    path = Path(path)
    files = sorted(path.glob("*.jsonl")) if path.is_dir() else [path]
    sessions = {}
    for file in files:
        for lineno, line in enumerate(file.read_text(encoding="utf-8").splitlines(), 1):
            if not line.strip():
                continue
            try:
                event = json.loads(line)
            except json.JSONDecodeError as error:
                raise SystemExit(f"{file}:{lineno}: malformed journal line: {error}")
            sid = event.get("session_id") or file.stem
            s = sessions.setdefault(sid, V1Session(sid))
            seq = int(event.get("sequence") or len(s.events) + 1)
            eid = event.get("id") or str(uuid.uuid5(ID_NAMESPACE, f"{sid}:{seq}"))
            s.events.append((eid, seq, event))
    for s in sessions.values():
        s.events.sort(key=lambda e: e[1])
        stamps = [
            to_ms(e.get("created_at")) for _, _, e in s.events if e.get("created_at")
        ]
        s.created_ms = min(stamps, default=0)
        s.updated_ms = max(stamps, default=0)
    # A parent journals its children's registrations; that names each child's parent.
    for s in list(sessions.values()):
        for _, _, e in s.events:
            agent = (e.get("kind") or {}).get("agent") or {}
            if (e.get("kind") or {}).get("type") == "subagent_registered" and agent.get(
                "session_id"
            ) in sessions:
                child = sessions[agent["session_id"]]
                child.parent = agent.get("parent_session_id") or s.id
                child.task_name = agent.get("task_name")
    return list(sessions.values()), (lambda _id: None), None


# ---- v2 writes --------------------------------------------------------------------------


def payload_refs(value, found):
    """Collects SessionPayloadRef objects ({id, kind, byte_len}) anywhere in an event."""
    if isinstance(value, dict):
        if set(value) == {"id", "kind", "byte_len"} and isinstance(value["id"], str):
            found.append(value["id"])
        for v in value.values():
            payload_refs(v, found)
    elif isinstance(value, list):
        for v in value:
            payload_refs(v, found)
    return found


def write_atomic(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=f".{path.name}.borg-tmp.", dir=path.parent)
    try:
        os.fchmod(fd, 0o600)
        os.write(fd, data)
        os.fdatasync(fd)
    finally:
        os.close(fd)
    os.replace(tmp, path)
    dfd = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(dfd)
    finally:
        os.close(dfd)


class Migrator:
    def __init__(self, con, blob_dir, write_files):
        self.con = con
        self.blob_dir = blob_dir
        self.write_files = write_files
        self.catalog = con.execute(
            "SELECT COALESCE(MAX(catalog_seq),0) FROM sessions"
        ).fetchone()[0]
        self.stats = {
            "sessions_seen": 0,
            "sessions_migrated": 0,
            "sessions_updated": 0,
            "sessions_unchanged": 0,
            "events_seen": 0,
            "events_migrated": 0,
            "skipped_duplicates": 0,
            "skipped_live_deltas": 0,
            "plan_items": 0,
            "blobs_stored": 0,
            "text_events": 0,
        }

    def put_blob(self, data, media_type, now):
        sha = hashlib.sha256(data).hexdigest()
        if self.con.execute(
            "UPDATE blobs SET ref_count=ref_count+1 WHERE sha256=?", (sha,)
        ).rowcount:
            return sha
        stored, codec = data, CODEC_RAW
        if zstd is not None and not media_type.startswith("image/"):
            packed = zstd.compress(data)
            if len(packed) < len(data):
                stored, codec = packed, CODEC_ZSTD
        if self.write_files:
            name = f"{sha}.zst" if codec == CODEC_ZSTD else f"{sha}.raw"
            write_atomic(self.blob_dir / sha[:2] / name, stored)
        self.con.execute(
            "INSERT INTO blobs(sha256,raw_size,stored_size,codec,media_type,ref_count,created_ms)"
            " VALUES(?,?,?,?,?,1,?)",
            (sha, len(data), len(stored), codec, media_type, now),
        )
        self.stats["blobs_stored"] += 1
        return sha

    def convert(self, event, turn, payload, now):
        """-> (kind, turn_id, payload bytes) or None for a skipped live delta."""
        kind = event.get("kind") or {}
        t = kind.get("type")
        if t in LIVE_DELTAS:
            return None
        if t == "message" and kind.get("actor") in ACTOR_KINDS:
            return (
                ACTOR_KINDS[kind["actor"]],
                kind.get("message_id") or turn,
                (kind.get("text") or "").encode(),
            )
        if t in ("reasoning_block_snapshot", "reasoning_delta"):
            return EV_REASONING_TEXT, turn, (kind.get("text") or "").encode()
        if t in ("tool_completed", "runtime_tool_output"):
            text = (kind.get("output") or "").encode()
            ref = (kind.get("output_ref") or {}).get("id")
            full = payload(ref) if ref else None
            return EV_TOOL_TEXT, turn, full if full is not None else text
        body = {"v1": event}
        blobs = {}
        for ref in payload_refs(kind, []):
            data = payload(ref)
            if data is not None and ref not in blobs:
                blobs[ref] = self.put_blob(data, "application/octet-stream", now)
        if blobs:
            body["blobs"] = blobs
        return EV_V1_EVENT, turn, canonical(body)

    def migrate(self, sessions, payload):
        now = int(time.time() * 1000)
        team = dict(self.con.execute("SELECT session_id, team_path FROM sessions"))
        # Parents first so the parent_session_id foreign key always resolves.
        by_id = {s.id: s for s in sessions}

        def depth(s, seen=()):
            p = by_id.get(s.parent)
            return 0 if p is None or s.id in seen else 1 + depth(p, seen + (s.id,))

        for s in sorted(sessions, key=lambda s: (depth(s), s.created_ms, s.id)):
            self.stats["sessions_seen"] += 1
            self.migrate_session(s, payload, team, now)

    def migrate_session(self, s, payload, team, now):
        con = self.con
        meta = s.metadata()
        row = con.execute(
            "SELECT head_seq FROM sessions WHERE session_id=?", (s.id,)
        ).fetchone()
        created = row is None
        if created:
            parent = s.parent if s.parent in team else None
            base = team.get(parent, "/root")
            path = (
                f"{base}/{meta['task_name']}" if parent and meta["task_name"] else base
            )
            team[s.id] = path
            title = meta["title"]
            self.catalog += 1
            con.execute(
                "INSERT INTO sessions(session_id,parent_session_id,team_path,cwd,provider,model,phase,"
                "head_seq,catalog_seq,title,title_frozen,created_ms,updated_ms)"
                " VALUES(?,?,?,?,?,?,?,0,?,?,?,?,?)",
                (
                    s.id,
                    parent,
                    path,
                    str(meta["cwd"]),
                    str(meta["provider"]),
                    str(meta["model"]),
                    "closed" if s.archived else "idle",
                    self.catalog,
                    title,
                    int(bool(title) and not meta["title_generated"]),
                    s.created_ms or now,
                    s.updated_ms or s.created_ms or now,
                ),
            )
            for position, item in enumerate(meta["todos"]):
                if item.get("status") in PLAN_STATUSES and item.get("id"):
                    con.execute(
                        "INSERT OR IGNORE INTO plan_items(session_id,item_id,position,content,status,updated_ms)"
                        " VALUES(?,?,?,?,?,?)",
                        (
                            s.id,
                            str(item["id"]),
                            position,
                            item.get("content") or "",
                            item["status"],
                            s.updated_ms or now,
                        ),
                    )
                    self.stats["plan_items"] += 1
            head = 0
        else:
            head = row[0]
        appended, turn = 0, None
        last_ms = None
        for event_id, _seq, event in s.events:
            self.stats["events_seen"] += 1
            kind = event.get("kind") or {}
            if kind.get("type") == "turn_started" and kind.get("message_id"):
                turn = kind["message_id"]
            key = f"{KEY_PREFIX}{s.id}:{event_id}"
            if con.execute(
                "SELECT 1 FROM commands WHERE idempotency_key=?", (key,)
            ).fetchone():
                self.stats["skipped_duplicates"] += 1
                continue
            converted = self.convert(event, turn, payload, now)
            if converted is None:
                self.stats["skipped_live_deltas"] += 1
                continue
            ev_kind, turn_id, body = converted
            head += 1
            created_ms = (
                to_ms(event.get("created_at")) if event.get("created_at") else now
            )
            con.execute(
                "INSERT INTO events(session_id,seq,kind,turn_id,created_ms,payload) VALUES(?,?,?,?,?,?)",
                (s.id, head, ev_kind, turn_id, created_ms, body),
            )
            con.execute(
                "INSERT INTO commands(idempotency_key,session_id,committed_seq,status,reply_blob,created_ms)"
                " VALUES(?,?,?,0,X'',?)",
                (key, s.id, head, created_ms),
            )
            appended += 1
            last_ms = created_ms
            if 1 <= ev_kind <= EV_TEXT_MAX:
                self.stats["text_events"] += 1
        self.stats["events_migrated"] += appended
        if created:
            self.stats["sessions_migrated"] += 1
        elif appended:
            self.stats["sessions_updated"] += 1
        else:
            self.stats["sessions_unchanged"] += 1
        if appended:
            if not created:
                self.catalog += 1
            con.execute(
                "UPDATE sessions SET head_seq=?, catalog_seq=?, updated_ms=MAX(updated_ms,?)"
                " WHERE session_id=?",
                (head, self.catalog, last_ms or now, s.id),
            )


def index_search(journal, search):
    """One full pass of the engine's FTS tailer: index text events of every session whose
    catalog_seq is past the cursor, then advance the cursor."""
    cursor_row = search.execute(
        "SELECT value FROM fts_meta WHERE key='catalog_cursor'"
    ).fetchone()
    cursor = cursor_row[0] if cursor_row else 0
    max_catalog = journal.execute(
        "SELECT COALESCE(MAX(catalog_seq),0) FROM sessions"
    ).fetchone()[0]
    if cursor > max_catalog:  # the engine re-indexes a rebuilt journal from scratch
        search.executescript(
            "DELETE FROM fts_messages;DELETE FROM fts_progress;DELETE FROM fts_meta;"
        )
        cursor = 0
    rows = 0
    for sid, head, catalog in journal.execute(
        "SELECT session_id, head_seq, catalog_seq FROM sessions WHERE catalog_seq>? ORDER BY catalog_seq",
        (cursor,),
    ).fetchall():
        done = search.execute(
            "SELECT indexed_seq FROM fts_progress WHERE session_id=?", (sid,)
        ).fetchone()
        for seq, kind, body in journal.execute(
            "SELECT seq, kind, payload FROM events WHERE session_id=? AND seq>? AND seq<=?"
            " AND kind BETWEEN 1 AND 15 ORDER BY seq",
            (sid, done[0] if done else 0, head),
        ):
            search.execute(
                "INSERT INTO fts_messages(session_id,seq,kind,body) VALUES(?,?,?,?)",
                (sid, seq, kind, bytes(body).decode("utf-8", "replace")),
            )
            rows += 1
        search.execute(
            "INSERT INTO fts_progress(session_id,indexed_seq) VALUES(?,?)"
            " ON CONFLICT(session_id) DO UPDATE SET indexed_seq=excluded.indexed_seq",
            (sid, head),
        )
        cursor = catalog
    search.execute(
        "INSERT INTO fts_meta(key,value) VALUES('catalog_cursor',?)"
        " ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        (cursor,),
    )
    return rows


def open_v2(v2_dir, dry_run):
    journal_path, search_path = v2_dir / "journal.db", v2_dir / "search.db"
    if dry_run:
        # Work on in-memory copies so a dry run writes nothing at all.
        journal, search = sqlite3.connect(":memory:"), sqlite3.connect(":memory:")
        for path, mem in ((journal_path, journal), (search_path, search)):
            if path.exists():
                src = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
                src.backup(mem)
                src.close()
    else:
        v2_dir.mkdir(parents=True, exist_ok=True)
        (v2_dir / "blobs").mkdir(exist_ok=True)
        journal, search = sqlite3.connect(journal_path), sqlite3.connect(search_path)
        journal.executescript(
            "PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;PRAGMA busy_timeout=10000;"
        )
        search.executescript(
            "PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL;PRAGMA busy_timeout=10000;"
        )
    for con in (journal, search):
        con.isolation_level = None
    version = journal.execute("PRAGMA user_version").fetchone()[0]
    tables = journal.execute(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table'"
    ).fetchone()[0]
    if tables and version != 1:
        raise SystemExit(f"{journal_path}: unsupported journal user_version {version}")
    journal.executescript(JOURNAL_SCHEMA)
    journal.execute("PRAGMA foreign_keys=ON")
    search.executescript(SEARCH_SCHEMA)
    return journal, search


def migrate(args):
    if args.v1_db:
        sessions, payload, v1 = read_v1_db(args.v1_db)
    else:
        sessions, payload, v1 = read_v1_jsonl(args.v1_jsonl)
    v2_dir = Path(args.v2_dir)
    journal, search = open_v2(v2_dir, args.dry_run)
    m = Migrator(journal, v2_dir / "blobs", write_files=not args.dry_run)
    journal.execute("BEGIN IMMEDIATE")
    try:
        m.migrate(sessions, payload)
        violations = journal.execute("PRAGMA foreign_key_check").fetchall()
        if violations:
            raise RuntimeError(f"foreign key violations: {violations[:5]}")
        journal.execute("ROLLBACK" if args.dry_run else "COMMIT")
    except BaseException:
        journal.execute("ROLLBACK")
        raise
    search.execute("BEGIN IMMEDIATE")
    try:
        m.stats["fts_rows_indexed"] = index_search(journal, search)
        search.execute("ROLLBACK" if args.dry_run else "COMMIT")
    except BaseException:
        search.execute("ROLLBACK")
        raise
    m.stats["integrity_check"] = journal.execute("PRAGMA quick_check").fetchone()[0]
    journal.close()
    search.close()
    if v1 is not None:
        v1.close()
    return dict(
        mode="dry-run" if args.dry_run else "migrate", v2_dir=str(v2_dir), **m.stats
    )


# ---- verification -----------------------------------------------------------------------


def schema_sql(con):
    return dict(
        con.execute(
            "SELECT name, sql FROM sqlite_master WHERE sql IS NOT NULL"
            " AND name NOT LIKE 'sqlite_%'"
        )
    )


def expected_schema(script):
    mem = sqlite3.connect(":memory:")
    mem.executescript(script)
    return schema_sql(mem)


def verify_sqlite(v2_dir, sessions=None):
    journal = sqlite3.connect(f"file:{v2_dir / 'journal.db'}?mode=ro", uri=True)
    search = sqlite3.connect(f"file:{v2_dir / 'search.db'}?mode=ro", uri=True)
    problems = []
    for name, con, script in (
        ("journal.db", journal, JOURNAL_SCHEMA),
        ("search.db", search, SEARCH_SCHEMA),
    ):
        actual = schema_sql(con)
        for obj, sql in expected_schema(script).items():
            if actual.get(obj) != sql:
                problems.append(f"{name}: {obj} schema differs from borg_store.c")
        check = con.execute("PRAGMA integrity_check").fetchone()[0]
        if check != "ok":
            problems.append(f"{name}: integrity_check {check}")
    if journal.execute("PRAGMA user_version").fetchone()[0] != 1:
        problems.append("journal.db: user_version != 1")
    if journal.execute("PRAGMA foreign_key_check").fetchall():
        problems.append("journal.db: foreign key violations")
    for sid, head, n, top in journal.execute(
        "SELECT s.session_id, s.head_seq, COUNT(e.seq), COALESCE(MAX(e.seq),0) FROM sessions s"
        " LEFT JOIN events e USING(session_id) GROUP BY s.session_id"
    ):
        if not head == n == top:
            problems.append(
                f"session {sid}: head_seq {head} but {n} events (max seq {top})"
            )
    text_events = journal.execute(
        "SELECT COUNT(*) FROM events WHERE kind BETWEEN 1 AND 15"
    ).fetchone()[0]
    fts_rows = search.execute("SELECT COUNT(*) FROM fts_messages").fetchone()[0]
    if fts_rows != text_events:
        problems.append(
            f"search.db: {fts_rows} indexed rows for {text_events} text events"
        )
    for sha, codec in journal.execute("SELECT sha256, codec FROM blobs"):
        if not (
            v2_dir
            / "blobs"
            / sha[:2]
            / f"{sha}.{'zst' if codec == CODEC_ZSTD else 'raw'}"
        ).is_file():
            problems.append(f"blob {sha} missing from blobs/")
    if sessions is not None:
        keys = {
            k
            for (k,) in journal.execute(
                "SELECT idempotency_key FROM commands WHERE idempotency_key LIKE ?",
                (KEY_PREFIX + "%",),
            )
        }
        missing = sum(
            1
            for s in sessions
            for eid, _, e in s.events
            if (e.get("kind") or {}).get("type") not in LIVE_DELTAS
            and f"{KEY_PREFIX}{s.id}:{eid}" not in keys
        )
        absent = [
            s.id
            for s in sessions
            if not journal.execute(
                "SELECT 1 FROM sessions WHERE session_id=?", (s.id,)
            ).fetchone()
        ]
        if missing or absent:
            problems.append(
                f"v1 source not fully migrated: {len(absent)} sessions, {missing} events missing"
            )
    counts = {
        "sessions": journal.execute("SELECT COUNT(*) FROM sessions").fetchone()[0],
        "events": journal.execute("SELECT COUNT(*) FROM events").fetchone()[0],
        "text_events": text_events,
        "fts_rows": fts_rows,
        "blobs": journal.execute("SELECT COUNT(*) FROM blobs").fetchone()[0],
    }
    journal.close()
    search.close()
    return counts, problems


def find_store_library():
    for candidate in (
        os.environ.get("BORG_STORE_LIB"),
        REPO / "native/dist/lib/libborg_store.so",
        REPO / "native/borg_store/build/libborg_store.so",
    ):
        if candidate and Path(candidate).is_file():
            return Path(candidate)
    return None


class Records:
    """Decoder for the borg_store.h record encoding."""

    def __init__(self, buf, n):
        self.b, self.p, self.end = buf, 0, n

    def __iter__(self):
        while self.p < self.end:
            size = self.u(4)
            start = self.p
            yield self
            self.p = start + size

    def u(self, n, signed=False):
        v = int.from_bytes(self.b[self.p : self.p + n], "little", signed=signed)
        self.p += n
        return v

    def bytes(self):
        n = self.u(4)
        if n == 0xFFFFFFFF:
            return None
        v = bytes(self.b[self.p : self.p + n])
        self.p += n
        return v

    def str(self):
        v = self.bytes()
        return None if v is None else v.decode()


class Store:
    OK, OK_MORE, TOO_SMALL = 0, 1, -8

    def __init__(self, lib_path, v2_dir):
        lib = self.lib = ctypes.CDLL(str(lib_path))
        lib.borg_store_strerror.restype = ctypes.c_char_p
        lib.borg_store_close.restype = None
        self.st = ctypes.c_void_p()
        d = Path(v2_dir)
        self.call(
            "open",
            str(d / "journal.db").encode(),
            str(d / "search.db").encode(),
            str(d / "blobs").encode(),
            2,
            ctypes.byref(self.st),
        )

    def call(self, name, *args, ok=(0,)):
        rc = getattr(self.lib, f"borg_store_{name}")(*args)
        if rc not in ok:
            raise RuntimeError(
                f"borg_store_{name}: {self.lib.borg_store_strerror(rc).decode()} ({rc})"
            )
        return rc

    def paged(self, name, *args):
        cap = 1 << 16
        while True:
            buf, n, count = (
                (ctypes.c_uint8 * cap)(),
                ctypes.c_size_t(),
                ctypes.c_uint32(),
            )
            rc = self.call(
                name,
                self.st,
                *args,
                buf,
                ctypes.c_size_t(cap),
                ctypes.byref(n),
                ctypes.byref(count),
                ok=(self.OK, self.OK_MORE, self.TOO_SMALL),
            )
            if rc != self.TOO_SMALL:
                return rc, Records(bytes(buf), n.value)
            cap = max(cap * 2, n.value)

    def sessions(self):
        out, after = [], 0
        while True:
            rc, recs = self.paged(
                "list_sessions", ctypes.c_uint64(after), ctypes.c_uint32(1000)
            )
            for r in recs:
                s = {
                    "session_id": r.str(),
                    "parent": r.str(),
                    "team_path": r.str(),
                    "cwd": r.str(),
                    "provider": r.str(),
                    "model": r.str(),
                    "phase": r.str(),
                    "head_seq": r.u(8),
                    "catalog_seq": r.u(8),
                    "snapshot_seq": r.u(8),
                    "title": r.str(),
                }
                out.append(s)
                after = s["catalog_seq"]
            if rc != self.OK_MORE:
                return out

    def events(self, sid):
        out, after = [], 0
        while True:
            rc, recs = self.paged(
                "read_events",
                sid.encode(),
                ctypes.c_uint64(after),
                ctypes.c_uint32(1000),
                ctypes.c_uint32(0),
            )
            for r in recs:
                e = {
                    "seq": r.u(8),
                    "kind": r.u(4),
                    "created_ms": r.u(8, True),
                    "turn_id": r.str(),
                    "payload": r.bytes(),
                }
                out.append(e)
                after = e["seq"]
            if rc != self.OK_MORE:
                return out

    def search(self, query, limit=50):
        _, recs = self.paged("search", query.encode(), None, ctypes.c_uint32(limit))
        return [{"session_id": r.str(), "seq": r.u(8), "kind": r.u(4)} for r in recs]

    def blob(self, sha):
        n = ctypes.c_size_t()
        rc = self.call(
            "get_blob",
            self.st,
            sha.encode(),
            None,
            ctypes.c_size_t(0),
            ctypes.byref(n),
            ok=(self.OK, self.TOO_SMALL),
        )
        buf = (ctypes.c_uint8 * max(n.value, 1))()
        if rc == self.TOO_SMALL:
            self.call(
                "get_blob",
                self.st,
                sha.encode(),
                buf,
                ctypes.c_size_t(n.value),
                ctypes.byref(n),
            )
        return bytes(buf)[: n.value]

    def fts_rows_indexed(self):
        stats = (ctypes.c_uint64 * 9)()
        self.call("stats", self.st, ctypes.byref(stats))
        return stats[6]

    def close(self):
        self.lib.borg_store_close(self.st)


def verify_engine(lib_path, v2_dir):
    """Opens the store with the C engine and reads every session, event, blob and a search hit."""
    journal = sqlite3.connect(f"file:{v2_dir / 'journal.db'}?mode=ro", uri=True)
    shas = [sha for (sha,) in journal.execute("SELECT sha256 FROM blobs")]
    sample = journal.execute(
        "SELECT session_id, seq, payload FROM events WHERE kind BETWEEN 1 AND 15"
        " ORDER BY session_id, seq LIMIT 1"
    ).fetchone()
    expected = dict(journal.execute("SELECT session_id, head_seq FROM sessions"))
    journal.close()
    problems = []
    store = Store(lib_path, v2_dir)
    try:
        sessions = store.sessions()
        if {s["session_id"]: s["head_seq"] for s in sessions} != expected:
            problems.append("engine list_sessions disagrees with journal.db")
        events = 0
        for s in sessions:
            evs = store.events(s["session_id"])
            events += len(evs)
            if [e["seq"] for e in evs] != list(range(1, s["head_seq"] + 1)):
                problems.append(
                    f"engine read_events: session {s['session_id']} is not contiguous"
                )
        for sha in shas:
            if hashlib.sha256(store.blob(sha)).hexdigest() != sha:
                problems.append(f"engine get_blob {sha} failed verification")
        store.call("search_wait", store.st, ctypes.c_uint32(10000))
        reindexed = store.fts_rows_indexed()
        if reindexed:
            problems.append(
                f"engine FTS tailer had to index {reindexed} rows the migration missed"
            )
        hits = 0
        if sample:
            word = max(
                re.findall(r"\w+", bytes(sample[2]).decode("utf-8", "replace")) or [""],
                key=len,
            )
            if word:
                found = store.search('"' + word + '"', limit=1000)
                hits = len(found)
                if not any(
                    h["session_id"] == sample[0] and h["seq"] == sample[1]
                    for h in found
                ):
                    problems.append(
                        f"engine search for {word!r} missed {sample[0]}#{sample[1]}"
                    )
    finally:
        store.close()
    return {
        "library": str(lib_path),
        "sessions": len(sessions),
        "events": events,
        "blobs": len(shas),
        "search_hits": hits,
    }, problems


def verify(args, sessions=None):
    v2_dir = Path(args.v2_dir)
    if not (v2_dir / "journal.db").is_file():
        raise SystemExit(f"{v2_dir}: no journal.db to verify")
    counts, problems = verify_sqlite(v2_dir, sessions)
    result = {"sqlite": counts}
    lib = find_store_library()
    if lib is None:
        result["engine"] = (
            "skipped: libborg_store.so not built (native/borg_store/build.sh)"
        )
    elif not problems:
        result["engine"], engine_problems = verify_engine(lib, v2_dir)
        problems += engine_problems
    result["ok"] = not problems
    result["problems"] = problems
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    source = parser.add_mutually_exclusive_group()
    source.add_argument(
        "--v1-db", help="Borg v1 SQLite session journal (opened read-only)"
    )
    source.add_argument(
        "--v1-jsonl",
        help="v1 <session_id>.jsonl journal export, or a directory of them",
    )
    parser.add_argument(
        "--v2-dir",
        required=True,
        help="Borg 2.0 store directory (journal.db, search.db, blobs/)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="migrate into memory and report, writing nothing",
    )
    parser.add_argument(
        "--verify",
        action="store_true",
        help="check the v2 store with SQLite assertions and the libborg_store.so engine",
    )
    args = parser.parse_args(argv)
    if not (args.v1_db or args.v1_jsonl or args.verify):
        parser.error("give --v1-db or --v1-jsonl to migrate, and/or --verify")
    summary = {}
    if args.v1_db or args.v1_jsonl:
        summary = migrate(args)
    if args.verify and not args.dry_run:
        sources = None
        if args.v1_db:
            sources, _, con = read_v1_db(args.v1_db)
            con.close()
        elif args.v1_jsonl:
            sources = read_v1_jsonl(args.v1_jsonl)[0]
        summary["verify"] = verify(args, sources)
    print(json.dumps(summary, indent=2))
    ok = summary.get("integrity_check", "ok") == "ok" and summary.get("verify", {}).get(
        "ok", True
    )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
