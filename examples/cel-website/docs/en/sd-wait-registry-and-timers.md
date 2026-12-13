# Wait Registry, Cancellation Races, and Hierarchical Timing Wheels

## 1. Overview

When an Actor suspends on I/O, RPC, a local reply, or a timer, it releases its worker while four terminal events can race concurrently: normal completion, deadline expiration, explicit cancellation, and VM shutdown. Cel coordinates this with a sharded single-winner `WaitRegistry` and a per-worker sharded 4-level bitmap `HierarchicalWheel`.

## 2. Sharded Wait Registry ([wait_registry.rs](../../src/cel-nested-vm/src/wait_registry.rs))

### 2.1 Sharding and Ticket Encoding

`shard_count_for_workers(workers)` scales shards to `(workers * 2).next_power_of_two().clamp(2, 256)` (`SHARD_BITS = 8`, `MAX_CAPACITY = 1_048_576`). Within each shard, `Sources` splits `u64` timer keys (`timers`) from wider `WaitSource::Rpc(u128)` / `Io` keys (`other`) to avoid widening timer maps, shrinking maps automatically when `len <= 1024 && capacity >= 65_536`.

### 2.2 Single-Winner State Machine and Delivery Model

Each `Registration` pins the waiting frame's `Arc<CodeImage>` (rebindable on compatible live upgrades via `ImageRebind`) and transitions atomically from `Phase::Pending` to `Phase::Ready` under the shard lock:
- Only the first arriving event schedules `runnable` once; late callbacks or duplicate cancellations receive `AlreadySignalled` and discard payloads safely.
- `WaitEvent` provides zero-allocation `LocalReply` scalars and zero-copy `Packet4Reply` frames, metering retained bytes in `reply_bytes`.
- `RpcEffectPhase` (`Unclaimed -> Claimed -> Submitting`) prevents duplicate dispatch during cancellation races.

## 3. Four-Level 64-Slot Bitmap Hierarchical Timing Wheel ([wheel.rs](../../src/cel-timer/src/wheel.rs))

### 3.1 Levels and Coverage Span

`HierarchicalWheel<T>` uses `LEVELS = 4` levels of `SLOTS = 64` buckets (covering $64^4 = 16{,}777{,}216\text{ ms} \approx 4.66\text{ h}$, with far-future entries in an overflow list). Each level maintains a 64-bit occupancy bitmap (`bitmaps: [u64; 4]`) for O(1) next-bucket discovery via `trailing_zeros`. Nodes live in a chunked `NodeSlab<T>` (`NODES_PER_CHUNK = 256`) that never relocates live nodes on growth, paired with 32-bit generations for stale-safe `TimerHandle(NonZeroU64)`.

### 3.2 Sub-Millisecond Ordering and Lazy Bucket Classification

To preserve exact sub-millisecond `Instant` and tie-breaking `order` semantics while keeping O(1) insertion, each bucket lazily records `bucket_order` (`ASCENDING`, `DESCENDING`, `UNKNOWN_ORDER`) and caches its earliest node index in `bucket_min` / `earliest` / `overflow_min` atomics.

## 4. Per-Worker Sharded Timer Service ([sharded.rs](../../src/cel-timer/src/sharded.rs))

### 4.1 Core Concurrency Optimizations

- **Chunked capacity leases (`LEASE_CHUNK = 64`)**: each cache-padded `WorkerShard` manages local `leased_free` slots without touching `global_free` on steady-state schedule/cancel; excess slots return to global at `128`, and exhausted shards steal from surplus shards in fixed lock order.
- **Sleep-deadline wakeup deduplication (`WorkerSleep`)**: each timer worker tracks `Awake`, `ParkedInfinite`, or `ParkedUntil(Instant)`; inserting a later deadline skips redundant OS wakeups.
- **Zero-allocation ticket callbacks and batched firing (`FIRE_BATCH = 128`)**: `TimerEntry::Ticket(u64)` avoids per-timer closure boxing, firing expired batches outside the shard lock.
- **High-resolution cross-platform parking ([clock.rs](../../src/cel-timer/src/clock.rs))**: on Windows, `DeadlineParker` combines an auto-reset kernel event (`CreateEventW`) with `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` to avoid 15.6 ms timer jitter while retaining early notifications.

## 5. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Sharded Wait Registry | [wait_registry.rs](../../src/cel-nested-vm/src/wait_registry.rs) · [registrations.rs](../../src/cel-nested-vm/src/wait_registry/registrations.rs) | 256-shard tickets, single-winner `Phase`, reply byte budgets |
| Hierarchical Timing Wheel | [wheel.rs](../../src/cel-timer/src/wheel.rs) | 4-level 64-slot bitmap wheel, `NodeSlab`, sub-ms ordering |
| Sharded Timer Service | [sharded.rs](../../src/cel-timer/src/sharded.rs) | `LEASE_CHUNK = 64` leases, `WorkerSleep` deduplication, batched firing |
| High-Resolution Parker | [clock.rs](../../src/cel-timer/src/clock.rs) | `DeadlineParker` and Windows high-resolution waitable timer |
