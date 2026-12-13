# Releases, live upgrades, and failure boundaries

## From package to active code image

| Stage | Responsibility |
| --- | --- |
| Signature | Verify the manifest, target, entry contents, trusted signer, and minimum counter. |
| Preparation | Resolve the entry and verify a typed plan or native image while the existing image can remain active. |
| Compatibility | Check handlers, schema, state slots, version, migration hook, and authorized resources. |
| Switch | Coordinate admission at a safe boundary, migrate candidate state, then publish directory entries and routing. |
| Retirement | Keep old images while active calls, frames, and callbacks need them. Reclaim after refs and tickets retire. |

Stable member IDs and schemas carry identity across recompilations. Online preparation retains existing identities and the allocation watermark. A separately compiled version can preserve removed slots with `reserved`. Initialize added fields or migrate them with `code_change`. Incompatible control flows can require draining and restarting. See the [signed release workflow](../deployment/hot-update.md).

## Coordinated release and failure recovery

A candidate covers all configured entries in its scope. A coordinator prepares participants and then limits or stops admission while waiting for commit conditions. State, routing, images, and counters have observable commit points. Preparation can fail while existing service continues.

When a coordinator or connection fails, reconcile journaled participant states and release IDs. An initiator timeout can coexist with a committed participant. Restoring older business logic still requires a higher counter and a compatible migration and client contract.

## Boundary of host-level durable inbox (not built into `.cer` Actors)

> [!NOTE]
> **Ordinary `.cer` Actors are in-memory only; the language does not provide built-in Actor state persistence or durable execution.** Actor memory is not automatically persisted across process exits or supervision restarts. Applications that need cross-process state should explicitly persist snapshots (for example via `std::fs`, `std::dets`, `term_to_binary`, or an external store). This section describes the low-level journal component available only to **embedding Rust hosts** that opt in explicitly.

When an embedding Rust host explicitly integrates `cel-inbox`, the low-level inbox records the stable `ActorKey`, instance generation, and request ID. An append-only log, checksum chain, and checkpoints identify the recoverable prefix. Partial tails and acknowledged records need different treatment. Retention and rotation obey ownership fences and sequence watermarks.

| Status | Recovery action |
| --- | --- |
| `Prepared` | Check whether the registered request was dispatched. |
| `IntentLogged` | Reconcile the recorded external operation or establish its result. |
| `Committed` | Match the request key, frame, and code image before delivering the saved result. |

Embedding hosts explicitly connect durable records, frames, and historical images. Use idempotent keys or reconcilable operations for retryable external effects. Supervision restarts, coordinated updates, and crash recovery operate at different boundaries. See the [durable inbox](../../src/cel-inbox/src/lib.rs) and [checkpoints](../../src/cel-inbox/src/checkpoint.rs).
