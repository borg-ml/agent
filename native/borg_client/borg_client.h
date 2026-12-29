/*
 * borg_client.h - shared cross-client Borg Protocol v2 engine (Grail TUI, iOS, Android, Desktop).
 *
 * Flat C11 ABI: opaque handle, fixed-width integers, int status codes
 * (BORG_CLIENT_OK == 0, BORG_CLIENT_IDLE == 1, errors < 0), caller-owned buffers.
 *
 * Sans-IO and single-threaded: the engine owns no sockets, threads, timers or
 * clocks and has no global mutable state. The host (Grail green task, mobile
 * run loop, GUI loop) drives it with non-blocking calls, passing its monotonic
 * clock as now_ms everywhere:
 *
 *   borg_client_start()                         -> BORG_EV_DIAL {route, link_gen}
 *   host connects the route (TCP, borg_tls, SSH, relay WebSocket...)
 *   borg_client_transport_connected(gen)        -> ClientHello queued
 *   loop:
 *     while borg_client_poll_transmit() == OK   -> write the unit to the transport
 *     borg_client_transport_recv(gen, bytes)    <- whatever the transport delivered
 *     borg_client_tick()                        <- at borg_client_next_deadline_ms()
 *     while borg_client_poll_event() == OK      -> react (DIAL, CLOSE_TRANSPORT, render...)
 *
 * Every transport callback carries the link_gen of the attempt it belongs to;
 * callbacks from an abandoned attempt return BORG_CLIENT_ERR_STALE_GEN and are
 * ignored. A handle must be driven by one thread at a time.
 *
 * Wire: handshake messages travel as records "len LE16 | message" (ClientHello,
 * ServerHello, ClientFinish of borg_crypto's 1-RTT hybrid PQC handshake). After
 * ClientFinish every unit is a borg_crypto AEAD frame whose header carries
 * kind = BORG_KIND_* and lane = borg_message_info(kind)->lane, and whose payload
 * is one standard framed Cap'n Proto message of proto/borg_proto_v2.capnp
 * (borg_proto.h), Zstd-compressed (BORG_FRAME_FLAG_ZSTD) on lanes 0..2 when it
 * exceeds 512 B and compression shrinks it. Every frame in both directions is
 * checked with borg_frame_check (kind direction, lane, 4096 B L3 cap) and fully
 * validated with borg_decode_frame; violations drop the link with
 * BORG_CLIENT_ERR_PROTOCOL and a BORG_EV_PROTOCOL_ERROR event.
 *
 * Application startup: on ONLINE the engine sends Hello; Welcome sets the
 * heartbeat, the per-lane receive credit window and the resume token, after
 * which the outbox is replayed and subscriptions are resumed.
 */
#ifndef BORG_CLIENT_H
#define BORG_CLIENT_H

#include <stddef.h>
#include <stdint.h>

#include "borg_proto.h"

#ifdef __cplusplus
extern "C" {
#endif

#if defined(__GNUC__)
#define BORG_CLIENT_API __attribute__((visibility("default")))
#else
#define BORG_CLIENT_API
#endif

/* ---------------------------------------------------------------- status */
enum {
    BORG_CLIENT_OK = 0,
    BORG_CLIENT_IDLE = 1,               /* nothing to emit / no event pending */
    BORG_CLIENT_ERR_ARG = -1,
    BORG_CLIENT_ERR_STATE = -2,         /* illegal FSM transition or call in wrong state */
    BORG_CLIENT_ERR_STALE_GEN = -3,     /* callback for an abandoned link generation */
    BORG_CLIENT_ERR_BUFFER = -4,        /* output buffer too small; *out_len holds needed size */
    BORG_CLIENT_ERR_NOMEM = -5,
    BORG_CLIENT_ERR_BUSY = -6,          /* lane queue full (backpressure); retry later */
    BORG_CLIENT_ERR_AUTH = -7,          /* AEAD tag / handshake authentication failure */
    BORG_CLIENT_ERR_PROTOCOL = -8,      /* malformed Cap'n Proto, lane/kind mismatch, out-of-contract peer */
    BORG_CLIENT_ERR_CRYPTO = -9,        /* other borg_crypto failure */
    BORG_CLIENT_ERR_DB = -10,           /* SQLite failure */
    BORG_CLIENT_ERR_LIMIT = -11,        /* size limit exceeded */
    BORG_CLIENT_ERR_NOT_FOUND = -12
};

BORG_CLIENT_API const char *borg_client_strerror(int code);

/* ------------------------------------------------------------ link FSM */
/* DISCONNECTED -> DIALING -> HANDSHAKING -> ONLINE -> BACKOFF | AUTH_BLOCKED.
 * DIALING/HANDSHAKING -> DIALING fails over to the next route or restarts at
 * the best route after a network change. BACKOFF -> DIALING on timer or
 * network change. AUTH_BLOCKED (bad PSK/signature/suite, relay refusal) only
 * leaves via borg_client_stop(). */
typedef enum BorgLinkState {
    BORG_LINK_DISCONNECTED = 0,
    BORG_LINK_DIALING = 1,
    BORG_LINK_HANDSHAKING = 2,
    BORG_LINK_ONLINE = 3,
    BORG_LINK_BACKOFF = 4,
    BORG_LINK_AUTH_BLOCKED = 5
} BorgLinkState;

/* Routes in strict preference order (lower value = preferred). */
typedef enum BorgRoute {
    BORG_ROUTE_LOCAL_IPC = 0,
    BORG_ROUTE_DIRECT_LAN = 1,
    BORG_ROUTE_TAILSCALE = 2,
    BORG_ROUTE_SSH_TUNNEL = 3,
    BORG_ROUTE_THIN_RELAY = 4,
    BORG_ROUTE_COUNT = 5,
    BORG_ROUTE_NONE = 255
} BorgRoute;

/* ------------------------------------------------------------ sync FSM */
/* Per session: DETACHED -> SNAPSHOT_SYNC (SubscribeSession wantSnapshot) or LIVE
 * (resume from the cached seq) -> LIVE -> NEEDS_RESYNC (seq gap, ResyncRequired,
 * rejected snapshot) -> SNAPSHOT_SYNC. LIVE -> SNAPSHOT_SYNC on an explicit
 * borg_client_request_snapshot. Any state -> DETACHED on unsubscribe or link loss. */
typedef enum BorgSyncState {
    BORG_SYNC_DETACHED = 0,
    BORG_SYNC_SNAPSHOT_SYNC = 1,
    BORG_SYNC_LIVE = 2,
    BORG_SYNC_NEEDS_RESYNC = 3
} BorgSyncState;

/* Pure transition tables (also usable by Swift/Kotlin/Grail typestate mirrors). */
BORG_CLIENT_API int borg_link_transition_allowed(uint32_t from, uint32_t to);
BORG_CLIENT_API int borg_sync_transition_allowed(uint32_t from, uint32_t to);

/* Lanes are BORG_LANE_L0_CONTROL(0) .. BORG_LANE_L3_BULK(3) of borg_proto.h, identical to
 * borg_crypto's frame lanes. Strict priority: a frame from a lower lane is emitted only when
 * every higher lane is empty. The engine grants the daemon a per-lane receive window on
 * lanes 1..3 (Welcome.initialCreditBytes) and returns it with GrantCredit as frames are
 * consumed: payload-bearing events return their frame's credit when polled. */
#define BORG_CLIENT_LANES 4u
#define BORG_CLIENT_MAX_UNIT 65567u        /* largest unit poll_transmit emits */
#define BORG_CLIENT_ID_LEN 16u             /* session_id / client_cmd_id / approval_id */

/* -------------------------------------------------------------- config */
typedef struct BorgClientConfig {
    const char *db_path;                    /* SQLite cache + outbox (WAL); ":memory:" allowed */
    const uint8_t *identity_private;        /* borg_identity_serialize_private() of this device */
    size_t identity_private_len;
    const uint8_t *server_identity_public;  /* borg_identity_serialize_public() of the host */
    size_t server_identity_public_len;
    const uint8_t *root_public;             /* optional: verify server cert at open */
    size_t root_public_len;
    const uint8_t *server_cert_sig;         /* optional: borg_root_sign_cert() over the host identity */
    size_t server_cert_sig_len;
    const uint8_t *psk;                     /* BORG_PSK_LEN bytes, wiped on free */
    const uint8_t *relay_host_id;           /* 16 bytes; required to use BORG_ROUTE_THIN_RELAY */
    const char *client_version;             /* Hello.clientVersion (<= 64 B); NULL = "borg_client/2" */
    const char *device_name;                /* Hello.deviceName (<= 128 B); optional */
    uint64_t jitter_seed;                   /* backoff jitter PRNG seed; 0 = random */
    uint64_t rekey_max_frames;              /* 0 = borg_crypto default */
    uint64_t rekey_max_bytes;               /* 0 = borg_crypto default */
    uint32_t rekey_interval_ms;             /* 0 = 3600000 */
    uint32_t backoff_base_ms;               /* 0 = 500 */
    uint32_t backoff_max_ms;                /* 0 = 30000 */
    uint32_t connect_timeout_ms;            /* dial through Welcome budget; 0 = 10000 */
    uint32_t dpop_ttl_ms;                   /* 0 = 600000 (max 3600000) */
    uint32_t initial_credit;                /* receive window per lane 1..3 when Welcome sets none; 0 = 262144 */
    uint32_t lane_queue_cap[4];             /* queued bytes per lane; 0 = 64K/1M/1M/16M */
    uint32_t max_snapshot_bytes;            /* RenderBlock bytes buffered per snapshot; 0 = 64 MiB */
    uint32_t render_caps;                   /* Hello.renderCaps */
    uint16_t platform;                      /* Hello.platform: BORG_PLATFORM_* */
    uint16_t suite;                         /* BORG_SUITE_STANDARD (0 = standard) or BORG_SUITE_HIGH */
} BorgClientConfig;

typedef struct BorgClient BorgClient;

/* Opens (or creates) the cache, loads sessions, the outbox and the resume token; no network. */
BORG_CLIENT_API int borg_client_new(const BorgClientConfig *cfg, BorgClient **out);
/* First contact from a scanned pairing QR (server_identity_public must be NULL): the host
 * identity is learned from a root-certified pairing handshake (BORG_HS_FLAG_PAIRING) checked
 * against expected_host_id (16 B) and expected_root_pubkey_sha256 (32 B), then persisted in the
 * cache. A cache that already holds a matching, verifying pairing opens paired and reconnects
 * with the normal handshake. relay_host_id defaults to expected_host_id. */
BORG_CLIENT_API int borg_client_new_pairing(const BorgClientConfig *cfg, const uint8_t *expected_host_id,
                                            const uint8_t *expected_root_pubkey_sha256, BorgClient **out);
/* 1 once the host identity is known (paired), 0 while first-contact pairing is pending. */
BORG_CLIENT_API int borg_client_is_paired(const BorgClient *c);
/* The paired host's public identity, to save and pass to borg_client_new later. */
BORG_CLIENT_API int borg_client_server_identity(const BorgClient *c, uint8_t *out, size_t cap,
                                                size_t *out_len);
/* Relay admission ticket (base64url of borg_pair_relay_ticket, 43 chars + NUL) to present with
 * the DPoP token while unpaired; NOT_FOUND once paired or without pairing data. */
BORG_CLIENT_API int borg_client_pair_relay_ticket(const BorgClient *c, char *out, size_t cap, size_t *out_len);
/* Closes the cache (outbox stays durable) and wipes key material. */
BORG_CLIENT_API void borg_client_free(BorgClient *c);

/* ----------------------------------------------------------- supervisor */
/* Marks a route usable (endpoint known/reachable) or not. */
BORG_CLIENT_API int borg_client_set_route(BorgClient *c, uint32_t route, int enabled);
/* DISCONNECTED -> DIALING on the best enabled route (emits BORG_EV_DIAL). */
BORG_CLIENT_API int borg_client_start(BorgClient *c, uint64_t now_ms);
/* Any state -> DISCONNECTED; emits CLOSE_TRANSPORT for a live attempt. */
BORG_CLIENT_API int borg_client_stop(BorgClient *c, uint64_t now_ms);
/* Wi-Fi/LTE handoff, OS wake, app foreground: BACKOFF/DIALING/HANDSHAKING
 * restart immediately at the best route with the backoff reset; ONLINE sends
 * a probe Ping and drops the link if nothing arrives within 2.5 s. */
BORG_CLIENT_API int borg_client_notify_network_change(BorgClient *c, uint64_t now_ms);

/* Transport callbacks for the attempt identified by link_gen. */
BORG_CLIENT_API int borg_client_transport_connected(BorgClient *c, uint64_t link_gen, uint64_t now_ms);
/* Feed received bytes (any split). Returns OK, or the error that took the link
 * down (AUTH/PROTOCOL/CRYPTO...); the FSM has already moved on in that case. */
BORG_CLIENT_API int borg_client_transport_recv(BorgClient *c, uint64_t link_gen, const uint8_t *data, size_t len,
                                               uint64_t now_ms);
typedef enum BorgTransportError {
    BORG_TRANSPORT_IO = 0,          /* refused, reset, EOF, unreachable */
    BORG_TRANSPORT_TIMEOUT = 1,
    BORG_TRANSPORT_AUTH = 2,        /* host/TLS refused our credentials -> AUTH_BLOCKED */
    BORG_TRANSPORT_RELAY_AUTH = 3   /* relay HTTP 401/403 -> route-local retryable failure */
} BorgTransportError;
BORG_CLIENT_API int borg_client_transport_failed(BorgClient *c, uint64_t link_gen, uint32_t error, uint64_t now_ms);

/* Opt-in recovery policy bits (default 0 preserves legacy C ABI behavior). */
#define BORG_POLICY_CONFIRMED_RESUME    1u  /* on_welcome requests snapshot fence + obeys page cap */
#define BORG_POLICY_AUTH_REVOKE_BLOCKS  2u  /* fatal UNAUTHORIZED (no cmd_id) -> AUTH_BLOCKED */
#define BORG_POLICY_SOFT_NET_CHANGE     4u  /* coalesce dial restarts, RTT-aware probes, flap cooldown */
#define BORG_POLICY_ALL                 7u

typedef enum BorgWakeKind {
    BORG_WAKE_BRIEF_RESUME = 0,
    BORG_WAKE_LONG_RESUME = 1,
    BORG_WAKE_NET_CHANGE = 2,
    BORG_WAKE_MANUAL_RETRY = 3
} BorgWakeKind;

BORG_CLIENT_API int borg_client_set_recovery_policy(BorgClient *c, uint32_t flags);
BORG_CLIENT_API int borg_client_set_preferred_route(BorgClient *c, uint32_t route);
BORG_CLIENT_API int borg_client_notify_wake(BorgClient *c, uint32_t wake_kind, uint64_t bg_ms, uint64_t now_ms);
/* Generation-checked fresh DPoP token for a hedged relay candidate without mutating c->route. */
BORG_CLIENT_API int borg_client_mint_relay_token(BorgClient *c, uint64_t link_gen, char *out, size_t cap,
                                                 size_t *out_len);
/* Atomically commits the actual winning route of a raced transport before starting Noise handshake. */
BORG_CLIENT_API int borg_client_transport_connected_on(BorgClient *c, uint64_t link_gen, uint32_t actual_route,
                                                       uint64_t now_ms);
/* Make-before-break on a welcomed link. Probe an enabled direct route from relay, or an
 * enabled relay during a direct wake probe only (NONE cancels).
 * Feed the candidate only, in chunks <= MAX_UNIT; also step with empty input until out_len=0.
 * IDLE: send any output on that candidate. OK: authenticated Welcome atomically replaced the
 * transport; retire the old socket and use link_gen() for all subsequent callbacks. Negative:
 * discard the candidate, leaving the working route untouched. */
BORG_CLIENT_API int borg_client_handover_start(BorgClient *c, uint64_t gen, uint32_t route, uint64_t now_ms);
BORG_CLIENT_API int borg_client_handover_step(BorgClient *c, uint64_t gen, uint64_t now_ms, const void *data, size_t len,
                                              void *out, size_t cap, size_t *out_len);
BORG_CLIENT_API uint32_t borg_client_relay_auth_failures(const BorgClient *c);

/* Emits at most one wire unit (handshake record or one sealed frame, highest
 * priority lane first). OK with *out_len set, IDLE if nothing is sendable,
 * ERR_BUFFER if out_cap < *out_len (use BORG_CLIENT_MAX_UNIT). */
BORG_CLIENT_API int borg_client_poll_transmit(BorgClient *c, uint64_t now_ms, uint8_t *out, size_t out_cap,
                                              size_t *out_len);
/* Timers: backoff expiry, connect timeout, keepalive Ping after heartbeatMs of
 * silence (5 s before Welcome), liveness timeout max(12 s, 2 * heartbeat, 8 * srtt),
 * time-based rekey, relay DPoP TokenRefresh 60 s before expiry. */
BORG_CLIENT_API int borg_client_tick(BorgClient *c, uint64_t now_ms);
/* Optional real wall-clock Unix epoch ms used only for relay DPoP token signing
 * while now_ms stays purely monotonic. Tests that omit it use now_ms for both. */
BORG_CLIENT_API void borg_client_set_wall_ms(BorgClient *c, uint64_t wall_ms);
/* Earliest now_ms at which tick() has work (UINT64_MAX = none). */
BORG_CLIENT_API uint64_t borg_client_next_deadline_ms(const BorgClient *c);

/* ------------------------------------------------------------- events */
typedef enum BorgEventType {
    BORG_EV_LINK_STATE = 1,          /* state/prev_state, route, link_gen, status = cause */
    BORG_EV_DIAL = 2,                /* open a transport for route; report with link_gen */
    BORG_EV_CLOSE_TRANSPORT = 3,     /* close the transport of link_gen */
    BORG_EV_SYNC_STATE = 4,          /* session_id, state/prev_state, seq = last_applied_seq */
    BORG_EV_WELCOME = 5,             /* Welcome: heartbeat_ms, initial_credit, daemon_epoch */
    BORG_EV_SESSION_SUMMARY = 6,     /* SessionSummary (persisted): session_id, state = TurnState */
    BORG_EV_RENDER_BLOCK_DELTA = 7,  /* RenderBlockDelta (applied): session_id, block_id, seq */
    BORG_EV_RENDER_BLOCK_COMMIT = 8, /* RenderBlockCommit (applied): session_id, block_id, seq, turn_id */
    BORG_EV_SNAPSHOT_APPLIED = 9,    /* session_id, seq = SnapshotEnd.lastSeq, block_id = block count */
    BORG_EV_DELTA_REJECTED = 10,     /* delta/commit while not LIVE: session_id, seq, state */
    BORG_EV_RESYNC_REQUIRED = 11,    /* session_id, status = BorgResyncReason; capnp when daemon-sent */
    BORG_EV_COMMAND_ACK = 12,        /* CommandAck: cmd_id, ack_status, seq = appliedSeq, result_id, error_code */
    BORG_EV_APPROVAL_REQUESTED = 13, /* session_id, approval_id, turn_id, risk, expires_at_ms; capnp has the
                                        confirmationToken to echo in borg_client_approve_action */
    BORG_EV_TURN_STATE_CHANGED = 14, /* session_id, turn_id, state = TurnState */
    BORG_EV_SUBAGENT_TREE_DELTA = 15,/* session_id */
    BORG_EV_BLOB_CHUNK = 16,         /* BlobChunkEvt */
    BORG_EV_TRANSCRIPT_RESULT = 17,  /* cmd_id */
    BORG_EV_PUSH_WAKE = 18,          /* PushWakeEvent: session_id when present */
    BORG_EV_PROTOCOL_ERROR = 19,     /* daemon ProtocolError (capnp, error_code, status = fatal) or a local
                                        violation (no capnp, status = BORG_CLIENT_ERR_*, kind/lane offending) */
    BORG_EV_SEARCH_RESULTS = 20      /* SearchResults */
} BorgEventType;

typedef struct BorgClientEvent {
    uint64_t link_gen;
    uint64_t seq;
    uint64_t block_id;
    uint64_t turn_id;
    uint64_t expires_at_ms;
    uint64_t daemon_epoch;
    /* Validated, decompressed framed Cap'n Proto message of `kind` (read it with borg_proto.h:
     * borg_msg_init + borg_<kind>_root); NULL when the event carries none. Owned by the client,
     * valid until the next borg_client_poll_event or borg_client_free. */
    const uint8_t *capnp;
    size_t capnp_len;
    uint32_t type;       /* BorgEventType */
    uint32_t state;      /* new BorgLinkState / BorgSyncState / TurnState */
    uint32_t prev_state;
    uint32_t route;      /* BorgRoute */
    int32_t status;
    uint32_t kind;       /* BORG_KIND_* of capnp (or the offending frame kind) */
    uint32_t lane;
    uint32_t risk;       /* BorgRiskLevel */
    uint32_t ack_status; /* BorgAckStatus */
    uint32_t has_error_code;
    uint32_t error_code;
    uint32_t heartbeat_ms;
    uint32_t initial_credit;
    uint32_t reserved;
    uint8_t session_id[16];
    uint8_t cmd_id[16];
    uint8_t approval_id[16];
    uint8_t result_id[16];
} BorgClientEvent;

/* OK with *ev filled, IDLE when empty. Events beyond 65536 are counted in
 * borg_client_stats().events_dropped. */
BORG_CLIENT_API int borg_client_poll_event(BorgClient *c, BorgClientEvent *ev);

/* --------------------------------------------------------- introspection */
BORG_CLIENT_API uint32_t borg_client_link_state(const BorgClient *c);
BORG_CLIENT_API uint64_t borg_client_link_gen(const BorgClient *c);
BORG_CLIENT_API uint32_t borg_client_route(const BorgClient *c);
/* 1 once Welcome arrived on the current link (commands flow), else 0. */
BORG_CLIENT_API int borg_client_ready(const BorgClient *c);
/* now_ms at which BACKOFF will redial (0 when not in BACKOFF). */
BORG_CLIENT_API uint64_t borg_client_retry_at_ms(const BorgClient *c);
BORG_CLIENT_API int borg_client_epochs(const BorgClient *c, uint32_t *tx_epoch, uint32_t *rx_epoch);
/* Current relay DPoP token (NUL-terminated); NOT_FOUND unless dialing/online via THIN_RELAY. */
BORG_CLIENT_API int borg_client_relay_token(const BorgClient *c, char *out, size_t cap, size_t *out_len);

typedef struct BorgClientStats {
    uint64_t frames_tx[4];
    uint64_t frames_rx[4];
    uint64_t bytes_queued[4];     /* bytes waiting in each lane */
    uint64_t rx_credit[4];        /* bytes the daemon may still send per lane (lane 0 unlimited: UINT64_MAX) */
    uint64_t deltas_applied;
    uint64_t deltas_stale;        /* seq <= last_applied: dropped */
    uint64_t deltas_rejected;     /* while not LIVE: dropped */
    uint64_t snapshots_applied;
    uint64_t snapshots_rejected;
    uint64_t resyncs;
    uint64_t stale_callbacks;
    uint64_t events_dropped;
    uint64_t srtt_ms;
} BorgClientStats;
BORG_CLIENT_API int borg_client_stats(const BorgClient *c, BorgClientStats *out);

/* ------------------------------------------------- durable command outbox */
/* RFC 9562 UUIDv7 (48-bit unix ms, version 7, variant 10, 74 random bits from RAND_bytes). */
BORG_CLIENT_API int borg_client_generate_uuidv7(uint8_t out_id[16], uint64_t now_ms);

/* Generic client->daemon entry point. kind is any BORG_KIND_* client command except the ones the
 * engine drives itself (Hello, SubscribeSession, UnsubscribeSession, GrantCredit, Ping,
 * TokenRefresh); capnp is validated against its schema and lane. Mutating kinds
 * (borg_message_info(kind)->mutating) need client_cmd_id equal to the message's clientCmdId:
 * they are persisted in the SQLite outbox before returning, sent once the link is ready and
 * replayed on every reconnect until a CommandAck retires them; re-enqueueing the same id is a
 * no-op. Other kinds are sent immediately and need a ready link (ERR_STATE otherwise). */
BORG_CLIENT_API int borg_client_enqueue_command(BorgClient *c, uint32_t kind, const uint8_t *client_cmd_id,
                                                const uint8_t *capnp, size_t capnp_len, uint64_t now_ms);
BORG_CLIENT_API int borg_client_outbox_count(const BorgClient *c, uint32_t *count);

/* Typed command builders. Strings are NUL-terminated UTF-8, NULL = absent for optional fields.
 * Mutating builders write the generated clientCmdId to cmd_id_out (may be NULL). */
BORG_CLIENT_API int borg_client_send_prompt(BorgClient *c, const uint8_t *session_id, const char *text,
                                            const uint8_t *attachment_ids /* 32 B each */, size_t attachment_count,
                                            uint64_t now_ms, uint8_t *cmd_id_out);
BORG_CLIENT_API int borg_client_steer_turn(BorgClient *c, const uint8_t *session_id, uint64_t turn_id, const char *text,
                                           uint64_t now_ms, uint8_t *cmd_id_out);
BORG_CLIENT_API int borg_client_cancel_turn(BorgClient *c, const uint8_t *session_id, int has_turn_id, uint64_t turn_id,
                                            uint64_t now_ms, uint8_t *cmd_id_out);
/* confirmation_token: the exact bytes of ApprovalRequested.confirmationToken (16..256 B). */
BORG_CLIENT_API int borg_client_approve_action(BorgClient *c, const uint8_t *session_id, const uint8_t *approval_id,
                                               uint32_t decision, const uint8_t *confirmation_token, size_t token_len,
                                               const char *note, uint64_t now_ms, uint8_t *cmd_id_out);
BORG_CLIENT_API int borg_client_undo_turn(BorgClient *c, const uint8_t *session_id, const uint8_t *checkpoint_id,
                                          uint64_t now_ms, uint8_t *cmd_id_out);
BORG_CLIENT_API int borg_client_redo_turn(BorgClient *c, const uint8_t *session_id, const uint8_t *checkpoint_id,
                                          uint64_t now_ms, uint8_t *cmd_id_out);
BORG_CLIENT_API int borg_client_create_session(BorgClient *c, const char *cwd, const char *title, const char *provider,
                                               const char *model, const char *effort, uint64_t now_ms,
                                               uint8_t *cmd_id_out);
/* archived: -1 unchanged, 0 or 1. */
BORG_CLIENT_API int borg_client_configure_session(BorgClient *c, const uint8_t *session_id, const char *provider,
                                                  const char *model, const char *effort, const char *title,
                                                  int archived, uint64_t now_ms, uint8_t *cmd_id_out);
BORG_CLIENT_API int borg_client_register_push_token(BorgClient *c, uint32_t provider, const uint8_t *token,
                                                    size_t token_len, const char *app_id, int sandbox,
                                                    uint64_t now_ms, uint8_t *cmd_id_out);
/* Non-mutating requests (ready link required). limit 0 = schema default. */
BORG_CLIENT_API int borg_client_list_sessions(BorgClient *c, uint32_t limit, uint64_t cursor, int include_archived,
                                              const char *query, uint64_t now_ms);
BORG_CLIENT_API int borg_client_search_sessions(BorgClient *c, const uint8_t *request_id, const char *query,
                                                uint32_t limit, uint64_t now_ms);

/* --------------------------------------------------------- session sync */
/* Persistently subscribes (ERR_STATE unless the session is DETACHED). from_seq must be 0 or the
 * cached last_applied_seq. want_snapshot == 0 with from_seq == last_applied_seq resumes LIVE
 * without a snapshot; otherwise SubscribeSession{wantSnapshot} -> SNAPSHOT_SYNC. Offline, the
 * subscription is sent after the next Welcome (resuming from the cached seq when it is > 0). */
BORG_CLIENT_API int borg_client_subscribe(BorgClient *c, const uint8_t *session_id, int want_snapshot,
                                          uint64_t from_seq, uint64_t now_ms);
/* UnsubscribeSession, -> DETACHED, no longer resumed on reconnect. */
BORG_CLIENT_API int borg_client_unsubscribe(BorgClient *c, const uint8_t *session_id, uint64_t now_ms);
/* FocusSession: reports which session this client is actively viewing (NULL clears focus).
 * Kept in memory for the lifetime of this client and re-sent after every Welcome; never persisted
 * to the shared SQLite cache. */
BORG_CLIENT_API int borg_client_focus(BorgClient *c, const uint8_t *session_id, uint64_t now_ms);
/* SubscribeSession{wantSnapshot = true, fromSeq} on a subscribed session of a ready link
 * -> SNAPSHOT_SYNC. from_seq 0 = full replacement, else the cached last_applied_seq. */
BORG_CLIENT_API int borg_client_request_snapshot(BorgClient *c, const uint8_t *session_id, uint64_t from_seq,
                                                 uint64_t now_ms);
BORG_CLIENT_API int borg_client_sync_state(const BorgClient *c, const uint8_t *session_id, uint32_t *state,
                                           uint64_t *last_applied_seq);

/* ------------------------------------------------- cold-start cache reads */
typedef struct BorgCachedSession {
    const uint8_t *summary;   /* validated SessionSummary Cap'n Proto message; NULL before the first one */
    size_t summary_len;
    uint64_t updated_at_ms;
    uint64_t last_applied_seq;
    uint32_t sync_state;      /* BorgSyncState */
    uint32_t subscribed;
    uint32_t turn_state;      /* BorgTurnState */
    uint32_t unread;
    uint32_t pending_approvals;
    uint32_t archived;
    uint8_t session_id[16];
} BorgCachedSession;

/* Every cached session, newest updated_at_ms first. The array and blobs are owned by the client and
 * stay valid until the next borg_client_cached_sessions call or borg_client_free. */
BORG_CLIENT_API int borg_client_cached_sessions(BorgClient *c, const BorgCachedSession **out, size_t *count);
/* Prune a removed sidebar entry without losing the outbox or local blocks. */
BORG_CLIENT_API int borg_client_clear_summary(BorgClient *c, const uint8_t *session_id);

typedef struct BorgCachedBlock {
    const uint8_t *block;     /* canonical single-segment RenderBlock Cap'n Proto message */
    size_t block_len;
    uint64_t block_id;
    uint64_t seq;
    uint64_t created_ms;
} BorgCachedBlock;

/* The session's cached RenderBlocks in block_id order (same ownership rule, until the next
 * borg_client_cached_blocks call). */
BORG_CLIENT_API int borg_client_cached_blocks(BorgClient *c, const uint8_t *session_id, const BorgCachedBlock **out,
                                              size_t *count, uint64_t *last_applied_seq);
/* Bounded tail read of at most max_blocks newest cached blocks (0 = all), also reporting total cached count. */
BORG_CLIENT_API int borg_client_cached_blocks_window(BorgClient *c, const uint8_t *session_id, size_t max_blocks,
                                                     const BorgCachedBlock **out, size_t *count,
                                                     size_t *total_count, uint64_t *last_applied_seq);

#ifdef __cplusplus
}
#endif

#endif /* BORG_CLIENT_H */
