# Shared Tables (ETS / OrderedSet / Cache / ZSet) and Resource Slot Directory Internals

## 1. Overview

Cross-Actor shared storage in Cel is split into two layers: a lock-free generational resource directory (`SlotDirectory`) that manages handle validation and last-reader reclamation, and six specialized table engines in `cel-table` built on 24-byte `SmallBytes` and chunked atomic quota leases.

## 2. Generational Resource Slot Directory: `SlotDirectory` ([slot_dir.rs](../../src/cel-nested-vm/src/concurrent/slot_dir.rs))

### 2.1 Handle Bit Layout and On-Demand Paging

Each 64-bit resource handle encodes a 48-bit generation tag (`gen_tag >= 1`) in the upper bits and a 16-bit slot index (`MAX_SLOTS = 65,536`) in the lower bits, organized into 64 lazily initialized pages of `PAGE_SIZE = 1024` `ArcSwapOption<SlotEntry<T>>` slots.
- `read(id)` loads the slot guard lock-free and verifies `entry.id == id`, rejecting stale handles.
- Closing a resource detaches the slot via `swap` while active readers continue safely; heavy table destruction (`cleanup: OnceLock<Cleanup<T>>`) runs automatically in the last reader's `Drop` outside any directory lock.

## 3. 24-Byte Inline Short Keys: `SmallBytes` ([small_bytes.rs](../../src/cel-table/src/small_bytes.rs))

Statically asserted at `size_of::<SmallBytes>() == 24`, `SmallBytes` stores payloads `<= 15` bytes inline (`INLINE_CAP = 15`, covering all `u64` keys and short strings with zero heap allocation) and larger payloads as `Arc<[u8]>`. Implementing `Borrow<[u8]>` enables zero-allocation lookups across `HashMap`, `IndexMap`, and `BTreeMap`, and `as_heap_arc()` feeds directly into JIT `CowBinary::ArcSlice`.

## 4. Internal Data Structures of Each Shared Table

### 4.1 `OrderedSetTable`: Key-Range Partitioned BTreeMap ([ordered_set.rs](../../src/cel-table/src/ordered_set.rs))

Starts as a single `BTreeMap<SmallBytes, Row>` and splits under the directory write lock when a partition exceeds `SPLIT_ROWS = 16,384`. Point operations acquire only the directory read lock and one partition lock, enabling parallel writes to disjoint key ranges. A thread-local `LAST` partition cache accelerates routing, `VERSION_LEASE_CHUNK = 1024` batches CAS versions, and `NEXT_WALK_CACHE`/`PREV_WALK_CACHE` prefetch up to `WALK_PREFETCH = 64` small rows (`<= 256` B) for sequential pagination.

### 4.2 `CacheTable`: Sharded TTL + Sampled Approximate LRU ([cache.rs](../../src/cel-table/src/cache.rs))

Each cache-padded shard stores an `IndexMap<SmallBytes, CacheEntry, FastBuildHasher>` for O(1) dense sampling and `swap_remove_index`. `get()` updates `last_access_ms` via `AtomicU64::fetch_max` under a **read lock only** (using `CLOCK_MONOTONIC_COARSE` on 64-bit Linux). Eviction samples `SAMPLE_K = 5` entries via a per-shard Xorshift RNG, and `evict_expired()` bounds work per call via a rotating cursor.

### 4.3 `ZSetTable`: 56-Byte Parent-Linked Order-Statistic Treap + Single-Hash Index ([zset.rs](../../src/cel-table/src/zset.rs))

Provides O(1) `zscore` and $O(\log N)$ rank/range queries via a contiguous `Vec<TreapNode>` slab (56 bytes exact per node: `OrderedScore`, `SmallBytes`, `priority`, `size`, `left`, `right`, `parent`) paired with a `hashbrown::HashTable<u32>` storing only slab indices (zero duplicate member bytes). Range traversals use an inline `[MaybeUninit<...>; 64]` stack (`RangeStack`) to avoid heap allocations.

### 4.4 `Bag` / `DuplicateBag`: Three-State Self-Promoting Buckets ([bag.rs](../../src/cel-table/src/bag.rs))

Each key bucket evolves through `BagItems`: `One(SmallBytes)` (zero `Vec` allocation), `List(Vec<SmallBytes>)` (flat vector for small buckets and `duplicate_bag`), and `Indexed(Box<IndexSet<...>>)` (promoted at `DEDUP_PROMOTE_THRESHOLD = 16` for unique `bag` O(1) membership and removal). Lookups enforce `LookupBudget { max_items, max_bytes }` before allocating result pages.

### 4.5 Shared Chunked Quotas and Lock-Free Cleanup

All sharded tables enforce strict entry and byte caps via `ChunkedQuota` + per-shard `ShardLease` without hot global atomics on steady-state writes, and always drop removed/cleared values outside shard locks.

## 5. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Generational Slot Directory | [slot_dir.rs](../../src/cel-nested-vm/src/concurrent/slot_dir.rs) | 64K paged `ArcSwapOption` slots and last-reader cleanup |
| Inline Short Bytes | [small_bytes.rs](../../src/cel-table/src/small_bytes.rs) | 24-byte `SmallBytes` (15B inline + `Arc<[u8]>`) |
| Range-Partitioned OrderedSet | [ordered_set.rs](../../src/cel-table/src/ordered_set.rs) | 16K-row dynamic BTreeMap splits and walk prefetch cache |
| Sharded TTL/LRU Cache | [cache.rs](../../src/cel-table/src/cache.rs) | Read-lock `fetch_max` LRU and `SAMPLE_K = 5` eviction |
| Order-Statistic ZSet | [zset.rs](../../src/cel-table/src/zset.rs) | 56B Treap slab + `HashTable<u32>` zero-duplicate index |
| Bag & ETS Wrappers | [bag.rs](../../src/cel-table/src/bag.rs) · [ets/mod.rs](../../src/cel-table/src/ets/mod.rs) | Three-state buckets, `LookupBudget`, and ETS table API |
