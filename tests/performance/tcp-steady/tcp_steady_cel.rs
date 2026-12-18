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

const TCP_BENCH_SOURCE: &str = r#"
actor EchoConn {
    state {}
    async on Serve(sock: u64) {
        _ = await std::net::tcp_set_nodelay(sock, true);
        while true {
            case await std::net::tcp_read(sock, 64) of
                Ok(data) -> begin
                    if len(data) == 0 -> begin
                        _ = await std::net::tcp_close(sock);
                        return;
                    end end
                    case await std::net::tcp_write(sock, data) of
                        Ok(_) -> begin end;
                        Err(_) -> begin
                            _ = await std::net::tcp_close(sock);
                            return;
                        end
                    end
                end;
                Err(_) -> begin
                    _ = await std::net::tcp_close(sock);
                    return;
                end
            end
        }
    }
}

actor EchoServer {
    state { listener: u64 = 0; }
    async on Listen() -> Result<String, String> {
        listener = (await std::net::tcp_listen("127.0.0.1:0"))?;
        state.listener = listener;
        return await std::net::tcp_local_addr(listener);
    }
    async on AcceptN(count: u64) {
        i: u64 = 0;
        while i < count {
            case await std::net::tcp_accept(state.listener) of
                Ok(conn) -> begin
                    worker = spawn(EchoConn);
                    _ = await controlling_process(worker, EchoConn, conn);
                    send(worker, EchoConn::Serve(conn));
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

actor ServerLauncher {
    state {}
    async on Start(expected_conns: u64) -> Result<String, String> {
        srv = spawn(EchoServer);
        addr = (call(srv, EchoServer::Listen()))?;
        send(srv, EchoServer::AcceptN(expected_conns));
        return Ok(addr);
    }
}

actor ClientConn {
    state { sock: u64 = 0; }
    async on Connect(addr: String) -> Result<u64, String> {
        sock = (await std::net::tcp_connect(addr))?;
        _ = (await std::net::tcp_set_nodelay(sock, true))?;
        state.sock = sock;
        return Ok(1);
    }
    async on Ping(iters: u64) -> Result<i64, String> {
        payload = <<"cel-steady-tcp-echo-benchmark-payload-0123456789-abcdefghijklm!\n">>;
        total: i64 = 0;
        i: u64 = 0;
        while i < iters {
            _ = (await std::net::tcp_write(state.sock, clone(payload)))?;
            buf = (await std::net::tcp_read(state.sock, 64))?;
            if len(buf) == 0 -> begin return Err("unexpected eof"); end end
            while len(buf) < 64 {
                chunk = (await std::net::tcp_read(state.sock, 64 - len(buf)))?;
                if len(chunk) == 0 -> begin return Err("unexpected eof"); end end
                buf = (std::binary::concat(buf, chunk))?;
            }
            if std::binary::starts_with(clone(buf), clone(payload)) == false -> begin return Err("echo payload mismatch"); end end
            head = std::binary::read_i64(clone(buf), 0, 32, true);
            tail = std::binary::read_i64(buf, 60, 32, true);
            total += head + tail;
            i += 1;
        }
        return Ok(total);
    }
    async on Close() -> u64 {
        _ = await std::net::tcp_close(state.sock);
        return 1;
    }
}
"#;

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn unwrap_ok_u64(v: Value) -> u64 {
    match v {
        Value::Ok(inner) => match *inner {
            Value::U64(n) => n,
            Value::I64(n) => n as u64,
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

fn main() {
    let args: Vec<String> = env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");
    let workers: usize = args
        .windows(2)
        .find(|w| w[0] == "--workers")
        .and_then(|w| w[1].parse().ok())
        .unwrap_or(4);
    let reps: usize = if quick { 3 } else { 5 };
    let rtt_iters: u64 = if quick { 5_000 } else { 20_000 };
    let conc_conns: usize = 64;
    let conc_iters: u64 = if quick { 250 } else { 1_000 };

    let parsed = celc_parser::parse(TCP_BENCH_SOURCE).expect("parse tcp bench");
    let prepared = celc_actor::local_actor::prepare(&parsed).expect("prepare tcp bench");
    let image = Arc::new(CodeImage::new(1, [3; 32], 1, ()));
    let catalog = Arc::new(Catalog::compile(&prepared, Arc::clone(&image)).expect("compile tcp catalog"));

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

    let launcher_plan = catalog.plans()["ServerLauncher"].clone();
    let launcher_handlers = launcher_plan.contract().handlers.clone();
    let launcher = service
        .spawn(launcher_plan, Arc::clone(&image), 0)
        .expect("spawn ServerLauncher");

    let client_plan = catalog.plans()["ClientConn"].clone();
    let client_handlers = client_plan.contract().handlers.clone();
    let find = |handlers: &[celc_actor::nested_contract::HandlerContract], name: &str| {
        let h = handlers
            .iter()
            .find(|h| h.name == name)
            .unwrap_or_else(|| panic!("handler {name} not found"));
        (h.id, h.output.clone().expect("handler output shape"))
    };
    let (start_id, start_shape) = find(&launcher_handlers, "Start");
    let (connect_id, connect_shape) = find(&client_handlers, "Connect");
    let (ping_id, ping_shape) = find(&client_handlers, "Ping");
    let (close_id, close_shape) = find(&client_handlers, "Close");

    let call_launcher = |args: Vec<Value>| -> Value {
        let call = launcher.try_call(start_id, args).expect("try_call Start");
        let wire = call
            .receiver()
            .recv_timeout(Duration::from_secs(60))
            .expect("recv timeout")
            .expect("call failed");
        celc_actor::nested_contract::decode_typed(&start_shape, &wire).expect("decode")
    };

    // 1. tcp_rtt_1conn
    let rtt_addr = unwrap_ok_value(call_launcher(vec![Value::U64(1)]));
    let rtt_client = service
        .spawn(client_plan.clone(), Arc::clone(&image), 0)
        .expect("spawn rtt ClientConn");
    macro_rules! call_client {
        ($cli:expr, $hid:expr, $shape:expr, $args:expr $(,)?) => {{
            let call = ($cli).try_call($hid, $args).expect("try_call");
            let wire = call
                .receiver()
                .recv_timeout(Duration::from_secs(60))
                .expect("recv timeout")
                .expect("call failed");
            celc_actor::nested_contract::decode_typed($shape, &wire).expect("decode")
        }};
    }

    assert_eq!(
        unwrap_ok_u64(call_client!(&rtt_client, connect_id, &connect_shape, vec![rtt_addr])),
        1
    );
    // Warmup
    let _ = unwrap_ok_u64(call_client!(
        &rtt_client,
        ping_id,
        &ping_shape,
        vec![Value::U64(1000)],
    ));

    let mut rtt_samples = Vec::with_capacity(reps);
    let mut rtt_checksum = 0u64;
    for _ in 0..reps {
        let t0 = Instant::now();
        let res = call_client!(&rtt_client, ping_id, &ping_shape, vec![Value::U64(rtt_iters)]);
        rtt_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        rtt_checksum = unwrap_ok_u64(res);
    }
    let _ = call_client!(&rtt_client, close_id, &close_shape, vec![]);
    println!(
        "{{\"lang\":\"cel\",\"kernel\":\"tcp_rtt_1conn\",\"n\":{rtt_iters},\"median_ms\":{:.4},\"checksum\":{rtt_checksum}}}",
        median(rtt_samples)
    );

    // 2. tcp_conc_64conn (direct concurrent actor calls, zero sleep_ms polling)
    let conc_addr = unwrap_ok_value(call_launcher(vec![Value::U64(conc_conns as u64)]));
    let mut clients = Vec::with_capacity(conc_conns);
    for _ in 0..conc_conns {
        let cli = service
            .spawn(client_plan.clone(), Arc::clone(&image), 0)
            .expect("spawn conc ClientConn");
        assert_eq!(
            unwrap_ok_u64(call_client!(&cli, connect_id, &connect_shape, vec![conc_addr.clone()])),
            1
        );
        clients.push(cli);
    }

    let run_conc_round = |iters: u64| -> (f64, u64) {
        let t0 = Instant::now();
        let mut pending = Vec::with_capacity(clients.len());
        for cli in &clients {
            pending.push(
                cli.try_call(ping_id, vec![Value::U64(iters)])
                    .expect("try_call Ping"),
            );
        }
        let mut total = 0u64;
        for call in pending {
            let wire = call
                .receiver()
                .recv_timeout(Duration::from_secs(60))
                .expect("recv timeout")
                .expect("call failed");
            let val = celc_actor::nested_contract::decode_typed(&ping_shape, &wire).expect("decode");
            total += unwrap_ok_u64(val);
        }
        (t0.elapsed().as_secs_f64() * 1000.0, total)
    };

    // Warmup
    let _ = run_conc_round(conc_iters);

    let mut conc_samples = Vec::with_capacity(reps);
    let mut conc_checksum = 0u64;
    for _ in 0..reps {
        let (ms, sum) = run_conc_round(conc_iters);
        conc_samples.push(ms);
        conc_checksum = sum;
    }
    for cli in &clients {
        let _ = call_client!(cli, close_id, &close_shape, vec![]);
    }
    let total_reqs = (conc_conns as u64) * conc_iters;
    println!(
        "{{\"lang\":\"cel\",\"kernel\":\"tcp_conc_64conn\",\"n\":{total_reqs},\"median_ms\":{:.4},\"checksum\":{conc_checksum}}}",
        median(conc_samples)
    );

    drop(service);
    let _ = vm.shutdown();
}
