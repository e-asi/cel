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
//   node tests/performance/measure/run-ds-test.cjs --quick --compare-erlang --jsonl=target/ds-simple.jsonl
//   node tests/performance/measure/run-ds-test.cjs --complex --quick --compare-erlang --jsonl=target/ds-complex.jsonl

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const repoRoot = path.resolve(__dirname, '..', '..', '..');
const measureDir = path.resolve(__dirname);

const DEFAULT_V_NUMS = [8, 16, 32, 64, 128, 256, 516, 1024, 2048, 4096, 8192, 16384];
const QUICK_V_NUMS = [8, 32, 128, 516, 2048, 8192];
const OPS = ['insert', 'read', 'update', 'for', 'delete'];

function resolveCelBinary(explicitCel) {
  if (explicitCel) return path.resolve(explicitCel);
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

function hasErlangToolchain() {
  for (const [bin, flag] of [['erlc', '-v'], ['erl', '+V']]) {
    const probe = spawnSync(bin, [flag], { stdio: 'ignore', windowsHide: true });
    if (probe.error || probe.status !== 0) return false;
  }
  return true;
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
    '  --max-quad=<N>        Max V_Num for O(N^2) scans before reporting skip',
    '  --max-pterm=<N>       Max V_Num for Erlang global persistent_term GC benchmark (default: 2048)',
    '  --timeout-ms=<N>      Cel VM execution timeout in milliseconds (default: 900000)',
    '  --only=<Ds1,Ds2,...>  Run only selected DsName entries',
    '  --compare-erlang      Also compile & run Erlang counterpart suite (DsTestSimple or DsTest)',
    '  --require-erlang      Fail instead of skipping if erl/erlc are missing under --compare-erlang',
    '  --cel=<PATH>          Explicit path to compiled cel binary',
    '  --jsonl=<FILE>        Write standardized metrics-bridge JSONL rows for Cel (and Erlang)',
  ].join('\n'));
  process.exit(0);
}

const compareErlang = rawArgs.includes('--compare-erlang');
const requireErlang = rawArgs.includes('--require-erlang');
const isComplex = rawArgs.includes('--complex');
const quick = rawArgs.includes('--quick');
const celBinArg = rawArgs.find(a => a.startsWith('--cel='));
const explicitCelBin = celBinArg ? celBinArg.slice('--cel='.length) : null;
const jsonlArg = rawArgs.find(a => a.startsWith('--jsonl='));
const jsonlPath = jsonlArg ? path.resolve(jsonlArg.slice('--jsonl='.length)) : null;
const maxPtermArg = rawArgs.find(a => a.startsWith('--max-pterm='));
const timeoutArg = rawArgs.find(a => a.startsWith('--timeout-ms='));
const timeoutMs = timeoutArg ? Math.max(30000, Number(timeoutArg.slice('--timeout-ms='.length))) : 900000;

const runnerOnlyFlags = new Set(['--compare-erlang', '--require-erlang']);
const celArgs = rawArgs.filter(a =>
  !runnerOnlyFlags.has(a) &&
  !a.startsWith('--cel=') &&
  !a.startsWith('--jsonl=') &&
  !a.startsWith('--max-pterm=') &&
  !a.startsWith('--timeout-ms=')
);

const sizesArg = celArgs.find(a => a.startsWith('--sizes='));
const cntArg = celArgs.find(a => a.startsWith('--cnt='));
const maxQuadArg = celArgs.find(a => a.startsWith('--max-quad='));
const onlyArg = celArgs.find(a => a.startsWith('--only='));

const vNums = sizesArg
  ? sizesArg.slice('--sizes='.length).split(',').map(s => Number(s.trim())).filter(Boolean)
  : (quick ? QUICK_V_NUMS : DEFAULT_V_NUMS);
const cnt = cntArg ? Math.max(1, Number(cntArg.slice('--cnt='.length))) : (quick ? 4 : 12);
const maxQuad = maxQuadArg ? Math.max(8, Number(maxQuadArg.slice('--max-quad='.length))) : (quick ? 2048 : 4096);
const maxPterm = maxPtermArg ? Math.max(8, Number(maxPtermArg.slice('--max-pterm='.length))) : Math.min(maxQuad, 2048);
const onlyList = onlyArg
  ? onlyArg.slice('--only='.length).split(',').map(s => s.trim()).filter(Boolean)
  : null;

function parseMetricCell(token) {
  if (!token || token === 'notSupport' || token === 'noSupport' || token === 'skip') return null;
  if (token.endsWith('ns')) {
    const v = Number(token.slice(0, -2));
    return Number.isFinite(v) ? v : null;
  }
  return null;
}

function parseSizeCell(token) {
  if (!token || token === 'noSize' || token === 'skip') return null;
  const v = Number(token);
  return Number.isFinite(v) ? v : null;
}

// Parse 8-column trimmed-mean tables (`DsName V_Num insert/per read/per update/per for/per delete/per termSize`).
function parseAvgTables(text) {
  const rows = [];
  let inAvgSection = false;
  for (const rawLine of text.split(/\r?\n/)) {
    const trimmed = rawLine.trim();
    if (!trimmed || /^=+$/.test(trimmed)) continue;
    const cols = trimmed.split(/\s+/);
    if (cols[0] === 'DsName') {
      inAvgSection = cols.length === 8 && cols[2] === 'insert/per';
      continue;
    }
    if (!inAvgSection || cols.length !== 8) continue;
    const vNum = Number(cols[1]);
    if (!Number.isFinite(vNum) || vNum <= 0) continue;
    rows.push({
      dsName: cols[0],
      vNum,
      metrics: {
        insert: parseMetricCell(cols[2]),
        read: parseMetricCell(cols[3]),
        update: parseMetricCell(cols[4]),
        for: parseMetricCell(cols[5]),
        delete: parseMetricCell(cols[6]),
      },
      rawCells: {
        insert: cols[2],
        read: cols[3],
        update: cols[4],
        for: cols[5],
        delete: cols[6],
        termSize: cols[7],
      },
      termSize: parseSizeCell(cols[7]),
    });
  }
  return rows;
}

function buildJsonlLines(parsedRows, backend, profile, sampleCount) {
  const out = [];
  for (const row of parsedRows) {
    for (const op of OPS) {
      const ns = row.metrics[op];
      if (ns == null || !Number.isFinite(ns)) continue;
      const entry = {
        suite: 'containers',
        backend,
        profile,
        container: row.dsName,
        operation: op,
        scenario: `ds_${profile}_${row.dsName}_${op}_${row.vNum}`,
        size: row.vNum,
        samples: sampleCount,
        p50_ns: +ns.toFixed(2),
      };
      if (ns > 0) {
        entry.mops = +(1000 / ns).toFixed(4);
      }
      if (row.termSize != null) {
        entry.term_bytes = row.termSize;
      }
      out.push(JSON.stringify(entry));
    }
    if (row.termSize != null) {
      out.push(JSON.stringify({
        suite: 'containers',
        backend,
        profile,
        container: row.dsName,
        operation: 'memory',
        scenario: `ds_${profile}_${row.dsName}_memory_${row.vNum}`,
        size: row.vNum,
        samples: sampleCount,
        rss_bytes: row.termSize,
      }));
    }
  }
  return out;
}

// Write Erlang helper & missing counterpart shims so both Simple and Complex modes
// compare apples-to-apples across persistent_term, atomics, stack, queue, and bag/dup_bag tables.
function writeErlangShims(tmpDir, complexMode) {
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

  fs.writeFileSync(path.join(tmpDir, 'utGenTerm.erl'), [
    '-module(utGenTerm).',
    '-export([any/0]).',
    'any() -> ok.',
  ].join('\n'));

  if (!complexMode) {
    // Simple Stack (`[H|T]` list stack matching `SStackDs`)
    fs.writeFileSync(path.join(tmpDir, 'utSStackDs.erl'), `
-module(utSStackDs).
-export([start/2]).
start(Num, Pid) ->
  T1 = erlang:monotonic_time(),
  St = ins(1, Num, []),
  T2 = erlang:monotonic_time(),
  _ = rd(Num, St, 0),
  T3 = erlang:monotonic_time(),
  _ = walk(St, 0),
  T5 = erlang:monotonic_time(),
  _ = del(Num, St, 0),
  T6 = erlang:monotonic_time(),
  Pid ! {over, self(), T2 - T1, T3 - T2, not_support, T5 - T3, T6 - T5, utTermSize:byteSize(St)},
  exit(normal).
ins(I, Num, Acc) when I > Num -> Acc;
ins(I, Num, Acc) -> ins(I + 1, Num, [I | Acc]).
rd(0, _St, Sum) -> Sum;
rd(K, [H | _] = St, Sum) -> rd(K - 1, St, Sum + H).
walk([], Sum) -> Sum;
walk([H | T], Sum) -> walk(T, Sum + H).
del(0, _St, Sum) -> Sum;
del(K, [H | T], Sum) -> del(K - 1, T, Sum + H).
`);

    // Simple Bag & DuplicateBag ETS shims (4 values per bucket key matching `SBagTableDs` & `SDupBagDs`)
    for (const [mod, kind] of [['utSBagTableDs', 'bag'], ['utSDupBagDs', 'duplicate_bag']]) {
      fs.writeFileSync(path.join(tmpDir, `${mod}.erl`), `
-module(${mod}).
-export([start/2]).
start(Num, Pid) ->
  Ds = ets:new(test, [${kind}]),
  T1 = erlang:monotonic_time(),
  ins(1, Num, Ds),
  T2 = erlang:monotonic_time(),
  Sz = ets:info(Ds, memory) * erlang:system_info(wordsize),
  rd(1, Num, Ds),
  T3 = erlang:monotonic_time(),
  Buckets = (Num + 3) div 4,
  walk(0, Buckets, Ds),
  T5 = erlang:monotonic_time(),
  del(1, Num, Ds),
  T6 = erlang:monotonic_time(),
  Pid ! {over, self(), T2 - T1, T3 - T2, not_support, T5 - T3, T6 - T5, Sz},
  exit(normal).
ins(I, Num, _Ds) when I > Num -> ok;
ins(I, Num, Ds) -> ets:insert(Ds, {(I - 1) div 4, I}), ins(I + 1, Num, Ds).
rd(I, Num, _Ds) when I > Num -> ok;
rd(I, Num, Ds) ->
  K = (I - 1) div 4,
  _ = lists:member({K, I}, ets:lookup(Ds, K)),
  rd(I + 1, Num, Ds).
walk(K, Buckets, _Ds) when K >= Buckets -> ok;
walk(K, Buckets, Ds) -> _ = ets:lookup(Ds, K), walk(K + 1, Buckets, Ds).
del(I, Num, _Ds) when I > Num -> ok;
del(I, Num, Ds) -> ets:delete_object(Ds, {(I - 1) div 4, I}), del(I + 1, Num, Ds).
`);
    }

    // Simple persistent_term shim with full 5 ops + memory + complete key cleanup
    fs.writeFileSync(path.join(tmpDir, 'utSPTermDs.erl'), `
-module(utSPTermDs).
-export([start/2]).
start(Num, Pid) ->
  T1 = erlang:monotonic_time(),
  ins(1, Num, 0),
  T2 = erlang:monotonic_time(),
  #{memory := Mem} = persistent_term:info(),
  rd(1, Num, 0),
  T3 = erlang:monotonic_time(),
  ins(1, Num, 1),
  T4 = erlang:monotonic_time(),
  _ = persistent_term:get(),
  T5 = erlang:monotonic_time(),
  del(1, Num),
  T6 = erlang:monotonic_time(),
  Pid ! {over, self(), T2 - T1, T3 - T2, T4 - T3, T5 - T4, T6 - T5, Mem},
  exit(normal).
ins(I, Num, _Delta) when I > Num -> ok;
ins(I, Num, Delta) -> persistent_term:put({spt_bench, I}, I + Delta), ins(I + 1, Num, Delta).
rd(I, Num, Sum) when I > Num -> Sum;
rd(I, Num, Sum) -> V = persistent_term:get({spt_bench, I}), rd(I + 1, Num, Sum + V).
del(I, Num) when I > Num -> ok;
del(I, Num) -> persistent_term:erase({spt_bench, I}), del(I + 1, Num).
`);

    // Simple atomics array shim (`atomics:new(Num, [{signed, false}])`)
    fs.writeFileSync(path.join(tmpDir, 'utSAtomicsDs.erl'), `
-module(utSAtomicsDs).
-export([start/2]).
start(Num, Pid) ->
  Ref = atomics:new(Num, [{signed, false}]),
  #{memory := Mem} = atomics:info(Ref),
  T1 = erlang:monotonic_time(),
  ins(1, Num, Ref),
  T2 = erlang:monotonic_time(),
  rd(1, Num, Ref, 0),
  T3 = erlang:monotonic_time(),
  upd(1, Num, Ref),
  T4 = erlang:monotonic_time(),
  rd(1, Num, Ref, 0),
  T5 = erlang:monotonic_time(),
  Pid ! {over, self(), T2 - T1, T3 - T2, T4 - T3, T5 - T4, not_support, Mem},
  exit(normal).
ins(I, Num, _Ref) when I > Num -> ok;
ins(I, Num, Ref) -> atomics:put(Ref, I, I), ins(I + 1, Num, Ref).
rd(I, Num, _Ref, Sum) when I > Num -> Sum;
rd(I, Num, Ref, Sum) -> rd(I + 1, Num, Ref, Sum + atomics:get(Ref, I)).
upd(I, Num, _Ref) when I > Num -> ok;
upd(I, Num, Ref) -> _ = atomics:add_get(Ref, I, 1), upd(I + 1, Num, Ref).
`);
  } else {
    // Complex Queue (`queue` with `utTestDs:makeV/1` matching `QueueDs`)
    fs.writeFileSync(path.join(tmpDir, 'utQueueDs.erl'), `
-module(utQueueDs).
-export([start/2]).
start(Num, Pid) ->
  T1 = erlang:monotonic_time(),
  Q = ins(1, Num, queue:new()),
  T2 = erlang:monotonic_time(),
  Sz = utTermSize:byteSize(Q),
  rd(Num, Q),
  T3 = erlang:monotonic_time(),
  _ = queue:to_list(Q),
  T5 = erlang:monotonic_time(),
  del(Num, Q),
  T6 = erlang:monotonic_time(),
  Pid ! {over, self(), T2 - T1, T3 - T2, not_support, T5 - T3, T6 - T5, Sz},
  exit(normal).
ins(I, Num, Q) when I > Num -> Q;
ins(I, Num, Q) -> ins(I + 1, Num, queue:in(utTestDs:makeV(I), Q)).
rd(0, _Q) -> ok;
rd(K, Q) -> _ = queue:get(Q), rd(K - 1, Q).
del(0, _Q) -> ok;
del(K, Q) -> {_, Next} = queue:out(Q), del(K - 1, Next).
`);

    // Complex Stack (`[H|T]` with `utTestDs:makeV/1` matching `StackDs`)
    fs.writeFileSync(path.join(tmpDir, 'utStackDs.erl'), `
-module(utStackDs).
-export([start/2]).
start(Num, Pid) ->
  T1 = erlang:monotonic_time(),
  St = ins(1, Num, []),
  T2 = erlang:monotonic_time(),
  Sz = utTermSize:byteSize(St),
  rd(Num, St),
  T3 = erlang:monotonic_time(),
  walk(St),
  T5 = erlang:monotonic_time(),
  del(Num, St),
  T6 = erlang:monotonic_time(),
  Pid ! {over, self(), T2 - T1, T3 - T2, not_support, T5 - T3, T6 - T5, Sz},
  exit(normal).
ins(I, Num, Acc) when I > Num -> Acc;
ins(I, Num, Acc) -> ins(I + 1, Num, [utTestDs:makeV(I) | Acc]).
rd(0, _St) -> ok;
rd(K, [H | _] = St) -> _ = H, rd(K - 1, St).
walk([]) -> ok;
walk([_ | T]) -> walk(T).
del(0, _St) -> ok;
del(K, [_ | T]) -> del(K - 1, T).
`);

    // Complex Bag & DuplicateBag ETS shims (`makeK` bucket + `makeV` object matching `BagTableDs` & `DupBagDs`)
    for (const [mod, kind] of [['utBagTableDs', 'bag'], ['utDupBagDs', 'duplicate_bag']]) {
      fs.writeFileSync(path.join(tmpDir, `${mod}.erl`), `
-module(${mod}).
-export([start/2]).
start(Num, Pid) ->
  Ds = ets:new(test, [${kind}]),
  T1 = erlang:monotonic_time(),
  ins(1, Num, Ds),
  T2 = erlang:monotonic_time(),
  Sz = ets:info(Ds, memory) * erlang:system_info(wordsize),
  rd(1, Num, Ds),
  T3 = erlang:monotonic_time(),
  Buckets = (Num + 3) div 4,
  walk(1, Buckets, Ds),
  T5 = erlang:monotonic_time(),
  del(1, Num, Ds),
  T6 = erlang:monotonic_time(),
  Pid ! {over, self(), T2 - T1, T3 - T2, not_support, T5 - T3, T6 - T5, Sz},
  exit(normal).
ins(I, Num, _Ds) when I > Num -> ok;
ins(I, Num, Ds) ->
  K = utTestDs:makeK(((I - 1) div 4) + 1),
  ets:insert(Ds, {K, utTestDs:makeV(I)}),
  ins(I + 1, Num, Ds).
rd(I, Num, _Ds) when I > Num -> ok;
rd(I, Num, Ds) ->
  K = utTestDs:makeK(((I - 1) div 4) + 1),
  Obj = {K, utTestDs:makeV(I)},
  _ = lists:member(Obj, ets:lookup(Ds, K)),
  rd(I + 1, Num, Ds).
walk(B, Buckets, _Ds) when B > Buckets -> ok;
walk(B, Buckets, Ds) ->
  _ = ets:lookup(Ds, utTestDs:makeK(B)),
  walk(B + 1, Buckets, Ds).
del(I, Num, _Ds) when I > Num -> ok;
del(I, Num, Ds) ->
  K = utTestDs:makeK(((I - 1) div 4) + 1),
  ets:delete_object(Ds, {K, utTestDs:makeV(I)}),
  del(I + 1, Num, Ds).
`);
    }

    // Clean Complex persistent_term shim measuring all 5 ops + memory + full erase (no global key leak!)
    fs.writeFileSync(path.join(tmpDir, 'utPTermDs.erl'), `
-module(utPTermDs).
-export([start/2]).
start(Num, Pid) ->
  T1 = erlang:monotonic_time(),
  ins1(1, Num),
  T2 = erlang:monotonic_time(),
  #{memory := Mem} = persistent_term:info(),
  rd(1, Num),
  T3 = erlang:monotonic_time(),
  upd(1, Num),
  T4 = erlang:monotonic_time(),
  _ = persistent_term:get(),
  T5 = erlang:monotonic_time(),
  del(1, Num),
  T6 = erlang:monotonic_time(),
  Pid ! {over, self(), T2 - T1, T3 - T2, T4 - T3, T5 - T4, T6 - T5, Mem},
  exit(normal).
ins1(I, Num) when I > Num -> ok;
ins1(I, Num) -> persistent_term:put(utTestDs:makeK(I), utTestDs:makeV(I)), ins1(I + 1, Num).
rd(I, Num) when I > Num -> ok;
rd(I, Num) -> _ = persistent_term:get(utTestDs:makeK(I)), rd(I + 1, Num).
upd(I, Num) when I > Num -> ok;
upd(I, Num) -> persistent_term:put(utTestDs:makeK(I), utTestDs:makeV2(I)), upd(I + 1, Num).
del(I, Num) when I > Num -> ok;
del(I, Num) -> persistent_term:erase(utTestDs:makeK(I)), del(I + 1, Num).
`);
  }
}

function selectErlangModules(complexMode, onlyNames) {
  const simpleSpecs = [
    { mod: 'utSPdDs', dir: 'repo', celPeers: ['SPdDs'] },
    { mod: 'utSTupleDs', dir: 'repo', celPeers: ['STupleDs'] },
    { mod: 'utSArrayDs', dir: 'repo', celPeers: ['SVecDs', 'SArrayDs'] },
    { mod: 'utSListsDs', dir: 'repo', celPeers: ['SListsDs'] },
    { mod: 'utSMapsDs', dir: 'repo', celPeers: ['SMapsDs'] },
    { mod: 'utSQueueDs', dir: 'repo', celPeers: ['SQueueDs'] },
    { mod: 'utSStackDs', dir: 'tmp', celPeers: ['SStackDs'] },
    { mod: 'utSSetsDs', dir: 'repo', celPeers: ['SSetsDs'] },
    { mod: 'utSGb_setsDs', dir: 'repo', celPeers: ['SGb_setsDs'] },
    { mod: 'utSOrdsetsDs', dir: 'repo', celPeers: ['SOrdsetsDs'] },
    { mod: 'utSOrddictDs', dir: 'repo', celPeers: ['SOrddictDs'] },
    { mod: 'utSGb_treesDs', dir: 'repo', celPeers: ['SGb_treesDs'] },
    { mod: 'utSEtsSetDs', dir: 'repo', celPeers: ['SEtsSetDs', 'STableSetDs'] },
    { mod: 'utSEtsOrdDs', dir: 'repo', celPeers: ['SEtsOrdDs', 'STableOrdDs'] },
    { mod: 'utSBagTableDs', dir: 'tmp', celPeers: ['SBagTableDs'] },
    { mod: 'utSDupBagDs', dir: 'tmp', celPeers: ['SDupBagDs'] },
    { mod: 'utSPTermDs', dir: 'tmp', celPeers: ['SPTermDs'] },
    { mod: 'utSAtomicsDs', dir: 'tmp', celPeers: ['SAtomicsDs'] },
  ];

  const complexSpecs = [
    { mod: 'utPdDs', dir: 'repo', celPeers: ['PdDs'] },
    { mod: 'utTupleDs', dir: 'repo', celPeers: ['TupleDs'] },
    { mod: 'utArrayDs', dir: 'repo', celPeers: ['VecDs', 'ArrayDs'] },
    { mod: 'utListsDs', dir: 'repo', celPeers: ['ListsDs'] },
    { mod: 'utMapsDs', dir: 'repo', celPeers: ['MapsDs'] },
    { mod: 'utQueueDs', dir: 'tmp', celPeers: ['QueueDs'] },
    { mod: 'utStackDs', dir: 'tmp', celPeers: ['StackDs'] },
    { mod: 'utSetsDs', dir: 'repo', celPeers: ['SetsDs'] },
    { mod: 'utGb_setsDs', dir: 'repo', celPeers: ['Gb_setsDs'] },
    { mod: 'utOrdsetsDs', dir: 'repo', celPeers: ['OrdsetsDs'] },
    { mod: 'utOrddictDs', dir: 'repo', celPeers: ['OrddictDs'] },
    { mod: 'utGb_treesDs', dir: 'repo', celPeers: ['Gb_treesDs'] },
    { mod: 'utDictDs', dir: 'repo', celPeers: ['DictDs'] },
    { mod: 'utEtsSetDs', dir: 'repo', celPeers: ['EtsSetDs', 'TableSetDs'] },
    { mod: 'utEtsOrdDs', dir: 'repo', celPeers: ['EtsOrdDs', 'TableOrdDs'] },
    { mod: 'utBagTableDs', dir: 'tmp', celPeers: ['BagTableDs'] },
    { mod: 'utDupBagDs', dir: 'tmp', celPeers: ['DupBagDs'] },
    { mod: 'utPTermDs', dir: 'tmp', celPeers: ['PTermDs'] },
  ];

  const allSpecs = complexMode ? complexSpecs : simpleSpecs;
  if (!onlyNames || onlyNames.length === 0) return allSpecs;
  const wanted = new Set(onlyNames);
  return allSpecs.filter(s => s.celPeers.some(p => wanted.has(p)) || wanted.has(s.mod.slice(2)));
}

function runErlangSuite(complexMode) {
  const specs = selectErlangModules(complexMode, onlyList);
  if (specs.length === 0) return [];

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'cel-erl-dstest-'));
  try {
    writeErlangShims(tmpDir, complexMode);
    const erlRepoDir = path.join(measureDir, 'erlang', complexMode ? 'DsTest' : 'DsTestSimple');
    const filesToCompile = [
      path.join(tmpDir, 'utTermSize.erl'),
      path.join(tmpDir, 'utList.erl'),
      path.join(tmpDir, 'utGenTerm.erl'),
    ];
    if (complexMode) {
      filesToCompile.push(path.join(erlRepoDir, 'utTestDs.erl'));
    }
    for (const s of specs) {
      const baseDir = s.dir === 'tmp' ? tmpDir : erlRepoDir;
      filesToCompile.push(path.join(baseDir, `${s.mod}.erl`));
    }

    const modAtoms = specs.map(s => s.mod).join(', ');
    const listCap = complexMode ? Math.max(8, Math.floor(maxQuad / 2)) : maxQuad;
    const ordsetCap = maxQuad * 2;
    const suiteTitle = complexMode ? 'DsTest (Complex Term KV)' : 'DsTestSimple (Scalar KV)';

    const driverErl = path.join(tmpDir, 'utDsBenchRunner.erl');
    fs.writeFileSync(driverErl, `
-module(utDsBenchRunner).
-export([run/0]).
-record(tempCnt, {insert = [], read = [], update = [], for = [], delete = [], size = []}).

should_skip(Ds, Num) ->
  IsQuadList = lists:member(Ds, [utSListsDs, utSOrddictDs, utListsDs, utOrddictDs]),
  IsOrdset = lists:member(Ds, [utSOrdsetsDs, utOrdsetsDs]),
  IsPterm = lists:member(Ds, [utSPTermDs, utPTermDs]),
  (IsQuadList andalso Num > ${listCap}) orelse
  (IsOrdset andalso Num > ${ordsetCap}) orelse
  (IsPterm andalso Num > ${maxPterm}).

run() ->
  VNums = [${vNums.join(', ')}],
  DsList = [${modAtoms}],
  Cnt = ${cnt},
  io:format("~n=== [Erlang/OTP ~s] ${suiteTitle} ===~nDs benchmark...~n", [erlang:system_info(otp_release)]),
  lists:foreach(fun(Ds) ->
    case should_skip(Ds, 8) of
      true -> ok;
      false -> run_once(Ds, 8, false)
    end,
    lists:foreach(fun(Num) ->
      lists:foreach(fun(_) -> run_exe(Ds, Num) end, lists:seq(1, Cnt))
    end, VNums)
  end, DsList),
  lists:foreach(fun(Ds) ->
    print_avg(),
    lists:foreach(fun(Num) -> print_row(Ds, Num) end, VNums)
  end, DsList).

run_exe(Ds, Num) ->
  case should_skip(Ds, Num) of
    true -> store(Ds, Num, skip, skip, skip, skip, skip, no_size);
    false -> run_once(Ds, Num, true)
  end.

run_once(Ds, Num, Record) ->
  Pid = erlang:spawn_link(Ds, start, [Num, self()]),
  receive
    {over, Pid, I, R, U, F, D, Sz} ->
      case Record of
        true -> store(Ds, Num, cvr(I), cvr(R), cvr(U), cvr(F), cvr(D), Sz);
        false -> ok
      end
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

print_row(Ds, Num) ->
  #tempCnt{insert = I, read = R, update = U, for = F, delete = D, size = Sz} = erlang:get({Ds, Num}),
  {_, DsName} = lists:split(2, atom_to_list(Ds)),
  io:format("~-12.s ~8.s ~12.s ~12.s ~14.s ~12.s ~12.s ~12.s~n",
    [DsName, integer_to_list(Num), avg_t(I, Num), avg_t(R, Num),
     avg_t(U, Num), avg_t(F, Num), avg_t(D, Num), avg_s(Sz)]).

trim_list(L) ->
  Sorted = lists:sort(L),
  N = length(Sorted),
  case N >= 3 of
    true -> lists:sublist(Sorted, 2, N - 2);
    false -> Sorted
  end.

avg_t([not_support | _], _) -> "notSupport";
avg_t([skip | _], _) -> "skip";
avg_t(L, Num) ->
  Sub = trim_list(L),
  AvgCnt = length(Sub),
  float_to_list(lists:sum(Sub) / AvgCnt / Num, [{decimals, 2}]) ++ "ns".

avg_s([no_size | _], ) -> "noSize";
avg_s(L) ->
  case L of
    [no_size | _] -> "noSize";
    _ ->
      Sub = trim_list(L),
      AvgCnt = length(Sub),
      integer_to_list(erlang:trunc(lists:sum(Sub) / AvgCnt))
  end.
`.replace('avg_s([no_size | _], ) -> "noSize";\n', ''));
    filesToCompile.push(driverErl);

    const comp = spawnSync('erlc', ['-o', tmpDir, ...filesToCompile], { encoding: 'utf8' });
    if (comp.status !== 0) {
      throw new Error(`erlc failed:\n${comp.stderr || comp.stdout}`);
    }
    const run = spawnSync('erl', ['-noshell', '-pa', tmpDir, '-eval', 'utDsBenchRunner:run(), halt().'], {
      encoding: 'utf8',
      maxBuffer: 64 * 1024 * 1024,
    });
    if (run.status !== 0) {
      throw new Error(`erl failed:\n${run.stderr || run.stdout}`);
    }
    process.stdout.write(run.stdout);
    return parseAvgTables(run.stdout);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

function printComparisonSummary(celRows, erlRows, complexMode) {
  if (celRows.length === 0 || erlRows.length === 0) return;

  const pairs = complexMode
    ? [
        ['PdDs', 'PdDs'],
        ['TupleDs', 'TupleDs'],
        ['VecDs', 'ArrayDs'],
        ['ListsDs', 'ListsDs'],
        ['MapsDs', 'MapsDs'],
        ['QueueDs', 'QueueDs'],
        ['StackDs', 'StackDs'],
        ['SetsDs', 'SetsDs'],
        ['OrdsetsDs', 'OrdsetsDs'],
        ['Gb_treesDs', 'Gb_treesDs'],
        ['EtsSetDs', 'EtsSetDs'],
        ['EtsOrdDs', 'EtsOrdDs'],
        ['TableSetDs', 'EtsSetDs'],
        ['TableOrdDs', 'EtsOrdDs'],
        ['BagTableDs', 'BagTableDs'],
        ['DupBagDs', 'DupBagDs'],
        ['PTermDs', 'PTermDs'],
      ]
    : [
        ['SPdDs', 'SPdDs'],
        ['STupleDs', 'STupleDs'],
        ['SVecDs', 'SArrayDs'],
        ['SListsDs', 'SListsDs'],
        ['SMapsDs', 'SMapsDs'],
        ['SQueueDs', 'SQueueDs'],
        ['SStackDs', 'SStackDs'],
        ['SSetsDs', 'SSetsDs'],
        ['SOrdsetsDs', 'SOrdsetsDs'],
        ['SGb_treesDs', 'SGb_treesDs'],
        ['SEtsSetDs', 'SEtsSetDs'],
        ['SEtsOrdDs', 'SEtsOrdDs'],
        ['STableSetDs', 'SEtsSetDs'],
        ['STableOrdDs', 'SEtsOrdDs'],
        ['SBagTableDs', 'SBagTableDs'],
        ['SDupBagDs', 'SDupBagDs'],
        ['SPTermDs', 'SPTermDs'],
        ['SAtomicsDs', 'SAtomicsDs'],
      ];

  const celMap = new Map(celRows.map(r => [`${r.dsName}@${r.vNum}`, r]));
  const erlMap = new Map(erlRows.map(r => [`${r.dsName}@${r.vNum}`, r]));

  const preferred = [516, 256, 128, 1024, 64, 2048, 32, 8];
  const refVNum = preferred.find(n => vNums.includes(n)) ?? vNums[Math.floor(vNums.length / 2)];

  const fmtRatio = (cNs, eNs) => {
    if (cNs == null || eNs == null) return '-';
    if (cNs <= 0 && eNs <= 0) return '1.00x';
    if (cNs <= 0) return '>99x';
    return `${(eNs / cNs).toFixed(2)}x`;
  };

  console.log(`\n=== [Cel vs Erlang Speedup (erl_ns / cel_ns, >1.00x means Cel faster) @ V_Num=${refVNum}] ===`);
  console.log(
    'Pair (Cel/Erl)'.padEnd(24) +
    'insert'.padStart(10) +
    'read'.padStart(10) +
    'update'.padStart(10) +
    'for'.padStart(10) +
    'delete'.padStart(10) +
    'erlB/celB'.padStart(12)
  );
  console.log('='.repeat(86));

  const logRatios = [];
  for (const [celDs, erlDs] of pairs) {
    for (const n of vNums) {
      const cr = celMap.get(`${celDs}@${n}`);
      const er = erlMap.get(`${erlDs}@${n}`);
      if (!cr || !er) continue;
      for (const op of OPS) {
        const cNs = cr.metrics[op];
        const eNs = er.metrics[op];
        if (cNs != null && eNs != null && cNs > 0 && eNs > 0) {
          logRatios.push(Math.log(eNs / cNs));
        }
      }
    }

    const cRef = celMap.get(`${celDs}@${refVNum}`);
    const eRef = erlMap.get(`${erlDs}@${refVNum}`);
    if (!cRef || !eRef) continue;
    const label = celDs === erlDs ? celDs : `${celDs}/${erlDs}`;
    const szRatio = (cRef.termSize != null && eRef.termSize != null && cRef.termSize > 0)
      ? `${(eRef.termSize / cRef.termSize).toFixed(2)}x`
      : '-';
    console.log(
      label.padEnd(24) +
      fmtRatio(cRef.metrics.insert, eRef.metrics.insert).padStart(10) +
      fmtRatio(cRef.metrics.read, eRef.metrics.read).padStart(10) +
      fmtRatio(cRef.metrics.update, eRef.metrics.update).padStart(10) +
      fmtRatio(cRef.metrics.for, eRef.metrics.for).padStart(10) +
      fmtRatio(cRef.metrics.delete, eRef.metrics.delete).padStart(10) +
      szRatio.padStart(12)
    );
  }

  if (logRatios.length > 0) {
    const geoMean = Math.exp(logRatios.reduce((a, b) => a + b, 0) / logRatios.length);
    console.log(
      `Geometric-mean speedup across ${logRatios.length} paired (container, V_Num, op) cells: ${geoMean.toFixed(2)}x`
    );
  }
}

const celBin = resolveCelBinary(explicitCelBin);
const modeLabel = isComplex ? 'Complex Term KV' : 'Simple Scalar KV';
console.log(`=== [Cel] Multi-Container Benchmark (${modeLabel}, ds_test.cer) ===`);
const res = spawnSync(
  celBin,
  ['run-project', '--timeout-ms', String(timeoutMs), measureDir, 'ds_test', '--', ...celArgs],
  {
    cwd: repoRoot,
    encoding: 'utf8',
    maxBuffer: 64 * 1024 * 1024,
  }
);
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
const celCleanStdout = lines.join('\n');
console.log(celCleanStdout);
const celRows = parseAvgTables(celCleanStdout);

let erlRows = [];
if (compareErlang) {
  if (!hasErlangToolchain()) {
    const msg = '[skip] erl/erlc not found in PATH; skipping Erlang container comparison.';
    if (requireErlang) {
      process.stderr.write(`${msg}\n`);
      process.exit(1);
    }
    console.log(`\n${msg}`);
  } else {
    erlRows = runErlangSuite(isComplex);
    printComparisonSummary(celRows, erlRows, isComplex);
  }
}

if (jsonlPath) {
  const profile = isComplex ? 'complex' : 'simple';
  const allJsonl = [
    ...buildJsonlLines(celRows, 'cel', profile, cnt),
    ...buildJsonlLines(erlRows, 'erlang', profile, cnt),
  ];
  fs.mkdirSync(path.dirname(jsonlPath), { recursive: true });
  fs.writeFileSync(jsonlPath, allJsonl.join('\n') + (allJsonl.length ? '\n' : ''));
}
