//! Warm execution only. Extract the same lowered handler for ordinary and resumable JIT.
use super::*;
pub(super) fn layer(mode: &str) {
    use cel_nested_vm::{
        async_actor::Plan,
        eval::{Engine, Options, Program},
        owned_async::{Executable, Frame, Options as FO, Poll},
        scheduled_actor::{Config, Service},
    };
    use celc_mir::sum_layout::Value as V;
    let src = std::fs::read_to_string("tests/performance/hosted/worker.cer").unwrap();
    let ast = celc_parser::parse(&src).unwrap();
    let plan = Arc::new(Plan::compile(&ast, "Worker", 1).unwrap());
    let exe = Executable::prepare(Arc::new(plan.handler_program(1).unwrap().clone())).unwrap();
    let image = Arc::new(cel_code_lifetime::CodeImage::new(1, [0; 32], 1, ()));
    let handler = plan.handler_plan(1).unwrap();
    assert_eq!(handler.segments().len(), 1);
    let mir = handler.segments()[0].function.clone();
    let name = mir.name.clone();
    let prog = Program::new(vec![mir]).unwrap();
    let mut vm = cel_runtime::Vm::new(1, 4096).unwrap();
    let svc = Service::attach(&vm, Config::default()).unwrap();
    let actor = svc.spawn(plan, image.clone(), 4096).unwrap();
    // Only the disposable benchmark build accepts the diagnostic 300,000-step slice.
    let q = match mode {
        "one" => 300000,
        "cap" => 16384,
        _ => 4096,
    };
    // Compute reference answers outside the timer. The three frame modes share both
    // the executable and the frame constructor. Only their requested poll budget differs.
    let expected: Vec<_> = (37..60).map(|s| value(8192, s)).collect();
    // Time 300 requests after 60 warmups; rotate the same 23 inputs in each process.
    for i in 0..360 {
        let seed = i % 23;
        let args = [V::U64(8192), V::U64(37 + seed as u64)];
        let now = Instant::now();
        let mut polls = 1;
        let (result, steps, fuel) = match mode {
            // Native arithmetic baseline. There is no VM frame, mailbox or generated code here.
            "rust" => (
                value(
                    std::hint::black_box(8192),
                    std::hint::black_box(37 + seed as u64),
                ),
                0,
                0,
            ),
            // Call the lowered handler body directly. Verify both the reply and its next state.
            "ordinary" => {
                let v = prog.run_with_engine(
                    &name,
                    &[V::U64(i as u64), args[0].clone(), args[1].clone()],
                    Options::default(),
                    Engine::CraneliftJit,
                );
                assert_eq!(
                    (v.stats.backend, v.stats.jit_frames, v.stats.jit_unaccounted),
                    ("cranelift-jit", "native-stack", false)
                );
                let Some(V::Record(packet)) = v.reply else {
                    panic!("{:?}", v.error)
                };
                let [V::U64(a), V::U64(c)] = packet.as_slice() else {
                    panic!("{packet:?}")
                };
                assert_eq!(*c, i as u64 + 1);
                (*a, v.stats.steps, v.stats.fuel_used)
            }
            // One synchronous round trip through the production scheduler with one request in flight.
            "actor" => {
                let c = actor.try_call(1, args.to_vec()).unwrap();
                let a = c.receiver().recv().unwrap().unwrap();
                let st = c.report().stats;
                assert_eq!(
                    (st.backend, st.jit_frames, st.jit_unaccounted),
                    ("cranelift-jit", "resumable", false)
                );
                let cel_schema::Value::U64(x) = a else {
                    panic!()
                };
                (x, st.steps, st.fuel_used)
            }
            "one" | "cap" | "frame" => {
                let mut frame = Frame::with_executable(
                    image.clone(),
                    exe.clone(),
                    &[V::U64(i as u64), args[0].clone(), args[1].clone()],
                    FO {
                        cancel: Some(Arc::new(std::sync::atomic::AtomicBool::new(false))),
                        ..FO::default()
                    },
                )
                .unwrap();
                loop {
                    match frame.poll(q) {
                        Poll::Complete(Some(V::Record(packet))) => {
                            let st = frame.statistics();
                            assert_eq!(
                                (st.backend, st.jit_frames, st.jit_unaccounted),
                                ("cranelift-jit", "resumable", false)
                            );
                            let [V::U64(x), V::U64(counter)] = packet.as_slice() else {
                                panic!("{packet:?}")
                            };
                            assert_eq!(*counter, i as u64 + 1);
                            break (*x, st.steps, st.fuel_used);
                        }
                        Poll::Yielded => polls += 1,
                        other => panic!("{other:?}"),
                    }
                }
            }
            _ => panic!("unknown layer {mode}"),
        };
        let ns = now.elapsed().as_nanos();
        assert_eq!(result, expected[seed]);
        if mode == "one" {
            assert_eq!(polls, 1);
        }
        if i >= 60 {
            println!("{mode},{i},{ns},{steps},{fuel},{polls}");
        }
    }
    svc.shutdown();
    vm.shutdown();
}
