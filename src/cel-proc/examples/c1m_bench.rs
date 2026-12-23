use std::sync::mpsc;
use std::time::{Duration, Instant};

use cel_proc::{
    CallPoll, CallResult, CastResult, ExitReason, FromAny, GenServer, Init, Pid, ProcConfig,
    ProcContext, ProcRuntime, ReceivePoll, StepOutcome, Timeout,
};

#[cfg(target_os = "linux")]
fn current_rss_bytes() -> usize {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(kb) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<usize>().ok())
            {
                return kb * 1024;
            }
        }
    }
    0
}

#[cfg(not(target_os = "linux"))]
fn current_rss_bytes() -> usize {
    0
}

fn median_f64(mut xs: Vec<f64>) -> f64 {
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    xs[xs.len() / 2]
}

// 1. 1,000,000 Resident Stateful Processes + 1,000,000 32B `recv_wheel` Timers
fn bench_resident_1m(workers: usize) {
    const N: usize = 1_000_000;
    let rss_before = current_rss_bytes();
    let mut rt = ProcRuntime::start(ProcConfig {
        workers,
        max_processes: N + 1024,
        max_biz_timers: 65_536,
        save_queue_warn_threshold: 4096,
    });

    let t0 = Instant::now();
    for i in 0..N as u64 {
        rt.spawn_stateful(i, |state, ctx| {
            match ctx.receive_selective(
                None,
                Timeout::Ms(30_000 + (*state % 1000)),
                |e| e.peek::<u64>().is_some(),
                |e| e.try_take::<u64>().unwrap(),
            ) {
                ReceivePoll::Matched(v) => {
                    *state += v;
                    StepOutcome::Exited {
                        reason: ExitReason::Normal,
                        reds_used: ctx.reds_used(),
                    }
                }
                ReceivePoll::Park(ms) => StepOutcome::WaitReceive {
                    timeout_ms: ms,
                    reds_used: ctx.reds_used(),
                },
                _ => StepOutcome::Exited {
                    reason: ExitReason::Normal,
                    reds_used: 1,
                },
            }
        })
        .expect("spawn 1M processes");
    }
    let spawn_elapsed = t0.elapsed();
    // Allow worker threads to arm all 1M `recv_wheel` 32B nodes.
    std::thread::sleep(Duration::from_millis(350));

    let rss_after = current_rss_bytes();
    let rss_delta = rss_after.saturating_sub(rss_before);
    let table_mib = rt.resident_table_bytes() as f64 / (1024.0 * 1024.0);
    let rss_delta_mib = rss_delta as f64 / (1024.0 * 1024.0);
    let bytes_per_proc = rss_delta as f64 / N as f64;
    let spawns_per_sec = N as f64 / spawn_elapsed.as_secs_f64();

    println!(
        "{{\"runtime\":\"cel_proc\",\"bench\":\"resident_1m_with_recv_after\",\"workers\":{workers},\"actors\":{N},\"spawn_ms\":{:.2},\"spawns_per_sec\":{:.1},\"table_mib\":{:.2},\"rss_delta_mib\":{:.2},\"bytes_per_actor\":{:.1}}}",
        spawn_elapsed.as_secs_f64() * 1000.0,
        spawns_per_sec,
        table_mib,
        rss_delta_mib,
        bytes_per_proc
    );
    rt.shutdown();
}

// 2. Spawn + Message + Exit Reap Churn (8 concurrent spawners × 5,000 = 40,000 processes)
fn run_spawn_churn_once(rt: &ProcRuntime, groups: usize, per_group: u64) -> f64 {
    let (tx, rx) = mpsc::channel();
    let handle = rt.handle();
    let t0 = Instant::now();
    for g in 0..groups {
        let tx_g = tx.clone();
        let h_g = handle.clone();
        rt.spawn_stateful(
            (0u64, 0u64, Option::<Pid>::None, h_g, tx_g, g as u64),
            move |(idx, acc, waiting_child, h, done_tx, gid), ctx| loop {
                if let Some(_child) = waiting_child {
                    match ctx.receive_selective(
                        None,
                        Timeout::Infinity,
                        |e| e.peek::<u64>().is_some(),
                        |e| e.try_take::<u64>().unwrap(),
                    ) {
                        ReceivePoll::Matched(v) => {
                            *acc += v;
                            *waiting_child = None;
                            *idx += 1;
                            if *idx >= per_group {
                                let _ = done_tx.send(*acc + *gid);
                                return StepOutcome::Exited {
                                    reason: ExitReason::Normal,
                                    reds_used: ctx.reds_used(),
                                };
                            }
                        }
                        ReceivePoll::YieldBudget => {
                            return StepOutcome::Yielded {
                                reds_used: ctx.reds_used(),
                            };
                        }
                        ReceivePoll::Park(ms) => {
                            return StepOutcome::WaitReceive {
                                timeout_ms: ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        ReceivePoll::TimedOut => unreachable!(),
                    }
                }
                if ctx.reds_left() <= 0 {
                    return StepOutcome::Yielded {
                        reds_used: ctx.reds_used(),
                    };
                }
                let me = ctx.self_pid();
                let step_i = *idx;
                let child = h
                    .spawn_stateful((me, step_i), |(parent, n), cctx| {
                        match cctx.receive_selective(
                            None,
                            Timeout::Infinity,
                            |e| e.peek::<u64>().is_some(),
                            |e| e.try_take::<u64>().unwrap(),
                        ) {
                            ReceivePoll::Matched(x) => {
                                cctx.send(*parent, x + *n);
                                StepOutcome::Exited {
                                    reason: ExitReason::Normal,
                                    reds_used: cctx.reds_used(),
                                }
                            }
                            ReceivePoll::Park(ms) => StepOutcome::WaitReceive {
                                timeout_ms: ms,
                                reds_used: cctx.reds_used(),
                            },
                            _ => StepOutcome::Yielded {
                                reds_used: cctx.reds_used(),
                            },
                        }
                    })
                    .expect("spawn churn child");
                ctx.send(child, 1u64);
                *waiting_child = Some(child);
            },
        )
        .expect("spawn churn driver");
    }
    for _ in 0..groups {
        let _ = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("churn group done");
    }
    (groups as f64 * per_group as f64) / t0.elapsed().as_secs_f64()
}

// 3. Monomorphized `GenServer` 4-State `call_epoch` 24B Fast Sync-Reply (8 × 25,000 = 200,000 calls)
struct BenchCounter;

impl GenServer for BenchCounter {
    type InitArg = u64;
    type State = u64;
    type Call = u64;
    type Cast = u64;
    type ContinueTag = ();

    fn init(_ctx: &mut ProcContext<'_>, initial: u64) -> Init<u64, ()> {
        Init::Ok(initial)
    }

    fn handle_call(
        ctx: &mut ProcContext<'_>,
        delta: u64,
        from: FromAny,
        state: u64,
    ) -> CallResult<u64, ()> {
        let next = state + delta;
        CallResult::reply(ctx, from, next, next)
    }

    fn handle_cast(_ctx: &mut ProcContext<'_>, delta: u64, state: u64) -> CastResult<u64, ()> {
        CastResult::noreply(state + delta)
    }
}

fn run_gs_call_once(rt: &ProcRuntime, servers: usize, per_caller: u64) -> f64 {
    let srvs: Vec<Pid> = (0..servers)
        .map(|_| {
            rt.spawn_gen_server::<BenchCounter>(None, false, 0u64)
                .unwrap()
        })
        .collect();
    let (tx, rx) = mpsc::channel();
    let t0 = Instant::now();
    for &srv in &srvs {
        let tx_c = tx.clone();
        rt.spawn_stateful(
            (0u64, 0u64, Option::<u64>::None, srv, tx_c),
            move |(k, last, active_tok, target, done_tx), ctx| loop {
                if let Some(tok) = *active_tok {
                    match ctx.poll_gen_call::<u64>(tok, Timeout::Infinity) {
                        CallPoll::Ready(v) => {
                            *last = v;
                            *active_tok = None;
                            *k += 1;
                            if *k >= per_caller {
                                let _ = done_tx.send(*last);
                                return StepOutcome::Exited {
                                    reason: ExitReason::Normal,
                                    reds_used: ctx.reds_used(),
                                };
                            }
                        }
                        CallPoll::Park(ms) => {
                            return StepOutcome::WaitCall {
                                timeout_ms: ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        CallPoll::TimedOut | CallPoll::ServerExited(_) => unreachable!(),
                    }
                }
                if ctx.reds_left() <= 0 {
                    return StepOutcome::Yielded {
                        reds_used: ctx.reds_used(),
                    };
                }
                let tok = ctx.start_gen_call(*target, 0, 1u64).expect("live server");
                *active_tok = Some(tok);
            },
        )
        .unwrap();
    }
    let mut sum = 0u64;
    for _ in 0..servers {
        sum += rx.recv_timeout(Duration::from_secs(15)).unwrap();
    }
    let elapsed = t0.elapsed();
    assert_eq!(sum, servers as u64 * per_caller);
    for srv in srvs {
        rt.exit(Pid::INVALID, srv, ExitReason::Kill);
    }
    (servers as f64 * per_caller as f64) / elapsed.as_secs_f64()
}

// 4. MPSC `!` Burst (8 pairs × 40,000 = 320,000 typed 24B `Order` messages)
#[derive(Clone, Copy)]
struct OrderMsg(u64, u64, u64);

fn run_mpsc_burst_once(rt: &ProcRuntime, pairs: usize, per_pair: u64) -> f64 {
    let (tx, rx) = mpsc::channel();
    let sinks: Vec<Pid> = (0..pairs)
        .map(|_| {
            let tx_s = tx.clone();
            rt.spawn_stateful((0u64, 0u64, tx_s), move |(cnt, vol, done_tx), ctx| loop {
                match ctx.receive_selective(
                    None,
                    Timeout::Infinity,
                    |e| e.peek::<OrderMsg>().is_some(),
                    |e| e.try_take::<OrderMsg>().unwrap(),
                ) {
                    ReceivePoll::Matched(OrderMsg(id, price, qty)) => {
                        *cnt += 1;
                        *vol = vol.wrapping_add(price * qty + (id & 1));
                        if *cnt >= per_pair {
                            let _ = done_tx.send((*cnt, *vol));
                            return StepOutcome::Exited {
                                reason: ExitReason::Normal,
                                reds_used: ctx.reds_used(),
                            };
                        }
                    }
                    ReceivePoll::YieldBudget => {
                        return StepOutcome::Yielded {
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::Park(ms) => {
                        return StepOutcome::WaitReceive {
                            timeout_ms: ms,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::TimedOut => unreachable!(),
                }
            })
            .unwrap()
        })
        .collect();

    let t0 = Instant::now();
    for &sink in &sinks {
        rt.spawn_stateful((0u64, sink), move |(i, target), ctx| {
            while *i < per_pair {
                if ctx.reds_left() <= 0 {
                    return StepOutcome::Yielded {
                        reds_used: ctx.reds_used(),
                    };
                }
                let n = *i;
                ctx.send(*target, OrderMsg(n, 100 + (n & 15), 1 + (n & 3)));
                *i += 1;
            }
            StepOutcome::Exited {
                reason: ExitReason::Normal,
                reds_used: ctx.reds_used(),
            }
        })
        .unwrap();
    }

    let mut total = 0u64;
    for _ in 0..pairs {
        let (c, _) = rx.recv_timeout(Duration::from_secs(15)).unwrap();
        total += c;
    }
    let elapsed = t0.elapsed();
    assert_eq!(total, pairs as u64 * per_pair);
    total as f64 / elapsed.as_secs_f64()
}

// 5. 256-Process Token Ring (128,000 hops: `Infinity` zero-timer vs `after 5000` `reschedule_in_place`)
fn run_ring_once(rt: &ProcRuntime, nodes: usize, rounds: u64, timed: bool) -> f64 {
    let (tx, rx) = mpsc::channel();
    let timeout = if timed {
        Timeout::Ms(5_000)
    } else {
        Timeout::Infinity
    };

    let tail = rt
        .spawn_stateful(
            (Option::<Pid>::None, tx),
            move |(next_opt, done_tx), ctx| loop {
                if next_opt.is_none() {
                    match ctx.receive_selective(
                        None,
                        Timeout::Infinity,
                        |e| e.peek::<Pid>().is_some(),
                        |e| e.try_take::<Pid>().unwrap(),
                    ) {
                        ReceivePoll::Matched(nxt) => *next_opt = Some(nxt),
                        ReceivePoll::Park(ms) => {
                            return StepOutcome::WaitReceive {
                                timeout_ms: ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        _ => {
                            return StepOutcome::Yielded {
                                reds_used: ctx.reds_used(),
                            };
                        }
                    }
                }
                let nxt = next_opt.unwrap();
                match ctx.receive_selective(
                    None,
                    timeout,
                    |e| e.peek::<u64>().is_some(),
                    |e| e.try_take::<u64>().unwrap(),
                ) {
                    ReceivePoll::Matched(0) => {
                        let _ = done_tx.send(());
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::Matched(rem) => {
                        ctx.send(nxt, rem - 1);
                    }
                    ReceivePoll::YieldBudget => {
                        return StepOutcome::Yielded {
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::Park(ms) => {
                        return StepOutcome::WaitReceive {
                            timeout_ms: ms,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::TimedOut => unreachable!(),
                }
            },
        )
        .unwrap();

    let mut cur = tail;
    for _ in 1..nodes {
        let nxt = cur;
        cur = rt
            .spawn_stateful(nxt, move |next_pid, ctx| loop {
                match ctx.receive_selective(
                    None,
                    timeout,
                    |e| e.peek::<u64>().is_some(),
                    |e| e.try_take::<u64>().unwrap(),
                ) {
                    ReceivePoll::Matched(0) => {
                        ctx.send(*next_pid, 0u64);
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::Matched(rem) => {
                        ctx.send(*next_pid, rem - 1);
                    }
                    ReceivePoll::YieldBudget => {
                        return StepOutcome::Yielded {
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::Park(ms) => {
                        return StepOutcome::WaitReceive {
                            timeout_ms: ms,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::TimedOut => unreachable!(),
                }
            })
            .unwrap();
    }
    rt.send(tail, cur);

    let total_hops = nodes as u64 * rounds;
    let t0 = Instant::now();
    rt.send(cur, total_hops);
    rx.recv_timeout(Duration::from_secs(15)).unwrap();
    total_hops as f64 / t0.elapsed().as_secs_f64()
}

// 6. Selective `receive` `^ref` Bookmark Jump vs Linear Scan over 2,048-msg Backlog (5,000 cycles)
#[derive(Clone, Copy)]
struct BacklogNoise(#[allow(dead_code)] u64);
#[derive(Clone, Copy)]
struct RefReply(u64, u64);

fn run_bookmark_vs_scan_once(
    rt: &ProcRuntime,
    backlog: u64,
    iters: u64,
    use_bookmark: bool,
) -> f64 {
    let (tx, rx) = mpsc::channel();
    let responder = rt
        .spawn_stateful((), |_, ctx| loop {
            match ctx.receive_selective(
                None,
                Timeout::Infinity,
                |e| e.peek::<(Pid, u64)>().is_some(),
                |e| e.try_take::<(Pid, u64)>().unwrap(),
            ) {
                ReceivePoll::Matched((caller, r)) => {
                    if r == u64::MAX {
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ctx.send(caller, RefReply(r, 1));
                }
                ReceivePoll::YieldBudget => {
                    return StepOutcome::Yielded {
                        reds_used: ctx.reds_used(),
                    };
                }
                ReceivePoll::Park(ms) => {
                    return StepOutcome::WaitReceive {
                        timeout_ms: ms,
                        reds_used: ctx.reds_used(),
                    };
                }
                ReceivePoll::TimedOut => unreachable!(),
            }
        })
        .unwrap();

    rt.spawn_stateful(
        (false, 0u64, 0u64, Option::<u64>::None, Instant::now(), tx),
        move |(seeded, idx, sum, pending_ref, t0, done_tx), ctx| {
            if !*seeded {
                let me = ctx.self_pid();
                for b in 0..backlog {
                    ctx.send(me, BacklogNoise(b));
                }
                *seeded = true;
                *t0 = Instant::now();
            }
            loop {
                if let Some(r) = *pending_ref {
                    let mark = if use_bookmark { Some(r) } else { None };
                    match ctx.receive_selective(
                        mark,
                        Timeout::Infinity,
                        |e| e.peek::<RefReply>().is_some_and(|rep| rep.0 == r),
                        |e| e.try_take::<RefReply>().unwrap().1,
                    ) {
                        ReceivePoll::Matched(v) => {
                            *sum += v;
                            *pending_ref = None;
                            *idx += 1;
                            if *idx >= iters {
                                let elapsed = t0.elapsed().as_secs_f64();
                                ctx.send(responder, (ctx.self_pid(), u64::MAX));
                                let _ = done_tx.send((*sum, elapsed));
                                return StepOutcome::Exited {
                                    reason: ExitReason::Normal,
                                    reds_used: ctx.reds_used(),
                                };
                            }
                        }
                        ReceivePoll::YieldBudget => {
                            return StepOutcome::Yielded {
                                reds_used: ctx.reds_used(),
                            };
                        }
                        ReceivePoll::Park(ms) => {
                            return StepOutcome::WaitReceive {
                                timeout_ms: ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        ReceivePoll::TimedOut => unreachable!(),
                    }
                }
                if ctx.reds_left() <= 0 {
                    return StepOutcome::Yielded {
                        reds_used: ctx.reds_used(),
                    };
                }
                let r = if use_bookmark {
                    ctx.make_ref()
                } else {
                    10_000 + *idx
                };
                ctx.send(responder, (ctx.self_pid(), r));
                *pending_ref = Some(r);
            }
        },
    )
    .unwrap();

    let (sum, elapsed) = rx.recv_timeout(Duration::from_secs(15)).unwrap();
    assert_eq!(sum, iters);
    iters as f64 / elapsed
}

fn main() {
    let workers: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(2);

    bench_resident_1m(workers);

    let mut rt = ProcRuntime::start(ProcConfig {
        workers,
        max_processes: 262_144,
        max_biz_timers: 65_536,
        save_queue_warn_threshold: 4096,
    });

    let mut churn_samples = Vec::with_capacity(5);
    let mut call_samples = Vec::with_capacity(5);
    let mut burst_samples = Vec::with_capacity(5);
    let mut ring_inf_samples = Vec::with_capacity(5);
    let mut ring_timed_samples = Vec::with_capacity(5);
    let mut bm_samples = Vec::with_capacity(5);
    let mut scan_samples = Vec::with_capacity(5);

    for _ in 0..5 {
        churn_samples.push(run_spawn_churn_once(&rt, 8, 5_000));
        call_samples.push(run_gs_call_once(&rt, 8, 25_000));
        burst_samples.push(run_mpsc_burst_once(&rt, 8, 40_000));
        ring_inf_samples.push(run_ring_once(&rt, 256, 500, false));
        ring_timed_samples.push(run_ring_once(&rt, 256, 500, true));
        bm_samples.push(run_bookmark_vs_scan_once(&rt, 2048, 5_000, true));
        scan_samples.push(run_bookmark_vs_scan_once(&rt, 2048, 5_000, false));
    }

    let churn_med = median_f64(churn_samples);
    let call_med = median_f64(call_samples);
    let burst_med = median_f64(burst_samples);
    let ring_inf_med = median_f64(ring_inf_samples);
    let ring_timed_med = median_f64(ring_timed_samples);
    let bm_med = median_f64(bm_samples);
    let scan_med = median_f64(scan_samples);

    println!(
        "{{\"runtime\":\"cel_proc\",\"workers\":{workers},\"trials\":5,\"spawn_churn_ops_s\":{:.1},\"gs_sync_call_ops_s\":{:.1},\"mpsc_burst_msgs_s\":{:.1},\"ring_inf_hops_s\":{:.1},\"ring_timed_hops_s\":{:.1},\"bookmark_2048backlog_ops_s\":{:.1},\"scan_2048backlog_ops_s\":{:.1},\"bookmark_speedup_x\":{:.2}}}",
        churn_med,
        call_med,
        burst_med,
        ring_inf_med,
        ring_timed_med,
        bm_med,
        scan_med,
        bm_med / scan_med
    );

    rt.shutdown();
}
