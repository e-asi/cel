'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { spawnSync } = require('node:child_process');
const { parseArgs } = require('node:util');
const { writeCompareArtifacts } = require('./metrics-bridge.cjs');

const root = path.resolve(__dirname, '../..');
const { values: options } = parseArgs({ options: {
    suite: { type: 'string', multiple: true },
    output: { type: 'string' },
    quick: { type: 'boolean' },
    workers: { type: 'string' },
    'with-native': { type: 'boolean' },
    help: { type: 'boolean', short: 'h' },
} });
const suites = {
    language,
    actors,
    network,
    distributed,
    containers,
    tables,
    timers,
    handlers,
    shell,
    patterns,
    extended,
    scale,
    'tcp-steady': tcpSteady,
    'feature-opt': featureOpt,
    'cel-self': celSelf,
    soak,
};
if (options.help) {
    console.log('node tests/performance/run.cjs [--suite NAME] [--quick] [--workers N] [--output DIR]');
    console.log('Suites: ' + Object.keys(suites).join(', ') + ', all. Default: language.');
    process.exit(0);
}
if (options['with-native']) {
    throw Error('LLVM AOT benchmark backend has been retired; run without --with-native');
}
const requested = options.suite ?? ['language'];
for (const suite of requested) {
    if (suite !== 'all' && !Object.hasOwn(suites, suite)) throw Error(`unknown suite ${suite}`);
}
const selected = requested.includes('all') ? Object.keys(suites) : [...new Set(requested)];
const output = path.resolve(options.output ?? path.join(root, 'target', 'performance-' + new Date().toISOString().replace(/[:.]/g, '-')));
fs.mkdirSync(path.dirname(output), { recursive: true });
fs.mkdirSync(output); // Keep every run in its own directory.
const stamp = name => path.join(output, name);
const script = name => path.join(__dirname, name);
const manifest = { started: new Date(), options, selected, runs: [] };
const quick = Boolean(options.quick);
const workers = options.workers ? Number.parseInt(options.workers, 10) : 4;
if (!Number.isInteger(workers) || workers < 1) {
    throw Error(`invalid --workers value: ${options.workers}`);
}
const width = `${workers}:${workers}`;
const trials = quick ? 1 : 3;
const duration = quick ? 200 : 2000;
const warmup = quick ? 50 : 300;
const timed = ['--duration-ms', duration, '--warmup-ms', warmup, '--trials', trials];
const suffix = process.platform === 'win32' ? '.exe' : '';
let target;
let celBinBuilt = false;

function run(name, command, args, timeout = 900_000, logDir = output) {
    fs.mkdirSync(logDir, { recursive: true });
    const stdout = path.join(logDir, name + '.stdout');
    const stderr = path.join(logDir, name + '.stderr');
    const record = { name, command, args, stdout, stderr, started: new Date() };
    console.log(`Running ${name}`);
    const out = fs.openSync(stdout, 'w');
    const err = fs.openSync(stderr, 'w');
    try {
        const result = spawnSync(command, args.map(String), {
            cwd: root, timeout, stdio: ['ignore', out, err],
            windowsHide: true,
        });
        Object.assign(record, { finished: new Date(), status: result.status, signal: result.signal, error: result.error?.message });
        manifest.runs.push(record);
        fs.writeFileSync(stamp('run.json'), JSON.stringify(manifest, null, 2) + '\n');
        if (result.error || result.status !== 0) {
            throw Error(`${name} failed (${result.error?.message ?? result.status ?? result.signal}). See ${stderr}`);
        }
    } finally {
        fs.closeSync(out);
        fs.closeSync(err);
    }
    return stdout;
}

function cargoTarget() {
    if (!target) {
        const metadata = run('cargo-metadata', 'cargo', ['metadata', '--locked', '--no-deps', '--format-version', '1']);
        target = JSON.parse(fs.readFileSync(metadata)).target_directory;
    }
    return target;
}

function example(name) {
    return path.join(cargoTarget(), 'release', 'examples', name + suffix);
}

function ensureCelBin() {
    if (!celBinBuilt) {
        run('cel-bin-build', 'cargo', ['build', '--locked', '--release', '-p', 'cel']);
        celBinBuilt = true;
    }
    return path.join(cargoTarget(), 'release', 'cel' + suffix);
}

function buildExamples(label, packages, names) {
    run(label, 'cargo', ['build', '--locked', '--release',
        ...packages.flatMap(pkg => ['-p', pkg]), ...names.flatMap(name => ['--example', name])]);
}

function compileBeam(label, modules) {
    const beam = stamp(label);
    fs.mkdirSync(beam);
    run(label + '-build', 'erlc', ['-o', beam, ...modules.map(name => script(`erlang/${name}.erl`))]);
    return beam;
}

function erlang(name, beam, module, entry, args = [], flags = []) {
    run(name, 'erl', ['-noshell', '+S', width, ...flags, '-pa', beam, '-s', module, entry, '-extra', ...args]);
}

function resolvePwsh() {
    const probePwsh = spawnSync('pwsh', ['-v'], { stdio: 'ignore', windowsHide: true });
    if (!probePwsh.error && probePwsh.status === 0) return 'pwsh';
    if (process.platform === 'win32') {
        const probeWinPs = spawnSync('powershell', ['-NoLogo', '-NoProfile', '-Command', '$PSVersionTable.PSVersion.ToString()'], {
            stdio: 'ignore',
            windowsHide: true,
        });
        if (!probeWinPs.error && probeWinPs.status === 0) return 'powershell';
    }
    return null;
}
const pwshExe = resolvePwsh();
const hasPwsh = Boolean(pwshExe);

function pwsh(name, file, args, timeout) {
    if (!pwshExe) throw Error(`PowerShell (pwsh) is not installed; cannot run ${file}`);
    run(name, pwshExe, ['-NoLogo', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', script(file), ...args], timeout);
}

// Keep paths literal when invoking a PowerShell script with an array parameter.
function psLiteral(value) {
    return "'" + String(value).replaceAll("'", "''") + "'";
}

function median(values) {
    const sorted = [...values].sort((a, b) => a - b);
    if (sorted.length === 0) return 0;
    const mid = Math.floor(sorted.length / 2);
    return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

function runActorWaitCrossPlatform() {
    const outDir = stamp('actor-wait');
    fs.mkdirSync(outDir, { recursive: true });
    const rows = [];
    for (let round = 1; round <= trials; round++) {
        const modes = round % 2 ? ['poll', 'blocking'] : ['blocking', 'poll'];
        for (const mode of modes) {
            const args = ['--remote-only', 1, '--duration-ms', duration, '--warmup-ms', warmup, '--trials', 1];
            if (mode === 'blocking') args.push('--blocking-only', 1);
            const out = run(`actor-wait-${mode}-${round}`, example('actor_bench'), args, 900_000, outDir);
            const lines = fs.readFileSync(out, 'utf8').trim().split(/\r?\n/).filter(Boolean);
            for (const line of lines) {
                try {
                    const row = JSON.parse(line);
                    rows.push({ ...row, mode, round });
                } catch {
                    // Ignore non-JSON diagnostic lines.
                }
            }
        }
    }
    fs.writeFileSync(path.join(outDir, 'actor.jsonl'), rows.map(r => JSON.stringify(r)).join('\n') + '\n');
    const summary = ['poll', 'blocking'].map(mode => {
        const group = rows.filter(r => r.mode === mode);
        const rps = group.map(r => Number(r.rpc_per_second)).filter(Number.isFinite);
        const p99 = group.map(r => Number(r.p99_us)).filter(Number.isFinite);
        return {
            mode,
            trials: group.length,
            median_rpc_per_second: median(rps),
            median_p99_us: median(p99),
        };
    });
    fs.writeFileSync(path.join(outDir, 'summary.json'), JSON.stringify(summary, null, 2) + '\n');
}

function language() {
    const dir = stamp('four-language');
    run('four-language', process.execPath, [script('four-language/run.cjs'), '--output', dir,
        ...(quick ? ['--quick'] : [])]);
    run('vm-engines', process.execPath, [script('four-language/vm-engines.cjs'), dir]);
}

function actors() {
    const cases = [
        ['p0_p2_bench', 'p0_p2_compare', ['--million', quick ? 10000 : 1000000]],
        ['p1_bench', 'p1_compare', []],
        ['actor_scale_bench', 'scale_compare', []],
    ];
    buildExamples('actors-build', ['cel-eval', 'cel-distributed'],
        ['actor_bench', 'actor_msg_bench', 'rust_actor_bench', ...cases.map(([name]) => name)]);
    const beam = compileBeam('actors-beam', [...cases.map(([, name]) => name), 'compare_erlang', 'compare_gen_server']);
    for (let trial = 1; trial <= trials; trial++) {
        for (const [name, module, args] of cases) {
            const cel = () => run(`${name}-cel-${trial}`, example(name), ['--workers', workers, ...args]);
            const otp = () => erlang(`${name}-otp-${trial}`, beam, module, 'main', args, ['+P', '2000000']);
            for (const measure of trial % 2 ? [cel, otp] : [otp, cel]) measure();
        }
    }
    run('counter-cel-local', example('actor_bench'), ['--local-only', 1, ...timed]);
    run('actor-msg-burst', example('actor_msg_bench'), []);
    run('counter-rust', example('rust_actor_bench'), timed);
    for (const module of ['compare_erlang', 'compare_gen_server'])
        erlang(`counter-${module}-local`, beam, module, 'local', timed);
    if (process.platform === 'linux') {
        for (const [name, args] of [['bulk', []], ['ping', ['--ping']], ['paced', ['--pace-chunk', 1250]]]) {
            run(`room-${name}`, 'python3', [script('actor-hot-room.py'), '--workers', workers,
                '--queue', 'both', '--rounds', quick ? 1 : 9, '--output', stamp(`room-${name}.jsonl`), ...args]);
        }
    }
}

function network() {
    buildExamples('network-build', ['cel-distributed', 'cel-eval'],
        ['rpc_bench', 'shared_tcp_bench', 'socket_cost', 'actor_bench']);
    const beam = compileBeam('network-beam', ['compare_erlang', 'compare_gen_server']);
    run('rpc-cel', example('rpc_bench'), timed);
    for (const language of ['rust', 'erlang'])
        run(`shared-tcp-${language}`, example('shared_tcp_bench'), ['--language', language, '--erl', 'erl', '--beam-dir', beam, ...timed]);
    run('socket-cost', example('socket_cost'), []);
    if (hasPwsh) {
        pwsh('actor-wait', 'actor-wait-comparison.ps1', ['-Executable', example('actor_bench'),
            '-DurationMs', duration, '-WarmupMs', warmup, '-Trials', trials, '-OutputDirectory', stamp('actor-wait')]);
    } else {
        runActorWaitCrossPlatform();
    }
    if (process.platform === 'linux') {
        for (const module of ['compare_erlang', 'compare_gen_server'])
            run(`counter-${module}-remote`, 'python3', [script('erlang-dist.py'), module, beam, ...timed]);
    }
}

function distributed() {
    const cel = ensureCelBin();
    buildExamples('distributed-build', ['cel-distributed'], ['rpc_bench', 'cel_dist_rpc_bench']);
    run('rpc-cel', example('rpc_bench'), timed);
    run('cel-dist-rpc', example('cel_dist_rpc_bench'), quick ? ['--quick'] : []);
    run('cel-dist-rpc-cer', cel, ['run', script('cel-self/cel_dist_rpc_bench.cer')]);
}

function runPairedContainersCrossPlatform(cel) {
    const outDir = stamp('paired-containers');
    fs.mkdirSync(outDir, { recursive: true });
    const rustBin = path.join(outDir, 'rust-crud' + suffix);
    const cppBin = path.join(outDir, 'cpp-struct-crud' + suffix);
    run('paired-rust-build', 'rustc', ['--edition=2021', '-O', '-C', 'target-cpu=native', script('measure/rust/paired_crud.rs'), '-o', rustBin], 300_000, outDir);
    const cxx = process.env.CXX || 'g++';
    run('paired-cpp-build', cxx, ['-std=c++20', '-O3', '-march=native', script('measure/struct_crud.cpp'), '-o', cppBin], 300_000, outDir);

    const size = quick ? 64 : 1024;
    const reps = quick ? 4 : 64;
    const items = reps * size;
    const cases = quick
        ? ['struct', 'vector', 'map', 'ordered_table']
        : ['struct', 'vector', 'map', 'set', 'queue', 'table', 'ordered_table', 'atomic'];
    const rows = [];

    for (const c of cases) {
        const celOut = run(`paired-cel-${c}`, cel, ['run-project', script('measure'), 'crud', '--json', '--', c, reps, size], 300_000, outDir);
        const pkt = JSON.parse(fs.readFileSync(celOut, 'utf8'));
        for (const phase of pkt?.result?.value?.value || []) {
            const wallNs = Number(phase.stats.wall_ns);
            const nsPerItem = wallNs / items;
            rows.push(JSON.stringify({
                suite: 'containers', backend: 'cel', scenario: `paired_${c}_${phase.operation}`,
                size, samples: reps, p50_ns: +nsPerItem.toFixed(3),
                mops: wallNs > 0 ? +((items * 1e3) / wallNs).toFixed(4) : 0,
            }));
        }
        const rustOut = run(`paired-rust-${c}`, rustBin, [c, reps, size], 300_000, outDir);
        for (const line of fs.readFileSync(rustOut, 'utf8').trim().split(/\r?\n/).filter(Boolean)) {
            const st = JSON.parse(line);
            const wallNs = Number(st.wall_ns);
            const nsPerItem = wallNs / items;
            rows.push(JSON.stringify({
                suite: 'containers', backend: 'rust', scenario: `paired_${c}_${st.operation}`,
                size, samples: reps, p50_ns: +nsPerItem.toFixed(3),
                mops: wallNs > 0 ? +((items * 1e3) / wallNs).toFixed(4) : 0,
            }));
        }
        if (c === 'struct') {
            const cppOut = run('paired-cpp-struct', cppBin, [reps, size], 300_000, outDir);
            for (const line of fs.readFileSync(cppOut, 'utf8').trim().split(/\r?\n/).filter(Boolean)) {
                const st = JSON.parse(line);
                const wallNs = Number(st.wall_ns);
                const nsPerItem = wallNs / items;
                rows.push(JSON.stringify({
                    suite: 'containers', backend: 'cpp', scenario: `paired_struct_${st.operation}`,
                    size, samples: reps, p50_ns: +nsPerItem.toFixed(3),
                    mops: wallNs > 0 ? +((items * 1e3) / wallNs).toFixed(4) : 0,
                }));
            }
        }
    }
    fs.writeFileSync(stamp('paired-containers.jsonl'), rows.join('\n') + '\n');
}

function containers() {
    const cel = ensureCelBin();
    run('crud-cel', process.execPath, [script('measure/run-crud.cjs'), '--json', ...(quick ? ['--quick'] : [])]);
    run('ds-simple', process.execPath, [
        script('measure/run-ds-test.cjs'),
        `--cel=${cel}`,
        '--compare-erlang',
        `--jsonl=${stamp('ds-simple.jsonl')}`,
        ...(quick ? ['--quick'] : []),
    ], quick ? 900_000 : 2_700_000);
    run('ds-complex', process.execPath, [
        script('measure/run-ds-test.cjs'),
        `--cel=${cel}`,
        '--complex',
        '--compare-erlang',
        `--jsonl=${stamp('ds-complex.jsonl')}`,
        ...(quick ? ['--quick'] : []),
    ], quick ? 900_000 : 2_700_000);
    if (hasPwsh) {
        for (const size of quick ? [64] : [64, 256, 1024]) {
            pwsh(`crud-${size}`, 'measure/run-paired.ps1', ['-Cel', cel, '-PerOperation', '-WithRust', '-WithCpp',
                '-Size', size, '-Trials', quick ? 1 : 6, '-Repetitions', quick ? 2 : 24,
                '-Schedulers', 1, ...(quick ? [] : ['-MinBatchMs', 10]), '-Output', stamp(`crud-${size}.ndjson`)],
                quick ? undefined : 2_700_000);
        }
        pwsh('paired-containers', 'measure/run-paired.ps1', ['-Cel', cel,
            '-Size', quick ? 64 : 256, '-Trials', quick ? 1 : 5, '-Repetitions', quick ? 2 : 30,
            '-Schedulers', 1, '-Output', stamp('paired-containers.ndjson')]);
        pwsh('collection-comparison', 'collection-comparison-windows.ps1', ['-OutputDirectory', stamp('collection')]);
    } else {
        runPairedContainersCrossPlatform(cel);
    }
    run('retained-map', process.execPath, [script('retained-map.mjs'), stamp('retained-map.jsonl')]);
}

function tables() {
    const cel = ensureCelBin();
    buildExamples('tables-build', ['cel-table'], ['ets_row_bench', 'ets_table_bench', 'redis_table_bench']);
    const tableDir = stamp('tables');
    run('ets-row-bench', example('ets_row_bench'), [], 900_000, tableDir);
    run('ets-table-bench', example('ets_table_bench'), [], 900_000, tableDir);
    run('redis-table-bench', example('redis_table_bench'), [], 900_000, tableDir);
    run('ets-redis-cer', cel, ['run', script('tables/ets_redis_bench.cer')], 900_000, tableDir);
    if (hasPwsh) {
        const driver = '& ' + psLiteral(script('ets-comparison-windows.ps1'));
        const counts = quick ? '1024' : '100000,1000000,10000000';
        run('ets-comparison', pwshExe, ['-NoLogo', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command',
            `${driver} -Counts ${counts} -Actors 1,4 -ManagedCount ${quick ? 1024 : 100000} -Trials 1 -ResultsRoot ${psLiteral(stamp('ets'))}`], 1_800_000);
        run('ets-actor-set', pwshExe, ['-NoLogo', '-NoProfile', '-ExecutionPolicy', 'Bypass', '-Command',
            `${driver} -ActorSetOnly -Actors 1,4 -ManagedCount ${quick ? 1024 : 100000} -Trials ${quick ? 1 : 5} -ResultsRoot ${psLiteral(stamp('ets-set'))}`]);
    }
}

function timers() {
    const cel = ensureCelBin();
    buildExamples('timers-build', ['cel-eval', 'cel-timer'],
        ['million_timer_bench', 'timer_scale', 't26b_per_worker_bench']);
    run('timer-scale-cel-cer', cel, ['run', script('timers/timer_scale_cel.cer')]);
    const count = quick ? 1024 : 1000000;
    if (process.platform === 'linux' || process.platform === 'win32') {
        const beam = compileBeam('timers-beam', ['timer_compare']);
        for (let trial = 1; trial <= trials; trial++) {
            for (const mode of ['long', 'zero', 'spread']) {
                const cel = () => run(`timer-${mode}-cel-${trial}`, example('million_timer_bench'), [mode, count, workers]);
                const otp = () => erlang(`timer-${mode}-otp-${trial}`, beam, 'timer_compare', 'main', [mode, count]);
                for (const measure of trial % 2 ? [cel, otp] : [otp, cel]) measure();
            }
        }
    }
    for (const [label, mode, producers] of [
        ['same', 'same', 1], ['spread', 'spread', 1], ['concurrent', 'spread', workers],
        ['burst', 'burst', 1], ['callbacks', 'callbacks', 1], ['host-burst', 'host-burst', 1], ['churn', 'churn', 1],
    ]) {
        for (let trial = 1; trial <= trials; trial++)
            run(`timer-scale-${label}-${trial}`, example('timer_scale'), [mode, '--count', count, '--producers', producers]);
    }
    run('timer-per-worker', example('t26b_per_worker_bench'), []);
}

function featureOpt() {
    buildExamples('feature-opt-build', ['cel-eval'], ['vm_control_bench', 'feature_opt_bench']);
    run('vm-control', example('vm_control_bench'), []);
    const featOut = run('feature-opt', example('feature_opt_bench'), ['--jsonl']);
    fs.copyFileSync(featOut, stamp('feature-opt.jsonl'));
}

function handlers() {
    run('handler-build', process.execPath, [script('handler-jit/build.mjs'), '--out', stamp('handler-bin')]);
    run('handler-jit', process.execPath, [script('handler-jit/run.mjs'), '--bin', stamp('handler-bin'),
        '--out', stamp('handler-jit'), ...(quick ? ['--quick'] : [])]);
}

function shell() {
    buildExamples('shell-ets-overload-build', ['cel-eval'],
        ['shell_session_bench', 'ets_random_concurrency_bench', 'actor_overload_timer_bench', 'service_soak_upgrade_observer_bench']);
    const args = quick ? ['--quick'] : [];
    run('shell-session', example('shell_session_bench'), args);
    run('ets-random-concurrency', example('ets_random_concurrency_bench'), args);
    run('actor-overload-timer', example('actor_overload_timer_bench'), args);
    run('service-soak-upgrade-observer', example('service_soak_upgrade_observer_bench'), args);
}

function patterns() {
    buildExamples('pattern-build', ['cel-eval'], ['pattern_dispatch_bench']);
    run('pattern-matching', process.execPath, [script('pattern-matching/run.cjs'),
        '--worker', example('pattern_dispatch_bench'), '--output', stamp('pattern-matching'),
        ...(quick ? ['--quick'] : [])]);
}

function parseC1mTupleStdout(stdoutPath) {
    const raw = fs.readFileSync(stdoutPath, 'utf8').trim();
    const lines = raw.split(/\r?\n/).map(l => l.trim()).filter(Boolean);
    for (let i = lines.length - 1; i >= 0; i--) {
        if (lines[i].startsWith('[') && lines[i].endsWith(']')) {
            return JSON.parse(lines[i]).map(Number);
        }
    }
    throw Error(`Unable to parse C1M JSON tuple from ${stdoutPath}: ${raw.slice(0, 200)}`);
}

function parseMaxRssBytes(stderrPath) {
    if (!fs.existsSync(stderrPath)) return null;
    const m = fs.readFileSync(stderrPath, 'utf8').match(/MAX_RSS_KB=(\d+)/);
    return m ? Number(m[1]) * 1024 : null;
}

function runC1mScript(label, relPath, logDir) {
    const cel = ensureCelBin();
    const hasGnuTime = process.platform === 'linux' && fs.existsSync('/usr/bin/time');
    const out = hasGnuTime
        ? run(label, '/usr/bin/time', ['-f', 'MAX_RSS_KB=%M', cel, 'run', script(relPath)], 900_000, logDir)
        : run(label, cel, ['run', script(relPath)], 900_000, logDir);
    const stderrPath = out.replace(/\.stdout$/, '.stderr');
    return { values: parseC1mTupleStdout(out), rssBytes: parseMaxRssBytes(stderrPath) };
}

function scale() {
    buildExamples('scale-build', ['cel-eval'], ['scale_bench']);
    const scaleDir = stamp('scale');
    const args = ['--workers', workers, ...(quick ? ['--quick'] : [])];
    const out = run('scale-bench', example('scale_bench'), args, 900_000, scaleDir);
    const lines = [fs.readFileSync(out, 'utf8').trim()].filter(Boolean);

    if (!quick) {
        const gp = runC1mScript('c1m-game-player', 'scale/c1m_game_player_bench.cer', scaleDir);
        const [spawnMs, rttP1Us, rttP1mUs, activeW64Us, burst50kUs] = gp.values;
        const gpRows = [
            { suite: 'scale', backend: 'cel', scenario: 'c1m_game_player_spawn', ops: 1_000_000, elapsed_ms: spawnMs, mops: spawnMs > 0 ? +(1_000 / spawnMs).toFixed(4) : 0, rss_bytes: gp.rssBytes },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_game_player_rtt_p1', ops: 5_000, elapsed_ms: +(rttP1Us / 1000).toFixed(3), p50_ns: +((rttP1Us * 1000) / 5_000).toFixed(2), mops: rttP1Us > 0 ? +(5_000 / rttP1Us).toFixed(4) : 0 },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_game_player_rtt_p1m', ops: 5_000, elapsed_ms: +(rttP1mUs / 1000).toFixed(3), p50_ns: +((rttP1mUs * 1000) / 5_000).toFixed(2), mops: rttP1mUs > 0 ? +(5_000 / rttP1mUs).toFixed(4) : 0 },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_game_player_active_w64', ops: 32_000, elapsed_ms: +(activeW64Us / 1000).toFixed(3), p50_ns: +((activeW64Us * 1000) / 32_000).toFixed(2), mops: activeW64Us > 0 ? +(32_000 / activeW64Us).toFixed(4) : 0 },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_game_player_burst_50k', ops: 50_000, elapsed_ms: +(burst50kUs / 1000).toFixed(3), p50_ns: +((burst50kUs * 1000) / 50_000).toFixed(2), mops: burst50kUs > 0 ? +(50_000 / burst50kUs).toFixed(4) : 0 },
        ];
        for (const row of gpRows) lines.push(JSON.stringify(row));

        const ma = runC1mScript('c1m-mass-active', 'scale/c1m_mass_active_bench.cer', scaleDir);
        const [maSpawnMs, maRtt1Us, maRtt1mUs, maScatterUs, maParetoUs, maBurstUs] = ma.values;
        const maRows = [
            { suite: 'scale', backend: 'cel', scenario: 'c1m_mass_active_spawn', ops: 1_000_000, elapsed_ms: maSpawnMs, mops: maSpawnMs > 0 ? +(1_000 / maSpawnMs).toFixed(4) : 0, rss_bytes: ma.rssBytes },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_mass_active_rtt_first', ops: 10_000, elapsed_ms: +(maRtt1Us / 1000).toFixed(3), p50_ns: +((maRtt1Us * 1000) / 10_000).toFixed(2), mops: maRtt1Us > 0 ? +(10_000 / maRtt1Us).toFixed(4) : 0 },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_mass_active_rtt_millionth', ops: 10_000, elapsed_ms: +(maRtt1mUs / 1000).toFixed(3), p50_ns: +((maRtt1mUs * 1000) / 10_000).toFixed(2), mops: maRtt1mUs > 0 ? +(10_000 / maRtt1mUs).toFixed(4) : 0 },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_mass_active_scatter_1m', ops: 10_000, elapsed_ms: +(maScatterUs / 1000).toFixed(3), p50_ns: +((maScatterUs * 1000) / 10_000).toFixed(2), mops: maScatterUs > 0 ? +(10_000 / maScatterUs).toFixed(4) : 0 },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_mass_active_pareto_w64', ops: 64_000, elapsed_ms: +(maParetoUs / 1000).toFixed(3), p50_ns: +((maParetoUs * 1000) / 64_000).toFixed(2), mops: maParetoUs > 0 ? +(64_000 / maParetoUs).toFixed(4) : 0 },
            { suite: 'scale', backend: 'cel', scenario: 'c1m_mass_active_burst_100k', ops: 100_000, elapsed_ms: +(maBurstUs / 1000).toFixed(3), p50_ns: +((maBurstUs * 1000) / 100_000).toFixed(2), mops: maBurstUs > 0 ? +(100_000 / maBurstUs).toFixed(4) : 0 },
        ];
        for (const row of maRows) lines.push(JSON.stringify(row));
    }

    fs.writeFileSync(stamp('scale.jsonl'), lines.join('\n') + '\n');
}

function celSelf() {
    const cel = ensureCelBin();
    buildExamples('cel-self-eval-build', ['cel-eval'], [
        'cel_frontend_bench',
        'cel_file_io_bench',
        'cel_http_qps_bench',
        'cel_multi_protocol_bench',
    ]);
    buildExamples('cel-self-dist-build', ['cel-distributed'], ['cel_dist_rpc_bench']);
    buildExamples('cel-self-vm-build', ['cel-nested-vm'], [
        'native_proto_baselines',
        'cel_dns_http_client_bench',
        'cel_store_bench',
    ]);
    buildExamples('cel-self-codec-build', ['celc-mir'], ['cel_codec_bench']);
    buildExamples('cel-self-wire-build', ['cel-wire'], ['wire_bench']);
    const args = quick ? ['--quick'] : [];
    const workerArgs = ['--workers', workers, ...args];
    const logDir = stamp('cel-self');
    const outs = [
        run('cel-frontend', example('cel_frontend_bench'), args, 900_000, logDir),
        run('cel-file-io', example('cel_file_io_bench'), workerArgs, 900_000, logDir),
        run('cel-http-qps', example('cel_http_qps_bench'), workerArgs, 900_000, logDir),
        run('cel-multi-protocol', example('cel_multi_protocol_bench'), [], 900_000, logDir),
        run('native-proto-baselines', example('native_proto_baselines'), [], 900_000, logDir),
        run('cel-dns-http-client', example('cel_dns_http_client_bench'), [], 900_000, logDir),
        run('cel-store', example('cel_store_bench'), [], 900_000, logDir),
        run('cel-dist-rpc', example('cel_dist_rpc_bench'), args, 900_000, logDir),
        run('cel-dist-rpc-cer', cel, ['run', script('cel-self/cel_dist_rpc_bench.cer')], 900_000, logDir),
        run('cel-codec', example('cel_codec_bench'), [], 900_000, logDir),
        run('cel-codec-cer', cel, ['run', script('cel-self/cel_codec_bench.cer')], 900_000, logDir),
        run('cel-wire', example('wire_bench'), [], 900_000, logDir),
    ];
    const merged = outs.map(f => fs.readFileSync(f, 'utf8').trim()).filter(Boolean).join('\n') + '\n';
    fs.writeFileSync(stamp('cel-self.jsonl'), merged);
}

function tcpSteady() {
    const dir = stamp('tcp-steady');
    run('tcp-steady', process.execPath, [script('tcp-steady/run.cjs'),
        '--output', dir, '--workers', workers,
        ...(quick ? ['--quick'] : [])]);
    const jsonl = path.join(dir, 'tcp-steady.jsonl');
    if (fs.existsSync(jsonl)) {
        fs.copyFileSync(jsonl, stamp('tcp-steady.jsonl'));
    }
}

function extended() {
    run('extended', process.execPath, [script('extended/run.cjs'),
        '--output', stamp('extended'), '--workers', workers,
        ...(quick ? ['--quick'] : [])]);
}

function soak() {
    const cel = ensureCelBin();
    run('http-tls-soak', process.execPath, [script('http_tls_soak.cjs'),
        '--cel', cel, ...(quick ? ['--quick'] : [])]);
}

const failed = [];
for (const suite of selected) {
    try {
        suites[suite]();
    } catch (error) {
        failed.push({ suite, error: error.message });
        console.error(error.message);
    }
}
Object.assign(manifest, { finished: new Date(), failed });
fs.writeFileSync(stamp('run.json'), JSON.stringify(manifest, null, 2) + '\n');
writeCompareArtifacts(output, manifest, { updateLatest: failed.length === 0 });
console.log(`Results: ${output}`);
process.exitCode = failed.length ? 1 : 0;
