#!/usr/bin/env node
'use strict';

// Launcher for Cel's multi-container DsTest benchmark (`src/ds_test.cer`),
// modeled 1-to-1 on `erlang/DsTestSimple/utSTestDs.erl` & `erlang/DsTest/utTestDs.erl`.
//
// Usage:
//   node tests/performance/measure/run-ds-test.cjs
//   node tests/performance/measure/run-ds-test.cjs --quick
//   node tests/performance/measure/run-ds-test.cjs --detail --only=SPdDs,STupleDs,SVecDs,SListsDs,SMapsDs,SEtsSetDs
//   node tests/performance/measure/run-ds-test.cjs --complex --quick
//   node tests/performance/measure/run-ds-test.cjs --quick --compare-erlang

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const repoRoot = path.resolve(__dirname, '..', '..', '..');
const measureDir = path.resolve(__dirname);

function resolveCelBinary() {
  if (process.env.CEL_BIN) return process.env.CEL_BIN;
  const exe = process.platform === 'win32' ? 'cel.exe' : 'cel';
  for (const candidate of [
    path.join(repoRoot, 'target', 'release', exe),
    path.join(repoRoot, 'target', 'debug', exe),
  ]) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return exe;
}

const rawArgs = process.argv.slice(2);
if (rawArgs.includes('-h') || rawArgs.includes('--help')) {
  console.log([
    'Usage: node tests/performance/measure/run-ds-test.cjs [options]',
    '',
    'Options:',
    '  --quick               Fast profile: Cnt=4, V_Num=[8,32,128,516,2048,8192]',
    '  --detail              Also print per-trial 13-column rows before trimmed-mean table',
    '  --complex             Run heterogeneous Term key/value suite (DsTest/utTestDs.erl)',
    '  --cnt=<N>             Trials per (DsName, V_Num), dropping min & max when N>=3 (default: 12)',
    '  --sizes=<n1,n2,...>   Comma-separated V_Num scales',
    '  --max-quad=<N>        Max V_Num for O(N^2) linked-list scans before reporting skip',
    '  --only=<Ds1,Ds2,...>  Run only selected DsName entries',
    '  --compare-erlang      Also compile & run original Erlang DsTestSimple on the same scales',
  ].join('\n'));
  process.exit(0);
}

const compareErlang = rawArgs.includes('--compare-erlang');
const celArgs = rawArgs.filter(a => a !== '--compare-erlang');
const celBin = resolveCelBinary();

console.log('=== [Cel] Multi-Container Benchmark (ds_test.cer) ===');
const res = spawnSync(celBin, ['run-project', measureDir, 'ds_test', '--', ...celArgs], {
  cwd: repoRoot,
  encoding: 'utf8',
  maxBuffer: 64 * 1024 * 1024,
});
if (res.status !== 0) {
  process.stderr.write(res.stderr || res.stdout || 'cel ds_test failed\n');
  process.exit(res.status || 1);
}
// Print stdout cleanly without the trailing JSON return line emitted by `cel run-project`.
const lines = res.stdout.split(/\r?\n/);
while (lines.length > 0 && lines[lines.length - 1].trim() === '') lines.pop();
if (lines.length > 0 && lines[lines.length - 1].startsWith('{"variant":')) {
  const ret = JSON.parse(lines.pop());
  if (ret.variant !== 'Ok') {
    process.stderr.write(`ds_test error: ${JSON.stringify(ret.value)}\n`);
    process.exit(1);
  }
}
console.log(lines.join('\n'));

if (compareErlang) {
  const quick = celArgs.includes('--quick');
  const sizesArg = celArgs.find(a => a.startsWith('--sizes='));
  const cntArg = celArgs.find(a => a.startsWith('--cnt='));
  const vNums = sizesArg
    ? sizesArg.slice('--sizes='.length).split(',').map(s => Number(s.trim())).filter(Boolean)
    : (quick ? [8, 32, 128, 516, 2048, 8192] : [8, 16, 32, 64, 128, 256, 516, 1024, 2048, 4096, 8192, 16384]);
  const cnt = cntArg ? Math.max(3, Number(cntArg.slice('--cnt='.length))) : (quick ? 4 : 12);
  const maxQuad = quick ? 2048 : 4096;

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'cel-erl-dstest-'));
  try {
    // Provide standalone shims for `utTermSize` and `utList` used by `erlang/DsTestSimple/*.erl`.
    fs.writeFileSync(path.join(tmpDir, 'utTermSize.erl'), [
      '-module(utTermSize).',
      '-export([byteSize/1]).',
      'byteSize(Term) -> (erts_debug:flat_size(Term) + 2) * erlang:system_info(wordsize).',
    ].join('\n'));
    fs.writeFileSync(path.join(tmpDir, 'utList.erl'), [
      '-module(utList).',
      '-export([confuseList2/1]).',
      'confuseList2(L) -> L.',
    ].join('\n'));

    const erlSimpleDir = path.join(measureDir, 'erlang', 'DsTestSimple');
    const stdErlModules = [
      'utSPdDs', 'utSTupleDs', 'utSListsDs', 'utSMapsDs', 'utSQueueDs',
      'utSArrayDs', 'utSEtsSetDs', 'utSEtsOrdDs', 'utSGb_treesDs',
      'utSSetsDs', 'utSGb_setsDs', 'utSOrddictDs', 'utSOrdsetsDs',
    ];
    const filesToCompile = [
      path.join(tmpDir, 'utTermSize.erl'),
      path.join(tmpDir, 'utList.erl'),
      ...stdErlModules.map(m => path.join(erlSimpleDir, `${m}.erl`)),
    ];

    // Customized driver derived from `utSTestDs.erl` using the exact requested `V_Num` & `Cnt`.
    const driverErl = path.join(tmpDir, 'utSTestRunner.erl');
    fs.writeFileSync(driverErl, `
-module(utSTestRunner).
-export([run/0]).
-record(tempCnt, {insert = [], read = [], update = [], for = [], delete = [], size = []}).

run() ->
  VNums = [${vNums.join(', ')}],
  DsList = [${stdErlModules.join(', ')}],
  Cnt = ${cnt},
  io:format("~n=== [Erlang/OTP ~s] Original DsTestSimple ===~nDs benchmark...~n", [erlang:system_info(otp_release)]),
  lists:foreach(fun(Ds) ->
    lists:foreach(fun(Num) ->
      lists:foreach(fun(_) -> run_exe(Ds, Num) end, lists:seq(1, Cnt))
    end, VNums)
  end, DsList),
  lists:foreach(fun(Ds) ->
    print_avg(),
    lists:foreach(fun(Num) -> print_row(Ds, Num, Cnt) end, VNums)
  end, DsList).

run_exe(Ds, Num) when (Ds =:= utSListsDs orelse Ds =:= utSOrddictDs) andalso Num > ${maxQuad} ->
  store(Ds, Num, skip, skip, skip, skip, skip, no_size);
run_exe(Ds, Num) ->
  Pid = erlang:spawn_link(Ds, start, [Num, self()]),
  receive
    {over, Pid, I, R, U, F, D, Sz} ->
      store(Ds, Num, cvr(I), cvr(R), cvr(U), cvr(F), cvr(D), Sz)
  end.

cvr(not_support) -> not_support;
cvr(skip) -> skip;
cvr(T) -> erlang:convert_time_unit(T, native, nanosecond).

store(Ds, Num, I, R, U, F, D, Sz) ->
  Cur = case erlang:get({Ds, Num}) of undefined -> #tempCnt{}; V -> V end,
  erlang:put({Ds, Num}, #tempCnt{
    insert = [I | Cur#tempCnt.insert], read = [R | Cur#tempCnt.read],
    update = [U | Cur#tempCnt.update], for = [F | Cur#tempCnt.for],
    delete = [D | Cur#tempCnt.delete], size = [Sz | Cur#tempCnt.size]
  }).

print_avg() ->
  io:format("~n~-12.s ~8.s ~12.s ~12.s ~14.s ~12.s ~12.s ~12.s~n",
    ["DsName", "V_Num", "insert/per", "read/per", "update/per", "for/per", "delete/per", "termSize"]),
  io:format("~s~n", [lists:duplicate(90, $=)]).

print_row(Ds, Num, Cnt) ->
  #tempCnt{insert = I, read = R, update = U, for = F, delete = D, size = Sz} = erlang:get({Ds, Num}),
  {_, DsName} = lists:split(2, atom_to_list(Ds)),
  io:format("~-12.s ~8.s ~12.s ~12.s ~14.s ~12.s ~12.s ~12.s~n",
    [DsName, integer_to_list(Num), avg_t(I, Num, Cnt), avg_t(R, Num, Cnt),
     avg_t(U, Num, Cnt), avg_t(F, Num, Cnt), avg_t(D, Num, Cnt), avg_s(Sz, Cnt)]).

avg_t([not_support | _], _, _) -> "notSupport";
avg_t([skip | _], _, _) -> "skip";
avg_t(L, Num, Cnt) ->
  AvgCnt = Cnt - 2,
  Sub = lists:sublist(lists:sort(L), 2, AvgCnt),
  float_to_list(lists:sum(Sub) / AvgCnt / Num, [{decimals, 2}]) ++ "ns".

avg_s([no_size | _], _) -> "noSize";
avg_s(L, Cnt) ->
  AvgCnt = Cnt - 2,
  Sub = lists:sublist(lists:sort(L), 2, AvgCnt),
  integer_to_list(erlang:trunc(lists:sum(Sub) / AvgCnt)).
`);
    filesToCompile.push(driverErl);

    const comp = spawnSync('erlc', ['-o', tmpDir, ...filesToCompile], { encoding: 'utf8' });
    if (comp.status !== 0) {
      throw new Error(`erlc failed:\n${comp.stderr || comp.stdout}`);
    }
    const run = spawnSync('erl', ['-noshell', '-pa', tmpDir, '-eval', 'utSTestRunner:run(), halt().'], {
      encoding: 'utf8',
      maxBuffer: 64 * 1024 * 1024,
    });
    if (run.status !== 0) {
      throw new Error(`erl failed:\n${run.stderr || run.stdout}`);
    }
    process.stdout.write(run.stdout);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}
