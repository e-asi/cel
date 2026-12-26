//! Executable semantic contract for `Owned<T>`.
//!
//! Stage 0 made `Owned<T>` fast by turning its carrier into a plain `u64`
//! handle. That removed the heap representation but also removed the value
//! semantics that `Heap<T>` gets for free (its carrier is a portably encoded
//! value tree). This module is the contract, stated in terms of observable
//! behaviour rather than handle encoding.
//!
//! | # | Contract | Stage 0 status |
//! |---|----------|----------------|
//! | C1 | A handle is bound to its payload shape; unpacking through another shape fails | fixed here (was: silently returned a foreign value) |
//! | C2 | `clone(h)` and `h` are both readable independent snapshots | holds, but only because cells are never reclaimed; needs rc/COW once destroy glue lands |
//! | C3 | Logically equal `Owned<T>` values compare equal | fixed: runtime pattern equality dereferences carriers (nested, shape-checked, budgeted), and `==`/`!=` on `Owned<T>` lower to it; other aggregate equality stays rejected |
//! | C4 | A handle from one execution cannot be replayed in another | boundary-fixed: frozen values thaw into receiver-local handles; a guessed/replayed integer is rejected by the per-process nonce |
//! | C5 | Actor/checkpoint/wire/print boundaries see a portable value tree, not a handle | fixed here (`value_wire`, typed Actor payloads, checkpoint frames, host JSON); pre-freeze bytes are identified as an obsolete format on all four decode paths |
//! | C6 | Forged/out-of-range handles are rejected | fixed: slot bits are mixed with a per-process nonce, so a guessed index cannot resolve; staleness, shape digest and namespace tag are still checked |
//! | C7 | Carrier identity survives the JIT boundary | Ordinary Cranelift entries with a carrier in their signature retain typed VM cells throughout the reachable graph. Private graphs may use their invocation-local arena. |
//! | C8 | Dropping the last owner reclaims the cell/arena node | implemented for VM cells: generational slab + RAII `OwnedHandle` (retain/drop, iterative destructor, slot reuse, anti-ABA generation bump) |
//!
//! Freezing is implemented in `celc_mir::owned_boundary`. A carrier's
//! nominal name is a hash of the payload type, so it cannot be reversed into
//! a `ValueShape`; the cell table stores the shape, and each frozen container
//! embeds the intrinsic name that encodes it. That makes the format
//! self-describing across processes and checkpoint restores without a
//! compiler-side carrier registry, and leaves the local `u64` representation
//! (hence the JIT hot path) completely untouched.
//!
//! Pre-freeze carrier bytes cannot be migrated in place: they contain only a
//! handle, never the logical value, so all four decode paths (wire, typed
//! Actor payload, checkpoint envelope, Heap node) reject them with an
//! explicit `legacy Owned` diagnostic instead of a corruption error. C3 is
//! complete at both levels: the
//! runtime comparison walks the logical payload tree, and `monomorphize`
//! rewrites `==`/`!=` on a statically known `Owned<T>` into the same typed
//! pattern-equality call. HIR's `UnsupportedAggregateEquality` is deliberately
//! left untouched: if any path escapes the rewrite, it fails at compile time
//! instead of silently comparing handle integers. The unmetered LLVM
//! benchmark prototype is separately restricted to scalar entry signatures.
use super::*;
use celc_mir::heap_codec;
use celc_mir::sum_layout::{Value as V, ValueShape as S};

fn run(source: &str) -> Outcome {
    let e = evaluate(source, Mode::Program, Options::default())
        .unwrap_or_else(|e| panic!("compile: {e:?}"));
    assert_eq!(e.outcome.error, None, "{:?}", e.outcome);
    e.outcome
}

/// C2: cloning a handle leaves two independently readable snapshots.
#[test]
fn owned_clone_is_an_independent_readable_snapshot() {
    let source = r#"
 main():Result<u64,String> ->
  h:Owned<u64>=own_new(7)?,
  c:Owned<u64>=clone(h),
  a:u64=own_unbox(h)?,
  b:u64=own_unbox(c)?,
  return Ok(a*10+b)
 ."#;
    assert_eq!(run(source).reply, Some(V::Ok(Box::new(V::U64(77)))));
}

#[test]
fn jit_owned_vector_snapshots_detach_before_mutation() {
    let source = r#"
    main():Result<u64,String> ->
        v:Vec<u64>=vec_new(), vec_push(v,7),
        first:Owned<Vec<u64>>=own_new(v)?,
        second:Owned<Vec<u64>>=clone(first),
        a:Vec<u64>=own_unbox(first)?, vec_push(a,8),
        b:Vec<u64>=own_unbox(second)?,
        return Ok(10*len(a)+len(b))
    ."#;
    let outcome = run(source);
    assert_eq!(outcome.stats.backend, "cranelift-jit");
    assert_eq!(outcome.reply, Some(V::Ok(Box::new(V::U64(21)))));
}

/// C2 on a recursive carrier: the snapshot must survive a full tree walk.
#[test]
fn owned_nested_clone_is_an_independent_snapshot() {
    let source = r#"
 struct Node{v:u64,next:Owned<List>}
 enum List{End,Link(Node)}
 main():Result<u64,String> ->
  tail:Owned<List>=own_new(List::End)?,
  head:Owned<List>=own_new(List::Link(Node{v:9,next:tail}))?,
  copy:Owned<List>=clone(head),
  one:u64=sum(head)?,
  two:u64=sum(copy)?,
  return Ok(one*10+two)
 .
 sum(list:Owned<List>):Result<u64,String> ->
  case own_unbox(list)? of
   List::End -> Ok(0);
   List::Link(node) -> Ok(node.v+sum(node.next)?)
  end
 ."#;
    assert_eq!(run(source).reply, Some(V::Ok(Box::new(V::U64(99)))));
}

/// C1: a handle minted for one payload shape must not be readable as another.
/// Boundary values (wire decode, checkpoint restore, FFI) never pass the
/// static type checker, so the cell tag is the only guard.
#[test]
fn owned_handle_rejects_a_foreign_payload_shape() {
    let text_pack = heap_codec::owned_name(&S::Text, false).unwrap();
    let u64_unpack = heap_codec::owned_name(&S::U64, true).unwrap();
    let V::Ok(handle) = heap_codec::execute(&text_pack, &[&V::Text("oops".into())]).unwrap()
    else { panic!("pack failed"); };
    let got = heap_codec::execute(&u64_unpack, &[&handle]).unwrap();
    let V::Err(error) = got else { panic!("foreign shape was accepted: {got:?}"); };
    assert_eq!(*error, V::Text("owned handle shape mismatch".into()));
}

/// C1 regression: the matching shape must still round-trip unchanged.
#[test]
fn owned_handle_roundtrips_with_its_own_shape() {
    let pack = heap_codec::owned_name(&S::U64, false).unwrap();
    let unpack = heap_codec::owned_name(&S::U64, true).unwrap();
    let V::Ok(handle) = heap_codec::execute(&pack, &[&V::U64(4242)]).unwrap()
    else { panic!("pack failed"); };
    assert_eq!(
        heap_codec::execute(&unpack, &[&handle]).unwrap(),
        V::Ok(Box::new(V::U64(4242)))
    );
}

/// C3: runtime content equality is reached through the typed pattern-equality
/// intrinsic (repeated-binding patterns). Two independently allocated
/// `Owned<u64>` values holding 7 are logically equal; comparing their handle
/// integers silently answers `false`.
#[test]
fn owned_content_equality_compares_logical_values_not_handles() {
    let probe = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let typed = evaluate(probe, Mode::Program, Options::default()).unwrap();
    let Some(S::Result(carrier, _)) = typed.result_type else { panic!("{:?}", typed.result_type) };
    let own_pack = heap_codec::owned_name(&S::U64, false).unwrap();
    let mint = || {
        let V::Ok(value) = heap_codec::execute(&own_pack, &[&V::U64(7)]).unwrap() else { panic!("own_new") };
        let V::Owned(_) = value.as_ref() else { panic!("{value:?}") };
        *value
    };
    let left = V::Record(vec![mint()]);
    let right = V::Record(vec![mint()]);
    assert_ne!(left, right, "two independent own_new calls must mint distinct handles");

    let equal = heap_codec::match_name(carrier.as_ref(), &[]).unwrap();
    assert_eq!(
        heap_codec::execute(&equal, &[&left, &right]).unwrap(),
        V::Bool(true),
        "content-equal Owned values were compared by their handles"
    );
}

/// Build an `Owned<Box64>` whose payload itself contains another carrier.
/// Each call mints fresh handles in the shared process cell table.
fn owned_box(value: u64) -> (S, V) {
    let source = format!(r#"
 struct Box64{{inner:Owned<u64>}}
 main():Result<Owned<Box64>,String> ->
  a:Owned<u64>=own_new({value})?,
  return own_new(Box64{{inner:a}})
 ."#);
    let e = evaluate(&source, Mode::Program, Options::default())
        .unwrap_or_else(|error| panic!("compile: {error:?}"));
    assert_eq!(e.outcome.error, None, "{:?}", e.outcome);
    let Some(S::Result(carrier, _)) = e.result_type else { panic!("{:?}", e.result_type) };
    let V::Ok(inner) = e.outcome.reply.unwrap() else { panic!("reply") };
    (carrier.as_ref().clone(), inner.as_ref().clone())
}

/// C3: equality must dereference nested carriers, not just the outer one.
#[test]
fn owned_nested_content_equality_walks_the_whole_chain() {
    let (shape, a) = owned_box(7);
    let (_, b) = owned_box(7);
    let (_, c) = owned_box(8);
    assert_ne!(a, b, "the two chains must be independently allocated");
    let equal = heap_codec::match_name(&shape, &[]).unwrap();
    assert_eq!(heap_codec::execute(&equal, &[&a, &b]).unwrap(), V::Bool(true));
    assert_eq!(heap_codec::execute(&equal, &[&a, &c]).unwrap(), V::Bool(false));
    // Clones share a cell; the identical-handle short circuit must still hold.
    assert_eq!(heap_codec::execute(&equal, &[&a, &a]).unwrap(), V::Bool(true));
}

/// C3: two cells with different payload shapes are never content-equal.
#[test]
fn owned_content_equality_rejects_a_foreign_payload_shape() {
    let (shape, a) = owned_box(7);
    let own_pack = heap_codec::owned_name(&S::U64, false).unwrap();
    let V::Ok(handle) = heap_codec::execute(&own_pack, &[&V::U64(7)]).unwrap() else { panic!("own_new") };
    let foreign = V::Record(vec![handle.as_ref().clone()]);
    let equal = heap_codec::match_name(&shape, &[]).unwrap();
    assert_eq!(heap_codec::execute(&equal, &[&a, &foreign]).unwrap(), V::Bool(false));
}

/// C7/C3: an arena-shaped integer must fail loudly rather than being silently
/// judged unequal (or treated as a stale index).
#[test]
fn owned_content_equality_fails_fast_on_a_forged_handle() {
    let (shape, a) = owned_box(7);
    let forged = V::Record(vec![V::U64(0x0000_7ffa_1234_5678)]);
    let equal = heap_codec::match_name(&shape, &[]).unwrap();
    let error = heap_codec::execute(&equal, &[&a, &forged])
        .expect_err("a forged handle must not be accepted by content equality");
    assert!(error.contains("not a local cell handle"), "{error}");
}

/// C6: a handle must be a capability, not a predictable integer. Stage 0
/// encoded it as `1<<63 | (index+1)`, so a caller that never saw a handle
/// could still read cell #1 by guessing that constant: it has the right
/// namespace tag, passes the staleness check and matches the cell's shape.
#[test]
fn owned_handles_cannot_be_forged_from_a_guessable_index() {
    let own_pack = heap_codec::owned_name(&S::U64, false).unwrap();
    let own_unpack = heap_codec::owned_name(&S::U64, true).unwrap();
    // Guarantee index 0 exists in the process-wide cell table.
    let V::Ok(minted) = heap_codec::execute(&own_pack, &[&V::U64(7)]).unwrap() else { panic!("own_new") };
    assert!(matches!(minted.as_ref(), V::Owned(_)));

    let guessed = V::U64(0x8000_0000_0000_0001);
    let result = heap_codec::execute(&own_unpack, &[&guessed]).unwrap();
    match &result {
        V::Err(message) => assert!(
            format!("{message:?}").contains("not a local cell handle"),
            "unexpected diagnostic: {message:?}"
        ),
        other => panic!("a guessed handle was accepted as a capability: {other:?}"),
    }
    // A genuine handle minted in this process must still resolve.
    assert!(
        matches!(heap_codec::execute(&own_unpack, &[minted.as_ref()]).unwrap(), V::Ok(_)),
        "a genuine handle was rejected"
    );
}

/// C3: the `==`/`!=` syntax on `Owned<T>` must dereference the carrier and
/// compare logical payloads. Four independent results are packed into one
/// reply so a single run covers equal/unequal for both operators.
#[test]
fn owned_syntax_equality_compares_logical_values_not_handles() {
    let source = r#"
 main():Result<u64,String> ->
  a:Owned<u64>=own_new(7)?,
  b:Owned<u64>=own_new(7)?,
  c:Owned<u64>=own_new(9)?,
  eq:u64=if a==b -> 1; _ -> 0 end,
  ne:u64=if a!=b -> 1; _ -> 0 end,
  eq2:u64=if a==c -> 1; _ -> 0 end,
  ne2:u64=if a!=c -> 1; _ -> 0 end,
  return Ok(eq*1000+ne*100+eq2*10+ne2)
 ."#;
    assert_eq!(run(source).reply, Some(V::Ok(Box::new(V::U64(1001)))));
}

/// C3: syntax equality must walk the whole nested carrier chain, not just
/// compare the two top-level handles. Both lists are built independently, so
/// every link has a distinct handle.
#[test]
fn owned_syntax_equality_walks_nested_carriers() {
    let source = r#"
 struct Node{v:u64,next:Owned<List>}
 enum List{End,Link(Node)}
 main():Result<u64,String> ->
  a:Owned<List>=build(3)?,
  b:Owned<List>=build(3)?,
  c:Owned<List>=build(4)?,
  same:u64=if a==b -> 1; _ -> 0 end,
  different:u64=if a!=c -> 1; _ -> 0 end,
  return Ok(same*10+different)
 .
 build(v:u64):Result<Owned<List>,String> ->
  tail:Owned<List>=own_new(List::End)?,
  return Ok(own_new(List::Link(Node{v:v,next:tail}))?)
 ."#;
    assert_eq!(run(source).reply, Some(V::Ok(Box::new(V::U64(11)))));
}

/// C3: comparing carriers with different payload shapes must stay a compile
/// error. Widening the syntax rewrite must not turn it into a handle compare.
#[test]
fn owned_syntax_equality_rejects_a_foreign_payload_shape() {
    let source = r#"
 main():Result<u64,String> ->
  a:Owned<u64>=own_new(7)?,
  b:Owned<String>=own_new("oops")?,
  return Ok(if a==b -> 1; _ -> 0 end)
 ."#;
    let error = match evaluate(source, Mode::Program, Options::default()) {
        Ok(_) => panic!("carriers of different shapes were compared"),
        Err(error) => error,
    };
    assert!(
        format!("{error:?}").contains("TypeMismatch"),
        "{error:?}"
    );
}

/// C3: ordinary user aggregates keep the inline Copy profile restriction.
/// The Owned rewrite must not widen aggregate equality globally.
#[test]
fn ordinary_aggregate_equality_is_still_rejected() {
    let source = r#"
 struct P{x:u64}
 main():Result<u64,String> ->
  a:P=P{x:7},
  b:P=P{x:7},
  return Ok(if a==b -> 1; _ -> 0 end)
 ."#;
    let error = match evaluate(source, Mode::Program, Options::default()) {
        Ok(_) => panic!("ordinary aggregate equality was accepted"),
        Err(error) => error,
    };
    assert!(
        format!("{error:?}").contains("UnsupportedAggregateEquality"),
        "{error:?}"
    );
}

/// C5: a wire round-trip must carry the logical value, not the process-local
/// integer, and must mint a fresh handle on the receiving side.
#[test]
fn owned_boundary_wire_roundtrip_carries_the_value_not_the_handle() {
    let source = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let e = evaluate(source, Mode::Program, Options::default()).unwrap();
    let shape = e.result_type.unwrap();
    let value = e.outcome.reply.unwrap();
    let V::Ok(inner) = &value else { panic!("{value:?}") };
    let V::Record(fields) = inner.as_ref() else { panic!("{value:?}") };
    let [V::Owned(original)] = fields.as_slice() else { panic!("{value:?}") };

    let bytes = celc_mir::value_wire::encode(&shape, &value).unwrap();
    // The frozen container embeds the payload shape name; a bare handle would
    // have produced no such bytes.
    let needle: &[u8] = b"__cel_owned_pack_";
    assert!(
        bytes.windows(needle.len()).any(|window| window == needle),
        "wire bytes do not contain a self-describing frozen carrier"
    );
    let decoded = celc_mir::value_wire::decode(&shape, &bytes).unwrap();
    let V::Ok(inner) = &decoded else { panic!("{decoded:?}") };
    let V::Record(fields) = inner.as_ref() else { panic!("{decoded:?}") };
    let [V::Owned(fresh)] = fields.as_slice() else { panic!("{decoded:?}") };
    assert_ne!(fresh.raw(), original.raw(), "thaw must mint a receiver-local handle");

    let unpack = heap_codec::owned_name(&S::U64, true).unwrap();
    let expected = V::Ok(Box::new(V::U64(7)));
    assert_eq!(heap_codec::execute(&unpack, &[&V::U64(fresh.raw())]).unwrap(), expected);
    assert_eq!(heap_codec::execute(&unpack, &[&V::U64(original.raw())]).unwrap(), expected);
}

/// C5 on the Actor typed wire: a carrier must take the portable path and
/// thaw into a *new* handle. Local Actor calls share the cell table, so only
/// the typed codec round-trip can prove freezing is wired.
#[test]
fn owned_actor_typed_wire_freezes_and_mints_a_fresh_handle() {
    use celc_actor::nested_contract;
    let source = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let e = evaluate(source, Mode::Program, Options::default()).unwrap();
    let Some(S::Result(carrier, _)) = e.result_type else { panic!("{:?}", e.result_type) };
    let V::Ok(inner) = e.outcome.reply.unwrap() else { panic!("reply") };
    let V::Record(fields) = *inner else { panic!("reply") };
    let value = V::Record(fields.clone());

    let wire = nested_contract::encode_typed(&carrier, &value).unwrap();
    assert!(format!("{wire:?}").starts_with("Bytes("), "carrier did not use portable bytes: {wire:?}");
    let decoded = nested_contract::decode_typed(&carrier, &wire).unwrap();
    assert_ne!(decoded, value, "thaw must mint a receiver-local handle");
    let V::Record(fresh_fields) = decoded else { panic!("decoded") };
    let [V::Owned(fresh)] = fresh_fields.as_slice() else { panic!("decoded") };
    let unpack = heap_codec::owned_name(&S::U64, true).unwrap();
    assert_eq!(
        heap_codec::execute(&unpack, &[&V::U64(fresh.raw())]).unwrap(),
        V::Ok(Box::new(V::U64(7)))
    );
}

/// C5 end-to-end: a local Actor call still delivers the logical value.
/// Local calls share the process cell table, so this is a functional guard;
/// the typed-wire test above is what proves freezing actually happens.
#[test]
fn owned_actor_message_delivers_the_value_not_the_handle() {
    let source = r#"
 actor Probe{
  state {}
  Read(node:Owned<u64>):u64 ->
   return case own_unbox(node) of Ok(value)->value; Err(_)->0 end
  .
 }
 main():Result<u64,String> ->
  w=spawn(Probe),
  node:Owned<u64>=own_new(7)?,
  p=request(w,Probe::Read(node)),
  r=receive(p,Probe::Read,1000),
  stop(w,Probe),
  case r? of Some(value) -> begin return Ok(value) end; None -> begin return Err("timeout") end end
 ."#;
    assert_eq!(run(source).reply, Some(V::Ok(Box::new(V::U64(7)))));
}

/// C7: cell handles and JIT arena handles must be distinguishable in the
/// bits themselves. A JIT `ptrtoint` address has bit 63 clear; an untagged
/// cell index does too, which made the two namespaces indistinguishable.
#[test]
fn owned_handles_carry_an_execution_namespace() {
    let source = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let e = evaluate(source, Mode::Program, Options::default()).unwrap();
    let V::Ok(inner) = e.outcome.reply.unwrap() else { panic!("reply") };
    let V::Record(fields) = *inner else { panic!("reply") };
    let [V::Owned(handle)] = fields.as_slice() else { panic!("reply") };
    let raw = handle.raw();
    assert_ne!(
        raw & (1u64 << 63),
        0,
        "cell handle {raw:#x} has no namespace tag and can be confused with a JIT arena address"
    );
}

/// C7: a native arena address arriving at a boundary must be rejected
/// explicitly, not silently treated as a stale cell index. Silence here was
/// what let a JIT handle reach freeze/print/checkpoint and then crash in
/// `inttoptr` on the other side.
#[test]
fn owned_boundary_rejects_a_native_arena_handle_explicitly() {
    let source = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let e = evaluate(source, Mode::Program, Options::default()).unwrap();
    let shape = e.result_type.unwrap();
    // A plausible `ptrtoint` of a malloc'd arena block on Windows user mode.
    let arena_handle = 0x0000_7ffa_1234_5678u64;
    let forged = V::Ok(Box::new(V::Record(vec![V::U64(arena_handle)])));
    let error = celc_mir::value_wire::encode(&shape, &forged)
        .expect_err("an arena address must not be accepted as a cell handle");
    assert!(
        error.0.contains("not a local cell handle"),
        "arena handle was silently misclassified: {}",
        error.0
    );
}

/// C5 inside a Heap node: `heap_new` encodes through `encode_digested`, which
/// bypasses `value_wire::encode`, and the Heap carrier's descriptor only has a
/// `Binary` field, so neither boundary sees a carrier. Without freezing, the
/// node embeds a raw cell handle (`0x8000...`) and becomes unreadable after a
/// checkpoint/Actor hop. Unpacking must thaw into a receiver-local handle.
#[test]
fn heap_of_owned_freezes_the_handle_into_a_portable_node() {
    let probe = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let typed = evaluate(probe, Mode::Program, Options::default()).unwrap();
    let Some(S::Result(carrier, _)) = typed.result_type else { panic!("{:?}", typed.result_type) };

    let own_pack = heap_codec::owned_name(&S::U64, false).unwrap();
    let own_unpack = heap_codec::owned_name(&S::U64, true).unwrap();
    let V::Ok(minted) = heap_codec::execute(&own_pack, &[&V::U64(7)]).unwrap() else { panic!("own_new") };
    let V::Owned(handle) = minted.as_ref() else { panic!("{minted:?}") };
    let carrier_value = V::Record(vec![V::Owned(handle.clone())]);

    let pack = heap_codec::name(carrier.as_ref(), false).unwrap();
    let unpack = heap_codec::name(carrier.as_ref(), true).unwrap();
    let V::Ok(boxed) = heap_codec::execute(&pack, &[&carrier_value]).unwrap() else { panic!("heap_new") };
    let V::Bytes(bytes) = boxed.as_ref() else { panic!("{boxed:?}") };
    assert!(
        bytes.windows(4).any(|window| window == b"UCOW"),
        "heap node still embeds a raw process-local handle: {bytes:?}"
    );

    let V::Ok(unboxed) = heap_codec::execute(&unpack, &[&V::Bytes(bytes.clone())]).unwrap()
    else { panic!("heap_unbox") };
    let V::Record(fields) = unboxed.as_ref() else { panic!("{unboxed:?}") };
    let [V::Owned(fresh)] = fields.as_slice() else { panic!("{unboxed:?}") };
    assert_ne!(fresh.raw(), handle.raw(), "heap_unbox must thaw into a receiver-local handle");
    assert_eq!(
        heap_codec::execute(&own_unpack, &[&V::U64(fresh.raw())]).unwrap(),
        V::Ok(Box::new(V::U64(7)))
    );
}

/// C5 prerequisite: the wire layer can already *recognise* an Owned carrier by
/// its reserved name. This is the hook boundary freezing must use; today the
/// reply still exposes the raw handle as its only field.
#[test]
fn owned_carrier_is_identifiable_at_the_boundary() {
    let source = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let e = evaluate(source, Mode::Program, Options::default()).unwrap();
    let Some(S::Result(carrier, _)) = e.result_type else { panic!("{:?}", e.result_type) };
    let S::Struct { name, fields } = *carrier else { panic!("{carrier:?}") };
    assert!(name.starts_with("__cel_owned_"), "{name}");
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].1, S::U64);
}

/// C5 / legacy format: before boundary freezing, a carrier was encoded under
/// its *logical* descriptor with the raw cell handle as the payload. Those
/// bytes are unrecoverable (the handle names another process' cell table), but
/// they must be recognised as an obsolete format rather than reported as
/// generic corruption or silently accepted.
#[test]
fn legacy_wire_carrier_bytes_are_identified_and_refused() {
    let source = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let e = evaluate(source, Mode::Program, Options::default()).unwrap();
    let shape = e.result_type.unwrap();
    let value = e.outcome.reply.unwrap();
    let V::Ok(inner) = &value else { panic!("{value:?}") };
    let V::Record(fields) = inner.as_ref() else { panic!("{value:?}") };
    let [V::Owned(handle)] = fields.as_slice() else { panic!("{value:?}") };

    // Stage 0 encoder: CELVAL02 | payload length | digest(logical descriptor)
    // | Result::Ok tag | struct field count | raw u64 handle.
    let descriptor = celc_mir::value_wire::descriptor(&shape).unwrap();
    let digest = celc_mir::value_wire::descriptor_digest(descriptor.as_bytes());
    let mut payload = vec![0u8];
    payload.extend_from_slice(&1u32.to_le_bytes());
    payload.extend_from_slice(&handle.raw().to_le_bytes());
    let mut legacy = b"CELVAL02".to_vec();
    legacy.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    legacy.extend_from_slice(&digest);
    legacy.extend_from_slice(&payload);

    let error = celc_mir::value_wire::decode(&shape, &legacy).unwrap_err();
    assert!(
        error.0.contains("legacy Owned"),
        "legacy bytes were reported as generic corruption: {}",
        error.0
    );
    assert!(error.0.contains("process-local handle"), "{}", error.0);

    // The modern frozen format must still round-trip.
    let frozen = celc_mir::value_wire::encode(&shape, &value).unwrap();
    assert!(celc_mir::value_wire::decode(&shape, &frozen).is_ok());
}

/// The same pre-freeze bytes were also written with the version-1 header,
/// which inlines the logical descriptor instead of digesting it.
#[test]
fn legacy_v1_wire_carrier_bytes_are_identified_and_refused() {
    let source = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let e = evaluate(source, Mode::Program, Options::default()).unwrap();
    let shape = e.result_type.unwrap();
    let value = e.outcome.reply.unwrap();
    let V::Ok(inner) = &value else { panic!("{value:?}") };
    let V::Record(fields) = inner.as_ref() else { panic!() };
    let [V::Owned(handle)] = fields.as_slice() else { panic!() };

    let descriptor = celc_mir::value_wire::descriptor(&shape).unwrap();
    let mut payload = vec![0u8];
    payload.extend_from_slice(&1u32.to_le_bytes());
    payload.extend_from_slice(&handle.raw().to_le_bytes());
    let mut legacy = b"CELVAL01".to_vec();
    legacy.extend_from_slice(&(descriptor.len() as u32).to_le_bytes());
    legacy.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    legacy.extend_from_slice(descriptor.as_bytes());
    legacy.extend_from_slice(&payload);

    let error = celc_mir::value_wire::decode(&shape, &legacy).unwrap_err();
    assert!(error.0.contains("legacy Owned"), "{}", error.0);
}

/// Obsolete-format recognition must be narrow: a damaged modern payload is
/// corruption (descriptor identity mismatch), and a plain value keeps the
/// exact pre-Stage-0 bytes. Otherwise every ordinary decode would be slowed
/// down or misreported.
#[test]
fn legacy_detection_does_not_reclassify_modern_or_plain_values() {
    let source = "main():Result<Owned<u64>,String> -> return own_new(7).";
    let e = evaluate(source, Mode::Program, Options::default()).unwrap();
    let shape = e.result_type.unwrap();
    let modern = celc_mir::value_wire::encode(&shape, &e.outcome.reply.unwrap()).unwrap();
    assert!(celc_mir::value_wire::decode(&shape, &modern).is_ok());

    let mut damaged = modern.clone();
    damaged[12] ^= 0xff; // modern header digest, not a legacy header
    let error = celc_mir::value_wire::decode(&shape, &damaged).unwrap_err();
    assert!(!error.0.contains("legacy Owned"), "{}", error.0);
    assert!(error.0.contains("descriptor identity mismatch"), "{}", error.0);

    let plain = S::Result(Box::new(S::U64), Box::new(S::HeapText));
    let value = V::Ok(Box::new(V::U64(9)));
    let bytes = celc_mir::value_wire::encode(&plain, &value).unwrap();
    assert_eq!(celc_mir::value_wire::decode(&plain, &bytes).unwrap(), value);
}

/// VM-02: end-to-end C6/C7 handle boundary matrix covering real, guessed,
/// out-of-range, stale/ABA, foreign-digest and arena-shaped handles across
/// unpack, logical equality and wire freeze.
#[test]
fn vm02_c6_c7_handle_boundary_matrix_rejects_forged_oob_stale_and_arena_handles() {
    use celc_mir::{owned_boundary, value_wire};
    let pack_u64 = heap_codec::Prepared::new(&heap_codec::owned_name(&S::U64, false).unwrap()).unwrap();
    let unpack_u64 = heap_codec::Prepared::new(&heap_codec::owned_name(&S::U64, true).unwrap()).unwrap();
    let unpack_i64 = heap_codec::Prepared::new(&heap_codec::owned_name(&S::I64, true).unwrap()).unwrap();
    let carrier = S::Struct {
        name: format!("{}vm02_matrix", owned_boundary::CARRIER_PREFIX),
        fields: vec![("__cel_heap_bytes".into(), S::U64)],
    };

    // 1. Real handle round-trips and freezes cleanly; foreign digest is rejected.
    let V::Ok(real_val) = pack_u64.execute(&[&V::U64(12345)]).unwrap() else { panic!() };
    assert_eq!(unpack_u64.execute(&[&real_val]).unwrap(), V::Ok(Box::new(V::U64(12345))));
    assert!(matches!(unpack_i64.execute(&[&real_val]).unwrap(), V::Err(_)));
    let real_carrier = V::Record(vec![(*real_val).clone()]);
    let wire = value_wire::encode(&carrier, &real_carrier).unwrap();
    let thawed = value_wire::decode(&carrier, &wire).unwrap();
    let V::Record(ref fields) = thawed else { panic!() };
    let V::Owned(ref thawed_handle) = fields[0] else { panic!() };
    assert_eq!(owned_boundary::logical_cell(thawed_handle.raw()).unwrap().1, V::U64(12345));

    // 2. Stale / ABA handle after last owner drops.
    let stale_raw = {
        let V::Ok(temp) = pack_u64.execute(&[&V::U64(777)]).unwrap() else { panic!() };
        let V::Owned(ref h) = *temp else { panic!() };
        h.raw()
    };
    // Reallocate into the freed slot to trigger ABA generation bump.
    let _reused = pack_u64.execute(&[&V::U64(888)]).unwrap();

    // 3. Guessed, out-of-range, stale/ABA and native arena-shaped handles must
    // fail closed across unpack, wire freeze and equality.
    let bad_handles: [(&str, u64); 7] = [
        ("zero", 0),
        ("guessed_small", 1),
        ("guessed_tagged", (1u64 << 63) | 1),
        ("oob_high_bits", (1u64 << 63) | (1u64 << 62) | 0xFFFF),
        ("oob_max", u64::MAX),
        ("stale_aba", stale_raw),
        ("native_arena_ptr", 0x0000_7ff8_1000_4000),
    ];
    for (label, raw) in bad_handles {
        let bad_u64 = V::U64(raw);
        assert!(
            matches!(unpack_u64.execute(&[&bad_u64]).unwrap(), V::Err(_)),
            "{label}: unpack accepted bad handle {raw:#x}"
        );
        let bad_carrier = V::Record(vec![V::U64(raw)]);
        assert!(
            value_wire::encode(&carrier, &bad_carrier).is_err(),
            "{label}: wire encode accepted bad handle {raw:#x}"
        );
        assert!(
            owned_boundary::freeze(&carrier, &bad_carrier).is_err(),
            "{label}: boundary freeze accepted bad handle {raw:#x}"
        );
        assert!(
            owned_boundary::logical_cell(raw).is_err(),
            "{label}: logical_cell accepted bad handle {raw:#x}"
        );
    }
}
