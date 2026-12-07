# Grail 0.4.0 runtime/stdlib substrate patch plan

Target: `/home/shulgin/grail`, `main`, applied immediately after Abundance's **Reseed #2** ping
(spec §4 Phase 4). Evidence base: `main` at `06b4e749`. Every line number below was read at that
commit; re-anchor with the quoted text if Phase 4 shifted lines.

Scope, in landing order (one commit each, CHANGELOG entry in the same commit):

| # | Commit | Files |
|---|--------|-------|
| C1 | Per-descriptor waiter table + `rt_wait_fd_until`; epoll ET / kqueue EV_CLEAR / Windows split operation records | `compiler/runtime.grl`, `compiler/os-linux.grl`, `compiler/darwin.grl`, `compiler/os-windows.grl`, `compiler/native.grl` (host table, effect roots, win32 imports) |
| C2 | `lib/socket.grl`: event-driven waits, no `sleep_ms(1)` | `lib/socket.grl`, `lib/time.grl` (ns clock) |
| C3 | `lib/chan.grl`: `try_recv`/`recv_until`/`try_send`/`send_until`/`select2`/`select_any` | `lib/chan.grl` |
| C4 | `fs::write_atomic` durability | `lib/fs.grl`, `compiler/runtime.grl` + OS modules (`sync_fd`, `sync_dir`) |
| C5 | DNS CSPRNG transaction id | `lib/dns.grl`, `compiler/runtime.grl` + OS modules (`random_u64`) |
| T  | Tests (with the commit whose behaviour they guard) | `tests/concurrency/*.grl`, `tests/native-cases.json`, `tests/windows-cases.json` |

No reseed is needed for C1-C5: the compiler sources do not call any of the new `host::` functions,
and all new code uses only syntax the Reseed #2 seed already accepts. Runtime snippets use the
runtime's raw intrinsics (`raw_load`, `raw_atomic_cas`, `rt_syscall4`, ...) exactly as today; all
other syntax is 0.4.0 (`mut x := e`, `&self`, `.u64()`/`.i32()`, `.wrap_add()`, `x.cptr_mut()`,
`CMutPtr::null()`, `addr.mut_ptr<T>()`, `r.*`, `defer`/`errdefer`, `??`, `.Variant`, `f"..."`,
`b"..."`, `()` for unit).

Two small runtime helpers are used throughout (add once, next to `rt_error` in `runtime.grl`):

```grail
// Negative errno words as constants: a literal method call (`0.wrap_sub(17)`) would lex as a float.
const ERR_EINTR: u64 = 18446744073709551612;  // -4
const ERR_EEXIST: u64 = 18446744073709551599; // -17

// The positive errno of a failed raw call (whose word is the negated errno).
fn rt_errno_pos(r: u64) -> u64 {
    zero: u64 = 0;
    return zero.wrap_sub(r);
}
```

---

## 1. Root cause: the full-duplex fd registration race

### 1.1 The shared portable path (`compiler/runtime.grl`)

`rt_wait_fd` (8494-8537) is the single park point for every fd wait:

| Line | Code | Problem |
|------|------|---------|
| 8526 | `if rt_os_wait_fd(s, fd, events, t) != 0 {` | arms **one** registration carrying **this task** |
| 8530 | `rt_suspend(t);` | |
| 8532 | `rt_os_wait_done(s, fd);` | tears down the **descriptor's** registration after **every waiter** wakes - a per-fd teardown run per-waiter |

Callers: `f_host_read_fd` 8663 (`rt_wait_fd(fd, 1)`), `f_host_write_fd` 8694 (`rt_wait_fd(fd, 4)`),
`f_host_tcp_accept` 9336, `f_host_tcp_connect` 9380. A reader task and a writer task on one socket
(`net::TcpStream`, any `host::read_fd`/`host::write_fd` pair) are the full-duplex case.

### 1.2 Linux epoll (`compiler/os-linux.grl`)

| Line | Code | Problem |
|------|------|---------|
| 517-520 | "Readiness and timers are one-shot epoll registrations whose data word is the task to wake" | epoll keeps **one** `epitem` per `(epfd, fd)`; a data word can name one task |
| 597 | `raw_store(ev, events + 1073741824); // EPOLLONESHOT` | mask is only the caller's direction |
| 598-602 | `raw_store(ev + 4 / + 8, task)` | data = caller's task |
| 603-606 | `ADD`; on `-EEXIST` (`wrapping_sub(0, 17)`) → `rt_syscall4(233, epoll, 3, fd, ev)` | **`EPOLL_CTL_MOD` replaces the other direction's mask *and* data word** |
| 613-616 | `rt_os_wait_done`: `rt_syscall4(233, epoll, 2, fd, 0)` | **`EPOLL_CTL_DEL` removes whatever is registered** for the fd, including the other waiter's |
| 576-580 | reactor: `task := raw_load(at); ... rt_wake(task);` | data word is a raw task: a late event wakes a task that has moved on to another park |

Deterministic interleaving (R = reader task, W = writer task, same fd, both on green workers):

1. R: `read` → EAGAIN (8659) → `rt_wait_fd(fd, 1)` → `ADD {EPOLLIN|EPOLLONESHOT, data=R}` (603).
2. W: `write` → EAGAIN (8693) → `rt_wait_fd(fd, 4)` → `ADD` = `-EEXIST` (604) → `MOD {EPOLLOUT|EPOLLONESHOT, data=W}` (605). **R's interest and R's data word no longer exist.**
3. Peer drains; `EPOLLOUT` fires; reactor wakes W (580).
4. W returns through `rt_os_wait_done` → `EPOLL_CTL_DEL` (614). **The fd has no registration at all.**
5. Peer sends; nothing reports `EPOLLIN`. R is parked until its scope is cancelled - `rt_cancel` (8202-8211) is the only remaining waker because R set task word 128 at 8520.

The mirror image (W parks first, R's `MOD` steals it, R's `DEL` strands W with a full send buffer)
deadlocks a bidirectional protocol: each peer's writer waits for the other peer's stranded reader.
Same-direction variant: two tasks `accept`ing one listener - the second `MOD` overwrites the first's
data word (605) and the first acceptor is orphaned.

### 1.3 macOS kqueue (`compiler/darwin.grl`)

kqueue keys knotes by `(ident, filter)`, so `EVFILT_READ` and `EVFILT_WRITE` do not overwrite each
other at arm time - the teardown and the same-filter case are the bugs:

| Line | Code | Problem |
|------|------|---------|
| 522-525 | `mut filter = rt_os_evfilt_read(); if (events & 4) != 0 { filter = rt_os_evfilt_write(); }` | one filter per wait |
| 527 | `rt_os_kevent_set(ev, fd, filter, 17, 0, 0, task); // EV_ADD|EV_ONESHOT` | `EV_ADD` on an existing `(fd, filter)` knote **replaces `udata`**: a second same-direction waiter orphans the first |
| 535-547 | `rt_os_wait_done`: `EV_DELETE` on `EVFILT_READ` (541) **and** `EVFILT_WRITE` (543) | **any waiter's return deletes the other direction's knote** (called from runtime.grl 8532) |
| 505-509 | reactor: `task := raw_load(at + 24); if task != 0 { rt_wake(task); }` | raw task in udata, same stray-wake hazard |

Interleaving: R arms `EVFILT_READ{udata=R}`, W arms `EVFILT_WRITE{udata=W}`, W wakes and its
`rt_os_wait_done` deletes `EVFILT_READ` (541) → R is never woken. Same deadlock as Linux.

### 1.4 Windows IOCP (`compiler/os-windows.grl`)

There is no readiness registration to race: `rt_os_ready` answers 0 (2539-2541), `rt_os_wait_fd`
answers 1 (2655-2657), `rt_os_wait_done` is empty (2658-2660), and `rt_wait_fd` reports "ready"
immediately (runtime.grl 8503-8509); reads and writes are overlapped operations completed on an
offload thread (`rt_io` → `rt_offload`, runtime.grl 8861-8866). The full-duplex race is in the
**per-socket operation record**:

| Line | Code | Problem |
|------|------|---------|
| 611-633 | "The entry holds the socket's only OVERLAPPED at +32"; +72 bytes, +80 error, +88 op, +112 event, +120 pending | one record for both directions |
| 799 | `raw_store(entry + rt_win_ov + 24, event)` | one `hEvent` for both directions |
| 911-913 | "the portable layer never has two tasks reading the same socket, so a second operation waits for the first" | full duplex is a reader **plus a writer** - the assumption does not cover it |
| 915-917 | `while raw_atomic_load(entry + rt_win_pending) != 0 { rt_syscall(24, 0, 0, 0); }` | W **spins its worker** (`SwitchToThread`) for as long as R's `WSARecv` is pending, i.e. until the peer sends. If the peer waits for W's bytes first: livelock + a hot core |
| 915 vs 918-924 | load-check, then plain stores, then `store_release(pending, 1)` | **not atomic**: R and W both see `pending == 0`, both fill `op/buf/len`, both submit `WSARecv`/`WSASend` (946-947, 961-962) on **the same `OVERLAPPED`** - the kernel owns one structure twice |
| 883-897, 901-910 | `rt_win_sock_await` / `rt_win_sock_result` read `+72/+80/+88` | each op reports the other's byte count/error; `rt_win_op` (906) is whichever was written last |

### 1.5 The design: one per-fd waiter entry, both directions, edge-triggered

```grail
// One per descriptor, 32 bytes, 32-aligned (so `entry | 1` is a tagged reactor word).
@c struct FdWait {
    read_waiter: u64,  // 0 none | 1 READY (an edge nobody was waiting for) | *WaitNode (TaskId list)
    write_waiter: u64, // likewise
    interest: u64,     // what the kernel has: 0 not registered; Linux EPOLLIN|EPOLLOUT|EPOLLRDHUP|EPOLLET,
                       // Darwin 1 (EVFILT_READ) | 2 (EVFILT_WRITE); low 32 bits used
    lock: u64          // rt_spin_lock word
}
// A parked waiter. The common case is a one-node list: `read_waiter`/`write_waiter` is then exactly
// the `TaskId?` of the design brief; a list only exists when two tasks wait in one direction (two
// acceptors on one listener), which the old code silently broke.
@c struct WaitNode {
    task: u64,
    next: u64,
    state: u64 // 0 queued, 1 taken by the reactor (wake pending), 2 wake delivered
}
```

Invariants:

- **I1** One kernel registration per descriptor, **both directions**, made by the first waiter and
  kept for the descriptor's lifetime (Linux `EPOLLIN|EPOLLOUT|EPOLLRDHUP|EPOLLET`, Darwin
  `EVFILT_READ`+`EVFILT_WRITE` with `EV_CLEAR`). Removed only by `rt_fd_forget` on `host::close`.
  Nothing per-waiter ever touches the registration - that deletes `rt_os_wait_done`.
- **I2** A readiness event fires only its own direction's list (`EPOLLIN|RDHUP|HUP|ERR` → read,
  `EPOLLOUT|HUP|ERR` → write; `EVFILT_READ` → read, `EVFILT_WRITE` → write).
- **I3** Edge-triggered without lost wakeups: an edge with no waiter is stored as `READY` (1); the next
  arm consumes it and retries the operation instead of parking (Go's `pdReady`).
- **I4** The reactor marks every node it takes `state = 1` under the entry lock, wakes, then stores
  `state = 2`. A waiter leaving early (deadline/cancel) unlinks its node under the same lock, or -
  if the node was already taken - treats the wait as ready and does not free the node until
  `state == 2`. No wake is lost and no node is freed under the reactor.
- **I5** Reactor words are tagged: `entry | 1` → fd waiter entry; even non-zero → a timer's task
  (unchanged timer paths); 0 → the fence.

Table storage: scheduler block word **160** = fd directory (one 32 KiB `raw_map`, 4096 chunk
pointers), word **168** = directory lock. A chunk is 256 entries (one 8 KiB `raw_map`, zeroed,
never freed - entry addresses stay valid for epoll/kevent data). Capacity 2^20 descriptors; a
larger fd waits through `rt_os_poll_fd` on an offload (correct, just not reactor-parked).
Update the layout comment at runtime.grl 5876-5886:

```text
// 144 how many open task scopes of the external slot's holder hold it ...
// 160 the fd waiter directory (rt_fd_entry: 4096 chunk pointers, 0 until the first fd wait)
// 168 the directory's lock
```

---

## 2. C1 - runtime changes

### 2.1 `compiler/runtime.grl`: replace `rt_wait_fd` (8494-8537) with the waiter table

Delete `rt_wait_fd`; add this section in its place:

```grail
// ---- per-descriptor waiters ----
// One FdWait entry per descriptor number (docs: section "readiness"): a read list, a write list,
// the kernel interest and a lock. The platform registers a descriptor once, for both directions,
// edge-triggered (rt_os_fd_register), and its reactor fires one direction (rt_fd_fire). A reader
// and a writer on one socket therefore never see each other's registration.
fn rt_fd_entry(s: u64, fd: u64) -> u64 {
    if fd >= 1048576 {
        return 0;
    }
    mut dir := raw_atomic_load(s + 160);
    if dir == 0 {
        rt_spin_lock(s + 168);
        dir = raw_load(s + 160);
        if dir == 0 {
            dir = raw_map(32768);
            if rt_error(dir) != 0 {
                rt_spin_unlock(s + 168);
                return 0;
            }
            raw_atomic_store(s + 160, dir);
        }
        rt_spin_unlock(s + 168);
    }
    at := dir + rt_div(fd, 256) * 8;
    mut chunk := raw_atomic_load(at);
    if chunk == 0 {
        rt_spin_lock(s + 168);
        chunk = raw_load(at);
        if chunk == 0 {
            chunk = raw_map(8192);
            if rt_error(chunk) != 0 {
                rt_spin_unlock(s + 168);
                return 0;
            }
            raw_atomic_store(at, chunk);
        }
        rt_spin_unlock(s + 168);
    }
    return chunk + (fd % 256) * 32;
}
// The entry if one was ever made, without making one (close uses it).
fn rt_fd_peek(s: u64, fd: u64) -> u64 {
    if fd >= 1048576 {
        return 0;
    }
    dir := raw_atomic_load(s + 160);
    if dir == 0 {
        return 0;
    }
    chunk := raw_atomic_load(dir + rt_div(fd, 256) * 8);
    if chunk == 0 {
        return 0;
    }
    return chunk + (fd % 256) * 32;
}
// Queue `node` on direction `dir` (0 read, 1 write). 0: queued, park. 1: ready now - a stored edge
// was consumed, or the kernel will not watch this descriptor (a regular file is always ready) -
// so the caller retries its operation.
fn rt_fd_arm(s: u64, e: u64, fd: u64, dir: u64, node: u64) -> u64 {
    slot := e + dir * 8;
    rt_spin_lock(e + 24);
    if raw_load(e + 16) == 0 {
        interest := rt_os_fd_register(s, fd, e);
        if interest == 0 {
            rt_spin_unlock(e + 24);
            return 1;
        }
        raw_store(e + 16, interest);
    }
    head := raw_load(slot);
    if head == 1 {
        raw_store(slot, 0);
        rt_spin_unlock(e + 24);
        return 1;
    }
    raw_store(node + 8, head);
    raw_store(node + 16, 0);
    raw_atomic_store(slot, node);
    rt_spin_unlock(e + 24);
    return 0;
}
// Wake every waiter of one direction. `mark` 1 (the reactor) keeps an edge nobody was waiting for as
// READY; `mark` 0 (close) leaves the direction empty for the descriptor number's next owner.
fn rt_fd_fire(e: u64, dir: u64, mark: u64) -> u64 {
    slot := e + dir * 8;
    rt_spin_lock(e + 24);
    mut node := raw_load(slot);
    if node <= 1 {
        raw_store(slot, mark);
        rt_spin_unlock(e + 24);
        return 0;
    }
    raw_store(slot, 0);
    mut p := node;
    while p != 0 {
        raw_store(p + 16, 1);
        p = raw_load(p + 8);
    }
    rt_spin_unlock(e + 24);
    while node != 0 {
        // `next` and `task` are read before the wake: a woken waiter may free its node at state 2.
        next := raw_load(node + 8);
        rt_wake(raw_load(node));
        raw_atomic_store_release(node + 16, 2);
        node = next;
    }
    return 0;
}
// Take `node` back after a deadline or a cancellation. 1: unlinked, nobody will wake it. 0: the
// reactor took it first - the descriptor is ready and a wake is (or was) on its way.
fn rt_fd_unlink(e: u64, dir: u64, node: u64) -> u64 {
    slot := e + dir * 8;
    rt_spin_lock(e + 24);
    if raw_load(node + 16) != 0 {
        rt_spin_unlock(e + 24);
        return 0;
    }
    mut prev := 0;
    mut p := raw_load(slot);
    while p != node {
        prev = p;
        p = raw_load(p + 8);
    }
    if prev == 0 {
        raw_store(slot, raw_load(node + 8));
    } else {
        raw_store(prev + 8, raw_load(node + 8));
    }
    rt_spin_unlock(e + 24);
    return 1;
}
// A descriptor is being closed: drop its registration and release its waiters (they retry and
// see EBADF), so the number's next owner starts clean. Called by f_host_close before close(2).
fn rt_fd_forget(fd: u64) -> u64 {
    s := raw_atomic_load(raw_state() + 72);
    if (s == 0) || (raw_load(s + 40) == 0) {
        return 0;
    }
    e := rt_fd_peek(s, fd);
    if e == 0 {
        return 0;
    }
    rt_spin_lock(e + 24);
    if raw_load(e + 16) != 0 {
        rt_os_fd_unregister(s, fd);
        raw_store(e + 16, 0);
    }
    rt_spin_unlock(e + 24);
    rt_fd_fire(e, 0, 0);
    rt_fd_fire(e, 1, 0);
    return 0;
}

// Wait until `fd` is ready for `events` (1 readable, 4 writable) or the monotonic clock reaches
// `deadline_ns` (0: no deadline). 0: ready - or worth retrying the operation; 3: the deadline
// passed; 4: the task's scope was cancelled (the codes rt_park_until uses). A green task parks on
// its descriptor's entry and, with a deadline, on a reactor timer for what is left; a thread (plain
// or thread-per-task) blocks in rt_os_poll_fd; where the platform has no readiness source (Windows)
// a task offloads rt_os_poll_fd, so its worker keeps running other tasks. Nothing polls on a clock.
fn rt_wait_fd_until(fd: u64, events: u64, deadline_ns: u64) -> u64 {
    t := rt_current();
    if (t == 0) || (rt_task_threads() != 0) {
        return rt_os_poll_fd(fd, events, deadline_ns);
    }
    token := raw_load(t + 72);
    if raw_atomic_load(token) != 0 {
        return 4;
    }
    if rt_os_ready() == 0 {
        return rt_offload(rt_os_poll_fd, fd, events, deadline_ns);
    }
    s := rt_sched();
    e := rt_fd_entry(s, fd);
    if e == 0 {
        return rt_offload(rt_os_poll_fd, fd, events, deadline_ns);
    }
    mut dir := 0;
    if (events & 4) != 0 {
        dir = 1;
    }
    node := rt_alloc(24);
    raw_store(node, t);
    // Set before arming: rt_cancel wakes every task that has word 128 set (8202-8211).
    raw_atomic_store(t + 128, 1);
    if rt_fd_arm(s, e, fd, dir, node) != 0 {
        raw_atomic_store(t + 128, 0);
        rt_free(node);
        return 0;
    }
    mut code := 0;
    loop {
        if raw_atomic_load(node + 16) != 0 {
            break; // the reactor took the node: ready
        }
        if raw_atomic_load(token) != 0 {
            code = 4;
            break;
        }
        mut timed := false;
        if deadline_ns != 0 {
            now := f_host_now_ns();
            if deadline_ns <= now {
                code = 3;
                break;
            }
            // What is left, rounded up to the reactor timer's millisecond; re-armed per pass, as
            // rt_sleep_for does, so an early wake never sleeps on a timer that already fired.
            timed = rt_os_timer(s, t, rt_div(deadline_ns - now + 999999, 1000000)) == 0;
            if !timed {
                rt_yield();
                continue;
            }
        }
        rt_suspend(t);
        if timed {
            rt_os_timer_done(s, t);
        }
    }
    if (code != 0) && (rt_fd_unlink(e, dir, node) == 0) {
        code = 0; // the descriptor became ready as the deadline or the cancellation landed
    }
    // The node is the reactor's until it has delivered its wake (I4).
    while raw_atomic_load(node + 16) == 1 {
        rt_syscall_low(24, 0, 0, 0);
    }
    raw_atomic_store(t + 128, 0);
    // A wake that raced the one that ended the wait (the timer, or the reactor's when the loop saw
    // state 1 before suspending). Every park site re-checks its condition after rt_suspend
    // (rt_park_until 3692, rt_sleep_for 4736), so a wake landing after this point is benign.
    raw_atomic_cas(t + 24, 3, 0);
    rt_free(node);
    return code;
}
fn f_host_wait_fd_until(fd: u64, events: u64, deadline_ns: u64) -> u64 {
    return rt_wait_fd_until(fd, events, deadline_ns);
}
// The monotonic clock in nanoseconds: the deadline scale of host::wait_fd_until.
fn f_host_now_ns() -> u64 {
    spec := rt_alloc(16);
    rt_syscall_low(228, 1, spec, 0);
    ns := raw_load(spec) * 1000000000 + raw_load(spec + 8);
    rt_free(spec);
    return ns;
}
```

Callers (same semantics: non-zero = give up, which was only ever cancellation):

| Line | Before | After |
|------|--------|-------|
| 8663 | `if rt_wait_fd(fd, 1) != 0 {` | `if rt_wait_fd_until(fd, 1, 0) != 0 {` |
| 8694 | `if rt_wait_fd(fd, 4) != 0 {` | `if rt_wait_fd_until(fd, 4, 0) != 0 {` |
| 9336 | `if rt_wait_fd(fd, 1) != 0 {` | `if rt_wait_fd_until(fd, 1, 0) != 0 {` |
| 9380 | `if rt_wait_fd(fd, 4) != 0 {` | `if rt_wait_fd_until(fd, 4, 0) != 0 {` |

`f_host_close` (8708): call `rt_fd_forget(fd);` as its first statement. The same in every other
runtime close of a descriptor a task may have waited on (`rt_win_sock_close` is covered by 2.4).

Update the thread-per-task comment at 5815-5818: `rt_wait_fd` no longer "returns immediately" - a
thread-per-task wait blocks its own thread in `rt_os_poll_fd`, which is what makes a deadline hold
in that mode.

### 2.2 `compiler/os-linux.grl`

Delete `rt_os_wait_fd` (589-612) and `rt_os_wait_done` (613-616). Add:

```grail
// The registration every descriptor gets the first time a task waits on it: both directions,
// edge-triggered, for as long as the descriptor lives; the data word is its FdWait entry with bit 0
// set. EEXIST means a registration survived a close this runtime did not see (a close through
// libc): it is replaced. Answers the interest, or 0 when epoll will not watch the descriptor (EPERM:
// a regular file, which is always ready).
fn rt_os_fd_register(s: u64, fd: u64, e: u64) -> u64 {
    interest := 2147491845; // EPOLLET (1 << 31) | EPOLLRDHUP (8192) | EPOLLOUT (4) | EPOLLIN (1)
    epoll := raw_load(s + 40);
    ev := rt_alloc(16);
    raw_store(ev, interest);
    rt_os_epoll_data(ev, e + 1);
    mut r := rt_syscall4(233, epoll, 1, fd, ev);
    if r == ERR_EEXIST {
        r = rt_syscall4(233, epoll, 3, fd, ev);
    }
    rt_free(ev);
    if rt_error(r) != 0 {
        return 0;
    }
    return interest;
}
fn rt_os_fd_unregister(s: u64, fd: u64) -> u64 {
    rt_syscall4(233, raw_load(s + 40), 2, fd, 0);
    return 0;
}
// epoll_event's data word: packed after the 32-bit mask on x86-64, at +8 on the other targets.
fn rt_os_epoll_data(ev: u64, word: u64) -> u64 {
    if raw_target() == 0 {
        raw_store(ev + 4, word);
    } else {
        raw_store(ev + 8, word);
    }
    return 0;
}
// A timer's timerfd: one-shot, its data word the task itself (even, so the reactor wakes it).
fn rt_os_arm_task(s: u64, fd: u64, task: u64) -> u64 {
    ev := rt_alloc(16);
    raw_store(ev, 1073741825); // EPOLLONESHOT | EPOLLIN
    rt_os_epoll_data(ev, task);
    r := rt_syscall4(233, raw_load(s + 40), 1, fd, ev);
    rt_free(ev);
    if rt_error(r) != 0 {
        return 1;
    }
    return 0;
}
// A thread's wait (or an offloaded one): ppoll for what is left of the deadline. 0 ready (or an
// error the operation will report), 3 the deadline passed.
fn rt_os_poll_fd(fd: u64, events: u64, deadline_ns: u64) -> u64 {
    fds := rt_alloc(8);
    spec := rt_alloc(16);
    mut code := 3;
    loop {
        raw_store(fds, (fd & 4294967295) + events * 4294967296);
        mut timeout := 0;
        if deadline_ns != 0 {
            now := f_host_now_ns();
            if deadline_ns <= now {
                break;
            }
            left := deadline_ns - now;
            raw_store(spec, rt_div(left, 1000000000));
            raw_store(spec + 8, left % 1000000000);
            timeout = spec;
        }
        r := rt_syscall4(271, fds, 1, timeout, 0);
        if r == ERR_EINTR {
            continue;
        }
        if r != 0 {
            code = 0;
            break;
        }
    }
    rt_free(spec);
    rt_free(fds);
    return code;
}
```

`rt_os_timer` (619-639): line 633 `if rt_os_wait_fd(s, fd, 1, task) != 0 {` →
`if rt_os_arm_task(s, fd, task) != 0 {`. `rt_os_timer_done` (640-648): line 643
`rt_os_wait_done(s, fd);` → `rt_os_fd_unregister(s, fd);`.

Reactor loop (558-588), replace the body of `while i < n` (572-582):

```grail
                mut base := events + i * width;
                mut at := base + 8;
                if width == 12 {
                    at = base + 4;
                }
                word := raw_load(at);
                if word == 0 {
                    rt_syscall(0, raw_load(s + 48), scratch, 8); // the fence
                } else if (word & 1) != 0 {
                    mask := raw_load(base) & 4294967295;
                    if (mask & 8217) != 0 {
                        rt_fd_fire(word - 1, 0, 1); // EPOLLIN | EPOLLERR | EPOLLHUP | EPOLLRDHUP
                    }
                    if (mask & 28) != 0 {
                        rt_fd_fire(word - 1, 1, 1); // EPOLLOUT | EPOLLERR | EPOLLHUP
                    }
                } else {
                    rt_wake(word); // a timer's task
                }
```

Update the section comment at 517-520 to state I1/I5. Add `fdatasync` to the syscall translation
next to fsync (136-142):

```grail
    // fdatasync(2): 75 on x86-64, 83 on the generic table (aarch64 and riscv64).
    if n == 75 {
        return raw_syscall(83, a, b, c);
    }
```

and `rt_os_random` (C5) next to `rt_ready` (1258).

### 2.3 `compiler/darwin.grl`

Delete `rt_os_wait_fd` (517-534); `rt_os_wait_done` (535-547) becomes `rt_os_fd_unregister` with
the same body (delete both filters - correct **only** on close). Add:

```grail
// Both filters at once, EV_ADD|EV_CLEAR|EV_RECEIPT (1 | 32 | 64): edge-triggered, kept until close,
// udata the FdWait entry with bit 0 set. EV_RECEIPT answers one record per change (EV_ERROR with
// `data` the errno, 0 on success), so a descriptor that takes only one filter still registers it.
fn rt_os_fd_register(s: u64, fd: u64, e: u64) -> u64 {
    kq := raw_load(s + 40);
    ev := rt_alloc(128);
    rt_os_kevent_set(ev, fd, rt_os_evfilt_read(), 97, 0, 0, e + 1);
    rt_os_kevent_set(ev + 32, fd, rt_os_evfilt_write(), 97, 0, 0, e + 1);
    n := rt_os_kevent(kq, ev, 2, ev + 64, 2, 0);
    mut interest := 0;
    if negative(n) == 0 {
        mut i := 0;
        while i < n {
            at := ev + 64 + i * 32;
            if raw_load(at + 16) == 0 {
                if (raw_load(at + 8) & 65535) == 65535 {
                    interest = interest | 1; // EVFILT_READ (-1)
                } else {
                    interest = interest | 2; // EVFILT_WRITE (-2)
                }
            }
            i += 1;
        }
    }
    rt_free(ev);
    return interest;
}
fn rt_os_poll_fd(fd: u64, events: u64, deadline_ns: u64) -> u64 {
    fds := rt_alloc(8);
    mut code := 3;
    loop {
        raw_store(fds, (fd & 4294967295) + events * 4294967296);
        mut ms := 4294967295; // -1 as an int: no timeout
        if deadline_ns != 0 {
            now := f_host_now_ns();
            if deadline_ns <= now {
                break;
            }
            ms = rt_div(deadline_ns - now + 999999, 1000000);
        }
        r := rt_os_result(raw_import("poll", fds, 1, ms));
        if r == ERR_EINTR {
            continue;
        }
        if r != 0 {
            code = 0;
            break;
        }
    }
    rt_free(fds);
    return code;
}
```

Reactor loop (497-516), replace 505-509:

```grail
                at := events + i * 32;
                word := raw_load(at + 24);
                if (word & 1) != 0 {
                    filter := raw_load(at + 8) & 65535;
                    if filter == 65535 {
                        rt_fd_fire(word - 1, 0, 1); // EVFILT_READ, EV_EOF included
                    } else if filter == 65534 {
                        rt_fd_fire(word - 1, 1, 1); // EVFILT_WRITE
                    }
                } else if word != 0 {
                    rt_wake(word); // EVFILT_TIMER's task
                }
```

Timers (`EVFILT_TIMER`, udata = task, 548-574) are unchanged. Comment at 438-443: "EVFILT_READ and
EVFILT_WRITE are registered once per descriptor with EV_CLEAR ...". Syscall translation in
`rt_call` next to `n == 74` (333-335):

```grail
    if n == 75 {
        // fdatasync: macOS fsync does not flush the drive's cache; F_FULLFSYNC (51) does. A file
        // system without it (ENOTSUP) gets fsync, which is all it can give.
        r := rt_os_result(raw_import("fcntl", a, 51, 0));
        if negative(r) == 0 {
            return r;
        }
        return rt_os_result(raw_import("fsync", a, 0, 0));
    }
```

### 2.4 `compiler/os-windows.grl`: one operation record per direction

The completion port stays the reactor and `rt_os_ready` stays 0. Two changes:

**(a) Split the record.** The read direction keeps the existing record at `+32` (recv, connect);
the write direction (send) gets an identical record at `+384`; the waiter entry sits at `+520`
(`FdWait`: +520 read list, +528 write list, +536 interest = claimed bits, +544 lock). All within
`rt_win_entry_size` 640 (437); kind 1 uses nothing past `rt_win_addrs` (160) + 32 today. Re-express
the offsets relative to a record base:

```grail
const rt_win_rd: u64 = 32;   // read record: recv, connect, accept
const rt_win_wr: u64 = 384;  // write record: send
const rt_win_waits: u64 = 520;
// Inside a record (the read record's absolute offsets are these plus 32, exactly as today):
const rt_win_ov: u64 = 0;
const rt_win_bytes: u64 = 40;
const rt_win_error: u64 = 48;
const rt_win_op: u64 = 56;
const rt_win_buf: u64 = 64;
const rt_win_len: u64 = 72;
const rt_win_event: u64 = 80;
const rt_win_pending: u64 = 88;
const rt_win_wsabuf: u64 = 96;
const rt_win_flags: u64 = 112;
const rt_win_out: u64 = 120;
```

Every `entry + rt_win_X` in 791-1150 becomes `rec + rt_win_X` with `rec := entry + rt_win_rd`
(recv 942-956, connect 1073, accept) or `rec := entry + rt_win_wr` (send 957-971).
`rt_win_sock_setup` (791-801) creates **two** events, one per record (`rec + rt_win_event` and
`rec + rt_win_ov + 24`); `rt_win_sock_close` (850-864) closes both and calls
`rt_fd_fire(entry + rt_win_waits, 0, 0)` / `(…, 1, 0)` before `closesocket`.
`rt_win_sock_wait`/`rt_win_sock_await` (877-897) take `rec`; `rt_win_sock_result` (901-910) reads
`rec + rt_win_op`.

**(b) Claim with a CAS and park, never spin** - replace `rt_win_sock_issue` (911-926):

```grail
// Claims direction `dir`'s record (0 read, 1 write) and fills it for one operation. A reader and a
// writer use different records and never wait for each other; a second operation in the same
// direction (two tasks reading one socket) parks on the descriptor's waiter list until the first
// completes (rt_win_sock_await fires it), instead of spinning its worker.
fn rt_win_sock_issue(entry: u64, dir: u64, op: u64, buf: u64, len: u64) -> u64 {
    rec := rt_win_record(entry, dir);
    waits := entry + rt_win_waits;
    while raw_atomic_cas(rec + rt_win_pending, 0, 1) != 0 {
        t := rt_current();
        if t == 0 {
            rt_syscall(24, 0, 0, 0); // a plain thread: no task to park
            continue;
        }
        node := rt_alloc(24);
        raw_store(node, t);
        if rt_fd_arm(0, waits, 0, dir, node) == 0 {
            rt_suspend(t);
        }
        while raw_atomic_load(node + 16) == 1 {
            rt_syscall(24, 0, 0, 0);
        }
        rt_free(node);
    }
    raw_store(rec + rt_win_op, op);
    raw_store(rec + rt_win_buf, buf);
    raw_store(rec + rt_win_len, len);
    raw_store(rec + rt_win_bytes, 0);
    raw_store(rec + rt_win_error, 0);
    raw_store(rec + rt_win_flags, 0);
    return rec;
}
fn rt_win_record(entry: u64, dir: u64) -> u64 {
    if dir == 0 {
        return entry + rt_win_rd;
    }
    return entry + rt_win_wr;
}
// Windows' rt_fd_arm never registers anything with a kernel: interest is set at enrol.
fn rt_os_fd_register(s: u64, fd: u64, e: u64) -> u64 {
    return 3;
}
fn rt_os_fd_unregister(s: u64, fd: u64) -> u64 {
    return 0;
}
```

Every place that enrols a socket (`rt_win_socket` 838 and the accept path 1136-1150): after
`rt_win_enrol`, `raw_store(entry + rt_win_waits + 16, 3)`, so `rt_fd_arm` never calls the stub. Release: wherever `pending` is cleared
(`rt_win_sock_await` 895, `rt_win_sock_submitted` 939, `rt_win_sock_close` 853), follow with
`rt_fd_fire(entry + rt_win_waits, dir, 1)` (the READY mark covers the claim/arm race: a release
that lands between a failed CAS and the arm is consumed by the arm, and the loop CASes again).
Rewrite the comment at 911-913 accordingly.

**(c) `rt_os_poll_fd` for `host::wait_fd_until`** - replace `rt_os_wait_fd`/`rt_os_wait_done`
(2655-2660):

```grail
// WSAPoll on the task's own thread (rt_wait_fd_until offloads this). A slice of at most 50 ms
// bounds how late a cancellation is noticed; the thread sleeps in the kernel between slices, so an
// idle wait costs no CPU. A file or pipe has no readiness here: its operation is itself offloaded.
fn rt_os_poll_fd(fd: u64, events: u64, deadline_ns: u64) -> u64 {
    entry := rt_win_entry(fd);
    if (entry == 0) || (raw_load(entry + 8) != rt_win_kind_socket) {
        return 0;
    }
    // WSAPOLLFD {SOCKET fd; SHORT events; SHORT revents}; POLLRDNORM 256, POLLWRNORM 16.
    p := rt_alloc(16);
    mut want := 256;
    if (events & 4) != 0 {
        want = 16;
    }
    t := rt_current();
    mut code := 3;
    loop {
        raw_store(p, raw_load(entry + 16));
        raw_store(p + 8, want);
        mut slice := 50;
        if deadline_ns != 0 {
            now := f_host_now_ns();
            if deadline_ns <= now {
                break;
            }
            left := rt_div(deadline_ns - now + 999999, 1000000);
            if left < slice {
                slice = left;
            }
        }
        r := raw_win32(WSAPoll, p, 1, slice) & 4294967295;
        if r != 0 {
            code = 0; // ready, or SOCKET_ERROR: the operation reports the error
            break;
        }
        if (t != 0) && (raw_atomic_load(raw_load(t + 72)) != 0) {
            code = 4;
            break;
        }
    }
    rt_free(p);
    return code;
}
```

WSAPoll does not report a failed non-blocking connect before Windows 10 2004; `net` connects with
`ConnectEx` (overlapped) and never waits for readiness, and `lib/socket.grl` is libc/Linux-only, so
no caller depends on it. Follow-up (not in this plan): `ProcessSocketNotifications` (Windows 11 /
Server 2022) would give IOCP-native readiness and drop the 50 ms slice.

Also: `n == 74` (1261-1263) currently `return 0` - a silent durability no-op. Replace with:

```grail
    if (n == 74) || (n == 75) {
        if raw_win32(FlushFileBuffers, rt_win_handle(a)) == 0 {
            return rt_win_errno();
        }
        return 0;
    }
```

and in `rt_rename` (1454) pass `9` (`MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`) instead of
`1`, which is Windows' durable rename (no directory handle to fsync).

### 2.5 `compiler/native.grl`

- Host table (72081 block): `host_fn(&mut c, "wait_fd_until", 0);`, `host_fn(&mut c, "now_ns", 0);`,
  `host_fn(&mut c, "random_u64", 0);`, `host_fn(&mut c, "sync_fd", 0);`, `host_fn(&mut c, "sync_dir", 0);`
- Parameters in `host_fn` (before `count :=` at 65082):

```grail
    if same(name, "wait_fd_until") {
        for i in 3 {
            c.params.push(0);
        }
    }
    if same(name, "sync_fd") {
        c.params.push(0);
        c.params.push(0);
    }
    if same(name, "sync_dir") {
        c.params.push(4);
    }
```

- Effect roots `fx_is_block_root` (34020-34027): replace `copy_bytes("rt_wait_fd")` with
  `copy_bytes("rt_wait_fd_until")`, add `copy_bytes("rt_os_poll_fd")`, `copy_bytes("f_host_sync_fd")`,
  `copy_bytes("f_host_sync_dir")`.
- Win32 imports: `win32_is_winsock` (4790) add `same(name, "WSAPoll")`; `win32_arity` (4814) add
  `WSAPoll` → 3, `FlushFileBuffers` → 1, `SystemFunction036` → 2; `win32_dll` (4752) add
  `if same(name, "SystemFunction036") { return copy_bytes("advapi32"); }`.

---

## 3. C2 - `lib/socket.grl`: event-driven waits

Delete: `c_poll` (35), `POLLIN`/`POLLOUT` (52-53), the `ready` busy loop (203-226, the
`host::sleep_ms(1)` at 224), and every `c_close` call (320, 327, 333, 339, 369, 385, 396) plus the
`c_close` extern (38) - a close must go through `host::close` so `rt_fd_forget` sees it (I1).
Module comment (14-17): "every wait parks the task on the runtime's reactor until the descriptor is
ready or the deadline passes; nothing polls".

```grail
const READABLE: u64 = 1;
const WRITABLE: u64 = 4;
const ECANCELED: u64 = 125;
const ECONNABORTED: u64 = 103;

// The monotonic deadline `timeout_ms` from now, in nanoseconds; 0 - no deadline - for 0.
fn deadline_after(timeout_ms: u64) -> u64 {
    if timeout_ms == 0 {
        return 0;
    }
    return host::now_ns() + timeout_ms * 1000000;
}

// Parks this task until `fd` is ready for `events` (READABLE or WRITABLE) or `deadline_ns` passes.
// The runtime's reactor wakes it: no slice, no sleep, no CPU while it waits.
fn ready(fd: u64, events: u64, deadline_ns: u64) -> io::Error!() {
    code := host::wait_fd_until(fd, events, deadline_ns);
    if code == 0 {
        return ();
    }
    if code == 3 {
        return failure(ETIMEDOUT);
    }
    return failure(ECANCELED);
}
```

`connect` (318-338), inside `if errno == EINPROGRESS || errno == EALREADY || errno == EINTR {`
(a typed match on the `E!T`, as the module already writes them):

```grail
            // A non-blocking connect reports its result through writability and SO_ERROR.
            match ready(fd.u64(), WRITABLE, deadline_after(timeout_ms)) {
                e: io::Error => {
                    host::close(fd.u64());
                    return e;
                },
                _ => {}
            }
            pending := pending_error(fd.u64());
            if pending != 0 {
                host::close(fd.u64());
                return failure(pending.u64());
            }
            if !connected(fd.u64()) {
                host::close(fd.u64());
                return failure(ENOTCONN);
            }
```

`Stream::read` (444-457), `read_all` (459-475), `Listener::accept` (528-551), `Datagram::recv_packet`
(589-611): try the operation first, wait only on EAGAIN. That order is required by edge triggering
(I3) and also fixes a latent bug: the old `read` called `host::read_fd` after `poll`, which parks
again **without** the caller's deadline on a spurious readiness.

```grail
    // Reads up to `buffer.len()` bytes; 0 means the peer closed the connection, or nothing arrived
    // within `timeout_ms` (0 waits for good).
    pub fn read(&mut self, buffer: &mut u8[], timeout_ms: u64) -> u64 {
        deadline := deadline_after(timeout_ms);
        loop {
            mut got: i64 = 0;
            unsafe {
                got = c_recvfrom(self.fd.i32(), buffer, 0, CMutPtr::null(), CMutPtr::null());
            }
            if got >= 0 {
                return got.u64();
            }
            errno := errno_now();
            if errno == EINTR {
                continue;
            }
            if errno != EAGAIN {
                return 0;
            }
            ready(self.fd, READABLE, deadline) ?? return 0;
        }
    }

    // Every byte until the peer closes the connection or `timeout_ms` passes with nothing arriving.
    pub fn read_all(&mut self, timeout_ms: u64) -> u8[] {
        mut out := u8[];
        mut chunk := u8[0; 4096];
        loop {
            count := self.read(&mut chunk, timeout_ms);
            if count == 0 {
                return out;
            }
            for i in count {
                out.push(chunk[i]);
            }
        }
    }
```

```grail
    // Waits for the next connection, for at most `timeout_ms` (0 waits for good).
    pub fn accept(&self, timeout_ms: u64) -> io::Error!Stream {
        deadline := deadline_after(timeout_ms);
        loop {
            mut peer := u8[0; 28];
            mut length := u8[0; 4];
            length[0] = 28;
            mut fd: i32 = 0;
            unsafe {
                fd = c_accept4(self.fd.i32(), peer.cptr_mut(), length.cptr_mut(), (SOCK_NONBLOCK + SOCK_CLOEXEC).i32());
            }
            if fd >= 0 {
                return Stream { fd: fd.u64() };
            }
            errno := errno_now();
            if errno == EINTR || errno == ECONNABORTED {
                continue;
            }
            if errno != EAGAIN {
                return failure(errno);
            }
            ready(self.fd, READABLE, deadline)?;
        }
    }
```

```grail
    // One datagram and its sender, or none when nothing arrived within `timeout_ms`.
    pub fn recv_packet(&self, buffer: &mut u8[], timeout_ms: u64) -> Packet? {
        deadline := deadline_after(timeout_ms);
        loop {
            mut source := u8[0; 28];
            mut length := u8[0; 4];
            length[0] = 28;
            mut got: i64 = 0;
            unsafe {
                got = c_recvfrom(self.fd.i32(), buffer, 0, source.cptr_mut(), length.cptr_mut());
            }
            if got >= 0 {
                from := decode(&source) ?? return None;
                return Some(Packet { count: got.u64(), from: from, port: decode_port(&source) });
            }
            errno := errno_now();
            if errno == EINTR {
                continue;
            }
            if errno != EAGAIN {
                return None;
            }
            ready(self.fd, READABLE, deadline) ?? return None;
        }
    }
```

Behaviour change to note in CHANGELOG: `timeout_ms == 0` now waits for good on every call (it was
"poll once" for `read`/`accept`/`recv_packet` and "forever" only in `connect`'s doc). No in-tree
caller passes 0 (`rg '\.(read|accept|recv_from|recv_packet|read_all)\([^)]*, 0\)' lib borg tools`).

`lib/time.grl` (same commit): `now()` and `elapsed_ns()` read `host::now_ns()` instead of
`host::now_ms() * 1000000`; add

```grail
    // An instant on the monotonic clock's nanosecond scale (host::now_ns), e.g. a deadline a caller
    // computed itself.
    pub fn at_ns(nanos: u64) -> Instant {
        return Instant { nanos: nanos };
    }
    pub fn nanos(&self) -> u64 {
        return self.nanos;
    }
```

---

## 4. C3 - `lib/chan.grl`

### 4.1 Slot stride: verified decision - keep the one-word slot; neither `size_of<T>()` stride nor `requires size_of<T>() <= 8`

What the compiler actually does with `ptr_from_addr(T, base + SLOTS + 16 * index + 8).write(value)`
(chan.grl 236, read at 280 and 343):

- `ptr_stride` (native.grl 52533-52547) and `ptr_width` (52789-52800): a raw pointer's element is
  the natural width of a sized integer, or **one word for everything else** ("a record, vector or
  string value is a pointer to its own storage").
- `ptr_store` (52765-52788): a **framed** value (fixed array, SIMD vector, plain struct -
  `framable_now` 36256-36264) is first `frame_box`ed, and the **box pointer** is the word stored;
  `ptr_load` (52738-52748) unboxes into the frame and frees the box.

So the 16-byte slot `{stamp, value word}` is already correct for every `T` the compiler accepts:
a `Channel<[4]f32>` or `Channel<PlainStruct>` stores a box pointer, never 16+ bytes - there is no
overflow into the next stamp. The two proposed alternatives are both wrong here:

- **`size_of<T>()` stride**: `ct_layout` (26823-26877) refuses managed types (`fail(... "size_of and
  align_of take a scalar, fixed array, pointer, handle, extern \"C\" record, or struct")` at 26876)
  → `Channel<string>`, `Channel<u8[]>`, `Channel<SomeEnum>` would stop compiling; and for a
  non-framed record it answers `count * 8` (26874) - the body size, not the one word the slot
  holds - so the stride would be wrong anyway.
- **`requires size_of<T>() <= 8`**: same refusal for managed `T`; and a `requires` the prover cannot
  discharge is checked at run time through `rt_refine` (native-cases note at line 21498), so it is
  not a compile-time guard.

What does fit: name the contract and stop hand-computing it, and make large values explicit.

```grail
// Slot `index`'s value word. One word per slot whatever `T` is: a raw pointer's element is one word
// (native.grl ptr_stride/ptr_width), and a framed value - an array, a plain struct - is boxed into
// it on write and unboxed on read (ptr_store/ptr_load). A large value sent often is better sent as
// `^T`: one explicit box the receiver keeps, instead of a box made and freed per hand-off.
fn value_at(&self, index: u64) -> *mut T {
    return (self.base + SLOTS + 16 * index + 8).mut_ptr<T>();
}
```

(`Channel<^T>` needs no separate type: `^T` is one word, so it is the zero-copy fast path as-is.)
Found while verifying, recorded as follow-up, not fixed here: `ptr_width` refuses float pointees
(52791-52795), so `Channel<f32>`/`Channel<f64>` do not compile today; send `.bits()` through a
`Channel<u64>` until `ptr_load`/`ptr_store` move float bit patterns.

### 4.2 New API

```grail
use time;

// Why a send handed its value back.
pub enum Refused<T> { Full(T), Closed(T), TimedOut(T), Cancelled(T) }

// What `select2` received.
pub enum Selected2<A, B> { First(A), Second(B), Closed }

// What `select_any` received: the value and the index of the channel it came from.
pub struct Picked<T> {
    pub index: u64,
    pub value: T
}

// How long one receive or send may wait.
enum Patience { Never, Forever, Until(time::Instant) }
```

`Channel<T>` gains one field, `selectors: Mutex<u64[]>` (the addresses of parked `Selector`s,
initialised `Mutex::new(u64[])` in `Channel::bounded`), and the constructor is spelled
`Channel::bounded` (spec §2.3).

```grail
// A select's parking place. A channel it watches fires it on every hand-off and on close.
struct Selector {
    gate: Mutex<u64>,
    wake: Condition
}
impl Selector {
    fn fire(&self) {
        self.gate.lock_with(0, bump);
        self.wake.notify_all();
    }
}
fn selector_at<a>(at: u64) -> &a Selector {
    unsafe {
        return at.ptr<Selector>().as_ref();
    }
}
fn add_selector(list: &mut u64[], at: u64) -> u64 {
    list.push(at);
    return 0;
}
fn remove_selector(list: &mut u64[], at: u64) -> u64 {
    for i in list.len() {
        if list[i] == at {
            list[i] = list[list.len() - 1];
            list.pop();
            return 0;
        }
    }
    return 0;
}
fn fire_selectors(list: &mut u64[], unused: u64) -> u64 {
    for i in list.len() {
        selector_at(list[i]).fire();
    }
    return 0;
}
```

Lock order is channel `selectors` → selector `gate`, never the reverse (a selector registers and
unregisters without holding its gate), so no deadlock. A selector lives on `select*`'s stack: it is
unregistered (under the channel's `selectors` lock) before the frame returns, and `fire` runs only
under that lock, so no channel touches a dead selector.

`wake_receiver` (189-194) and `close` (210-217) also fire selectors; a parked selector counts
itself in `WAITING_RECEIVERS`, so the existing fast-path check (`!= 0`) covers it and an
uncontended hand-off still never locks anything:

```grail
    fn wake_receiver(&self) {
        if self.cell(WAITING_RECEIVERS).load() != 0 {
            self.gate.lock_with(0, bump);
            self.receivers.notify_one();
            self.selectors.lock_with(0, fire_selectors);
        }
    }
    // No more values will be sent: waiting senders, receivers and selects wake.
    pub fn close(&self) {
        was := self.cell(TAIL).fetch_or(self.mark);
        if (was & self.mark) == 0 {
            self.gate.lock_with(0, bump);
            self.receivers.notify_all();
            self.senders.notify_all();
            self.selectors.lock_with(0, fire_selectors);
        }
    }
    pub fn is_closed(&self) -> bool {
        return (self.cell(TAIL).load() & self.mark) != 0;
    }
    fn watch_recv(&self, at: u64) {
        self.cell(WAITING_RECEIVERS).fetch_add(1);
        self.selectors.lock_with(at, add_selector);
    }
    fn unwatch_recv(&self, at: u64) {
        self.selectors.lock_with(at, remove_selector);
        self.cell(WAITING_RECEIVERS).fetch_sub(1);
    }
    fn park_receiver_until(&self, deadline: time::Instant) -> time::WaitError!() {
        self.cell(WAITING_RECEIVERS).fetch_add(1);
        defer self.cell(WAITING_RECEIVERS).fetch_sub(1);
        seen := self.gate.lock_with(0, peek);
        if !self.can_recv() {
            self.receivers.wait_until(&self.gate, deadline, seen, |g: &u64, was: &u64| g.* != was.*, idle)?;
        }
        return ();
    }
    fn park_sender_until(&self, deadline: time::Instant) -> time::WaitError!() {
        self.cell(WAITING_SENDERS).fetch_add(1);
        defer self.cell(WAITING_SENDERS).fetch_sub(1);
        seen := self.gate.lock_with(0, peek);
        if !self.can_send() {
            self.senders.wait_until(&self.gate, deadline, seen, |g: &u64, was: &u64| g.* != was.*, idle)?;
        }
        return ();
    }
```

(`peek`/`bump` become `g.*` / `g.* = g.*.wrap_add(1);`; the existing `park_receiver`/`park_sender`
closures become `|g: &u64, was: &u64| g.* != was.*`.)

The existing `send`/`recv` loops (223-302) become one core each, parameterised by `Patience`; the
spin/watch/snooze/park structure and every memory ordering are unchanged - only the "park" step
branches, and `Never` answers instead of spinning:

```grail
impl<T: Owned> Channel<T> {
    fn recv_with(&self, patience: Patience) -> time::WaitError!T? {
        waits := match patience { .Never => false, _ => true };
        mut step := 0;
        mut head := self.cell(HEAD).load_relaxed();
        loop {
            index := head & (self.mark - 1);
            stamp := self.cell(STAMPS + index).load_acquire();
            if stamp == head.wrap_add(1) {
                seen := self.cell(HEAD).compare_exchange(head, self.next(head, index));
                if seen == head {
                    mut v: T? = None;
                    unsafe {
                        v = Some(self.value_at(index).read());
                    }
                    self.cell(STAMPS + index).store_release(head.wrap_add(self.lap));
                    self.wake_sender();
                    return v;
                }
                head = seen;
                step = spin(step);
                continue;
            }
            if stamp == head {
                // The slot is free this lap: empty, unless a sender has claimed it.
                if waits && step <= SPIN_LIMIT {
                    step = self.watch(STAMPS + index, stamp, step);
                } else {
                    fence();
                    tail := self.cell(TAIL).load_relaxed();
                    if tail.wrap_sub(tail & self.mark) == head {
                        if (tail & self.mark) != 0 {
                            return None;
                        }
                        match patience {
                            .Never => {
                                return None;
                            },
                            .Forever => {
                                if step > PATIENCE {
                                    self.park_receiver();
                                    step = 0;
                                } else {
                                    step = snooze(step);
                                }
                            },
                            .Until(deadline) => {
                                if step > PATIENCE {
                                    self.park_receiver_until(deadline)?;
                                    step = 0;
                                } else {
                                    step = snooze(step);
                                }
                            }
                        }
                    } else {
                        step = snooze(step); // a sender has claimed the slot and not published it
                    }
                }
            } else {
                step = snooze(step); // another receiver claimed the slot and has not freed it
            }
            head = self.cell(HEAD).load_relaxed();
        }
    }

    fn send_with(&self, value: T, patience: Patience) -> Refused<T>!() {
        waits := match patience { .Never => false, _ => true };
        mut step := 0;
        mut tail := self.cell(TAIL).load_relaxed();
        loop {
            if (tail & self.mark) != 0 {
                return .Closed(value);
            }
            index := tail & (self.mark - 1);
            stamp := self.cell(STAMPS + index).load_acquire();
            if stamp == tail {
                seen := self.cell(TAIL).compare_exchange(tail, self.next(tail, index));
                if seen == tail {
                    unsafe {
                        self.value_at(index).write(value);
                    }
                    self.cell(STAMPS + index).store_release(tail.wrap_add(1));
                    self.wake_receiver();
                    return ();
                }
                tail = seen;
                step = spin(step);
                continue;
            }
            if stamp.wrap_add(self.lap) == tail.wrap_add(1) {
                // The slot still holds last lap's value: full, unless a receiver is taking it.
                if waits && step <= SPIN_LIMIT {
                    step = self.watch(STAMPS + index, stamp, step);
                } else {
                    fence();
                    if self.cell(HEAD).load_relaxed().wrap_add(self.lap) == tail {
                        match patience {
                            .Never => {
                                return .Full(value);
                            },
                            .Forever => {
                                if step > PATIENCE {
                                    self.park_sender();
                                    step = 0;
                                } else {
                                    step = snooze(step);
                                }
                            },
                            .Until(deadline) => {
                                if step > PATIENCE {
                                    match self.park_sender_until(deadline) {
                                        e: time::WaitError => {
                                            match e {
                                                .TimedOut => { return .TimedOut(value); },
                                                .Cancelled => { return .Cancelled(value); }
                                            }
                                        },
                                        _ => {
                                            step = 0;
                                        }
                                    }
                                } else {
                                    step = snooze(step);
                                }
                            }
                        }
                    } else {
                        step = snooze(step); // a receiver that took the slot is not done with it
                    }
                }
            } else {
                step = snooze(step); // another sender claimed the slot and has not published it
            }
            tail = self.cell(TAIL).load_relaxed();
        }
    }

    // Wait for room and send `value`; false when the channel is closed (the value is dropped).
    pub fn send(&self, value: T) -> bool {
        match self.send_with(value, .Forever) {
            refused: Refused<T> => {
                refused.drop();
                return false;
            },
            _ => {
                return true;
            }
        }
    }
    // Send only if there is room now: `Full` or `Closed` hands the value back.
    pub fn try_send(&self, value: T) -> Refused<T>!() {
        return self.send_with(value, .Never);
    }
    // Send, waiting for room until `deadline`: `TimedOut`, `Cancelled` (the task's scope) or
    // `Closed` hands the value back.
    pub fn send_until(&self, value: T, deadline: time::Instant) -> Refused<T>!() {
        return self.send_with(value, .Until(deadline));
    }
    // Wait for a value; None once the channel is closed and empty. (Never cancelled, never timed
    // out, so the error side cannot happen.)
    pub fn recv(&self) -> T? {
        return self.recv_with(.Forever) ?? None;
    }
    // A value if one is there now; None when the ring is empty or closed (`is_closed` tells which).
    pub fn try_recv(&self) -> T? {
        return self.recv_with(.Never) ?? None;
    }
    // Wait for a value until `deadline`: `Some(value)`, `None` once closed and empty, or
    // `TimedOut` / `Cancelled`. A deadline in nanoseconds is `time::at_ns(deadline_ns)`.
    pub fn recv_until(&self, deadline: time::Instant) -> time::WaitError!T? {
        return self.recv_with(.Until(deadline));
    }
}
```

`recv_until`/`send_until` take `time::Instant` rather than a bare `deadline_ns: u64`: that is the
deadline type every `_until` wait in `sync` (`Condition::wait_until` 317, `Latch::wait_until` 392,
`Barrier::wait_until` 426) already takes, and `Condition::wait_until` is what parks; a raw
nanosecond deadline is one `time::at_ns(deadline_ns)` away.

Select:

```grail
// Waits for a value on `a` or `b`, whichever has one first; `Closed` once both are closed and
// empty; `TimedOut`/`Cancelled` with a deadline. The first channel tried alternates per pass, so a
// busy channel does not starve the other.
pub fn select2<A: Owned, B: Owned>(a: &Channel<A>, b: &Channel<B>, deadline: time::Instant?) -> time::WaitError!Selected2<A, B> {
    sel := Selector { gate: Mutex::new(0), wake: Condition::new() };
    at := (&sel).ptr().addr();
    a.watch_recv(at);
    b.watch_recv(at);
    defer {
        a.unwatch_recv(at);
        b.unwatch_recv(at);
    }
    mut turn := 0;
    loop {
        // Counted (watch_recv) before this read, and tried after it: a hand-off that lands after
        // the tries moves the gate, so the wait below sees it - the park_receiver argument.
        seen := sel.gate.lock_with(0, peek);
        a_closed := a.is_closed();
        b_closed := b.is_closed();
        for k in 2 {
            if (k + turn) % 2 == 0 {
                if let Some(v) = a.try_recv() {
                    return .First(v);
                }
            } else {
                if let Some(v) = b.try_recv() {
                    return .Second(v);
                }
            }
        }
        // Closed before an empty try: nothing more will ever arrive on it.
        if a_closed && b_closed {
            return .Closed;
        }
        turn += 1;
        match deadline {
            Some(d) => {
                sel.wake.wait_until(&sel.gate, d, seen, |g: &u64, was: &u64| g.* != was.*, idle)?;
            },
            None => {
                sel.wake.wait_with(&sel.gate, seen, |g: &u64, was: &u64| g.* != was.*, idle);
            }
        }
    }
}

// The same over any number of channels of one type: the value and its channel's index, or None
// once every channel is closed and empty.
pub fn select_any<T: Owned>(chans: &[&Channel<T>], deadline: time::Instant?) -> time::WaitError!Picked<T>? {
    sel := Selector { gate: Mutex::new(0), wake: Condition::new() };
    at := (&sel).ptr().addr();
    for c in chans {
        c.watch_recv(at);
    }
    defer {
        for c in chans {
            c.unwatch_recv(at);
        }
    }
    n := chans.len();
    mut turn := 0;
    loop {
        seen := sel.gate.lock_with(0, peek);
        mut closed := 0;
        for k in n {
            i := (k + turn) % n;
            was_closed := chans[i].is_closed();
            if let Some(v) = chans[i].try_recv() {
                return Some(Picked { index: i, value: v });
            }
            if was_closed {
                closed += 1;
            }
        }
        if closed == n {
            return None;
        }
        turn += 1;
        match deadline {
            Some(d) => {
                sel.wake.wait_until(&sel.gate, d, seen, |g: &u64, was: &u64| g.* != was.*, idle)?;
            },
            None => {
                sel.wake.wait_with(&sel.gate, seen, |g: &u64, was: &u64| g.* != was.*, idle);
            }
        }
    }
}
```

`Drop for Channel<T>` (328-351): read through `self.value_at(at).read()` and `v.drop()`; free with
`self.cells.free()` / `self.block.free()` (spec §2.2).

---

## 5. C4 - `fs::write_atomic` durability; C5 - DNS CSPRNG txid

### 5.1 Root cause

`write_atomic` (fs.grl 591-609) writes the temporary file with `host::write_file`, whose body
(`rt_write_file_blocking`, runtime.grl 2933-2958) is `open`/`write`/`close` with **no sync**, then
renames. After a crash the rename can be durable while the data is not (a zero-length or torn file
under the destination name), and the rename itself is not durable until the directory is synced.
`temporary_name` (582-589) is `now_ms`.`wall_ms`: two writers in one millisecond share it, and
`host::write_file` opens with `O_TRUNC` (524865), not `O_EXCL`. (The compiler's own caches already
fsync via `host::open(tmp, 4)` - fncache.grl 323, cli.grl 4376; the stdlib never did.)

### 5.2 Runtime (`compiler/runtime.grl`, next to `f_host_open` 9404)

```grail
// fsync(2) (`data_only` 0) or fdatasync(2) (1), on the task's own thread with its worker handed
// on: a sync can take a disk's whole flush latency. 0 or a positive errno.
fn f_host_sync_fd(fd: u64, data_only: u64) -> u64 {
    mut n := 74;
    if data_only != 0 {
        n = 75;
    }
    r := rt_blocking_call(rt_sync_now, fd, n);
    if rt_error(r) != 0 {
        return rt_errno_pos(r);
    }
    return 0;
}
fn rt_sync_now(fd: u64, n: u64) -> u64 {
    return rt_syscall(n, fd, 0, 0);
}
// fsync(2) on the directory `path` names: what makes a rename into it survive a crash.
fn f_host_sync_dir(path: u64) -> u64 {
    return rt_blocking_call(rt_sync_dir_blocking, path, 0);
}
fn rt_sync_dir_blocking(path: u64, unused: u64) -> u64 {
    name := rt_cstr(path);
    rt_view_free(path);
    if name == 0 {
        return 22;
    }
    if rt_os_dir_sync() == 0 {
        rt_free(name);
        return 0; // Windows: rename is made durable by MOVEFILE_WRITE_THROUGH instead
    }
    fd := rt_syscall(2, name, 589824, 0); // O_RDONLY | O_DIRECTORY | O_CLOEXEC
    rt_free(name);
    if rt_error(fd) != 0 {
        return rt_errno_pos(fd);
    }
    r := rt_syscall(74, fd, 0, 0);
    rt_syscall(3, fd, 0, 0);
    if rt_error(r) != 0 {
        return rt_errno_pos(r);
    }
    return 0;
}
```

`rt_os_dir_sync()` answers 1 in os-linux.grl and darwin.grl (darwin's `rt_os_open_flags` already
maps O_DIRECTORY 65536 → 1048576, darwin.grl 190-192), 0 in os-windows.grl.

### 5.3 `lib/fs.grl`

```grail
// The name a temporary file beside `path` takes: the destination's own name and a random suffix, in
// the same directory so the rename stays on one file system. It is created O_EXCL (`create_new`),
// so two writers can never share one.
fn temporary_name(path: &[u8]) -> u8[] {
    mut out := path.copy();
    suffix := f".tmp.{host::random_u64()}";
    for b in suffix.bytes() {
        out.push(b);
    }
    return out;
}

// `path` created for writing; `AlreadyExists` when anything is there (O_EXCL).
fn create_new(path: &[u8]) -> Error!File {
    fd := host::open(path, 3);
    if fd > 9223372036854775807 {
        zero: u64 = 0;
        return failed(path, zero.wrap_sub(fd));
    }
    return File { fd: fd, path: path.copy(), open: true };
}

// Syncs the directory holding `target`, which is what makes a rename into it durable. A file system
// that cannot sync a directory (EINVAL) has nothing more to offer, and that is not an error.
fn sync_dir_of(target: &[u8]) -> Error!() {
    mut dir := path(target).parent() ?? path(b".");
    if dir.is_empty() {
        dir = path(b".");
    }
    code := host::sync_dir(dir.bytes());
    if code != 0 && code != 22 {
        return failed(dir.bytes(), code);
    }
    return ();
}

// `data` into `path` durably and in one step: the bytes go to a fresh temporary file beside the
// destination and reach the disk (fdatasync), the file is renamed over the destination, and the
// directory is synced so the new name survives a crash too. A reader sees the old contents or the
// new ones, never a partial file; a failure removes the temporary file.
pub fn write_atomic(path: &[u8], data: &[u8]) -> Error!() {
    temp := temporary_name(path);
    mut file := create_new(&temp)?;
    errdefer {
        file.close() ?? ();
        remove_file(&temp) ?? ();
    }
    file.write(data)?;
    file.sync_data()?;
    file.close()?;
    rename(&temp, path)?;
    sync_dir_of(path)?;
    return ();
}
```

(`errdefer` after a successful rename: `close` answers EBADF and `remove_file` ENOENT, both
discarded by `??` - the destination is never touched.)

`impl File` gains:

```grail
    // The file's bytes, and the metadata needed to read them back, on stable storage: fdatasync
    // (F_FULLFSYNC on macOS, FlushFileBuffers on Windows).
    pub fn sync_data(&mut self) -> Error!() {
        if !self.open {
            return failed(&self.path, 9);
        }
        code := host::sync_fd(self.fd, 1);
        if code != 0 {
            return failed(&self.path, code);
        }
        return ();
    }
    // The same plus every other piece of metadata (fsync).
    pub fn sync_all(&mut self) -> Error!() {
        if !self.open {
            return failed(&self.path, 9);
        }
        code := host::sync_fd(self.fd, 0);
        if code != 0 {
            return failed(&self.path, code);
        }
        return ();
    }
```

### 5.4 DNS: `lib/dns.grl`

Root cause: `lookup` (575-624) encodes every query with the constant id `0x5A17` (586) and accepts
any reply that repeats it (598, checked at 557). An off-path attacker who guesses the ephemeral
port needs no id guess at all (RFC 5452 §9.2 requires an unpredictable id), and the A and AAAA
queries, every retry and every server share one id.

Runtime entropy (`compiler/runtime.grl`):

```grail
// Eight bytes from the operating system's CSPRNG: getrandom(2) / getentropy(3) / RtlGenRandom
// (rt_os_random). A failure aborts; there is no clock fallback.
fn f_host_random_u64() -> u64 {
    p := rt_alloc(8);
    rt_os_random(p, 8);
    v := raw_load(p);
    rt_free(p);
    return v;
}
```

`rt_random_seed` (2360-2377) keeps its contract and becomes the same three lines (its raw
`getrandom` syscall numbers 318/278 are Linux-only today). Per OS:

```grail
// os-linux.grl
fn rt_os_random(buf: u64, n: u64) -> u64 {
    mut number := 318;
    if raw_target() != 0 {
        number = 278;
    }
    mut used := 0;
    while used < n {
        r := raw_syscall(number, buf + used, n - used, 0);
        if r == ERR_EINTR {
            continue;
        }
        if (rt_error(r) != 0) || (r == 0) {
            rt_abort();
        }
        used += r;
    }
    return 0;
}
// darwin.grl: getentropy takes at most 256 bytes per call, which every caller is under.
fn rt_os_random(buf: u64, n: u64) -> u64 {
    if raw_import("getentropy", buf, n, 0) != 0 {
        rt_abort();
    }
    return 0;
}
// os-windows.grl: SystemFunction036 is RtlGenRandom (advapi32), present on every Windows and Wine.
fn rt_os_random(buf: u64, n: u64) -> u64 {
    if (raw_win32(SystemFunction036, buf, n) & 255) == 0 {
        rt_abort();
    }
    return 0;
}
```

`lib/dns.grl`:

```grail
// A fresh query id from the OS CSPRNG (RFC 5452 section 9.2): one per question and per server, so
// a reply is accepted only by the exchange that asked it.
fn query_id() -> u64 {
    return host::random_u64() & 0xFFFF;
}
```

In `lookup`, move the encoding into the per-server loop and use one id for encode and check:

```grail
    mut tried := 0;
    while tried < resolver.servers.len() {
        server := &resolver.servers[tried];
        tried += 1;
        id := query_id();
        query := encode_query(id, name, rtype) ?? return Error::Malformed;
        match ask(server, resolver.port, &query, id, resolver.timeout_ms) {
```

(the `mut query = u8[]; match encode_query(0x5A17, ...)` block at 585-593 is deleted). Same-commit
hardening, small: `exchange_udp` (463-491) should use `recv_packet` and discard a datagram whose
`from`/`port` is not `server`/`port` (keep waiting until the deadline rather than answering
`Timeout` on the first stray), so a spoof must also match the source.

---

## 6. Tests

Each test below guards a concrete failure mode no existing case covers; all are small and assert
externally visible behaviour. Spawning is written in the spec §2.2 method form
(`sc.spawn(arg, f)` / `task_scope(arg, body)` as the existing tests use them as builtins); if
Phase 4 settled a different `spawn` arity, the change is mechanical.

### 6.1 `tests/concurrency/net_full_duplex.grl` - 128 bidirectional connections

Failure mode: the registration race (§1) - a reader and a writer task on one descriptor strand
each other, hanging the exchange. 16 KiB kernel buffers and 64 KiB chunks force every writer to
park on WRITABLE while the same descriptor's reader is parked on READABLE, on all 256 descriptors at
once; old code hangs (or a reader reports a deadline), new code moves 256 MiB and checks every byte.

```grail
// 128 loopback connections, each with a reader task and a writer task on both ends - 512 tasks, 256
// descriptors each waited on in both directions at once. The kernel buffers are capped at 16 KiB,
// so every writer parks on WRITABLE while its descriptor's reader is parked on READABLE: the
// interleaving in which one wait's registration replaced or deleted the other's and both peers
// stalled. Every byte is checked; a reader that gets nothing for 20 s reports it instead of hanging.
unsafe module runtime;
use host;
use net;

extern "C" lib "c" as "setsockopt" fn c_setsockopt(fd: i32, level: i32, name: i32, value: CPtr, len: u32) -> i32;

const PAIRS: u64 = 128;
const BYTES: u64 = 1048576;
const CHUNK: u64 = 65536;
const GIVE_UP_MS: u64 = 20000;

fn shrink(fd: u64) {
    size := u8[0, 64, 0, 0]; // 16384, little-endian
    unsafe {
        c_setsockopt(fd.i32(), 1, 7, size.cptr(), 4); // SOL_SOCKET, SO_SNDBUF
        c_setsockopt(fd.i32(), 1, 8, size.cptr(), 4); // SO_RCVBUF
    }
}

fn byte_at(seed: u64, i: u64) -> u8 {
    return ((i * 7 + seed) % 251).u8();
}

// A task's argument: the descriptor and the stream's seed in one word.
fn pack(fd: u64, seed: u64) -> u64 {
    return fd * 1048576 + seed;
}

fn writer(job: u64, ok: u64) -> u64 {
    fd := job / 1048576;
    seed := job % 1048576;
    mut sent := 0;
    while sent < BYTES {
        mut chunk := u8[0; CHUNK];
        for i, b in &mut chunk {
            b.* = byte_at(seed, sent + i);
        }
        if host::write_fd(fd, &chunk) != CHUNK {
            println(f"writer {seed}: short write after {sent}");
            return 0;
        }
        sent += CHUNK;
    }
    raw_atomic_fetch_add(ok, 1);
    return 1;
}

fn reader(job: u64, ok: u64) -> u64 {
    fd := job / 1048576;
    seed := job % 1048576;
    deadline := host::now_ns() + GIVE_UP_MS * 1000000;
    mut got := 0;
    while got < BYTES {
        if host::wait_fd_until(fd, 1, deadline) != 0 {
            println(f"reader {seed}: stalled after {got} bytes");
            return 0;
        }
        data := host::read_fd(fd, CHUNK);
        if data.len() == 0 {
            println(f"reader {seed}: closed after {got} bytes");
            return 0;
        }
        for i, b in &data {
            if b.* != byte_at(seed, got + i) {
                println(f"reader {seed}: wrong byte at {got + i}");
                return 0;
            }
        }
        got += data.len();
    }
    raw_atomic_fetch_add(ok, 1);
    return 1;
}

fn body(sc: &Scope<u64>, ok: u64) -> u64 {
    listener := net::bind("127.0.0.1".to_string(), 0)!;
    port := listener.port();
    for k in PAIRS {
        client := net::connect("127.0.0.1".to_string(), port)!;
        server := listener.accept()!;
        shrink(client.fd());
        shrink(server.fd());
        // Four streams per pair, four seeds: client->server and server->client each have a writer
        // on one end and a reader on the other, and each descriptor has one task per direction.
        sc.spawn(pack(client.fd(), 4 * k), writer);
        sc.spawn(pack(server.fd(), 4 * k), reader);
        sc.spawn(pack(server.fd(), 4 * k + 1), writer);
        sc.spawn(pack(client.fd(), 4 * k + 1), reader);
    }
    return PAIRS;
}

fn main() {
    ok := rt_alloc(8);
    raw_store(ok, 0);
    println(task_scope(ok, body));
    println(raw_atomic_load(ok));
    rt_free(ok);
}
```

The 256 descriptors are left to process exit (the streams' owner is the test, and a close before
the scope's tasks finish would be the test's own race).

`tests/native-cases.json` entry:

```json
{
  "name": "net-full-duplex-128-connections",
  "note": "128 loopback connections with 16 KiB kernel buffers and a reader task plus a writer task on both ends of each (512 tasks, 256 descriptors waited on in both directions at once). Guards the per-descriptor waiter table: a wait in one direction must never replace or delete the other direction's registration (epoll MOD/DEL, kqueue EV_DELETE of both filters). Every byte of 256 MiB is checked; a stalled reader reports itself after 20 s instead of hanging the suite.",
  "files": ["tests/concurrency/net_full_duplex.grl"],
  "modules": ["lib/net.grl", "lib/io.grl", "lib/core.grl"],
  "targets": ["x86_64"],
  "stdout": "128\n512\n"
}
```

Windows twin (`tests/windows-cases.json`, `tests/concurrency/net_full_duplex_windows.grl`): the same
program without `shrink` (no libc; on Windows the race needs no buffer pressure - a pending
`WSARecv` blocked the `WSASend` of the same socket at once), `PAIRS = 32`, `BYTES = 262144`,
expected `"32\n128\n"`.

### 6.2 `tests/concurrency/chan_deadlines.grl` - `recv_until` / `send_until` / `try_*` / `select`

Failure modes: a deadline wait that never returns or returns early; a select that misses a
hand-off (lost wakeup through the selector registration) or never reports `Closed`; a framed value
corrupting its neighbour slot.

```grail
// Channel deadlines and selection: recv_until times out at (not before) its deadline and returns a
// value that is there; send_until hands the value back from a full channel; try_* never wait;
// select2/select_any see values, report closure, and miss nothing when eight producers race them;
// framed values (an array, a plain struct, a ^T) round-trip through the one-word slots.
module chan_deadlines;
use chan;
use time;

struct Quad {
    a: u64,
    b: u64,
    c: u64,
    d: u64
}

fn main() {
    // 1. recv_until on an empty channel: TimedOut, at the deadline.
    empty: chan::Channel<u64> = chan::Channel::bounded(1);
    start := time::now();
    match empty.recv_until(start.after_ms(50)) {
        e: time::WaitError => {
            match e {
                .TimedOut => { println("timed out"); },
                .Cancelled => { println("cancelled"); }
            }
        },
        _ => { println("value"); }
    }
    println(start.elapsed_ms() >= 50);

    // 2. A value that is there is returned at once.
    empty.send(7);
    println((empty.recv_until(time::now().after_ms(1000))!)!);

    // 3. send_until on a full channel hands the value back.
    full: chan::Channel<u64> = chan::Channel::bounded(1);
    full.send(1);
    match full.send_until(8, time::now().after_ms(30)) {
        refused: chan::Refused<u64> => {
            match refused {
                .TimedOut(v) => { println(f"refused {v}"); },
                _ => { println("other"); }
            }
        },
        _ => { println("sent"); }
    }

    // 4. try_send / try_recv never wait.
    match full.try_send(9) {
        refused: chan::Refused<u64> => {
            match refused {
                .Full(v) => { println(f"full {v}"); },
                _ => { println("other"); }
            }
        },
        _ => { println("sent"); }
    }
    println(full.try_recv()!);
    println(full.try_recv().is_none());

    // 5. Closed and empty: None, not a timeout.
    full.close();
    println(full.recv_until(time::now().after_ms(1000))!.is_none());

    // 6. select2 over two element types.
    a: chan::Channel<u64> = chan::Channel::bounded(4);
    b: chan::Channel<string> = chan::Channel::bounded(4);
    b.send("late".to_string());
    match chan::select2(&a, &b, None)! {
        .First(v) => { println(f"first {v}"); },
        .Second(s) => { println(f"second {s}"); },
        .Closed => { println("closed"); }
    }
    match chan::select2(&a, &b, Some(time::now().after_ms(30))) {
        e: time::WaitError => { println("select timed out"); },
        _ => { println("select value"); }
    }
    a.close();
    b.close();
    match chan::select2(&a, &b, None)! {
        .Closed => { println("both closed"); },
        _ => { println("value"); }
    }

    // 7. Framed values: boxed into the one-word slot and back, neighbours intact.
    arrays: chan::Channel<[4]u64> = chan::Channel::bounded(2);
    arrays.send([1, 2, 3, 4]);
    arrays.send([5, 6, 7, 8]);
    first := arrays.recv()!;
    second := arrays.recv()!;
    println(first[0] + first[3] + second[0] + second[3]);
    quads: chan::Channel<^Quad> = chan::Channel::bounded(1);
    quads.send(^Quad { a: 1, b: 2, c: 3, d: 4 });
    q := quads.recv()!;
    println(q.a + q.b + q.c + q.d);
}
```

Step 8, in the same file as a `task_scope` body: eight producer tasks each send `1..=1000` into
their own `Channel<u64>` (shared as `rc::Arc<chan::Channel<u64>>`, per chan.grl 27-28) and close
it; the main task `select_any`s over all eight until `None`, and prints the sum, which must be
`8 * 500500 = 4004000`. This is the part that catches a lost selector wake (the case would hang
instead of printing). Expected stdout:

```text
timed out
true
7
refused 8
full 9
1
true
true
second late
select timed out
both closed
18
10
4004000
```

```json
{
  "name": "chan-deadlines-try-and-select",
  "note": "recv_until/send_until time out at their deadline and hand values back, try_send/try_recv never wait, select2/select_any see values across element types, report closure, and lose no wake with eight racing producers; framed values ([4]u64, ^struct) round-trip through the one-word slots (ptr_store boxes them).",
  "files": ["tests/concurrency/chan_deadlines.grl"],
  "modules": ["lib/chan.grl", "lib/sync.grl", "lib/time.grl", "lib/core.grl"],
  "targets": ["x86_64", "aarch64", "riscv64"],
  "stdout": "timed out\ntrue\n7\nrefused 8\nfull 9\n1\ntrue\ntrue\nsecond late\nselect timed out\nboth closed\n18\n10\n4004000\n"
}
```

### 6.3 `tests/concurrency/idle_wait_zero_cpu.grl` - zero-CPU idle wait

Failure mode: an idle socket wait that burns CPU - `socket::ready`'s 1 ms loop made ~1000 reactor
wakeups (one timerfd per `sleep_ms(1)`) per second per waiting task. The check counts reactor
batches - scheduler word 56, incremented once per `epoll_wait`/`kevent` return (os-linux.grl 585,
darwin.grl 513) - which is deterministic, unlike a CPU-time threshold. The scheduler's other
periodic thread, `rt_sysmon`, sleeps with `nanosleep` (runtime.grl 6014) and never touches the
reactor, so an idle process makes no reactor batches at all.

```grail
// An idle wait costs no wakeups: a task reading a silent socket for one second, and one waiting on
// an empty pipe with a deadline, may cost the reactor only a handful of batches (arming, the
// deadline timer, a re-arm when the clock reads a millisecond short) - not one per millisecond, as
// the poll-and-sleep loop did. Scheduler word 56 counts the reactor's batches.
unsafe module runtime;
use host;
use ip;
use socket;

fn batches() -> u64 {
    return raw_atomic_load(rt_sched() + 56);
}

fn idle<s>(sc: &s Scope<u64>, unused: u64) -> u64 {
    local := ip::parse("127.0.0.1")!;
    listener := socket::bind(&local, 0, true)!;
    client := socket::connect(&local, listener.port(), 1000)!;
    mut server := listener.accept(1000)!;
    mut buffer := u8[0; 16];

    before := batches();
    start := host::now_ms();
    got := server.read(&mut buffer, 1000);
    waited := host::now_ms() - start;
    used := batches() - before;
    println(got);
    println(waited >= 1000);
    println(used <= 8);

    pipe := host::pipe();
    before2 := batches();
    code := host::wait_fd_until(pipe[0], 1, host::now_ns() + 500000000);
    used2 := batches() - before2;
    println(code);
    println(used2 <= 8);

    client.close();
    server.close();
    listener.close();
    return 1;
}

fn main() {
    println(task_scope(0, idle));
}
```

```json
{
  "name": "idle-fd-wait-costs-no-wakeups",
  "note": "A task waiting 1 s on a silent socket (socket::Stream::read) and 0.5 s on an empty pipe (host::wait_fd_until) costs at most 8 reactor batches each (scheduler word 56): it parks on the descriptor and one deadline timer. The 1 ms poll-and-sleep loop it replaces cost ~1000 per second.",
  "files": ["tests/concurrency/idle_wait_zero_cpu.grl"],
  "modules": ["lib/socket.grl", "lib/ip.grl", "lib/io.grl", "lib/order.grl", "lib/hash.grl", "lib/core.grl"],
  "targets": ["x86_64"],
  "stdout": "0\ntrue\ntrue\n3\ntrue\n1\n"
}
```

### 6.4 Not added, deliberately

- No test for `fdatasync`/directory `fsync`: a crash cannot be simulated in the suite and a syscall
  trace is an implementation detail. Verify once by hand (below).
- No DNS id test: "two ids differ" flakes 1 in 65536, and "not 0x5A17" asserts a constant; the
  existing `stdmap-dns-stub-resolver` case already proves the encode/check pairing works.

---

## 7. Verification (run on `main` after each commit)

```sh
cd /home/shulgin/grail
# C1-C3: the new cases, the socket/dns/chan/sched cases they sit beside, on every ELF target
bun tools/test-native.mjs x86_64 --filter 'net-full-duplex|idle-fd-wait|chan-|stdmap-ipv6-sockets|stdmap-dns|sched-|concurrency'
bun tools/test-native.mjs aarch64 --filter 'chan-|sched-|concurrency'
bun tools/test-native.mjs riscv64 --filter 'chan-|sched-|concurrency'
# Windows (Wine): tests/windows-cases.json, including the full-duplex twin
bun tools/test-windows.mjs
# macOS (kqueue path): the macOS lane
bun tools/test-macos.mjs
# The old behaviour must fail the new case: on the pre-C1 tree the full-duplex case hangs or prints
# "reader N: stalled" - confirm once before landing C1 (proves the case guards the bug).
# C4: durability, by hand
strace -f -e trace=openat,fdatasync,fsync,rename,renameat,close ./write_atomic_probe 2>&1 | rg 'fdatasync|O_DIRECTORY|rename|fsync'
#   expect: openat(... .tmp.N, O_WRONLY|O_CREAT|O_EXCL ...), fdatasync(fd), close, rename, openat(dir, O_DIRECTORY), fsync(dirfd)
# C5: ids differ per query
strace -f -e trace=sendto ./dns_probe 2>&1 | head   # first two bytes of each query differ
# Whole gate before push
bun tools/ci.mjs
```

macOS: run `net_full_duplex` in the macOS lane before calling C1 done. Darwin's socket constants
differ (`SOL_SOCKET` 0xffff, `SO_SNDBUF` 0x1001, `SO_RCVBUF` 0x1002 versus Linux 1/7/8), so `shrink`
picks them with a module-level `@if` on `target` (a scalar test, which `ct_layout`'s @if rule at
native.grl 26844-26848 allows).

---

## 8. Risks and decisions

- **Edge-triggered correctness** rests on "try the operation, wait only on EAGAIN" plus the READY
  mark (I3). Every runtime caller already has that shape (8657-8665, 8691-8697, 9333-9339,
  9373-9389); `lib/socket.grl` is changed to it (§3). A caller that waits *before* trying is still
  correct (the first registration reports current readiness; a stored edge is consumed), only one
  syscall slower.
- **Stale events after fd reuse**: an event already dequeued for a closed descriptor can mark the
  next owner's entry READY. Effect: one extra retry that sees EAGAIN and parks. Harmless by I3.
- **Close outside the runtime** (a libc `close` on a descriptor a task waited on): the kernel drops
  the registration, the entry still says registered, and the next waiter would never be woken.
  Mitigation in this plan: `lib/socket.grl` stops calling `c_close`; `rt_os_fd_register` handles
  the EEXIST side. Rule for future modules (put in the socket.grl header): close through
  `host::close`.
- **Windows cancellation latency** for `host::wait_fd_until`: up to 50 ms (WSAPoll slice), with the
  thread asleep in the kernel - no CPU. Data operations are unaffected (overlapped).
- **Spinlock under `epoll_ctl`**: the first wait on a descriptor registers while holding the entry
  lock; a concurrent waiter on the same descriptor spins for that one syscall. Once per descriptor.
- **Selector stack addresses** in `Channel.selectors`: unsafe, bounded by the `defer` unregister
  under the same lock `fire` runs under (§4.2).
