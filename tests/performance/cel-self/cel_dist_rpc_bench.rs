//! Cel-only 2-node loopback distributed RPC steady-state QPS benchmark (`cel_dist_rpc_bench`).
//!
//! Measures authenticated loopback `cel-distributed` RPC QPS and P50/P99 latency:
//!   - `dist_rpc_sync_64b`: window=1 synchronous 64-byte RPC RTT
//!   - `dist_rpc_pipe32_64b`: window=32 pipelined 64-byte RPC throughput
//!   - `dist_rpc_pipe32_4k`: window=32 pipelined 4 KiB RPC throughput
use std::{
    collections::BTreeSet,
    env,
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use cel_distributed::{
    cookie::Cookie,
    manager::PeerLease,
    node::{NodeIdentity, NodeName},
    rpc::{self, Answer, BatchConfig, Binding, CreditConfig, Endpoint, LivenessConfig, Pending},
    transport::{PeerConnection, PeerOptions, TransportPolicy},
    NodeId,
};
use cel_mailbox::Reference;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

const DEADLINE: Duration = Duration::from_secs(15);

fn identity(name: &str, id: u8) -> NodeIdentity {
    NodeIdentity::new(NodeName::parse(name).unwrap(), NodeId([id; 16]), u64::from(id)).unwrap()
}

fn connect_pair(a: &NodeIdentity, b: &NodeIdentity) -> (PeerLease, PeerLease) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let opts = PeerOptions {
        policy: TransportPolicy::Cookie,
        cookie: Some(Cookie::new(b"cel-dist-rpc-bench-cookie").unwrap()),
        ..Default::default()
    };
    let (local, peer, accept_opts) = (b.clone(), a.clone(), opts.clone());
    let server_conn = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let _ = stream.set_nodelay(true);
        PeerConnection::accept(stream, local, peer, accept_opts).unwrap()
    });
    let client_stream = TcpStream::connect(addr).unwrap();
    let _ = client_stream.set_nodelay(true);
    let client_conn = PeerConnection::connect(client_stream, a.clone(), b.clone(), opts).unwrap();
    (
        PeerLease::from_connection(client_conn).unwrap(),
        PeerLease::from_connection(server_conn.join().unwrap()).unwrap(),
    )
}

fn wait_answer(pending: &mut Pending) -> Answer {
    loop {
        if let Some(done) = pending.poll().expect("rpc poll") {
            return done.into_result().expect("rpc answer");
        }
        thread::park_timeout(Duration::from_millis(1));
    }
}

fn percentile_us(sorted_ns: &[u64], num: usize, den: usize) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (sorted_ns.len().saturating_sub(1) * num) / den;
    sorted_ns[idx] as f64 / 1000.0
}

fn run_scenario(
    scenario: &str,
    handle: &rpc::Handle,
    binding: &Binding,
    size: usize,
    window: usize,
    total_ops: usize,
) {
    // Warmup
    let warm_n = (total_ops / 10).clamp(50, 500);
    let mut serial = 0u64;
    {
        let mut pending: Vec<Pending> = Vec::with_capacity(window);
        let mut sent = 0usize;
        let mut done = 0usize;
        while done < warm_n {
            while pending.len() < window && sent < warm_n {
                serial += 1;
                let mut payload = vec![0x5au8; size];
                payload[..8].copy_from_slice(&serial.to_le_bytes());
                match handle.request_with_reply_limit(
                    binding,
                    Reference::fresh().unwrap(),
                    1,
                    payload,
                    DEADLINE,
                    size,
                ) {
                    Ok(p) => {
                        pending.push(p);
                        sent += 1;
                    }
                    Err(rpc::Error::Full) => break,
                    Err(e) => panic!("warmup request: {e:?}"),
                }
            }
            let mut progressed = false;
            let mut idx = 0;
            while idx < pending.len() {
                if let Some(res) = pending[idx].poll().expect("warmup poll") {
                    let _ = res.into_result().expect("warmup answer");
                    pending.swap_remove(idx);
                    done += 1;
                    progressed = true;
                } else {
                    idx += 1;
                }
            }
            if !progressed {
                thread::park_timeout(Duration::from_micros(200));
            }
        }
    }

    let mut pending: Vec<(Instant, u64, Pending)> = Vec::with_capacity(window);
    let mut lat_ns = Vec::with_capacity(total_ops);
    let mut sent = 0usize;
    let mut done = 0usize;
    let mut checksum = 0u64;
    let t_start = Instant::now();

    while done < total_ops {
        while pending.len() < window && sent < total_ops {
            serial += 1;
            let mut payload = vec![0x5au8; size];
            payload[..8].copy_from_slice(&serial.to_le_bytes());
            let began = Instant::now();
            match handle.request_with_reply_limit(
                binding,
                Reference::fresh().unwrap(),
                1,
                payload,
                DEADLINE,
                size,
            ) {
                Ok(p) => {
                    pending.push((began, serial, p));
                    sent += 1;
                }
                Err(rpc::Error::Full) => break,
                Err(e) => panic!("request: {e:?}"),
            }
        }
        let mut progressed = false;
        let mut idx = 0;
        while idx < pending.len() {
            if let Some(res) = pending[idx].2.poll().expect("poll") {
                let (began, expected_serial, _) = pending.swap_remove(idx);
                let answer = res.into_result().expect("answer");
                let body = match answer {
                    Answer::Reply(bytes) => bytes,
                    other => panic!("unexpected answer: {other:?}"),
                };
                assert_eq!(body.len(), size);
                let got_serial = u64::from_le_bytes(body[..8].try_into().unwrap());
                assert_eq!(got_serial, expected_serial);
                checksum = checksum.wrapping_add(got_serial);
                lat_ns.push(began.elapsed().as_nanos() as u64);
                done += 1;
                progressed = true;
            } else {
                idx += 1;
            }
        }
        if !progressed {
            thread::park_timeout(Duration::from_micros(200));
        }
    }

    let elapsed_ms = t_start.elapsed().as_secs_f64() * 1000.0;
    lat_ns.sort_unstable();
    let qps = (total_ops as f64) / (elapsed_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_dist_rpc_bench\",\"scenario\":\"{scenario}\",\"ops\":{total_ops},\"elapsed_ms\":{elapsed_ms:.4},\"qps\":{qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{checksum}}}",
        percentile_us(&lat_ns, 50, 100),
        percentile_us(&lat_ns, 99, 100)
    );
}

fn main() {
    if cfg!(debug_assertions) {
        panic!("benchmark requires --release");
    }
    let args: Vec<String> = env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");

    let client_id = identity("client@localhost", 1);
    let server_id = identity("server@localhost", 2);
    let (lease_c, lease_s) = connect_pair(&client_id, &server_id);

    let batch_cfg = BatchConfig::default();
    let client = Endpoint::start_flow(
        client_id,
        vec![lease_c],
        vec![],
        LivenessConfig::default(),
        CreditConfig { frames: 64, bytes: 16 * 1024 * 1024 },
        batch_cfg.clone(),
    )
    .expect("start client endpoint");

    let exports = vec![rpc::ExportSpec {
        name: "echo".into(),
        actor_type: 42,
        version: 1,
        directory: [7; 32],
        handlers: BTreeSet::from([1]),
    }];
    let server = Endpoint::start_flow(
        server_id.clone(),
        vec![lease_s],
        exports,
        LivenessConfig::default(),
        CreditConfig { frames: 64, bytes: 16 * 1024 * 1024 },
        batch_cfg,
    )
    .expect("start server endpoint");

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv_thread = thread::spawn(move || {
        let mut batch = Vec::with_capacity(64);
        while !stop_srv.load(Ordering::Relaxed) {
            batch.clear();
            if server
                .receive_batch_timeout(Duration::from_millis(5), &mut batch, 64)
                .is_err()
            {
                break;
            }
            for mut incoming in batch.drain(..) {
                let mut payload = std::mem::take(&mut incoming.payload);
                loop {
                    match incoming.reply(payload) {
                        Ok(receipt) => {
                            drop(receipt);
                            break;
                        }
                        Err((rpc::Error::Full, retained, bytes)) => {
                            incoming = retained;
                            payload = bytes;
                            thread::yield_now();
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        drop(server);
    });

    let here = thread::current();
    let handle = client
        .handle()
        .with_completion_waker(Arc::new(move || here.unpark()));
    let mut lookup = handle
        .lookup(&server_id.name, "echo", 42, 1, [7; 32], DEADLINE)
        .expect("lookup");
    let binding = match wait_answer(&mut lookup) {
        Answer::Found(b) => b,
        other => panic!("lookup failed: {other:?}"),
    };

    let sync_ops = if quick { 2_000 } else { 10_000 };
    let pipe_ops = if quick { 10_000 } else { 50_000 };
    let pipe4k_ops = if quick { 4_000 } else { 20_000 };
    let pipe1m_ops = if quick { 16 } else { 64 };

    run_scenario("dist_rpc_sync_64b", &handle, &binding, 64, 1, sync_ops);
    run_scenario("dist_rpc_pipe32_64b", &handle, &binding, 64, 32, pipe_ops);
    run_scenario("dist_rpc_pipe32_4k", &handle, &binding, 4096, 32, pipe4k_ops);
    run_scenario("dist_rpc_pipe4_1mb", &handle, &binding, 1024 * 1024, 4, pipe1m_ops);

    stop.store(true, Ordering::Relaxed);
    drop(client);
    let _ = srv_thread.join();
}
