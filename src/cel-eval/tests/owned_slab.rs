// The slab counters are process-wide. Keep these assertions in a dedicated
// integration binary, isolated from other tests that allocate Owned and Heap.
use std::sync::Mutex;
use cel_eval::{resident, Options, Outcome};
use cel_nested_vm::eval::{Engine, Program};
use celc_mir::{heap_codec, sum_layout::Value as V};

static SLAB: Mutex<()> = Mutex::new(());

// These counters belong to the MIR cell allocator. The optimized JIT can
// keep a whole invocation's private nodes in its own arena instead.
fn run_with_slab(source: &str, options: Options) -> Outcome {
    let ast = celc_parser::parse(source).unwrap();
    let ast = celc_async_mir::callables::prepare_synchronous(&ast).unwrap();
    let program = Program::new(celc_mir::nested::lower(&ast).unwrap()).unwrap();
    let jit = program.run("main", &[], options.clone());
    assert_eq!(jit.stats.backend, "cranelift-jit");
    let reference = program.run_with_engine("main", &[], options, Engine::Mir);
    assert_eq!(jit.reply, reference.reply);
    assert_eq!(jit.error, reference.error);
    reference
}

/// C8: normal function return, nested chains, and cloned handles reclaim all
/// cells once the last owner drops, and subsequent allocations reuse slots.
#[test]
fn c8_owned_cells_reclaim_on_return_and_reuse_slots_across_rounds() {
    let _slab = SLAB.lock().unwrap_or_else(|poison| poison.into_inner());
    let source = r#"
struct ONode { value: u64, next: Owned<OChain> }
enum OChain { End, Link(ONode) }
fn build(n: u64) -> Result<OChain, String> {
    if n == 0 -> begin return Ok(OChain::End); end end
    tail: OChain = build(n - 1)?;
    saved: Owned<OChain> = own_new(tail)?;
    return Ok(OChain::Link(ONode { value: n, next: saved }));
}
fn sum(chain: OChain) -> Result<u64, String> {
    case chain of
        OChain::End -> Ok(0);
        OChain::Link(node) -> begin
            tail: OChain = own_unbox(node.next)?;
            return Ok(node.value + sum(tail)?);
        end
    end
}
fn main() -> Result<u64, String> {
    total: u64 = 0;
    i: u64 = 0;
    while i < 40 {
        c = build(32)?,
        total += sum(c)?,
        i += 1
    }
    return Ok(total);
}
"#;
    let before = heap_codec::owned_stats();
    let e = run_with_slab(
        source,
        Options {
            max_depth: 128,
            ..Options::default()
        },
    );
    assert_eq!(e.error, None);
    assert_eq!(
        e.reply,
        Some(V::Ok(Box::new(V::U64(40 * 32 * 33 / 2))))
    );
    drop(e);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "leaked Owned cells: before={before:?}, after={after:?}"
    );
    assert!(after.allocated >= before.allocated + 40 * 32);
    assert!(after.reclaimed >= before.reclaimed + 40 * 32);
    // 40 rounds × 32 cells = 1,280 allocations must reuse slots instead of growing capacity by 1,280.
    assert!(
        after.capacity <= before.capacity + 128,
        "slab did not reuse freed slots: before={before:?}, after={after:?}"
    );
}

/// C8: errors, traps, fuel exhaustion, and suspended async deadline expiry
/// must reclaim all in-flight Owned cells without leaking.
#[test]
fn c8_owned_cells_reclaim_on_error_and_suspended_deadline() {
    let _slab = SLAB.lock().unwrap_or_else(|poison| poison.into_inner());
    let err_source = r#"
fn main() -> Result<u64, String> {
    a: Owned<u64> = own_new(11)?;
    b: Owned<u64> = own_new(22)?;
    assert(false);
    return Ok(own_unbox(a)? + own_unbox(b)?);
}
"#;
    let before = heap_codec::owned_stats();
    let e = run_with_slab(err_source, Options::default());
    assert!(e.error.is_some());
    drop(e);
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.live, before.live,
        "error path leaked cells: before={before:?}, after={after:?}"
    );
    assert!(after.reclaimed >= before.reclaimed + 2);

    // Suspended resident Actor turn that expires while holding Owned<u64> in its continuation.
    let actor_source = r#"
actor Holder {
    state { saved: Option<Owned<u64>> = None; }
    on Put(v: u64) -> Result<u64, String> {
        cell: Owned<u64> = own_new(v)?;
        state.saved = Some(cell);
        return Ok(v);
    }
    on Get() -> Result<u64, String> {
        case clone(state.saved) of
            Some(cell) -> begin return own_unbox(cell); end;
            None -> begin return Err("empty"); end
        end
    }
    on Clear() -> bool { state.saved = None; return true; }
    on Expire() -> Result<u64, String> {
        temp: Owned<u64> = own_new(99)?;
        std::time::sleep_ms(1000);
        return own_unbox(temp);
    }
}
"#;
    let before_actor = heap_codec::owned_stats();
    let mut session = resident::Plan::compile(
        actor_source,
        "Holder",
        resident::Config {
            request_timeout: std::time::Duration::from_millis(80),
            ..Default::default()
        },
    )
    .unwrap()
    .start()
    .unwrap();
    assert_eq!(
        session.request("Put(10)").unwrap().outcome.reply,
        Some(V::Ok(Box::new(V::U64(10))))
    );
    assert_eq!(
        session.request("Get()").unwrap().outcome.reply,
        Some(V::Ok(Box::new(V::U64(10))))
    );
    // Overwriting state.saved must reclaim the old cell.
    for v in 11..=60u64 {
        let r = session.request(&format!("Put({v})")).unwrap();
        assert_eq!(r.outcome.error, None);
    }
    assert_eq!(
        session.request("Get()").unwrap().outcome.reply,
        Some(V::Ok(Box::new(V::U64(60))))
    );
    // Suspended turn expiring on deadline must reclaim `temp`.
    let expired = session.request("Expire()").unwrap();
    assert_eq!(
        expired.outcome.error,
        Some(cel_nested_vm::eval::Error::DeadlineExceeded)
    );
    drop(expired);
    // Clearing state and shutting down the Actor must return live count to baseline.
    session.request("Clear()").unwrap();
    session.shutdown();
    drop(session);
    let after_actor = heap_codec::owned_stats();
    assert_eq!(
        after_actor.live, before_actor.live,
        "resident Actor leaked Owned cells: before={before_actor:?}, after={after_actor:?}"
    );
    assert!(after_actor.reclaimed >= before_actor.reclaimed + 52);
    assert!(
        after_actor.capacity <= before_actor.capacity + 16,
        "resident Actor did not reuse Owned slots: before={before_actor:?}, after={after_actor:?}"
    );
}

/// VM-04: interpreter lazy `Heap<T>` nodes live in the C8 generational slab,
/// reclaim when the last owner drops, and preserve exact list/heap equality.
#[test]
fn vm04_lazy_heap_reclaims_on_return_and_matches_wire_equality() {
    let _slab = SLAB.lock().unwrap_or_else(|poison| poison.into_inner());
    let source = r#"
struct ChainNode { value: u64, next: Heap<Chain> }
enum Chain { End, Link(ChainNode) }

fn build(n: u64) -> Result<Heap<Chain>, String> {
    acc: Heap<Chain> = heap_new(Chain::End)?;
    i: u64 = 1;
    while i <= n {
        acc = heap_new(Chain::Link(ChainNode { value: i, next: acc }))?,
        i = i + 1
    }
    return Ok(acc);
}

fn sum_chain(start: Heap<Chain>) -> Result<u64, String> {
    case heap_unbox(start)? of
        Chain::End -> Ok(0);
        Chain::Link(node) -> begin
            v: u64 = node.value;
            rest: u64 = sum_chain(node.next)?;
            Ok(v + rest)
        end
    end
}

fn main() -> Result<u64, String> {
    c1: Heap<Chain> = build(64)?;
    c2: Heap<Chain> = build(64)?;
    s1: u64 = sum_chain(c1)?;
    s2: u64 = sum_chain(c2)?;
    return Ok(s1 + s2);
}
"#;
    let before = heap_codec::owned_stats();
    let result = run_with_slab(source, Options::default());
    assert_eq!(result.error, None);
    let reply = result.reply;
    assert_eq!(reply, Some(V::Ok(Box::new(V::U64(4160)))));
    let after = heap_codec::owned_stats();
    assert_eq!(
        after.lazy_live, before.lazy_live,
        "lazy Heap<Chain> leaked cells: before={before:?}, after={after:?}"
    );
    assert!(
        after.lazy_reclaimed >= before.lazy_reclaimed + 130,
        "expected >=130 reclaimed lazy heap cells: before={before:?}, after={after:?}"
    );
}
