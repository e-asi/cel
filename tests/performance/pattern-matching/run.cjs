'use strict';

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { parseArgs } = require('node:util');
const { buildWorkloads } = require('./workloads.cjs');

const { values: options } = parseArgs({ options: {
    worker: { type: 'string' }, output: { type: 'string' }, quick: { type: 'boolean' },
} });
assert(options.worker && options.output, 'usage: node run.cjs --worker EXE --output NEW_DIR [--quick]');
const worker = path.resolve(options.worker);
const out = path.resolve(options.output);
fs.mkdirSync(path.dirname(out), { recursive: true });
fs.mkdirSync(out);

const counts = options.quick ? [8] : [4, 8, 64, 512];
const rounds = options.quick ? 1 : 3;
const operations = options.quick ? 256 : 16_384;
const warmups = options.quick ? 1 : 2;
const samples = options.quick ? 2 : 7;
const { definitions, cases } = buildWorkloads(counts);
const entries = cases.map(c => c.name);
const sources = { cel: path.join(out, 'workloads.cer'), otp: path.join(out, 'pattern_workloads.erl') };
fs.writeFileSync(sources.cel, 'import list;\n\n' + definitions.cel.join('\n\n') + '\n');
fs.writeFileSync(sources.otp, `-module(pattern_workloads).
-export([main/0, ${entries.map(entry => `${entry}/2`).join(', ')}]).

main() ->
    [Count, Seed, Warmups, Samples | Entries] = init:get_plain_arguments(),
    N = list_to_integer(Count), S = list_to_integer(Seed),
    Last = list_to_integer(Warmups) + list_to_integer(Samples) - 1,
    lists:foreach(fun(Entry) ->
        F = list_to_existing_atom(Entry),
        lists:foreach(fun(I) ->
            Start = os:perf_counter(nanosecond),
            Checksum = ?MODULE:F(N, S),
            Elapsed = os:perf_counter(nanosecond) - Start,
            io:format("~s,~B,~B,~B,beam~n", [Entry, I, Elapsed, Checksum])
        end, lists:seq(0, Last))
    end, Entries),
    halt().

${definitions.otp.join('\n\n')}
`);

function run(label, file, args) {
    const result = spawnSync(file, args.map(String), {
        encoding: 'utf8', windowsHide: true, timeout: 300_000, maxBuffer: 16 * 1024 * 1024,
    });
    fs.writeFileSync(path.join(out, `${label}.stdout`), result.stdout ?? '');
    fs.writeFileSync(path.join(out, `${label}.stderr`), result.stderr ?? '');
    assert(result.status === 0, `${label} failed (${result.error?.message ?? result.status}): ${result.stderr || result.stdout}`);
    return result.stdout.trim().split(/\r?\n/).filter(Boolean);
}

function checksum({ expected }, seed) {
    let total = 0;
    let x = seed;
    for (let i = 0; i < operations; i++) {
        x = (x * 5 + 1) & 65535;
        total += expected(x, x >> 5, seed);
    }
    return total;
}

const backends = ['mir', 'jit', 'otp'];
const expectedBackend = { mir: 'mir', jit: 'cranelift-jit', otp: 'beam' };
const sha256 = file => createHash('sha256').update(fs.readFileSync(file)).digest('hex');
fs.writeFileSync(path.join(out, 'environment.json'), JSON.stringify({
    started: new Date(), commit: run('git', 'git', ['rev-parse', 'HEAD'])[0],
    platform: process.platform, os: os.release(), cpu: os.cpus()[0]?.model, threads: os.availableParallelism(),
    otp: run('otp-version', 'erl', ['-noshell', '+S', '1:1', '-eval', 'io:put_chars(erlang:system_info(otp_release)),halt().'])[0],
    counts, rounds, operations, warmups, samples, entries, backends, worker,
    sha256: { cel: sha256(sources.cel), otp: sha256(sources.otp), worker: sha256(worker) },
}, null, 2) + '\n');
run('erlc', 'erlc', ['-o', out, sources.otp]);
const raw = path.join(out, 'samples.jsonl');
const unsupported = [];
const measured = [];
for (let round = 1; round <= rounds; round++) {
    const seed = 37 + 83 * (round - 1);
    const checksums = new Map(cases.map(item => [item.name, checksum(item, seed)]));
    const order = backends.slice(round - 1).concat(backends.slice(0, round - 1));
    for (const mode of order) {
        const args = [operations, seed, warmups, samples, ...entries];
        const report = mode === 'otp'
            ? run(`${mode}-${round}`, 'erl', ['-noshell', '+S', '1:1', '-pa', out, '-s', 'pattern_workloads', 'main', '-extra', ...args])
            : run(`${mode}-${round}`, worker, [sources.cel, mode, ...args]);
        const seen = new Map();
        for (const line of report) {
            const [name, indexText, elapsedText, checksumText, backend] = line.split(',');
            assert(checksums.has(name), `unexpected row from ${mode}: ${line}`);
            const next = seen.get(name) ?? 0;
            if (indexText === 'unsupported') {
                assert(mode === 'jit' && next === 0, `unexpected fallback: ${line}`);
                unsupported.push({ case: name, mode, round, reason: line.split(',').slice(2).join(',') });
                seen.set(name, warmups + samples);
                continue;
            }
            const index = Number(indexText);
            const elapsed_ns = Number(elapsedText);
            const digest = Number(checksumText);
            assert(index === next && index < warmups + samples && elapsed_ns > 0 && backend === expectedBackend[mode] &&
                digest === checksums.get(name), `invalid sample from ${mode}, expected checksum ${checksums.get(name)}: ${line}`);
            const row = { case: name, mode, backend, round, index, seed, operations, elapsed_ns,
                digest, warmup: index < warmups, ns_per_operation: elapsed_ns / operations };
            fs.appendFileSync(raw, JSON.stringify(row) + '\n');
            if (!row.warmup) measured.push(row);
            seen.set(name, next + 1);
        }
        for (const name of entries) assert.equal(seen.get(name), warmups + samples, `missing samples: ${name}/${mode}`);
    }
}

function median(numbers) {
    const sorted = [...numbers].sort((a, b) => a - b);
    return (sorted[Math.floor((sorted.length - 1) / 2)] + sorted[Math.floor(sorted.length / 2)]) / 2;
}

const statistics = entries.flatMap(name => backends.flatMap(mode => {
    const rows = measured.filter(row => row.case === name && row.mode === mode);
    if (rows.length !== rounds * samples) return [];
    const values = rows.map(row => row.ns_per_operation);
    const round_medians = Array.from({ length: rounds }, (_, i) =>
        median(rows.filter(row => row.round === i + 1).map(row => row.ns_per_operation)));
    return [{ case: name, mode, backend: rows[0].backend, samples: values.length,
        median_ns: median(values), min_ns: Math.min(...values), max_ns: Math.max(...values), round_medians }];
}));
const byKey = new Map(statistics.map(row => [`${row.case}/${row.mode}`, row]));
function compare(left, leftMode, right, rightMode) {
    const a = byKey.get(`${left}/${leftMode}`);
    const b = byKey.get(`${right}/${rightMode}`);
    if (!a || !b) return [];
    const ratios = a.round_medians.map((value, i) => value / b.round_medians[i]);
    return [{ numerator: `${left}/${leftMode}`, denominator: `${right}/${rightMode}`,
        median_ratio: median(ratios), min_ratio: Math.min(...ratios), max_ratio: Math.max(...ratios), rounds }];
}
const comparisons = entries.flatMap(name => [
    ...compare(name, 'mir', name, 'otp'), ...compare(name, 'jit', name, 'otp'), ...compare(name, 'mir', name, 'jit'),
]);
for (const mode of backends) {
    for (const count of counts) {
        for (const mix of ['hit', 'miss', 'mixed']) {
            comparisons.push(...compare(`sparse_${count}_${mix}`, mode, `dense_${count}_${mix}`, mode));
        }
        for (const layout of ['dense', 'sparse']) {
            for (const mix of ['miss', 'mixed']) {
                comparisons.push(...compare(`${layout}_${count}_${mix}`, mode, `${layout}_${count}_hit`, mode));
            }
        }
        comparisons.push(...compare(`sparse_${count}_hole`, mode, `sparse_${count}_hit`, mode));
    }
    for (const mix of ['hit', 'guard_false', 'mixed']) {
        comparisons.push(...compare(`guarded_${mix}`, mode, `guarded_case_${mix}`, mode));
    }
    comparisons.push(...compare('guarded_guard_false', mode, 'guarded_hit', mode));
    comparisons.push(...compare('string_miss', mode, 'string_hit', mode));
    comparisons.push(...compare('string_mixed', mode, 'string_hit', mode));
    comparisons.push(...compare('binary_bitfield_tlv', mode, 'binary_byte_tlv', mode));
    comparisons.push(...compare('binary_signed_bitfield', mode, 'binary_signed_aligned', mode));
    comparisons.push(...compare('binary_utf16_match', mode, 'binary_utf8_match', mode));
}

function writeCsv(file, rows, fields) {
    const lines = [fields.join(','), ...rows.map(row => fields.map(field => row[field]).join(','))];
    fs.writeFileSync(path.join(out, file), lines.join('\n') + '\n');
}
writeCsv('summary.csv', statistics, ['case', 'mode', 'backend', 'samples', 'median_ns', 'min_ns', 'max_ns']);
writeCsv('ratios.csv', comparisons, ['numerator', 'denominator', 'median_ratio', 'min_ratio', 'max_ratio', 'rounds']);
fs.writeFileSync(path.join(out, 'summary.json'), JSON.stringify({ statistics, comparisons, unsupported }, null, 2) + '\n');
for (const row of statistics) {
    console.log(JSON.stringify({ suite: 'patterns', case: `${row.case}/${row.mode}`, backend: row.backend,
        median_us: row.median_ns / 1000, samples: row.samples, verified: true }));
}
console.log(`Pattern workloads: ${entries.length}, measured backend rows: ${statistics.length}, unsupported samples: ${unsupported.length}. Results: ${out}`);
