use std::{
    env,
    hint::black_box,
    sync::Arc,
    time::{Duration, Instant},
};

use cel_code_lifetime::CodeImage;
use cel_eval::{Options, PreparedSyncProgram};
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options as FrameOptions;
use cel_nested_vm::scheduled_actor::{Config, Service};
use cel_runtime::Vm;
use celc_mir::sum_layout::Value;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

const EXTENDED_SOURCE: &str = include_str!("extended_kernels.cer");

const ACTOR_BENCH_SOURCE: &str = r#"
actor RingLatch {
    state { done: u64 = 0; val: u64 = 0; }
    on Mark(v: u64) {
        state.val = v;
        state.done = 1;
    }
    on Check() -> u64 {
        return state.done;
    }
    on Val() -> u64 {
        return state.val;
    }
}

actor RingNode {
    state {
        next: Option<ActorRef<RingNode>> = None;
        latch: Option<ActorRef<RingLatch>> = None;
        target: u64 = 0;
    }
    on Wire(n: ActorRef<RingNode>, l: ActorRef<RingLatch>, target: u64) {
        state.next = Some(n);
        state.latch = Some(l);
        state.target = target;
    }
    on Token(done: u64) {
        if done == state.target -> begin
            case state.latch of
                Some(l) -> begin send(l, RingLatch::Mark(done)); end;
                None -> begin end
            end
        end; _ -> begin
            case state.next of
                Some(n) -> begin send(n, RingNode::Token(done + 1)); end;
                None -> begin end
            end
        end end
    }
    on Shutdown(rem: u64) {
        if rem > 1 -> begin
            case state.next of
                Some(n) -> begin send(n, RingNode::Shutdown(rem - 1)); end;
                None -> begin end
            end
        end end
        stop(self(RingNode), RingNode);
    }
}

actor RingRunner {
    state {}
    on Run(num_actors: u64, hops: u64) -> u64 {
        latch = spawn(RingLatch);
        first = spawn(RingNode);
        prev = first;
        i: u64 = 1;
        while i < num_actors {
            cur = spawn(RingNode);
            send(prev, RingNode::Wire(cur, latch, hops));
            prev = cur;
            i += 1;
        }
        send(prev, RingNode::Wire(first, latch, hops));
        send(first, RingNode::Token(0));
        while call(latch, RingLatch::Check()) == 0 {
            std::time::sleep_ms(1);
        }
        res = call(latch, RingLatch::Val());
        send(first, RingNode::Shutdown(num_actors));
        stop(latch, RingLatch);
        return res;
    }
}

actor MeshLatch {
    state { done: u64 = 0; sum: u64 = 0; }
    on Done(v: u64) {
        state.sum += v;
        state.done += 1;
    }
    on Count() -> u64 {
        return state.done;
    }
    on Sum() -> u64 {
        return state.sum;
    }
}

actor MeshNode {
    state {
        sum: u64 = 0;
        count: u64 = 0;
        expected: u64 = 0;
        latch: Option<ActorRef<MeshLatch>> = None;
    }
    on Init(expected: u64, l: ActorRef<MeshLatch>) -> u64 {
        state.expected = expected;
        state.latch = Some(l);
        return 1;
    }
    on Msg(v: u64) {
        state.sum += v;
        state.count += 1;
        if state.count == state.expected -> begin
            case state.latch of
                Some(l) -> begin send(l, MeshLatch::Done(state.sum)); end;
                None -> begin end
            end
        end end
    }
}

actor MeshSender {
    state {}
    on Blast(targets: Vec<ActorRef<MeshNode>>, rounds: u64) {
        k = len(targets);
        r: u64 = 1;
        while r <= rounds {
            i: u64 = 0;
            while i < k {
                send(targets[i], MeshNode::Msg(r));
                i += 1;
            }
            r += 1;
        }
    }
}

actor MeshRunner {
    state {}
    on Run(k: u64, rounds: u64) -> u64 {
        latch = spawn(MeshLatch);
        nodes: Vec<ActorRef<MeshNode>> = vec_with_capacity(k);
        senders: Vec<ActorRef<MeshSender>> = vec_with_capacity(k);
        expected = k * rounds;
        i: u64 = 0;
        while i < k {
            n = spawn(MeshNode);
            _ = call(n, MeshNode::Init(expected, latch));
            vec_push(nodes, n);
            vec_push(senders, spawn(MeshSender));
            i += 1;
        }
        s: u64 = 0;
        while s < k {
            send(senders[s], MeshSender::Blast(clone(nodes), rounds));
            s += 1;
        }
        while call(latch, MeshLatch::Count()) < k {
            std::time::sleep_ms(1);
        }
        total = call(latch, MeshLatch::Sum());
        c: u64 = 0;
        while c < k {
            stop(nodes[c], MeshNode);
            stop(senders[c], MeshSender);
            c += 1;
        }
        stop(latch, MeshLatch);
        return total;
    }
}
"#;

struct KernelSpec {
    name: &'static str,
    entry: &'static str,
    n: u64,
    returns_result: bool,
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn run_kernel(
    compiled: &PreparedSyncProgram,
    name: &str,
    entry: &str,
    n: u64,
    reps: usize,
) {
    let warm = black_box(
        compiled
            .run_entry(entry, Options::default())
            .unwrap_or_else(|e| panic!("{name} warmup failed: {e:?}")),
    );
    assert_eq!(warm.outcome.error, None, "{name} warmup error: {:?}", warm.outcome.error);
    let expected = match warm.outcome.reply {
        Some(Value::U64(v)) => v,
        other => panic!("{name} expected U64 reply, got {other:?}"),
    };

    let mut samples_ms = Vec::with_capacity(reps);
    for _ in 0..reps {
        let t0 = Instant::now();
        let exec = black_box(
            compiled
                .run_entry(entry, Options::default())
                .unwrap_or_else(|e| panic!("{name} run failed: {e:?}")),
        );
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        assert_eq!(exec.outcome.error, None, "{name} run error: {:?}", exec.outcome.error);
        let got = match exec.outcome.reply {
            Some(Value::U64(v)) => v,
            other => panic!("{name} expected U64 reply, got {other:?}"),
        };
        assert_eq!(got, expected, "{name} non-deterministic checksum");
        samples_ms.push(ms);
    }

    let med = median(samples_ms);
    println!(
        "{{\"lang\":\"cel\",\"kernel\":\"{name}\",\"n\":{n},\"median_ms\":{med:.4},\"checksum\":{expected}}}"
    );
}

fn run_actor_benchmarks(workers: usize, quick: bool, reps: usize) {
    let parsed = celc_parser::parse(ACTOR_BENCH_SOURCE).expect("parse actor bench");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare actor bench");
    let image = Arc::new(CodeImage::new(1, [2; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile actor catalog"));

    let mut vm = Vm::new(workers, 1024).expect("vm");
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 16384,
            frame: FrameOptions::default(),
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        None,
    )
    .expect("service");

    let ring_hops: u64 = if quick { 50_000 } else { 200_000 };
    let mesh_rounds: u64 = if quick { 200 } else { 500 };

    // 1. actor_ring_1000
    {
        let plan = catalog.plans()["RingRunner"].clone();
        let out_shape = plan.contract().handlers[0].output.clone().expect("RingRunner output");
        let runner = service.spawn(plan, Arc::clone(&image), 0).expect("spawn RingRunner");

        let invoke = || -> u64 {
            let call = runner
                .try_call(1, vec![Value::U64(1000), Value::U64(ring_hops)])
                .expect("try_call RingRunner");
            let wire = call
                .receiver()
                .recv_timeout(Duration::from_secs(60))
                .expect("RingRunner recv timeout")
                .expect("RingRunner call failed");
            match celc_actor::nested_contract::decode_typed(&out_shape, &wire).expect("decode RingRunner") {
                Value::U64(v) => v,
                other => panic!("RingRunner unexpected reply: {other:?}"),
            }
        };

        let expected = invoke(); // 1 warmup
        let mut samples = Vec::with_capacity(reps);
        for _ in 0..reps {
            let t0 = Instant::now();
            let got = invoke();
            let ms = t0.elapsed().as_secs_f64() * 1e3;
            assert_eq!(got, expected, "actor_ring_1000 checksum mismatch");
            samples.push(ms);
        }
        let med = median(samples);
        println!(
            "{{\"lang\":\"cel\",\"kernel\":\"actor_ring_1000\",\"n\":{ring_hops},\"median_ms\":{med:.4},\"checksum\":{expected}}}"
        );
    }

    // 2. actor_mesh_32
    {
        let plan = catalog.plans()["MeshRunner"].clone();
        let out_shape = plan.contract().handlers[0].output.clone().expect("MeshRunner output");
        let runner = service.spawn(plan, Arc::clone(&image), 0).expect("spawn MeshRunner");

        let invoke = || -> u64 {
            let call = runner
                .try_call(1, vec![Value::U64(32), Value::U64(mesh_rounds)])
                .expect("try_call MeshRunner");
            let wire = call
                .receiver()
                .recv_timeout(Duration::from_secs(60))
                .expect("MeshRunner recv timeout")
                .expect("MeshRunner call failed");
            match celc_actor::nested_contract::decode_typed(&out_shape, &wire).expect("decode MeshRunner") {
                Value::U64(v) => v,
                other => panic!("MeshRunner unexpected reply: {other:?}"),
            }
        };

        let expected = invoke(); // 1 warmup
        let mut samples = Vec::with_capacity(reps);
        for _ in 0..reps {
            let t0 = Instant::now();
            let got = invoke();
            let ms = t0.elapsed().as_secs_f64() * 1e3;
            assert_eq!(got, expected, "actor_mesh_32 checksum mismatch");
            samples.push(ms);
        }
        let med = median(samples);
        let total_msgs = 32 * 32 * mesh_rounds;
        println!(
            "{{\"lang\":\"cel\",\"kernel\":\"actor_mesh_32\",\"n\":{total_msgs},\"median_ms\":{med:.4},\"checksum\":{expected}}}"
        );
    }

    service.shutdown();
    vm.shutdown();
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");
    let workers: usize = args
        .windows(2)
        .find(|w| w[0] == "--workers")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(4);
    let reps: usize = args
        .iter()
        .skip(1)
        .find(|a| !a.starts_with("--") && args.windows(2).all(|w| !(w[0] == "--workers" && w[1] == **a)))
        .and_then(|s| s.parse().ok())
        .unwrap_or(if quick { 3 } else { 5 });

    let kernels = [
        KernelSpec {
            name: "fp_matmul_hash",
            entry: "__bench_fp_matmul_hash",
            n: if quick { 24 } else { 48 },
            returns_result: false,
        },
        KernelSpec {
            name: "resp_parser",
            entry: "__bench_resp_parser",
            n: if quick { 2000 } else { 10000 },
            returns_result: false,
        },
        KernelSpec {
            name: "large_map_cow_iter",
            entry: "__bench_large_map_cow_iter",
            n: if quick { 2048 } else { 8192 },
            returns_result: false,
        },
        KernelSpec {
            name: "large_binary_chunk_concat",
            entry: "__bench_large_binary_chunk_concat",
            n: if quick { 4096 } else { 32768 },
            returns_result: false,
        },
        KernelSpec {
            name: "codecs_zlib_roundtrip",
            entry: "__bench_codecs_zlib_roundtrip",
            n: if quick { 50 } else { 200 },
            returns_result: true,
        },
        KernelSpec {
            name: "codecs_crypto_sha256",
            entry: "__bench_codecs_crypto_sha256",
            n: if quick { 500 } else { 2000 },
            returns_result: true,
        },
        KernelSpec {
            name: "codecs_re_match",
            entry: "__bench_codecs_re_match",
            n: if quick { 500 } else { 2000 },
            returns_result: true,
        },
        KernelSpec {
            name: "codecs_json_parse",
            entry: "__bench_codecs_json_parse",
            n: if quick { 500 } else { 2000 },
            returns_result: true,
        },
    ];

    let mut full_source = String::with_capacity(EXTENDED_SOURCE.len() + 1024);
    full_source.push_str(EXTENDED_SOURCE);
    full_source.push('\n');
    for k in &kernels {
        if k.returns_result {
            full_source.push_str(&format!(
                "fn {}() -> u64 {{ return case {}({}, 7) of Ok(v) -> v; _ -> 0 end; }}\n",
                k.entry, k.name, k.n
            ));
        } else {
            full_source.push_str(&format!(
                "fn {}() -> u64 {{ return {}({}, 7); }}\n",
                k.entry, k.name, k.n
            ));
        }
    }

    let t_compile = Instant::now();
    let compiled = PreparedSyncProgram::compile_standalone(&full_source, "extended_kernels.cer")
        .unwrap_or_else(|e| panic!("compile_standalone failed: {e:?}"))
        .expect("extended_kernels.cer did not produce a synchronous compiled program");
    let compile_ms = t_compile.elapsed().as_secs_f64() * 1e3;
    println!(
        "{{\"lang\":\"cel\",\"kernel\":\"cel_compile_all\",\"n\":{},\"median_ms\":{compile_ms:.4},\"checksum\":0}}",
        kernels.len()
    );

    for k in &kernels {
        run_kernel(&compiled, k.name, k.entry, k.n, reps);
    }

    run_actor_benchmarks(workers, quick, reps);
}
