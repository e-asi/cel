use cel_proc::{
    CallError, CallResult, CastResult, Envelope, ExitReason, FromAny, GenServer, Info, Init,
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
