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
    let source = r#"
actor TcpSink {
    async on Serve(listener: u64, rounds: u64, chunk_size: u64) -> Result<u64, String> {
        sock = (await std::net::tcp_accept(listener))?;
        _ = await std::net::tcp_set_nodelay(sock, true);
        total: u64 = 0;
        target: u64 = rounds * chunk_size;
        while total < target {
            data = (await std::net::tcp_read(sock, 65536))?;
            n = len(data);
            if n == 0 -> begin break; end end
            total += n;
        }
        _ = await std::net::tcp_write(sock, <<"OK">>);
        _ = await std::net::tcp_close(sock);
        return Ok(total);
    }
}
async fn main() -> Result<u64, String> {
    listener = (await std::net::tcp_listen("127.0.0.1:0"))?;
    addr = (await std::net::tcp_local_addr(listener))?;
    rounds: u64 = 64;
    chunk_size: u64 = 1048576;
    sink = await spawn(TcpSink);
    pending = await request(sink, TcpSink::Serve(listener, rounds, chunk_size));
    client = (await std::net::tcp_connect(addr))?;
    _ = await std::net::tcp_set_nodelay(client, true);
    payload = <<65>>;
    while len(payload) < chunk_size {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < rounds {
        _ = (await std::net::tcp_write(client, clone(payload)))?;
        i += 1;
    }
    ack = (await std::net::tcp_read_exact(client, 2))?;
    assert(len(ack) == 2);
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = await std::net::tcp_close(client);
    res = (await receive(pending, TcpSink::Serve, 10000))?;
    case res of
        Some(Ok(got)) -> begin assert(got == rounds * chunk_size); end;
        _ -> begin return Err("sink mismatch"); end
    end
    _ = await std::net::tcp_close(listener);
    await stop(sink, TcpSink);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 64.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"tcp_plain\",\"scenario\":\"1mb_x64\",\"mb\":64,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_tls_small_16conn() {
    let source = r#"
actor TlsWorker {
    async on Serve(sock: u64, reqs: u64) -> Result<u64, String> {
        _ = await std::net::tcp_set_nodelay(sock, true);
        resp = <<"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\npong">>;
        i: u64 = 0;
        while i < reqs {
            data = (await std::net::tcp_read(sock, 256))?;
            if len(data) == 0 -> begin break; end end
            _ = (await std::net::tcp_write(sock, clone(resp)))?;
            i += 1;
        }
        _ = await std::net::tcp_close(sock);
        return Ok(i);
    }
}
actor TlsAcceptLoop {
    async on Run(listener: u64, conns: u64, reqs: u64) -> Result<u64, String> {
        i: u64 = 0;
        while i < conns {
            sock = (await std::net::tcp_accept(listener))?;
            w = await spawn(TlsWorker);
            _ = await controlling_process(w, TlsWorker, sock);
            send(w, TlsWorker::Serve(sock, reqs));
            i += 1;
        }
        return Ok(conns);
    }
}
actor TlsClient {
    async on Run(addr: String, ca: String, reqs: u64) -> Result<u64, String> {
        sock = (await std::net::tls_connect_with_ca(addr, "localhost", ca))?;
        _ = await std::net::tcp_set_nodelay(sock, true);
        req = <<"GET /ping HTTP/1.1\r\nHost: localhost\r\n\r\n">>;
        i: u64 = 0;
        while i < reqs {
            _ = (await std::net::tcp_write(sock, clone(req)))?;
            reply = (await std::net::tcp_read(sock, 256))?;
            assert(len(reply) > 0);
            i += 1;
        }
        _ = await std::net::tcp_close(sock);
        return Ok(i);
    }
}
async fn main() -> Result<u64, String> {
    cert = std::fs::read_text("cert.pem", 65536)?;
    key = std::fs::read_text("key.pem", 65536)?;
    ca = std::fs::read_text("ca.pem", 65536)?;
    listener = (await std::net::tls_listen("127.0.0.1:0", cert, key))?;
    addr = (await std::net::tcp_local_addr(listener))?;
    conns: u64 = 16;
    reqs: u64 = 100;
    acceptor = await spawn(TlsAcceptLoop);
    _ = await controlling_process(acceptor, TlsAcceptLoop, listener);
    p_acc = await request(acceptor, TlsAcceptLoop::Run(listener, conns, reqs));
    t0 = std::time::monotonic_ns();
    clients: Vec<u64> = vec_new();
    // Spawn 16 concurrent TLS clients
    c0 = await spawn(TlsClient); r0 = await request(c0, TlsClient::Run(clone(addr), clone(ca), reqs));
    c1 = await spawn(TlsClient); r1 = await request(c1, TlsClient::Run(clone(addr), clone(ca), reqs));
    c2 = await spawn(TlsClient); r2 = await request(c2, TlsClient::Run(clone(addr), clone(ca), reqs));
    c3 = await spawn(TlsClient); r3 = await request(c3, TlsClient::Run(clone(addr), clone(ca), reqs));
    c4 = await spawn(TlsClient); r4 = await request(c4, TlsClient::Run(clone(addr), clone(ca), reqs));
    c5 = await spawn(TlsClient); r5 = await request(c5, TlsClient::Run(clone(addr), clone(ca), reqs));
    c6 = await spawn(TlsClient); r6 = await request(c6, TlsClient::Run(clone(addr), clone(ca), reqs));
    c7 = await spawn(TlsClient); r7 = await request(c7, TlsClient::Run(clone(addr), clone(ca), reqs));
    c8 = await spawn(TlsClient); r8 = await request(c8, TlsClient::Run(clone(addr), clone(ca), reqs));
    c9 = await spawn(TlsClient); r9 = await request(c9, TlsClient::Run(clone(addr), clone(ca), reqs));
    c10 = await spawn(TlsClient); r10 = await request(c10, TlsClient::Run(clone(addr), clone(ca), reqs));
    c11 = await spawn(TlsClient); r11 = await request(c11, TlsClient::Run(clone(addr), clone(ca), reqs));
    c12 = await spawn(TlsClient); r12 = await request(c12, TlsClient::Run(clone(addr), clone(ca), reqs));
    c13 = await spawn(TlsClient); r13 = await request(c13, TlsClient::Run(clone(addr), clone(ca), reqs));
    c14 = await spawn(TlsClient); r14 = await request(c14, TlsClient::Run(clone(addr), clone(ca), reqs));
    c15 = await spawn(TlsClient); r15 = await request(c15, TlsClient::Run(clone(addr), clone(ca), reqs));
    _ = (await receive(r0, TlsClient::Run, 10000))?;
    _ = (await receive(r1, TlsClient::Run, 10000))?;
    _ = (await receive(r2, TlsClient::Run, 10000))?;
    _ = (await receive(r3, TlsClient::Run, 10000))?;
    _ = (await receive(r4, TlsClient::Run, 10000))?;
    _ = (await receive(r5, TlsClient::Run, 10000))?;
    _ = (await receive(r6, TlsClient::Run, 10000))?;
    _ = (await receive(r7, TlsClient::Run, 10000))?;
    _ = (await receive(r8, TlsClient::Run, 10000))?;
    _ = (await receive(r9, TlsClient::Run, 10000))?;
    _ = (await receive(r10, TlsClient::Run, 10000))?;
    _ = (await receive(r11, TlsClient::Run, 10000))?;
    _ = (await receive(r12, TlsClient::Run, 10000))?;
    _ = (await receive(r13, TlsClient::Run, 10000))?;
    _ = (await receive(r14, TlsClient::Run, 10000))?;
    _ = (await receive(r15, TlsClient::Run, 10000))?;
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = (await receive(p_acc, TlsAcceptLoop::Run, 10000))?;
    _ = await std::net::tcp_close(listener);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 1600.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"tls_direct\",\"scenario\":\"16conn_1600req\",\"ops\":1600,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );
}

fn bench_cel_tls_1mb() {
    let source = r#"
actor TlsSink {
    async on Serve(listener: u64, rounds: u64, chunk_size: u64) -> Result<u64, String> {
        sock = (await std::net::tcp_accept(listener))?;
        _ = await std::net::tcp_set_nodelay(sock, true);
        total: u64 = 0;
        target: u64 = rounds * chunk_size;
        while total < target {
            data = (await std::net::tcp_read(sock, 65536))?;
            n = len(data);
            if n == 0 -> begin break; end end
            total += n;
        }
        _ = await std::net::tcp_write(sock, <<"OK">>);
        _ = await std::net::tcp_close(sock);
        return Ok(total);
    }
}
async fn main() -> Result<u64, String> {
    cert = std::fs::read_text("cert.pem", 65536)?;
    key = std::fs::read_text("key.pem", 65536)?;
    ca = std::fs::read_text("ca.pem", 65536)?;
    listener = (await std::net::tls_listen("127.0.0.1:0", cert, key))?;
    addr = (await std::net::tcp_local_addr(listener))?;
    rounds: u64 = 32;
    chunk_size: u64 = 1048576;
    sink = await spawn(TlsSink);
    _ = await controlling_process(sink, TlsSink, listener);
    pending = await request(sink, TlsSink::Serve(listener, rounds, chunk_size));
    client = (await std::net::tls_connect_with_ca(addr, "localhost", ca))?;
    _ = await std::net::tcp_set_nodelay(client, true);
    payload = <<66>>;
    while len(payload) < chunk_size {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < rounds {
        _ = (await std::net::tcp_write(client, clone(payload)))?;
        i += 1;
    }
    ack = (await std::net::tcp_read_exact(client, 2))?;
    assert(len(ack) == 2);
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = await std::net::tcp_close(client);
    res = (await receive(pending, TlsSink::Serve, 10000))?;
    case res of
        Some(Ok(got)) -> begin assert(got == rounds * chunk_size); end;
        _ -> begin return Err("tls sink mismatch"); end
    end
    _ = await std::net::tcp_close(listener);
    await stop(sink, TlsSink);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 32.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"tls_direct\",\"scenario\":\"1mb_x32\",\"mb\":32,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_http2() {
    let source = r#"
import std_http2;
actor H2Server {
    async on Serve(listener: u64, count: u64) -> Result<u64, String> {
        session = std_http2:accept_timeout(listener, 5000)?;
        i: u64 = 0;
        while i < count {
            stream = std_http2:accept_request_timeout(session, 5000)?;
            req = std_http2:read_request(stream)?;
            headers: Vec<Binary> = vec_new();
            _ = std_http2:respond_timeout(stream, 200, headers, clone(req[2]), 5000)?;
            i += 1;
        }
        _ = std_http2:close(session)?;
        return Ok(i);
    }
}
async fn main() -> Result<u64, String> {
    listener = std_http2:listen("127.0.0.1:0", "", "")?;
    addr = std_http2:local_addr(listener)?;
    count: u64 = 500;
    srv = await spawn(H2Server);
    pending = await request(srv, H2Server::Serve(listener, count));
    client = std_http2:connect_timeout(addr, "", "", 5000)?;
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < count {
        fields: Vec<Binary> = vec_new();
        reply = std_http2:send_request(client, "GET", "http://localhost/ping", fields, <<>>)?;
        assert(len(reply) >= 2);
        i += 1;
    }
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = std_http2:close(client)?;
    _ = (await receive(pending, H2Server::Serve, 10000))?;
    _ = std_http2:close(listener)?;
    await stop(srv, H2Server);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 500.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"http2\",\"scenario\":\"get_1conn_500req\",\"ops\":500,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );

    let source_1mb = r#"
import std_http2;
actor H2BigServer {
    async on Serve(listener: u64, count: u64) -> Result<u64, String> {
        session = std_http2:accept_timeout(listener, 5000)?;
        total: u64 = 0;
        i: u64 = 0;
        while i < count {
            stream = std_http2:accept_request_timeout(session, 5000)?;
            req = std_http2:read_request(stream)?;
            total += len(req[2]);
            headers: Vec<Binary> = vec_new();
            _ = std_http2:respond_timeout(stream, 200, headers, <<"ok">>, 5000)?;
            i += 1;
        }
        _ = std_http2:close(session)?;
        return Ok(total);
    }
}
async fn main() -> Result<u64, String> {
    listener = std_http2:listen("127.0.0.1:0", "", "")?;
    addr = std_http2:local_addr(listener)?;
    count: u64 = 32;
    chunk: u64 = 1048576;
    srv = await spawn(H2BigServer);
    pending = await request(srv, H2BigServer::Serve(listener, count));
    client = std_http2:connect_timeout(addr, "", "", 5000)?;
    payload = <<67>>;
    while len(payload) < chunk {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < count {
        fields: Vec<Binary> = vec_new();
        case std_http2:send_request(client, "POST", "http://localhost/up", fields, clone(payload)) of
            Ok(reply) -> begin assert(len(reply) >= 2); end;
            Err(ce) -> begin
                sres = (await receive(pending, H2BigServer::Serve, 2000))?;
                case sres of
                    Some(Err(se)) -> begin return Err(se); end;
                    Some(Ok(_)) -> begin return Err(ce); end;
                    None -> begin return Err(ce); end
                end
            end
        end
        i += 1;
    }
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = std_http2:close(client)?;
    res = (await receive(pending, H2BigServer::Serve, 10000))?;
    case res of
        Some(Ok(got)) -> begin assert(got == count * chunk); end;
        _ -> begin return Err("h2 1mb mismatch"); end
    end
    _ = std_http2:close(listener)?;
    await stop(srv, H2BigServer);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source_1mb, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 32.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"http2\",\"scenario\":\"post_1mb_x32\",\"mb\":32,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_http3() {
    let source = r#"
actor H3Server {
    async on Serve(listener: u64, count: u64) -> Result<u64, String> {
        session = std_http3:accept_timeout(listener, 5000)?;
        i: u64 = 0;
        while i < count {
            req_id = std_http3:accept_request_timeout(session, 5000)?;
            msg: Vec<Binary> = std_http3:read_request(req_id)?;
            fields: Vec<Binary> = vec_new();
            std_http3:respond(req_id, 200, fields, clone(msg[2]))?;
            i += 1;
        }
        return Ok(i);
    }
}
async fn main() -> Result<u64, String> {
    cert = std::fs::read_text("cert.pem", 65536)?;
    key = std::fs::read_text("key.pem", 65536)?;
    ca = std::fs::read_text("ca.pem", 65536)?;
    listener = std_http3:listen("127.0.0.1:0", cert, key)?;
    addr = std_http3:local_addr(listener)?;
    count: u64 = 300;
    srv = await spawn(H3Server);
    pending = await request(srv, H3Server::Serve(listener, count));
    client = std_http3:connect_timeout(addr, "localhost", ca, 5000)?;
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < count {
        fields: Vec<Binary> = vec_new();
        reply: Vec<Binary> = std_http3:send_request_timeout(client, "GET", "https://localhost/ping", fields, <<>>, 5000)?;
        assert(len(reply) >= 2);
        i += 1;
    }
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = std_http3:close(client)?;
    _ = (await receive(pending, H3Server::Serve, 10000))?;
    _ = std_http3:close(listener)?;
    await stop(srv, H3Server);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 300.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"http3_quic\",\"scenario\":\"get_1conn_300req\",\"ops\":300,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );

    let source_1mb = r#"
actor H3BigServer {
    async on Serve(listener: u64, count: u64) -> Result<u64, String> {
        session = std_http3:accept_timeout(listener, 5000)?;
        total: u64 = 0;
        i: u64 = 0;
        while i < count {
            req_id = std_http3:accept_request_timeout(session, 5000)?;
            msg: Vec<Binary> = std_http3:read_request(req_id)?;
            total += len(msg[2]);
            fields: Vec<Binary> = vec_new();
            std_http3:respond(req_id, 200, fields, <<"ok">>)?;
            i += 1;
        }
        return Ok(total);
    }
}
async fn main() -> Result<u64, String> {
    cert = std::fs::read_text("cert.pem", 65536)?;
    key = std::fs::read_text("key.pem", 65536)?;
    ca = std::fs::read_text("ca.pem", 65536)?;
    listener = std_http3:listen("127.0.0.1:0", cert, key)?;
    addr = std_http3:local_addr(listener)?;
    count: u64 = 16;
    chunk: u64 = 1048576;
    srv = await spawn(H3BigServer);
    pending = await request(srv, H3BigServer::Serve(listener, count));
    client = std_http3:connect_timeout(addr, "localhost", ca, 5000)?;
    payload = <<68>>;
    while len(payload) < chunk {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < count {
        fields: Vec<Binary> = vec_new();
        reply: Vec<Binary> = std_http3:send_request_timeout(client, "POST", "https://localhost/up", fields, clone(payload), 10000)?;
        assert(len(reply) >= 2);
        i += 1;
    }
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = std_http3:close(client)?;
    res = (await receive(pending, H3BigServer::Serve, 10000))?;
    case res of
        Some(Ok(got)) -> begin assert(got == count * chunk); end;
        _ -> begin return Err("h3 1mb mismatch"); end
    end
    _ = std_http3:close(listener)?;
    await stop(srv, H3BigServer);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source_1mb, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 16.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"http3_quic\",\"scenario\":\"post_1mb_x16\",\"mb\":16,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_ws() {
    let source = r#"
import std_ws;
actor WsEcho {
    async on Serve(listener: u64, count: u64) -> Result<u64, String> {
        session = std_ws:accept_timeout(listener, 5000)?;
        i: u64 = 0;
        while i < count {
            frame = std_ws:recv(session)?;
            std_ws:send_message(session, 2, frame[1])?;
            i += 1;
        }
        _ = std_ws:close(session)?;
        return Ok(i);
    }
}
async fn main() -> Result<u64, String> {
    listener = std_ws:listen_timeout("127.0.0.1:0", "", "", 5000)?;
    addr = std_ws:local_addr(listener)?;
    count: u64 = 1000;
    srv = await spawn(WsEcho);
    pending = await request(srv, WsEcho::Serve(listener, count));
    client = std_ws:connect_timeout(addr, "ws://localhost/echo", "", 5000)?;
    payload = <<69>>;
    while len(payload) < 64 {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < count {
        std_ws:send_message(client, 2, clone(payload))?;
        reply = std_ws:recv(client)?;
        assert(len(reply[1]) == 64);
        i += 1;
    }
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = std_ws:close(client)?;
    _ = (await receive(pending, WsEcho::Serve, 10000))?;
    _ = std_ws:close(listener)?;
    await stop(srv, WsEcho);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 1000.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"ws_cel\",\"scenario\":\"echo_64b_x1000\",\"ops\":1000,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );

    let source_1mb = r#"
import std_ws;
actor WsBigSink {
    async on Serve(listener: u64, count: u64) -> Result<u64, String> {
        session = std_ws:accept_timeout(listener, 5000)?;
        total: u64 = 0;
        i: u64 = 0;
        while i < count {
            frame = std_ws:recv(session)?;
            total += len(frame[1]);
            i += 1;
        }
        std_ws:send_message(session, 2, <<"OK">>)?;
        _ = std_ws:close(session)?;
        return Ok(total);
    }
}
async fn main() -> Result<u64, String> {
    listener = std_ws:listen_timeout("127.0.0.1:0", "", "", 5000)?;
    addr = std_ws:local_addr(listener)?;
    count: u64 = 32;
    chunk: u64 = 1048576;
    srv = await spawn(WsBigSink);
    pending = await request(srv, WsBigSink::Serve(listener, count));
    client = std_ws:connect_timeout(addr, "ws://localhost/up", "", 5000)?;
    payload = <<70>>;
    while len(payload) < chunk {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < count {
        std_ws:send_message(client, 2, clone(payload))?;
        i += 1;
    }
    ack = std_ws:recv(client)?;
    assert(len(ack[1]) == 2);
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = std_ws:close(client)?;
    res = (await receive(pending, WsBigSink::Serve, 10000))?;
    case res of
        Some(Ok(got)) -> begin assert(got == count * chunk); end;
        _ -> begin return Err("ws 1mb mismatch"); end
    end
    _ = std_ws:close(listener)?;
    await stop(srv, WsBigSink);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source_1mb, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let mb_s = 32.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"ws_cel\",\"scenario\":\"send_1mb_x32\",\"mb\":32,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

fn bench_cel_udp() {
    let source = r#"
actor UdpEcho {
    async on Serve(sock: u64, count: u64) -> Result<u64, String> {
        i: u64 = 0;
        while i < count {
            {from_ip, from_port, data} = (await std::udp::recv(sock, 16384))?;
            _ = (await std::udp::send(sock, from_ip, from_port, data))?;
            i += 1;
        }
        return Ok(i);
    }
}
async fn main() -> Result<u64, String> {
    srv_sock = (await std::udp::open(0, "127.0.0.1"))?;
    {srv_ip, srv_port} = (await std::udp::local_addr(srv_sock))?;
    cli_sock = (await std::udp::open(0, "127.0.0.1"))?;
    count: u64 = 2000;
    srv = await spawn(UdpEcho);
    pending = await request(srv, UdpEcho::Serve(srv_sock, count));
    payload = <<71>>;
    while len(payload) < 64 {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < count {
        _ = (await std::udp::send(cli_sock, clone(srv_ip), srv_port, clone(payload)))?;
        {_, _, data} = (await std::udp::recv(cli_sock, 16384))?;
        assert(len(data) == 64);
        i += 1;
    }
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = (await receive(pending, UdpEcho::Serve, 10000))?;
    _ = await std::udp::close(cli_sock);
    _ = await std::udp::close(srv_sock);
    await stop(srv, UdpEcho);
    return Ok(elapsed_ns);
}
"#;
    let (_, val) = run_cel(source, 4 * 1024 * 1024);
    let Some(ns) = expect_ok_u64(val) else { return; };
    let ms = ns as f64 / 1e6;
    let qps = 2000.0 / (ns as f64 / 1e9);
    println!(
        "{{\"proto\":\"udp_cel\",\"scenario\":\"pingpong_64b_x2000\",\"ops\":2000,\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
    );

    let source_8k = r#"
actor UdpEcho8k {
    async on Serve(sock: u64, count: u64) -> Result<u64, String> {
        i: u64 = 0;
        while i < count {
            {from_ip, from_port, data} = (await std::udp::recv(sock, 16384))?;
            _ = (await std::udp::send(sock, from_ip, from_port, data))?;
            i += 1;
        }
        return Ok(i);
    }
}
async fn main() -> Result<u64, String> {
    srv_sock = (await std::udp::open(0, "127.0.0.1"))?;
    {srv_ip, srv_port} = (await std::udp::local_addr(srv_sock))?;
    cli_sock = (await std::udp::open(0, "127.0.0.1"))?;
    count: u64 = 2000;
    srv = await spawn(UdpEcho8k);
    pending = await request(srv, UdpEcho8k::Serve(srv_sock, count));
    payload = <<72>>;
    while len(payload) < 8192 {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    t0 = std::time::monotonic_ns();
    i: u64 = 0;
    while i < count {
        _ = (await std::udp::send(cli_sock, clone(srv_ip), srv_port, clone(payload)))?;
        {_, _, data} = (await std::udp::recv(cli_sock, 16384))?;
        assert(len(data) == 8192);
        i += 1;
    }
    elapsed_ns = std::time::monotonic_ns() - t0;
    _ = (await receive(pending, UdpEcho8k::Serve, 10000))?;
    _ = await std::udp::close(cli_sock);
    _ = await std::udp::close(srv_sock);
    await stop(srv, UdpEcho8k);
    return Ok(elapsed_ns);
}
"#;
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
