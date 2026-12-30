/*
 * borg_store: durable embedded storage engine for Borg (journal.db + search.db + blobs/).
 *
 * ABI conventions
 *   - Every entry point except borg_store_close/borg_store_strerror returns an int32_t
 *     status: BORG_OK (0), BORG_OK_MORE (1, a paged read stopped early), or a negative
 *     BORG_ERR_* code. Out-parameters are only meaningful on BORG_OK / BORG_OK_MORE,
 *     except *out_len on BORG_ERR_BUFFER_TOO_SMALL, which reports the required size.
 *   - All strings are NUL-terminated UTF-8. Identifiers (session/effect/turn/item/device
 *     ids, idempotency and lease keys) are at most BORG_ID_MAX bytes.
 *   - The library never allocates memory the caller must free: variable-size results are
 *     written to caller-owned buffers. All state hangs off the BorgStore handle; there is
 *     no hidden global mutable state. Every function is safe to call concurrently from any
 *     thread on the same handle, except borg_store_close, which must be the last call.
 *   - Writes are serialized through one writer thread that group-commits concurrent
 *     requests into a single SQLite transaction; each call blocks until its batch commits.
 *
 * Record encoding (all list/get results)
 *   A result buffer is a sequence of records. Each record starts with a u32 byte length
 *   of the fields that follow, then the fields in the order documented per record type.
 *   Integers are little-endian: u8, u32, i32, u64, i64; f64 is IEEE-754 bits as u64.
 *   str/bytes = u32 length + raw bytes (no NUL); length 0xFFFFFFFF encodes SQL NULL.
 *
 *   EVENT   : u64 seq, u32 kind, i64 created_ms, str turn_id, bytes payload
 *   SESSION : str session_id, str parent_session_id, str team_path, str cwd, str provider,
 *             str model, str phase, u64 head_seq, u64 catalog_seq, u64 snapshot_seq,
 *             str title, u8 title_frozen, i64 created_ms, i64 updated_ms
 *   EFFECT  : str effect_id, str session_id, str turn_id, str tool_name, str replay_class,
 *             str state, u64 intent_seq, i32 child_pid (0 = none), u64 child_start_ticks,
 *             str child_boot_id, u8 child_alive, bytes pre_snapshot, i64 created_ms,
 *             i64 updated_ms
 *   UNDO    : u64 checkpoint_id, str turn_id, u64 journal_seq, u8 active, bytes manifest
 *   PLAN    : str item_id, i64 position, str content, str status, i64 updated_ms
 *   DEVICE  : str device_id, str name, i32 suite_id, bytes root_slh_pub, bytes root_cert,
 *             bytes ed25519_pub, bytes mldsa_pub, str psk_keychain_ref, str role,
 *             u8 revoked, i64 last_seen_ms
 *   SEARCH  : str session_id, u64 seq, u32 kind, f64 rank (bm25, lower is better),
 *             str snippet (matches wrapped in '[' ']')
 *
 *   Paged reads (read_events, list_sessions, search) emit whole records until max_rows,
 *   max_bytes (0 = unbounded) or out_cap is reached, returning BORG_OK_MORE when rows
 *   remain. If not even the first record fits out_cap they return BORG_ERR_BUFFER_TOO_SMALL
 *   with *out_len = that record's size. Unpaged lists return BORG_ERR_BUFFER_TOO_SMALL with
 *   *out_len = the full size needed.
 */
#ifndef BORG_STORE_H
#define BORG_STORE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(_WIN32)
#define BORG_STORE_API
#else
#define BORG_STORE_API __attribute__((visibility("default")))
#endif

#define BORG_STORE_ABI_VERSION 1
#define BORG_ID_MAX 255

/* Status codes */
#define BORG_OK 0
#define BORG_OK_MORE 1
#define BORG_ERR_INVALID (-1)
#define BORG_ERR_NOMEM (-2)
#define BORG_ERR_IO (-3)
#define BORG_ERR_SQLITE (-4)
#define BORG_ERR_NOT_FOUND (-5)
#define BORG_ERR_CONFLICT (-6)        /* CAS mismatch: on-disk file or idempotency owner differs */
#define BORG_ERR_FENCED (-7)          /* lease held by another owner or stale fence token */
#define BORG_ERR_BUFFER_TOO_SMALL (-8)
#define BORG_ERR_CORRUPT (-9)         /* blob or database content failed verification */
#define BORG_ERR_CLOSED (-10)
#define BORG_ERR_STATE (-11)          /* invalid state transition */
#define BORG_ERR_BUSY (-12)           /* SQLITE_BUSY/LOCKED surfaced (counted in stats) */
#define BORG_ERR_CONSTRAINT (-13)
#define BORG_ERR_TIMEOUT (-14)
#define BORG_ERR_DISK_FULL (-15)      /* ENOSPC / EDQUOT / SQLITE_FULL */

/* Event kinds. Kinds 1..BORG_EV_TEXT_MAX carry UTF-8 text and are indexed into search.db. */
#define BORG_EV_USER_TEXT 1
#define BORG_EV_ASSISTANT_TEXT 2
#define BORG_EV_REASONING_TEXT 3
#define BORG_EV_TOOL_TEXT 4
#define BORG_EV_TEXT_MAX 15
#define BORG_EV_COMMAND_COMMIT 16
#define BORG_EV_EFFECT_INTENT 17
#define BORG_EV_EFFECT_EXECUTING 18
#define BORG_EV_EFFECT_OUTCOME 19
#define BORG_EV_UNDO_CHECKPOINT 20
#define BORG_EV_UNDO_APPLIED 21     /* payload: u64 checkpoint_id, u64 journal_seq */
#define BORG_EV_REDO_APPLIED 22     /* payload: u64 checkpoint_id, u64 journal_seq */

/* Blob codecs */
#define BORG_CODEC_RAW 0
#define BORG_CODEC_ZSTD 1

typedef struct BorgStore BorgStore;

typedef struct BorgCommitResult {
    uint64_t seq;       /* journal seq of the committed (or originally committed) event */
    int32_t status;     /* command status (0=accepted, 1=rejected); 0 for other writes */
    uint8_t duplicate;  /* 1 when an idempotent retry matched an earlier commit */
    uint8_t reserved[3];
} BorgCommitResult;

typedef struct BorgBlobInfo {
    uint64_t raw_size;
    uint64_t stored_size;
    uint64_t ref_count;
    int32_t codec;
    int32_t reserved;
} BorgBlobInfo;

typedef struct BorgStoreStats {
    uint64_t batches;          /* committed group-commit transactions */
    uint64_t ops;              /* write requests processed */
    uint64_t barrier_batches;  /* batches containing at least one barrier op */
    uint64_t max_batch;
    uint64_t busy_errors;      /* SQLITE_BUSY/SQLITE_LOCKED observed anywhere */
    uint64_t checkpoints;      /* PASSIVE checkpoints run by the background checkpointer */
    uint64_t fts_rows_indexed;
    uint64_t fts_catalog_cursor;
    uint64_t fts_errors;
} BorgStoreStats;

/* ---- Lifecycle ---------------------------------------------------------------------- */
/* reader_count: size of the query_only WAL reader pool (<= 0 selects 8, max 64).
 * blob_dir is created if missing. Starts the writer, checkpointer and FTS tailer threads.
 * The first open in a process disables SQLite's global memory-statistics mutex
 * (SQLITE_CONFIG_MEMSTATUS=0) if SQLite is not yet initialized; for the full concurrency
 * benefit call it before other threads start using SQLite. */
BORG_STORE_API int32_t borg_store_open(const char *db_path, const char *search_db_path,
                                       const char *blob_dir, int32_t reader_count,
                                       BorgStore **out_store);
/* Drains queued writes, joins all background threads and releases every resource. */
BORG_STORE_API void borg_store_close(BorgStore *st);
BORG_STORE_API const char *borg_store_strerror(int32_t code);
BORG_STORE_API int32_t borg_store_stats(BorgStore *st, BorgStoreStats *out);
/* Returns 1 when the store opened :memory: or failed over to memory-only due to a storage error. */
BORG_STORE_API int32_t borg_store_is_degraded(const BorgStore *st);
/* Returns 1 only when the store failed over due to an actual disk-full error (ENOSPC/EDQUOT/SQLITE_FULL). */
BORG_STORE_API int32_t borg_store_is_disk_full(const BorgStore *st);
/* Copies the underlying error string that triggered failover into out_buf (empty if none or opened :memory:).
 * Always NUL-terminates when out_cap > 0; *out_len receives the copied byte length (excluding NUL),
 * or the full message length when out_cap == 0. */
BORG_STORE_API int32_t borg_store_degraded_reason(BorgStore *st, char *out_buf, size_t out_cap,
                                                  size_t *out_len);
/* Thread-local diagnostic string from the most recent failed borg_store_* call (empty if none). */
BORG_STORE_API const char *borg_store_last_error(void);

/* ---- Sessions (every mutation bumps the host-wide monotonic catalog_seq) ------------- */
BORG_STORE_API int32_t borg_store_upsert_session(BorgStore *st, const char *session_id,
                                                 const char *parent_session_id_or_null,
                                                 const char *team_path, const char *cwd,
                                                 const char *provider, const char *model,
                                                 uint64_t *out_catalog_seq);
/* phase: idle | running | waiting_approval | compacting | recovering | closed */
BORG_STORE_API int32_t borg_store_set_session_phase(BorgStore *st, const char *session_id,
                                                    const char *phase, uint64_t *out_catalog_seq);
/* user_set=1 sets and freezes the title; user_set=0 (auto title) fails with
 * BORG_ERR_STATE once the title is frozen. */
BORG_STORE_API int32_t borg_store_set_session_title(BorgStore *st, const char *session_id,
                                                    const char *title, int32_t user_set,
                                                    uint64_t *out_catalog_seq);
BORG_STORE_API int32_t borg_store_set_session_model(BorgStore *st, const char *session_id,
                                                    const char *provider, const char *model,
                                                    uint64_t *out_catalog_seq);
/* Stores a zstd-compressed folded snapshot. snapshot_seq must be >= the stored one and
 * <= head_seq, else BORG_ERR_STATE. */
BORG_STORE_API int32_t borg_store_save_snapshot(BorgStore *st, const char *session_id,
                                                uint64_t snapshot_seq, const uint8_t *snapshot,
                                                size_t snapshot_len, uint64_t *out_catalog_seq);
/* Decompresses into out_buf. BORG_ERR_NOT_FOUND if the session has no snapshot. */
BORG_STORE_API int32_t borg_store_get_snapshot(BorgStore *st, const char *session_id,
                                               uint64_t *out_snapshot_seq, uint8_t *out_buf,
                                               size_t out_cap, size_t *out_len);
BORG_STORE_API int32_t borg_store_bump_catalog_seq(BorgStore *st, const char *session_id,
                                                   uint64_t *out_catalog_seq);
/* One SESSION record. */
BORG_STORE_API int32_t borg_store_get_session(BorgStore *st, const char *session_id,
                                              uint8_t *out_buf, size_t out_cap, size_t *out_len);
/* SESSION records with catalog_seq > after_catalog_seq in ascending catalog_seq order. */
BORG_STORE_API int32_t borg_store_list_sessions(BorgStore *st, uint64_t after_catalog_seq,
                                                uint32_t max_rows, uint8_t *out_buf,
                                                size_t out_cap, size_t *out_len,
                                                uint32_t *out_count);
/* Permanently removes a session and all of its child sessions and journal rows. */
BORG_STORE_API int32_t borg_store_delete_session(BorgStore *st, const char *session_id);

/* ---- Events ------------------------------------------------------------------------- */
/* Appends at head_seq + 1. durable_barrier != 0 (implied for COMMAND_COMMIT, EFFECT_INTENT,
 * EFFECT_OUTCOME and UNDO_CHECKPOINT kinds) makes the whole group-commit batch fdatasync
 * barrier batches are tracked in BorgStoreStats while WAL commits run at synchronous=NORMAL. */
BORG_STORE_API int32_t borg_store_append_event(BorgStore *st, const char *session_id,
                                               uint32_t kind, const char *turn_id_or_null,
                                               const uint8_t *payload, size_t payload_len,
                                               int32_t durable_barrier, BorgCommitResult *out);
/* EVENT records with seq > after_seq, read through the query_only reader pool. */
BORG_STORE_API int32_t borg_store_read_events(BorgStore *st, const char *session_id,
                                              uint64_t after_seq, uint32_t max_rows,
                                              uint32_t max_bytes, uint8_t *out_buf,
                                              size_t out_cap, size_t *out_len,
                                              uint32_t *out_count);

/* Same record format and cursor, selecting only events of either kind in sequence order. */
BORG_STORE_API int32_t borg_store_read_event_kinds(BorgStore *st, const char *session_id,
                                                   uint64_t after_seq, uint32_t kind_a,
                                                   uint32_t kind_b, uint32_t max_rows,
                                                   uint8_t *out_buf, size_t out_cap,
                                                   size_t *out_len, uint32_t *out_count);

/* ---- Commands (atomic idempotency) -------------------------------------------------- */
/* Appends the command event and records (idempotency_key -> seq, status, reply) in one
 * durable transaction. A retry with the same key returns duplicate=1 with the original
 * seq/status and the cached reply; a retry naming another session is BORG_ERR_CONFLICT.
 * The reply (fresh or cached) is copied to out_reply (truncated to out_reply_cap);
 * *out_reply_len receives its full length. */
BORG_STORE_API int32_t borg_store_commit_command(BorgStore *st, const char *idempotency_key,
                                                 const char *session_id, uint32_t event_kind,
                                                 const char *turn_id_or_null,
                                                 const uint8_t *payload, size_t payload_len,
                                                 int32_t status, const uint8_t *reply,
                                                 size_t reply_len, BorgCommitResult *out,
                                                 uint8_t *out_reply, size_t out_reply_cap,
                                                 size_t *out_reply_len);

/* ---- pi-durable effect sandwich ----------------------------------------------------- */
/* replay_class: pure | idempotent | external_effect. Durable. Re-sending an existing
 * effect_id for the same session returns duplicate=1 with the original intent seq. */
BORG_STORE_API int32_t borg_store_effect_intent(BorgStore *st, const char *effect_id,
                                                const char *session_id, const char *turn_id,
                                                const char *tool_name, const char *replay_class,
                                                const uint8_t *intent_payload, size_t intent_len,
                                                const uint8_t *pre_snapshot, size_t pre_snapshot_len,
                                                BorgCommitResult *out);
/* intent|executing -> executing, recording the child OS identity (child_pid 0 = none). */
BORG_STORE_API int32_t borg_store_effect_executing(BorgStore *st, const char *effect_id,
                                                   int32_t child_pid, uint64_t child_start_ticks,
                                                   const char *child_boot_id_or_null,
                                                   BorgCommitResult *out);
/* new_state: settled | in_doubt. Durable. Allowed from intent/executing, and in_doubt ->
 * settled (human resolution). Repeating the current terminal state returns duplicate=1. */
BORG_STORE_API int32_t borg_store_effect_settle(BorgStore *st, const char *effect_id,
                                                const char *new_state,
                                                const uint8_t *post_snapshot, size_t post_snapshot_len,
                                                const uint8_t *outcome_payload, size_t outcome_len,
                                                BorgCommitResult *out);
/* EFFECT records in state intent/executing via the partial index idx_effects_inflight.
 * child_alive is 1 when (pid, start_ticks, boot_id) still names a live, non-zombie process. */
BORG_STORE_API int32_t borg_store_recover_inflight(BorgStore *st, const char *session_id_or_null,
                                                   uint8_t *out_buf, size_t out_cap,
                                                   size_t *out_len, uint32_t *out_count);
/* Live process identity: compare the boot id and opaque start value together with pid.
 * Start units: Linux clock ticks since boot, macOS Unix microseconds, Windows FILETIME.
 * BORG_ERR_NOT_FOUND for missing or zombie processes. */
BORG_STORE_API int32_t borg_store_process_identity(int32_t pid, uint64_t *out_start_ticks,
                                                   char out_boot_id[37]);

/* ---- Filesystem + journal undo/redo ------------------------------------------------- */
/* Commits an UNDO_CHECKPOINT event and checkpoint row (active=1) durably; drops undone
 * (inactive) checkpoints of the session because a new turn forks the timeline. The
 * manifest is opaque to the store; blob references inside it are owned by the caller. */
BORG_STORE_API int32_t borg_store_save_undo_checkpoint(BorgStore *st, const char *session_id,
                                                       const char *turn_id,
                                                       const uint8_t *manifest, size_t manifest_len,
                                                       uint64_t *out_checkpoint_id,
                                                       BorgCommitResult *out);
BORG_STORE_API int32_t borg_store_list_undo_checkpoints(BorgStore *st, const char *session_id,
                                                        uint8_t *out_buf, size_t out_cap,
                                                        size_t *out_len, uint32_t *out_count);
/* active=0 marks an undo (only the newest active checkpoint), active=1 a redo (only the
 * oldest inactive one); appends a durable UNDO_APPLIED / REDO_APPLIED event. */
BORG_STORE_API int32_t borg_store_mark_undo_state(BorgStore *st, const char *session_id,
                                                  uint64_t checkpoint_id, int32_t active,
                                                  BorgCommitResult *out);
/* Stores the file's bytes as a CAS blob (one reference). Missing file: *out_existed=0,
 * out_sha256="" and nothing is stored. */
BORG_STORE_API int32_t borg_store_snapshot_file(BorgStore *st, const char *path,
                                                char out_sha256[65], uint8_t *out_existed,
                                                uint32_t *out_mode);
/* CAS restore. The current on-disk SHA-256 must equal expected_current_sha256 (NULL/""
 * meaning "file must be absent"), else BORG_ERR_CONFLICT with the actual hash in
 * out_current_sha256 ("" if absent) and the file untouched, unless force != 0. Then the
 * file is atomically replaced (synced temp -> rename, as for blobs below) with blob
 * restore_sha256, or removed when restore_sha256 is NULL/"". mode 0 keeps the current
 * mode (0644 for new files); Windows supports only the read-only bit, and an existing
 * read-only file blocks replacement. The check and rename are not atomic against a concurrent
 * writer racing within the same instant. */
BORG_STORE_API int32_t borg_store_restore_file_checked(BorgStore *st, const char *path,
                                                       const char *expected_current_sha256,
                                                       const char *restore_sha256,
                                                       uint32_t mode, int32_t force,
                                                       char out_current_sha256[65]);

/* ---- Content-addressed blob store (blob_dir/aa/<sha256>.zst|.raw) ------------------- */
/* Stores data under its SHA-256 (lowercase hex). image/png, image/jpeg, image/webp and
 * image/gif (and data zstd cannot shrink) are stored raw. New files are written
 * temp -> data sync -> rename -> dir fsync (Windows: commit -> write-through rename,
 * no directory fsync); existing content is deduplicated and its ref_count incremented. */
BORG_STORE_API int32_t borg_store_put_blob(BorgStore *st, const uint8_t *data, size_t len,
                                           const char *media_type, char out_sha256[65]);
/* Verifies the SHA-256 of the decoded bytes (BORG_ERR_CORRUPT on mismatch). */
BORG_STORE_API int32_t borg_store_get_blob(BorgStore *st, const char *sha256, uint8_t *out_buf,
                                           size_t out_cap, size_t *out_len);
BORG_STORE_API int32_t borg_store_blob_info(BorgStore *st, const char *sha256, BorgBlobInfo *out);
/* Drops one reference; at zero the row and file are deleted. */
BORG_STORE_API int32_t borg_store_blob_unref(BorgStore *st, const char *sha256,
                                             uint64_t *out_ref_count);

/* ---- Plan items --------------------------------------------------------------------- */
/* status: pending | in_progress | blocked | awaiting_review | completed */
BORG_STORE_API int32_t borg_store_upsert_plan_item(BorgStore *st, const char *session_id,
                                                   const char *item_id, int64_t position,
                                                   const char *content, const char *status);
BORG_STORE_API int32_t borg_store_delete_plan_item(BorgStore *st, const char *session_id,
                                                   const char *item_id);
/* PLAN records ordered by position. */
BORG_STORE_API int32_t borg_store_list_plan_items(BorgStore *st, const char *session_id,
                                                  uint8_t *out_buf, size_t out_cap,
                                                  size_t *out_len, uint32_t *out_count);

/* ---- ACID persistent unread & elevated needs-attention state per session ------------- */
/* Records: u32 sid_len, sid, u64 unread_count, u64 last_response_ms, u64 last_read_ms,
 *          u8 needs_attention, u32 reason_len, reason, u64 attention_set_ms, u64 updated_ms. */
BORG_STORE_API int32_t borg_store_set_attention(BorgStore *st, const char *session_id,
                                                uint64_t unread_count, uint64_t last_response_ms,
                                                uint64_t last_read_ms, int32_t needs_attention,
                                                const char *attention_reason,
                                                uint64_t attention_set_ms);
BORG_STORE_API int32_t borg_store_get_attention(BorgStore *st, const char *session_id,
                                                uint8_t *out_buf, size_t out_cap,
                                                size_t *out_len);
BORG_STORE_API int32_t borg_store_list_attention(BorgStore *st, uint8_t *out_buf, size_t out_cap,
                                                 size_t *out_len, uint32_t *out_count);

/* ---- Fenced leases (fence tokens are strictly monotonic per key, across restarts) --- */
/* Grants the lease when free, expired or already held by owner_id (same token, extended).
 * A new grant increments the fence token. BORG_ERR_FENCED while another owner holds it. */
BORG_STORE_API int32_t borg_store_acquire_lease(BorgStore *st, const char *lease_key,
                                                const char *owner_id, uint64_t ttl_ms,
                                                uint64_t *out_fence_token, uint64_t *out_expires_ms);
/* BORG_ERR_FENCED unless (owner_id, fence_token) is still the current holder. */
BORG_STORE_API int32_t borg_store_renew_lease(BorgStore *st, const char *lease_key,
                                              const char *owner_id, uint64_t fence_token,
                                              uint64_t ttl_ms, uint64_t *out_expires_ms);
BORG_STORE_API int32_t borg_store_release_lease(BorgStore *st, const char *lease_key,
                                                const char *owner_id, uint64_t fence_token);

/* ---- Hybrid PQC paired devices (no secrets stored; PSK lives in the OS keychain) ---- */
/* suite_id 1: Ed25519 (32 B) + ML-DSA-65 (1952 B); suite_id 2: Ed25519 + ML-DSA-87 (2592 B).
 * root_slh_pub is NULL or 32 B. role: view | approve | operate | owner | viewer (legacy).
 * A revoked device cannot be re-upserted (BORG_ERR_STATE). */
BORG_STORE_API int32_t borg_store_upsert_device(BorgStore *st, const char *device_id,
                                                const char *name, int32_t suite_id,
                                                const uint8_t *root_slh_pub, size_t root_slh_pub_len,
                                                const uint8_t *root_cert, size_t root_cert_len,
                                                const uint8_t *ed25519_pub, size_t ed25519_pub_len,
                                                const uint8_t *mldsa_pub, size_t mldsa_pub_len,
                                                const char *psk_keychain_ref, const char *role,
                                                int64_t last_seen_ms);
/* One DEVICE record. */
BORG_STORE_API int32_t borg_store_get_device(BorgStore *st, const char *device_id,
                                             uint8_t *out_buf, size_t out_cap, size_t *out_len);
BORG_STORE_API int32_t borg_store_list_devices(BorgStore *st, int32_t include_revoked,
                                               uint8_t *out_buf, size_t out_cap,
                                               size_t *out_len, uint32_t *out_count);
BORG_STORE_API int32_t borg_store_revoke_device(BorgStore *st, const char *device_id);

/* ---- Asynchronous FTS5 search (search.db) ------------------------------------------- */
/* SEARCH records for an FTS5 MATCH query (BORG_ERR_INVALID on query syntax errors). */
BORG_STORE_API int32_t borg_store_search(BorgStore *st, const char *query,
                                         const char *session_id_or_null, uint32_t limit,
                                         uint8_t *out_buf, size_t out_cap, size_t *out_len,
                                         uint32_t *out_count);
/* Blocks until the background tailer has indexed everything committed before this call. */
BORG_STORE_API int32_t borg_store_search_wait(BorgStore *st, uint32_t timeout_ms);

#ifdef __cplusplus
}
#endif

#endif /* BORG_STORE_H */
