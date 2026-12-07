# Borg Code Mode Python worker

Pure-stdlib (Python 3.10+) persistent worker for borgd's Python Code Mode.

- `protocol.py`: length-prefixed JSON frames
- `borg_sdk.py`: the `borg` and `cua` namespace objects
- `borg_worker.py`: the worker process
- `test_borg_worker.py`: run with `python3 -m unittest test_borg_worker` or `pytest`

## Launch

    python3 borg_worker.py --control-fd N      # or BORG_CONTROL_FD=N

`N` is one end of a `socketpair()`. Without it, the worker dups its stdin and
stdout as the control pair. In both modes fd 0 becomes `/dev/null`. fds 1 and 2
remain the host's, for example a log file: a child process may write there,
but nothing written there can reach the control channel. On Linux the worker
sets `PR_SET_PDEATHSIG(SIGTERM)`, so it dies with borgd.

## Framing

Each frame is a 4-byte big-endian `uint32` length followed by that many bytes of
UTF-8 JSON encoding one object. The maximum frame size is 16 MiB in both directions.

- An oversized frame or invalid JSON from the host is fatal: the worker exits with code 2.
- An oversized reply is replaced with an `ok:false, error_type:"ProtocolError"` result.
- EOF on the control fd makes the worker exit with code 0 immediately, even mid-cell.

## Host → worker

| type | fields | handled by |
|---|---|---|
| `eval` | `id`, `code` | main thread, in order |
| `checkpoint` | `id` | main thread |
| `restore` | `id`, `state`, `allow_pickle`=true | main thread |
| `reset` | `id` | main thread |
| `shutdown` | `id` | main thread; replies, then exits 0 |
| `ping` | `id` | reader thread, also while busy |
| `stats` | `id` | reader thread, also while busy |
| `cancel` | `target`? (eval id) | reader thread; raises SIGUSR1 in the worker |
| `host_result` | `id`, `ok`, `result` or `error` | reader thread; resumes the waiting call |

## Worker → host

- `hello`: `pid`, `protocol`:1, `python`, `rss_bytes`, `execution_count`. Sent once at startup.
- `host_call`: `id`, `operation`, `arguments`. Answered with `host_result`. The
  worker can have many calls outstanding (`borg.batch`, `borg.aio`, threads),
  and results may arrive in any order.
- `output`: `id`, `stream` (`stdout`/`stderr`), `text`. A live mirror of each
  cell's output, line-buffered and capped at 64 KiB per stream per cell.
- `result`: `id`, `command`, `ok`, `rss_bytes`, `execution_count`, plus:
  - `eval`: `value` (JSON, or `repr`), `stdout`, `stderr`,
    `stdout_truncated`, `stderr_truncated`, `duration_ms`. On failure:
    `error` (a traceback that shows only user frames), `error_type`, and
    `cancelled`:true when the cell was cancelled. Captured output is capped at
    1 MiB per stream, after which a `[borg: stdout truncated, N characters
    dropped]` marker is appended.
  - `checkpoint`: `state`, `saved`, `skipped` (`[{name, reason}]`).
  - `restore`: `restored`, `skipped`.
  - `stats`: `pid`, `busy`, `uptime_ms`, `namespace_size`, `python`.
  - `ping`: `pong`:true.

Host operations keep the Rust runtime's names: `borg_tool` (`{name, arguments}`
for any catalog tool), `read_file`, `write_file`, `edit_file`, `search_files`,
`list_files`, `inspect_image`, `capabilities`, `mcp_call`, `mcp_tools`,
`history`, `runtime_status`, `runtime_checkpoint`, `runtime_restore`,
`retrieval_adapter` and `plugin_store`.

## Cancellation

SIGUSR1, SIGINT and a `cancel` frame all raise `BorgCancelledError`, a
`BaseException` that `except Exception` cannot swallow, in the main thread,
and only while user code runs. This covers busy loops, `time.sleep`, waits on
host calls and asyncio cells. The namespace and the process survive. A signal
that arrives while the worker writes a frame is deferred until the frame is
complete. A cell that catches `BaseException` can ignore the cancel, so borgd
still needs its hard-kill path (`WorkerState::Busy.soft_cancel_sent`).

## Checkpoint state (version 1)

    {"version": 1, "json": {name: value}, "pickle": base64 | null,
     "modules": {name: module_name}, "checkpoints": {key: value},
     "execution_count": n}

- Values that round-trip exactly through JSON are stored as JSON.
- Other picklable values go into one pickle.
- Modules are stored by import name.
- Functions and classes defined in cells, file handles and sockets are skipped
  and reported.
- `borg.checkpoint(key, state)` stores the value both in the worker, where it
  goes into `checkpoints`, and with the host through `runtime_checkpoint`.
- Restore runs pickle data, so only restore state that this worker produced.
  Pass `allow_pickle:false` to restore the JSON and module parts only.
