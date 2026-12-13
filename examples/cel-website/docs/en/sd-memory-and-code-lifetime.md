# Memory Allocation, Logical Memory Metering, and Code Image Lifetime

## 1. Overview

Cel separates OS allocation, buffer pooling, logical execution-quota metering, and hot-upgrade code image lifetimes so each layer enforces clear boundaries without conflating incompatible metrics.

## 2. Hybrid Host Allocation Policy ([cel-allocator/src/lib.rs](../../src/cel-allocator/src/lib.rs))

`RuntimeAllocator` routes allocations header-free by `Layout::size()`:
- **`<= SMALL_LIMIT` (`512 KiB`)**: dispatched to `mimalloc::MiMalloc` for low-contention small objects and runtime metadata;
- **`> 512 KiB`**: dispatched to `std::alloc::System` to retain large multi-peer buffer throughput.

On Linux, an `.init_array` hook disables mimalloc THP (`MI_OPTION_ALLOW_THP = false`) and widens `MI_OPTION_PURGE_DELAY` to `100 ms` by default to prevent 5–14 ms synchronous THP split stalls during 64 KiB page purges, while preserving `MIMALLOC_*` environment overrides. `observer_report()` captures mimalloc stats into an 8 KiB buffer for Observer.

## 3. Zero-Copy Buffers, Arenas, and Bucketed Buffer Pools ([cel-memory/src/lib.rs](../../src/cel-memory/src/lib.rs))

- `SharedBytes`: `Arc<[u8]>` + `(start, end)` zero-copy slice views.
- `ActorArena`: `bumpalo::Bump` wrapper for fast per-Actor resettable allocations.
- `BufferPool` / `PooledBuffer`: organizes cached `Vec<u8>`s into capacity buckets (`BTreeMap<usize, Vec<Vec<u8>>>`) for $O(\log C)$ checkout; heap growth and zeroing run outside the pool lock. Returning buffers are zero-filled (`fill(0)`), zero-capacity and oversize buffers are rejected, and total cached bytes stay within `max_pool`.

## 4. Native Logical Memory Metering and Process-Wide Auditing

### 4.1 Synchronous Scope Meter ([meter.rs](../../src/cel-value-runtime/src/meter.rs))

Native LLVM checkpoint invocations run inside `cel_native_begin_v2` / `cel_native_end_v1` using `thread_local! RefCell<ManuallyDrop<Option<Meter>>>` (avoiding Rust TLS destructor glue inside unloadable DLLs). Every `cel_native_alloc_v1` and `Scratch` guard checks `used + size <= limit`, records peak usage, and tracks live pointers in `allocations`; on failure (`success == 0 || error != 0`), `cel_native_end_v1` automatically frees leaked allocations.

### 4.2 Process-Wide Allocation Audit Ledger ([audit.rs](../../src/cel-value-runtime/src/audit.rs))

With `native-memory-audit` enabled, host and DLLs report to a single `Ledger` via `cel_native_audit_v1(observer, image)`, attributing `c_bytes` and `rust_bytes` per code image (with optional 16-frame `RtlCaptureStackBackTrace` on Windows). Domain metrics (`DomainMemoryAttribution`) strictly separate Actor lifecycle counts, table bytes, wait reply bytes, and OS RSS.

## 5. Code Image Lifetime and Safe Live-Upgrade Unloading

### 5.1 Version Pinning and ABA-Safe Publication ([cel-code-lifetime/src/lib.rs](../../src/cel-code-lifetime/src/lib.rs))

Every active continuation frame, wait registration, and native callback holds an `Arc<CodeImage>` wrapping version, `release_id`, `state_schema`, and `keepalive: Arc<dyn Any + Send + Sync>`.
- `CodeRegistry::try_publication_permit()` grants a non-blocking exclusive `PublicationPermit` across pause, switch, migration, and resume (`PublicationBusy` on contention).
- Monotonic `epoch: u64` prevents ABA during `A -> B -> A` rollbacks in `activate_if_snapshot`.
- `isolate_native_drop` wraps final native unload callbacks in double `catch_unwind` (forgetting a doubly-panicking payload) so maintenance threads never unwind.

### 5.2 Dynamic Code Call Fast and Slow Paths ([scheduled_actor/code.rs](../../src/cel-nested-vm/src/scheduled_actor/code.rs))

`std::code::apply` resolves already-loaded synchronous modules on a lock-free `OnceLock<FastHandler>` fast path (`prepare_dynamic_call`) without hopping threads, falling back to a lazily spawned `cel-code` worker thread (64-slot bounded `SyncSender`) only when disk loading or verification is required.

## 6. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Hybrid Allocator | [cel-allocator/src/lib.rs](../../src/cel-allocator/src/lib.rs) | 512 KiB MiMalloc/System split, Linux THP tuning, Observer report |
| Memory & Buffer Pool | [cel-memory/src/lib.rs](../../src/cel-memory/src/lib.rs) | `SharedBytes`, `ActorArena`, bucketed `BufferPool` |
| Native Scope Meter | [meter.rs](../../src/cel-value-runtime/src/meter.rs) | `cel_native_begin_v2`/`end_v1`, `ManuallyDrop` TLS, failure cleanup |
| Allocation Audit Ledger | [audit.rs](../../src/cel-value-runtime/src/audit.rs) | Per-image C/Rust allocation attribution |
| Code Image Lifetime | [cel-code-lifetime/src/lib.rs](../../src/cel-code-lifetime/src/lib.rs) | `CodeImage`, `CodeRegistry`, `PublicationPermit`, epoch ABA defense |
| Dynamic Code Driver | [scheduled_actor/code.rs](../../src/cel-nested-vm/src/scheduled_actor/code.rs) | Lock-free fast `apply` and lazy `cel-code` loader thread |
