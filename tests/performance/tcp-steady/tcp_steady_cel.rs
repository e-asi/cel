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

actor DoneLatch {
    state { done: u64 = 0; sum: u64 = 0; }
    on Reset() -> u64 {
        state.done = 0;
        state.sum = 0;
        return 1;
    }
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

actor ClientConn {
    state { sock: u64 = 0; }
    async on Connect(addr: String) -> Result<u64, String> {
        sock = (await std::net::tcp_connect(addr))?;
        _ = (await std::net::tcp_set_nodelay(sock, true))?;
        state.sock = sock;
        return Ok(1);
    }
    async on Ping(iters: u64) -> Result<u64, String> {
        payload = <<"cel-steady-tcp-echo-benchmark-payload-0123456789-abcdefghijklm!\n">>;
        total: u64 = 0;
        i: u64 = 0;
        while i < iters {
            _ = (await std::net::tcp_write(state.sock, clone(payload)))?;
            got: u64 = 0;
            while got < 64 {
                chunk = (await std::net::tcp_read(state.sock, 64 - got))?;
                if len(chunk) == 0 -> begin return Err("unexpected eof"); end end
                got += len(chunk);
            }
            total += got;
            i += 1;
        }
        return Ok(total);
    }
    async on PingAsync(iters: u64, latch: ActorRef<DoneLatch>) {
        payload = <<"cel-steady-tcp-echo-benchmark-payload-0123456789-abcdefghijklm!\n">>;
        total: u64 = 0;
        i: u64 = 0;
        while i < iters {
            case await std::net::tcp_write(state.sock, clone(payload)) of
                Ok(_) -> begin end;
                Err(_) -> begin send(latch, DoneLatch::Done(0)); return; end
            end
            got: u64 = 0;
            while got < 64 {
                case await std::net::tcp_read(state.sock, 64 - got) of
                    Ok(chunk) -> begin
                        if len(chunk) == 0 -> begin send(latch, DoneLatch::Done(0)); return; end end
                        got += len(chunk);
                    end;
                    Err(_) -> begin send(latch, DoneLatch::Done(0)); return; end
                end
            }
            total += got;
            i += 1;
        }
        send(latch, DoneLatch::Done(total));
    }
    async on Close() -> u64 {
        _ = await std::net::tcp_close(state.sock);
        return 1;
    }
}

actor BenchDriver {
    state {
        rtt_client: Option<ActorRef<ClientConn>> = None;
        conc_clients: Vec<ActorRef<ClientConn>> = vec_new();
        latch: Option<ActorRef<DoneLatch>> = None;
    }
    async on SetupRtt() -> Result<u64, String> {
        srv = spawn(EchoServer);
        addr = (call(srv, EchoServer::Listen()))?;
        send(srv, EchoServer::AcceptN(1));
        cli = spawn(ClientConn);
        _ = (call(cli, ClientConn::Connect(addr)))?;
        _ = (call(cli, ClientConn::Ping(1000)))?;
        state.rtt_client = Some(cli);
        return Ok(1);
    }
    async on RunRtt(iters: u64) -> Result<u64, String> {
        case state.rtt_client of
            Some(cli) -> begin return call(cli, ClientConn::Ping(iters)); end;
            None -> begin return Err("not initialized"); end
        end
    }
    async on CloseRtt() -> u64 {
        case state.rtt_client of
            Some(cli) -> begin
                _ = call(cli, ClientConn::Close());
                stop(cli, ClientConn);
            end;
            None -> begin end
        end
        state.rtt_client = None;
        return 1;
    }
    async on SetupConc(conns: u64, warmup_iters: u64) -> Result<u64, String> {
        srv = spawn(EchoServer);
        addr = (call(srv, EchoServer::Listen()))?;
        send(srv, EchoServer::AcceptN(conns));
        latch = spawn(DoneLatch);
        clients: Vec<ActorRef<ClientConn>> = vec_new();
        i: u64 = 0;
        while i < conns {
            cli = spawn(ClientConn);
            _ = (call(cli, ClientConn::Connect(clone(addr))))?;
            vec_push(clients, cli);
            i += 1;
        }
        state.conc_clients = clients;
        state.latch = Some(latch);
        // Warmup
        _ = call(latch, DoneLatch::Reset());
        j: u64 = 0;
        while j < conns {
            send(state.conc_clients[j], ClientConn::PingAsync(warmup_iters, latch));
            j += 1;
        }
        while call(latch, DoneLatch::Count()) < conns {
            await std::time::sleep_ms(1);
        }
        return Ok(1);
    }
    async on RunConc(conns: u64, iters_per_conn: u64) -> Result<u64, String> {
        case state.latch of
            Some(latch) -> begin
                _ = call(latch, DoneLatch::Reset());
                j: u64 = 0;
                while j < conns {
                    send(state.conc_clients[j], ClientConn::PingAsync(iters_per_conn, latch));
                    j += 1;
                }
                while call(latch, DoneLatch::Count()) < conns {
                    await std::time::sleep_ms(1);
                }
                return Ok(call(latch, DoneLatch::Sum()));
            end;
            None -> begin return Err("not initialized"); end
        end
    }
    async on CloseConc() -> u64 {
        n = len(state.conc_clients);
        i: u64 = 0;
        while i < n {
            _ = call(state.conc_clients[i], ClientConn::Close());
            stop(state.conc_clients[i], ClientConn);
            i += 1;
        }
        state.conc_clients = vec_new();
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
            other => panic!("expected Ok(U64), got {other:?}"),
        },
        other => panic!("expected Ok(U64), got {other:?}"),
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
    let conc_conns: u64 = 64;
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

    let plan = catalog.plans()["BenchDriver"].clone();
    let handlers = plan.contract().handlers.clone();
    let driver = service.spawn(plan, Arc::clone(&image), 0).expect("spawn BenchDriver");

    let call_handler = |name: &str, args: Vec<Value>| -> Value {
        let h = handlers
            .iter()
            .find(|h| h.name == name)
            .unwrap_or_else(|| panic!("handler {name} not found"));
        let out_shape = h.output.clone().expect("handler output shape");
        let call = driver.try_call(h.id, args).expect("try_call");
        let wire = call
            .receiver()
            .recv_timeout(Duration::from_secs(60))
            .expect("recv timeout")
            .expect("call failed");
        celc_actor::nested_contract::decode_typed(&out_shape, &wire).expect("decode")
    };

    // 1. tcp_rtt_1conn
    assert_eq!(unwrap_ok_u64(call_handler("SetupRtt", vec![])), 1);

    let mut rtt_samples = Vec::with_capacity(reps);
    let mut rtt_checksum = 0u64;
    for _ in 0..reps {
        let t0 = Instant::now();
        let res = call_handler("RunRtt", vec![Value::U64(rtt_iters)]);
        rtt_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        rtt_checksum = unwrap_ok_u64(res);
    }
    let _ = call_handler("CloseRtt", vec![]);
    println!(
        "{{\"lang\":\"cel\",\"kernel\":\"tcp_rtt_1conn\",\"n\":{rtt_iters},\"median_ms\":{:.4},\"checksum\":{rtt_checksum}}}",
        median(rtt_samples)
    );

    // 2. tcp_conc_64conn
    assert_eq!(
        unwrap_ok_u64(call_handler(
            "SetupConc",
            vec![Value::U64(conc_conns), Value::U64(conc_iters)]
        )),
        1
    );

    let mut conc_samples = Vec::with_capacity(reps);
    let mut conc_checksum = 0u64;
    for _ in 0..reps {
        let t0 = Instant::now();
        let res = call_handler(
            "RunConc",
            vec![Value::U64(conc_conns), Value::U64(conc_iters)],
        );
        conc_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        conc_checksum = unwrap_ok_u64(res);
    }
    let _ = call_handler("CloseConc", vec![]);
    let total_reqs = conc_conns * conc_iters;
    println!(
        "{{\"lang\":\"cel\",\"kernel\":\"tcp_conc_64conn\",\"n\":{total_reqs},\"median_ms\":{:.4},\"checksum\":{conc_checksum}}}",
        median(conc_samples)
    );

    drop(service);
    let _ = vm.shutdown();
}
