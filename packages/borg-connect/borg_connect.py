"""Borg Connect v1 directory. Mount only behind the trusted proxy (see README)."""

import hashlib
import html
import json
import re
import secrets
import sqlite3
import threading
import time
from contextlib import closing
from http import HTTPStatus
from urllib.parse import parse_qsl, urlsplit


SCHEMA = """
CREATE TABLE IF NOT EXISTS bootstrapped(subject BLOB PRIMARY KEY);
CREATE TABLE IF NOT EXISTS devices(
    id TEXT PRIMARY KEY, kind TEXT NOT NULL, label TEXT NOT NULL,
    host_id TEXT, public_key TEXT, user_code TEXT NOT NULL UNIQUE,
    device_hash BLOB UNIQUE, expires_ms INTEGER, csrf_hash BLOB,
    subject BLOB, approved INTEGER NOT NULL DEFAULT 0, token_hash BLOB UNIQUE
);
CREATE UNIQUE INDEX IF NOT EXISTS claimed ON devices(host_id) WHERE subject IS NOT NULL;
CREATE INDEX IF NOT EXISTS account ON devices(subject);
CREATE INDEX IF NOT EXISTS deadline ON devices(expires_ms);
CREATE TABLE IF NOT EXISTS requests(
    request_id TEXT PRIMARY KEY, expires_ms INTEGER NOT NULL, box TEXT,
    host TEXT REFERENCES devices ON DELETE CASCADE,
    phone TEXT REFERENCES devices ON DELETE CASCADE, UNIQUE(host, phone)
);
CREATE INDEX IF NOT EXISTS expiry ON requests(expires_ms);
-- Phone IDs outlive phone deletion until their respective hosts acknowledge revocation.
CREATE TABLE IF NOT EXISTS grants(
    host TEXT REFERENCES devices ON DELETE CASCADE, phone TEXT, PRIMARY KEY(host, phone)
);
CREATE TABLE IF NOT EXISTS rates(bucket BLOB PRIMARY KEY, until_ms INTEGER, hits INTEGER);
"""

ID = r"[0-9a-f]{32}"
SECRET = r"[0-9a-f]{64}"
CODE = r"[A-Z0-9]{8}"


class Reject(Exception):
    pass


def require(condition, status=400, message="invalid request"):
    if not condition:
        raise Reject(status, message)


def digest(text):
    return hashlib.sha256(text.encode()).digest()


def limit(db, now, key, maximum):
    bucket = digest(key)
    db.execute("""INSERT INTO rates VALUES (?, ?, 1)
                  ON CONFLICT(bucket) DO UPDATE SET hits=hits+1""", (bucket, now + 60_000))
    hits = db.execute("SELECT hits FROM rates WHERE bucket=?", (bucket,)).fetchone()[0]
    require(hits <= maximum, 429, "rate limited")


def start(db, data, now):
    kind, label = data.get("kind"), data.get("label")
    require(kind in ("phone", "host"))
    field = "public_key" if kind == "phone" else "host_id"
    require(data.keys() == {"kind", "label", field})
    require(re.fullmatch(SECRET if kind == "phone" else ID, data[field]))
    require(label.isprintable() and label.strip() and len(label.encode()) <= 64)
    require(db.execute("SELECT count(*) FROM devices WHERE expires_ms IS NOT NULL").fetchone()[0]
            < 2048, 429, "too many enrollments")
    device = secrets.token_hex(32)
    code = "".join(secrets.choice("ABCDEFGHJKLMNPQRSTUVWXYZ23456789") for _ in range(8))
    expires = now + 600_000
    db.execute("""INSERT INTO devices(id,kind,label,host_id,public_key,user_code,device_hash,expires_ms)
                  VALUES (?,?,?,?,?,?,?,?)""", (secrets.token_hex(16), kind, label, data.get("host_id"),
                                               data.get("public_key"), code, digest(device), expires))
    return dict(device_code=device, user_code=code, expires_ms=expires)


def poll(db, data):
    require(data.keys() == {"device_code"} and re.fullmatch(SECRET, data["device_code"]))
    row = db.execute("SELECT * FROM devices WHERE device_hash=?", (digest(data["device_code"]),)).fetchone()
    require(row, 404, "invalid enrollment")
    if row["subject"] is None:
        return dict(pending=True)
    token = secrets.token_hex(32)
    db.execute("UPDATE devices SET device_hash=NULL, expires_ms=NULL, token_hash=? WHERE id=?",
               (digest(token), row["id"]))
    if row["approved"]:
        db.execute("INSERT INTO bootstrapped VALUES (?)", (row["subject"],))
    return dict(token=token, id=row["id"], approved=bool(row["approved"]))


PAGE = """<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Borg Connect</title>
<style>
body {max-width: 32rem; margin: 3rem auto; padding: 0 1.25rem; font: 1.05rem/1.5 system-ui;
      color: #172828; background: #f7faf8; overflow-wrap: anywhere}
code {font-size: 1rem} strong {font: bold 1.8rem monospace; letter-spacing: .12em}
button {font: inherit; background: #00564a; color: white; padding: .8rem 1rem; border: 0;
        border-radius: .4rem; cursor: pointer}
</style><main><h1>Borg Connect</h1>"""


def activate(db, subject, code, csrf):
    row = db.execute("SELECT * FROM devices WHERE user_code=? AND subject IS NULL", (code,)).fetchone()
    require(row, 404, "invalid enrollment")
    host = row["kind"] == "host"
    if csrf is None:
        csrf = secrets.token_hex(32)
        db.execute("UPDATE devices SET csrf_hash=? WHERE id=?", (digest(csrf + subject), row["id"]))
        consent = ("The first computer is trusted immediately. Additional computers need approval "
                   "from a trusted computer. By linking, you opt this computer into accepting "
                   "phones approved by any trusted computer on this account." if host else
                   "This phone needs separate approval from a trusted computer.")
        return PAGE + f"""
<h2>Link this {'computer' if host else 'phone'}?</h2>
<p><bdi>{html.escape(row['label'])}</bdi><br>
{'Host ID' if host else 'Public key'}: <code>{row['host_id'] or row['public_key']}</code></p>
<p><strong>{code}</strong></p>
<p>Only continue if you started this on your own device and its code matches.
Never link a device at someone else's request.</p>
<p>{consent} Approving a phone grants it access to <b>all trusted, opted-in computers</b>
on this account, including future ones.</p>
<form method="post" action="/connect/activate">
<input type="hidden" name="code" value="{code}">
<input type="hidden" name="csrf" value="{csrf}">
<button>Link my {'computer and opt in' if host else 'phone'}</button></form></main></html>"""

    require(secrets.compare_digest(row["csrf_hash"] or b"", digest(csrf + subject)), 403, "invalid proof")
    account = digest(subject)
    count = db.execute("SELECT count(*) FROM devices WHERE subject=?", (account,)).fetchone()[0]
    require(count < 64, 409, "account full")
    first = False
    if host:
        claimed = db.execute("SELECT 1 FROM devices WHERE host_id=? AND subject IS NOT NULL",
                             (row["host_id"],)).fetchone()
        require(not claimed, 409, "cannot link computer")
        # Reserve first trust at confirmation. Commit it permanently only on token pickup.
        first = not db.execute("""SELECT 1 FROM bootstrapped WHERE subject=? UNION ALL
                                  SELECT 1 FROM devices WHERE subject=? AND approved=1 AND kind='host'""",
                               (account, account)).fetchone()
    db.execute("UPDATE devices SET subject=?, approved=?, csrf_hash=NULL WHERE id=?",
               (account, first, row["id"]))
    message = ("First computer trusted." if first else
               "Ask a trusted computer to approve this code before the device can connect.")
    return PAGE + f"<h2>Confirmed</h2><p>{message}</p><p>Return to your device.</p></main></html>"


def devices(db, me):
    visible = [me]
    if me["approved"]:
        visible = db.execute("""SELECT * FROM devices WHERE subject=? AND token_hash IS NOT NULL
                                AND (?='host' OR (approved=1 AND kind='host'))""",
                             (me["subject"], me["kind"]))
    rows = []
    for row in visible:
        fields = {k: row[k] for k in ("id", "kind", "label", "user_code")}
        if row["host_id"]:
            fields["host_id"] = row["host_id"]
        elif me["kind"] == "host" and me["approved"]:
            fields["public_key"] = row["public_key"]
        rows.append(dict(fields, approved=bool(row["approved"])))
    return dict(id=me["id"], approved=bool(me["approved"]), devices=rows)


def inbox(db, host, ack):
    require(isinstance(ack, list) and len(ack) <= 64
            and all(isinstance(i, str) and re.fullmatch(ID, i) for i in ack))
    db.executemany("""DELETE FROM grants WHERE host=? AND phone=?
                      AND NOT EXISTS (SELECT 1 FROM devices WHERE id=phone)""", [(host, i) for i in ack])
    revoked = db.execute("""SELECT phone FROM grants WHERE host=?
                            AND NOT EXISTS (SELECT 1 FROM devices WHERE id=phone)
                            ORDER BY rowid LIMIT 64""", (host,))
    rows = db.execute("""SELECT request_id,id,public_key,label,r.expires_ms FROM requests r
                         JOIN devices ON phone=id WHERE host=? AND box IS NULL""", (host,))
    return dict(requests=[dict(row) for row in rows], revoked=[row[0] for row in revoked])


def api(db, action, data, auth, now):
    if action == "start":
        return start(db, data, now)
    if action == "poll":
        return poll(db, data)

    require(re.fullmatch("Bearer " + SECRET, auth), 401, "unauthorized")
    me = db.execute("SELECT * FROM devices WHERE token_hash=?", (digest(auth[7:]),)).fetchone()
    require(me, 401, "unauthorized")
    uid = me["id"]
    if action == "list":
        require(not data)
        return devices(db, me)
    if action == "logout":
        require(not data)
        db.execute("DELETE FROM devices WHERE id=?", (uid,))
        return {}

    role = "phone" if action in ("request", "receive") else "host"
    require(me["approved"] and me["kind"] == role, 403, "not approved for action")
    if action == "inbox":
        require(data.keys() <= {"ack"})
        return inbox(db, uid, data.get("ack", []))
    if action in ("approve", "revoke", "request"):
        require(data.keys() == ({"id", "user_code"} if action == "approve" else {"id"}))
        require(re.fullmatch(ID, data["id"]))
        peer = db.execute("""SELECT * FROM devices WHERE subject=? AND id=? AND token_hash IS NOT NULL""",
                          (me["subject"], data["id"])).fetchone()
        require(peer, 404, "unknown device")
        target = peer["id"]
        if action == "approve":
            require(not peer["approved"] and peer["user_code"] == data["user_code"], 409, "cannot approve")
            db.execute("UPDATE devices SET approved=1 WHERE id=?", (target,))
            return {}
        if action == "revoke":
            db.execute("DELETE FROM devices WHERE id=?", (target,))
            return {}

        require(peer["approved"] and peer["kind"] == "host", 404, "unknown device")
        db.execute("""INSERT INTO requests(request_id,host,phone,expires_ms) VALUES (?,?,?,?)
                      ON CONFLICT(host,phone) DO NOTHING""", (secrets.token_hex(16), target, uid, now + 120_000))
        return dict(db.execute("SELECT request_id,expires_ms FROM requests WHERE host=? AND phone=?",
                               (target, uid)).fetchone())

    require(data.keys() == ({"request_id", "box"} if action == "deliver" else {"request_id"}))
    rid = data["request_id"]
    require(re.fullmatch(ID, rid))
    row = db.execute("SELECT * FROM requests WHERE request_id=?", (rid,)).fetchone()
    require(row and row[role] == uid, 404, "unknown request")
    if action == "deliver":
        box = data["box"]
        require(len(box) % 2 == 0 and re.fullmatch(r"[0-9a-f]{2,16384}", box))
        require(row["box"] is None, 409, "already delivered")
        db.execute("UPDATE requests SET box=? WHERE request_id=?", (box, rid))
        db.execute("INSERT OR IGNORE INTO grants VALUES (?,?)", (uid, row["phone"]))
        return {}
    if row["box"] is None:
        return dict(pending=True)
    db.execute("DELETE FROM requests WHERE request_id=?", (rid,))
    return dict(box=row["box"])


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs))
    return obj


def parse(env, origin):
    path, method = env["PATH_INFO"], env["REQUEST_METHOD"]
    require(env["wsgi.url_scheme"] == "https" and "https://" + env.get("HTTP_HOST", "") == origin,
            403, "wrong origin")
    browser = path == "/connect/activate"
    query = env.get("QUERY_STRING", "")
    if browser:
        subject = env.get("HTTP_X_BORG_SUBJECT", "")
        require(re.fullmatch(r"[!-~]{1,255}", subject) and "," not in subject,
                403, "sign in through the identity proxy")
        if method == "GET":
            require(re.fullmatch("code=" + CODE, query))
            return "activate", dict(code=query[5:], csrf=None)
        require(env.get("HTTP_ORIGIN") == origin, 403, "wrong origin")
    else:
        prefix = "/connect/v1/"
        action = path.removeprefix(prefix)
        require(path.startswith(prefix) and action in (
            "start", "poll", "list", "approve", "revoke", "logout", "request", "inbox", "deliver", "receive"
        ), 404, "unknown action")

    require(method == "POST", 405, "POST required")
    require(not query)
    mime = "application/x-www-form-urlencoded" if browser else "application/json"
    require(env.get("CONTENT_TYPE", "").split(";")[0].strip().lower() == mime, 415, "wrong content type")
    length = env.get("CONTENT_LENGTH", "")
    require(re.fullmatch(r"[0-9]{1,5}", length) and 0 < int(length) <= 20_480, 413, "invalid length")
    raw = env["wsgi.input"].read(int(length))
    require(len(raw) == int(length))
    body = raw.decode("utf-8")
    if browser:
        form = unique(parse_qsl(body, strict_parsing=True, keep_blank_values=True, max_num_fields=2))
        require(form.keys() == {"code", "csrf"} and re.fullmatch(CODE, form["code"])
                and re.fullmatch(SECRET, form["csrf"]))
        return "activate", form
    data = json.loads(body, object_pairs_hook=unique)
    require(isinstance(data, dict) and all(k == "ack" or isinstance(v, str) for k, v in data.items()))
    return action, data


def transact(db, env, action, data):
    # Serialize checks, expiry, token pickup and grant consumption across WSGI workers.
    db.row_factory = sqlite3.Row
    db.execute("PRAGMA foreign_keys=ON")
    db.execute("PRAGMA secure_delete=ON")
    db.execute("BEGIN IMMEDIATE")
    now = time.time_ns() // 1_000_000
    db.execute("DELETE FROM rates WHERE until_ms<=?", (now,))
    db.execute("DELETE FROM devices WHERE expires_ms<=?", (now,))
    db.execute("DELETE FROM requests WHERE expires_ms<=?", (now,))
    ip = env.get("HTTP_X_BORG_IP", env.get("REMOTE_ADDR", ""))
    group = action if action in ("start", "poll", "activate") else "api"
    limit(db, now, group + ":" + ip, {"start": 20, "activate": 60, "poll": 300}.get(group, 600))
    if action == "activate":
        subject = env["HTTP_X_BORG_SUBJECT"]
        limit(db, now, "subject:" + subject, 30)
        return activate(db, subject, **data)
    return api(db, action, data, env.get("HTTP_AUTHORIZATION", ""), now)


def create_app(database, origin, long_polls=0):
    """Use one private local SQLite file and a fixed public HTTPS origin."""
    pattern = r"https://(?:[a-z0-9.-]+|\[[0-9a-f:.]+\])(?::[1-9][0-9]{0,4})?"
    if not re.fullmatch(pattern, origin) or urlsplit(origin).port == 443:
        raise ValueError("expected canonical https://host[:port] (omit :443)")
    with closing(sqlite3.connect(database)) as db:
        db.executescript(SCHEMA)

    # Reserve worker threads for ordinary requests. The wait is optional and
    # outside the write transaction so different WSGI processes can signal it.
    slots = threading.BoundedSemaphore(long_polls)

    def wait_inbox(db, auth, result):
        deadline = time.monotonic() + 45
        try:
            while not result["requests"] and not result["revoked"] and time.monotonic() < deadline:
                time.sleep(0.5)
                with db:
                    result = api(db, "inbox", {}, auth, time.time_ns() // 1_000_000)
            result["waited"] = True
            return result
        finally:
            slots.release()

    def application(env, respond):
        status = 200
        try:
            action, data = parse(env, origin)
            with closing(sqlite3.connect(database)) as db, db:
                try:
                    result = transact(db, env, action, data)
                    db.commit()
                    if (action == "inbox" and not result["requests"] and not result["revoked"]
                            and env.get("HTTP_PREFER") == "wait=45" and env.get("wsgi.multithread")
                            and slots.acquire(blocking=False)):
                        result = wait_inbox(db, env["HTTP_AUTHORIZATION"], result)
                except Reject:
                    db.commit()  # Count denied calls too. Validation precedes mutations.
                    raise
            if isinstance(result, dict):
                result = dict(ok=True, **result)
        except Reject as exc:
            status, error = exc.args
            result = dict(ok=False, error=error)
        except (ValueError, RecursionError, OSError):
            status, result = 400, dict(ok=False, error="invalid request")
        except sqlite3.Error:
            status, result = 503, dict(ok=False, error="directory unavailable")

        if status != 200 and env["PATH_INFO"] == "/connect/activate":
            result = (PAGE + "<h2>Could not link device</h2><p>" + html.escape(result["error"]) +
                      ".</p><p>Return to your device and restart enrollment.</p></main></html>")
        if isinstance(result, dict):
            mime = "application/json"
            result = json.dumps(result, separators=(",", ":"))
        else:
            mime = "text/html; charset=utf-8"
        body = result.encode()
        respond(f"{status} {HTTPStatus(status).phrase}", [
            ("Content-Type", mime), ("Content-Length", str(len(body))), ("Cache-Control", "no-store"),
            ("Referrer-Policy", "strict-origin"), ("X-Content-Type-Options", "nosniff"),
            ("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; "
                                        "base-uri 'none'; frame-ancestors 'none'; form-action 'self'"),
        ])
        return [body]

    return application
