# Execution Paths and Backend Contracts

## Entry points and support

The Cel runtime has retired external LLVM AOT (`cel build`) and dynamic LLVM checkpoint segments (`--native-segments`), executing all user programs inside the managed VM through the embedded Cranelift JIT or reference engines:

| Execution Path | Entry Points | Supported Scope |
| --- | --- | --- |
| Cranelift native stack (`native-stack`) | Purely synchronous, non-suspending entries in `cel run`, `eval`, `run-project`, `test`, and Shell | Verified synchronous functions and funded scalar loops running directly on the host call stack with guard-page and depth metering. |
| Cranelift resumable frames (`resumable`) | Suspending async functions, Actor handlers, `serve`, `serve-node`, and `publish serve` | Explicit logical frames and resumable state-machine cut points supporting Reductions time-slice preemption, selective mailbox waits, timers, and async I/O resumption. |
| MIR, bytecode, and reference engines | Explicit Rust host `Engine` selection or constrained fallback paths | Semantic reference checking, regression verification, fallback evaluation for non-JIT profiles, and deterministic metering. |

Set `CEL_BACKEND_OBSERVABILITY=1` alongside `--json` to inspect the active `backend` (such as `"cranelift-jit"`) and `jitFrames` (`"native-stack"` or `"resumable"`) in the output `stats`. Passing `--check` performs frontend and link verification only, leaving `stats` empty; run the target case or `cel check FILE.cer --explain-jit` to confirm frame lowering.

## Shared semantics

1. **Value and fault equivalence**. Every valid program produces identical logical values across `native-stack`, `resumable`, and the MIR/bytecode reference engines. Integer overflow, division by zero, out-of-bounds indexing, and failed assertions follow unified fault codes and supervision/exception propagation rules.
2. **Evaluation order and observable effects**. Argument evaluation order, short-circuit operators, prior output, and external I/O effects match across engines. Uncaught faults abort remaining statements in the current flow while preserving already committed external I/O.
3. **Actor turn atomicity**. A managed Actor commits updated state only when its message turn returns normally (including normal domain `Result::Err` values). Runtime faults, resource budget exhaustion, or external cancellation discard uncommitted state mutations. For cross-handler mailbox ordering, timeouts, and `Ref` matching, see [Actors, Supervision, and Requests](../services/actor.md).
4. **Managed budgets and time-slice preemption**. All managed paths enforce call depth, logical memory, stdout byte limits, deadlines, and cancellation checks (`E_DEPTH`, `E_MEMORY`, `E_OUTPUT`, `E_DEADLINE`, `E_CANCELLED`). `fuelUsed` tracks cumulative work, while time-slice exhaustion yields and re-enqueues the Actor rather than terminating it.
5. **Wait registration and exact resumption**. Resumable frames record a pinned `CodeImage` reference, logical function/block/op coordinates, and live slot snapshots. Wakeups must match the `WaitRegistry` single-winner ticket, generation/epoch, and expected value shape; late completions are discarded cleanly.
6. **Boundary value isolation**. Scalars, aggregates, `Heap<T>` handles, and shared table or port handles cross runtime boundaries through checked interfaces; domain-local handles cannot be persisted or sent across nodes without wire codecs.

## Statistics that can vary

`steps`, `fuelUsed`, and `peakLogicalMemoryBytes` may differ slightly across frame representations (`native-stack` register residency versus `resumable` frame slots), register allocation, and batched accounting checkpoints. Scheduling slice granularity is an internal runtime detail while observable program results adhere strictly to the shared semantic contract above. Performance benchmarks should record the entry command, target platform, and `CEL_BACKEND_OBSERVABILITY=1` tier. See [Validation](../validation/README.md).
