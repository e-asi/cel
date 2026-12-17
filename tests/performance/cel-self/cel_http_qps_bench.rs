//! Cel-only steady-state HTTP/1.1 loopback QPS benchmark (`cel_http_qps_bench`).
//!
//! Runs a Cel HTTP/1.1 responder actor + Cel client actors over loopback TCP:
//!   - `http_keepalive_1conn`: single keep-alive connection steady-state QPS + P50/P99
//!   - `http_keepalive_32conn`: 32 concurrent keep-alive connections steady-state QPS
//!   - `http_short_conn`: connect + GET /ping + 200 OK + close QPS + P50/P99
use std::{
    env,
    sync::Arc,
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
    state { listener: u64 = 0; }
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
    state { sock: u64 = 0; }
    async on Connect(addr: String) -> Result<u64, String> {
        sock = (await std::net::tcp_connect(addr))?;
        _ = (await std::net::tcp_set_nodelay(sock, true))?;
        state.sock = sock;
        return Ok(1);
    }
    async on GetKeepAlive(iters: u64) -> Result<u64, String> {
        req = <<"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n">>;
        ok_prefix = <<"HTTP/1.1 200 OK">>;
        total: u64 = 0;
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
            if std::binary::starts_with(clone(buf), clone(ok_prefix)) == false -> begin
                return Err("bad http status");
            end end
            total += len(buf);
            i += 1;
        }
        return Ok(total);
    }
    async on GetShort(addr: String) -> Result<u64, String> {
        req = <<"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n">>;
        ok_prefix = <<"HTTP/1.1 200 OK">>;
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
        if std::binary::starts_with(clone(buf), ok_prefix) == false -> begin
            return Err("bad http status");
        end end
        return Ok(len(buf));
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

fn unwrap_ok_value(v: Value) -> Value {
    match v {
        Value::Ok(inner) => *inner,
        other => panic!("expected Ok(...), got {other:?}"),
    }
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

    let client_plan = catalog.plans()["HttpClient"].clone();
    let (connect_id, connect_shape) = find(&client_plan.contract().handlers, "Connect");
    let (ka_id, ka_shape) = find(&client_plan.contract().handlers, "GetKeepAlive");
    let (short_id, short_shape) = find(&client_plan.contract().handlers, "GetShort");
    let (close_id, close_shape) = find(&client_plan.contract().handlers, "Close");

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

    // 1. http_keepalive_1conn (batched into 100-req windows to capture P50/P99 latency)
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
    let _ = unwrap_ok_u64(call_sync!(&cli1, ka_id, &ka_shape, vec![Value::U64(200)]));

    let batch_size: u64 = 50;
    let batches: usize = if quick { 40 } else { 200 };
    let mut lat_ns = Vec::with_capacity(batches);
    let mut checksum = 0u64;
    let t_total = Instant::now();
    for _ in 0..batches {
        let t0 = Instant::now();
        let v = unwrap_ok_u64(call_sync!(
            &cli1,
            ka_id,
            &ka_shape,
            vec![Value::U64(batch_size)]
        ));
        lat_ns.push(t0.elapsed().as_nanos() as u64 / batch_size);
        checksum += v;
    }
    let elapsed_ms = t_total.elapsed().as_secs_f64() * 1000.0;
    let _ = call_sync!(&cli1, close_id, &close_shape, vec![]);
    lat_ns.sort_unstable();
    let ops = (batches as u64) * batch_size;
    let qps = (ops as f64) / (elapsed_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_keepalive_1conn\",\"ops\":{ops},\"elapsed_ms\":{elapsed_ms:.4},\"qps\":{qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{checksum}}}",
        percentile_us(&lat_ns, 50, 100),
        percentile_us(&lat_ns, 99, 100)
    );

    // 2. http_keepalive_32conn
    let conns = 32usize;
    let iters_per_conn: u64 = if quick { 150 } else { 600 };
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
        let _ = call.receiver().recv_timeout(Duration::from_secs(60)).unwrap().unwrap();
    }

    let t0 = Instant::now();
    let mut pending = Vec::with_capacity(conns);
    for c in &clients {
        pending.push(
            c.try_call(ka_id, vec![Value::U64(iters_per_conn)])
                .expect("try_call"),
        );
    }
    let mut conc_checksum = 0u64;
    let mut per_conn_lat_ns = Vec::with_capacity(conns);
    for call in pending {
        let wire = call
            .receiver()
            .recv_timeout(Duration::from_secs(60))
            .expect("recv")
            .expect("ok");
        let v = unwrap_ok_u64(
            celc_actor::nested_contract::decode_typed(&ka_shape, &wire).expect("decode"),
        );
        conc_checksum += v;
        per_conn_lat_ns.push(t0.elapsed().as_nanos() as u64 / iters_per_conn);
    }
    let conc_ms = t0.elapsed().as_secs_f64() * 1000.0;
    for c in &clients {
        let _ = call_sync!(c, close_id, &close_shape, vec![]);
    }
    per_conn_lat_ns.sort_unstable();
    let conc_ops = (conns as u64) * iters_per_conn;
    let conc_qps = (conc_ops as f64) / (conc_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_keepalive_32conn\",\"ops\":{conc_ops},\"elapsed_ms\":{conc_ms:.4},\"qps\":{conc_qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{conc_checksum}}}",
        percentile_us(&per_conn_lat_ns, 50, 100),
        percentile_us(&per_conn_lat_ns, 99, 100)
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
        let _ = unwrap_ok_u64(call_sync!(
            &short_cli,
            short_id,
            &short_shape,
            vec![short_addr.clone()]
        ));
    }
    let mut short_lat_ns = Vec::with_capacity(short_n);
    let mut short_checksum = 0u64;
    let t_short = Instant::now();
    for _ in 0..short_n {
        let t0 = Instant::now();
        let v = unwrap_ok_u64(call_sync!(
            &short_cli,
            short_id,
            &short_shape,
            vec![short_addr.clone()]
        ));
        short_lat_ns.push(t0.elapsed().as_nanos() as u64);
        short_checksum += v;
    }
    let short_ms = t_short.elapsed().as_secs_f64() * 1000.0;
    short_lat_ns.sort_unstable();
    let short_qps = (short_n as f64) / (short_ms / 1000.0);
    println!(
        "{{\"suite\":\"cel-self\",\"bench\":\"cel_http_qps_bench\",\"scenario\":\"http_short_conn\",\"ops\":{short_n},\"elapsed_ms\":{short_ms:.4},\"qps\":{short_qps:.2},\"p50_us\":{:.2},\"p99_us\":{:.2},\"checksum\":{short_checksum}}}",
        percentile_us(&short_lat_ns, 50, 100),
        percentile_us(&short_lat_ns, 99, 100)
    );

    drop(service);
    let _ = vm.shutdown();
}
