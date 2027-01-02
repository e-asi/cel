use cel_eval::{evaluate, evaluate_with_runtime, Mode, Options, Runtime};
use celc_mir::sum_layout::Value;

#[test]
fn ewsrv_and_ewcli_zero_config_full_stack_zero_c1m_fallback() {
    // Unoptimized debug builds compile 30+ full-stack stdlib modules via Cranelift;
    // run on an explicit 8 MiB stack so plain `cargo test` never hits libtest's 2 MiB limit.
    std::thread::Builder::new()
        .name("ew-stdlib-gate".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            let test_file = manifest_dir.join("../../tests/stdlib/ew_srv_cli_test.cer");
            let src = std::fs::read_to_string(&test_file)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", test_file.display()));

            let rt = Runtime {
                io: Some(cel_nested_vm::std_io::Config { root: ".".into(), ..Default::default() }),
                ..Default::default()
            };
            let exec = evaluate_with_runtime(&src, Mode::Program, Options::default(), rt)
                .unwrap_or_else(|errs| panic!("ew_srv_cli_test failed to compile/run: {errs:?}"));

            assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
            assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
            assert_eq!(
                cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
                (0, 0),
                "eWSrv + eWCli (HTTP/1.1 + HTTP/2 + HTTP/3 QUIC + WebSocket + SSE) must execute with zero C1M fallback spawns and zero fallback messages"
            );
        })
        .expect("spawn ew-stdlib-gate thread")
        .join()
        .expect("ew-stdlib-gate panicked");
}

#[test]
fn ewsrv_upstream_sync_cve_and_rfc_adversarial_zero_c1m_fallback() {
    std::thread::Builder::new()
        .name("ewsrv-upstream-sync-gate".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            let test_file = manifest_dir.join("../../tests/stdlib/ewsrv_upstream_sync_test.cer");
            let src = std::fs::read_to_string(&test_file)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", test_file.display()));

            let rt = Runtime {
                io: Some(cel_nested_vm::std_io::Config { root: ".".into(), ..Default::default() }),
                ..Default::default()
            };
            let exec = evaluate_with_runtime(&src, Mode::Program, Options::default(), rt)
                .unwrap_or_else(|errs| {
                    panic!("ewsrv_upstream_sync_test failed to compile/run: {errs:?}")
                });

            assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
            assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
            assert_eq!(
                cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
                (0, 0),
                "eWSrv upstream CVE/RFC sync suite (sync + async H2, HPACK never-indexed, H1 CTL/505/501/auto_gzip, WS Ping budget & fragment UTF-8) must execute with (0, 0) zero C1M fallbacks"
            );
        })
        .expect("spawn ewsrv-upstream-sync-gate thread")
        .join()
        .expect("ewsrv-upstream-sync-gate panicked");
}

#[test]
fn binary_compiled_pattern_cp_semantics_and_zero_c1m_fallback() {
    let src = r#"
module binary_cp_gate_test.

struct ScanJob {
    cp: binary::Cp,
    payload: Binary
}

struct ScanReply {
    lines: u64,
    first_pos: u64
}

bin_eq(a: Binary, b: Binary): bool ->
    a.len() == b.len() andalso std::binary::starts_with(a, b).

main(): bool ->
    // 1. Empty pattern / empty list rejected (aligned with Erlang badarg)
    assert(result:is_err(binary:compile_pattern(<<>>))),
    empty_pats: Vec<Binary> = [],
    assert(result:is_err(binary:compile_patterns(empty_pats))),

    // 2. Single-pattern Cp: find_cp, match_cp/2, match_cp/4 (zero-slice scope), matches_cp/2,4
    cp_boundary = case binary:compile_pattern(<<"--BOUNDARY">>) of
        Ok(c) -> c;
        Err(_) -> return false
    end,
    body = <<"preamble--BOUNDARYpart1--BOUNDARYpart2--BOUNDARY--">>,
    assert((binary:find_cp(clone(body), clone(cp_boundary)) ?? 999u64) == 8u64),
    assert(case binary:match_cp(clone(body), clone(cp_boundary), 18u64, clone(body).len() - 18u64) of
        Some({p2, l2}) -> p2 == 23u64 andalso l2 == 10u64;
        None -> false
    end),
    all_hits = binary:matches_cp(clone(body), clone(cp_boundary)),
    assert(all_hits.len() == 3u64),
    scoped_hits = binary:matches_cp(body, cp_boundary, 20u64, 28u64),
    assert(scoped_hits.len() == 2u64),

    // 3. Multi-pattern Aho-Corasick Cp: Erlang leftmost-start + longest-at-same-start rule
    cp_tie = case binary:compile_patterns([<<"ab">>, <<"abc">>, <<"bc">>]) of
        Ok(c) -> c;
        Err(_) -> return false
    end,
    assert(case binary:match_cp(<<"abcde">>, cp_tie) of
        Some({p, l}) -> p == 0u64 andalso l == 3u64;
        None -> false
    end),

    cp_overlap = case binary:compile_patterns([<<"bc">>, <<"abcde">>]) of
        Ok(c) -> c;
        Err(_) -> return false
    end,
    assert(case binary:match_cp(<<"abcde">>, clone(cp_overlap)) of
        Some({p, l}) -> p == 0u64 andalso l == 5u64;
        None -> false
    end),
    assert(case binary:match_cp(<<"abcdx">>, cp_overlap) of
        Some({p, l}) -> p == 1u64 andalso l == 2u64;
        None -> false
    end),

    // 4. Multi-delimiter split_all_cp ([<<"\r\n">>, <<"\n">>]) & replace_all_cp
    cp_nl = case binary:compile_patterns([<<"\r\n">>, <<"\n">>]) of
        Ok(c) -> c;
        Err(_) -> return false
    end,
    lines = binary:split_all_cp(<<"line1\r\nline2\nline3\r\n">>, clone(cp_nl)),
    assert(
        lines.len() == 4u64
            andalso bin_eq(clone(lines[0u64]), <<"line1">>)
            andalso bin_eq(clone(lines[1u64]), <<"line2">>)
            andalso bin_eq(clone(lines[2u64]), <<"line3">>)
            andalso clone(lines[3u64]).len() == 0u64
    ),
    replaced = case binary:replace_all_cp(<<"a\r\nb\nc">>, clone(cp_nl), <<"|">>) of
        Ok(b) -> b;
        Err(_) -> return false
    end,
    assert(bin_eq(replaced, <<"a|b|c">>)),

    // 5. Pass binary::Cp across C1M stackless actors with zero fallback
    parent = process:self(),
    worker = process:spawn(fn[parent: Pid]() ->
        job = receive
            ScanJob { cp, payload } -> ScanJob { cp, payload }
        after 5000 ->
            return
        end,
        first_p: u64 = binary:find_cp(clone(job.payload), clone(job.cp)) ?? 999999u64,
        parts = binary:split_all_cp(job.payload, job.cp),
        process:send(parent, ScanReply { lines: parts.len(), first_pos: first_p })
    end),
    big_log = binary:from_utf8(string:repeat("alpha=1\r\nbeta=2\ngamma=3\r\n", 100u64)),
    process:send(worker, ScanJob { cp: cp_nl, payload: big_log }),
    {got_lines, got_fp} = receive
        ScanReply { lines: ln, first_pos: fp } -> {ln, fp}
    after 5000 ->
        {0u64, 0u64}
    end,
    assert(got_lines == 301u64 andalso got_fp == 7u64),
    true.
"#;

    let exec = evaluate(src, Mode::Program, Options::default())
        .unwrap_or_else(|errs| panic!("binary_cp_gate_test failed: {errs:?}"));

    assert_eq!(exec.outcome.error, None, "runtime error: {:?}", exec.outcome);
    assert_eq!(exec.outcome.reply, Some(Value::Bool(true)));
    assert_eq!(
        cel_nested_vm::proc_engine::last_c1m_fallback_counts(),
        (0, 0),
        "binary::Cp across C1M actors must execute with (0, 0) zero fallbacks"
    );
}
