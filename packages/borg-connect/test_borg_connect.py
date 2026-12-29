"""Local WSGI contract tests. Only this fixture stands in for the TLS/OIDC edge."""

import io
import json
import multiprocessing
import re
import tempfile
import unittest
from concurrent.futures import ProcessPoolExecutor
from urllib.parse import urlencode
from wsgiref.util import setup_testing_defaults

from borg_connect import create_app


ORIGIN = "https://directory.example:8443"


def call(database, action, actor=None, *, subject="alice", origin=ORIGIN, query="", **data):
    browser = action == "activate"
    body = (urlencode(data) if browser else json.dumps(data)).encode()
    env = dict(PATH_INFO="/connect/" + (action if browser else "v1/" + action),
               REQUEST_METHOD="GET" if query else "POST", QUERY_STRING=query,
               CONTENT_TYPE="application/x-www-form-urlencoded" if browser else "application/json",
               CONTENT_LENGTH=str(len(body)), HTTP_HOST=ORIGIN[8:], HTTP_ORIGIN=origin)
    setup_testing_defaults(env)
    env["wsgi.url_scheme"] = "https"
    env["wsgi.input"] = io.BytesIO(body)
    if browser:
        env["HTTP_X_BORG_SUBJECT"] = subject
    if actor:
        env["HTTP_AUTHORIZATION"] = "Bearer " + actor["token"]
    app = create_app(database, ORIGIN)
    response = []
    result = b"".join(app(env, lambda status, headers: response.append(int(status[:3]))))
    return response[0], result.decode() if browser else json.loads(result)


class DirectoryTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.db = tmp.name + "/directory.sqlite"

    def api(self, *args, status=200, **kwargs):
        code, result = call(self.db, *args, **kwargs)
        self.assertEqual(code, status)
        self.assertIs(result.pop("ok"), status == 200)
        return result

    def form(self, start, subject="alice"):
        code = start["user_code"]
        status, page = call(self.db, "activate", query="code=" + code, subject=subject)
        self.assertEqual(status, 200)
        return dict(code=code, csrf=re.search(r'name="csrf" value="([0-9a-f]{64})"', page)[1])

    def enroll(self, host=None, subject="alice", status=200):
        fields = dict(kind="host", host_id=host) if host else dict(kind="phone", public_key="f" * 64)
        start = self.api("start", label="Device", **fields)
        self.assertEqual(call(self.db, "activate", subject=subject, **self.form(start, subject))[0], status)
        if status == 200:
            return dict(self.api("poll", device_code=start["device_code"]), user_code=start["user_code"])

    def approve(self, host, peer, status=200):
        self.api("approve", host, id=peer["id"], user_code=peer["user_code"], status=status)

    def test_explicit_confirmation_and_one_token(self):
        start = self.api("start", kind="host", label="Work", host_id="1" * 32)
        self.assertEqual(call(self.db, "activate", query="code=" + start["user_code"], subject="")[0], 403)
        form = self.form(start)
        for invalid in [dict(origin="https://other.example"), dict(subject="bob"), dict(csrf="0" * 64)]:
            self.assertEqual(call(self.db, "activate", **(form | invalid))[0], 403)
        self.assertEqual(self.api("poll", device_code=start["device_code"]), dict(pending=True))
        self.assertEqual(call(self.db, "activate", **form)[0], 200)
        self.assertEqual(call(self.db, "activate", **form)[0], 404)
        host = self.race("poll", 404, device_code=start["device_code"])
        self.assertTrue(host["approved"])
        self.api("logout", host)
        self.assertFalse(self.enroll("2" * 32)["approved"])

    def test_roles_and_account_scope(self):
        phone = self.enroll()
        self.assertFalse(phone["approved"])
        host = self.enroll("1" * 32)
        other = self.enroll("2" * 32, "bob")
        self.enroll("1" * 32, "bob", status=409)
        pending = self.enroll("3" * 32)
        self.assertFalse(pending["approved"])
        self.approve(pending, pending, 403)
        self.approve(pending, phone, 403)
        self.approve(other, phone, 404)
        self.api("revoke", other, id=phone["id"], status=404)
        self.approve(host, phone | dict(user_code=pending["user_code"]), 409)
        self.api("request", phone, id=host["id"], status=403)
        rows = self.api("list", phone)["devices"]
        self.assertEqual([row["id"] for row in rows], [phone["id"]])
        self.assertNotIn("public_key", rows[0])
        self.approve(host, phone)
        self.assertEqual([row["id"] for row in self.api("list", phone)["devices"]], [host["id"]])
        self.api("request", phone, id=other["id"], status=404)
        self.approve(phone, pending, 403)
        self.api("revoke", host, id=pending["id"])
        self.api("list", pending, status=401)

    def race(self, action, failure, *args, **data):
        barrier = multiprocessing.Barrier(2, timeout=10)
        with ProcessPoolExecutor(2, initializer=barrier.wait) as workers:
            results = [workers.submit(call, self.db, action, *args, **data) for _ in range(2)]
            (ok, result), (denied, _) = sorted((r.result() for r in results), key=lambda r: r[0])
            self.assertEqual((ok, denied), (200, failure))
            return result

    def test_grant_scope_consumption_and_revocation(self):
        host, second = self.enroll("1" * 32), self.enroll("2" * 32)
        phone, other = self.enroll(), self.enroll()
        for peer in (second, phone, other):
            self.approve(host, peer)
        grant = self.api("request", phone, id=host["id"])
        self.assertEqual(grant, self.api("request", phone, id=host["id"]))
        self.assertEqual(self.api("inbox", host)["requests"],
                         [dict(grant, id=phone["id"], label="Device", public_key="f" * 64)])
        rid = grant["request_id"]
        self.assertEqual(self.api("receive", phone, request_id=rid), dict(pending=True))
        self.api("deliver", second, request_id=rid, box="ab", status=404)
        self.api("deliver", host, request_id=rid, box="ab" * 8193, status=400)
        self.race("deliver", 409, host, request_id=rid, box="ab")
        self.api("receive", other, request_id=rid, status=404)
        self.assertEqual(self.race("receive", 404, phone, request_id=rid)["box"], "ab")

        rid = self.api("request", phone, id=host["id"])["request_id"]
        self.api("deliver", host, request_id=rid, box="de")
        self.api("inbox", host, ack=[phone["id"]])  # Cannot acknowledge a live grant.
        self.api("revoke", second, id=phone["id"])
        self.api("receive", phone, request_id=rid, status=401)
        self.assertEqual(self.api("inbox", second)["revoked"], [])
        self.assertEqual(self.api("inbox", host)["revoked"], [phone["id"]])
        self.assertEqual(self.api("inbox", host, ack=[phone["id"]])["revoked"], [])
