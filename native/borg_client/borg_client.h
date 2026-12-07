/*
 * borg_client.h - shared cross-client Remote v2 engine (Grail TUI, iOS, Android, Desktop).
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
 *     while borg_client_poll_event() == OK      -> react (DIAL, CLOSE_TRANSPORT, ...)
 *
 * Every transport callback carries the link_gen of the attempt it belongs to;
 * callbacks from an abandoned attempt return BORG_CLIENT_ERR_STALE_GEN and are
 * ignored. A handle must be driven by one thread at a time.
 *
 * Wire: handshake messages travel as records "len LE16 | message"
 * (ClientHello, ServerHello, ClientFinish of borg_crypto's 1-RTT handshake);
 * after ClientFinish every unit is a borg_crypto AEAD frame (16-byte AAD
 * header | ciphertext | tag). Engine message payloads are listed with
 * BorgMsgKind below; all integers are little-endian.
 */
#ifndef BORG_CLIENT_H
#define BORG_CLIENT_H

#include <stddef.h>
#include <stdint.h>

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
    BORG_CLIENT_ERR_PROTOCOL = -8,      /* malformed or out-of-contract peer message */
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
/* Per subscribed session: DETACHED -> SYNCING_SNAPSHOT -> LIVE -> NEEDS_RESYNC
 * -> SYNCING_SNAPSHOT. Any state -> DETACHED when the link drops. */
typedef enum BorgSyncState {
    BORG_SYNC_DETACHED = 0,
    BORG_SYNC_SYNCING_SNAPSHOT = 1,
    BORG_SYNC_LIVE = 2,
    BORG_SYNC_NEEDS_RESYNC = 3
} BorgSyncState;

/* Pure transition tables (also usable by Swift/Kotlin/Grail typestate mirrors). */
BORG_CLIENT_API int borg_link_transition_allowed(uint32_t from, uint32_t to);
BORG_CLIENT_API int borg_sync_transition_allowed(uint32_t from, uint32_t to);

/* ----------------------------------------------------- lanes & messages */
/* Lanes are borg_crypto's BORG_LANE_CONTROL(0) .. BORG_LANE_BULK(3). Strict
 * priority: a frame from a lower lane is emitted only when every higher lane
 * is empty or credit-blocked. Lane 3 messages are chunked to <= 4096 B. */
#define BORG_CLIENT_LANES 4u
#define BORG_CLIENT_BULK_CHUNK 4096u
#define BORG_CLIENT_MAX_UNIT 65567u        /* largest unit poll_transmit emits */
#define BORG_CLIENT_ID_LEN 16u             /* session_id / client_cmd_id */

/* Frame kinds. Kinds < BORG_MSG_APP_MIN are reserved for the engine.
 *  PING / PONG (L0)        : t_ms LE64 (PONG echoes the PING value)
 *  CREDIT_GRANT (L0)       : lane u8 | bytes LE32 - adds send credit on lanes 1..3
 *                            (each side starts with initial_credit per lane)
 *  SUBSCRIBE (L0, c->s)    : session_id 16 | after_seq LE64
 *  SNAPSHOT_REQUEST (L0)   : session_id 16 | from_seq LE64
 *  TOKEN_REFRESH (L0, c->s): fresh DPoP token (ASCII)
 *  CMD_* (L0, c->s)        : client_cmd_id 16 | session_id 16 | body
 *  COMMAND_ACK (L0, s->c)  : client_cmd_id 16 | status u8
 *  DELTA (L1/L2, s->c)     : session_id 16 | seq LE64 | block_id LE64 | op u8 | data
 *  SUMMARY (L1/L2, s->c)   : session_id 16 | updated_ms LE64 | body
 *  SNAPSHOT_CHUNK (L3)     : session_id 16 | total_len LE32 | raw_len LE32 | offset LE32 | zstd bytes
 *                            (FIN on the last chunk). Decompressed snapshot:
 *                            "BGSN" | ver u8 (1) | 0 0 0 | session_id 16 | base_seq LE64 |
 *                            snap_seq LE64 | count LE32 | count x (block_id LE64 | op u8 | len LE32 | data)
 *                            base_seq 0 = full replacement, otherwise base_seq must equal
 *                            the client's last_applied_seq. op: 1 upsert, 2 delete.
 * The server answers SUBSCRIBE and SNAPSHOT_REQUEST with a snapshot and holds that
 * scope's live deltas until it is sent; deltas arriving while the client is not LIVE
 * are dropped (BORG_EV_DELTA_REJECTED), a seq gap triggers NEEDS_RESYNC.
 * Lanes 0..2 payloads > 512 B are zstd-compressed when that shrinks them. */
typedef enum BorgMsgKind {
    BORG_MSG_PING = 1,
    BORG_MSG_PONG = 2,
    BORG_MSG_CREDIT_GRANT = 3,
    BORG_MSG_SUBSCRIBE = 4,
    BORG_MSG_SNAPSHOT_REQUEST = 5,
    BORG_MSG_TOKEN_REFRESH = 6,
    BORG_MSG_CMD_PROMPT = 16,
    BORG_MSG_CMD_CANCEL = 17,
    BORG_MSG_CMD_STEER = 18,
    BORG_MSG_CMD_APPROVE = 19,
    BORG_MSG_COMMAND_ACK = 32,
    BORG_MSG_DELTA = 33,
    BORG_MSG_SUMMARY = 34,
    BORG_MSG_SNAPSHOT_CHUNK = 35,
    BORG_MSG_APP_MIN = 128
} BorgMsgKind;

#define BORG_BLOCK_OP_UPSERT 1u
#define BORG_BLOCK_OP_DELETE 2u
#define BORG_SNAPSHOT_MAGIC "BGSN"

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
    uint64_t jitter_seed;                   /* backoff jitter PRNG seed; 0 = random */
    uint64_t rekey_max_frames;              /* 0 = borg_crypto default */
    uint64_t rekey_max_bytes;               /* 0 = borg_crypto default */
    uint32_t rekey_interval_ms;             /* 0 = 3600000 */
    uint32_t backoff_base_ms;               /* 0 = 500 */
    uint32_t backoff_max_ms;                /* 0 = 30000 */
    uint32_t connect_timeout_ms;            /* DIALING + HANDSHAKING budget; 0 = 10000 */
    uint32_t dpop_ttl_ms;                   /* 0 = 600000 (max 3600000) */
    uint32_t initial_credit;                /* per lane 1..3, both directions; 0 = 262144 */
    uint32_t lane_queue_cap[4];             /* queued bytes per lane; 0 = 64K/1M/1M/16M */
    uint32_t max_snapshot_bytes;            /* compressed; 0 = 16 MiB */
    uint32_t max_snapshot_raw_bytes;        /* decompressed; 0 = 64 MiB */
    uint16_t suite;                         /* BORG_SUITE_STANDARD (0 = standard) or BORG_SUITE_HIGH */
    uint16_t reserved;
} BorgClientConfig;

typedef struct BorgClient BorgClient;

/* Opens (or creates) the cache, loads sessions and the outbox; no network. */
BORG_CLIENT_API int borg_client_new(const BorgClientConfig *cfg, BorgClient **out);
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
    BORG_TRANSPORT_IO = 0,       /* refused, reset, EOF, unreachable */
    BORG_TRANSPORT_TIMEOUT = 1,
    BORG_TRANSPORT_AUTH = 2      /* relay/TLS refused our credentials -> AUTH_BLOCKED */
} BorgTransportError;
BORG_CLIENT_API int borg_client_transport_failed(BorgClient *c, uint64_t link_gen, uint32_t error, uint64_t now_ms);

/* Emits at most one wire unit (handshake record or one sealed frame, highest
 * priority lane first). OK with *out_len set, IDLE if nothing is sendable,
 * ERR_BUFFER if out_cap < *out_len (use BORG_CLIENT_MAX_UNIT). */
BORG_CLIENT_API int borg_client_poll_transmit(BorgClient *c, uint64_t now_ms, uint8_t *out, size_t out_cap,
                                              size_t *out_len);
/* Timers: backoff expiry, connect timeout, keepalive Ping after 5 s silence,
 * liveness timeout max(12 s, 8 * srtt), time-based rekey, DPoP refresh. */
BORG_CLIENT_API int borg_client_tick(BorgClient *c, uint64_t now_ms);
/* Earliest now_ms at which tick() has work (UINT64_MAX = none). */
BORG_CLIENT_API uint64_t borg_client_next_deadline_ms(const BorgClient *c);

/* ------------------------------------------------------------- events */
typedef enum BorgEventType {
    BORG_EV_LINK_STATE = 1,      /* state/prev_state, route, link_gen, status = cause */
    BORG_EV_DIAL = 2,            /* open a transport for route; report with link_gen */
    BORG_EV_CLOSE_TRANSPORT = 3, /* close the transport of link_gen */
    BORG_EV_SYNC_STATE = 4,      /* session_id, state/prev_state, seq = last_applied_seq */
    BORG_EV_BLOCK_UPDATED = 5,   /* session_id, block_id, seq (status 1 = deleted) */
    BORG_EV_SUMMARY_UPDATED = 6, /* session_id */
    BORG_EV_SNAPSHOT_APPLIED = 7,/* session_id, seq = snap_seq, block_id = entry count */
    BORG_EV_COMMAND_ACKED = 8,   /* cmd_id, session_id, status = server status byte */
    BORG_EV_APP_MESSAGE = 9,     /* an app frame is ready for borg_client_recv_app */
    BORG_EV_DELTA_REJECTED = 10  /* session_id, seq, status = reason code */
} BorgEventType;

typedef struct BorgClientEvent {
    uint64_t link_gen;
    uint64_t seq;
    uint64_t block_id;
    uint32_t type;       /* BorgEventType */
    uint32_t state;      /* new BorgLinkState / BorgSyncState */
    uint32_t prev_state;
    uint32_t route;      /* BorgRoute */
    int32_t status;
    uint32_t reserved;
    uint8_t session_id[16];
    uint8_t cmd_id[16];
} BorgClientEvent;

/* OK with *ev filled, IDLE when empty. Events beyond 65536 are counted in
 * borg_client_stats().events_dropped. */
BORG_CLIENT_API int borg_client_poll_event(BorgClient *c, BorgClientEvent *ev);

/* --------------------------------------------------------- introspection */
BORG_CLIENT_API uint32_t borg_client_link_state(const BorgClient *c);
BORG_CLIENT_API uint64_t borg_client_link_gen(const BorgClient *c);
BORG_CLIENT_API uint32_t borg_client_route(const BorgClient *c);
/* now_ms at which BACKOFF will redial (0 when not in BACKOFF). */
BORG_CLIENT_API uint64_t borg_client_retry_at_ms(const BorgClient *c);
BORG_CLIENT_API int borg_client_epochs(const BorgClient *c, uint32_t *tx_epoch, uint32_t *rx_epoch);
/* Current relay DPoP token (NUL-terminated); NOT_FOUND unless dialing/online via THIN_RELAY. */
BORG_CLIENT_API int borg_client_relay_token(const BorgClient *c, char *out, size_t cap, size_t *out_len);

typedef struct BorgClientStats {
    uint64_t frames_tx[4];
    uint64_t frames_rx[4];
    uint64_t bytes_queued[4];     /* bytes waiting in each lane */
    uint64_t tx_credit[4];        /* our remaining send credit (lane 0 unlimited: UINT64_MAX) */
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

/* --------------------------------------------------------- QoS send path */
/* Queues an app message (kind >= BORG_MSG_APP_MIN). Lanes 0..2: one frame
 * (len <= 65535). Lane 3: any length up to its queue cap, chunked, FIN last.
 * ERR_BUSY when the lane's queue cap would be exceeded. ERR_STATE unless ONLINE. */
BORG_CLIENT_API int borg_client_send(BorgClient *c, uint32_t lane, uint32_t kind, uint16_t stream_id,
                                     const uint8_t *payload, size_t len);
/* Pops the oldest received app frame (decompressed). OK, IDLE, or ERR_BUFFER
 * with *len set. Receiving credit for lanes 1..3 is returned to the server
 * only as the app consumes, so a slow consumer throttles the sender. */
BORG_CLIENT_API int borg_client_recv_app(BorgClient *c, uint8_t *lane, uint8_t *kind, uint16_t *stream_id,
                                         uint8_t *flags, uint8_t *out, size_t cap, size_t *len);

/* ------------------------------------------------- durable command outbox */
/* Persists a command (kind BORG_MSG_CMD_*) before anything is sent and
 * returns its 16-byte client_cmd_id (UUIDv7 layout). Pending commands are
 * flushed on reaching ONLINE in (priority asc, enqueue order) and resent on
 * every reconnect until the server's COMMAND_ACK deletes them. body <= 60000. */
BORG_CLIENT_API int borg_client_enqueue_command(BorgClient *c, uint32_t kind, uint8_t priority,
                                                const uint8_t *session_id, const uint8_t *body, size_t body_len,
                                                uint64_t now_ms, uint8_t *cmd_id_out);
BORG_CLIENT_API int borg_client_outbox_count(const BorgClient *c, uint32_t *count);

/* --------------------------------------------------------- session cache */
/* Persistently subscribes; when ONLINE a SUBSCRIBE from last_applied_seq is sent. */
BORG_CLIENT_API int borg_client_subscribe(BorgClient *c, const uint8_t *session_id);

typedef struct BorgSessionInfo {
    uint64_t last_applied_seq;
    uint64_t summary_updated_ms;
    uint32_t sync_state;     /* BorgSyncState */
    uint32_t subscribed;
    uint32_t summary_len;
    uint32_t block_count;
    uint8_t session_id[16];
} BorgSessionInfo;

/* Lists cached sessions (offline-capable). *count receives the total. */
BORG_CLIENT_API int borg_client_list_sessions(BorgClient *c, BorgSessionInfo *out, size_t cap, size_t *count);
BORG_CLIENT_API int borg_client_get_summary(BorgClient *c, const uint8_t *session_id, uint8_t *out, size_t cap,
                                            size_t *len);
/* Block ids of a session in ascending order; *count receives the total. */
BORG_CLIENT_API int borg_client_list_blocks(BorgClient *c, const uint8_t *session_id, uint64_t *block_ids,
                                            size_t cap, size_t *count);
BORG_CLIENT_API int borg_client_get_block(BorgClient *c, const uint8_t *session_id, uint64_t block_id, uint8_t *out,
                                          size_t cap, size_t *len, uint64_t *seq);
BORG_CLIENT_API int borg_client_sync_state(const BorgClient *c, const uint8_t *session_id, uint32_t *state,
                                           uint64_t *last_applied_seq);

#ifdef __cplusplus
}
#endif

#endif /* BORG_CLIENT_H */
