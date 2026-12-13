# Distributed Wire Protocol, Reactor Vectored Writes, and Credit Flow Control

## 1. Overview

Cross-node Actor communication in Cel layers four distinct components: portable typed value encoding (`value_wire`), the `CELACT06` Actor business frame protocol (`rpc_wire`), handshake and transport framing (`transport`), a shared nonblocking `mio` data-plane reactor (`transport_reactor`), and bidirectional cumulative credit flow control (`rpc_credit`).

## 2. Cross-Boundary Logical Value Encoding: `value_wire` ([value_wire.rs](../../src/celc-mir/src/value_wire.rs))

Unlike UCT v1 for dynamic `term::Term`, `value_wire` encodes statically typed Actor payloads without native pointers, padding, capacity metadata, or target ABI layout:
- `CELVAL01` embeds the full logical type descriptor; `CELVAL02` replaces it with a 128-bit digest (`magic(8) + len(4) + digest(16)`) for compact wire headers.
- Encoding and decoding enforce four independent resource budgets: `max_wire_bytes()`, `max_descriptor_bytes()`, `max_wire_nodes()`, and `max_wire_depth()`.

## 3. Actor Business Frame Protocol: `CELACT06` ([rpc_wire.rs](../../src/cel-distributed/src/rpc_wire.rs))

### 3.1 Frame Layout and 28 Message Kinds

`CELACT06` uses a 139-byte fixed header (`MAGIC`, `kind`, 24-byte `Reference`, `actor`, `version`, 32-byte `directory`, `handler`, `ttl`, `RemoteActor { owner, slot, generation, owner_epoch }`, `name_len`, `body_len`) followed by `name` (`<= 65,535` B) and `body` (`<= 16 MiB`), covering 28 message kinds (`Lookup`, `Call`, `CallContinuation`, `Reply`, `Credit`, `Watch`/`Down`, `Link`/`LinkExit`, `Spawn`/`Stop`, `Group*`, `Release*`, etc.).

### 3.2 Zero-Allocation Buffer Reuse

- `decode_owned` shifts the body to offset 0 via `copy_within` and `truncate`, reusing the incoming frame `Vec<u8>`.
- `encode_reusing_validated` encodes replies directly into the original receive buffer when capacity suffices (building the header in a `139 + 256` stack buffer and shifting the body right), avoiding a fresh heap allocation.

## 4. Transport Security Policies and Handshake ([transport.rs](../../src/cel-distributed/src/transport.rs))

The `CELPHL03` handshake (100-byte fixed header) and `CELPFR01` frame envelope (48 bytes) run on administrative threads—never on Actor scheduler workers. Four policies govern admission: `Disabled` (default), `LocalDev` (loopback only), `Cookie` (32-byte HMAC mutual admission over plaintext TCP—authenticates peers but does not encrypt), and `TlsRequired` (`PeerOptions::production_tls`, rejecting raw non-loopback plaintext TCP). Both peers intersect `TransportLimits` (default `16 MiB` frame, `65,536` frames/session, `256 MiB`/session).

## 5. Shared Nonblocking Reactor and Idle Direct Writes ([transport_reactor.rs](../../src/cel-distributed/src/transport_reactor.rs))

Established sockets transfer via `Handle::adopt` to a shared `mio` reactor:
- **Global memory gate (`BufferPermit`)**: bounds total reactor send/receive buffers to `MEMORY = 128 MiB`, returning `Backpressure::Allocation` when full.
- **Per-turn fairness**: caps each connection to `TURN_BYTES = 512 KiB`, `TURN_CALLS = 32`, and `WRITE_SLICE_CAP = 64` `IoSlice` entries per vectored write.
- **Idle-connection direct vectored write (`WriteFlight`)**: when a connection has no queued writes (`pending == 0`) and a small frame fits within the 16 KiB fast-path threshold, the submitting thread performs one nonblocking two-slice vectored write directly under `WriteFlight`, recording `idle_completions` on full write and handing any partial remainder to the reactor in order.

## 6. Bidirectional Cumulative Credit Flow Control ([rpc_credit.rs](../../src/cel-distributed/src/rpc_credit.rs))

### 6.1 Core Invariants and Anti-Starvation Strategy

Each session enforces bidirectional cumulative frame and byte windows (`CreditConfig` default: `64` frames, `4 MiB`, minimum `1 MiB`):
1. **No data before initial grant**: `take_rx` rejects business frames until the first bidirectional `Kind::Credit` establishes `tx_window`.
2. **Monotonic, idempotent, forgery-proof**: `accept_grant` rejects regressive grants or grants exceeding `window + tx_spent`; duplicate grants are idempotent.
3. **Custody-based replenishment**: only `release_rx` advances `rx_released`, yielding `next_grant = window + rx_released`.
4. **Low-water & mixed-size anti-starvation (`needs_announce`)**: small releases normally coalesce, but `Kind::Credit` publishes immediately whenever pending releases reach half the window, remaining frames fall below half, or remaining peer bytes drop below `min(MAX_BODY + 272, window.bytes / 2)`—preventing large messages from starving behind small releases.

## 7. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Portable Value Wire | [value_wire.rs](../../src/celc-mir/src/value_wire.rs) | `CELVAL01`/`CELVAL02` descriptors, 128-bit digests, decode budgets |
| Actor RPC Wire | [rpc_wire.rs](../../src/cel-distributed/src/rpc_wire.rs) | `CELACT06` framing, 28 kinds, `decode_owned` / `encode_reusing` |
| Transport & Handshake | [transport.rs](../../src/cel-distributed/src/transport.rs) | `CELPHL03`/`CELPFR01` and `LocalDev`/`Cookie`/`TlsRequired` policies |
| Nonblocking Reactor | [transport_reactor.rs](../../src/cel-distributed/src/transport_reactor.rs) | `mio` reactor, 128 MiB `BufferPermit`, `WriteFlight` idle direct writes |
| Credit Flow Control | [rpc_credit.rs](../../src/cel-distributed/src/rpc_credit.rs) | Cumulative frame/byte credit window and mixed-size anti-starvation |
