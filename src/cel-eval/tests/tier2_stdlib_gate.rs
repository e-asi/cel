use std::collections::HashMap;

use cel_eval::{evaluate_project_with_runtime, evaluate_with_runtime, Mode, Options, Runtime};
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

#[test]
fn std_fs_watch_kernel_pruning_dual_backend_diagnostics_zero_c1m_fallback() {
    std::thread::Builder::new()
        .name("fs-watch-c1m-gate".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            let test_file = manifest_dir.join("../../tests/stdlib/fs_watch_c1m_gate_test.cer");
            let src = std::fs::read_to_string(&test_file)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", test_file.display()));

            let io_root = manifest_dir.join("../../target/fs_watch_c1m_gate_io");
            let _ = std::fs::remove_dir_all(&io_root);
            std::fs::create_dir_all(&io_root).expect("create fs_watch_c1m_gate_io");

            let rt = Runtime {
                io: Some(cel_nested_vm::std_io::Config {
                    root: io_root.clone(),
                    allowed_ports: Vec::new(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let exec = evaluate_with_runtime(&src, Mode::Program, Options::default(), rt)
                .unwrap_or_else(|errs| {
                    panic!("fs_watch_c1m_gate_test failed to compile/run: {errs:?}")
                });

            assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
            assert_eq!(exec.outcome.reply, Some(Value::I64(0)));
            assert_eq!(
                cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
                (0, 0),
                "std.fs_watch must execute on C1M stackless Cranelift JIT with (0, 0) fallback"
            );

            let diag_file = manifest_dir.join("tests/fixtures/fs_watch_diag_probe.cer");
            let diag_src = std::fs::read_to_string(&diag_file)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", diag_file.display()));

            for sim_mode in ["unsupported_os", "quota_exceeded", "seccomp_blocked"] {
                let mut env_map = HashMap::new();
                env_map.insert(
                    "CEL_FS_WATCH_SIMULATE_NATIVE_ERR".to_owned(),
                    sim_mode.to_owned(),
                );
                let rt_sim = Runtime {
                    io: Some(cel_nested_vm::std_io::Config {
                        root: io_root.clone(),
                        environment: env_map,
                        allowed_ports: Vec::new(),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                let sim_exec =
                    evaluate_with_runtime(&diag_src, Mode::Program, Options::default(), rt_sim)
                        .unwrap_or_else(|errs| {
                            panic!("diag_src failed under {sim_mode}: {errs:?}")
                        });
                assert_eq!(
                    sim_exec.outcome.error, None,
                    "diag runtime error ({sim_mode}): {:?}",
                    sim_exec.outcome
                );
                assert_eq!(sim_exec.outcome.reply, Some(Value::I64(0)));
                assert_eq!(
                    cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
                    (0, 0),
                    "diag_src under {sim_mode} must keep (0, 0) C1M fallback"
                );
            }

            let _ = std::fs::remove_dir_all(&io_root);
            assert_eq!(
                cel_nested_vm::fs_watch_core::live_fs_watch_instances(),
                0,
                "all FsWatchInstance handles must be deterministically dropped with zero leaks"
            );
        })
        .expect("spawn fs-watch-c1m-gate thread")
        .join()
        .expect("fs-watch-c1m-gate panicked");
}

#[test]
fn tier2_esync_native_fs_watch_zero_port_hot_reload_gate() {
    std::thread::Builder::new()
        .name("tier2-esync-gate".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            let test_file = manifest_dir.join("../../tests/stdlib/tier2_esync_gate_test.cer");
            let diag_file = manifest_dir.join("tests/fixtures/esync_diag_probe.cer");

            let io_root = manifest_dir.join("../../target/tier2_esync_gate_io");
            let _ = std::fs::remove_dir_all(&io_root);
            std::fs::create_dir_all(&io_root).expect("create tier2_esync_gate_io");
            std::fs::copy(&test_file, io_root.join("tier2_esync_gate_test.cer"))
                .expect("stage tier2_esync_gate_test.cer");
            std::fs::copy(&diag_file, io_root.join("esync_diag_probe.cer"))
                .expect("stage esync_diag_probe.cer");

            // Strictly empty `allowed_ports` proves eSync needs ZERO `--allow-port` permissions!
            let rt = Runtime {
                io: Some(cel_nested_vm::std_io::Config {
                    root: io_root.clone(),
                    allowed_ports: Vec::new(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let exec = evaluate_project_with_runtime(
                &io_root,
                "tier2_esync_gate_test",
                Options::default(),
                rt,
            )
            .unwrap_or_else(|errs| {
                panic!("tier2_esync_gate_test failed to compile/run: {errs:?}")
            });

            let mut env_map = HashMap::new();
            env_map.insert(
                "CEL_FS_WATCH_SIMULATE_NATIVE_ERR".to_owned(),
                "unsupported_os".to_owned(),
            );
            let rt_diag = Runtime {
                io: Some(cel_nested_vm::std_io::Config {
                    root: io_root.clone(),
                    environment: env_map,
                    allowed_ports: Vec::new(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let diag_exec = evaluate_project_with_runtime(
                &io_root,
                "esync_diag_probe",
                Options::default(),
                rt_diag,
            )
            .unwrap_or_else(|errs| panic!("esync_diag_probe failed: {errs:?}"));

            let _ = std::fs::remove_dir_all(&io_root);

            assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
            assert_eq!(exec.outcome.reply, Some(Value::I64(0)));
            assert_eq!(
                diag_exec.outcome.error, None,
                "esync diag error: {:?}",
                diag_exec.outcome
            );
            assert_eq!(diag_exec.outcome.reply, Some(Value::I64(0)));
            assert_eq!(
                cel_nested_vm::fs_watch_core::live_fs_watch_instances(),
                0,
                "eSync must leave zero live FsWatchInstance handles after stop_sync()"
            );
        })
        .expect("spawn tier2-esync-gate thread")
        .join()
        .expect("tier2-esync-gate panicked");
}
