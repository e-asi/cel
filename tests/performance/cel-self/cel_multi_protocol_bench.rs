//! Multi-protocol end-to-end benchmark (`cel_multi_protocol_bench`).
//!
//! Measures real Cel actor performance across all 6 network protocols under both
//! high concurrency / small payloads and 1 MiB large payloads, alongside same-host
//! native Rust baselines for direct comparison:
//!   1. Plain TCP (1 MiB large payload throughput via DirectPoller)
//!   2. DirectTls / HTTPS/1.1 (16-conn small keep-alive QPS + 1 MiB throughput)
//!   3. HTTP/2 (multiplexed streams QPS + 1 MiB body throughput)
//!   4. HTTP/3 / QUIC (multiplexed streams QPS + 1 MiB body throughput)
//!   5. WebSocket ws:// (64 B echo QPS + 1 MiB binary frame throughput) + native Rust baseline
//!   6. UDP (64 B ping-pong PPS + 8 KiB throughput) + native Rust baseline
use std::{
    path::Path,
    time::{Duration, Instant},
};

use cel_eval::{evaluate_with_runtime, Mode, Options, Runtime};
use cel_nested_vm::std_io::Config as IoConfig;
use celc_mir::sum_layout::Value;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

fn run_cel(source: &str, max_bytes: usize) -> (Duration, Value) {
    let tls_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/http-service/tls");
    let io = IoConfig {
        root: tls_dir,
        max_bytes,
        ..Default::default()
    };
    let runtime = Runtime {
        io: Some(io),
        ..Default::default()
    };
    let options = Options {
        deadline: Some(Instant::now() + Duration::from_secs(60)),
        max_memory_bytes: 512 * 1024 * 1024,
        ..Default::default()
    };
    let t0 = Instant::now();
    let exec = evaluate_with_runtime(source, Mode::Program, options, runtime)
        .unwrap_or_else(|errs| panic!("Cel compile/eval failed: {errs:?}"));
    let elapsed = t0.elapsed();
    assert_eq!(exec.outcome.error, None, "Cel runtime error: {:?}", exec.outcome);
    let reply = exec.outcome.reply.expect("missing Cel return value");
    (elapsed, reply)
}

fn expect_ok_u64(val: Value) -> Option<u64> {
    match val {
        Value::Ok(inner) => match *inner {
            Value::U64(n) => Some(n),
            other => { eprintln!("WARN: expected Ok(u64), got Ok({other:?})"); None }
        },
        other => { eprintln!("WARN: expected Ok(u64), got {other:?}"); None }
    }
}

fn bench_cel_tcp_1mb() {
    let source = include_str!("multi_protocol/tcp_1mb.cer");
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 64.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"tcp_plain\",\"scenario\":\"1mb_x64\",\"mb\":64,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_tls_small_16conn() {
    let source = include_str!("multi_protocol/tls_small_16conn.cer");
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 1600.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"tls_direct\",\"scenario\":\"16conn_1600req\",\"ops\":1600,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );
}

fn bench_cel_tls_1mb() {
    let source = include_str!("multi_protocol/tls_1mb.cer");
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 32.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"tls_direct\",\"scenario\":\"1mb_x32\",\"mb\":32,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_http2() {
    let source = include_str!("multi_protocol/http2_small.cer");
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 500.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"http2\",\"scenario\":\"get_1conn_500req\",\"ops\":500,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );

    let source_1mb = include_str!("multi_protocol/http2_1mb.cer");
    let (_, val) = run_cel(source_1mb, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 32.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"http2\",\"scenario\":\"post_1mb_x32\",\"mb\":32,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_http3() {
    let source = include_str!("multi_protocol/http3_small.cer");
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 300.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"http3_quic\",\"scenario\":\"get_1conn_300req\",\"ops\":300,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );

    let source_1mb = include_str!("multi_protocol/http3_1mb.cer");
    let (_, val) = run_cel(source_1mb, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 16.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"http3_quic\",\"scenario\":\"post_1mb_x16\",\"mb\":16,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_ws() {
    let source = include_str!("multi_protocol/ws_64b.cer");
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 1000.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"ws_cel\",\"scenario\":\"echo_64b_x1000\",\"ops\":1000,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );

    let source_1mb = include_str!("multi_protocol/ws_1mb.cer");
    let (_, val) = run_cel(source_1mb, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 32.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"ws_cel\",\"scenario\":\"send_1mb_x32\",\"mb\":32,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_udp() {
    let source = include_str!("multi_protocol/udp_64b.cer");
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 2000.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"udp_cel\",\"scenario\":\"pingpong_64b_x2000\",\"ops\":2000,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );

    let source_8k = include_str!("multi_protocol/udp_8k.cer");
    let (_, val) = run_cel(source_8k, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = (2000.0 * 16384.0 / (1024.0 * 1024.0)) / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"udp_cel\",\"scenario\":\"pingpong_8kb_x2000\",\"mb\":31.25,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_rust_baselines() {
    use futures_util::{SinkExt, StreamExt};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use tokio_tungstenite::tungstenite::Message;

    // 1. Native Rust TCP 1 MiB x 64
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_nodelay(true).unwrap();
            let mut buf = vec![0u8; 65536];
            let mut total = 0usize;
            while total < 64 * 1048576 {
                let n = s.read(&mut buf).unwrap();
                if n == 0 { break; }
                total += n;
            }
            s.write_all(b"OK").unwrap();
        });
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_nodelay(true).unwrap();
        let payload = vec![65u8; 1048576];
        let t0 = Instant::now();
        for _ in 0..64 {
            c.write_all(&payload).unwrap();
        }
        let mut ack = [0u8; 2];
        c.read_exact(&mut ack).unwrap();
        let dt = t0.elapsed();
        srv.join().unwrap();
        let ms = dt.as_secs_f64() * 1e3;
        let mb_s = 64.0 / dt.as_secs_f64();
        println!(
            "{{\"proto\":\"tcp_rust_native\",\"scenario\":\"1mb_x64\",\"mb\":64,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
        );
    }

    // 2. Native Rust UDP 64 B x 2000 & 8 KiB x 2000
    for (label, sz) in [("pingpong_64b_x2000", 64usize), ("pingpong_8kb_x2000", 8192usize)] {
        let srv_s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let srv_addr = srv_s.local_addr().unwrap();
        let cli_s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let srv = std::thread::spawn(move || {
            let mut buf = vec![0u8; 16384];
            for _ in 0..2000 {
                let (n, from) = srv_s.recv_from(&mut buf).unwrap();
                srv_s.send_to(&buf[..n], from).unwrap();
            }
        });
        let payload = vec![71u8; sz];
        let mut buf = vec![0u8; 16384];
        let t0 = Instant::now();
        for _ in 0..2000 {
            cli_s.send_to(&payload, srv_addr).unwrap();
            let (n, _) = cli_s.recv_from(&mut buf).unwrap();
            assert_eq!(n, sz);
        }
        let dt = t0.elapsed();
        srv.join().unwrap();
        let ms = dt.as_secs_f64() * 1e3;
        if sz == 64 {
            let qps = 2000.0 / dt.as_secs_f64();
            println!(
                "{{\"proto\":\"udp_rust_native\",\"scenario\":\"{label}\",\"ops\":2000,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
            );
        } else {
            let mb_s = (2000.0 * (sz * 2) as f64 / (1024.0 * 1024.0)) / dt.as_secs_f64();
            println!(
                "{{\"proto\":\"udp_rust_native\",\"scenario\":\"{label}\",\"mb\":31.25,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
            );
        }
    }

    // 3. Native Rust WebSocket (tokio-tungstenite) 64 B x 1000 & 1 MiB x 32
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        // 64 B echo x 1000
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tcp.set_nodelay(true).unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            for _ in 0..1000 {
                let msg = ws.next().await.unwrap().unwrap();
                ws.send(msg).await.unwrap();
            }
        });
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let (mut ws, _) = tokio_tungstenite::client_async(format!("ws://{addr}/echo"), tcp)
            .await
            .unwrap();
        let payload = vec![69u8; 64];
        let t0 = Instant::now();
        for _ in 0..1000 {
            ws.send(Message::Binary(payload.clone().into())).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            assert_eq!(msg.into_data().len(), 64);
        }
        let dt = t0.elapsed();
        srv.await.unwrap();
        let ms = dt.as_secs_f64() * 1e3;
        let qps = 1000.0 / dt.as_secs_f64();
        println!(
            "{{\"proto\":\"ws_rust_native\",\"scenario\":\"echo_64b_x1000\",\"ops\":1000,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
        );

        // 1 MiB x 32
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tcp.set_nodelay(true).unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let mut total = 0usize;
            for _ in 0..32 {
                let msg = ws.next().await.unwrap().unwrap();
                total += msg.into_data().len();
            }
            assert_eq!(total, 32 * 1048576);
            ws.send(Message::Binary(b"OK".to_vec().into())).await.unwrap();
        });
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let (mut ws, _) = tokio_tungstenite::client_async(format!("ws://{addr}/up"), tcp)
            .await
            .unwrap();
        let payload = vec![70u8; 1048576];
        let t0 = Instant::now();
        for _ in 0..32 {
            ws.send(Message::Binary(payload.clone().into())).await.unwrap();
        }
        let ack = ws.next().await.unwrap().unwrap();
        assert_eq!(ack.into_data().len(), 2);
        let dt = t0.elapsed();
        srv.await.unwrap();
        let ms = dt.as_secs_f64() * 1e3;
        let mb_s = 32.0 / dt.as_secs_f64();
        println!(
            "{{\"proto\":\"ws_rust_native\",\"scenario\":\"send_1mb_x32\",\"mb\":32,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
        );
    });
}

fn main() {
    bench_rust_baselines();
    bench_cel_tcp_1mb();
    bench_cel_tls_small_16conn();
    bench_cel_tls_1mb();
    bench_cel_http2();
    bench_cel_http3();
    bench_cel_ws();
    bench_cel_udp();
}
