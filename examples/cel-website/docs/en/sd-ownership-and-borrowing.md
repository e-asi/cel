# Ownership, Borrow Checking, and Clone Elision Internals

## 1. Overview: Layered Ownership Architecture

Cel enforces memory safety without a tracing GC through five cooperating compiler and runtime stages: conservative AST ownership checks (`celc-ownership`), Typed MIR borrow/move shadow auditing (`borrow_shadow`), deterministic MIR reference-counting plans (`heap_ownership`), cross-boundary `Owned<T>` freezing (`owned_boundary`), and exact last-use clone elision (`clone_elision`).

## 2. Frontend Conservative Ownership and Partial Move Checks (`celc-ownership`)

### 2.1 Ownership Type Classification (`Kind`)

[celc-ownership/src/lib.rs](../../src/celc-ownership/src/lib.rs) classifies types into `Kind::Copy` (scalars, and `Option`/`Result`/tuples/arrays/nominals whose members are all `Copy`), `Kind::Borrow` (`&T`), and owned/container kinds (`Vec`, `Map`, `Binary`, non-Copy nominals).

### 2.2 Binding State and Field-Level Partial Moves

Each binding tracks `moved: bool`, `moved_fields: HashSet<String>` (supporting nested field paths like `inner.text` via `conflicts_field`), and `borrowed_from: Vec<String>` (conservatively resolving borrows to their owning root variable). Loop fixed-point iteration merges `break`/`continue` states under a global `fuel = 100_000` budget.

## 3. Typed MIR Borrow Shadow Checker (`borrow_shadow`)

[borrow_shadow.rs](../../src/celc-mir/src/borrow_shadow.rs) runs on verified SSA Typed MIR (controlled by `CEL_BORROW_SHADOW`, zero-overhead when off):
1. Forward CFG `may-moved` worklist dataflow using exact `ValueShape::is_copy_value()`.
2. NLL-style backward borrow-region liveness analysis (skipped when no borrow-shaped registers exist), detecting seven violation kinds: `UseAfterMove`, `DoubleMove`, `MoveWhileBorrowed`, `MutateWhileBorrowed`, `EscapingBorrow`, `BorrowIntoAwait`, and `BorrowAcrossSuspend`.

## 4. MIR Reference-Counting Obligation Plan (`heap_ownership`)

[heap_ownership.rs](../../src/celc-mir/src/heap_ownership.rs) generates an `OwnershipPlan` for every register whose `ValueShape::contains_heap()` is true:
- Managed slots are zero-initialized at function entry; caller-borrowed heap parameters are retained on entry.
- Producers (`Const`, `Call`, `VecNew`, `MapPut`, `BinaryConcat`, etc.) use `DefinitionMode::Adopt`; extractions (`MapGet`, `VecPop` element, `Op::Clone`) use `DefinitionMode::Retain`.
- `Op::Phi` groups retain all incoming managed values in parallel before releasing old slots, safely supporting mutual swaps; function exits retain return values before releasing managed locals.

## 5. Cross-Boundary `Owned<T>` Freezing and Reconstruction (`owned_boundary`)

Because local `Owned<T>` handles (`__cel_owned_*`) are process-local `u64` indices, [owned_boundary.rs](../../src/celc-mir/src/owned_boundary.rs) freezes them at Actor, wire, and checkpoint boundaries into self-describing `UCOW` binary containers (`MAGIC("UCOW") || name || value_wire`) with a recursion guard of `MAX_FREEZE_DEPTH = 4096`. Ordinary non-carrier shapes pay zero overhead (`descriptor_has_carrier`), and `legacy_carrier_bytes` rejects pre-freeze raw handles.

## 6. Last-Use Clone Elision (`clone_elision`)

[clone_elision.rs](../../src/celc-mir/src/clone_elision.rs) (enabled by default; toggleable via `CEL_CLONE_ELISION=0`) computes exact backward CFG liveness across loop back-edges and `Op::Phi` nodes. When `Op::Clone`, `Op::VecClone`, or `Op::TextClone` copies a single-definition SSA `source` of identical `ValueShape` that is strictly dead after the clone, the clone is removed and all uses of `dest` are rewritten to `source` across all backends.

## 7. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| AST Ownership Scanner | [celc-ownership/src/lib.rs](../../src/celc-ownership/src/lib.rs) | `Kind` classification, partial field moves, loop fixed-point |
| MIR Borrow Shadow | [borrow_shadow.rs](../../src/celc-mir/src/borrow_shadow.rs) | Forward `may-moved`, NLL regions, cross-`await` borrow checks |
| MIR RC Plan | [heap_ownership.rs](../../src/celc-mir/src/heap_ownership.rs) | `OwnershipPlan`, `Adopt`/`Retain`, Phi and exit cleanup |
| `Owned<T>` Boundary Freeze | [owned_boundary.rs](../../src/celc-mir/src/owned_boundary.rs) | Self-describing `UCOW` freezing and thawing |
| Clone Elision | [clone_elision.rs](../../src/celc-mir/src/clone_elision.rs) | Backward liveness and dead-source clone elimination |
