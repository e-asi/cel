# Sequence and Byte Container Internals (List, Vec, String, Binary)

## 1. Overview

Cel provides four primary sequence and byte containers—`List<T>`, `Vec<T>`, `String`, and `Binary`—all obeying value semantics and memory quotas while using specialized layouts and compiler optimizations across MIR, Cranelift JIT, and LLVM AOT.

## 2. `List<T>`: Contextual Inference and Linked Representation

In [list_literals.rs](../../src/celc-mir/src/list_literals.rs), bracket literals `[a, b, c]` lower to `List<T>` when required by a `List<T>` parameter or `List::Cons`/`List::Nil` match arms. Element inference prioritizes concrete non-deferred literals over default numeric literals and reuses the tail's concrete `List<T>` type in `[head | tail]`.

## 3. `Vec<T>`: Flat Slot Storage and Compile-Time Optimizations

### 3.1 Cranelift JIT Memory Layout ([cranelift_jit/vec.rs](../../src/cel-nested-vm/src/cranelift_jit/vec.rs))

Each `Vec<T>` is a `u64` index into `JitContext::vecs`, storing flattened `u64` element slots in `ArenaVec<u64>`. Parallel `vec_headers: Vec<VecHeader { ptr, len }>` and `vec_caps: Vec<u64>` tables let JIT machine code perform fast indexed loads and pushes directly, syncing logical lengths back via `sync_vec_len` when needed.

### 3.2 Compile-Time Bounds Proof and Elimination ([vector_liveness.rs](../../src/celc-mir/src/vector_liveness.rs))

`guarded_indices` walks single-predecessor CFG regions to prove `i < len(v)` on true branches, propagates length-preserving aliases through `Op::WithIndex` and `Op::Phi` loops (`resolve_root`), and records constant minimum-length facts for both `Vector` and `Binary` so JIT can omit redundant bounds checks.

### 3.3 Sequence View Reuse and Capacity Hints

- **`index_views` ([sequence_views.rs](../../src/cel-nested-vm/src/cranelift_jit/sequence_views.rs))**: reuses a previously loaded `(ptr, len)` view across read-only CFG regions without intervening mutations.
- **`capacity_hints` ([counted_vectors.rs](../../src/celc-llvm/src/counted_vectors.rs))**: detects private `while i < n { vec:push(v, ...), i += 1 }` loops in LLVM AOT and injects capacity `n` into `Op::VecNew`.
- **Loop fusion & private Vec reuse**: non-escaping intermediate vectors can be fused or reset in place via `simplify_cfg.rs` and `private_vec.rs`.

## 4. `String`: Tagged Handles and Zero-Copy Text Paths

In [cranelift_jit/text.rs](../../src/cel-nested-vm/src/cranelift_jit/text.rs), string handles are 64-bit tagged integers:
- Bit 63 (`CONST_TEXT_TAG`): read-only index into `CompiledProgram::const_texts`;
- Bit 62 (`BORROWED_TEXT_TAG`): read-only `(ptr, len)` view into `JitContext::borrowed_texts`;
- Clear top bits: mutable `String` in `JitContext::texts`.

`jit_text_clone` returns immutable tagged handles immediately with zero allocation. A single-entry `text_fast_*` cache accelerates repeated access to the hot string handle, while mutable allocations strictly enforce `max_memory_bytes` and `MAX_TEXT_BYTES`.

## 5. `Binary`: Five-State `CowBinary` and Tail-Append Reuse

### 5.1 Division of the Five Variants

In [cranelift_jit/binary.rs](../../src/cel-nested-vm/src/cranelift_jit/binary.rs), `CowBinary` covers five layouts:
- `Inline { len: u8, buf: [u8; 23] }`: `<= 23` bytes inline with zero heap allocation;
- `Shared { data: SharedBytes, start, end }`: CoW `Arc`-backed `Vec<u8>` with O(1) sub-slicing;
- `PinnedSlice { ptr, len }`: raw immutable slice into a buffer pinned in `pinned_binary_buffers`, avoiding atomic refcount churn;
- `External`: zero-copy view of a `celc_mir::sum_layout::SharedBytes` across Actor/host boundaries;
- `ArcSlice`: zero-copy view of an `Arc<[u8]>` returned directly from shared tables (`cel_table::SmallBytes::Heap`).

### 5.2 Tail-Append Reuse and Pin Safety

Appending to a `Shared` view extends the backing `Vec<u8>` in place when `end == vec.len()` and `!data.is_pinned()`, returning `[start..end+n]` while keeping older views `[start..end]` immutable. Once a buffer is marked pinned (`mark_pinned()`), it is never mutated in place so all `PinnedSlice` pointers remain valid for the life of `JitContext`.

## 6. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| List Literals | [list_literals.rs](../../src/celc-mir/src/list_literals.rs) | Contextual `List<T>` lowering and element inference |
| Bounds & Liveness | [vector_liveness.rs](../../src/celc-mir/src/vector_liveness.rs) · [private_vec.rs](../../src/celc-mir/src/vector_liveness/private_vec.rs) | `guarded_indices` and private Vec buffer reuse |
| JIT Vec & Views | [cranelift_jit/vec.rs](../../src/cel-nested-vm/src/cranelift_jit/vec.rs) · [sequence_views.rs](../../src/cel-nested-vm/src/cranelift_jit/sequence_views.rs) | Flat `JitVec`, `VecHeader`, and `index_views` |
| LLVM Capacity Hints | [counted_vectors.rs](../../src/celc-llvm/src/counted_vectors.rs) | `capacity_hints` preallocation |
| JIT Text & Binary | [cranelift_jit/text.rs](../../src/cel-nested-vm/src/cranelift_jit/text.rs) · [cranelift_jit/binary.rs](../../src/cel-nested-vm/src/cranelift_jit/binary.rs) | Tagged `String` handles and five-state `CowBinary` |
