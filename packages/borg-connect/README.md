# Borg Connect v1 directory

Optional account directory and browser approval site. Python 3.10+ standard library
with SQLite 3.24+; no public endpoint or dependency on a running relay. Run on a
single machine with a durable private **local** database. This is a trusted service
for membership, keys and approval policy. It sees labels, public keys, IDs and
pairing metadata, but never needs passwords, pairing secrets or chat contents.
Grant boxes are opaque to it.

## Trust model

1. A device requests a short code. Open `/connect/activate?code=USERCODE` on the
   configured HTTPS origin. Authenticate at your identity provider, not in Borg.
   Compare the code and details on your own device. GET never links a device;
   the explicit POST needs the same account, a fresh CSRF proof and exact Origin.
2. The first confirmed computer is trusted. A phone, even the first device,
   **never** bootstraps trust. Additional computers and all phones need a
   trusted computer to match and approve that specific code. Reject unknown
   devices with `revoke`. A pending device cannot approve anything.
3. Linking a computer opts it into accepting approved phones. **One trusted
   computer's approval grants a phone access to every trusted opted-in computer
   on the account**, including ones added later. Approving a computer gives it
   that same authority. Keep another trusted computer before logging out or
   revoking the last one: after the first host token is issued, there is no automatic
   re-bootstrap or IdP-only recovery.
4. Logout invalidates the device token. Revocation cancels outstanding requests
   immediately; it cannot erase a box already received. Hosts must process
   `inbox.revoked` and remove local access. Offline hosts learn on reconnect.

## Deployment example

Use one fixed origin, lowercase, no path or `:443`, e.g. `https://connect.example.com`.
Run as its own unprivileged user under a supervisor. Keep its database directory mode
0700; only the service and the TLS proxy should have access to its socket.
For example, with Gunicorn available, from `packages/borg-connect`:

```sh
gunicorn --workers 2 --threads 24 --timeout 75 --bind unix:/run/borg-connect/directory.sock --umask 007 \
  'borg_connect:create_app("/var/lib/borg-connect/directory.sqlite", "https://connect.example.com", long_polls=16)'
```

The host uses `Prefer: wait=45` for an idle inbox. Keep proxy timeouts above 60 s and `long_polls` below available threads per worker. The default (`0`), a synchronous worker or a full pool falls back to periodic short checks.

**Do not expose WSGI directly.** It trusts the proxy for HTTPS, IP and identity.
Use a dedicated origin (no untrusted apps or scripts). An optional WSS relay at
`wss://connect.example.com` uses the same authority, including any nondefault
port, but a separate upstream, lifecycle, user and state. Route only the
`/connect/` paths below to this app. Keep relay routes such as `/ws/` separate;
never send the identity cookie, subject or directory token to the relay.

Example nginx TLS edge with `auth_request` and a private OIDC gateway using
OAuth2 Proxy-style endpoints. Configure that gateway with one fixed issuer and
client, authorization code flow, verified issuer/audience/signatures, state and
nonce, a fixed HTTPS callback `/oauth2/callback`, secure HttpOnly SameSite=Lax
host-only cookies and a same-origin return allowlist. On `/oauth2/auth` require
**401** for an invalid session or **2xx with `X-Auth-Request-User` set solely to
the verified opaque `sub`** (ASCII, no spaces or commas, max 255 bytes). Check the
actual claim mapping, not just the header name: never use email, username or an
unverified client header. Do not change issuer or reuse subjects with this DB.

```nginx
# Inside http {}. Adapt names, paths, TLS certificates and OIDC gateway.
upstream directory { server unix:/run/borg-connect/directory.sock; }
upstream oidc { server unix:/run/oidc/gateway.sock; }
limit_req_zone $binary_remote_addr zone=connect:1m rate=20r/s;
server {
    listen 443 ssl;
    server_name connect.example.com;
    ssl_certificate /etc/tls/connect.fullchain.pem;
    ssl_certificate_key /etc/tls/connect.key;
    ssl_protocols TLSv1.2 TLSv1.3;
    add_header Strict-Transport-Security "max-age=31536000" always;
    access_log off;
    error_log /dev/null;
    client_max_body_size 20k;
    client_body_buffer_size 24k;
    limit_req_status 429;
    proxy_pass_request_headers off;
    proxy_next_upstream off;
    proxy_cache off;

    location = /_auth {
        internal;
        proxy_pass_request_body off;
        proxy_set_header Content-Length "";
        proxy_set_header Host connect.example.com;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header Cookie $http_cookie;
        proxy_pass http://oidc/oauth2/auth;
    }
    location ^~ /oauth2/ {
        proxy_set_header Host connect.example.com;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header Cookie $http_cookie;
        proxy_set_header X-Auth-Request-Redirect https://connect.example.com$request_uri;
        proxy_pass http://oidc;
    }
    location = /connect/activate {
        limit_req zone=connect burst=30 nodelay;
        auth_request /_auth;
        auth_request_set $sub $upstream_http_x_auth_request_user;
        error_page 401 = /oauth2/start;
        proxy_set_header X-Borg-Subject $sub;
        proxy_set_header X-Borg-IP $remote_addr;
        proxy_set_header Host $http_host;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header Content-Type $content_type;
        proxy_set_header Origin $http_origin;
        proxy_pass http://directory;
    }
    location = /connect/v1 { return 404; }
    location ^~ /connect/v1/ {
        limit_req zone=connect burst=30 nodelay;
        proxy_set_header X-Borg-IP $remote_addr;
        proxy_set_header Host $http_host;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header Content-Type $content_type;
        proxy_set_header Authorization $http_authorization;
        proxy_set_header Prefer $http_prefer;
        proxy_read_timeout 75s;
        proxy_pass http://directory;
    }
    location / { return 404; }
}
```

No port-80 or trailing-slash redirect for native calls. Disable request logs or
redact at **every hop**, including gateway, debug/error capture and tracing:
no query strings (even approval codes), auth headers, cookies, request or
response bodies. Keep TLS and proxy scheme checks enabled. Ensure the edge
**replaces**, never appends, trusted headers; test a signed-out browser and a
native call without a token before enabling real accounts.

## API and operations

Native HTTPS `POST /connect/v1/<action>` takes one JSON object (`application/json`,
Content-Length, 20 KiB max); success `200 {"ok":true,...}`, client failure
`4xx {"ok":false,"error":"..."}`. Only `start` and `poll` are unauthenticated;
otherwise send `Authorization: Bearer <token>`. No browser cookies or redirects.
IDs are 32 lowercase hex characters; keys, device codes and tokens 64. Times
are Unix milliseconds. `id` is the enrollment ID, **not** `host_id`.

- `start {kind,label,host_id|public_key}` → `device_code,user_code,expires_ms`.
  Use `host` with a host ID or `phone` with its public key. Printable labels,
  1–64 UTF-8 bytes. `poll {device_code}` → `pending:true`, then once only
  `token,id,approved`. Collect within ten minutes. Keep tokens in secure storage.
- `list {}` → `id,approved,devices`. Pending sees only itself; approved phones
  see trusted hosts; only trusted hosts see phone keys and pending peers.
  Trusted host: `approve {id,user_code}` or `revoke {id}`. Any device: `logout {}`.
- Approved phone: `request {id}` → `request_id,expires_ms` for a trusted host.
  Repeating reuses the active request (120 seconds, even after delivery).
  `receive {request_id}` → `pending:true` or one-shot `box`.
- Trusted host: `inbox {}` → `requests,revoked`. Respond with
  `deliver {request_id,box}` once (nonempty lowercase hex, ≤16,384 characters).
  Acknowledge **after removing access** with `inbox {ack:[phone IDs...]}`;
  unacknowledged revocations repeat in batches of 64, scoped to previous grants.

Limits per source IP per minute: 20 starts, 300 polls, 60 browser requests
(also 30 per subject), 600 other calls. Back off on 429. At most 2,048 uncollected
enrollments globally and 64 devices per account. Workers serialize via SQLite;
expired codes and boxes are invalid at deadline and purged on the next request.
Protect DB files and backups (restoring old state can revive revoked tokens).
Use a synchronized clock. Test locally without a proxy or listener:

```sh
cd packages/borg-connect
python3 -m unittest -v
```

The local-only `wsgiref` test fixture supplies fake proxy assertions and uses
temporary databases. Never deploy a test server or fake identity middleware.
