# Changelog

All notable changes to Cel / UCell are documented in this file.

## [Unreleased]

### Added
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
  - Added `cel grammar [--ebnf|--json|--textmate]` synced directly with `celc-lexer::LEXER_KEYWORDS` and `CONTEXTUAL_KEYWORDS`.
- **Supply Chain & Security**:
  - Added zero-dependency FIPS 180-4 SHA-256 directory tree digest generation and verification in `cel.lock`.
  - Added `docs/security/threat-model.md` and `docs/migration/erlang-to-cel.md`.

### Changed
- Unified keyword tables in `celc-lexer` (`LEXER_KEYWORDS`, `CONTEXTUAL_KEYWORDS`) as the single source of truth for LSP, `cel grammar`, and editor grammars.
