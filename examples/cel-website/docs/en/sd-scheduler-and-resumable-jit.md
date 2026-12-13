# Scheduler, Resumable Execution (Continuations / Resumable JIT), and Time Slicing

## 1. Overview

Cel runs high-concurrency Actors on a small pool of OS worker threads through four cooperative layers: a sharded work-stealing scheduler (`cel-scheduler`), stackless async MIR and owned resumable frames (`owned_async`), a cooperative Cranelift resumable JIT (`resumable_jit`), and optional LLVM checkpoint native segments (`native_segments`).

## 2. Work-Stealing Scheduler ([cel-scheduler/src/lib.rs](../../src/cel-scheduler/src/lib.rs))

### 2.1 Sharded External Injectors and Cache-Line Isolation

Built on `crossbeam_deque`, each worker runs a local FIFO deque (`ACTIVE_WORKER` TLS fast path) while external submitters (timers, network reactors, host callers) spread across `1..=256` cache-line-aligned `ExternalShard` injectors via a stable per-thread `EXTERNAL_SHARD` seed. Each shard carries a lock-free `admission` atomic (`STOPPED_BIT` + in-flight count) for clean shutdown barriers.

### 2.2 Dekker Double-Check Bitmaps and Lost-Wakeup Defense

A 256-bit `external_nonempty: [AtomicU64; 4]` bitmap pairs with an `idle` worker bitmap using `SeqCst` Dekker fences so concurrent enqueue and worker parking never lose a wakeup. `wake_idle_preferred` targets the preferred worker first for cache affinity, rotating via `wake_cursor` otherwise; `dispose_untrusted` uses double `catch_unwind` to isolate panicking drops.

## 3. Async MIR and Owned Resumable Frames

### 3.1 Stackless Async MIR State Machine ([celc-async-mir/src/lib.rs](../../src/celc-async-mir/src/lib.rs))

Functions with suspension effects lower to `FunctionMir` with explicit numbered frame `slots` and `State` transitions (`Exit::Await` / `Exit::Complete`). Native pointers, borrowed references, and Actor state handles are forbidden in frame operands before codegen.

### 3.2 `owned_async` Resumable Frames ([owned_async.rs](../../src/cel-nested-vm/src/owned_async.rs))

`owned_async` retains the exact `(block, next_op)` MIR cursor across yields without replaying prior instructions. `AwaitRequest` is intentionally non-`Clone` (one-shot effect transfer), `AwaitTicket` binds invocation generation and `CodeImage` version, and `Options` / `SharedBudget` / `OutputBudget` enforce non-resetting request quotas and the 64 MiB logical live-value limit.

## 4. Cranelift Resumable JIT ([resumable_jit.rs](../../src/cel-nested-vm/src/resumable_jit.rs))

`resumable_jit` compiles MIR CFGs and resume switches into native Cranelift code returning six status codes (`YIELDED`, `SWITCHED`, `COMPLETE`, `ARITHMETIC`, `AWAIT`, `FAILED`), with direct host sites (`direct_send`, `direct_call`, `direct_request`, `direct_receive`, `direct_sleep_ms`, `table_point`, `packet4_io`, `code_apply`). [budget.rs](../../src/cel-nested-vm/src/resumable_jit/budget.rs) precomputes `PlannedBudget` terms so safepoint metering inspects only 0–2 dynamic operand sizes.

### 4.1 Funded Scalar Loop Register Optimization ([funded.rs](../../src/cel-nested-vm/src/resumable_jit/scalar/funded.rs))

For eligible scalar loops (`<= 64` registers, `<= 128` total ops, `<= 32` non-Phi ops per block), `funded.rs` computes reverse post-order (RPO), identifies loop headers, and calculates `bound[header]`—the maximum forward reduction cost to the next header. When remaining slice budget is `>= bound[header]`, intermediate scalars remain in native CPU registers across blocks with coalesced `carries` accounting; when budget runs low, execution seamlessly falls back to the exact per-block path preserving precise resume cursors, cancellation, and arithmetic faults.

## 5. Optional LLVM Checkpoint Native Segments ([native_segments.rs](../../src/cel-nested-vm/src/native_segments.rs))

Under ABI `llvm-owned-checkpoints-v2`, pure compute segments can be compiled to cached dynamic libraries (`DEFAULT_CACHE_MAX_ENTRIES = 32`, `Mode::Strict` or `Mode::Preferred`). The host retains full scheduling and effect ownership, passing `charge` and `emit` C callbacks and bounding each slice by `quantum = min(budget, segment_fuel)` (default `16384`), while bridging inputs/outputs via `BorrowedBuffer`.

## 6. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Work-Stealing Scheduler | [cel-scheduler/src/lib.rs](../../src/cel-scheduler/src/lib.rs) | Local deques, sharded injectors, Dekker wakeups |
| Stackless Async MIR | [celc-async-mir/src/lib.rs](../../src/celc-async-mir/src/lib.rs) | Async state machine and frame slot lowering |
| Owned Resumable Frames | [owned_async.rs](../../src/cel-nested-vm/src/owned_async.rs) | MIR cursors, `AwaitTicket`, `SharedBudget` |
| Cranelift Resumable JIT | [resumable_jit.rs](../../src/cel-nested-vm/src/resumable_jit.rs) · [budget.rs](../../src/cel-nested-vm/src/resumable_jit/budget.rs) | Cooperative native codegen and `PlannedBudget` |
| Funded Scalar Loops | [funded.rs](../../src/cel-nested-vm/src/resumable_jit/scalar/funded.rs) | Header budget checks and register-resident loops |
| LLVM Checkpoint Segments | [native_segments.rs](../../src/cel-nested-vm/src/native_segments.rs) | Dynamic library checkpoint ABI and `charge`/`emit` callbacks |
