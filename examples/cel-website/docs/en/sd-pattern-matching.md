# Pattern Matching and Multi-Clause Function Internals

## 1. Overview

Cel supports Erlang-style multi-clause function heads, `case ... of` expressions, `when` guards, and `receive ... of` selective reply matching across tuples, structs, enums, lists, maps, and binaries. The compiler lowers surface patterns deterministically in source order while extracting eligible constant branches into O(1) lookup tables.

## 2. Core Data Structures and Compilation Pipeline

### 2.1 End-to-End Pipeline

Surface patterns are parsed in `celc-parser`, desugared into canonical conditional/case trees by `list_patterns` and `record_lowering`, type-checked and lowered into Typed MIR (`celc-mir`), optimized via `const_table` extraction, and—for async/Actor functions—packaged across suspension boundaries by `celc-async-mir/src/control_match.rs`.

### 2.2 Frontend Pattern Representations (`celc-parser`)

`Pattern` covers literals, wildcards, bindings, variants, tuples, structs, map key patterns (`#{k := p}`), list/cons patterns (`[h | t]`), sequence patterns, and binary segment patterns (`<<...>>`), alongside optional `when` guard expressions.

### 2.3 MIR Constant Tables and Async Match Bundles

In `celc-mir/src/const_table.rs`, pure constant-key-to-constant-value dispatch clusters are compiled into compact read-only `ConstTable` data structures (dense offset tables or hashed lookup tables). Async handlers pack match scrutinees and bindings into frame-safe continuation states in `control_match.rs`.

## 3. Key Algorithms and Rules

### 3.1 Frontend Pattern Lowering Protocol (`celc-parser/src/list_patterns.rs`)

#### Lowering Details for Composite Patterns

Composite patterns (nested lists, records, tuples, maps, and Scheme A `1..=64`-bit byte-aligned binary bitfield/UTF-8/16/32 segments) are lowered left-to-right into explicit shape checks, static-prefix length folds, pure inline `Op::BinaryGet` bit-slice/UTF decoders, 2-instruction arithmetic-shift sign extensions, and temporary bindings, preserving exact source-order evaluation and zero-copy `SharedBytes` semantics.

### 3.2 Multi-Clause Functions, `when` Guards, and Exhaustiveness/Reachability

#### Evaluation Order and Guard Binding Pruning

Clauses are evaluated strictly top-to-bottom. Pattern bindings are introduced before evaluating the `when` guard; if the guard fails, control falls through to the next clause without leaking partial side effects or unused bindings.

#### Reachability and Exhaustiveness Checks

Enum and `Option`/`Result` matches verify that unguarded arms cover all variants (or provide a wildcard fallback). Variant probes detect complete tag coverage so redundant trailing fallbacks can be pruned safely.

### 3.3 Constant Table Extraction and Staged Fallback (`celc-mir/src/nested.rs` & `const_table.rs` & `celc-llvm/src/const_tables.rs`)

When a chain of clauses maps constant integer or atom keys directly to constant results without guards or side effects:
- **Dense contiguous integers**: compiled into direct `table[key - min]` array indexing;
- **Sparse integers / atoms**: compiled into a compact static hash table;
- **Fallback**: misses or clauses containing guards/dynamic expressions fall back seamlessly to the original decision tree, preserving exact semantics in both Cranelift JIT and LLVM AOT.

### 3.4 `receive ... of` Selective Receive and Selector Inference

#### Syntax Lowering (`celc-parser/src/lib.rs`)

`receive ref, Actor::Handler of ... after timeout -> ... end` lowers into a typed selective receive call followed by a `case` dispatch on the received payload (or timeout arm).

#### Static Selector Inference (`celc-parser/src/receive_selectors.rs`)

When `ref` traces unambiguously back to a local `request(actor, Actor::Handler(...))` binding that has not been reassigned, `receive_selectors` infers the reply selector automatically so `receive ref of ...` passes full static type checking.

### 3.5 Match Packaging Across Async State Machine Boundaries (`celc-async-mir/src/control_match.rs`)

When a `case` or `receive` arm contains an `await` suspension point, `control_match` ensures all live pattern bindings are materialized into typed continuation frame slots before suspending and restored cleanly upon resume.

## 4. Optimization Triggers and Fallback Boundaries

Constant-table extraction activates only when keys are static integers/atoms, arms have no guards or side effects, and branch order cannot alter observable results. Any guarded arm, dynamic key, or non-constant body automatically falls back to standard sequential decision branches.

## 5. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Frontend Pattern Lowering | [list_patterns.rs](../../src/celc-parser/src/list_patterns.rs) · [record_lowering.rs](../../src/celc-parser/src/record_lowering.rs) | List, record, and composite pattern desugaring |
| Receive Selector Inference | [receive_selectors.rs](../../src/celc-parser/src/receive_selectors.rs) | Static `Actor::Handler` inference for `receive ref of` |
| Sequence Patterns & Constant Tables | [sequence_patterns.rs](../../src/celc-mir/src/sequence_patterns.rs) · [const_table.rs](../../src/celc-mir/src/const_table.rs) | MIR sequence matching and dense/hash constant lookup tables |
| LLVM Constant Tables | [const_tables.rs](../../src/celc-llvm/src/const_tables.rs) | LLVM IR lowering for read-only constant tables |
| Async Match Control | [control_match.rs](../../src/celc-async-mir/src/control_match.rs) | Packaging match bindings across continuation states |
