use cel_eval::{evaluate_with_runtime, Mode, Options, Runtime};
use celc_mir::sum_layout::Value;

#[test]
fn tier2_enet_elog_gtimer_zero_config_full_stack_zero_c1m_fallback() {
    // Run on an explicit 8 MiB stack so plain `cargo test` never hits libtest's 2 MiB limit
    // when compiling multi-module Tier-2 stdlib suites via Cranelift.
    std::thread::Builder::new()
        .name("tier2-stdlib-gate".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            let test_file = manifest_dir.join("../../tests/stdlib/tier2_enet_elog_gtimer_test.cer");
            let src = std::fs::read_to_string(&test_file)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", test_file.display()));

            let io_root = manifest_dir.join("../../target/tier2_gate_io");
            let _ = std::fs::create_dir_all(&io_root);

            let rt = Runtime {
                io: Some(cel_nested_vm::std_io::Config {
                    root: io_root.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let exec = evaluate_with_runtime(&src, Mode::Program, Options::default(), rt)
                .unwrap_or_else(|errs| {
                    panic!("tier2_enet_elog_gtimer_test failed to compile/run: {errs:?}")
                });

            let _ = std::fs::remove_dir_all(&io_root);

            assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
            assert_eq!(exec.outcome.reply, Some(Value::I64(0)));
            assert_eq!(
                cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
                (0, 0),
                "gTimer + eLog + eNet must execute with zero C1M fallback spawns and zero fallback messages"
            );
        })
        .expect("spawn tier2-stdlib-gate thread")
        .join()
        .expect("tier2-stdlib-gate panicked");
}
