# Generic Monomorphization, Trait Dispatch, and Tail-Call Optimization

## 1. Overview

Cel compiles generic functions, nominal structs/enums, generic Actors, and traits via closed-world, deterministic static monomorphization—introducing no type erasure, vtables, or implicit boxing. Specialized outputs pass through standard HIR, ownership, and layout checks, followed by tail-call grouping and targeted MIR helper inlining.

## 2. Generic Monomorphization and Nominal Instantiation

### 2.1 Full Template Signature Validation ([monomorphize.rs](../../src/celc-mir/src/monomorphize.rs))

`validate_template_signature` checks every declared generic template—including unused functions—enforcing parameter uniqueness, bound validity (`Scalar`, `Integer`, `Bool`, and declared traits), `max_generic_type_depth()`, and full argument-tree validation for handle/callable types (`Heap`, `Fn`, `ActorRef`, `Ref`).

### 2.2 Deterministic Nominal Instance Naming ([nominal.rs](../../src/celc-mir/src/nominal.rs))

Each instantiated nominal type or generic Actor receives a deterministic 128-bit FNV-1a name (`__cel_instance_<16-hex-a><16-hex-b>`), guaranteeing one concrete definition per canonical type across the compilation unit. `nominal::actor_entry` roots generic Actor entry points without requiring a manual constructor call, and concrete async instances preserve their suspension flags.

## 3. Static Trait Dispatch, Supertraits, and Associated Types

### 3.1 Coherent Static Selection (`Registry::select`)

[traits.rs](../../src/celc-mir/src/traits.rs) separates trait implementations from inherent `impl` blocks. `Registry::select` detects cyclic bounds via an `active` set, binds `Self` and associated types, verifies `where` clauses, rejects ambiguous matches, and rewrites trait calls to deterministic static functions (`__cel_trait_impl_<hash>`) with zero runtime vtable dispatch.

### 3.2 Associated Type Projection Resolution ([associated.rs](../../src/celc-mir/src/associated.rs))

Projections such as `T::Item` and `Self::Output` resolve completely before layout and ownership checks. `association_owner` walks the supertrait hierarchy and rejects ambiguous multi-bound projections; `selected_associated` guards against cyclic associated types and depth overflow.

## 4. Tail-Call Recognition and Mutual-Recursion SCC Grouping ([tail_calls.rs](../../src/celc-mir/src/tail_calls.rs))

### 4.1 Tail-Position Rules (`body_has_tail` / `value_has_tail`)

A direct call is in tail position when it is the returned value of `Statement::Return(Some(...))` or the final expression of a function body, block, `if/else`, or `case`/`match` arm (excluding `while`/`for` loop bodies unless explicitly returned).

### 4.2 Self-Tail Recursion and Mutual Tail Calls (Kosaraju SCC)

`recursive_tail` detects direct self-tail recursion for loop lowering. `mutual_groups` builds a directed graph of eligible tail-call edges only and runs Kosaraju's two-pass DFS to extract strongly connected components (size `> 1`) for mutual tail-call optimization.

## 5. Heap-Touching Small Helper MIR Inlining ([inline.rs](../../src/celc-mir/src/inline.rs))

Controlled by `CEL_MIR_INLINE` (default on), `inline.rs` inlines small acyclic module helpers (`__cel_mod_*` / `__cel_mono___cel_mod_*`, `<= 12` blocks, `<= 56` ops, caller `<= 512` blocks / `<= 2048` regs) whose signatures touch at least one heap container (`Vector`, `Map`, `Binary`, `HeapText`, etc.). Pure scalar and flat-record leaves are intentionally left intact for `resumable_jit`'s inline leaf specialization, while inlining heap helpers exposes redundant clones and bounds checks to MIR passes.

## 6. Source Index

| Module | Source | Responsibility |
| --- | --- | --- |
| Generic Monomorphization | [monomorphize.rs](../../src/celc-mir/src/monomorphize.rs) | Template signature validation and specialization |
| Nominal Instantiation | [nominal.rs](../../src/celc-mir/src/nominal.rs) · [nominal_infer.rs](../../src/celc-mir/src/nominal_infer.rs) | 128-bit FNV-1a instance naming and type inference |
| Trait & Associated Resolution | [traits.rs](../../src/celc-mir/src/traits.rs) · [associated.rs](../../src/celc-mir/src/associated.rs) | Static selection, supertraits, and projection resolution |
| Tail-Call Analysis | [tail_calls.rs](../../src/celc-mir/src/tail_calls.rs) | Tail-position detection and Kosaraju SCC grouping |
| MIR Helper Inlining | [inline.rs](../../src/celc-mir/src/inline.rs) | Acyclic heap-touching helper inlining |
