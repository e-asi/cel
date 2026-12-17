'use strict';

const { spawnSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { Worker } = require('node:worker_threads');
const { micro, processCases, fileFixture, makeEchoPayload, echoDigest, mix } = require('./workloads.cjs');

const root = path.resolve(__dirname, '../../..');
const baseLanguages = ['rust', 'erlang', 'cel', 'cpp'];
const ex = name => name + (process.platform === 'win32' ? '.exe' : '');
const cpp = process.env.CXX || 'clang++';
const goExe = process.env.GO || 'go';
let warnedMissingGo = false;
function hasGo() {
    const probe = spawnSync(goExe, ['version'], { encoding: 'utf8', windowsHide: true });
    const ok = !probe.error && probe.status === 0;
    if (!ok && !warnedMissingGo) {
        warnedMissingGo = true;
        console.warn(`[WARN] Go toolchain not found (${goExe}); skipping Go fifth-language benchmark.`);
    }
    return ok;
}

function run(executable, args, cwd = root, timeout = 180_000, extraEnv = null) {
    const start = process.hrtime.bigint();
    const child = spawnSync(executable, args.map(String), {
        cwd, encoding: 'utf8', windowsHide: true, timeout, maxBuffer: 32 * 1024 * 1024,
        env: extraEnv ? { ...process.env, ...extraEnv } : process.env,
    });
    const ns = Number(process.hrtime.bigint() - start);
    if (child.error || child.status !== 0) {
        throw new Error(`${executable} ${args.join(' ')} failed (${child.error || child.status || child.signal})\n${child.stdout || ''}${child.stderr || ''}`);
    }
    return { stdout: child.stdout.trim(), ns };
}

function options(args) {
    const config = { quick: false, withNative: false, requireGo: false, noGo: false, cases: [], groups: [] };
    while (args.length) {
        const flag = args.shift();
        if (flag === '--quick') config.quick = true;
        else if (flag === '--list') config.list = true;
        else if (flag === '--with-native') config.withNative = true;
        else if (flag === '--require-go') config.requireGo = true;
        else if (flag === '--no-go') config.noGo = true;
        else if (flag === '--baseline') {
            const value = args.shift();
            if (!value || value.startsWith('--')) throw new Error('--baseline needs a directory');
            config.baseline = path.resolve(value);
        }
        else if (['--case', '--group', '--output', '--samples', '--warmup', '--batch', '--seed'].includes(flag)) {
            const value = args.shift();
            if (!value || value.startsWith('--')) throw new Error(`${flag} needs a value`);
            if (flag === '--case') config.cases.push(value);
            else if (flag === '--group') config.groups.push(value);
            else if (flag === '--output') config.output = path.resolve(value);
            else {
                const number = Number(value);
                const maximum = flag === '--seed' ? 60_000 : 100;
                const minimum = flag === '--warmup' ? 0 : 1;
                if (!/^\d+$/.test(value) || !Number.isSafeInteger(number) || number < minimum || number > maximum)
                    throw new Error(`${flag} must be an integer in ${minimum}..${maximum}`);
                config[flag.slice(2)] = number;
            }
        } else throw new Error(`unknown option ${flag}`);
    }
    for (const name of config.cases) {
        if (![...micro, ...processCases].some(workload => workload.name === name)) throw new Error(`unknown case ${name}`);
    }
    for (const group of config.groups) {
        if (!micro.some(workload => workload.group === group)) throw new Error(`unknown group ${group}`);
    }
    const stamp = new Date().toISOString().replace(/[:.]/g, '-');
    config.output ??= path.join(root, 'target', `four-language-${stamp}`);
    config.batch ??= config.quick ? 4 : 16;
    config.warmup ??= config.quick ? 1 : 2;
    config.samples ??= config.quick ? 3 : 7;
    config.seed ??= 37;
    return config;
}

function valueRuntimeLibrary() {
    if (process.env.CEL_VALUE_RUNTIME_LIBRARY) {
        const file = path.resolve(root, process.env.CEL_VALUE_RUNTIME_LIBRARY);
        if (!fs.existsSync(file)) throw new Error(`native value runtime library not found: ${file}`);
        return file;
    }
    const build = run('cargo', ['build', '--release', '--locked', '-p', 'cel-value-runtime', '--message-format=json'], root, 600_000);
    const filename = process.platform === 'win32' ? 'cel_value_runtime.lib' : 'libcel_value_runtime.a';
    const library = build.stdout.split(/\r?\n/).map(JSON.parse)
        .filter(entry => entry.reason === 'compiler-artifact' && entry.target.name === 'cel_value_runtime')
        .flatMap(entry => entry.filenames).find(file => path.basename(file) === filename);
    if (!library) throw new Error('Cargo did not report the Release native value runtime library');
    return library;
}

function build(output, needsMicro, withNative, withGo) {
    console.log(withGo ? 'Building Rust, Erlang, cel, C++ and Go workers' : 'Building Rust, Erlang, cel and C++ workers');
    const cargo = run('cargo', ['build', '--release', '--locked', '-p', 'cel', '--message-format=json'], root, 600_000);
    const messages = cargo.stdout.split(/\r?\n/).filter(Boolean).map(JSON.parse);
    const artifacts = messages.filter(x => x.reason === 'compiler-artifact');
    const nativeLinkPaths = [...new Set(
        messages.filter(x => x.reason === 'build-script-executed').flatMap(x => x.linked_paths || [])
    )];
    const cli = artifacts.find(x => x.target.name === 'cel' && x.executable)?.executable;
    if (!cli) throw new Error('Cargo did not report the cel executable');
    const rust = path.join(output, ex('rust-worker'));
    const cel = path.join(output, ex('cel-vm-worker'));
    const native = path.join(output, ex('cpp-worker'));
    const rustFlags = ['--edition=2021', '-O', '-C', 'lto=thin', '-C', 'codegen-units=1', '-C', 'target-cpu=native'];
    const rustSource = path.join(__dirname, 'worker.rs');
    run('rustc', [...rustFlags, rustSource, '-o', rust]);
    if (needsMicro) {
        const flags = ['--cfg', 'cel_vm'];
        const depDirs = new Set(
            artifacts.flatMap(x => x.filenames)
                .filter(file => /\.(rlib|rmeta|dll|so|dylib)$/.test(file))
                .map(file => path.dirname(file))
        );
        for (const crate of ['cel_nested_vm', 'celc_mir', 'celc_parser', 'cel_allocator']) {
            const files = artifacts.filter(x => x.target.name.replaceAll('-', '_') === crate)
                .flatMap(x => x.filenames).filter(file => file.endsWith('.rlib'));
            if (files.length !== 1) throw new Error(`expected one Release library for ${crate}`);
            flags.push('--extern', `${crate}=${files[0]}`);
        }
        for (const dir of depDirs) flags.push('-L', `dependency=${dir}`);
        for (const p of nativeLinkPaths) flags.push('-L', p);
        run('rustc', [...rustFlags, ...flags, rustSource, '-o', cel]);
    }
    const sockets = process.platform === 'win32' ? '-lws2_32' : '-pthread';
    const cppFlags = ['-O3', '-DNDEBUG', '-std=c++20', '-ffp-contract=off', '-march=native', path.join(__dirname, 'worker.cpp'), sockets];
    run(cpp, [...cppFlags, '-o', native]);
    run('erlc', ['-o', output, path.join(__dirname, 'four_bench.erl')]);
    const workers = { rust, cel, cpp: native, cli };
    if (withGo) {
        const goBin = path.join(output, ex('go-worker'));
        run(goExe, ['build', '-trimpath', '-o', goBin, 'worker.go'], __dirname, 600_000);
        workers.go = goBin;
    }
    if (needsMicro && withNative) {
        throw new Error('LLVM AOT benchmark backend has been retired; run four-language without --with-native');
    }
    return workers;
}

function invoke(language, args, workers, output, cwd, concurrent = false, timeout) {
    if (language === 'erlang') {
        const schedulers = concurrent ? '4:4' : '1:1';
        return run('erl', ['-noshell', '+S', schedulers, '-pa', output, '-s', 'four_bench', 'main', '-extra', ...args], cwd, timeout);
    }
    if (language === 'go') {
        return run(workers.go, args, cwd, timeout, { GOMAXPROCS: concurrent ? '4' : '1' });
    }
    return run(workers[language], args, cwd, timeout);
}

function ordered(offset, backends = baseLanguages) {
    return backends.map((_, i) => backends[(i + offset) % backends.length]);
}

function echoServer(payload) {
    const state = new Int32Array(new SharedArrayBuffer(4));
    const worker = new Worker(path.join(__dirname, 'echo_server.cjs'), { workerData: { ready: state.buffer, payload } });
    Atomics.wait(state, 0, 0, 5000);
    const port = Atomics.load(state, 0);
    if (port > 0) return { worker, port };
    worker.terminate();
    throw new Error('loopback echo server did not start');
}

function csv(file, rows) {
    const keys = Object.keys(rows[0]);
    const quote = value => `"${String(value ?? '').replaceAll('"', '""')}"`;
    fs.writeFileSync(file, [keys.join(','), ...rows.map(row => keys.map(key => quote(row[key])).join(','))].join('\n') + '\n');
}

function summarize(rows) {
    const grouped = new Map();
    for (const row of rows.filter(row => !row.warmup)) {
        const key = `${row.case}/${row.size}/${row.language}`;
        if (!grouped.has(key)) grouped.set(key, []);
        grouped.get(key).push(row);
    }
    return [...grouped.values()].map(group => {
        const first = group[0];
        const times = group.map(row => row.ns_per_invocation).sort((a, b) => a - b);
        const middle = Math.floor(times.length / 2);
        const median = times.length % 2 ? times[middle] : (times[middle - 1] + times[middle]) / 2;
        return {
            profile: first.profile, comparability: first.comparability, case: first.case, size: first.size, unit: first.unit, language: first.language,
            samples: times.length, median_us: median / 1000, min_us: times[0] / 1000, max_us: times.at(-1) / 1000,
            p95_us: times.length < 20 ? null : times[Math.ceil(times.length * 0.95) - 1] / 1000,
            p99_us: times.length < 100 ? null : times[Math.ceil(times.length * 0.99) - 1] / 1000,
            median_ns_per_unit: median / first.size,
            vm_fuel_per_invocation: first.vm_fuel === null ? null : first.vm_fuel / first.invocations,
            vm_peak_logical_bytes: first.vm_peak_logical_bytes === null ? null : Math.max(...group.map(row => row.vm_peak_logical_bytes)),
            backend: first.backend ?? null,
            metered: first.metered ?? null,
        };
    });
}

function pivot(summary, withNative, withGo = false) {
    const byWorkload = new Map();
    for (const row of summary) {
        const key = `${row.case}/${row.size}`;
        if (!byWorkload.has(key)) {
            const { profile, comparability, case: name, size, unit } = row;
            const comparison = { profile, comparability, case: name, size, unit, rust_us: null, erlang_us: null, cel_us: null, cpp_us: null, ...(withGo ? { go_us: null } : {}), cel_backend: null, cel_metered: null };
            if (withNative) comparison.cel_native_us = null;
            byWorkload.set(key, comparison);
        }
        const entry = byWorkload.get(key);
        entry[`${row.language}_us`] = Number(row.median_us.toFixed(3));
        if (row.language === 'cel') {
            entry.cel_backend = row.backend ?? null;
            entry.cel_metered = row.metered ?? null;
        }
    }
    return [...byWorkload.values()];
}

function readCsv(file) {
    const lines = fs.readFileSync(file, 'utf8').trim().split(/\r?\n/);
    const header = lines[0].split(',').map(cell => cell.replace(/^"|"$/g, ''));
    return lines.slice(1).map(line => {
        const cells = line.split(',').map(cell => cell.replace(/^"|"$/g, '').replaceAll('""', '"'));
        return Object.fromEntries(header.map((name, index) => [name, cells[index]]));
    });
}

function compareBaseline(before, after, activeLanguages) {
    const key = row => `${row.case}/${row.size}`;
    const index = new Map(before.map(row => [key(row), row]));
    return after.map(row => {
        const previous = index.get(key(row));
        const compared = { ...row };
        for (const language of [...activeLanguages, 'cel_native']) {
            const column = `${language}_us`;
            const past = Number(previous?.[column]);
            const current = Number(row[column]);
            compared[`${language}_pct`] = Number.isFinite(past) && past > 0 && Number.isFinite(current) && current > 0
                ? Number((((current - past) / past) * 100).toFixed(1))
                : null;
        }
        return compared;
    });
}

function main() {
    const config = options(process.argv.slice(2));
    const selected = workload => (!config.cases.length && !config.groups.length)
        || config.cases.includes(workload.name) || config.groups.includes(workload.group);
    if (config.list) {
        for (const workload of [...micro, ...processCases].filter(selected)) {
            console.log(`${workload.name}\t${workload.group ?? (workload.sizes ? 'kernel' : 'process')}`);
        }
        return;
    }
    const kernels = micro.filter(selected);
    const processes = processCases.filter(selected);
    fs.mkdirSync(path.dirname(config.output), { recursive: true });
    fs.mkdirSync(config.output);
    const goAvailable = !config.noGo && hasGo();
    if (config.requireGo && !goAvailable) throw new Error('Go toolchain not found (--require-go)');
    const activeLanguages = goAvailable ? [...baseLanguages, 'go'] : [...baseLanguages];
    const workers = build(config.output, kernels.length !== 0, config.withNative && kernels.some(w => w.native !== false), goAvailable);
    const rows = [];
    let offset = 0;
    function add(profile, workload, size, language, sample, invocations, elapsed, digest, fuel = null, peak = null, backend = null, metered = null) {
        if (!Number.isSafeInteger(elapsed) || elapsed <= 0) throw new Error(`invalid duration for ${language}/${workload.name}`);
        rows.push({ profile, comparability: workload.comparability ?? 'in_process_kernel', case: workload.name, size, unit: workload.unit, language, sample,
            warmup: sample < config.warmup, invocations, elapsed_ns: elapsed, ns_per_invocation: elapsed / invocations,
            digest, vm_fuel: fuel, vm_peak_logical_bytes: peak, backend, metered });
    }

    for (const workload of kernels) {
        const kernelBackends = workers.cel_native && workload.native !== false ? [...activeLanguages, 'cel_native'] : activeLanguages;
        for (const size of config.quick ? workload.sizes.slice(0, 1) : workload.sizes) {
            if (workload.powerOfTwo && (size & (size - 1)) !== 0)
                throw new Error(`${workload.name} requires power-of-two sizes, got ${size}`);
            let expected = 0;
            const seed = config.seed;
            for (let i = 0; i < config.batch; i++) expected = mix(expected, workload.oracle(size, seed + i % 23));
            for (const language of ordered(offset++, kernelBackends)) {
                const args = ['micro', workload.name, size, seed, config.batch, config.warmup, config.samples];
                const timeout = Math.max(180_000, (config.warmup + config.samples) * config.batch * 250);
                const lines = invoke(language, args, workers, config.output, root, false, timeout).stdout.split(/\r?\n/);
                if (lines.length !== config.warmup + config.samples) throw new Error(`wrong sample count for ${language}/${workload.name}/${size}`);
                for (const [sample, line] of lines.entries()) {
                    const parts = line.split(',');
                    if (!((parts.length === 5 || parts.length === 7) && parts.slice(0, 5).every(p => /^\d+$/.test(p)))) {
                        throw new Error(`malformed ${language} row: ${line}`);
                    }
                    const [trial, elapsed, digest, fuel, peak] = parts.slice(0, 5).map(Number);
                    const backend = parts.length === 7 ? parts[5] : (language === 'cel_native' ? 'aot' : null);
                    const metered = parts.length === 7 ? parts[6] : (language === 'cel_native' ? 'no' : null);
                    if (trial !== sample || digest !== expected) throw new Error(`${language}/${workload.name}/${size} sample ${sample}: expected digest ${expected}, got ${digest}`);
                    add('kernel', workload, size, language, sample, config.batch, elapsed, digest,
                        language === 'cel' ? fuel : null, language === 'cel' ? peak : null, backend, metered);
                }
            }
            console.log(`Verified ${workload.name}/${size} on all ${kernelBackends.length} backends`);
        }
    }

    const fixture = fileFixture();
    const ioDir = path.join(config.output, 'files');
    const outputFile = path.join(ioDir, 'output.bin');
    if (processes.some(workload => workload.name === 'file_pipeline')) {
        fs.mkdirSync(ioDir);
        fixture.inputs.forEach((bytes, index) => fs.writeFileSync(path.join(ioDir, `input-${index}.bin`), bytes));
    }
    const seededEchoPayload = makeEchoPayload(config.seed);
    const seededEchoBytes = Buffer.from(seededEchoPayload, 'utf8');
    const seededEchoExpected = echoDigest(seededEchoBytes);
    const echo = processes.some(workload => workload.name === 'tcp_echo') ? echoServer(seededEchoPayload) : null;
    try {
        for (const workload of processes) {
            const files = workload.name === 'file_pipeline';
            const network = workload.name === 'tcp_echo';
            const expectedDigest = network ? seededEchoExpected : workload.expected;
            const workloadSize = network ? seededEchoBytes.length : workload.size;
            const profile = workload.profile ?? 'process_cold_start';
            for (let sample = 0; sample < config.warmup + config.samples; sample++) {
                for (const language of ordered(offset++, activeLanguages)) {
                    if (files && fs.existsSync(outputFile)) fs.unlinkSync(outputFile);
                    let result, digest, fuel = null, peak = null;
                    if (language === 'cel') {
                        const args = ['run', path.join(__dirname, `${workload.name}.cer`), '--json', '--timeout-ms', '15000'];
                        if (files) args.push('--allow-io', '--io-root', ioDir);
                        if (network) args.push('--allow-io', '--actor', 'Client', '--handler', 'Run', '--arg', JSON.stringify(`127.0.0.1:${echo.port}`), '--arg', JSON.stringify(seededEchoPayload));
                        result = run(workers.cli, args);
                        const reply = JSON.parse(result.stdout);
                        if (!reply.ok || reply.stdout) throw new Error(`cel ${workload.name}: ${result.stdout}`);
                        const value = reply.result?.value;
                        const payload = value?.variant === 'Ok' ? value.value : value;
                        if (typeof payload !== 'string' || !/^\d+$/.test(payload)) throw new Error(`invalid cel result: ${result.stdout}`);
                        digest = Number(payload);
                        fuel = reply.stats?.fuelUsed ?? null;
                        peak = reply.stats?.peakLogicalMemoryBytes ?? null;
                    } else {
                        const args = network ? [workload.name, echo.port, seededEchoPayload] : [workload.name];
                        result = invoke(language, args, workers, config.output, files ? ioDir : root, workload.name === 'worker_fanout' || network);
                        if (!/^\d+$/.test(result.stdout)) throw new Error(`invalid ${language} result: ${result.stdout}`);
                        digest = Number(result.stdout);
                    }
                    if (digest !== expectedDigest) throw new Error(`${language}/${workload.name}: expected ${expectedDigest}, got ${digest}`);
                    if (files && !fs.readFileSync(outputFile).equals(fixture.output)) throw new Error(`${language} produced an incorrect file`);
                    add(profile, workload, workloadSize, language, sample, 1, result.ns, digest, fuel, peak);
                }
            }
            console.log(`Verified ${workload.name} in all ${activeLanguages.length} languages`);
        }
    } finally {
        echo?.worker.terminate();
    }

    csv(path.join(config.output, 'samples.csv'), rows);
    const summary = summarize(rows);
    csv(path.join(config.output, 'summary.csv'), summary);
    fs.writeFileSync(path.join(config.output, 'summary.json'), JSON.stringify(summary, null, 2) + '\n');
    const comparison = pivot(summary, Boolean(workers.cel_native), goAvailable);
    csv(path.join(config.output, 'comparison.csv'), comparison);
    if (config.baseline) {
        const file = path.join(config.baseline, 'comparison.csv');
        if (!fs.existsSync(file)) throw new Error(`baseline comparison not found: ${file}`);
        const delta = compareBaseline(readCsv(file), comparison, activeLanguages);
        csv(path.join(config.output, 'comparison-delta.csv'), delta);
        const moved = delta.filter(row => [...activeLanguages, 'cel_native']
            .some(language => Math.abs(row[`${language}_pct`] ?? 0) >= 5));
        for (const row of moved) {
            const parts = [...activeLanguages, 'cel_native']
                .filter(language => Math.abs(row[`${language}_pct`] ?? 0) >= 5)
                .map(language => `${language} ${row[`${language}_pct`] > 0 ? '+' : ''}${row[`${language}_pct`]}%`);
            console.log(`  ${row.case}/${row.size}: ${parts.join(', ')}`);
        }
        console.log(`Compared ${delta.length} rows against ${config.baseline} (${moved.length} moved >=5%)`);
    }
    const sha = bytes => createHash('sha256').update(bytes).digest('hex');
    const sources = fs.readdirSync(__dirname).filter(name => /\.(cer|cjs|cpp|erl|go|hrl|inc|mod|rs)$/.test(name));
    const { nativeValueRuntime, ...executables } = workers;
    const metadata = {
        timestamp_utc: new Date().toISOString(), host: { os: os.version(), arch: os.arch(), cpu: os.cpus()[0]?.model, logical_cpus: os.cpus().length },
        config: { ...config, go_available: goAvailable, require_go: Boolean(config.requireGo) }, versions: {
            node: process.version, rust: run('rustc', ['--version']).stdout,
            cxx: run(cpp, ['--version']).stdout.split(/\r?\n/)[0],
            erlang: run('erl', ['-noshell', '+S', '1:1', '-eval', 'io:format("OTP ~s / ERTS ~s / ~p~n", [erlang:system_info(otp_release),erlang:system_info(version),erlang:system_info(emu_flavor)]),halt().']).stdout,
            go: goAvailable ? run(goExe, ['version']).stdout : null,
        },
        source_sha256: Object.fromEntries(sources.map(name => [name, sha(fs.readFileSync(path.join(__dirname, name)))])),
        executable_sha256: Object.fromEntries(Object.entries(executables).filter(([, file]) => fs.existsSync(file)).map(([name, file]) => [name, sha(fs.readFileSync(file))])),
        native_value_runtime: nativeValueRuntime ? { path: nativeValueRuntime, sha256: sha(fs.readFileSync(nativeValueRuntime)) } : null,
        expected_pipeline_sha256: sha(fixture.output),
    };
    fs.writeFileSync(path.join(config.output, 'environment.json'), JSON.stringify(metadata, null, 2) + '\n');
    console.log(`Saved ${rows.length} verified samples to ${config.output}`);
}

try { main(); } catch (error) { console.error(error.message); process.exitCode = 1; }
