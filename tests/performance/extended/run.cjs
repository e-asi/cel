'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { parseArgs } = require('node:util');

const root = path.resolve(__dirname, '../../..');
const { values: opts } = parseArgs({
    options: {
        quick: { type: 'boolean' },
        output: { type: 'string' },
        workers: { type: 'string' },
        'cel-bin': { type: 'string' },
    },
});
const quick = Boolean(opts.quick);
const outDir = path.resolve(opts.output ?? path.join(root, 'target', 'extended-bench'));
fs.mkdirSync(outDir, { recursive: true });
const reps = quick ? 3 : 5;
const workers = Number(opts.workers ?? 4);

function exec(cmd, args, extraEnv = {}) {
    const t0 = process.hrtime.bigint();
    const res = spawnSync(cmd, args.map(String), {
        cwd: root,
        encoding: 'utf8',
        env: { ...process.env, ...extraEnv },
    });
    const elapsedMs = Number(process.hrtime.bigint() - t0) / 1e6;
    if (res.error || res.status !== 0) {
        throw new Error(`${cmd} ${args.join(' ')} failed: ${res.error?.message ?? res.stderr ?? res.status}`);
    }
    return { stdout: res.stdout, stderr: res.stderr, elapsedMs };
}

function parseJsonLines(text) {
    return text
        .split(/\r?\n/)
        .map(l => l.trim())
        .filter(l => l.startsWith('{') && l.endsWith('}'))
        .map(l => JSON.parse(l));
}

function main() {
    const results = [];

    // 1. Rust standalone reference (-C opt-level=3)
    const rustBin = path.join(outDir, process.platform === 'win32' ? 'extended_kernels.exe' : 'extended_kernels');
    exec('rustc', ['-C', 'opt-level=3', path.join(__dirname, 'extended_kernels.rs'), '-o', rustBin]);
    const rustOut = exec(rustBin, [reps, ...(quick ? ['--quick'] : [])]);
    results.push(...parseJsonLines(rustOut.stdout));

    // 2. Erlang/OTP reference (pinned to `workers:workers` schedulers)
    const hasErl = spawnSync('erlc', ['-v'], { stdio: 'ignore' }).status === 0;
    if (hasErl) {
        exec('erlc', ['-o', outDir, path.join(__dirname, 'extended_bench.erl')]);
        const erlOut = exec('erl', [
            '-noshell', '+S', `${workers}:${workers}`,
            '-pa', outDir,
            '-s', 'extended_bench', 'main', ...(quick ? ['quick'] : []),
        ]);
        results.push(...parseJsonLines(erlOut.stdout));
    }

    // 3. Cel CLI cold-start + end-to-end extended_kernels.cer run (if cel release binary exists or buildable)
    const targetDir = process.env.CARGO_TARGET_DIR || path.join(root, 'target');
    const celBin = opts['cel-bin'] ? path.resolve(opts['cel-bin']) : path.join(targetDir, 'release', process.platform === 'win32' ? 'cel.exe' : 'cel');
    if (!fs.existsSync(celBin)) {
        exec('cargo', ['build', '--locked', '--release', '-p', 'cel']);
    }
    const celTimes = [];
    let celOutput = '';
    for (let i = 0; i < reps; i++) {
        const r = exec(celBin, ['run', path.join(__dirname, 'extended_kernels.cer')]);
        celTimes.push(r.elapsedMs);
        celOutput = r.stdout.trim();
    }
    celTimes.sort((a, b) => a - b);
    results.push({
        lang: 'cel',
        kernel: 'extended_all_cold_plus_run',
        n: quick ? 1 : 1,
        median_ms: Number(celTimes[Math.floor(celTimes.length / 2)].toFixed(4)),
        checksum: celOutput,
    });

    // Verify checksum parity across Rust and Erlang on shared kernels
    const byKernel = new Map();
    for (const r of results) {
        if (!byKernel.has(r.kernel)) byKernel.set(r.kernel, {});
        byKernel.get(r.kernel)[r.lang] = r;
    }
    for (const [kernel, langs] of byKernel) {
        if (langs.rust && langs.erlang && langs.rust.checksum !== langs.erlang.checksum) {
            throw new Error(`Checksum mismatch on ${kernel}: rust=${langs.rust.checksum} erlang=${langs.erlang.checksum}`);
        }
    }

    fs.writeFileSync(path.join(outDir, 'summary.json'), JSON.stringify({ quick, workers, results }, null, 2) + '\n');
    console.log('\n=== Extended Cross-Language Benchmark Summary ===');
    console.log('| Kernel | N | Rust (ms) | Erlang (ms) | Cel (ms) |');
    console.log('| --- | ---: | ---: | ---: | ---: |');
    for (const [kernel, langs] of byKernel) {
        const n = langs.rust?.n ?? langs.erlang?.n ?? langs.cel?.n ?? '-';
        const r = langs.rust ? langs.rust.median_ms.toFixed(3) : '-';
        const e = langs.erlang ? langs.erlang.median_ms.toFixed(3) : '-';
        const c = langs.cel ? langs.cel.median_ms.toFixed(3) : '-';
        console.log(`| ${kernel} | ${n} | ${r} | ${e} | ${c} |`);
    }
}

main();
