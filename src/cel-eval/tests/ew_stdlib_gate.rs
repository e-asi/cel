use cel_eval::{evaluate, evaluate_with_runtime, Mode, Options, Runtime};
use celc_mir::sum_layout::Value;

#[test]
fn ewsrv_and_ewcli_zero_config_full_stack_zero_c1m_fallback() {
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
        "eWSrv + eWCli must execute with zero C1M fallback spawns and zero fallback messages"
    );
}

#[test]
fn binary_compiled_pattern_cp_semantics_and_zero_c1m_fallback() {
    let src = r#"
module binary_cp_gate_test.
import binary.
import option.
import process.
import result.
import string.
import vec.

struct ScanJob {
    cp: binary::Cp,
    payload: Binary
}

struct ScanReply {
    lines: u64,
    first_pos: u64
}

bin_eq(a: Binary, b: Binary): bool ->
    len(a) == len(b) andalso std::binary::starts_with(a, b).

main(): bool ->
    // 1. Empty pattern / empty list rejected (aligned with Erlang badarg)
    assert(result:is_err(binary:compile_pattern(<<>>))),
    empty_pats: Vec<Binary> = vec:new(),
    assert(result:is_err(binary:compile_patterns(empty_pats))),

    // 2. Single-pattern Cp: find_cp, match_cp/2, match_cp/4 (zero-slice scope), matches_cp/2,4
    cp_boundary = case binary:compile_pattern(<<"--BOUNDARY">>) of
        Ok(c) -> c;
        Err(_) -> return false
    end,
    body = <<"preamble--BOUNDARYpart1--BOUNDARYpart2--BOUNDARY--">>,
    assert(case binary:find_cp(clone(body), clone(cp_boundary)) of Some(p) -> p == 8; None -> false end),
    assert(case binary:match_cp(clone(body), clone(cp_boundary), 18, len(body) - 18) of
        Some({p2, l2}) -> p2 == 23 andalso l2 == 10;
        None -> false
    end),
    all_hits = binary:matches_cp(clone(body), clone(cp_boundary)),
    assert(len(all_hits) == 3),
    scoped_hits = binary:matches_cp(body, cp_boundary, 20, 28),
    assert(len(scoped_hits) == 2),

    // 3. Multi-pattern Aho-Corasick Cp: Erlang leftmost-start + longest-at-same-start rule
    cp_tie = case binary:compile_patterns([<<"ab">>, <<"abc">>, <<"bc">>]) of
        Ok(c) -> c;
        Err(_) -> return false
    end,
    assert(case binary:match_cp(<<"abcde">>, cp_tie) of
        Some({p, l}) -> p == 0 andalso l == 3;
        None -> false
    end),

    cp_overlap = case binary:compile_patterns([<<"bc">>, <<"abcde">>]) of
        Ok(c) -> c;
        Err(_) -> return false
    end,
    assert(case binary:match_cp(<<"abcde">>, clone(cp_overlap)) of
        Some({p, l}) -> p == 0 andalso l == 5;
        None -> false
    end),
    assert(case binary:match_cp(<<"abcdx">>, cp_overlap) of
        Some({p, l}) -> p == 1 andalso l == 2;
        None -> false
    end),

    // 4. Multi-delimiter split_all_cp ([<<"\r\n">>, <<"\n">>]) & replace_all_cp
    cp_nl = case binary:compile_patterns([<<"\r\n">>, <<"\n">>]) of
        Ok(c) -> c;
        Err(_) -> return false
    end,
    lines = binary:split_all_cp(<<"line1\r\nline2\nline3\r\n">>, clone(cp_nl)),
    assert(len(lines) == 4 andalso bin_eq(clone(lines[0]), <<"line1">>) andalso bin_eq(clone(lines[1]), <<"line2">>) andalso bin_eq(clone(lines[2]), <<"line3">>) andalso len(lines[3]) == 0),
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
        first_p: u64 = case binary:find_cp(clone(job.payload), clone(job.cp)) of
            Some(pos) -> pos;
            None -> 999999
        end,
        parts = binary:split_all_cp(job.payload, job.cp),
        process:send(parent, ScanReply { lines: len(parts), first_pos: first_p })
    end),
    big_log = binary:from_utf8(string:repeat("alpha=1\r\nbeta=2\ngamma=3\r\n", 100)),
    process:send(worker, ScanJob { cp: cp_nl, payload: big_log }),
    rep = receive
        ScanReply { lines: ln, first_pos: fp } -> {ln, fp}
    after 5000 ->
        {0, 0}
    end,
    {got_lines, got_fp} = rep,
    assert(got_lines == 301 andalso got_fp == 7),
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
