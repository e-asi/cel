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
        'cel-worker': { type: 'string' },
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

function fmtRatio(a, b) {
    if (!a || !b || b <= 0) return '-';
    return `${(a / b).toFixed(2)}x`;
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

    // 3. Go reference (pinned to GOMAXPROCS=workers, optional when go is absent)
    const goExe = process.env.GO || 'go';
    const hasGo = spawnSync(goExe, ['version'], { stdio: 'ignore' }).status === 0;
    if (hasGo) {
        const goBin = path.join(outDir, process.platform === 'win32' ? 'extended_bench_go.exe' : 'extended_bench_go');
        exec(goExe, ['build', '-trimpath', '-o', goBin, path.join(__dirname, 'extended_bench.go')]);
        const goOut = exec(goBin, [reps, ...(quick ? ['--quick'] : [])], { GOMAXPROCS: String(workers) });
        results.push(...parseJsonLines(goOut.stdout));
    } else {
        console.error('WARN: go toolchain not found; skipping Go extended kernels');
    }

    // 4. Cel Release per-kernel harness (`cel-eval --example extended_bench`)
    const targetDir = process.env.CARGO_TARGET_DIR || path.join(root, 'target');
    const celWorker = opts['cel-worker']
        ? path.resolve(opts['cel-worker'])
        : path.join(targetDir, 'release', 'examples', process.platform === 'win32' ? 'extended_bench.exe' : 'extended_bench');
    if (!fs.existsSync(celWorker)) {
        exec('cargo', ['build', '--locked', '--release', '-p', 'cel-eval', '--example', 'extended_bench']);
    }
    const celOut = exec(celWorker, [reps, '--workers', workers, ...(quick ? ['--quick'] : [])]);
    results.push(...parseJsonLines(celOut.stdout));

    // Verify exact checksum parity across Rust, Erlang, Go, and Cel on all shared kernels
    const byKernel = new Map();
    for (const r of results) {
        if (!byKernel.has(r.kernel)) byKernel.set(r.kernel, {});
        byKernel.get(r.kernel)[r.lang] = r;
    }
    for (const [kernel, langs] of byKernel) {
        if (kernel !== 'cel_compile_all') {
            for (const [lang, rec] of Object.entries(langs)) {
                if (!rec.checksum || rec.checksum === 0) {
                    throw new Error(
                        `Zero checksum on ${kernel} (${lang}): checksum must be non-zero to verify execution`
                    );
                }
            }
        }
        const pairs = [
            ['rust', 'erlang'],
            ['rust', 'go'],
            ['rust', 'cel'],
            ['erlang', 'go'],
            ['erlang', 'cel'],
            ['go', 'cel'],
        ];
        for (const [a, b] of pairs) {
            if (langs[a] && langs[b] && langs[a].checksum !== langs[b].checksum) {
                throw new Error(
                    `Checksum mismatch on ${kernel}: ${a}=${langs[a].checksum} ${b}=${langs[b].checksum}`
                );
            }
        }
    }

    const parityNotes = {
        actor_ring_1000: 'Token counts up 0 -> N hops across all languages; checksum equals N (non-zero).',
        codecs_zlib_roundtrip: 'One-shot compress+uncompress per iteration in Go (fresh Writer/Reader), Erlang (zlib:compress/uncompress), and Cel (O(1) CoW clone of input Binary).',
        codecs_re_match: 'Go and Erlang precompile the regex outside the loop; Cel re:replace_all takes a pattern string and hits its internal sharded LRU regex cache per call (plus O(1) CoW clone).',
    };

    fs.writeFileSync(path.join(outDir, 'summary.json'), JSON.stringify({ quick, workers, hasGo, parityNotes, results }, null, 2) + '\n');
    console.log('\n=== Extended Cross-Language Benchmark Summary ===');
    if (hasGo) {
        console.log('| Kernel | N | Rust (ms) | Erlang (ms) | Go (ms) | Cel (ms) | Cel/Rust | Cel/Erlang | Cel/Go |');
        console.log('| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |');
        for (const [kernel, langs] of byKernel) {
            const n = langs.rust?.n ?? langs.erlang?.n ?? langs.go?.n ?? langs.cel?.n ?? '-';
            const r = langs.rust ? langs.rust.median_ms.toFixed(3) : '-';
            const e = langs.erlang ? langs.erlang.median_ms.toFixed(3) : '-';
            const g = langs.go ? langs.go.median_ms.toFixed(3) : '-';
            const c = langs.cel ? langs.cel.median_ms.toFixed(3) : '-';
            const cr = fmtRatio(langs.cel?.median_ms, langs.rust?.median_ms);
            const ce = fmtRatio(langs.cel?.median_ms, langs.erlang?.median_ms);
            const cg = fmtRatio(langs.cel?.median_ms, langs.go?.median_ms);
            console.log(`| ${kernel} | ${n} | ${r} | ${e} | ${g} | ${c} | ${cr} | ${ce} | ${cg} |`);
        }
    } else {
        console.log('| Kernel | N | Rust (ms) | Erlang (ms) | Cel (ms) | Cel/Rust | Cel/Erlang |');
        console.log('| --- | ---: | ---: | ---: | ---: | ---: | ---: |');
        for (const [kernel, langs] of byKernel) {
            const n = langs.rust?.n ?? langs.erlang?.n ?? langs.cel?.n ?? '-';
            const r = langs.rust ? langs.rust.median_ms.toFixed(3) : '-';
            const e = langs.erlang ? langs.erlang.median_ms.toFixed(3) : '-';
            const c = langs.cel ? langs.cel.median_ms.toFixed(3) : '-';
            const cr = fmtRatio(langs.cel?.median_ms, langs.rust?.median_ms);
            const ce = fmtRatio(langs.cel?.median_ms, langs.erlang?.median_ms);
            console.log(`| ${kernel} | ${n} | ${r} | ${e} | ${c} | ${cr} | ${ce} |`);
        }
    }
    console.log('\nParity Notes:');
    for (const [k, note] of Object.entries(parityNotes)) {
        console.log(`- ${k}: ${note}`);
    }
}

main();
