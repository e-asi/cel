# Changelog

All notable changes to Cel / UCell are documented in this file.

## [Unreleased]

### Added
- **Erlang 4-Part `try ... of ... catch ... after ... end`, `std.exception` & Crash-Safe `defer` LIFO Unification**:
  - Added full Erlang-aligned 4-part `try Exprs [of ...] [catch Class:Reason[:Stack] -> ...] [after ...] end` across all 5 execution backends (MIR interpreter, bytecode, synchronous Cranelift JIT, async `OwnedPlan` / `owned_async`, and C1M stackless Cranelift JIT `proc_stackless` / `proc_engine`) with zero entry/exit instructions on the normal path and `+0 B` to `ProcessSlot (320B)`, `SlimActorHeap (<= 128B)`, `SavedCkptFrame`, and async `Waiting`/`Parent` frames.
  - Added `stdlib/std/exception.cer` (`exception:throw/1`, `exception:raise/2`, `exception:stacktrace/0`) alongside unqualified `throw/1` and `raise/2` builtins, mandatory explicit catch class patterns (`'error' | 'exit' | 'throw'` or bare wildcard `catch _ ->`), on-demand `:Stacktrace` formatting, `of` / `catch` fault-domain isolation, and local catchable `process:exit_self/1` vs. uncatchable external `process:exit(pid, 'kill')` (`<= 50 µs` preemption SLA) and sandbox quota aborts.
  - Unified `defer` (`defer Expr`, `defer { ... }`, `defer begin ... end`) by folding lexically right-to-left into nested `try ... after ... end`, guaranteeing strict LIFO execution on normal return, early `return`, `?`, loop `break`/`continue`, and catchable runtime faults across sync and async `await` call frames, with compile-time escape rejection and explicit `BasicBlock.fault_target` CoW alias preservation.
- **Erlang-Style Scheme A Binary Bitfields (`1..=64`-bit), UTF-16/UTF-32, Segmented Binary Comprehensions & Inline JIT Lowering**:
  - Added arbitrary `1..=64`-bit integer bitfield construction and pattern matching within 8-bit byte-aligned boundaries (`sub-byte` fields, `24/40/48/56`-bit integers, `big`/`little`/`native`, `unsigned`/`signed` two's-complement truncation and sign extension, bitfield-sized `:len/binary` slices, nonlinear duplicates, and `BinaryCoverage` exhaustiveness) with zero `SharedBytes` overhead.
  - Added `/utf16` and `/utf32` (`big`/`little`/`native`) string and Unicode scalar construction/matching alongside segmented binary/list/map comprehensions (`<<out || <<pat>> <= bin>>`).
  - Lowered `/utf8` (RFC 3629), `/utf16`, `/utf32`, and `1..=64`-bit signed pattern segments to pure inline `Op::BinaryGet` loads and 2-instruction arithmetic shifts, and hoisted dynamic pre-evaluation for Cranelift `PendingBinary` `<= 8`-byte header + `call_binary_from_u64_concat` fusion.
- **Distributed Tracing & Custom Wire Fast Path**:
  - Added `cel_distributed::trace` (`RequestContext`, W3C `traceparent`/`tracestate`, JSON log line formatter).
  - Kept custom lightweight `CELACT06` wire format as the zero-overhead default fast path; added `CELACT07` TLV + 4-byte CRC32 frame encoding when `trace: Some(...)` is explicitly attached.
  - Added `Handle::request_with_trace`, `Incoming::trace()`, and `std/logger.cer` W3C `traceparent` helpers.
  - Added `cel_distributed::schema_bridge` for optional `cel-schema` payload validation and cross-version state adaptation (`v1 <-> v2`).
- **Cluster Verification & Benchmarks**:
  - Added `tests/integration/cluster.py` (N=3 cluster `pg` convergence & `SIGKILL` fault injection).
  - Added `tests/integration/cluster-soak.py` (long-running stability & RSS `< 5%/h` drift gate).
  - Added `--suite distributed` (`rpc_bench`) to `tests/performance/run.cjs`.
- **Erlang Ergonomics & Interactive Tooling**:
  - Added `stdlib/std/cel.cer` (`hd`, `tl`, `length`, `reverse`, `append`, `member`, `max`, `min`, `abs`) with lowest-priority on-demand auto-import.
  - Added `user_default.cer` auto-loading and interactive shell aliases (`h`, `q`, `l`, `pwd`, `ls`, `cd`, `memory`) in `cel shell`.
  - Added `sys:suspend/1`, `sys:resume/1`, `sys:is_suspended/1`, `sys:trace/2`, `sys:get_state/1` and `debug:trace_actor/2`, `debug:actor_state/1`.
- **Testing, Formatting & Grammar Tooling**:
  - Upgraded `stdlib/std/test.cer` with structured expected/actual diff, `std::debug::stacktrace()`, `assert_ne`, `assert_ok`, `assert_err`, and deterministic property-testing helper `for_all_i64`.
  - Upgraded `cel test` failure rendering for clean multiline diffs and stacktraces.
  - Added `--style erlang|rust` and `--write` to `cel fmt`.
  - Added `cel fix [PATH] [--style erlang|rust] [--check] [--json]` mechanical style fixer.
  - Added `cel grammar [--ebnf|--json|--textmate]` synced directly with `celc-lexer::LEXER_KEYWORDS` and `CONTEXTUAL_KEYWORDS` (including canonical `try_expr`, `catch_clause`, `after_clause`, and `defer_stmt` productions).
- **Supply Chain & Security**:
  - Added zero-dependency FIPS 180-4 SHA-256 directory tree digest generation and verification in `cel.lock`.
  - Added `docs/security/threat-model.md` and `docs/migration/erlang-to-cel.md`.

### Changed
- Unified keyword tables in `celc-lexer` (`LEXER_KEYWORDS`, `CONTEXTUAL_KEYWORDS`, including `try`, `catch`, `after`, `defer`) as the single source of truth for LSP, `cel grammar`, VS Code/TextMate, and IDEA highlighters.
