'use strict';

const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');

const ROOT = path.resolve(__dirname, '..', '..', '..');
const SUITE_DIR = __dirname;
const DEFAULT_TIMEOUT_MS = 180_000;

function parseArgs(argv) {
    let quick = false;
    let workers = 4;
    let output = path.join(ROOT, 'target', 'perf-tcp-steady');
    for (let i = 0; i < argv.length; i++) {
        const a = argv[i];
        if (a === '--quick') quick = true;
        else if (a === '--workers') workers = Number(argv[++i]);
        else if (a === '--output') output = path.resolve(argv[++i]);
    }
    return { quick, workers, output };
}

function exec(cmd, args, opts = {}) {
    const res = spawnSync(cmd, args, {
        cwd: opts.cwd || ROOT,
        env: opts.env || process.env,
        encoding: 'utf8',
        maxBuffer: 64 * 1024 * 1024,
        timeout: opts.timeout ?? DEFAULT_TIMEOUT_MS,
        windowsHide: true,
    });
    if (res.error || res.status !== 0) {
        throw new Error(`${cmd} ${args.join(' ')} failed: ${res.error?.message ?? res.stderr ?? res.status}`);
    }
    return res.stdout;
}

function parseJsonLines(text) {
    return text.split(/\r?\n/).map(s => s.trim()).filter(s => s.startsWith('{')).map(s => JSON.parse(s));
}

function main() {
    const cfg = parseArgs(process.argv.slice(2));
    fs.mkdirSync(cfg.output, { recursive: true });
    const flag = cfg.quick ? ['--quick'] : [];
    const results = [];
    const suffix = process.platform === 'win32' ? '.exe' : '';

    // 1. Rust
    const rustBin = path.join(cfg.output, 'tcp_steady_rust' + suffix);
    exec('rustc', ['-C', 'opt-level=3', path.join(SUITE_DIR, 'tcp_steady_rust.rs'), '-o', rustBin]);
    results.push(...parseJsonLines(exec(rustBin, flag)));

    // 2. Erlang
    exec('erlc', ['-o', cfg.output, path.join(SUITE_DIR, 'tcp_steady_erl.erl')]);
    const erlArgs = ['-noshell', '+S', `${cfg.workers}:${cfg.workers}`, '-pa', cfg.output, '-s', 'tcp_steady_erl', 'main'];
    if (cfg.quick) erlArgs.push('-extra', '--quick');
    results.push(...parseJsonLines(exec('erl', erlArgs)));

    // 3. Go
    const goBin = process.env.GO || 'go';
    const goCheck = spawnSync(goBin, ['version'], { encoding: 'utf8', windowsHide: true });
    const hasGo = !goCheck.error && goCheck.status === 0;
    if (hasGo) {
        const goOut = path.join(cfg.output, 'tcp_steady_go' + suffix);
        exec(goBin, ['build', '-trimpath', '-o', goOut, path.join(SUITE_DIR, 'tcp_steady_go.go')]);
        results.push(...parseJsonLines(exec(goOut, flag, {
            env: { ...process.env, GOMAXPROCS: String(cfg.workers) },
        })));
    } else {
        console.error('WARN: go toolchain not found; skipping Go');
    }

    // 4. Cel
    const cargoTargetDir = process.env.CARGO_TARGET_DIR || path.join(ROOT, 'target');
    exec('cargo', ['build', '--locked', '--release', '-p', 'cel-eval', '--example', 'tcp_steady_bench'], { timeout: 600_000 });
    const celBin = path.join(cargoTargetDir, 'release', 'examples', 'tcp_steady_bench' + suffix);
    results.push(...parseJsonLines(exec(celBin, ['--workers', String(cfg.workers), ...flag])));

    // Verify checksum parity and non-zero content digest
    const byKernel = new Map();
    for (const r of results) {
        if (!byKernel.has(r.kernel)) byKernel.set(r.kernel, {});
        byKernel.get(r.kernel)[r.lang] = r;
    }
    for (const [kernel, langs] of byKernel.entries()) {
        const ref = langs.rust || langs.go || langs.erlang;
        if (!ref || !ref.checksum) {
            throw new Error(`Invalid zero/missing checksum on ${kernel}`);
        }
        for (const [lang, rec] of Object.entries(langs)) {
            if (rec.checksum !== ref.checksum) {
                throw new Error(`Checksum mismatch on ${kernel}: ${lang}=${rec.checksum} vs ${ref.lang}=${ref.checksum}`);
            }
        }
    }

    const fmtMs = r => r ? r.median_ms.toFixed(2) : '-';
    const fmtQps = r => r ? Math.round(r.n / (r.median_ms / 1000)).toLocaleString('en-US') : '-';
    const fmtRatio = (a, b) => (a && b) ? `${(a.median_ms / b.median_ms).toFixed(2)}x` : '-';

    const lines = [
        '=== Steady-State Cross-Language TCP Echo Benchmark ===',
        hasGo
            ? '| Workload | Reqs | Rust (ms) | Go (ms) | Erlang (ms) | Cel (ms) | Cel/Rust | Cel/Go | Cel/Erlang |'
            : '| Workload | Reqs | Rust (ms) | Erlang (ms) | Cel (ms) | Cel/Rust | Cel/Erlang |',
        hasGo
            ? '| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |'
            : '| --- | ---: | ---: | ---: | ---: | ---: | ---: |',
    ];
    for (const [kernel, langs] of byKernel.entries()) {
        const n = (langs.cel || langs.rust).n;
        if (hasGo) {
            lines.push(`| ${kernel} | ${n} | ${fmtMs(langs.rust)} | ${fmtMs(langs.go)} | ${fmtMs(langs.erlang)} | ${fmtMs(langs.cel)} | ${fmtRatio(langs.cel, langs.rust)} | ${fmtRatio(langs.cel, langs.go)} | ${fmtRatio(langs.cel, langs.erlang)} |`);
        } else {
            lines.push(`| ${kernel} | ${n} | ${fmtMs(langs.rust)} | ${fmtMs(langs.erlang)} | ${fmtMs(langs.cel)} | ${fmtRatio(langs.cel, langs.rust)} | ${fmtRatio(langs.cel, langs.erlang)} |`);
        }
    }
    lines.push('');
    lines.push('Throughput (req/s):');
    for (const [kernel, langs] of byKernel.entries()) {
        const parts = ['rust', 'go', 'erlang', 'cel']
            .filter(l => langs[l])
            .map(l => `${l}=${fmtQps(langs[l])}`);
        lines.push(`  ${kernel}: ${parts.join(', ')}`);
    }

    const summary = lines.join('\n');
    console.log('\n' + summary + '\n');
    fs.writeFileSync(path.join(cfg.output, 'summary.json'), JSON.stringify({ quick: cfg.quick, workers: cfg.workers, hasGo, results }, null, 2));
    fs.writeFileSync(path.join(cfg.output, 'summary.md'), summary + '\n');
    const jsonl = results.map(r => JSON.stringify({
        suite: 'tcp-steady',
        scenario: r.kernel,
        backend: r.lang,
        ops: r.n,
        median_ms: Number(r.median_ms.toFixed(4)),
        qps: Number((r.n / (r.median_ms / 1000)).toFixed(2)),
        checksum: r.checksum,
    })).join('\n') + '\n';
    fs.writeFileSync(path.join(cfg.output, 'tcp-steady.jsonl'), jsonl);
}

main();
