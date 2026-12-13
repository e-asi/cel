# Value Representation and Aggregate Internals (Scalar, Tuple, Struct, Enum, Atom, Heap)

## 1. Overview

Cel uses a three-tier value architecture across its compiler and execution engines: typed logical values (`Value` / `ValueShape`) in MIR and the VM, unboxed `u64`-slot registers and arena handles in the Cranelift JIT, and target-aligned C/LLVM layouts in AOT builds. This document covers how scalars, tuples, structs, sum types (enums), interned atoms, and `Heap<T>` / `Owned<T>` handles are represented and bridged.

## 2. Core Data Structures and Memory Layouts

### 2.1 `ValueShape` and `Layout` Planner

`ValueShape` describes the exact logical type of every MIR register, while `Layout` computes size, alignment, and field offsets under strict static resource limits.

#### Resource and Layout Budget Constants ([value_limits.rs](../../src/celc-parser/src/value_limits.rs))

Compile-time and runtime limits bound maximum type nesting depth, aggregate byte size, tuple arity (`MAX_TUPLE_FIELDS`), container item counts, text bytes (`MAX_TEXT_BYTES`), and atom name bytes (`MAX_ATOM_BYTES`), preventing hostile or degenerate schemas from exhausting stack or heap memory.

### 2.2 Logical Value Tree `Value` and CoW Container Primitives

In the MIR interpreter and cross-boundary value layer, `Value` holds scalars (`I64`, `U64`, `Bool`, narrow integers, floats, `Char`, `Atom`), `Record(Vec<Value>)`, tagged enum variants, and copy-on-write containers (`OrderedMap`, `SharedBytes`, vectors). Copyable shapes can be duplicated bitwise without heap ownership overhead.

### 2.3 Tuple and Struct / Record Lowering and Access

#### 1. Frontend Lowering ([tuples.rs](../../src/celc-parser/src/tuples.rs), [record_lowering.rs](../../src/celc-parser/src/record_lowering.rs))

Tuples lower to positional record shapes (`TUPLE_TYPE`) up to `MAX_TUPLE_FIELDS`. Named structs lower field names into fixed positional indices so runtime field access uses constant offsets rather than string lookups.

#### 2. Compact Scalar Struct Rows in the Bytecode VM ([eval_bytecode/records.rs](../../src/cel-nested-vm/src/eval_bytecode/records.rs))

All-scalar records in the bytecode VM can be stored as compact contiguous `u64` word arrays instead of boxed `Vec<Value>`, reducing allocation overhead and speeding up field reads and updates.

### 2.4 Enum (Sum Type) Tag + Payload Layout and Shallow Native Path

#### 1. General Layout Rules ([sum_layout.rs](../../src/celc-mir/src/sum_layout.rs))

An enum layout consists of a discriminant tag followed by aligned payload storage sized to the largest variant. Unit enums collapse to tag-only scalars; `Option<T>` and `Result<T, E>` follow the same tagged sum rules.

#### 2. Shallow Native Tagged MIR Path ([tagged.rs](../../src/celc-mir/src/tagged.rs))

Simple shallow sum types (scalars and flat aggregates) use direct tagged native registers in JIT and LLVM codegen without heap boxing.

### 2.5 `Atom` Intern Table ([atom.rs](../../src/celc-mir/src/atom.rs))

#### Bit-Field Encoding Layout (64 bits)

Every interned `atom` is encoded as a compact 64-bit `AtomId` combining a deterministic hash/tag with its intern table index, enabling O(1) equality comparison and fast switch dispatch.

#### Concurrent Interning and Lock-Free Reverse Lookup

The global atom table supports concurrent interning with bounded UTF-8 byte length (`MAX_ATOM_BYTES`) and lock-free reverse lookup from `AtomId` back to `&str` for formatting and serialization.

### 2.6 Multi-Backend Implementation of `Heap<T>` and `Owned<T>`

#### 1. Compiler Carrier Lowering ([heap.rs](../../src/celc-mir/src/heap.rs))

Recursive types and explicit heap values (`Heap<T>` / `Owned<T>`) are lowered to single-field nominal carrier structs holding a `u64` handle, breaking infinite layout recursion while preserving strong nominal typing.

#### 2. Process-Local VM Cell Table and Generational ABA Defense ([heap_codec.rs](../../src/celc-mir/src/heap_codec.rs))

The VM stores heap cells in a generational slot table. Each handle encodes both slot index and generation counter so stale handles cannot alias newly allocated cells.

#### 3. Cranelift JIT Cell Arena and Host Heap Bridge ([heap_cells.rs](../../src/cel-nested-vm/src/cranelift_jit/heap_cells.rs), [host_heap.rs](../../src/cel-nested-vm/src/cranelift_jit/host_heap.rs))

Inside Tier 1 Cranelift JIT frames, heap cells live in a fast `JitContext` arena and bridge cleanly to/from host VM cells at call and return boundaries.

#### 4. LLVM AOT Fast Local Snapshots ([heap_fast.rs](../../src/cel-value-runtime/src/heap_fast.rs))

Standalone LLVM AOT builds use `cel-value-runtime`'s fast local heap storage with deterministic reference counting driven by the MIR ownership plan.

## 3. Key Algorithms and Execution Flows

### 3.1 `Owned<T>` / `Heap<T>` Handle Resolution and Cross-Backend Flow

Handles remain process-local `u64` identifiers inside a single execution domain. Crossing an Actor, wire, or checkpoint boundary triggers `owned_boundary` freezing into self-describing `UCOW` bytes and fresh local handle reconstruction on the receiving side.

### 3.2 `ValueShape::layout()` Alignment and Size Calculation

`ValueShape::layout()` recursively visits fields and variants under the configured depth budget, aligns each member to its natural alignment, and rounds the total aggregate size to the aggregate's maximum alignment.

## 4. Cross-Backend Collaboration and Performance Trade-Offs

### 4.1 Comparison of the Three Value Representations and Boundary Bridges

| Tier | Primary Representation | Strength | Boundary Conversion |
| --- | --- | --- | --- |
| MIR / VM | `Value` enum + `OrderedMap` / `SharedBytes` | Uniform semantics, introspection, persistence-free snapshots | Direct in interpreter; bridged at JIT/LLVM entry |
| Cranelift JIT | Unboxed `u64` slots + `JitContext` arena handles | Zero-boxing arithmetic and flat container access | Synced on entry/exit and host calls |
| LLVM AOT | Native C/LLVM structs + `cel-value-runtime` | Standalone native binary efficiency | `BorrowedBuffer` / `value_wire` |

### 4.2 Key Design Trade-Offs

Separating logical `ValueShape` identity from backend memory layout allows the VM, Cranelift JIT, and LLVM AOT to optimize hot paths independently while keeping wire formats (`value_wire`, `UCT v1`) completely architecture-independent.

## 5. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Sum Layout & Value Tree | [sum_layout.rs](../../src/celc-mir/src/sum_layout.rs) | `ValueShape`, `Layout`, `Value`, `MapKey` |
| Shallow Tagged MIR | [tagged.rs](../../src/celc-mir/src/tagged.rs) | Flat native sum lowering |
| Atom Interning | [atom.rs](../../src/celc-mir/src/atom.rs) | `AtomId` encoding and global intern table |
| Heap Lowering & Codec | [heap.rs](../../src/celc-mir/src/heap.rs) · [heap_codec.rs](../../src/celc-mir/src/heap_codec.rs) | Carrier lowering and generational cell table |
| Native Value Runtime | [cel-value-runtime/src/lib.rs](../../src/cel-value-runtime/src/lib.rs) · [heap_fast.rs](../../src/cel-value-runtime/src/heap_fast.rs) | AOT heap storage and value bridge |
| JIT Heap & Records | [heap_cells.rs](../../src/cel-nested-vm/src/cranelift_jit/heap_cells.rs) · [records.rs](../../src/cel-nested-vm/src/eval_bytecode/records.rs) | JIT cell arena and compact scalar records |
