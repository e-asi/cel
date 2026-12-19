//! Cel-only steady-state HTTP/1.1 loopback QPS benchmark (`cel_http_qps_bench`).
//!
//! Runs a Cel HTTP/1.1 responder actor + Cel client actors over loopback TCP:
//!   - `http_keepalive_1conn`: single keep-alive connection steady-state QPS + per-request P50/P99
//!   - `http_keepalive_32conn`: 32 concurrent keep-alive connections steady-state QPS + per-request P50/P99
//!   - `http_short_conn`: connect + GET /ping + 200 OK + close QPS + per-request P50/P99
use std::{
    env,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Barrier},
    thread,
    time::{Duration, Instant},
};

use cel_code_lifetime::CodeImage;
use cel_nested_vm::local_actor::Catalog;
use cel_nested_vm::owned_async::Options as FrameOptions;
use cel_nested_vm::scheduled_actor::{Config, Service};
use cel_runtime::Vm;
use celc_mir::sum_layout::Value;

#[global_allocator]
static ALLOCATOR: cel_allocator::RuntimeAllocator = cel_allocator::RuntimeAllocator;

const EXPECTED_KA_RESP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\npong";
const EXPECTED_CLOSE_RESP: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong";

const HTTP_BENCH_SOURCE: &str = r#"
actor HttpConn {
    state {}
    async on Serve(sock: u64, keepalive: u64) {
        _ = await std::net::tcp_set_nodelay(sock, true);
        resp = <<"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\npong">>;
        resp_close = <<"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong">>;
        while true {
            case await std::net::tcp_read(sock, 256) of
                Ok(data) -> begin
                    if len(data) == 0 -> begin
                        _ = await std::net::tcp_close(sock);
                        return;
                    end end
                    if keepalive == 1 -> begin
                        case await std::net::tcp_write(sock, clone(resp)) of
                            Ok(_) -> begin end;
                            Err(_) -> begin
                                _ = await std::net::tcp_close(sock);
                                return;
                            end
                        end
                    end; true -> begin
                        _ = await std::net::tcp_write(sock, clone(resp_close));
                        _ = await std::net::tcp_close(sock);
                        return;
                    end end
                end;
                Err(_) -> begin
                    _ = await std::net::tcp_close(sock);
                    return;
                end
            end
        }
    }
}

actor HttpServer {
    state {
        listener: u64 = 0;
        accept_ns: u64 = 0;
        spawn_ns: u64 = 0;
        transfer_ns: u64 = 0;
        send_ns: u64 = 0;
        conn_nodelay_ns: u64 = 0;
        conn_read_ns: u64 = 0;
        conn_write_ns: u64 = 0;
        conn_close_ns: u64 = 0;
        conn_done: u64 = 0;
    }
    async on Listen() -> Result<String, String> {
        listener = (await std::net::tcp_listen("127.0.0.1:0"))?;
        state.listener = listener;
        return await std::net::tcp_local_addr(listener);
    }
    async on AcceptN(count: u64, keepalive: u64) {
        i: u64 = 0;
        while i < count {
            case await std::net::tcp_accept(state.listener) of
                Ok(conn) -> begin
                    w = spawn(HttpConn);
                    _ = await controlling_process(w, HttpConn, conn);
                    send(w, HttpConn::Serve(conn, keepalive));
                end;
                Err(_) -> begin
                    return;
                end
            end
            i += 1;
        }
        _ = await std::net::tcp_close(state.listener);
    }
    async on AcceptNTimed(count: u64, warmup: u64) {
        i: u64 = 0;
        while i < count {
            t = std::time::monotonic_ns();
            case await std::net::tcp_accept(state.listener) of
                Ok(conn) -> begin
                    d_acc = std::time::monotonic_ns() - t;
                    t = std::time::monotonic_ns();
                    w = spawn(HttpConn);
                    d_sp = std::time::monotonic_ns() - t;
                    t = std::time::monotonic_ns();
                    _ = await controlling_process(w, HttpConn, conn);
                    d_tr = std::time::monotonic_ns() - t;
                    t = std::time::monotonic_ns();
                    send(w, HttpConn::Serve(conn, 0));
                    d_sd = std::time::monotonic_ns() - t;
                    if i >= warmup -> begin
                        state.accept_ns += d_acc;
                        state.spawn_ns += d_sp;
                        state.transfer_ns += d_tr;
                        state.send_ns += d_sd;
                    end end
                end;
                Err(_) -> begin
                    return;
                end
            end
            i += 1;
        }
        _ = await std::net::tcp_close(state.listener);
        state.conn_done = count - warmup;
    }
    on AddConnTiming(nodelay_ns: u64, read_ns: u64, write_ns: u64, close_ns: u64) {
        state.conn_nodelay_ns += nodelay_ns;
        state.conn_read_ns += read_ns;
        state.conn_write_ns += write_ns;
        state.conn_close_ns += close_ns;
        state.conn_done += 1;
    }
    on GetStat(idx: u64) -> u64 {
        if idx == 0 -> begin return state.accept_ns; end end
        if idx == 1 -> begin return state.spawn_ns; end end
        if idx == 2 -> begin return state.transfer_ns; end end
        if idx == 3 -> begin return state.send_ns; end end
        if idx == 4 -> begin return state.conn_nodelay_ns; end end
        if idx == 5 -> begin return state.conn_read_ns; end end
        if idx == 6 -> begin return state.conn_write_ns; end end
        if idx == 7 -> begin return state.conn_close_ns; end end
        return state.conn_done;
    }
}

actor HttpLauncher {
    state {}
    async on Start(expected_conns: u64, keepalive: u64) -> Result<String, String> {
        srv = spawn(HttpServer);
        addr = (call(srv, HttpServer::Listen()))?;
        send(srv, HttpServer::AcceptN(expected_conns, keepalive));
        return Ok(addr);
    }
}

actor HttpClient {
    state {
        sock: u64 = 0;
        cli_connect_ns: u64 = 0;
        cli_nodelay_ns: u64 = 0;
        cli_write_ns: u64 = 0;
        cli_read_ns: u64 = 0;
        cli_close_ns: u64 = 0;
    }
    async on Connect(addr: String) -> Result<u64, String> {
        sock = (await std::net::tcp_connect(addr))?;
        _ = (await std::net::tcp_set_nodelay(sock, true))?;
        state.sock = sock;
        return Ok(1);
    }
    async on GetKeepAlive(iters: u64) -> Result<i64, String> {
        req = <<"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n">>;
        expected = <<"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: keep-alive\r\n\r\npong">>;
        total: i64 = 0;
        i: u64 = 0;
        while i < iters {
            _ = (await std::net::tcp_write(state.sock, clone(req)))?;
            buf = (await std::net::tcp_read(state.sock, 66))?;
            if len(buf) == 0 -> begin return Err("unexpected eof"); end end
            while len(buf) < 66 {
                chunk = (await std::net::tcp_read(state.sock, 66 - len(buf)))?;
                if len(chunk) == 0 -> begin return Err("unexpected eof"); end end
                buf = (std::binary::concat(buf, chunk))?;
            }
            if len(buf) != 66 -> begin return Err("bad http response length"); end end
            if std::binary::starts_with(clone(buf), clone(expected)) == false -> begin
                return Err("bad http response content");
            end end
            head = std::binary::read_i64(clone(buf), 0, 32, true);
            body = std::binary::read_i64(buf, 62, 32, true);
            total += head + body;
            i += 1;
        }
        return Ok(total);
    }
    async on GetShort(addr: String) -> Result<i64, String> {
        req = <<"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n">>;
        expected = <<"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong">>;
        sock = (await std::net::tcp_connect(addr))?;
        _ = (await std::net::tcp_set_nodelay(sock, true))?;
        _ = (await std::net::tcp_write(sock, req))?;
        buf = (await std::net::tcp_read(sock, 61))?;
        while len(buf) < 61 {
            chunk = (await std::net::tcp_read(sock, 61 - len(buf)))?;
            if len(chunk) == 0 -> begin return Err("unexpected eof"); end end
            buf = (std::binary::concat(buf, chunk))?;
        }
        _ = await std::net::tcp_close(sock);
        if len(buf) != 61 -> begin return Err("bad http response length"); end end
        if std::binary::starts_with(clone(buf), expected) == false -> begin
            return Err("bad http response content");
        end end
        head = std::binary::read_i64(clone(buf), 0, 32, true);
        body = std::binary::read_i64(buf, 57, 32, true);
        return Ok(head + body);
    }
    async on GetShortBatch(addr: String, iters: u64) -> Result<i64, String> {
        req = <<"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n">>;
        expected = <<"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong">>;
        total: i64 = 0;
        i: u64 = 0;
        while i < iters {
            sock = (await std::net::tcp_connect(clone(addr)))?;
            _ = (await std::net::tcp_set_nodelay(sock, true))?;
            _ = (await std::net::tcp_write(sock, clone(req)))?;
            buf = (await std::net::tcp_read(sock, 61))?;
            while len(buf) < 61 {
                chunk = (await std::net::tcp_read(sock, 61 - len(buf)))?;
                if len(chunk) == 0 -> begin return Err("unexpected eof"); end end
                buf = (std::binary::concat(buf, chunk))?;
            }
            _ = await std::net::tcp_close(sock);
            if len(buf) != 61 -> begin return Err("bad http response length"); end end
            if std::binary::starts_with(clone(buf), clone(expected)) == false -> begin
                return Err("bad http response content");
            end end
            head = std::binary::read_i64(clone(buf), 0, 32, true);
            body = std::binary::read_i64(buf, 57, 32, true);
            total += head + body;
            i += 1;
        }
        return Ok(total);
    }
    async on GetShortTimed(addr: String, iters: u64) -> Result<i64, String> {
        req = <<"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n">>;
        expected = <<"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\npong">>;
        state.cli_connect_ns = 0;
        state.cli_nodelay_ns = 0;
        state.cli_write_ns = 0;
        state.cli_read_ns = 0;
        state.cli_close_ns = 0;
        total: i64 = 0;
        i: u64 = 0;
        while i < iters {
            t = std::time::monotonic_ns();
            sock = (await std::net::tcp_connect(clone(addr)))?;
            state.cli_connect_ns += std::time::monotonic_ns() - t;
            t = std::time::monotonic_ns();
            _ = (await std::net::tcp_set_nodelay(sock, true))?;
            state.cli_nodelay_ns += std::time::monotonic_ns() - t;
            t = std::time::monotonic_ns();
            _ = (await std::net::tcp_write(sock, clone(req)))?;
            state.cli_write_ns += std::time::monotonic_ns() - t;
            t = std::time::monotonic_ns();
            buf = (await std::net::tcp_read(sock, 61))?;
            while len(buf) < 61 {
                chunk = (await std::net::tcp_read(sock, 61 - len(buf)))?;
                if len(chunk) == 0 -> begin return Err("unexpected eof"); end end
                buf = (std::binary::concat(buf, chunk))?;
            }
            state.cli_read_ns += std::time::monotonic_ns() - t;
            t = std::time::monotonic_ns();
            _ = await std::net::tcp_close(sock);
            state.cli_close_ns += std::time::monotonic_ns() - t;
            if len(buf) != 61 -> begin return Err("bad http response length"); end end
            if std::binary::starts_with(clone(buf), clone(expected)) == false -> begin
                return Err("bad http response content");
            end end
            head = std::binary::read_i64(clone(buf), 0, 32, true);
            body = std::binary::read_i64(buf, 57, 32, true);
            total += head + body;
            i += 1;
        }
        return Ok(total);
    }
    on GetClientStat(idx: u64) -> u64 {
        if idx == 0 -> begin return state.cli_connect_ns; end end
        if idx == 1 -> begin return state.cli_nodelay_ns; end end
        if idx == 2 -> begin return state.cli_write_ns; end end
        if idx == 3 -> begin return state.cli_read_ns; end end
        return state.cli_close_ns;
    }
    async on Close() -> u64 {
        _ = await std::net::tcp_close(state.sock);
        return 1;
    }
}
"#;

fn unwrap_ok_u64(v: Value) -> u64 {
    match v {
        Value::Ok(inner) => match *inner {
            Value::U64(n) => n,
            other => panic!("expected Ok(U64), got {other:?}"),
        },
        other => panic!("expected Ok(U64), got {other:?}"),
    }
}

fn unwrap_ok_i64(v: Value) -> i64 {
    match v {
        Value::Ok(inner) => match *inner {
            Value::I64(n) => n,
            other => panic!("expected Ok(I64), got {other:?}"),
        },
        other => panic!("expected Ok(I64), got {other:?}"),
    }
}

fn unwrap_ok_value(v: Value) -> Value {
    match v {
        Value::Ok(inner) => *inner,
        other => panic!("expected Ok(...), got {other:?}"),
    }
}

fn expected_resp_digest(resp: &[u8]) -> u64 {
    let n = resp.len();
    let head = u32::from_le_bytes(resp[..4].try_into().unwrap()) as u64;
    let body = u32::from_le_bytes(resp[n - 4..].try_into().unwrap()) as u64;
    head + body
}

fn percentile_us(sorted_ns: &[u64], num: usize, den: usize) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = (sorted_ns.len().saturating_sub(1) * num) / den;
    sorted_ns[idx] as f64 / 1000.0
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");
    let workers: usize = args
        .windows(2)
        .find(|w| w[0] == "--workers")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(4);

    let parsed = celc_parser::parse(HTTP_BENCH_SOURCE).expect("parse http bench");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare http bench");
    let image = Arc::new(CodeImage::new(1, [5; 32], 1, ()));
    let catalog =
        Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile http catalog"));

    let mut vm = Vm::new(workers, 1024).expect("vm");
    let service = Service::attach_local(
        &vm,
        Config {
            max_actors: 4096,
            frame: FrameOptions::default(),
            ..Default::default()
        },
        Arc::clone(&catalog),
        0,
        Some(cel_nested_vm::std_io::Config::default()),
    )
    .expect("service");

    let find = |handlers: &[celc_actor::nested_contract::HandlerContract], name: &str| {
        let h = handlers
            .iter()
            .find(|h| h.name == name)
            .unwrap_or_else(|| panic!("handler {name} not found"));
        (h.id, h.output.clone().expect("handler output shape"))
    };

    let launcher_plan = catalog.plans()["HttpLauncher"].clone();
    let (start_id, start_shape) = find(&launcher_plan.contract().handlers, "Start");
    let launcher = service
        .spawn(launcher_plan, Arc::clone(&image), 0)
        .expect("spawn launcher");

    let server_plan = catalog.plans()["HttpServer"].clone();
    let (srv_listen_id, srv_listen_shape) = find(&server_plan.contract().handlers, "Listen");
    let srv_accept_timed_id = server_plan
        .contract()
        .handlers
        .iter()
        .find(|h| h.name == "AcceptNTimed")
        .expect("AcceptNTimed handler")
        .id;
    let (srv_stat_id, srv_stat_shape) = find(&server_plan.contract().handlers, "GetStat");

    let client_plan = catalog.plans()["HttpClient"].clone();
    let (connect_id, connect_shape) = find(&client_plan.contract().handlers, "Connect");
    let (ka_id, ka_shape) = find(&client_plan.contract().handlers, "GetKeepAlive");
    let (short_id, short_shape) = find(&client_plan.contract().handlers, "GetShort");
    let (short_batch_id, short_batch_shape) = find(&client_plan.contract().handlers, "GetShortBatch");
    let (short_timed_id, short_timed_shape) = find(&client_plan.contract().handlers, "GetShortTimed");
    let (cli_stat_id, cli_stat_shape) = find(&client_plan.contract().handlers, "GetClientStat");
    let (close_id, close_shape) = find(&client_plan.contract().handlers, "Close");

    let ka_digest = expected_resp_digest(EXPECTED_KA_RESP);
    let close_digest = expected_resp_digest(EXPECTED_CLOSE_RESP);

    macro_rules! call_sync {
        ($actor:expr, $hid:expr, $shape:expr, $args:expr $(,)?) => {{
            let call = ($actor).try_call($hid, $args).expect("try_call");
            let wire = call
                .receiver()
                .recv_timeout(Duration::from_secs(60))
                .expect("recv timeout")
                .expect("call failed");
            celc_actor::nested_contract::decode_typed($shape, &wire).expect("decode")
        }};
    }

    // 1. http_keepalive_1conn (per-request latency sampling)
    let ka1_addr = unwrap_ok_value(call_sync!(
        &launcher,
        start_id,
        &start_shape,
        vec![Value::U64(1), Value::U64(1)]
    ));
    let cli1 = service
        .spawn(client_plan.clone(), Arc::clone(&image), 0)
        .expect("spawn cli1");
    assert_eq!(
        unwrap_ok_u64(call_sync!(&cli1, connect_id, &connect_shape, vec![ka1_addr])),
        1
    );
    let warm1 = unwrap_ok_i64(call_sync!(&cli1, ka_id, &ka_shape, vec![Value::U64(200)])) as u64;
    assert_eq!(warm1, ka_digest * 200, "ka1 warmup digest mismatch");

    let ka1_ops: usize = if quick { 2_000 } else { 10_000 };
    let mut lat_ns = Vec::with_capacity(ka1_ops);
    let mut checksum = 0u64;
    let t_total = Instant::now();
    for _ in 0..ka1_ops {
        let t0 = Instant::now();
        let v = unwrap_ok_i64(call_sync!(
            &cli1,
            ka_id,
            &ka_shape,
            vec![Value::U64(1)]
        )) as u64;
        lat_ns.push(t0.elapsed().as_nanos() as u64);
        checksum += v;
    }
    let elapsed_ms = t_total.elapsed().as_secs_f64() * 1000.0;
    let _ = call_sync!(&cli1, close_id, &close_shape, vec![]);
    lat_ns.sort_unstable();
    let ops = ka1_ops as u64;
    assert_eq!(checksum, ka_digest * ops, "ka1 digest mismatch");
    let qps = (ops as f64) / (elapsed_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_keepalive_1conn\",\"ops\":{ops},\"elapsed_ms\":{elapsed_ms:.4},\"qps\":{qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{checksum}}}",
        percentile_us(&lat_ns, 50, 100),
        percentile_us(&lat_ns, 99, 100)
    );

    // 2. http_keepalive_32conn (per-request latency sampling across 32 concurrent connections)
    let conns = 32usize;
    let iters_per_conn: usize = if quick { 150 } else { 600 };
    let ka32_addr = unwrap_ok_value(call_sync!(
        &launcher,
        start_id,
        &start_shape,
        vec![Value::U64(conns as u64), Value::U64(1)]
    ));
    let mut clients = Vec::with_capacity(conns);
    for _ in 0..conns {
        let c = service
            .spawn(client_plan.clone(), Arc::clone(&image), 0)
            .expect("spawn conc cli");
        assert_eq!(
            unwrap_ok_u64(call_sync!(
                &c,
                connect_id,
                &connect_shape,
                vec![ka32_addr.clone()]
            )),
            1
        );
        clients.push(c);
    }
    // Warmup
    let mut warm = Vec::with_capacity(conns);
    for c in &clients {
        warm.push(c.try_call(ka_id, vec![Value::U64(50)]).expect("warm"));
    }
    for call in warm {
        let wire = call.receiver().recv_timeout(Duration::from_secs(60)).unwrap().unwrap();
        let v = unwrap_ok_i64(celc_actor::nested_contract::decode_typed(&ka_shape, &wire).unwrap()) as u64;
        assert_eq!(v, ka_digest * 50, "ka32 warmup digest mismatch");
    }

    let start_barrier = Arc::new(Barrier::new(conns + 1));
    let mut conc_lat_ns = Vec::with_capacity(conns * iters_per_conn);
    let mut conc_checksum = 0u64;
    let mut conc_ms = 0.0f64;

    thread::scope(|s| {
        let mut handles = Vec::with_capacity(conns);
        for cli in &clients {
            let barrier = Arc::clone(&start_barrier);
            let shape_ref = &ka_shape;
            handles.push(s.spawn(move || {
                let mut local_lat = Vec::with_capacity(iters_per_conn);
                let mut local_sum = 0u64;
                barrier.wait();
                for _ in 0..iters_per_conn {
                    let req_t0 = Instant::now();
                    let call = cli.try_call(ka_id, vec![Value::U64(1)]).expect("try_call");
                    let wire = call
                        .receiver()
                        .recv_timeout(Duration::from_secs(60))
                        .expect("recv")
                        .expect("ok");
                    let v = unwrap_ok_i64(
                        celc_actor::nested_contract::decode_typed(shape_ref, &wire)
                            .expect("decode"),
                    ) as u64;
                    local_sum += v;
                    local_lat.push(req_t0.elapsed().as_nanos() as u64);
                }
                (local_sum, local_lat)
            }));
        }
        start_barrier.wait();
        let t0 = Instant::now();
        for h in handles {
            let (sum, lats) = h.join().expect("client thread");
            conc_checksum += sum;
            conc_lat_ns.extend_from_slice(&lats);
        }
        conc_ms = t0.elapsed().as_secs_f64() * 1000.0;
    });

    for c in &clients {
        let _ = call_sync!(c, close_id, &close_shape, vec![]);
    }
    conc_lat_ns.sort_unstable();
    let conc_ops = (conns * iters_per_conn) as u64;
    assert_eq!(conc_checksum, ka_digest * conc_ops, "ka32 digest mismatch");
    let conc_qps = (conc_ops as f64) / (conc_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_keepalive_32conn\",\"ops\":{conc_ops},\"elapsed_ms\":{conc_ms:.4},\"qps\":{conc_qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{conc_checksum}}}",
        percentile_us(&conc_lat_ns, 50, 100),
        percentile_us(&conc_lat_ns, 99, 100)
    );

    // 3. http_short_conn
    let short_n: usize = if quick { 150 } else { 500 };
    let short_addr = unwrap_ok_value(call_sync!(
        &launcher,
        start_id,
        &start_shape,
        vec![Value::U64((short_n + 20) as u64), Value::U64(0)]
    ));
    let short_cli = service
        .spawn(client_plan.clone(), Arc::clone(&image), 0)
        .expect("spawn short cli");
    for _ in 0..20 {
        let v = unwrap_ok_i64(call_sync!(
            &short_cli,
            short_id,
            &short_shape,
            vec![short_addr.clone()]
        )) as u64;
        assert_eq!(v, close_digest, "short warmup digest mismatch");
    }
    let mut short_lat_ns = Vec::with_capacity(short_n);
    let mut short_checksum = 0u64;
    let t_short = Instant::now();
    for _ in 0..short_n {
        let t0 = Instant::now();
        let v = unwrap_ok_i64(call_sync!(
            &short_cli,
            short_id,
            &short_shape,
            vec![short_addr.clone()]
        )) as u64;
        short_lat_ns.push(t0.elapsed().as_nanos() as u64);
        short_checksum += v;
    }
    let short_ms = t_short.elapsed().as_secs_f64() * 1000.0;
    short_lat_ns.sort_unstable();
    assert_eq!(short_checksum, close_digest * (short_n as u64), "short digest mismatch");
    let short_qps = (short_n as f64) / (short_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_short_conn\",\"ops\":{short_n},\"elapsed_ms\":{short_ms:.4},\"qps\":{short_qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{short_checksum}}}",
        percentile_us(&short_lat_ns, 50, 100),
        percentile_us(&short_lat_ns, 99, 100)
    );

    // 3b. Pure in-VM scenarios (no per-request external try_call + decode_typed bridge)
    // 3b-1. http_keepalive_1conn_invm
    {
        let ka1_invm_addr = unwrap_ok_value(call_sync!(
            &launcher,
            start_id,
            &start_shape,
            vec![Value::U64(1), Value::U64(1)]
        ));
        let cli1_invm = service
            .spawn(client_plan.clone(), Arc::clone(&image), 0)
            .expect("spawn cli1_invm");
        assert_eq!(
            unwrap_ok_u64(call_sync!(
                &cli1_invm,
                connect_id,
                &connect_shape,
                vec![ka1_invm_addr]
            )),
            1
        );
        let warm = unwrap_ok_i64(call_sync!(
            &cli1_invm,
            ka_id,
            &ka_shape,
            vec![Value::U64(200)]
        )) as u64;
        assert_eq!(warm, ka_digest * 200);

        let t0 = Instant::now();
        let sum = unwrap_ok_i64(call_sync!(
            &cli1_invm,
            ka_id,
            &ka_shape,
            vec![Value::U64(ka1_ops as u64)]
        )) as u64;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let _ = call_sync!(&cli1_invm, close_id, &close_shape, vec![]);
        assert_eq!(sum, ka_digest * (ka1_ops as u64));
        let qps = (ka1_ops as f64) / (ms / 1000.0);
        let avg_us = (ms * 1000.0) / (ka1_ops as f64);
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_keepalive_1conn_invm\",\"ops\":{ka1_ops},\"elapsed_ms\":{ms:.4},\"qps\":{qps:.2},\"avg_us\":{avg_us:.2},\"checksum\":{sum}}}"
        );
    }

    // 3b-2. http_keepalive_32conn_invm
    {
        let ka32_invm_addr = unwrap_ok_value(call_sync!(
            &launcher,
            start_id,
            &start_shape,
            vec![Value::U64(conns as u64), Value::U64(1)]
        ));
        let mut clients_invm = Vec::with_capacity(conns);
        for _ in 0..conns {
            let c = service
                .spawn(client_plan.clone(), Arc::clone(&image), 0)
                .expect("spawn conc cli invm");
            assert_eq!(
                unwrap_ok_u64(call_sync!(
                    &c,
                    connect_id,
                    &connect_shape,
                    vec![ka32_invm_addr.clone()]
                )),
                1
            );
            clients_invm.push(c);
        }
        let mut warm = Vec::with_capacity(conns);
        for c in &clients_invm {
            warm.push(c.try_call(ka_id, vec![Value::U64(50)]).expect("warm invm"));
        }
        for call in warm {
            let wire = call.receiver().recv_timeout(Duration::from_secs(60)).unwrap().unwrap();
            let v = unwrap_ok_i64(celc_actor::nested_contract::decode_typed(&ka_shape, &wire).unwrap()) as u64;
            assert_eq!(v, ka_digest * 50);
        }
        let t0 = Instant::now();
        let mut calls = Vec::with_capacity(conns);
        for c in &clients_invm {
            calls.push(
                c.try_call(ka_id, vec![Value::U64(iters_per_conn as u64)])
                    .expect("invm ka32 call"),
            );
        }
        let mut sum = 0u64;
        for call in calls {
            let wire = call
                .receiver()
                .recv_timeout(Duration::from_secs(60))
                .expect("invm ka32 recv")
                .expect("invm ka32 ok");
            sum += unwrap_ok_i64(
                celc_actor::nested_contract::decode_typed(&ka_shape, &wire).expect("decode"),
            ) as u64;
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        for c in &clients_invm {
            let _ = call_sync!(c, close_id, &close_shape, vec![]);
        }
        assert_eq!(sum, ka_digest * conc_ops);
        let qps = (conc_ops as f64) / (ms / 1000.0);
        let avg_us = (ms * 1000.0) / (conc_ops as f64);
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_keepalive_32conn_invm\",\"ops\":{conc_ops},\"elapsed_ms\":{ms:.4},\"qps\":{qps:.2},\"avg_us\":{avg_us:.2},\"checksum\":{sum}}}"
        );
    }

    // 3b-3. http_short_conn_invm
    {
        let short_invm_addr = unwrap_ok_value(call_sync!(
            &launcher,
            start_id,
            &start_shape,
            vec![Value::U64((short_n + 20) as u64), Value::U64(0)]
        ));
        let short_invm_cli = service
            .spawn(client_plan.clone(), Arc::clone(&image), 0)
            .expect("spawn short invm cli");
        let warm = unwrap_ok_i64(call_sync!(
            &short_invm_cli,
            short_batch_id,
            &short_batch_shape,
            vec![short_invm_addr.clone(), Value::U64(20)]
        )) as u64;
        assert_eq!(warm, close_digest * 20);
        let t0 = Instant::now();
        let sum = unwrap_ok_i64(call_sync!(
            &short_invm_cli,
            short_batch_id,
            &short_batch_shape,
            vec![short_invm_addr, Value::U64(short_n as u64)]
        )) as u64;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(sum, close_digest * (short_n as u64));
        let qps = (short_n as f64) / (ms / 1000.0);
        let avg_us = (ms * 1000.0) / (short_n as f64);
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_short_conn_invm\",\"ops\":{short_n},\"elapsed_ms\":{ms:.4},\"qps\":{qps:.2},\"avg_us\":{avg_us:.2},\"checksum\":{sum}}}"
        );
    }

    // 3c. http_short_conn_breakdown (per-stage avg microseconds, pure in-VM)
    {
        let timed_srv = service
            .spawn(server_plan.clone(), Arc::clone(&image), 0)
            .expect("spawn timed srv");
        let timed_addr = unwrap_ok_value(call_sync!(
            &timed_srv,
            srv_listen_id,
            &srv_listen_shape,
            vec![]
        ));
        let _accept_call = timed_srv
            .try_call(
                srv_accept_timed_id,
                vec![Value::U64((short_n + 20) as u64), Value::U64(20)],
            )
            .expect("call AcceptNTimed");
        let timed_cli = service
            .spawn(client_plan.clone(), Arc::clone(&image), 0)
            .expect("spawn timed cli");
        let warm = unwrap_ok_i64(call_sync!(
            &timed_cli,
            short_batch_id,
            &short_batch_shape,
            vec![timed_addr.clone(), Value::U64(20)]
        )) as u64;
        assert_eq!(warm, close_digest * 20);
        let t0 = Instant::now();
        let sum = unwrap_ok_i64(call_sync!(
            &timed_cli,
            short_timed_id,
            &short_timed_shape,
            vec![timed_addr, Value::U64(short_n as u64)]
        )) as u64;
        let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(sum, close_digest * (short_n as u64));

        // Wait briefly until all server-side HttpConn::ServeTimed messages are tallied
        let get_u64 = |actor: &cel_nested_vm::scheduled_actor::ScheduledActor, hid, shape: &celc_mir::sum_layout::ValueShape, idx: u64| -> u64 {
            match call_sync!(actor, hid, shape, vec![Value::U64(idx)]) {
                Value::U64(v) => v,
                other => panic!("expected U64, got {other:?}"),
            }
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while get_u64(&timed_srv, srv_stat_id, &srv_stat_shape, 8) < short_n as u64
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        let n = short_n as f64;
        let to_us = |ns: u64| (ns as f64) / 1000.0 / n;
        let srv_accept_us = to_us(get_u64(&timed_srv, srv_stat_id, &srv_stat_shape, 0));
        let srv_spawn_us = to_us(get_u64(&timed_srv, srv_stat_id, &srv_stat_shape, 1));
        let srv_transfer_us = to_us(get_u64(&timed_srv, srv_stat_id, &srv_stat_shape, 2));
        let srv_send_us = to_us(get_u64(&timed_srv, srv_stat_id, &srv_stat_shape, 3));
        let cli_connect_us = to_us(get_u64(&timed_cli, cli_stat_id, &cli_stat_shape, 0));
        let cli_nodelay_us = to_us(get_u64(&timed_cli, cli_stat_id, &cli_stat_shape, 1));
        let cli_write_us = to_us(get_u64(&timed_cli, cli_stat_id, &cli_stat_shape, 2));
        let cli_read_us = to_us(get_u64(&timed_cli, cli_stat_id, &cli_stat_shape, 3));
        let cli_close_us = to_us(get_u64(&timed_cli, cli_stat_id, &cli_stat_shape, 4));
        let wall_us = (total_ms * 1000.0) / n;
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_short_conn_breakdown\",\"ops\":{short_n},\"wall_us\":{wall_us:.2},\"cli_connect_us\":{cli_connect_us:.2},\"cli_nodelay_us\":{cli_nodelay_us:.2},\"cli_write_us\":{cli_write_us:.2},\"cli_read_us\":{cli_read_us:.2},\"cli_close_us\":{cli_close_us:.2},\"srv_accept_wait_us\":{srv_accept_us:.2},\"srv_spawn_us\":{srv_spawn_us:.2},\"srv_transfer_us\":{srv_transfer_us:.2},\"srv_send_us\":{srv_send_us:.2}}}"
        );
    }

    drop(service);
    let _ = vm.shutdown();

    // 4. Same-host native Rust baselines matching the exact 3 scenarios above
    const KA_REQ: &[u8] = b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";
    const CLOSE_REQ: &[u8] = b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

    // 4a. rust_native_http_keepalive_1conn
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("native ka1 bind");
        let addr = listener.local_addr().expect("native ka1 addr");
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("native ka1 accept");
            sock.set_nodelay(true).expect("nodelay");
            let mut buf = [0u8; 256];
            loop {
                match sock.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if sock.write_all(EXPECTED_KA_RESP).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let mut cli = TcpStream::connect(addr).expect("native ka1 connect");
        cli.set_nodelay(true).expect("nodelay");
        let mut rbuf = [0u8; 66];
        for _ in 0..200 {
            cli.write_all(KA_REQ).expect("warm write");
            cli.read_exact(&mut rbuf).expect("warm read");
            assert_eq!(&rbuf, EXPECTED_KA_RESP);
        }
        let mut r_lat = Vec::with_capacity(ka1_ops);
        let mut r_sum = 0u64;
        let t0 = Instant::now();
        for _ in 0..ka1_ops {
            let req_t0 = Instant::now();
            cli.write_all(KA_REQ).expect("write");
            cli.read_exact(&mut rbuf).expect("read");
            assert_eq!(&rbuf, EXPECTED_KA_RESP);
            let head = u32::from_le_bytes(rbuf[..4].try_into().unwrap()) as u64;
            let body = u32::from_le_bytes(rbuf[62..66].try_into().unwrap()) as u64;
            r_sum += head + body;
            r_lat.push(req_t0.elapsed().as_nanos() as u64);
        }
        let r_ms = t0.elapsed().as_secs_f64() * 1000.0;
        drop(cli);
        srv.join().expect("native ka1 srv join");
        r_lat.sort_unstable();
        assert_eq!(r_sum, ka_digest * (ka1_ops as u64));
        let r_qps = (ka1_ops as f64) / (r_ms / 1000.0);
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"rust_native_http_keepalive_1conn\",\"ops\":{ka1_ops},\"elapsed_ms\":{r_ms:.4},\"qps\":{r_qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{r_sum}}}",
            percentile_us(&r_lat, 50, 100),
            percentile_us(&r_lat, 99, 100)
        );
    }

    // 4b. rust_native_http_keepalive_32conn
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("native ka32 bind");
        let addr = listener.local_addr().expect("native ka32 addr");
        let srv_accept = thread::spawn(move || {
            let mut srv_workers = Vec::with_capacity(conns);
            for _ in 0..conns {
                let (mut sock, _) = listener.accept().expect("native ka32 accept");
                sock.set_nodelay(true).expect("nodelay");
                srv_workers.push(thread::spawn(move || {
                    let mut buf = [0u8; 256];
                    loop {
                        match sock.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if sock.write_all(EXPECTED_KA_RESP).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }));
            }
            for h in srv_workers {
                let _ = h.join();
            }
        });
        let barrier = Arc::new(Barrier::new(conns + 1));
        let mut r_lat = Vec::with_capacity(conns * iters_per_conn);
        let mut r_sum = 0u64;
        let mut r_ms = 0.0f64;
        thread::scope(|s| {
            let mut handles = Vec::with_capacity(conns);
            for _ in 0..conns {
                let b = Arc::clone(&barrier);
                handles.push(s.spawn(move || {
                    let mut cli = TcpStream::connect(addr).expect("native ka32 connect");
                    cli.set_nodelay(true).expect("nodelay");
                    let mut rbuf = [0u8; 66];
                    for _ in 0..50 {
                        cli.write_all(KA_REQ).expect("warm write");
                        cli.read_exact(&mut rbuf).expect("warm read");
                        assert_eq!(&rbuf, EXPECTED_KA_RESP);
                    }
                    let mut local_lat = Vec::with_capacity(iters_per_conn);
                    let mut local_sum = 0u64;
                    b.wait();
                    for _ in 0..iters_per_conn {
                        let req_t0 = Instant::now();
                        cli.write_all(KA_REQ).expect("write");
                        cli.read_exact(&mut rbuf).expect("read");
                        assert_eq!(&rbuf, EXPECTED_KA_RESP);
                        let head = u32::from_le_bytes(rbuf[..4].try_into().unwrap()) as u64;
                        let body = u32::from_le_bytes(rbuf[62..66].try_into().unwrap()) as u64;
                        local_sum += head + body;
                        local_lat.push(req_t0.elapsed().as_nanos() as u64);
                    }
                    drop(cli);
                    (local_sum, local_lat)
                }));
            }
            barrier.wait();
            let t0 = Instant::now();
            for h in handles {
                let (sum, lats) = h.join().expect("native ka32 client");
                r_sum += sum;
                r_lat.extend_from_slice(&lats);
            }
            r_ms = t0.elapsed().as_secs_f64() * 1000.0;
        });
        srv_accept.join().expect("native ka32 srv join");
        r_lat.sort_unstable();
        assert_eq!(r_sum, ka_digest * conc_ops);
        let r_qps = (conc_ops as f64) / (r_ms / 1000.0);
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"rust_native_http_keepalive_32conn\",\"ops\":{conc_ops},\"elapsed_ms\":{r_ms:.4},\"qps\":{r_qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{r_sum}}}",
            percentile_us(&r_lat, 50, 100),
            percentile_us(&r_lat, 99, 100)
        );
    }

    // 4c. rust_native_http_short_conn
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("native short bind");
        let addr = listener.local_addr().expect("native short addr");
        let total_accepts = short_n + 20;
        let srv = thread::spawn(move || {
            let mut buf = [0u8; 256];
            for _ in 0..total_accepts {
                let (mut sock, _) = listener.accept().expect("native short accept");
                let _ = sock.set_nodelay(true);
                if let Ok(n) = sock.read(&mut buf) {
                    if n > 0 {
                        let _ = sock.write_all(EXPECTED_CLOSE_RESP);
                    }
                }
            }
        });
        let mut rbuf = [0u8; 61];
        for _ in 0..20 {
            let mut cli = TcpStream::connect(addr).expect("native short warm connect");
            cli.set_nodelay(true).expect("nodelay");
            cli.write_all(CLOSE_REQ).expect("warm write");
            cli.read_exact(&mut rbuf).expect("warm read");
            assert_eq!(&rbuf, EXPECTED_CLOSE_RESP);
        }
        let mut r_lat = Vec::with_capacity(short_n);
        let mut r_sum = 0u64;
        let t0 = Instant::now();
        for _ in 0..short_n {
            let req_t0 = Instant::now();
            let mut cli = TcpStream::connect(addr).expect("native short connect");
            cli.set_nodelay(true).expect("nodelay");
            cli.write_all(CLOSE_REQ).expect("write");
            cli.read_exact(&mut rbuf).expect("read");
            drop(cli);
            assert_eq!(&rbuf, EXPECTED_CLOSE_RESP);
            let head = u32::from_le_bytes(rbuf[..4].try_into().unwrap()) as u64;
            let body = u32::from_le_bytes(rbuf[57..61].try_into().unwrap()) as u64;
            r_sum += head + body;
            r_lat.push(req_t0.elapsed().as_nanos() as u64);
        }
        let r_ms = t0.elapsed().as_secs_f64() * 1000.0;
        srv.join().expect("native short srv join");
        r_lat.sort_unstable();
        assert_eq!(r_sum, close_digest * (short_n as u64));
        let r_qps = (short_n as f64) / (r_ms / 1000.0);
        println!(
            "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"rust_native_http_short_conn\",\"ops\":{short_n},\"elapsed_ms\":{r_ms:.4},\"qps\":{r_qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{r_sum}}}",
            percentile_us(&r_lat, 50, 100),
            percentile_us(&r_lat, 99, 100)
        );
    }
}
