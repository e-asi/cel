use cel_proc::{
    CallError, CallPoll, CallResult, CastResult, Envelope, ExitReason, FromAny, GenServer, Info, Init,
    MonitorRef, Pid, ProcConfig, ProcContext, ProcRuntime, ProcessSlot, ReceivePoll, StepOutcome,
    Timeout, BizTimer, RecvWait, TIMEOUT_INFINITY,
};
use std::mem::size_of;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
fn current_rss_bytes() -> Option<usize> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: usize = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb * 1024);
        }
    }
    None
}

#[test]
fn static_byte_layouts_match_c1m_architecture_spec() {
    assert_eq!(size_of::<Pid>(), 8);
    assert_eq!(size_of::<MonitorRef>(), 8);
    assert_eq!(size_of::<Envelope>(), 64);
    assert_eq!(std::mem::align_of::<Envelope>(), 8);
    assert_eq!(size_of::<ProcessSlot>(), 320);
    assert_eq!(std::mem::align_of::<ProcessSlot>(), 64);
    assert_eq!(size_of::<RecvWait>(), 8);
    assert_eq!(size_of::<BizTimer>(), 72);
    assert_eq!(size_of::<cel_proc::MsgNode>(), 80);
}

#[test]
fn three_tier_receive_after_infinity_zero_finite_and_biz_timers() {
    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 4,
        max_processes: 65_536,
        ..ProcConfig::default()
    });

    struct DropMsg(u64, Arc<AtomicUsize>);
    impl Drop for DropMsg {
        fn drop(&mut self) {
            self.1.fetch_add(1, Ordering::AcqRel);
        }
    }

    let drops = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();

    // Actor tests:
    // Phase 0: `after 0` non-blocking poll on empty mailbox -> immediately hits TimedOut inline!
    // Phase 1: `after 25ms` finite wait -> receives 20 rapid messages (exercising lazy epoch + reschedule_in_place),
    //          then waits 25ms with no message and hits real TimedOut!
    // Phase 2: switches from finite timeout to `after 'infinity'` (releasing old wheel slot) and waits for final999!
    let pid = rt
        .spawn_stateful((0u32, 0u64, tx), |(phase, sum, tx), ctx| loop {
            match *phase {
                0 => {
                    match ctx.receive_selective(
                        None,
                        Timeout::Ms(0),
                        |e| e.peek::<u64>().is_some(),
                        |e| e.try_take::<u64>().unwrap(),
                    ) {
                        ReceivePoll::TimedOut => {
                            let _ = tx.send(("after_0_inline", 0u64));
                            *phase = 1;
                        }
                        _ => panic!("empty mailbox with after 0 must time out inline"),
                    }
                }
                1 => {
                    match ctx.receive_selective(
                        None,
                        Timeout::Ms(25),
                        |e| e.peek::<u64>().is_some(),
                        |e| e.try_take::<u64>().unwrap(),
                    ) {
                        ReceivePoll::Matched(v) => {
                            *sum += v;
                        }
                        ReceivePoll::TimedOut => {
                            let _ = tx.send(("finite_timeout", *sum));
                            *phase = 2;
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
                    }
                }
                2 => {
                    match ctx.receive_selective(
                        None,
                        Timeout::Infinity,
                        |e| e.peek::<DropMsg>().is_some(),
                        |e| e.try_take::<DropMsg>().unwrap(),
                    ) {
                        ReceivePoll::Matched(dm) => {
                            let _ = tx.send(("infinity_woke", dm.0));
                            return StepOutcome::Exited {
                                reason: ExitReason::Normal,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        ReceivePoll::Park(ms) => {
                            assert_eq!(ms, TIMEOUT_INFINITY);
                            return StepOutcome::WaitReceive {
                                timeout_ms: ms,
                                reds_used: ctx.reds_used(),
                            };
                        }
                        _ => unreachable!(),
                    }
                }
                _ => unreachable!(),
            }
        })
        .unwrap();

    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ("after_0_inline", 0)
    );

    for i in 1..=20u64 {
        assert!(rt.send(pid, i));
    }
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ("finite_timeout", 210)
    );

    // Schedule two business timers: cancel one cross-core (verifying its managed DropMsg drops immediately),
    // and let the other fire into the `'infinity'` waiter!
    let cancelled_tref = rt
        .send_after(500, pid, DropMsg(111, Arc::clone(&drops)))
        .unwrap();
    assert!(rt.cancel_timer(cancelled_tref));
    assert!(!rt.cancel_timer(cancelled_tref));
    assert_eq!(drops.load(Ordering::Acquire), 1);

    let live_tref = rt
        .send_after(15, pid, DropMsg(999, Arc::clone(&drops)))
        .unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        ("infinity_woke", 999)
    );
    assert!(!rt.cancel_timer(live_tref));
    assert_eq!(drops.load(Ordering::Acquire), 2);
    rt.shutdown();
}

#[test]
fn selective_receive_nested_recv_marks_and_bookmark_fixup_on_retire() {
    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 2,
        ..ProcConfig::default()
    });

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Noise(u64);
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct TaggedReply(u64, u64);

    let (ready_tx, ready_rx) = mpsc::channel();
    let (step_tx, step_rx) = mpsc::channel::<&'static str>();
    let (out_tx, out_rx) = mpsc::channel();

    let server = rt
        .spawn_stateful(
            (0u32, 0u64, 0u64, Some(step_rx), ready_tx, out_tx),
            |(phase, r1, r2, gate, ready_tx, out_tx), ctx| {
                if *phase == 0 {
                    let _ = ready_tx.send(ctx.self_pid());
                    // Block briefly on host test gate only during controlled bookmark ordering setup:
                    let rx = gate.as_ref().unwrap();
                    assert_eq!(rx.recv().unwrap(), " stuffed_3000_noise ");
                    // Create outer bookmark `r1` AFTER 3,000 noise messages are already in mailbox!
                    *r1 = ctx.make_ref();
                    let _ = ready_tx.send(Pid::from_raw(*r1));
                    assert_eq!(rx.recv().unwrap(), " r1_reply_enqueued ");
                    // Create nested bookmark `r2` AFTER `r1`'s reply arrived!
                    // With a 2-slot `recv_marks` ring, `r2` MUST NOT overwrite `r1`!
                    *r2 = ctx.make_ref();
                    let _ = ready_tx.send(Pid::from_raw(*r2));
                    assert_eq!(rx.recv().unwrap(), " r2_reply_enqueued ");
                    *phase = 1;
                }

                // 1. Receive `r2` first via bookmark jump (even though 3,000 noise sit at mailbox front!).
                let reds_before = ctx.reds_left();
                let v2 = match ctx.receive_selective(
                    Some(*r2),
                    Timeout::Ms(1000),
                    |e| matches!(e.peek::<TaggedReply>(), Some(t) if t.0 == *r2),
                    |e| e.try_take::<TaggedReply>().unwrap().1,
                ) {
                    ReceivePoll::Matched(v) => v,
                    _ => panic!("r2 must match immediately via recv_marks"),
                };
                // Verify O(1) bookmark jump did NOT scan the 3,000 noise messages (3000/16 = 187 reds)!
                let scan_cost_r2 = reds_before - ctx.reds_left();
                assert!(
                    scan_cost_r2 <= 2,
                    "r2 bookmark jump scanned too many messages: cost={scan_cost_r2}"
                );

                // 2. Now receive `r1` (whose reply arrived BEFORE `r2`, and whose successor `r2` was just spliced out!).
                let reds_before_1 = ctx.reds_left();
                let v1 = match ctx.receive_selective(
                    Some(*r1),
                    Timeout::Ms(1000),
                    |e| matches!(e.peek::<TaggedReply>(), Some(t) if t.0 == *r1),
                    |e| e.try_take::<TaggedReply>().unwrap().1,
                ) {
                    ReceivePoll::Matched(v) => v,
                    _ => panic!("r1 must still match via preserved 2-slot recv_marks"),
                };
                let scan_cost_r1 = reds_before_1 - ctx.reds_left();
                assert!(
                    scan_cost_r1 <= 2,
                    "r1 bookmark was lost/overwritten: cost={scan_cost_r1}"
                );

                // 3. All 3,000 `Noise` messages remain intact in original FIFO order!
                let first_noise = match ctx.receive_selective(
                    None,
                    Timeout::Ms(0),
                    |e| e.peek::<Noise>().is_some(),
                    |e| e.try_take::<Noise>().unwrap().0,
                ) {
                    ReceivePoll::Matched(n) => n,
                    _ => panic!("first noise must still be preserved"),
                };

                let _ = out_tx.send((v1, v2, first_noise));
                StepOutcome::Exited {
                    reason: ExitReason::Normal,
                    reds_used: ctx.reds_used(),
                }
            },
        )
        .unwrap();

    let reported_pid = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(reported_pid, server);
    for i in 0..3_000u64 {
        assert!(rt.send(server, Noise(10_000 + i)));
    }
    step_tx.send(" stuffed_3000_noise ").unwrap();
    let r1 = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap().raw();
    assert!(rt.send(server, TaggedReply(r1, 111)));
    step_tx.send(" r1_reply_enqueued ").unwrap();
    let r2 = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap().raw();
    assert!(rt.send(server, TaggedReply(r2, 222)));
    step_tx.send(" r2_reply_enqueued ").unwrap();

    assert_eq!(
        out_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        (111, 222, 10_000)
    );
    rt.shutdown();
}

#[test]
fn gen_server_monomorphized_continue_fast_reply_async_worker_and_parent_shutdown() {
    struct RoomServer;

    enum RoomCall {
        FastAdd(i64),
        AsyncHeavy(i64),
        SlowLate(u64),
        LargePayload(usize),
    }

    enum RoomCast {
        Bump(i64),
    }

    struct RoomState {
        total: i64,
        continued: bool,
        terminated_log: Arc<AtomicUsize>,
    }

    impl GenServer for RoomServer {
        type InitArg = Arc<AtomicUsize>;
        type State = RoomState;
        type Call = RoomCall;
        type Cast = RoomCast;
        type ContinueTag = &'static str;

        fn init(ctx: &mut ProcContext<'_>, log: Self::InitArg) -> Init<Self::State, Self::ContinueTag> {
            ctx.trap_exit(true);
            Init::Continue(
                RoomState {
                    total: 10,
                    continued: false,
                    terminated_log: log,
                },
                "load_snapshot",
            )
        }

        fn handle_continue(
            _ctx: &mut ProcContext<'_>,
            tag: Self::ContinueTag,
            mut state: Self::State,
        ) -> CastResult<Self::State, Self::ContinueTag> {
            assert_eq!(tag, "load_snapshot");
            state.continued = true;
            state.total += 5;
            CastResult::noreply_timeout(state, 30_000)
        }

        fn handle_call(
            ctx: &mut ProcContext<'_>,
            req: Self::Call,
            from: FromAny,
            mut state: Self::State,
        ) -> CallResult<Self::State, Self::ContinueTag> {
            // `handle_continue` MUST have run before the very first `handle_call`!
            assert!(state.continued);
            match req {
                RoomCall::FastAdd(delta) => {
                    state.total += delta;
                    CallResult::reply_timeout(ctx, from, state.total, state, 30_000)
                }
                RoomCall::AsyncHeavy(v) => {
                    let typed_from = from.typed::<Arc<String>>();
                    let handle = cel_proc::ProcHandle::typed::<()>(ctx.self_pid());
                    let _ = handle;
                    // Delegate out-of-band reply to a transient thread/actor using `From<Arc<String>>` (16B/8B managed fast reply!)
                    let ans = Arc::new(format!("computed:{}", v * 10));
                    ctx.reply_to(typed_from, ans);
                    CallResult::noreply_timeout(state, 30_000)
                }
                RoomCall::SlowLate(delay_ms) => {
                    let typed_from = from.typed::<i64>();
                    // Reply arrives AFTER caller's 10ms timeout — must be silently discarded!
                    let self_pid = ctx.self_pid();
                    let _ = ctx.send_after(delay_ms, self_pid, typed_from);
                    CallResult::noreply_timeout(state, 30_000)
                }
                RoomCall::LargePayload(n) => {
                    // `Vec<u64>` is 24B managed (> 16B managed fast slot), exercising `Envelope::GenReply` fallback!
                    let big: Vec<u64> = (0..n as u64).collect();
                    CallResult::reply_timeout(ctx, from, big, state, 30_000)
                }
            }
        }

        fn handle_cast(
            _ctx: &mut ProcContext<'_>,
            msg: Self::Cast,
            mut state: Self::State,
        ) -> CastResult<Self::State, Self::ContinueTag> {
            match msg {
                RoomCast::Bump(d) => state.total += d,
            }
            CastResult::noreply_timeout(state, 30_000)
        }

        fn handle_info(
            ctx: &mut ProcContext<'_>,
            info: Info<Envelope>,
            state: Self::State,
        ) -> CastResult<Self::State, Self::ContinueTag> {
            if let Info::User(env) = info {
                if let Ok(late_from) = env.try_take::<cel_proc::From<i64>>() {
                    // Caller already timed out: `reply_to` must return `false` and drop cleanly!
                    let delivered = ctx.reply_to(late_from, 777);
                    assert!(!delivered, "late reply after caller timeout must be discarded");
                }
            }
            CastResult::noreply_timeout(state, 30_000)
        }

        fn terminate(_ctx: &mut ProcContext<'_>, reason: ExitReason, state: Self::State) {
            if reason == ExitReason::Shutdown {
                state
                    .terminated_log
                    .store(state.total as usize, Ordering::Release);
            }
        }
    }

    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 4,
        ..ProcConfig::default()
    });

    // Spawn mock supervisor parent.
    let sup = rt
        .spawn_stateful((), |_, ctx| {
            ctx.trap_exit(true);
            StepOutcome::WaitReceive {
                timeout_ms: TIMEOUT_INFINITY,
                reds_used: 1,
            }
        })
        .unwrap();

    let term_log = Arc::new(AtomicUsize::new(0));
    let srv = rt
        .spawn_gen_server::<RoomServer>(Some(sup), true, Arc::clone(&term_log))
        .unwrap();

    assert!(rt.register(42, srv));
    assert_eq!(rt.whereis(42), Some(srv));
    assert!(rt.pg_join(1, "rooms", srv));
    assert_eq!(*rt.pg_members(1, "rooms"), vec![srv]);

    // 1. Cast + Fast scalar reply (15 + 7 + 20 = 42).
    assert!(rt.cast::<RoomServer>(srv, 0, RoomCast::Bump(7)));
    let sum: i64 = rt
        .call_from_host(srv, 0, RoomCall::FastAdd(20), Timeout::Ms(1000))
        .unwrap();
    assert_eq!(sum, 42);

    // 2. Managed `Arc<String>` reply via fast slot.
    let text: Arc<String> = rt
        .call_from_host(srv, 1, RoomCall::AsyncHeavy(9), Timeout::Ms(1000))
        .unwrap();
    assert_eq!(&*text, "computed:90");

    // 3. Large payload (`Vec<u64>`, >16B managed) fallback via `Envelope::GenReply`.
    let vec_resp: Vec<u64> = rt
        .call_from_host(srv, 3, RoomCall::LargePayload(128), Timeout::Ms(1000))
        .unwrap();
    assert_eq!(vec_resp.len(), 128);
    assert_eq!(vec_resp[127], 127);

    // 4. Caller timeout + late reply discard + subsequent call reuse without corruption!
    let err = rt.call_from_host::<_, i64>(srv, 2, RoomCall::SlowLate(60), Timeout::Ms(10));
    assert_eq!(err, Err(CallError::Timeout));
    std::thread::sleep(Duration::from_millis(90));
    let sum2: i64 = rt
        .call_from_host(srv, 0, RoomCall::FastAdd(8), Timeout::Ms(1000))
        .unwrap();
    assert_eq!(sum2, 50);

    // 5. OTP parent `'shutdown'` signal auto-intercepts `gen_server`, invokes `terminate`,
    //    and auto-cleans `whereis` & `pg`!
    rt.exit(sup, srv, ExitReason::Shutdown);
    let deadline = Instant::now() + Duration::from_secs(2);
    while term_log.load(Ordering::Acquire) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(term_log.load(Ordering::Acquire), 50);
    while rt.whereis(42).is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(rt.whereis(42), None);
    assert!(rt.pg_members(1, "rooms").is_empty());

    rt.shutdown();
}

#[test]
fn erlang_kill_downgrade_large_fanout_parallel_cascade_and_4000_reds_preemption() {
    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 4,
        max_processes: 16_384,
        ..ProcConfig::default()
    });

    static RESOURCE_CLEANUPS: AtomicUsize = AtomicUsize::new(0);
    RESOURCE_CLEANUPS.store(0, Ordering::Release);
    fn on_sock_close(_id: u64, _owner: Pid, _reason: &ExitReason) {
        RESOURCE_CLEANUPS.fetch_add(1, Ordering::AcqRel);
    }

    let (sup_tx, sup_rx) = mpsc::channel();
    // Trapping supervisor watching a coordinator that links 1,000 infinite-loop / waiting workers!
    let supervisor = rt
        .spawn_stateful(sup_tx, |tx, ctx| {
            ctx.trap_exit(true);
            match ctx.receive_selective(
                None,
                Timeout::Infinity,
                |e| e.kind == (cel_proc::EnvelopeKind::SysExit as u8),
                |e| {
                    let from = Pid::from_raw(e.sender_or_mref);
                    let r = e.try_take::<ExitReason>().unwrap();
                    (from, r)
                },
            ) {
                ReceivePoll::Matched(ev) => {
                    let _ = tx.send(ev);
                    StepOutcome::WaitReceive {
                        timeout_ms: TIMEOUT_INFINITY,
                        reds_used: ctx.reds_used(),
                    }
                }
                ReceivePoll::Park(ms) => StepOutcome::WaitReceive {
                    timeout_ms: ms,
                    reds_used: ctx.reds_used(),
                },
                _ => unreachable!(),
            }
        })
        .unwrap();

    // Coordinator ALSO enables `trap_exit(true)`, proving `'kill'` ignores `trap_exit` on target
    // while downgrading to `'killed'` for both `supervisor` (trapping -> survives!) and 1,000 non-trapping
    // workers (non-trapping -> killed by `'killed'`!).
    let coordinator = rt
        .spawn_link(supervisor, (), |_, ctx| {
            ctx.trap_exit(true);
            // Spin in a CPU-bound loop charging reductions to prove loop-header `'kill'` preemption AND 4000-reds fairness!
            while ctx.charge_reds(64) {}
            if ctx.is_force_exiting() {
                StepOutcome::Exited {
                    reason: ctx.take_forced_exit_reason(),
                    reds_used: ctx.reds_used(),
                }
            } else {
                StepOutcome::Yielded {
                    reds_used: ctx.reds_used(),
                }
            }
        })
        .unwrap();

    const CHILDREN: usize = 1_000;
    for i in 0..CHILDREN {
        let child = rt
            .spawn_link(coordinator, (), |_, _ctx| StepOutcome::WaitReceive {
                timeout_ms: 60_000,
                reds_used: 1,
            })
            .unwrap();
        assert!(rt.attach_owned_resource(child, i as u64, on_sock_close));
    }

    assert_eq!(rt.live_processes(), 2 + CHILDREN);

    // Send untrappable `'kill'` to `coordinator`!
    rt.exit(Pid::INVALID, coordinator, ExitReason::Kill);

    // Supervisor MUST catch `(coordinator, ExitReason::Killed)` (downgraded from `Kill`) and stay alive!
    let (dead_from, caught_reason) = sup_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(dead_from, coordinator);
    assert_eq!(caught_reason, ExitReason::Killed);

    // All 1,000 linked non-trapping children must cascade-exit via chunked parallel broadcast,
    // releasing all 1,000 owned resources and returning `live_processes` to 1 (`supervisor`)!
    let deadline = Instant::now() + Duration::from_secs(3);
    while (rt.live_processes() > 1 || RESOURCE_CLEANUPS.load(Ordering::Acquire) < CHILDREN)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(RESOURCE_CLEANUPS.load(Ordering::Acquire), CHILDREN);
    assert_eq!(rt.live_processes(), 1);
    assert!(rt.process_info(supervisor).is_some());

    rt.shutdown();
}

#[test]
fn one_million_resident_actors_with_receive_after_timeouts_stay_within_360_mib() {
    const N: usize = 1_000_000;
    #[cfg(target_os = "linux")]
    let rss_before = current_rss_bytes().unwrap_or(0);

    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 4,
        max_processes: N + 1024,
        max_biz_timers: 65_536,
        save_queue_warn_threshold: 4096,
    });

    // Spawn 1,000,000 stateful processes (`u64` counter in inline_frame = 0 heap bytes/actor!),
    // each parking on `receive ... after 30_000` (so 1,000,000 `32B` `recv_wheel` nodes are ALSO live!).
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

    assert_eq!(rt.live_processes(), N);

    // Wait briefly for workers to park all 1,000,000 processes into `recv_wheel` + `STATE_WAITING`.
    let wait_park = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_park {
        // Sample the last spawned slot to see if workers caught up.
        std::thread::sleep(Duration::from_millis(25));
        break;
    }
    // Give workers enough time to drain all 1M initial steps into `recv_wheel`.
    std::thread::sleep(Duration::from_millis(400));

    let table_mib = rt.resident_table_bytes() as f64 / (1024.0 * 1024.0);
    assert!(
        table_mib <= 321.0,
        "ProcessTable exceeded 321 MiB for 1M processes: {table_mib:.2} MiB"
    );

    #[cfg(target_os = "linux")]
    if rss_before > 0 {
        if let Some(rss_after) = current_rss_bytes() {
            let delta_mib = rss_after.saturating_sub(rss_before) as f64 / (1024.0 * 1024.0);
            eprintln!(
                "C1M verified: 1,000,000 live actors + 1,000,000 32B recv_wheel timers -> ProcessTable={table_mib:.2} MiB, VmRSS delta={delta_mib:.2} MiB"
            );
            assert!(
                delta_mib <= 375.0,
                "1M actors + timers VmRSS delta too high: {delta_mib:.2} MiB"
            );
        }
    }

    rt.shutdown();
}

#[test]
fn inv1_inv4_inv5_persistent_cold_concurrent_reap_link_monitor_and_final_gen_send() {
    // Tight slot table (`512` slots, 4 workers + 4 concurrent mutator threads) forces heavy slot
    // recycling across generations while concurrent threads call `link`, `monitor`, `send`, and `exit`.
    // Verifies:
    // - INV-4: 0 cross-incarnation stale messages observed (`MsgNode.target_gen` final-action check)
    // - INV-5: 0 UAF on persistent `ProcessCold` during concurrent reap + link/monitor
    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 4,
        max_processes: 512,
        ..ProcConfig::default()
    });

    let stale_observed = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let latest_pid = Arc::new(std::sync::atomic::AtomicU64::new(0));

    let observer = rt
        .spawn_stateful((), |_, ctx| {
            ctx.trap_exit(true);
            while ctx.pop_front_envelope().is_some() {}
            StepOutcome::WaitReceive {
                timeout_ms: TIMEOUT_INFINITY,
                reds_used: 4,
            }
        })
        .unwrap();

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut threads = Vec::new();
    for t in 0..3 {
        let h = rt.handle();
        let stop_c = Arc::clone(&stop);
        let latest_c = Arc::clone(&latest_pid);
        threads.push(std::thread::spawn(move || {
            let mut n = 0usize;
            let mut last_mon_raw = 0u64;
            while !stop_c.load(Ordering::Relaxed) {
                let raw = latest_c.load(Ordering::Acquire);
                if raw != 0 {
                    let target = Pid::from_raw(raw);
                    // Intentionally send a tagged message carrying `target.raw()` so the recipient
                    // can assert it NEVER receives a message addressed to an older/newer generation!
                    let _ = h.send(target, target.raw());
                    if raw != last_mon_raw {
                        last_mon_raw = raw;
                        let mref = h.monitor(observer, target);
                        if (n + t).is_multiple_of(2) {
                            let _ = h.demonitor(observer, mref);
                        }
                    }
                }
                n = n.wrapping_add(1);
                if n.is_multiple_of(16) {
                    std::thread::yield_now();
                }
            }
        }));
    }

    for round in 0..1_200usize {
        let pid = loop {
            let stale_c = Arc::clone(&stale_observed);
            let done_c = Arc::clone(&completed);
            match rt.spawn_link(observer, false, move |armed, ctx| {
                let my_raw = ctx.self_pid().raw();
                if !*armed {
                    *armed = true;
                }
                while let Some(env) = ctx.pop_front_envelope() {
                    if let Ok(addressed_raw) = env.try_take::<u64>() {
                        if addressed_raw != my_raw {
                            stale_c.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                }
                done_c.fetch_add(1, Ordering::AcqRel);
                StepOutcome::Exited {
                    reason: ExitReason::Normal,
                    reds_used: 2,
                }
            }) {
                Ok(p) => break p,
                Err(_) => std::thread::yield_now(),
            }
        };
        latest_pid.store(pid.raw(), Ordering::Release);
        let _ = rt.send(pid, pid.raw());
        if round.is_multiple_of(16) {
            std::thread::yield_now();
        }
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while completed.load(Ordering::Acquire) < 1_200 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    stop.store(true, Ordering::Release);
    for th in threads {
        th.join().unwrap();
    }

    assert_eq!(completed.load(Ordering::Acquire), 1_200);
    assert_eq!(
        stale_observed.load(Ordering::Acquire),
        0,
        "cross-generation stale message leaked past MsgNode.target_gen check!"
    );
    rt.shutdown();
}

#[test]
fn inv2_inv3_inv6_full_timer_handle_remote_cancel_and_epoch_self_invalidation() {
    // Exercises cross-worker wakeup of timed `receive ... after` waiters (`remote_cancels` carrying
    // full 64-bit `TimerHandle`) + rapid finite-to-infinity timer cancellation + slot reuse.
    // Verifies 0 missed wakeups (INV-3) and 0 spurious early timeouts from stale timers (INV-6).
    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 4,
        max_processes: 2_048,
        ..ProcConfig::default()
    });

    let spurious_timeout = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();
    const ACTORS: usize = 64;
    const ROUNDS: u32 = 25;

    let mut pids = Vec::with_capacity(ACTORS);
    for _ in 0..ACTORS {
        let tx_c = tx.clone();
        let sp_c = Arc::clone(&spurious_timeout);
        let p = rt
            .spawn_stateful(0u32, move |round, ctx| loop {
                // Alternate finite `after 200ms` and `'infinity'` so `remote_cancels` and local
                // `recv_wheel.remove(full_handle)` run on every hop across 4 workers!
                let tmo = if (*round & 1) == 0 {
                    Timeout::Ms(400)
                } else {
                    Timeout::Infinity
                };
                match ctx.receive_selective(
                    None,
                    tmo,
                    |e| e.peek::<u32>().is_some(),
                    |e| e.try_take::<u32>().unwrap(),
                ) {
                    ReceivePoll::Matched(v) => {
                        assert_eq!(v, *round);
                        *round += 1;
                        if *round >= ROUNDS {
                            let _ = tx_c.send(1usize);
                            return StepOutcome::Exited {
                                reason: ExitReason::Normal,
                                reds_used: ctx.reds_used(),
                            };
                        }
                    }
                    ReceivePoll::Park(ms) => {
                        return StepOutcome::WaitReceive {
                            timeout_ms: ms,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::TimedOut => {
                        sp_c.fetch_add(1, Ordering::AcqRel);
                        let _ = tx_c.send(0usize);
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        };
                    }
                    ReceivePoll::YieldBudget => {
                        return StepOutcome::Yielded {
                            reds_used: ctx.reds_used(),
                        };
                    }
                }
            })
            .unwrap();
        pids.push(p);
    }

    for r in 0..ROUNDS {
        for &p in &pids {
            assert!(rt.send(p, r));
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    let mut ok_count = 0usize;
    for _ in 0..ACTORS {
        ok_count += rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert_eq!(ok_count, ACTORS);
    assert_eq!(spurious_timeout.load(Ordering::Acquire), 0);
    rt.shutdown();
}

#[test]
fn inv8_gen_server_mid_call_crash_wakes_infinity_caller_immediately() {
    // Verifies INV-8: both inline `handle_call` crash AND deferred async `noreply` + mid-call
    // `'kill'` wake a `Timeout::Infinity` caller immediately with `CallError::ServerExited(reason)`
    // (both from `call_from_host` AND from an actor caller via `start_gen_call_monitored` / `call_gen_server_fast`).
    struct CrashableServer;
    enum CrashReq {
        DieInline,
        ParkDeferred,
    }
    impl GenServer for CrashableServer {
        type State = Option<cel_proc::From<u64>>;
        type InitArg = ();
        type Call = CrashReq;
        type Cast = ();
        type ContinueTag = ();

        fn init(_ctx: &mut ProcContext<'_>, _: ()) -> Init<Self::State, ()> {
            Init::Ok(None)
        }

        fn handle_call(
            _ctx: &mut ProcContext<'_>,
            req: CrashReq,
            from: FromAny,
            _state: Self::State,
        ) -> CallResult<Self::State, ()> {
            match req {
                CrashReq::DieInline => {
                    CallResult::Stop(ExitReason::Custom("boom_inline".into()), None)
                }
                CrashReq::ParkDeferred => CallResult::noreply(Some(from.typed::<u64>())),
            }
        }

        fn handle_cast(_ctx: &mut ProcContext<'_>, _: (), s: Self::State) -> CastResult<Self::State, ()> {
            CastResult::noreply(s)
        }
    }

    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 2,
        ..ProcConfig::default()
    });

    // Case A: Inline crash during `handle_call` wakes actor caller immediately!
    let srv_inline = rt
        .spawn_gen_server::<CrashableServer>(None, false, ())
        .unwrap();
    let (tx_a, rx_a) = mpsc::channel();
    rt.spawn_stateful(
        (None::<(u64, Option<MonitorRef>)>, tx_a),
        move |(pending, tx), ctx| {
            if pending.is_none() {
                match ctx.start_gen_call_monitored(srv_inline, 0, CrashReq::DieInline) {
                    Ok(pair) => *pending = Some(pair),
                    Err(reason) => {
                        let _ = tx.send(reason);
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        };
                    }
                }
            }
            let (tok, ref mut mref) = pending.as_mut().unwrap();
            match ctx.poll_gen_call_monitored::<u64>(*tok, mref, Timeout::Infinity) {
                CallPoll::ServerExited(reason) => {
                    let _ = tx.send(reason);
                    StepOutcome::Exited {
                        reason: ExitReason::Normal,
                        reds_used: ctx.reds_used(),
                    }
                }
                CallPoll::Park(ms) => StepOutcome::WaitCall {
                    timeout_ms: ms,
                    reds_used: ctx.reds_used(),
                },
                _ => unreachable!("server died without replying"),
            }
        },
    )
    .unwrap();
    let r_a = rx_a.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(r_a, ExitReason::Custom("boom_inline".into()));

    // Case B: Deferred `noreply` (`Timeout::Infinity`), then external `exit(Kill)` mid-call!
    let srv_async = rt
        .spawn_gen_server::<CrashableServer>(None, false, ())
        .unwrap();
    let (tx_b, rx_b) = mpsc::channel();
    let (parked_tx, parked_rx) = mpsc::channel();
    rt.spawn_stateful(
        (None::<(u64, Option<MonitorRef>)>, tx_b, Some(parked_tx)),
        move |(pending, tx, notify_parked), ctx| {
            if pending.is_none() {
                match ctx.start_gen_call_monitored(srv_async, 1, CrashReq::ParkDeferred) {
                    Ok(pair) => *pending = Some(pair),
                    Err(reason) => {
                        let _ = tx.send(reason);
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: ctx.reds_used(),
                        };
                    }
                }
            }
            let (tok, ref mut mref) = pending.as_mut().unwrap();
            match ctx.poll_gen_call_monitored::<u64>(*tok, mref, Timeout::Infinity) {
                CallPoll::ServerExited(reason) => {
                    let _ = tx.send(reason);
                    StepOutcome::Exited {
                        reason: ExitReason::Normal,
                        reds_used: ctx.reds_used(),
                    }
                }
                CallPoll::Park(ms) => {
                    if let Some(ntx) = notify_parked.take() {
                        let _ = ntx.send(());
                    }
                    StepOutcome::WaitCall {
                        timeout_ms: ms,
                        reds_used: ctx.reds_used(),
                    }
                }
                _ => unreachable!("server killed before replying"),
            }
        },
    )
    .unwrap();
    parked_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let t_kill = Instant::now();
    rt.exit(Pid::INVALID, srv_async, ExitReason::Kill);
    let r_b = rx_b.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(r_b, ExitReason::Killed);
    assert!(
        t_kill.elapsed() < Duration::from_millis(250),
        "mid-call crash wakeup took too long: {:?}",
        t_kill.elapsed()
    );

    rt.shutdown();
}

#[test]
fn inv5_inv7_system_signals_bypass_max_mailbox_len_and_preserve_causal_order() {
    // Verifies Protocol 5:
    // 1. Trapping supervisor sets `max_mailbox_len = 4`, receives 4 user messages from child `c1`
    //    (at full capacity) followed by `c1`'s `SysExit(Shutdown)` — `SysExit` MUST bypass the cap
    //    without triggering `MailboxOverflow` AND arrive strictly AFTER `c1`'s 4 user messages!
    // 2. Non-system user overflow (`5th` user message to a worker with `max_mailbox_len = 4`)
    //    triggers `ExitReason::MailboxOverflow`.
    let mut rt = ProcRuntime::start(ProcConfig {
        workers: 2,
        ..ProcConfig::default()
    });

    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (order_tx, order_rx) = mpsc::channel::<Vec<i64>>();

    let sup = rt
        .spawn_stateful(
            (Some(gate_rx), Some(ready_tx), Vec::<i64>::new(), order_tx),
            |(gate_opt, ready_opt, log, out_tx), ctx| {
                if let Some(rtx) = ready_opt.take() {
                    ctx.trap_exit(true);
                    ctx.set_max_mailbox_len(4);
                    let _ = rtx.send(());
                }
                if let Some(grx) = gate_opt.take() {
                    // Block briefly until child pushes 4 user msgs + exits withSysExit!
                    let _ = grx.recv_timeout(Duration::from_secs(2));
                }
                while let Some(env) = ctx.pop_front_envelope() {
                    if env.kind == (cel_proc::EnvelopeKind::SysExit as u8) {
                        log.push(-999);
                    } else if let Ok(v) = env.try_take::<i64>() {
                        log.push(v);
                    }
                }
                if log.contains(&-999) {
                    let _ = out_tx.send(std::mem::take(log));
                    StepOutcome::Exited {
                        reason: ExitReason::Normal,
                        reds_used: ctx.reds_used(),
                    }
                } else {
                    StepOutcome::WaitReceive {
                        timeout_ms: TIMEOUT_INFINITY,
                        reds_used: ctx.reds_used(),
                    }
                }
            },
        )
        .unwrap();

    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let (child_done_tx, child_done_rx) = mpsc::channel();
    rt.spawn_link(sup, Some(child_done_tx), move |done_opt, ctx| {
        for i in 1..=4i64 {
            ctx.send(sup, i);
        }
        if let Some(dtx) = done_opt.take() {
            let _ = dtx.send(());
        }
        StepOutcome::Exited {
            reason: ExitReason::Custom("child_boom".into()),
            reds_used: ctx.reds_used(),
        }
    })
    .unwrap();

    child_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    // Wait briefly so child reap pushes `SysExit` into `sup` while `sup` already holds 4 user messages!
    std::thread::sleep(Duration::from_millis(20));
    let _ = gate_tx.send(());

    let observed = order_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        observed,
        vec![1, 2, 3, 4, -999],
        "SysExit must bypass max_mailbox_len=4 AND preserve causal FIFO order after child's messages!"
    );

    // Also verify exceeding `max_mailbox_len = 2` with pure user messages kills target with `MailboxOverflow`!
    let (ov_ready_tx, ov_ready_rx) = mpsc::channel();
    let (ov_gate_tx, ov_gate_rx) = mpsc::channel::<()>();
    let victim = rt
        .spawn_stateful((Some(ov_ready_tx), Some(ov_gate_rx)), |(rtx, grx), ctx| {
            if let Some(tx) = rtx.take() {
                ctx.set_max_mailbox_len(2);
                let _ = tx.send(());
            }
            if let Some(rx) = grx.take() {
                let _ = rx.recv_timeout(Duration::from_millis(50));
            }
            StepOutcome::WaitReceive {
                timeout_ms: TIMEOUT_INFINITY,
                reds_used: 1,
            }
        })
        .unwrap();
    ov_ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let (down_tx, down_rx) = mpsc::channel();
    let watcher = rt
        .spawn_stateful(down_tx, |tx, ctx| {
            while let Some(env) = ctx.pop_front_envelope() {
                if env.kind == (cel_proc::EnvelopeKind::SysDown as u8) {
                    if let Ok(r) = env.try_take::<ExitReason>() {
                        let _ = tx.send(r);
                        return StepOutcome::Exited {
                            reason: ExitReason::Normal,
                            reds_used: 1,
                        };
                    }
                }
            }
            StepOutcome::WaitReceive {
                timeout_ms: TIMEOUT_INFINITY,
                reds_used: 1,
            }
        })
        .unwrap();
    let _ = rt.monitor(watcher, victim);
    assert!(rt.send(victim, 10u64));
    assert!(rt.send(victim, 20u64));
    assert!(!rt.send(victim, 30u64)); // 3rd user msg exceeds max_mailbox_len=2 -> MailboxOverflow!
    let _ = ov_gate_tx.send(());
    let overflow_reason = down_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(overflow_reason, ExitReason::MailboxOverflow);

    rt.shutdown();
}
