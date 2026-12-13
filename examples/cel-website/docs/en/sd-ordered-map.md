# Map (Persistent Insertion-Ordered Map) Internals

## 1. Overview and Design Goals

Cel's built-in `Map<K, V>` (wrapped by [maps.cer](../../stdlib/std/maps.cer)) combines two core semantic guarantees:

1. **Insertion-Ordered**: Iteration, comprehensions, and ordinal indexing strictly follow first-insertion order (like Python `dict` or Rust `IndexMap`), not sorted key order (which is provided by `OrderedSet` shared tables).
2. **Persistent Data Structure (Copy-on-Write)**: "Persistent" here refers to structural sharing—not disk storage. Uniquely owned maps mutate in place with zero copying; when a snapshot is retained via `clone(m)` (for example in `maps:put` or staged Actor turn state), subsequent writes path-copy only modified nodes while sharing the rest.

Cel uses two cooperating representations across execution tiers:
- **VM / MIR Value Tier (`OrderedMap`, [ordered_map.rs](../../src/celc-mir/src/ordered_map.rs))**: three-tier adaptive storage with an 8-way persistent radix tree (`EntryTree`) and `Arc<Index>` hash/order index.
- **Cranelift JIT Tier ([cranelift_jit/map.rs](../../src/cel-nested-vm/src/cranelift_jit/map.rs))**: shape-specialized arena tables (`ScalarTable`, `MultiTable`, string-key tables) with 8-entry flat fast paths.

## 2. VM / MIR Layer: `OrderedMap` Layout and Three-Tier Representation

### 2.1 Three-Tier Adaptive Storage Evolution

- **Empty (`repr: None`)**: 0 entries, zero heap allocation.
- **Small (`SmallOrderedMap`, `1..=4` entries, `SMALL_INLINE_CAP = 4`)**: `Arc`-wrapped inline array `[Option<(Value, Value)>; 4]` scanned linearly.
- **Unindexed Large (`5..=8` entries, `<= SMALL_MAP_LIMIT = 8`)**: single `LeafNode` inside `EntryTree` with `index: None`.
- **Indexed Large (`> 8` entries)**: 8-way `EntryTree` paired with `Some(Arc<Index>)` open-addressing hash table for amortized O(1) lookup.

### 2.2 8-Way Persistent Radix Tree (`EntryTree`)

Entries live in an 8-way radix tree (`RADIX_BITS = 3`, `RADIX_SIZE = 8`). Each `LeafNode` holds up to 8 `Option<(Value, Value)>` slots and each `BranchNode` holds up to 8 `Arc`-wrapped children. Removals leave `None` tombstones to keep surviving slot positions stable until compaction triggers.

### 2.3 Hash Index and Fenwick Tree Order Index (`Index`)

`Index` contains `slots: Vec<u32>` (open addressing with linear probing, `EMPTY = 0`, `DELETED = u32::MAX`, `entry = position + 1`, ~25% load factor after rebuild) and `order: Vec<u32>` (a Fenwick tree / binary indexed tree). When deletions create holes, `Index::position(ordinal)` maps a logical ordinal to the physical tree index in $O(\log N)$ via binary lifting, while `MapIter` walks `EntryTree` directly with a fixed 12-level stack and zero heap allocation.

## 3. Copy-on-Write Trigger Mechanism and Complexity

### 3.1 `clone` and Write Trigger Flow

`OrderedMap::is_unique()` checks `Arc::strong_count == 1`.
- **Unique owner**: `Arc::make_mut` mutates in place with zero node copies.
- **Shared snapshot (`clone(m)` called)**: `clone` is O(1) (`Arc::clone`). On write, `EntryTree` path-copies only $O(\log_8 N)$ nodes from root to leaf. Overwriting an **existing key** leaves `Arc<Index>` completely untouched and shared.
- **Two-phase probe (`update_work` + `put_probed`/`remove_probed`)**: preflight fuel/memory metering reuses the discovered `(position, slot)` without hashing twice. Compaction (`rebuild`) runs automatically when `entries.len() * 2 >= slots.len()` on insert or `index.len * 2 <= entries.len()` on remove.

### 3.2 `PartialEq` Fast Path

Equality checks `Arc::ptr_eq` first for O(1) identity matches before falling back to length and ordered element comparison.

## 4. Cranelift JIT Layer: Arena Maps and Shape Specialization

### 4.1 Shape-Specialized Storage Structures

- **`ScalarTable`** (`1x1` `u64` slots): maintains an 8-entry `flat: [[u64; 2]; 8]` array accessible via `ScalarMapHeader { ptr, len }` directly from JIT machine code, overflowing to `OrderedTable<u64, u64>`.
- **`MultiTable`** (general multi-slot shapes): keeps an 8-entry `flat1x2: [[u64; 3]; 8]` fast path for `1-slot key, 2-slot value` maps (such as `Map<atom, Term>`), spilling to `OrderedTable<SmallSlots, SmallSlots>`.
- **String-keyed maps**: `MapString<'a>` borrows compile-time constants (`MapString::Const(&'a str, u64)`) directly from `const_texts` without heap allocation.

### 4.2 `SmallSlots` and `OrderedTable`

`SmallSlots` inlines up to 4 `u64` words (`Inline { len: u8, data: [u64; 4] }`) before boxing larger aggregates. `OrderedTable<K, V>` pairs a dense entry vector with a `FastBuildHasher` index and packed iteration cursors (`pack_cursor`).

## 5. Division of Labor Between `maps.cer` and Builtins

[maps.cer](../../stdlib/std/maps.cer) implements Erlang-style functional APIs (`maps:put`, `maps:remove`, `maps:merge`) on top of in-place builtins (`map:put`, `map:remove`) by calling `clone(m)` before mutation—relying on `OrderedMap` structural sharing and MIR `clone_elision` to minimize copy cost.

## 6. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| VM Persistent OrderedMap | [ordered_map.rs](../../src/celc-mir/src/ordered_map.rs) | Three-tier storage, 8-way `EntryTree`, open-addressing + Fenwick `Index` |
| JIT Arena Maps | [cranelift_jit/map.rs](../../src/cel-nested-vm/src/cranelift_jit/map.rs) | `ScalarTable`, `MultiTable`, `SmallSlots`, `MapString` |
| Standard Library `maps` | [maps.cer](../../stdlib/std/maps.cer) | Erlang-style functional `maps:*` API |
| Key Validation | [sum_layout.rs](../../src/celc-mir/src/sum_layout.rs) | `MapKey` and `map_key()` validation |
