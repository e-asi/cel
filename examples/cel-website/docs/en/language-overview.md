# What Is Cel: Language Tour and Programming Model

While [Why Cel](为什么设计Cel语言.md) explains the engineering economics behind the language—**cutting both long-term development maintenance costs and monthly physical server bills for stateful backends**—this tour answers the practical engineering question that comes right after: **What does Cel look like in code, and how do its type system, memory model, concurrency runtime, and toolchain fit together?**

Cel is a **statically typed, GC-free, native-JIT Actor programming language** (using `.cer` source files). It distills three decades of battle-tested Erlang/OTP concurrency and fault-tolerance principles—isolated lightweight processes, pattern matching, bit syntax, supervision trees, and live hot code upgrades—while pairing them with modern static type safety, deterministic ownership-based memory reclamation, and an embedded Tier-1 Cranelift JIT that compiles to native machine code in milliseconds.

## 1. Core Positioning and Four Architectural Pillars

Before diving into individual syntax constructs, you can frame Cel around four orthogonal architectural pillars:

| Architectural Layer | Core Mechanism | Engineering Problem Solved |
| :--- | :--- | :--- |
| **Syntax & Type System** | Flat cross-module calls `mod:func()`, strong static types, algebraic data types, generic monomorphization, exhaustive pattern matching, and `1..=64`-bit bitfields | Eliminates missed branches during large refactors without verbose headers or heavy ceremony |
| **Memory & Exceptions** | Lifetime-free deterministic ownership, whole-program GFP read-only borrow inference, Copy-on-Write (CoW) clone elision, four-part `try/catch/after`, and `defer` | **Zero tracing-GC pause jitter or 2x spare heap headroom**, with zero `'a` lifetime cascades or partial write-through corruption on fault paths |
| **Concurrency & Scheduling** | Typed `actor` definitions and C1M stackless processes (`~1 KB/process`), compiler-woven `<= 4,000`-step Reductions preemption, core-local `epoll` I/O, and OTP supervision | Strict per-process fault isolation, microsecond tail latency even alongside heavy CPU loops, and million-entity density per node |
| **Toolchain & Live Evolution** | Single `cel` binary, millisecond frontend builds, KB-scale `.ccm/.cpl/.cps` artifacts, Ed25519-signed `.cpr` live upgrades, Rust NIFs, and Web Observer | Eliminates multi-gigabyte build caches and multi-minute link waits while enabling stateful zero-downtime upgrades |

## 2. Modules, Functions, and Modern Functional Syntax

### 1. Flat Modules and Zero-Boilerplate Cross-Module Calls

Every `.cer` file defines a uniquely named flat module (inferred from the filename or declared via `module gateway.`) and explicitly lists its public types and `function/arity` symbols in `export [...]`. Calling across modules requires no import boilerplate—invoke `module:func(...)`, `module::Type`, or `?module::MACRO` directly:

```cer
module pricing.
export [Quote, final_price/2].

struct Quote {
    sku: String,
    cents: u64,
    vip: bool = false
}

discount_rate(true): u64 -> 85;
discount_rate(false): u64 -> 100.

final_price(q: Quote, tax_bps: u64): u64 ->
    discounted = (q.cents * discount_rate(q.vip)) / 100,
    discounted + (discounted * tax_bps) / 10000.
```

Cel uses clean, hierarchical Erlang-inspired punctuation: `->` introduces a function or branch body, **commas `,` chain sequential steps, semicolons `;` separate alternative clauses, and a period `.` terminates each top-level declaration**, with the final expression serving as the return value. Built-in `cel fmt` enforces a uniform layout across teams.

### 2. Multi-Clause Pattern Matching, Guards, and O(1) Constant Dispatch

Data destructuring lives directly in function heads and `case` arms—supporting literals, integer ranges, `A | B` alternatives, `x @ Pat` whole-value bindings, and `when` guards, alongside `|>` (first-argument pipe) and `|>>` (last-argument pipe) for clean data pipelines:

```cer
classify_code(200): atom -> 'ok';
classify_code(201 | 204): atom -> 'created_or_empty';
classify_code(code: u64) when code >= 400 andalso code < 500: atom -> 'client_error';
classify_code(code: u64) when code >= 500: atom -> 'server_error';
classify_code(_): atom -> 'other'.
```

Underneath the concise surface syntax, the compiler applies aggressive specialization:

- **Compile-time exhaustiveness and reachability proofs**: Missing an enum variant or structural branch triggers an immediate compile-time diagnostic;
- **Zero linear-scan dispatch tax**: Large constant routing or config tables automatically lower into **`O(1)` read-only constant lookup tables (`ConstTable`, `~3 ns` per lookup)** or `O(log₂ N)` binary decision trees.

### 3. Register-Level Bit Syntax and Zero-Copy Protocol Parsing

For custom game protocols, IoT packets, and wire codecs, Cel provides native bit-level pattern matching and construction across arbitrary `1..=64`-bit signed/unsigned bitfields (within byte-aligned segments), endianness modifiers, and `utf8` / `utf16` / `utf32` code points:

```cer
enum Frame {
    Packet({ opcode: u64, seq: u64, payload: Binary }),
    Incomplete
}

decode_frame(buf: Binary): {Frame, Binary} ->
    case buf of
        <<1:1, _rsv:3, opcode:4, body_len:24/big, seq:32/big, body:body_len/binary, rest/binary>> ->
            {Frame::Packet({ opcode: opcode, seq: seq, payload: body }), rest};
        _ ->
            {Frame::Incomplete, buf}
    end.
```

Unlike bytecode VMs that interpret bit-matching opcodes at runtime, Cel lowers bitfield extraction directly into **inline register shifts and masks**. Short binaries (`<= 23` bytes) stay stack-inlined with zero heap allocation, while `body` and `rest` share the underlying buffer via five-state reference-counted `CowBinary` slices without copying payload bytes.

## 3. Static Types, Deterministic Ownership, and Structured Exceptions

### 1. Algebraic Data Types, Monomorphization, and Static Traits

Cel provides expressive algebraic types out of the box: `struct` definitions support default field values and `Config { port: 9000, ..base }` functional update syntax, while generic `enum` sum types (`Option<T>`, `Result<T, E>`) eliminate null-pointer faults at compile time.

Generics and `trait` constraints use **closed-world monomorphization and coherent static dispatch**: runtime execution pays zero boxing overhead and zero vtable indirection. Whenever an application genuinely needs dynamic heterogeneous data or wire reflection, the standard `Term` type (backed by the UCT v1 binary wire format) offers an explicit, memory-budgeted bridge.

### 2. Lifetime-Free Ownership and Copy-on-Write Clone Elision

Cel achieves **sub-gigabyte million-Actor density without a tracing garbage collector** through a layered compile-time ownership pipeline:

1. **Logical value semantics with zero `'a` lifetime annotations**: `.cer` code never exposes `&'a mut T` lifetime parameters—reshaping structs or crossing suspension points never triggers signature rewrite cascades.
2. **Whole-program borrow inference (GFP) and last-use clone elision**: The compiler automatically proves which parameters are only read (passing them as zero-cost borrows) and elides redundant `clone` operations on last use so buffers and vectors mutate or append in place whenever uniquely owned.
3. **Fault-edge-aware CoW snapshot isolation**: Across `try/catch/after` and `defer` control-flow edges (`fault_target`), the JIT preserves Copy-on-Write isolation so partially executed mutations never corrupt values observed in recovery handlers.

### 3. Error Propagation, Four-Part try/catch/after, and Crash-Safe defer

Cel cleanly separates expected domain failures from non-local faults and resource cleanup:

- **Ergonomic propagation (`?` and `??`)**: Postfix `?` short-circuits `Result<T, E>` or `Option<T>` errors to the caller, while `opt ?? fallback` unwraps defaults inline;
- **Erlang-style four-part `try ... of ... catch ... after ... end` and `defer`**: Matches the closed triad of exception classes (`'error'`, `'exit'`, `'throw'`), captures on-demand `:Stack` traces spanning both synchronous and suspended frames, and executes `defer { ... }` blocks in strict LIFO order on every exit path:

```cer
read_header_line(addr: String): Result<Binary, String> ->
    sock = tcp:connect_timeout(addr, 1000)?,
    defer { _ = tcp:close(sock) },
    try tcp:recv_packet_timeout(sock, tcp::Packet::Line, 4096, 1000) of
        Ok(Some(line)) -> Ok(line);
        Ok(None) -> Err("eof");
        Err(reason) -> Err(reason)
    catch
        'throw':tag -> Err("aborted:${cel:atom_to_string(tag)}");
        Class:Reason:_Stack -> Err("${cel:atom_to_string(Class)}:${cel:atom_to_string(Reason)}")
    end.
```

## 4. C1M Lightweight Concurrency, OTP Supervision, and Shared Tables

### 1. Typed Actors and C1M Lightweight Processes

Cel supports two interoperable concurrency models within the same runtime:

- **Declarative typed `actor` definitions**: Encapsulate private `state` and typed message handlers verified at compile time across `call`, `send`, and `request`, backed by 24-byte opaque `Ref` handles and an intrusive `RefMailbox` for **O(1) selective receive** (awaiting a specific RPC reply never scans thousands of unrelated queued messages):

```cer
actor QuotaGuard {
    state { used: u64 = 0, limit: u64 = 1000 }

    Acquire(cost: u64): Result<u64, atom> ->
        if state.used + cost > state.limit ->
            Err('quota_exceeded');
        _ ->
            state.used += cost,
            Ok(state.limit - state.used)
        end.

    Reset() ->
        state.used = 0.
}
```

- **C1M stackless processes (`process` module)**: Each process occupies a cache-line-isolated `320 B` `ProcessSlot` and compact frame heap, supporting `process:spawn_link/1`, `spawn_monitor/1`, `trap_exit/1`, `hibernate/0`, and lock-free global name registration (`register/2`). A single VM hosts **1,000,000 live stateful processes in ~`0.94 GiB` RSS (~`1,005 B/process`)** with sub-microsecond round-trip messaging latency.

### 2. Microsecond Reductions Preemption and Colorless Async I/O

Cel has **no `async` / `await` keywords coloring function signatures**. Whenever any function calls `tcp:recv`, `timer:sleep`, or waits on a mailbox, the compiler automatically infers suspension points and lowers the call chain into a stackless resumable JIT state machine—saving only live slots and freeing the worker thread immediately.

At the same time, the JIT weaves lightweight **Reductions budget checks (`<= 4,000` steps per slice)** into loop back-edges (including `try/catch` retry loops). Even if one process enters heavy pathfinding or codec work, it yields at a safe point within microseconds so interactive requests on the same core maintain tight P99 latency.

### 3. Declarative Supervision Trees and Sharded Off-Heap Tables

Following the OTP "let it crash and heal hierarchically" model, Cel ships first-class `supervisor` strategies (`OneForOne`, `OneForAll`, `RestForOne` with bounded restart intensity windows), `gen_server`, `gen_statem`, and topological `application` orchestration.

For hot shared state accessed concurrently by thousands of processes, Cel provides adaptive sharded **off-heap concurrent tables** that eliminate per-Actor duplication and external cache round-trips:

- **`ets` and `ordered_set_table`**: Range-partitioned `BTreeMap` shards, versioned CAS updates, and atomic counters;
- **`cache_table`**: High-concurrency in-memory cache with millisecond TTL expiration and O(1) sampled approximate LRU eviction;
- **`zset_table`**: Real-time sorted leaderboard table powered by a 56-byte parent-linked Order-Statistic Treap + hash index;
- **`glock` and `persistent_term`**: `glock` provides deadlock-free sorted multi-key slot locks, while `persistent_term` serves zero-copy, zero-refcount global config and routing reads.

## 5. Single-Binary Toolchain, Signed Live Upgrades, and Host Interop

### 1. From Interactive Shell to Four Deployment Artifacts

The compiler frontend, Cranelift JIT runtime, test runner, formatter, LSP server, API doc generator, and standard library all ship inside **one self-contained `cel` executable**:

- **Instant execution and interactive exploration**: `cel run` executes `.cer` source as native machine code immediately, `cel shell` provides a typed REPL with live module reloading and remote node attachment, and `cel test` runs unit and property tests in parallel;
- **Four compact build artifacts** (typically tens to hundreds of kilobytes):
  1. `cbin/*.ccm`: Incremental precompiled module bytecode (also compilable purely in memory at runtime via `compile` + `code:atomic_load`);
  2. `dist/*.cpl`: Cross-platform single-file portable library bundle;
  3. `dist/*.cps`: Self-executable single-file script bundle (`escriptize`);
  4. `*.cpr`: Ed25519-signed production hot-release bundle.

### 2. Stateful Hot Code Upgrades, Rust NIFs, and Web Observer

- **Zero-downtime stateful upgrades**: Actor `state` blocks support `reserved` slot Tombstones, default field population, and `code_change` hooks; after verifying a `.cpr` signature and schema compatibility, the runtime atomically migrates live instances at turn boundaries without dropping sockets.
- **Rust NIFs and host embedding**: Declare `{nifs, [...]}` in `cel.config` to call Rust `cdylib` extensions natively via `cel-nif`, or embed sandboxed Cel execution domains inside a Rust host via `cel-eval` with strict memory, timeout, filesystem, and Port budgets.
- **Built-in Web Observer**: Pass `--observer` or run `observer:start(0)` in the Shell to open a live browser dashboard tracking per-worker utilization, mailbox queues, allocation ledgers, shared table memory, and supervision trees.

## 6. Recommended Next Steps

- **Explore the full library and ecosystem map**: Read [Cel Standard Library and Ecosystem: The Three-Tier Backend Stack](Cel标准库与生态全景.md) to navigate the 90 built-in modules, the six Tier-2 production libraries (`eWSrv`, `eWCli`, `eNet`, `eLog`, `gTimer`, `eSync`), and the official `e-asi` pure-`.cer` packages;
- **Create your first project**: Follow [Quick Start and Project Tools](../guide/README.md) and the [CLI Reference](../guide/cli.md);
- **Check complete language and runtime contracts**: Consult the [.cer Language Reference](../language/语言参考.md), [Semantic Contract](../language/语义契约.md), and [Actors, Supervision, and Requests](../services/actor.md).
