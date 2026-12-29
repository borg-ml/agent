# Borg Connect and browser guests

There is no required hosted account. Run any of these on a TLS origin you control:

| Feature | What needs to run | Who gets access |
| --- | --- | --- |
| QR without an account | `borgd`; add `borg-relay` for access away from the LAN | One explicitly paired device and host |
| Signed-in computers | Relay, directory and trusted identity proxy | Approved phones on your account, on every computer you opt in |
| Browser link | Relay and static `/join/` site; no directory required | One browser, one chat, for a limited time |

Use the updated daemon, relay and client together. **The examples below are configuration examples, not a public Borg service.** Substitute your own dedicated domain. The computer holding the chat must stay awake and connected; a relay cannot run work on a sleeping laptop.

## Link your computers

Once the server below is running:

```sh
borg up --connect https://connect.example.com
borg remote devices
```

Open the printed URL, sign in, check the device and code, and explicitly confirm. `up` configures remote access, including the usual background service and keep-awake defaults; see `borg up --help` for alternatives. The first confirmed computer starts the trust chain. Link another computer the same way, then approve its matching code on an existing trusted computer.

On the phone, tap **Sign in**, paste the same HTTPS origin, follow the browser confirmation, and return to Borg. Check the phone's code yourself on the other screen before approving it:

```sh
borg remote approve CODE
borg remote devices
borg remote revoke ENROLLMENT_ID
```

**Approve only devices you control.** Approval is account-wide, including future opted-in computers. An approved phone can run chats and make approval decisions. An approved computer can authorize more devices. Sign-in by itself does not give a new phone permission. Choose a computer from the phone's list to pair it. Each host returns a short-lived encrypted pairing invitation for that phone, not a password. After pairing, Borg still authenticates the host and phone on the normal v2 connection, whether direct or relayed.

`revoke` takes the enrollment ID printed by `devices`, not a pairing code or the computer's host ID. Revocation is applied at the next successful host check. Hosts check before accepting linked devices after restart and stop accepting them if the directory cannot be verified for two minutes. This does not erase previously downloaded content. `borg remote logout` unlinks this computer and removes account-linked devices; it doesn't undo independent QR pairings or turn off Remote. **Keep a second trusted computer** before revoking or signing out the last one: there is no automatic password-only reset of trust.

For an independent pairing use `borg up --relay wss://connect.example.com:443` and scan or paste the ordinary pairing URI. LAN-only pairing also works without the service. See the [remote runbook](remote-unattended-runbook.md).

## Share a chat from the owning computer

```sh
borg share --list
borg share SESSION_ID                   # view only, 30 minutes
borg share SESSION_ID --chat --ttl 10   # a second person, ten minutes
borg share SESSION_ID --stop            # revoke all guests and unused links here
```

Send a **different** link privately to each person. Anyone who obtains a link can claim it first. `--json` also contains the secret URL, so keep it out of logs. Guests see recent visible chat text and live replies, not the list of sessions, hidden reasoning, tool cards, blobs or approval controls. Conversation text can itself contain private information. Guest names are self-chosen, not verified identities.

**Use `--chat` only with people you trust to direct your agent.** Prompts can consume model usage and cause file edits, commands or other actions under this session's existing permissions. This is not a sandbox. The host attributes each guest message, refuses attachments and rejects prompts while busy or awaiting an answer. Stopping sharing disconnects guests, but does not undo actions or cancel work already accepted.

Links expire after 1–1,440 minutes. Keep the tab open: network reconnects reuse its in-memory identity; closing or reloading it requires a fresh invitation. A daemon restart invalidates all invitations. The invitation is in the URL fragment and is removed on load. The JavaScript serving origin is trusted: don't add third-party scripts or analytics. This is a lightweight TypeScript client using the existing Borg SDK, not a desktop download.

## Operate your own endpoint

Start with a small always-on Linux server near the users, an ordinary DNS record, and one reverse proxy listening on HTTPS port 443. The directory uses **one local SQLite database**; avoid load-balancing independent copies. A named [Cloudflare Tunnel](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/) to an always-on server also works as an edge topology, not as the server itself. Allow [WebSocket upgrades](https://developers.cloudflare.com/network/websockets/), bypass caching and browser challenges for the native endpoints, and expect sockets to be interrupted during edge maintenance. The edge terminates TLS and must be trusted with HTTP credentials and the guest script. Neither DNS alone nor a Workers static site runs `borg-relay`.

1. Run the new `borg-relay` under an unprivileged service account, supervised:

   ```sh
   borg-relay --listen 127.0.0.1:8443 --no-tls
   ```

   Bind plaintext only to a protected loopback address behind the TLS proxy. The relay forwards encrypted messages, but sees connection metadata and volume. Do not record headers, query strings, cookies, invitation codes or request bodies. Keep the relay and directory processes separate. Push wakes are optional and require separately configured provider credentials.

2. For sign-in, follow the [directory and identity-proxy guide](../packages/borg-connect/README.md). Only `/connect/activate` goes through the interactive identity provider; API requests authenticate separately. The proxy must overwrite the authenticated subject using the stable verified issuer subject, never a caller-provided identity. Don't expose the private WSGI endpoint. A directory operator is trusted to enforce membership and supply public keys. Treat its database and backups as sensitive. The invitation is encrypted to the phone with OpenSSL HPKE; that does not make an untrusted directory safe. Use OpenSSL 3.5+ with HPKE support for native Connect builds.

3. For guests, build the matching assets from the same tag:

   ```sh
   cd packages/borg-client-ts
   bun install --frozen-lockfile
   bun run build:guest
   ```

   Copy **all** of `dist/join/` (including hashed JS chunks) to `/srv/borg/dist/join/`. Publish atomically and serve with correct MIME types. See the [Caddy static-site example](../packages/borg-client-ts/README.md). No directory or login is needed to join a chat.

4. Example additions inside the directory guide's nginx `server` with its header allowlist, HTTPS, no access logging and default deny. Ensure the `http` section loads `mime.types`. Use a proxy read timeout comfortably above the heartbeat. Never put a browser login challenge in front of this WebSocket route.

   ```nginx
   location ^~ /ws/ {
       proxy_pass_request_headers off;
       proxy_http_version 1.1;
       proxy_set_header Host $http_host;
       proxy_set_header Upgrade $http_upgrade;
       proxy_set_header Connection "upgrade";
       proxy_set_header Sec-WebSocket-Key $http_sec_websocket_key;
       proxy_set_header Sec-WebSocket-Version $http_sec_websocket_version;
       proxy_set_header Sec-WebSocket-Protocol $http_sec_websocket_protocol;
       proxy_set_header Authorization $http_authorization;
       proxy_set_header X-Borg-Host-Identity $http_x_borg_host_identity;
       proxy_set_header X-Borg-Pair-Ticket $http_x_borg_pair_ticket;
       proxy_read_timeout 5m;
       proxy_buffering off;
       proxy_pass http://127.0.0.1:8443;
   }
   location ^~ /join/ {
       root /srv/borg/dist;
       index index.html;
       gzip on;
       gzip_types text/css application/javascript text/javascript;
       add_header Strict-Transport-Security "max-age=31536000" always;
       add_header Cache-Control "no-store" always;
       add_header Content-Security-Policy "frame-ancestors 'none'" always;
       add_header Referrer-Policy "no-referrer" always;
       add_header X-Content-Type-Options "nosniff" always;
       add_header Cross-Origin-Opener-Policy "same-origin" always;
   }
   ```

   For optional `/push/wake`, forward only authenticated native POSTs with their authorization and content type to the configured relay. Do not forward identity-proxy cookies. Monitor aggregate connections, errors, disk space and egress. Before inviting others, verify enrollment, rejection of unapproved devices, reconnect, revocation and stop-sharing with disposable devices and an innocuous chat.
