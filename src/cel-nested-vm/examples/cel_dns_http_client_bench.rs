//! DNS (`std::net::resolve`) and HTTP/1.1 client (`http_client` short-conn & keep-alive)
//! benchmark with same-host native Rust baselines (`cel_dns_http_client_bench`).
//!
//! Scenarios:
//!   - `dns_resolve_ip`: 5,000 × `std::net::resolve("127.0.0.1", 8080)` vs native `ToSocketAddrs`
//!   - `dns_resolve_localhost`: 2,000 × `std::net::resolve("localhost", 8080)` vs native `ToSocketAddrs`
//!   - `http_client_short_127`: 500 × short-conn HTTP/1.1 GET (resolve + connect + write + read + close)
//!   - `http_client_keepalive_127`: 2,000 × persistent HTTP/1.1 GET over single DirectTcp connection
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options as FrameOptions;
use cel_nested_vm::scheduled_actor::{Config, Service};
use cel_nested_vm::std_io::Config as IoConfig;
use cel_runtime::Vm;
use celc_mir::sum_layout::Value;


const HTTP_RESP: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nOK";
const HTTP_RESP_CLOSE: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK";

const CEL_BENCH_SOURCE: &str = r#"
actor NetClientBench {
    state {}
    async on ResolveLoop(host: String, port: u64, iters: u64) -> Result<u64, String> {
        i: u64 = 0;
        total: u64 = 0;
        while i < iters {
            addrs = (await std::net::resolve(clone(host), port))?;
            total += len(addrs);
            i += 1;
        }
        return Ok(total);
    }
    async on HttpShortLoop(host: String, port: u64, req: Binary, iters: u64) -> Result<u64, String> {
        i: u64 = 0;
        total: u64 = 0;
        while i < iters {
            addrs = (await std::net::resolve(clone(host), port))?;
            sock = (await std::net::tcp_connect(clone(addrs[0])))?;
            _ = (await std::net::tcp_write(sock, clone(req)))?;
            resp = (await std::net::tcp_read(sock, 4096))?;
            total += len(resp);
            _ = await std::net::tcp_close(sock);
            i += 1;
        }
        return Ok(total);
    }
    async on HttpKeepAliveLoop(host: String, port: u64, req: Binary, iters: u64) -> Result<u64, String> {
        addrs = (await std::net::resolve(clone(host), port))?;
        sock = (await std::net::tcp_connect(clone(addrs[0])))?;
        _ = await std::net::tcp_set_nodelay(sock, true);
        i: u64 = 0;
        total: u64 = 0;
        while i < iters {
            _ = (await std::net::tcp_write(sock, clone(req)))?;
            resp = (await std::net::tcp_read(sock, 4096))?;
            total += len(resp);
            i += 1;
        }
        _ = await std::net::tcp_close(sock);
        return Ok(total);
    }
}
"#;

fn spawn_http1_server(keep_alive: bool) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind http1 server");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let resp = if keep_alive { HTTP_RESP } else { HTTP_RESP_CLOSE };
    let handle = thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(_) => {
                                if stream.write_all(resp).is_err() {
                                    break;
                                }
                                if !keep_alive {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_micros(50));
                }
                Err(_) => break,
            }
        }
    });
    (port, stop, handle)
}

fn run_native_baselines(ip_iters: u64, host_iters: u64, short_iters: u64, ka_iters: u64) {
    // 1. Native DNS IP literal
    let t0 = Instant::now();
    let mut total = 0usize;
    for _ in 0..ip_iters {
        let addrs: Vec<_> = ("127.0.0.1", 8080u16).to_socket_addrs().unwrap().collect();
        total += addrs.len();
    }
    assert_eq!(total as u64, ip_iters);
    let dt = t0.elapsed();
    println!(
        "{{\"engine\":\"rust_native\",\"scenario\":\"dns_resolve_ip\",\"ops\":{ip_iters},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        dt.as_secs_f64() * 1e3,
        ip_iters as f64 / dt.as_secs_f64()
    );

    // 2. Native DNS localhost
    let t0 = Instant::now();
    let mut total = 0usize;
    for _ in 0..host_iters {
        let addrs: Vec<_> = ("localhost", 8080u16).to_socket_addrs().unwrap().collect();
        total += addrs.len();
    }
    assert!(total as u64 >= host_iters);
    let dt = t0.elapsed();
    println!(
        "{{\"engine\":\"rust_native\",\"scenario\":\"dns_resolve_localhost\",\"ops\":{host_iters},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        dt.as_secs_f64() * 1e3,
        host_iters as f64 / dt.as_secs_f64()
    );

    // 3. Native HTTP/1.1 short-conn client
    let (port, stop, srv) = spawn_http1_server(false);
    let req = format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let mut buf = [0u8; 4096];
    let t0 = Instant::now();
    let mut bytes = 0usize;
    for _ in 0..short_iters {
        let addr = ("127.0.0.1", port).to_socket_addrs().unwrap().next().unwrap();
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        let n = s.read(&mut buf).unwrap();
        bytes += n;
    }
    let dt = t0.elapsed();
    stop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(("127.0.0.1", port));
    srv.join().unwrap();
    assert!(bytes > 0);
    println!(
        "{{\"engine\":\"rust_native\",\"scenario\":\"http_client_short_127\",\"ops\":{short_iters},\"elapsed_ms\":{:.2},\"qps\":{:.1}}}",
        dt.as_secs_f64() * 1e3,
        short_iters as f64 / dt.as_secs_f64()
    );

    // 4. Native HTTP/1.1 keep-alive client
    let (port, stop, srv) = spawn_http1_server(true);
    let req =
        format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n");
    let addr = ("127.0.0.1", port).to_socket_addrs().unwrap().next().unwrap();
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_nodelay(true).unwrap();
    let t0 = Instant::now();
    let mut bytes = 0usize;
    for _ in 0..ka_iters {
        s.write_all(req.as_bytes()).unwrap();
        let n = s.read(&mut buf).unwrap();
        bytes += n;
    }
    let dt = t0.elapsed();
    drop(s);
    stop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(("127.0.0.1", port));
    srv.join().unwrap();
    assert!(bytes > 0);
    println!(
        "{{\"engine\":\"rust_native\",\"scenario\":\"http_client_keepalive_127\",\"ops\":{ka_iters},\"elapsed_ms\":{:.2},\"qps\":{:.1}}}",
        dt.as_secs_f64() * 1e3,
        ka_iters as f64 / dt.as_secs_f64()
    );
}

fn call_handler(
    actor: &Arc<cel_nested_vm::scheduled_actor::ScheduledActor>,
    plan: &Arc<cel_nested_vm::async_actor::Plan>,
    name: &str,
    args: Vec<Value>,
) -> Value {
    let h = plan
        .contract()
        .handlers
        .iter()
        .find(|h| h.name == name)
        .unwrap_or_else(|| panic!("missing handler {name}"));
    let shape = h.output.clone().expect("handler output shape");
    let ticket = actor.try_call(h.id, args).expect("try_call");
    let raw = ticket
        .receiver()
        .recv_timeout(Duration::from_secs(60))
        .expect("recv_timeout")
        .expect("handler reply");
    celc_actor::nested_contract::decode_typed(&shape, &raw).expect("decode")
}

fn unwrap_ok_u64(v: Value) -> u64 {
    match v {
        Value::Ok(b) => match *b {
            Value::U64(n) => n,
            other => panic!("expected Ok(u64), got Ok({other:?})"),
        },
        other => panic!("expected Ok(u64), got {other:?}"),
    }
}

fn run_cel_bench(ip_iters: u64, host_iters: u64, short_iters: u64, ka_iters: u64) {
    let parsed = celc_parser::parse(CEL_BENCH_SOURCE).expect("parse");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare");
    let image = Arc::new(CodeImage::new(1, [7; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile"));
    let mut vm = Vm::new(2, 1024).expect("vm");
    let io = IoConfig {
        root: std::env::temp_dir(),
        max_bytes: 1024 * 1024,
        ..Default::default()
    };
    let config = Config {
        frame: FrameOptions::default(),
        ..Default::default()
    };
    let service = Service::attach_local(&vm, config, Arc::clone(&catalog), 64, Some(io))
        .expect("attach_local");
    let plan = Arc::clone(catalog.plans().get("NetClientBench").expect("plan"));
    let actor = service
        .spawn(Arc::clone(&plan), Arc::clone(&image), 64)
        .expect("spawn");

    // 1. Cel DNS IP literal
    let t0 = Instant::now();
    let got = unwrap_ok_u64(call_handler(
        &actor,
        &plan,
        "ResolveLoop",
        vec![
            Value::Text("127.0.0.1".into()),
            Value::U64(8080),
            Value::U64(ip_iters),
        ],
    ));
    let dt = t0.elapsed();
    assert_eq!(got, ip_iters);
    println!(
        "{{\"engine\":\"cel\",\"scenario\":\"dns_resolve_ip\",\"ops\":{ip_iters},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        dt.as_secs_f64() * 1e3,
        ip_iters as f64 / dt.as_secs_f64()
    );

    // 2. Cel DNS localhost
    let t0 = Instant::now();
    let got = unwrap_ok_u64(call_handler(
        &actor,
        &plan,
        "ResolveLoop",
        vec![
            Value::Text("localhost".into()),
            Value::U64(8080),
            Value::U64(host_iters),
        ],
    ));
    let dt = t0.elapsed();
    assert!(got >= host_iters);
    println!(
        "{{\"engine\":\"cel\",\"scenario\":\"dns_resolve_localhost\",\"ops\":{host_iters},\"elapsed_ms\":{:.2},\"ops_per_s\":{:.1}}}",
        dt.as_secs_f64() * 1e3,
        host_iters as f64 / dt.as_secs_f64()
    );

    // 3. Cel HTTP/1.1 short-conn client
    let (port, stop, srv) = spawn_http1_server(false);
    let req = format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let t0 = Instant::now();
    let got = unwrap_ok_u64(call_handler(
        &actor,
        &plan,
        "HttpShortLoop",
        vec![
            Value::Text("127.0.0.1".into()),
            Value::U64(port as u64),
            Value::Bytes(req.into_bytes().into()),
            Value::U64(short_iters),
        ],
    ));
    let dt = t0.elapsed();
    stop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(("127.0.0.1", port));
    srv.join().unwrap();
    assert!(got > 0);
    println!(
        "{{\"engine\":\"cel\",\"scenario\":\"http_client_short_127\",\"ops\":{short_iters},\"elapsed_ms\":{:.2},\"qps\":{:.1}}}",
        dt.as_secs_f64() * 1e3,
        short_iters as f64 / dt.as_secs_f64()
    );

    // 4. Cel HTTP/1.1 keep-alive client
    let (port, stop, srv) = spawn_http1_server(true);
    let req =
        format!("GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\n\r\n");
    let t0 = Instant::now();
    let got = unwrap_ok_u64(call_handler(
        &actor,
        &plan,
        "HttpKeepAliveLoop",
        vec![
            Value::Text("127.0.0.1".into()),
            Value::U64(port as u64),
            Value::Bytes(req.into_bytes().into()),
            Value::U64(ka_iters),
        ],
    ));
    let dt = t0.elapsed();
    stop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(("127.0.0.1", port));
    srv.join().unwrap();
    assert!(got > 0);
    println!(
        "{{\"engine\":\"cel\",\"scenario\":\"http_client_keepalive_127\",\"ops\":{ka_iters},\"elapsed_ms\":{:.2},\"qps\":{:.1}}}",
        dt.as_secs_f64() * 1e3,
        ka_iters as f64 / dt.as_secs_f64()
    );

    drop(service);
    vm.shutdown();
}

fn main() {
    let ip_iters = 5_000;
    let host_iters = 2_000;
    let short_iters = 500;
    let ka_iters = 2_000;
    run_native_baselines(ip_iters, host_iters, short_iters, ka_iters);
    run_cel_bench(ip_iters, host_iters, short_iters, ka_iters);
}
