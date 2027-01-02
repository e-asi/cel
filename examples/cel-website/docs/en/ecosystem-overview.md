# Cel Standard Library and Ecosystem: The Three-Tier Backend Stack

Whether a backend language can carry large production systems depends not only on its compiler and scheduler kernel, but on **whether its standard library and domain ecosystem are cohesive, complete, and free of hidden performance cliffs**. When engineers have to stitch together dozens of incompatible third-party packages just to get an HTTP/3 gateway, connection pool, rotating async logger, binary protocol compiler, or database pool, both development velocity and operational reliability suffer.

Built directly atop the static type system and C1M stackless Actor runtime introduced in [What Is Cel](Cel语言全景导览.md), Cel organizes its libraries into a **three-tier pure-`.cer` backend stack** compiled end-to-end into native machine code.

## 1. Overview of the Three-Tier Library Architecture

Cel separates foundational primitives, zero-fallback production frameworks, and specialized domain engines into three clear layers:

| Tier | Location & Distribution | Scope | Role & Boundary |
| :--- | :--- | :--- | :--- |
| **Tier-1 Built-In Standard Library** | `stdlib/std/` (precompiled inside the single `cel` binary) | **90 public modules** (1,381 exported APIs) | Zero-config and zero-install; invoke `mod:func()` directly in any `.cer` file or `cel shell` across containers, OTP, sharded tables, kernel-pruned filesystem watching, networking primitives, crypto, and codecs |
| **Tier-2 Zero-Fallback Production Libraries** | `stdlib/{eWSrv,eWCli,eNet,eLog,gTimer,eSync}` | **6 production frameworks** (34 core modules) | Verified under the C1M stackless JIT `(0, 0)` zero-fallback gate: L7 full-protocol gateway, domain-isolated connection pool, L4 TCP/UDP/PROXY ingress, storm-proof rotating logger, sharded timers, and zero-Port live hot-reload/cluster sync |
| **Tier-3 Official `e-asi` Ecosystem** | `github.com/e-asi/*` (declared via `cel.config` `{deps, [...]}`) | **10 pure-`.cer` repositories** | Official zero-C-dependency engineering suites: 5-language wire protocol compiler, 9-target Excel config compiler, native MySQL & PostgreSQL drivers, multi-key ACID write-back cache, topological build engine, worker pools, and gameplay engines (`eSync` is now built into Tier-2 `stdlib/eSync`) |

## 2. Tier-1 Built-In Standard Library (90 Modules by Domain)

The built-in library groups everyday backend building blocks into four domains (every public type, signature, and runnable example is searchable in the **Library** tab):

### 1. Core Values, Sequences, and Persistent Containers

- **Core conversions and exact numerics**: `cel` (atoms, strings, numbers, and active scheduler count—analogous to Erlang's `erlang` module), `math`, `bigint` (arbitrary-precision signed integers), `decimal` (exact base-10 arithmetic with ties-to-even rounding), `rand` (lock-free deterministic Xorshift64 PRNG), `option`, and `result`.
- **Text and high-speed binary processing**: `string` (UTF-8 slicing, grapheme iteration, zero-alloc `byte_at` scanning), `unicode` (NFC/NFD normalization), and `binary` (zero-copy `CowBinary` slices, arbitrary bit-width integer reads, precompiled multi-pattern `Cp` matcher, 64-bit WebSocket XOR masking `xor_mask4`, and table-driven HPACK Huffman codecs).
- **Contiguous vectors and persistent collections**: `vec` (flat-slot contiguous dynamic arrays with O(1) `VecStorage::Shared` slices), `lists` (higher-order transforms, stable tuple `keysort`, and O(N) `uniq_hash`), `list` (persistent singly linked lists), `maps` (8-way radix-tree Copy-on-Write insertion-ordered maps), `proplists`, `sets` / `ordsets` / `set`, `gb_trees` (16-byte bit-packed SoA balanced trees), `tree`, `queue`, and `stack`.

### 2. C1M Processes, OTP Behaviors, and Dynamic Code Services

- **Lightweight processes and structured exceptions**: `process` (`spawn` / `spawn_link` / `spawn_monitor`, `trap_exit`, lock-free global O(1) `AtomPidTable` registry, bookmark-indexed `make_ref` selective receive, and `<= 320 B` deep `hibernate`), paired with `exception` (`'error' | 'exit' | 'throw'` raising and cross-suspension stacktrace capture).
- **OTP supervision and cluster RPC**: `gen_server` (typed `From<R>` deferred replies, timeouts, continuations, and hibernation), `gen_statem` (event `postpone` and generation-guarded state timers), `supervisor` (declarative supervision trees and worker pools), `application` (topological startup and graceful drain hooks), `pg` (local and cluster process groups with change subscriptions), `distributed`, `erpc` (allowlisted RPC and parallel `multicall`), and `node_message` (batched framing and UCT transport).
- **In-process compilation, atomic hot-loading, and live inspection**: `compile` (in-VM topological batch compilation of `.cer` files or in-memory source into `.ccm` bytecode), `code` (module search paths, `load_binary`, and all-or-nothing multi-module `atomic_load`), `sys`, `debug`, and `observer` (live Web Observer telemetry dashboard).

### 3. Sharded Shared Tables, Synchronization, and Local Storage

- **Six adaptive sharded off-heap table engines**: `ets` (`set` / `ordered_set` / `bag` with typed column schemas, 4-slot `u64` inline fast paths, and cursor-paginated queries), `ordered_set_table`, `cache_table` (millisecond TTL + sampled approximate LRU), `zset_table` (56-byte parent-linked Order-Statistic Treap leaderboards), `bag_table`, and `duplicate_bag_table` (plus compatibility facade `table`).
- **Fast state and concurrency primitives**: `persistent_term` (zero-copy global read-mostly configuration), `process_dict` (per-Actor dictionary), `atomic` (sequentially consistent scalars and fixed-size `u64`/`i64` atomic arrays), `mutex` (timed turn mutexes), and `glock` (deadlock-free sorted slot locks and multi-key table `txn`).
- **Sandboxed local persistence, filesystem watching, and timers**: `dets` (on-disk key-value tables), `disk_log` (recoverable append-only logs), `fs` / `file` / `filelib` / `filename` (strictly confined to `--io-root` via `cap_std`), `fs_watch` (non-blocking native `inotify` / `FSEvents` / `ReadDirectoryChangesW` / `kqueue` and container `PollWatcher` fallback with kernel-level `.git`/`.svn`/`.idea` directory pruning and sliding debounce), `time`, and `timer` (`send_after` / `cancel` / `read_timer` backed by per-worker 96-byte timing wheels).

### 4. Native Networking, Cryptography, and Multi-Format Codecs

- **Full-stack transport primitives**: `dns`, `tcp` (`Packet2` / `Packet4` / `Line` framing, 256-segment stack `writev` vectored writes, and `active_n` backpressure), `udp`, `tls` (TLS 1.3, ALPN negotiation, and in-place proxy tunnel upgrade), `http`, `http1`, `http2`, `http3` (native QUIC multiplexing), `ws` (RFC 6455 WebSocket), and `http_client`.
- **Cryptography and compression**: `crypto` (SHA-256/384/512, HMAC, PBKDF2, AES-128/256-GCM, ChaCha20-Poly1305 AEAD, and OS CSPRNG), `zlib` (zlib/gzip/raw deflate, CRC-32, Adler-32), `zip` (in-memory archives), `base64`, and `hex`.
- **Multi-format configuration, templates, and isolated OS ports**: `json`, `toml`, `yaml`, `xml`, `csv` (RFC 4180 zero-alloc scanner), `config`, `template` (single-pass zero-copy Mustache renderer), `uri_string` (RFC 3986), `re` (linear-time regex), `term` (UCT v1 wire serialization with atom allowlists), `port` (`--allow-port` isolated external subprocesses with `line` / `packet4` framing and tree cleanup), `os`, `io` / `io_lib`, `logger` (structured JSON + W3C `traceparent` context), `test` (unit + shrinking property tests), and `utTc` (nanosecond latency percentile & memory delta harness).

## 3. Tier-2 Zero-Fallback Production Libraries (Six Flagship Components)

Built in pure `.cer` inside `stdlib/`, six production frameworks provide high-throughput networking, live hot-reloading, and operations out of the box—every module precompiled to `.ccm` and verified for `(0, 0)` C1M stackless JIT zero-fallback execution:

### 1. eWSrv: Unified Full-Protocol Server Gateway

Import `eWSrv` and supply a single `Req -> Resp` handler without managing raw sockets or per-protocol framing loops:

- **Single-facade multi-protocol serving**: Uniformly serves HTTP/1.1 Keep-Alive pipelines, HTTPS (TLS 1.3), HTTP/2 (TLS ALPN and cleartext H2C, concurrent stream dispatch, bidirectional `> 64 KiB` flow-control queues), **HTTP/3 (QUIC)**, constant-memory `Range` static file streaming, and MIME-filtered auto-Gzip;
- **Real-time gateway hooks**: Built-in `start_gateway` **pre-101 WebSocket handshake authentication**, cross-coroutine lock-free `ws_send` push channels, and real-time incremental `sse_stream` / Chunked streaming (`StreamPumpStart`) tailored for LLM token streaming and live event buses;
- **Hardened against RFC smuggling and HTTP/2 CVEs**: Enforces RFC 9112 `TE`/`CL` smuggling checks and full C0/DEL header sanitization, blocks `//` multi-slash path traversal, forces HPACK `0001xxxx` Never-Indexed encoding on sensitive headers, and enforces sliding-window rate budgets against HTTP/2 Rapid Reset (CVE-2023-44487), MadeYouReset, empty `DATA` frames, 1-byte `WINDOW_UPDATE` floods, and WebSocket Ping floods (`64/s`).

### 2. eWCli: Full-Protocol Connection Pool and Streaming Client

The outbound counterpart to `eWSrv`, purpose-built for high-concurrency service meshes and streaming AI gateways:

- **Security-domain-isolated two-tier pooling**: Combines per-coroutine L1 hot slots, daemon-owned L2 sharded ETS pools, and cross-Actor shared HTTP/2 and HTTP/3 QUIC multiplexing sessions; pool keys and circuit breakers strictly isolate `verify_none`, CA SHA-256 fingerprints, proxies, and origin bytes, while monotonic `req_id` tags prevent late replies from crossing requests and cross-origin `302` redirects strip sensitive credentials automatically;
- **Automatic `Alt-Svc: h3` upgrade and instant fallback**: Transparently upgrades eligible origins to QUIC and immediately evicts broken UDP paths back to TCP/TLS without failing active traffic;
- **True streaming SSE / NDJSON and billing-safe retries**: Dual `first_byte_timeout_ms` and `chunk_idle_timeout_ms` watchdogs pair with `429`/`503` `Retry-After` backoff that locks out retries the instant `streamStarted` fires, preventing duplicate upstream LLM billing.

### 3. eNet: Layer-4 TCP/TLS/PROXY/UDP Ingress Engine

A high-concurrency Layer-4 server substrate for game servers, custom binary gateways, and IoT brokers:

- **Unified four-transport ingress with In-Place Acceptor Promotion**: Covers `open_tcp`, `open_tls`, `open_ppt` (**HAProxy / AWS NLB PROXY Protocol v1 & v2 + TLV** real client IP passthrough), and `open_udp` (`DirectUdp` `{IP, Port}` session demultiplexing with idle eviction); spawns `max(8, cel:schedulers() * 4)` stackless Acceptors that immediately spawn a replacement on `accept` and **promote themselves in place into the session coroutine** with zero `controlling_process` handoff latency;
- **Zero-alloc framing and L4 access guards**: Native `Packet2` (2-byte BE length prefix), `Packet4` (4-byte BE length prefix), `Line`, `Raw`, and `send_vectored` writes, protected by dual-stack IPv4/IPv6 CIDR allow/deny lists, lock-free millisecond token-bucket rate limiters, and atomic connection caps.

### 4. eLog and gTimer: Storm-Proof Async Logging and Sharded Business Timers

- **`eLog` (multi-sink rotating async logger with storm protection)**:
  - **`~102 ns` zero-alloc fast-reject gate**: Disabled severities short-circuit inside the caller via an 8-bit `persistent_term` mask check (`9.75M calls/s` measured) with zero string formatting, clock syscalls, or mailbox traffic;
  - **Adaptive `64 KiB` micro-batching, dual rotation, and live entity tracing**: Coalesces bursts into `64 KiB` `write()` syscalls (with forced `fsync` on `error`+), rotates by size and BSD `newsyslog` dates (`$H/$D/$W/$M`) with automatic `mv`/`rm` handle self-healing, enforces 4-stage overload protection (UTF-8-safe truncation, `hwm` rate cap, async/sync hysteresis backpressure, and queue-flood shedding), and supports dynamic live `Trace` hijacking for targeted entities (such as a single `role_id`).
- **`gTimer` (sharded global business timer service)**:
  - Layered over per-worker lock-free 96-byte timing wheels (`3.34M wheel_ops/s` raw set+cancel), offering both **zero-ETS raw `TimerRef` timers** and **sharded ETS timers keyed by `u64` entity ID or `String` name**;
  - Re-arming an existing name or ID atomically replaces the entry via versioned CAS, cancels the old `TimerRef` in $O(1)$, and uses a **64-bit monotonic Token to prevent ABA races** if an expiring message was already enqueued; supports both `ExecStrategy::Inline` (strict per-entity FIFO ordering with `Bind`/`ByKey`) and `ExecStrategy::Spawn` (isolating heavy callbacks).

### 5. eSync: Zero-Port Kernel-Pruned Live Hot-Reload and Cluster Sync

Bundled directly in `stdlib/eSync` with precompiled `.ccm` modules, `eSync` delivers zero-external-binary live incremental compilation, cascading hot-reload, and cluster sync without requiring `--allow-port`:

- **Kernel-level noise-directory pruning and policy pushdown**: Pushes monitored extensions (`.cer` / `.ccm` / `.config`), VCS and IDE noise directories (`.git`, `.svn`, `.idea`, `node_modules`, etc.), `del` blacklisted subtrees, `only` allowlisted roots, and `addOnly` `NonRecursive` mounts directly into `std.fs_watch` at OS watch registration time—consuming zero watch descriptors on excluded trees and causing zero spurious wakeups;
- **Reverse-DAG cascading reload, live config refresh, and two-hop cluster broadcast**: Automatically recompiles modified `.cer` sources (including editor `.tmp -> rename` atomic saves) and reverse `import` / `?mod::MACRO` dependents via in-process `compile:files_batch` + all-or-nothing `code:atomic_load`, refreshes `.config` files into `esCfgSync:getv/1`, self-heals from event queue overflow via content-hash rescanning, reports container `PollWatcher` fallback diagnostics, and broadcasts `.ccm` updates across `swSyncNode` clusters.

## 4. Tier-3 Official e-asi Pure-.cer Ecosystem (10 External Repositories)

Alongside [`e-asi/eSync`](https://github.com/e-asi/eSync) (now promoted directly into Tier-2 `stdlib/eSync`), 10 external pure-`.cer` packages under [`github.com/e-asi`](https://github.com/e-asi) provide zero-C-dependency domain engines ready to declare in `cel.config`:

### 1. Cross-Language Protocol and Config Compilers (genProto / genCfgs)

- **[`e-asi/genProto`](https://github.com/e-asi/genProto)**: Pure-`.cer` multi-language binary wire protocol compiler. Compiles `.mpdf` schemas into byte-identical codecs for **Cel (`.cer`), Erlang (`.hrl/.erl`), TypeScript (`.ts`), C# (`.cs`), and Lua (`.lua`)**—supporting arbitrarily nested generics (`list[T]`, `map<K, V>`, `oneof`), 32-bit big-endian `bytes` payloads, persistent `proto/msgId.lock` message-ID ledgers, non-transitive `import` DAG validation, per-module `pb<Module>.*` splitting, and MD5 `@GENPROTO_FP@` fingerprint skip-writes that preserve downstream build timestamps.
- **[`e-asi/genCfgs`](https://github.com/e-asi/genCfgs)**: Pure-`.cer` Excel (`.xlsx`) configuration table compiler supporting **9 typed schemas** and **9 target writers** (Cel `.cer`, Erlang, Elixir, Lua, JSON, XML, Python, and more), compiling designer spreadsheets directly into `O(1)` lookup modules.

### 2. Native Async Database Drivers and Transactional Cache (eMysql / ePgdb / eCas)

- **[`e-asi/eMysql`](https://github.com/e-asi/eMysql)**: Pure-`.cer` **MySQL Wire Protocol v10** async client featuring authentication handshakes, per-connection prepared-statement LRU caching, binary row decoding, and sharded connection pools.
- **[`e-asi/ePgdb`](https://github.com/e-asi/ePgdb)**: Pure-`.cer` **PostgreSQL v3 Wire Protocol** async client and connection pool supporting `SCRAM-SHA-256` authentication, Extended Query pipelining, and typed parameter binding.
- **[`e-asi/eCas`](https://github.com/e-asi/eCas)**: High-concurrency **multi-tier write-back cache and multi-key ACID transaction engine** with dirty-field bitmask coalescing to dramatically reduce relational database write IOPS.

### 3. Incremental Builds and Worker Orchestration (eMake / eFaw)

- **[`e-asi/eMake`](https://github.com/e-asi/eMake)**: Multi-Actor topological incremental `.ccm` compiler and atomic hot-reload builder powered by `compile` and all-or-nothing `code:atomic_load` (pairs seamlessly with built-in Tier-2 `stdlib/eSync` for continuous build + cluster hot-sync workflows).
- **[`e-asi/eFaw`](https://github.com/e-asi/eFaw)**: Three-mode (**Worker / Factory / Pool**) high-concurrency orchestration framework with bounded leases, backpressure, and fault isolation.

### 4. Real-Time Gameplay and Domain Engines (ranks / pathfinder / eAcs)

- **[`e-asi/ranks`](https://github.com/e-asi/ranks)**: Sharded Actor + ordered-table **multi-leaderboard ranking engine** supporting tie-breaking timestamps, Top-N pagination, rank lookup, and seasonal resets.
- **[`e-asi/pathfinder`](https://github.com/e-asi/pathfinder)**: Pure-`.cer` grid, hexagonal, and hierarchical pathfinding suite implementing **A\*, BiA\*, BFS, FlowField, JPS, Hex-JPS (HJPS), DHPA\*, and DHPA-JPS** at native Cranelift JIT speed.
- **[`e-asi/eAcs`](https://github.com/e-asi/eAcs)**: High-throughput **Aho-Corasick sensitive-word matcher and noise-skipping sanitizer** capable of compiling large dictionaries directly into zero-allocation static `.cer` automaton modules.

## 5. Architecture Stack Selection by Workload

Combine the three official tiers directly by workload without hunting external packages:

| Workload | Ingress & Wire Layer | State, Data & Orchestration | Tooling, Logging & Ops |
| :--- | :--- | :--- | :--- |
| **High-Concurrency API & Streaming AI Gateways** | `eWSrv` (H1/H2/H3 + WS auth + incremental SSE) + `eWCli` (2-tier pool + streaming LLM) | `cache_table` + `supervisor` + `eFaw` + `port` (isolated tool workers) | `eLog` (JSON + live entity Trace) + `observer` |
| **Million-Connection Real-Time Game Servers** | `eNet` (`Packet2`/`Packet4` / `DirectUdp` / PROXY v2) + `genProto` (5-language codecs) | `process` / `actor` + `eCas` (dirty-bit write-back) + `eMysql` / `ePgdb` + `ranks` + `pathfinder` + `eAcs` | `genCfgs` (Excel -> `.cer`) + `gTimer` (ABA-safe ID timers) + `eLog` + `.cpr` live upgrades |
| **Low-Latency Matching, Risk & Billing Engines** | `eWSrv` or `eNet` + `node_message` / `erpc` cluster mesh | `decimal` / `bigint` + `ordered_set_table` / `zset_table` + `glock` (deadlock-free multi-key locks) | `disk_log` / `dets` local audit + `eLog` (forced `error` `fsync`) + `utTc` |
| **Rapid Cluster Iteration & Zero-Downtime Ops** | `distributed` + `cel-noded` | `compile` + `code:atomic_load` + Actor `reserved` state slots | `eMake` (topological incremental builds) + `eSync` (live cluster hot-sync) + `cel shell` |

Declare Tier-2 source paths and Tier-3 Git dependencies directly in your project's `cel.config` and lock them via `cel get-deps`:

```erlang
{app, my_realtime_service}.
{entry, "main"}.
{src_dirs, ["src", "../../stdlib/eWSrv/src", "../../stdlib/eWCli/src", "../../stdlib/eNet/src", "../../stdlib/eLog/src", "../../stdlib/gTimer/src", "../../stdlib/eSync/src"]}.
{deps, [
    {genProto, {git, "https://github.com/e-asi/genProto.git", {branch, "main"}}},
    {ePgdb,    {git, "https://github.com/e-asi/ePgdb.git",    {branch, "main"}}},
    {eCas,     {git, "https://github.com/e-asi/eCas.git",     {branch, "main"}}}
]}.
```

To inspect exact function signatures and run interactive examples for any Tier-1 module in your browser, open the **Library** tab or read [Standard Library Conventions](../api/使用约定.md).
