# Unified Sharded NetPoller Architecture (1 ～ 1,000,000 Connections)

## 1. Background & Design Principles

Cel wraps Rust's non-blocking OS networking primitives with **1-to-1 Actor ownership**: each TCP socket is controlled by exactly one Actor at a time (transferable explicitly via `tcp_transfer` / `adopt`).

Previous iterations stacked three overlapping I/O layers:
1. Dedicated `std_io` reactor threads running `mio::Poll` with `mpsc` submission channels and `BTreeMap` `owners` housekeeping.
2. A `DirectTcp` side-door with a `DirectSocketTable` (`RwLock<HashMap>`) bypassing `mpsc` for raw `tcp_read` / `tcp_write`.
3. A global single-instance `DirectPoller` (`1 epfd`, single `polling: AtomicBool`, batch 64) bolted onto `cel-scheduler`'s idle loop.

That patchwork achieved low latency on 1-connection benchmarks but breaks at C100K/C1M production scale due to:
- **Single `epfd` serialization**: one `epfd` + one `polling` atomic + synchronous `read()` inside the poller serializes multi-core receive paths onto one core and contends on the kernel `ep->mtx`/`ep->lock`.
- **Idle-only polling starvation**: polling only when `local` deque is empty starves network I/O under sustained CPU load, blowing up tail latency (p99/p999).
- **$O(N_{\text{conn}})$ full-table scans**:
  - `std_io.rs`: every 2ms full-table scan of `owners` (`BTreeMap`) checking `sockets.contains`, `owner.expired()`, `direct.expire_direct_reader(now)`, and `active.check_scope`.
  - `std_io.rs`: every 2ms full-table scans of `blocking`, `network`, and `persistent` for expiry and cancellation.
  - `std_io.rs`: Actor exit and `ADOPT` scanning all `owners`.
  - `sockets.rs`: `direct_closed_flag` scanning all `self.resources`; `submit` linearly scanning `completed`/`accepted`.
- **4x duplicate connection maps & eager buffers**: each connection lives in `Reactor.resources`, `Reactor.tokens`, `std_io.owners`, and `DirectSocketTable` with duplicate `StreamBuf` allocations, consuming gigabytes of metadata at 1M connections.

### Design Invariants (Hard Rules)

Every hot and lifecycle operation MUST satisfy strict asymptotic bounds independent of total connection count $N$:

| Operation | Target Complexity | Zero-Scan / Zero-Global-Lock Rule |
|---|---|---|
| Socket lookup by handle | $O(1)$ wait-free | Sharded paged slot array (`ArcSwapOption`), no `RwLock<HashMap>` |
| Readiness arm (`WouldBlock`) | $O(1)$, 0 heap alloc | Inline atomic/slot waiter state, cached reusable hook |
| Readiness wakeup (`epoll_wait`) | $O(\text{ready})$, multi-core parallel | Per-shard `epfd` (`N = shards`), poller wakes Actor only; Actor runs `read()`/`write()` on its own worker core |
| Timeout registration / expiry | $O(1)$ insert / $O(\text{expired})$ fire | Per-shard ordered deadline wheel/queue (no full-table scan) |
| Actor exit / `ADOPT` | $O(\text{actor\_sockets})$ | Reverse index `actor_id -> owned handles` (typically 1–2 handles) |
| Direct socket close cleanup | $O(\text{closed})$ | Per-shard lock-free/bounded `closed_handles` queue (no `resources.iter()`) |
| High-load I/O fairness | Bounded latency | Periodic non-blocking poll every `K` slices (e.g. 32) + idle blocking poll |

---

## 2. Reference Designs (Go / Rust Tokio / Erlang BEAM) & Cel Synthesis

- **From Go (`runtime/netpoll`)**:
  - Embed non-blocking `epoll_wait(0)` + idle blocking `epoll_wait(timeout)` directly into scheduler workers.
  - Poller **only schedules ready Actors onto run queues** — never executes business `read()`/`write()` syscalls inside the poller loop.
  - Periodic polling (every `K` slices) prevents I/O starvation when workers are CPU-busy.
- **From Rust (`Tokio` + `mio`)**:
  - Per-socket atomic readiness bitmap + generational slot index encoded directly in `epoll_event.u64` (zero HashMap lookup on wakeup).
  - Hierarchical timing wheel ($O(1)$) for deadlines.
- **From Erlang/BEAM (`erts_poll` + `prim_inet` + dirty I/O)**:
  - Multiple sharded pollsets (`epfd` per shard) for linear scaling on 16–128 cores.
  - Reverse ownership tracking (`actor_id -> owned sockets`) so Actor termination closes only its own sockets in $O(\text{own})$.
  - Dedicated background threads **only for truly blocking OS syscalls** (filesystem, DNS, stdio), never for non-blocking TCP traffic.

---

## 3. Target Architecture

### 3.1 Per-Shard `DirectPoller` (`ShardedDirectPoller` / `NetPoller`)

```text
Scheduler Workers (0..W-1)
  ├── Periodic poll (every 32 slices): poll_shard_nonblocking(worker_idx & shard_mask)
  ├── Idle poll (local deque empty):   poll home shard first, then steal-poll 1 peer shard
  └── Park (StealOutcome::Empty):      poll_shard_blocking(home_shard, timeout_ms, should_park)
                                         └── woken immediately by per-shard eventfd on wake_idle / shutdown

Sharded NetPoller (S = workers.next_power_of_two().clamp(1, 16) shards)
  └── Shard[s] (CachePadded)
        ├── epfd: RawFd                  (Linux epoll_create1, EPOLLET)
        ├── wake_fd: RawFd               (Linux eventfd registered in epfd with u64 = 0)
        ├── armed_readers: AtomicUsize   (O(1) fast-path skip when 0)
        ├── polling: AtomicBool          (1 poller per shard at a time; S shards run in parallel!)
        ├── parked_in_poll: AtomicBool   (Dekker SeqCst guard for blocking epoll_wait)
        ├── wake_signaled: AtomicBool    (coalesces redundant eventfd writes)
        └── batch_cap: 256 events/call
```

**Critical Decoupling (Poller vs. Actor `read()`):**
- Previously, `DirectIdlePoll` called `direct.fire_direct_reader(true, false)` which performed `stream.read()` AND `lock(&actor.state)` sequentially for all 64 events on the polling worker.
- In the new design:
  - `DirectPoller` wakeup **only** marks the socket readable (`wake_direct_reader(timed_out=false)`) and schedules the owning Actor onto the scheduler (waking idle peer workers when batch > 1).
  - The Actor itself executes the non-blocking `read()` directly on its own worker core upon resuming (inside `complete_wait`), achieving true multi-core parallel `read()`/`write()` across all workers for 64–1M connections while still keeping 1-connection RTT on the same core with zero cross-thread hops!
  - Exception/optimization: for a batch of `n == 1` on a single active connection, waking the Actor onto the current worker's `local` deque immediately runs `complete_wait` -> `read()` on the exact same core 100ns later, with zero extra lock and zero serialization of multi-connection batches!

### 3.2 Eliminating All $O(N)$ Scans in `std_io` & `sockets`

1. **Direct-read deadlines (`BTreeSet` / Min-Heap / Timing Wheel per shard)**:
   - Every `DirectTcp` armed with a deadline registers `(deadline, handle)` in a per-shard deadline tracker (or `cel-nested-vm`'s existing `timing_wheel` / `BTreeSet` drained via `pop_first()` while `at <= now`).
   - Complexity: $O(\log N)$ or $O(1)$ insert, **$O(\text{expired})$** expiry — zero full-table scans.
2. **Actor Ownership Reverse Index (`actor_sockets: HashMap<u64, SmallVec<[u64; 2]>>` per shard)**:
   - Insert/remove handle on socket creation, `close`, `TCP_TRANSFER`, and `ADOPT`.
   - Actor exit (`retire`) and `ADOPT` iterate **only** `actor_sockets[actor_id]` — **$O(\text{actor\_sockets})$** instead of scanning all `owners`.
3. **Zero 2ms `owners` Full-Table Scan**:
   - Remove the `owners.iter()` loop from `std_io.rs:719`.
   - Socket retirement is driven strictly by: (a) explicit `close`, (b) `abandoned` queue, (c) Actor exit `retire` fence (via reverse index), and (d) per-shard deadline expiry queue.
4. **Zero `direct_closed_flag` Full-Table Scan**:
   - Replace `direct_closed_flag: Arc<AtomicBool>` + `self.resources.iter()` in `sockets.rs:1319` with a per-shard `closed_queue: Arc<Mutex<Vec<u64>>>` + `has_closed: Arc<AtomicBool>`.
   - `DirectTcp::poison_and_close_write` pushes its own `handle` into `closed_queue`; `Reactor::poll` drains only `closed_queue` in **$O(\text{closed})$**.
5. **Zero 2ms Full-Table Scans of `blocking` / `network` / `persistent`**:
   - Maintain ordered deadline queues (`BTreeSet<(Instant, u64)>`) for `blocking`, `network`, and `persistent` so expiry checks are **$O(\text{expired})$** (never scanning live non-expired entries).
   - Cancellation checks only run when an explicit cancel flag/generation bumps or on completion/expiry, rather than scanning 100K active entries every 2ms.
6. **Zero $O(K^2)$ Linear Scans in `Reactor::submit`**:
   - Track `completed` / `accepted` IDs in `self.ids` (already a `HashMap`) until drained, removing `self.completed.iter().any(...)` and `self.accepted.iter().any(...)`.

### 3.3 Wait-Free Sharded Paged `SocketDirectory` & Lazy Buffers (Phase 2)

- Replace `DirectSocketTable`'s `RwLock<HashMap<u64, Arc<DirectTcp>>>` with a sharded paged slot directory (modeled directly on `cel-nested-vm/src/concurrent/slot_dir.rs`, 1M+ slots, `ArcSwapOption` wait-free reads).
- Encode `(shard, slot_idx, generation)` directly inside the `u64` handle so `epoll_event.u64` resolves to the `DirectTcp` slot in $O(1)$ without hashing or locking.
- Make `StreamBuf` and `write_buf` lazily allocated (`Option<Box<StreamBuf>>`) so raw `tcp_read` / `tcp_write` connections carry **~160–200 B** of metadata (~200 MB per 1M connections).
- Clear `State::cached_direct_tcp` immediately if the cached `DirectTcp` is closed.

---

## 4. Phased Implementation & Scale Verification Gates

### Phase 1 (Architecture Core — Zero Serialization & Zero $O(N)$ Scans)
1. Replace single `DirectPoller` with **Per-Shard `ShardedDirectPoller`** (N independent `epfd` + per-shard `eventfd`, batch 256).
2. Add **periodic non-blocking poll** (every 32 slices) and **per-worker shard affinity** to `cel-scheduler::IdlePollHook`.
3. **Decouple wakeup from `read()`**: poller only wakes the Actor; Actor performs `read()` on its own worker core in `complete_wait`.
4. Eliminate all $O(N)$ scans in `std_io.rs` and `sockets.rs`:
   - `actor_sockets` reverse index for `retire` and `ADOPT`;
   - per-shard ordered deadline queues for `DirectTcp`, `blocking`, `network`, `persistent`;
   - `closed_queue` replacing `direct_closed_flag` full-table scan;
   - remove 2ms `owners.iter()` full-table scan;
   - remove `completed.iter().any` / `accepted.iter().any` in `Reactor::submit`.

### Phase 2 (Lock-Free Slot Table & Memory Compression)
1. Replace `DirectSocketTable` `RwLock<HashMap>` with wait-free paged slot array.
2. Lazily allocate `StreamBuf` / `write_buf` on `DirectTcp` and drop duplicate `Resource::buffer` for stream sockets.
3. Evict closed handles from `State::cached_direct_tcp`.

### Verification Gates (Mandatory Before Commit)
1. **Unit & correctness**: `cargo test --release --locked --lib -p cel-scheduler -p cel-net -p cel-nested-vm` (0 failures, 0 warnings).
2. **Latency & concurrency**: `tcp_steady_bench --quick` (1 conn & 64 conn across 1/2/4 workers, exact checksums) and `cel_http_qps_bench --quick`.
3. **C100K / C1M scalability regression tests**:
   - Real multi-connection test (1K+ concurrent TCP sockets within container `ulimit -n`).
   - Synthetic 100K-entry scalability unit/bench test asserting $O(1)$ / $O(\text{expired})$ / $O(\text{own})$ time for deadline sweep, actor retirement, direct close, and lookup (no degradation between 1K and 100K entries).
