use std::env;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

const PAYLOAD: &[u8; 64] = b"cel-steady-tcp-echo-benchmark-payload-0123456789-abcdefghijklm!\n";

#[inline]
fn verify_and_digest(buf: &[u8; 64]) -> u64 {
    assert_eq!(buf, PAYLOAD, "echo payload mismatch");
    let head = i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64;
    let tail = i32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]) as u64;
    head + tail
}

fn spawn_echo_server(expected_conns: usize) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr").to_string();
    let handle = thread::spawn(move || {
        let mut handlers = Vec::with_capacity(expected_conns);
        for _ in 0..expected_conns {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_nodelay(true);
            handlers.push(thread::spawn(move || {
                let mut buf = [0u8; 64];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }));
        }
        for h in handlers {
            let _ = h.join();
        }
    });
    (addr, handle)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

fn bench_rtt(iters: usize, reps: usize) {
    let (addr, server) = spawn_echo_server(1);
    let mut stream = TcpStream::connect(&addr).expect("connect");
    stream.set_nodelay(true).expect("nodelay");
    let mut buf = [0u8; 64];

    // Warmup
    for _ in 0..1000 {
        stream.write_all(PAYLOAD).expect("write");
        stream.read_exact(&mut buf).expect("read");
        let _ = verify_and_digest(&buf);
    }

    let mut samples = Vec::with_capacity(reps);
    let mut checksum = 0u64;
    for _ in 0..reps {
        let mut total = 0u64;
        let t0 = Instant::now();
        for _ in 0..iters {
            stream.write_all(PAYLOAD).expect("write");
            stream.read_exact(&mut buf).expect("read");
            total += verify_and_digest(&buf);
        }
        samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        checksum = total;
    }

    drop(stream);
    let _ = server.join();
    let med = median(samples);
    println!(
        "{{\"lang\":\"rust\",\"kernel\":\"tcp_rtt_1conn\",\"n\":{iters},\"median_ms\":{med:.4},\"checksum\":{checksum}}}"
    );
}

fn bench_concurrent(conns: usize, iters_per_conn: usize, reps: usize) {
    let (addr, server) = spawn_echo_server(conns);
    let mut streams = Vec::with_capacity(conns);
    for _ in 0..conns {
        let s = TcpStream::connect(&addr).expect("connect");
        s.set_nodelay(true).expect("nodelay");
        streams.push(s);
    }

    let start_barrier = Arc::new(Barrier::new(conns + 1));
    let end_barrier = Arc::new(Barrier::new(conns + 1));
    let total_rounds = reps + 1; // 1 warmup + reps measured

    let mut workers = Vec::with_capacity(conns);
    for mut s in streams {
        let sb = Arc::clone(&start_barrier);
        let eb = Arc::clone(&end_barrier);
        workers.push(thread::spawn(move || {
            let mut buf = [0u8; 64];
            let mut last_total = 0u64;
            for _ in 0..total_rounds {
                sb.wait();
                let mut total = 0u64;
                for _ in 0..iters_per_conn {
                    s.write_all(PAYLOAD).expect("write");
                    s.read_exact(&mut buf).expect("read");
                    total += verify_and_digest(&buf);
                }
                last_total = total;
                eb.wait();
            }
            last_total
        }));
    }

    let mut samples = Vec::with_capacity(reps);
    for r in 0..total_rounds {
        let t0 = Instant::now();
        start_barrier.wait();
        end_barrier.wait();
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if r > 0 {
            samples.push(elapsed_ms);
        }
    }

    let mut checksum = 0u64;
    for w in workers {
        checksum += w.join().expect("worker");
    }
    let _ = server.join();
    let total_reqs = conns * iters_per_conn;
    let med = median(samples);
    println!(
        "{{\"lang\":\"rust\",\"kernel\":\"tcp_conc_64conn\",\"n\":{total_reqs},\"median_ms\":{med:.4},\"checksum\":{checksum}}}"
    );
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let quick = args.iter().any(|a| a == "--quick");
    let reps: usize = if quick { 3 } else { 5 };
    let rtt_iters: usize = if quick { 5_000 } else { 20_000 };
    let conc_iters: usize = if quick { 250 } else { 1_000 };

    bench_rtt(rtt_iters, reps);
    bench_concurrent(64, conc_iters, reps);
}
