# Actor Messaging, Mailboxes, and Addressing Pipeline

## 1. Overview

Cel's Actor messaging pipeline balances high multi-producer throughput, strict single-Actor turn serialization, and low-latency local/selective receives across five stages: segmented directory lookup, local direct fast-path or bounded admission, MPSC linked inbox publication, scheduled turn execution with staged state commit, and O(1) `RefMailbox` selective reply delivery.

## 2. Sharded Paged Addressing: `ActorDirectory`

[actor_directory.rs](../../src/cel-nested-vm/src/actor_directory.rs) maps monotonic opaque `u64` Actor IDs without allowing stale IDs to alias reused slots:
- **64 shards × 64-slot pages**: consecutive IDs stripe across `SHARDS = 64` `RwLock<HashMap<u64, Page<T>>>` shards, then group into 64-slot pages (`PAGE_SLOTS = 64`).
- **Three adaptive page states**: `One(u8, Arc<T>)`, sorted `Sparse(Vec<(u8, Arc<T>)>)` (binary search), and `Dense { slots: Box<[Option<Arc<T>>; 64]>, live }` (O(1) array indexing), with hysteresis promotion at `PROMOTE = 24` and demotion at `DEMOTE = 8`.
- **Drop outside locks**: replaced or removed `Arc`s are always dropped after releasing the shard write lock.

## 3. Lock-Free MPSC Linked Inbox and Compact Ingress Payloads

### 3.1 64-Byte Compact `Ingress` Payloads ([scheduled_actor.rs](../../src/cel-nested-vm/src/scheduled_actor.rs))

`Ingress` is statically asserted to fit within a single 64-byte cache line (`size_of::<Ingress>() <= 64`), offering `SendU64`, `SendScalars` (up to 4 inline `u64` words with zero heap allocation), `SendFlat`, `Host(u64)`, and general `Send(DirectMessage)`.

### 3.2 MPSC Linked Inbox and ABA-Free Node Recycling ([mpsc_inbox.rs](../../src/cel-nested-vm/src/mpsc_inbox.rs))

- Lazy stub allocation with atomic head exchange and link publication; the scheduler consumer never spins on an incomplete producer link.
- Two-tier bounded node cache: thread-local `NODE_POOL` (`NODE_POOL_CAP = 512`, `<= 4096` bytes) plus consumer-to-producer batch `Recycle` (`RETURN_BATCH = 64`) drained via whole-chain `AtomicPtr::swap(null, AcqRel)` (no pointer CAS, eliminating ABA).
- **Batched scalar send chains (`BoundSend`)**: verified scalar loops targeting an unbounded inbox wake immediately on the first send, then chain up to 64 repeated `u64` messages via `push_unbounded_chain` before one publication and wakeup.

## 4. Local Synchronous Direct Path and Scalar Leaf Fast Path

When the target local Actor is idle with no earlier queued messages and supports synchronous execution, the caller's worker runs the handler inline without mailbox queuing. For short, acyclic, effect-free scalar handlers (`<= 32` regs, `<= 32` ops, `<= 8` blocks, `INLINE_FUEL = 64`), [actor_scalar_leaf.rs](../../src/cel-nested-vm/src/actor_scalar_leaf.rs) executes a `StraightLine` scalar plan directly, falling back cleanly to the ordinary path on any arithmetic fault or limit.

## 5. `Ref` Identity and `RefMailbox` Selective Receive

### 5.1 24-Byte Opaque `Reference` ([reference.rs](../../src/cel-mailbox/src/reference.rs))

Each `Reference` packs a random 128-bit process `incarnation` (`getrandom`) and a monotonic 64-bit `serial` allocated in thread-local blocks of `SERIAL_BLOCK = 256`. Exhaustion at `u64::MAX` returns `RefError::Exhausted` without wrapping.

### 5.2 Dual-Intrusive-List + Hash-Indexed `TaggedMailbox` / `RefMailbox` ([cel-mailbox/src/lib.rs](../../src/cel-mailbox/src/lib.rs))

Under one mutex, `RefMailbox<M>` (`TaggedMailbox<M, Reference>`) maintains a global intrusive doubly-linked FIFO (`nodes: HashMap<u64, Node>`) and per-`Ref` intrusive FIFO chains (`by_tag: HashMap<Reference, TagList>`):
- Exact-`Ref` receive unlinks in expected **O(1)** without scanning unrelated messages or copying payloads.
- Multi-`Ref` `select` / `wait_any` compares each candidate's head sequence in $O(|\text{refs}|)$.
- **Two-phase `ReceiveClaim`**: claiming preserves the node's original position and capacity slot until `commit()`; dropping a claim on cancellation, encoding error, or backpressure restores the message in place without reordering. Single-turn batches cap at `MAX_RECEIVE_BATCH = 4096`, and all payload drops occur outside the mutex.

## 6. Turn State Transactions and Service Policy

Each Actor runs one active business turn at a time, staging `state` updates and committing them atomically only on normal return while discarding staged state on runtime fault, timeout, or cancellation. `ServicePolicy` separates trusted `control_handlers` from deadline-bounded business requests.

## 7. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Segmented Actor Directory | [actor_directory.rs](../../src/cel-nested-vm/src/actor_directory.rs) | 64-shard `One`/`Sparse`/`Dense` paged directory |
| MPSC Linked Inbox | [mpsc_inbox.rs](../../src/cel-nested-vm/src/mpsc_inbox.rs) | Lazy stub, TLS pool, ABA-free batch `Recycle` |
| Scheduled Actor Pipeline | [scheduled_actor.rs](../../src/cel-nested-vm/src/scheduled_actor.rs) | 64B `Ingress`, `BoundSend` chaining, admission & local fast path |
| Scalar Leaf Executor | [actor_scalar_leaf.rs](../../src/cel-nested-vm/src/actor_scalar_leaf.rs) | Acyclic short scalar handler inline execution |
| Selective Mailbox & `Ref` | [cel-mailbox/src/lib.rs](../../src/cel-mailbox/src/lib.rs) · [reference.rs](../../src/cel-mailbox/src/reference.rs) | `RefMailbox`, `ReceiveClaim`, and 24-byte `Reference` |
| Ref Actor Integration | [ref_actor.rs](../../src/cel-nested-vm/src/ref_actor.rs) | `request`/`receive`/`post` and reply byte quotas |
