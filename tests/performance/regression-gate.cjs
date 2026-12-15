'use strict';

const { spawnSync } = require('node:child_process');
const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const ROOT = path.resolve(__dirname, '../..');
const ENGINE_EXPECTED_BACKEND = Object.freeze({
    micro: 'cranelift-jit',
    'micro-mir': 'mir',
    'micro-bytecode-stack': 'bytecode-stack',
    'micro-bytecode-reg': 'bytecode-reg',
});

function sha256File(filePath) {
    return createHash('sha256').update(fs.readFileSync(filePath)).digest('hex');
}

function sha256Text(text) {
    return createHash('sha256').update(text).digest('hex');
}

function gitCommit() {
    try {
        const res = spawnSync('git', ['rev-parse', 'HEAD'], {
            cwd: ROOT,
            encoding: 'utf8',
            windowsHide: true,
            timeout: 5_000,
        });
        if (!res.error && res.status === 0) return res.stdout.trim();
    } catch {
        // Ignore when running outside a git checkout.
    }
    return null;
}

function cleanEnv(extra = {}) {
    const env = { ...process.env, ...extra };
    delete env.CEL_JIT;
    delete env.CEL_JIT_POLL;
    return env;
}

function runCmd(executable, args, opts = {}) {
    const start = process.hrtime.bigint();
    const child = spawnSync(executable, args.map(String), {
        cwd: opts.cwd || ROOT,
        env: opts.env || cleanEnv(),
        encoding: 'utf8',
        windowsHide: true,
        timeout: opts.timeout || 180_000,
        maxBuffer: 32 * 1024 * 1024,
    });
    const ns = Number(process.hrtime.bigint() - start);
    if (child.error || child.status !== 0) {
        throw new Error(
            `${executable} ${args.join(' ')} failed (${child.error || child.status || child.signal})\n${child.stdout || ''}${child.stderr || ''}`
        );
    }
    return { stdout: child.stdout, stderr: child.stderr, ns };
}

function buildWorker(outExe) {
    fs.mkdirSync(path.dirname(outExe), { recursive: true });
    const cargo = runCmd(
        'cargo',
        ['build', '--release', '--locked', '-p', 'cel', '--message-format=json'],
        { timeout: 600_000 }
    );
    const messages = cargo.stdout
        .trim()
        .split(/\r?\n/)
        .filter(Boolean)
        .map(JSON.parse);
    const artifacts = messages.filter(x => x.reason === 'compiler-artifact');
    const nativeLinkPaths = [...new Set(
        messages
            .filter(x => x.reason === 'build-script-executed')
            .flatMap(x => x.linked_paths || [])
    )];
    const depDirs = new Set(
        artifacts
            .flatMap(x => x.filenames || [])
            .filter(file => /\.(rlib|rmeta|dll|so|dylib)$/.test(file))
            .map(file => path.dirname(file))
    );
    const rustFlags = [
        '--edition=2021',
        '-O',
        '-C', 'lto=thin',
        '-C', 'codegen-units=1',
        '-C', 'target-cpu=native',
        '--cfg', 'cel_vm',
    ];
    for (const crate of ['cel_nested_vm', 'celc_mir', 'celc_parser', 'cel_allocator']) {
        const files = artifacts
            .filter(x => x.target.name.replaceAll('-', '_') === crate)
            .flatMap(x => x.filenames)
            .filter(file => file.endsWith('.rlib'));
        if (files.length !== 1) {
            throw new Error(`expected one Release rlib for ${crate}, got ${files.length}`);
        }
        rustFlags.push('--extern', `${crate}=${files[0]}`);
    }
    for (const dir of depDirs) rustFlags.push('-L', `dependency=${dir}`);
    for (const linkPath of nativeLinkPaths) rustFlags.push('-L', linkPath);
    const workerSrc = path.join(__dirname, 'four-language', 'worker.rs');
    runCmd('rustc', [...rustFlags, workerSrc, '-o', outExe], { timeout: 300_000 });
    return outExe;
}

function median(values) {
    if (!values.length) return Number.NaN;
    const sorted = [...values].sort((a, b) => a - b);
    const mid = Math.floor(sorted.length / 2);
    return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

function percentile(values, p) {
    if (!values.length) return Number.NaN;
    const sorted = [...values].sort((a, b) => a - b);
    const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((sorted.length * p) / 100) - 1));
    return sorted[idx];
}

function madPct(values) {
    const med = median(values);
    if (!Number.isFinite(med) || med <= 0) return Number.NaN;
    const deviations = values.map(v => Math.abs(v - med));
    return (median(deviations) / med) * 100;
}

function writeCsv(filePath, rows) {
    if (!rows.length) return;
    const keys = Object.keys(rows[0]);
    const q = v => `"${String(v ?? '').replaceAll('"', '""')}"`;
    const lines = [keys.join(','), ...rows.map(r => keys.map(k => q(r[k])).join(','))];
    fs.writeFileSync(filePath, lines.join('\n') + '\n');
}

function expectedBackendForEngine(engine, explicitExpected = null) {
    if (explicitExpected) return explicitExpected;
    return ENGINE_EXPECTED_BACKEND[engine] || null;
}

function parseArgs(argv) {
    const cfg = {
        mode: 'worker',
        before: null,
        after: null,
        buildWorkerTo: null,
        cases: [],
        expectedBackend: null,
        aaRounds: 5,
        abRounds: 9,
        batch: 8,
        warmup: 1,
        samplesPerRound: 3,
        seed: 37,
        minRegressionPct: 3.0,
        maxFuelRegressionPct: 0.0,
        maxMemRegressionPct: 5.0,
        maxRssRegressionPct: 15.0,
        rssAbsFloorBytes: 4 * 1024 * 1024,
        irDigest: false,
        injectRegressionPct: 0.0,
        output: null,
    };
    const args = [...argv];
    while (args.length) {
        const flag = args.shift();
        if (flag === '--ir-digest') {
            cfg.irDigest = true;
            continue;
        }
        const val = args.shift();
        if (val === undefined) throw new Error(`missing value for ${flag}`);
        switch (flag) {
            case '--mode': cfg.mode = val; break;
            case '--before': cfg.before = path.resolve(val); break;
            case '--after': cfg.after = path.resolve(val); break;
            case '--build-worker': cfg.buildWorkerTo = path.resolve(val); break;
            case '--case': cfg.cases.push(val); break;
            case '--expected-backend': cfg.expectedBackend = val; break;
            case '--aa-rounds': cfg.aaRounds = Number(val); break;
            case '--ab-rounds': cfg.abRounds = Number(val); break;
            case '--batch': cfg.batch = Number(val); break;
            case '--warmup': cfg.warmup = Number(val); break;
            case '--samples-per-round': cfg.samplesPerRound = Number(val); break;
            case '--seed': cfg.seed = Number(val); break;
            case '--min-regression-pct': cfg.minRegressionPct = Number(val); break;
            case '--max-fuel-regression-pct': cfg.maxFuelRegressionPct = Number(val); break;
            case '--max-mem-regression-pct': cfg.maxMemRegressionPct = Number(val); break;
            case '--max-rss-regression-pct': cfg.maxRssRegressionPct = Number(val); break;
            case '--rss-abs-floor-bytes': cfg.rssAbsFloorBytes = Number(val); break;
            case '--inject-regression-pct': cfg.injectRegressionPct = Number(val); break;
            case '--output': cfg.output = path.resolve(val); break;
            default: throw new Error(`unknown flag ${flag}`);
        }
    }
    if (!cfg.output) {
        const stamp = new Date().toISOString().replace(/[:.]/g, '-');
        cfg.output = path.join(ROOT, 'target', `perf-gate-${stamp}`);
    }
    return cfg;
}

function validateConfig(cfg, { checkFilesExist = true } = {}) {
    const errors = [];
    if (cfg.mode !== 'worker' && cfg.mode !== 'cli') {
        errors.push(`INVALID_MODE(${cfg.mode})`);
    }
    if (!cfg.before) {
        errors.push('MISSING_BASELINE(--before)');
    } else if (checkFilesExist && !fs.existsSync(cfg.before)) {
        errors.push(`MISSING_BASELINE(${cfg.before})`);
    }
    if (!cfg.after) {
        errors.push('MISSING_BASELINE(--after)');
    } else if (checkFilesExist && !fs.existsSync(cfg.after)) {
        errors.push(`MISSING_BASELINE(${cfg.after})`);
    }
    if (!Array.isArray(cfg.cases) || cfg.cases.length === 0) {
        errors.push('ZERO_CASES');
    }
    const positiveInts = [
        ['aaRounds', cfg.aaRounds],
        ['abRounds', cfg.abRounds],
        ['batch', cfg.batch],
        ['samplesPerRound', cfg.samplesPerRound],
    ];
    for (const [name, value] of positiveInts) {
        if (!Number.isInteger(value) || value < 1) {
            errors.push(`INVALID_NUMERIC(${name}=${value})`);
        }
    }
    if (!Number.isInteger(cfg.warmup) || cfg.warmup < 0) {
        errors.push(`INVALID_NUMERIC(warmup=${cfg.warmup})`);
    }
    const finiteNonNeg = [
        ['minRegressionPct', cfg.minRegressionPct],
        ['maxFuelRegressionPct', cfg.maxFuelRegressionPct],
        ['maxMemRegressionPct', cfg.maxMemRegressionPct],
        ['maxRssRegressionPct', cfg.maxRssRegressionPct],
        ['rssAbsFloorBytes', cfg.rssAbsFloorBytes],
        ['injectRegressionPct', cfg.injectRegressionPct],
    ];
    for (const [name, value] of finiteNonNeg) {
        if (!Number.isFinite(value) || value < 0) {
            errors.push(`INVALID_NUMERIC(${name}=${value})`);
        }
    }
    return errors;
}

function parseWorkerCase(spec) {
    const parts = spec.split(':');
    const name = parts[0];
    const size = Number(parts[1]);
    const engine = parts[2] || 'micro';
    if (!name || !Number.isFinite(size) || size <= 0) {
        throw new Error(`invalid worker case spec: ${spec}`);
    }
    return { id: `${name}/${size}/${engine}`, name, size, engine };
}

function parseWorkerOutput(stdout, cfg, isAfter = false) {
    const lines = String(stdout || '').trim().split(/\r?\n/).filter(Boolean);
    const measured = [];
    for (const line of lines) {
        const cols = line.split(',');
        if (cols.length < 7) {
            measured.push({
                invalid: `MALFORMED_ROW(${cols.length} cols)`,
                us: Number.NaN,
                digest: '',
                fuel: Number.NaN,
                peakLogicalBytes: Number.NaN,
                backend: 'unknown',
                metered: 'unknown',
                rssBytes: Number.NaN,
            });
            continue;
        }
        const trial = Number(cols[0]);
        if (!Number.isInteger(trial) || trial < 0) {
            measured.push({
                invalid: `INVALID_TRIAL(${cols[0]})`,
                us: Number.NaN,
                digest: '',
                fuel: Number.NaN,
                peakLogicalBytes: Number.NaN,
                backend: 'unknown',
                metered: 'unknown',
                rssBytes: Number.NaN,
            });
            continue;
        }
        if (trial < cfg.warmup) continue;
        let usPerCall = Number(cols[1]) / cfg.batch / 1000;
        if (isAfter && cfg.injectRegressionPct > 0) {
            usPerCall *= 1 + cfg.injectRegressionPct / 100;
        }
        const rssRaw = cols[7] !== undefined && cols[7] !== '' ? Number(cols[7]) : 0;
        measured.push({
            us: usPerCall,
            digest: String(cols[2] || '').trim(),
            fuel: Number(cols[3]) / cfg.batch,
            peakLogicalBytes: Number(cols[4]),
            backend: String(cols[5] || '').trim() || 'unknown',
            metered: String(cols[6] || '').trim() || 'unknown',
            rssBytes: rssRaw,
        });
    }
    return measured;
}

function parseCliOutput(stdout, elapsedNs, cfg, isAfter = false) {
    const parsed = JSON.parse(stdout);
    let us = elapsedNs / 1000;
    if (isAfter && cfg.injectRegressionPct > 0) {
        us *= 1 + cfg.injectRegressionPct / 100;
    }
    const resultPayload = parsed.result !== undefined ? parsed.result : parsed.value;
    const diagnosticsPayload = parsed.diagnostics !== undefined ? parsed.diagnostics : parsed.error;
    const digest = sha256Text(JSON.stringify({
        ok: parsed.ok,
        exitCode: parsed.exitCode ?? (parsed.ok ? 0 : 1),
        result: resultPayload ?? null,
        resultType: parsed.resultType ?? null,
        stdout: parsed.stdout ?? '',
        diagnostics: diagnosticsPayload ?? [],
    }));
    const stats = parsed.stats || {};
    const backend = typeof stats.backend === 'string' && stats.backend.trim()
        ? stats.backend.trim()
        : 'unknown';
    const metered = typeof stats.metered === 'boolean'
        ? (stats.metered ? 'yes' : 'no')
        : (stats.accounted === false ? 'no' : 'yes');
    return [{
        ok: parsed.ok === true,
        us,
        digest,
        fuel: Number(stats.fuelUsed ?? parsed.fuelUsed ?? Number.NaN),
        steps: Number(stats.steps ?? 0),
        peakLogicalBytes: Number(stats.peakLogicalMemoryBytes ?? parsed.peakLogicalMemoryBytes ?? Number.NaN),
        backend,
        metered,
        rssBytes: 0,
    }];
}

function runWorkerOnce(exe, item, cfg, isAfter = false) {
    const env = cleanEnv({ CEL_REPORT_RSS: '1' });
    const res = runCmd(exe, [
        item.engine,
        item.name,
        item.size,
        cfg.seed,
        cfg.batch,
        cfg.warmup,
        cfg.samplesPerRound,
    ], { env });
    return parseWorkerOutput(res.stdout, cfg, isAfter);
}

function runCliOnce(exe, cerPath, cfg, isAfter = false) {
    const env = cleanEnv({ CEL_BACKEND_OBSERVABILITY: '1' });
    const res = runCmd(exe, ['run', '--json', cerPath], { env });
    return parseCliOutput(res.stdout, res.ns, cfg, isAfter);
}

function validateSample(sample) {
    if (!sample || typeof sample !== 'object') return ['INVALID_SAMPLE'];
    const issues = [];
    if (sample.invalid) issues.push(`INVALID_NUMERIC(${sample.invalid})`);
    if (sample.ok === false) issues.push('CLI_EXECUTION_FAILED');
    if (!Number.isFinite(sample.us) || sample.us <= 0) issues.push(`INVALID_NUMERIC(us=${sample.us})`);
    if (!Number.isFinite(sample.fuel) || sample.fuel < 0) issues.push(`INVALID_NUMERIC(fuel=${sample.fuel})`);
    if (!Number.isFinite(sample.peakLogicalBytes) || sample.peakLogicalBytes < 0) {
        issues.push(`INVALID_NUMERIC(peakLogicalBytes=${sample.peakLogicalBytes})`);
    }
    if (!Number.isFinite(sample.rssBytes) || sample.rssBytes < 0) {
        issues.push(`INVALID_NUMERIC(rssBytes=${sample.rssBytes})`);
    }
    if (!sample.digest || typeof sample.digest !== 'string') issues.push('ORACLE_MISMATCH(empty_digest)');
    return issues;
}

function evaluateCaseSamples({
    caseId,
    expectedBackend = null,
    aaLeftSamples,
    aaRightSamples,
    beforeSamples,
    afterSamples,
    expectedAaSamplesPerSide,
    expectedAbSamplesPerSide,
    cfg,
}) {
    const reasons = [];
    const addReason = r => {
        if (!reasons.includes(r)) reasons.push(r);
    };

    if (aaLeftSamples.length < expectedAaSamplesPerSide || aaRightSamples.length < expectedAaSamplesPerSide) {
        addReason(
            `MISSING_SAMPLES(aa=${aaLeftSamples.length}/${aaRightSamples.length},expected=${expectedAaSamplesPerSide})`
        );
    }
    if (beforeSamples.length < expectedAbSamplesPerSide || afterSamples.length < expectedAbSamplesPerSide) {
        addReason(
            `MISSING_SAMPLES(ab=${beforeSamples.length}/${afterSamples.length},expected=${expectedAbSamplesPerSide})`
        );
    }

    for (const sample of [...aaLeftSamples, ...aaRightSamples, ...beforeSamples, ...afterSamples]) {
        for (const issue of validateSample(sample)) addReason(issue);
    }

    const beforeBackends = [...new Set(beforeSamples.map(s => s.backend || 'unknown'))];
    const afterBackends = [...new Set(afterSamples.map(s => s.backend || 'unknown'))];
    const backendBefore = beforeBackends.length === 1 ? beforeBackends[0] : beforeBackends.join('|') || 'missing';
    const backendAfter = afterBackends.length === 1 ? afterBackends[0] : afterBackends.join('|') || 'missing';

    if (beforeBackends.length !== 1 || afterBackends.length !== 1) {
        addReason(`BACKEND_MISMATCH(inconsistent:${backendBefore}->${backendAfter})`);
    }
    if (beforeBackends.includes('unknown') || afterBackends.includes('unknown')) {
        addReason(`BACKEND_MISMATCH(unknown:${backendBefore}->${backendAfter})`);
    }
    if (backendBefore !== backendAfter) {
        addReason(`BACKEND_MISMATCH(drift:${backendBefore}->${backendAfter})`);
    }
    if (expectedBackend && (backendBefore !== expectedBackend || backendAfter !== expectedBackend)) {
        addReason(`BACKEND_MISMATCH(expected=${expectedBackend},before=${backendBefore},after=${backendAfter})`);
    }

    const meteredBefore = [...new Set(beforeSamples.map(s => s.metered || 'unknown'))].join('|') || 'missing';
    const meteredAfter = [...new Set(afterSamples.map(s => s.metered || 'unknown'))].join('|') || 'missing';
    if (meteredBefore !== meteredAfter) {
        addReason(`METERING_MISMATCH(${meteredBefore}->${meteredAfter})`);
    }

    const bDigest = beforeSamples[0]?.digest;
    const aDigest = afterSamples[0]?.digest;
    const functionalOk =
        beforeSamples.length > 0 &&
        afterSamples.length > 0 &&
        Boolean(bDigest) &&
        Boolean(aDigest) &&
        beforeSamples.every(s => s.digest === bDigest) &&
        afterSamples.every(s => s.digest === aDigest) &&
        bDigest === aDigest;
    if (!functionalOk) addReason('ORACLE_MISMATCH');

    const aaLeftUs = aaLeftSamples.map(s => s.us);
    const aaRightUs = aaRightSamples.map(s => s.us);
    const aaLeftFuel = aaLeftSamples.map(s => s.fuel);
    const aaRightFuel = aaRightSamples.map(s => s.fuel);

    const aaMed1 = median(aaLeftUs);
    const aaMed2 = median(aaRightUs);
    const aaDeltaPct = (Number.isFinite(aaMed1) && aaMed1 > 0 && Number.isFinite(aaMed2))
        ? ((aaMed2 - aaMed1) / aaMed1) * 100
        : Number.NaN;
    const aaMad = Math.max(madPct(aaLeftUs), madPct(aaRightUs));
    const noiseBandPct = (Number.isFinite(aaDeltaPct) && Number.isFinite(aaMad))
        ? Math.max(cfg.minRegressionPct, Number((2.5 * Math.abs(aaDeltaPct) + 1.5 * aaMad).toFixed(2)))
        : Number.NaN;

    const aaFuel1 = median(aaLeftFuel);
    const aaFuel2 = median(aaRightFuel);
    const aaFuelDeltaPct = (Number.isFinite(aaFuel1) && aaFuel1 > 0 && Number.isFinite(aaFuel2))
        ? Math.abs(((aaFuel2 - aaFuel1) / aaFuel1) * 100)
        : 0;
    const aaFuelSpreadPct = Math.max(
        Number.isFinite(madPct(aaLeftFuel)) ? madPct(aaLeftFuel) : 0,
        Number.isFinite(madPct(aaRightFuel)) ? madPct(aaRightFuel) : 0
    );
    const fuelTolerancePct = Math.max(cfg.maxFuelRegressionPct, 3.0 * aaFuelDeltaPct + 3.0 * aaFuelSpreadPct);

    const bUs = beforeSamples.map(s => s.us);
    const aUs = afterSamples.map(s => s.us);
    const bMed = median(bUs);
    const aMed = median(aUs);
    const abDeltaPct = (Number.isFinite(bMed) && bMed > 0 && Number.isFinite(aMed))
        ? ((aMed - bMed) / bMed) * 100
        : Number.NaN;

    if (!Number.isFinite(aaDeltaPct) || !Number.isFinite(noiseBandPct) || !Number.isFinite(abDeltaPct)) {
        addReason('INVALID_NUMERIC(latency_stats)');
    }

    const bFuel = median(beforeSamples.map(s => s.fuel));
    const aFuel = median(afterSamples.map(s => s.fuel));
    const fuelDeltaPct = (Number.isFinite(bFuel) && bFuel > 0 && Number.isFinite(aFuel))
        ? ((aFuel - bFuel) / bFuel) * 100
        : (Number.isFinite(bFuel) && Number.isFinite(aFuel) ? 0 : Number.NaN);
    if (!Number.isFinite(fuelDeltaPct)) {
        addReason('INVALID_NUMERIC(fuel_stats)');
    } else if (fuelDeltaPct > fuelTolerancePct + 1e-9) {
        addReason(`FUEL_REGRESSED(+${fuelDeltaPct.toFixed(2)}%)`);
    }

    const bMem = beforeSamples.length ? Math.max(...beforeSamples.map(s => s.peakLogicalBytes)) : Number.NaN;
    const aMem = afterSamples.length ? Math.max(...afterSamples.map(s => s.peakLogicalBytes)) : Number.NaN;
    const memDeltaPct = (Number.isFinite(bMem) && bMem > 0 && Number.isFinite(aMem))
        ? ((aMem - bMem) / bMem) * 100
        : (Number.isFinite(bMem) && Number.isFinite(aMem) ? 0 : Number.NaN);
    if (!Number.isFinite(memDeltaPct)) {
        addReason('INVALID_NUMERIC(mem_stats)');
    } else if (memDeltaPct > cfg.maxMemRegressionPct + 1e-9) {
        addReason(`LOGICAL_MEM_REGRESSED(+${memDeltaPct.toFixed(2)}%)`);
    }

    const bRss = beforeSamples.length ? Math.max(...beforeSamples.map(s => s.rssBytes)) : Number.NaN;
    const aRss = afterSamples.length ? Math.max(...afterSamples.map(s => s.rssBytes)) : Number.NaN;
    const rssDeltaBytes = aRss - bRss;
    const rssDeltaPct = (Number.isFinite(bRss) && bRss > 0 && Number.isFinite(aRss))
        ? (rssDeltaBytes / bRss) * 100
        : (Number.isFinite(bRss) && Number.isFinite(aRss) ? 0 : Number.NaN);
    const rssOk = Number.isFinite(rssDeltaPct) && (
        bRss === 0 ||
        rssDeltaBytes <= cfg.rssAbsFloorBytes ||
        rssDeltaPct <= cfg.maxRssRegressionPct
    );
    if (!Number.isFinite(rssDeltaPct)) {
        addReason('INVALID_NUMERIC(rss_stats)');
    } else if (!rssOk) {
        addReason(`RSS_REGRESSED(+${rssDeltaPct.toFixed(2)}%)`);
    }

    let latencyStatus = 'INVALID';
    if (Number.isFinite(abDeltaPct) && Number.isFinite(noiseBandPct)) {
        latencyStatus = 'NOISE';
        if (abDeltaPct > noiseBandPct) latencyStatus = 'REGRESSED';
        else if (abDeltaPct < -noiseBandPct) latencyStatus = 'IMPROVED';
    }
    if (latencyStatus === 'REGRESSED') {
        addReason(`LATENCY_REGRESSED(+${abDeltaPct.toFixed(2)}% > +${noiseBandPct.toFixed(2)}%)`);
    }

    const pass = reasons.length === 0;
    const round = (v, digits = 2) => (Number.isFinite(v) ? Number(v.toFixed(digits)) : null);

    return {
        pass,
        summary: {
            case: caseId,
            backend_before: backendBefore,
            backend_after: backendAfter,
            metered_before: meteredBefore,
            metered_after: meteredAfter,
            samples_expected: expectedAbSamplesPerSide,
            samples_before: beforeSamples.length,
            samples_after: afterSamples.length,
            aa_delta_pct: round(aaDeltaPct, 2),
            aa_mad_pct: round(aaMad, 2),
            noise_band_pct: round(noiseBandPct, 2),
            before_p50_us: round(bMed, 3),
            after_p50_us: round(aMed, 3),
            before_p95_us: round(percentile(bUs, 95), 3),
            after_p95_us: round(percentile(aUs, 95), 3),
            ab_delta_pct: round(abDeltaPct, 2),
            latency_status: latencyStatus,
            fuel_before: round(bFuel, 1),
            fuel_after: round(aFuel, 1),
            fuel_delta_pct: round(fuelDeltaPct, 2),
            peak_logical_before: Number.isFinite(bMem) ? bMem : null,
            peak_logical_after: Number.isFinite(aMem) ? aMem : null,
            rss_peak_before: Number.isFinite(bRss) ? bRss : null,
            rss_peak_after: Number.isFinite(aRss) ? aRss : null,
            rss_delta_pct: round(rssDeltaPct, 2),
            verdict: pass ? 'PASS' : 'FAIL',
            reasons: reasons.join(';'),
        },
    };
}

function emitIrDigest(exe, outDir, label) {
    const irFile = path.join(outDir, `mir-${label}.txt`);
    runCmd(exe, ['emit-library-mir', irFile], { env: cleanEnv() });
    const text = fs.readFileSync(irFile, 'utf8');
    const lines = text.split(/\r?\n/);
    const functions = lines.filter(l => l.includes('Function {')).length;
    return {
        file: irFile,
        sha256: sha256Text(text),
        bytes: Buffer.byteLength(text, 'utf8'),
        lines: lines.length,
        functions,
    };
}

function main(argv = process.argv.slice(2)) {
    const cfg = parseArgs(argv);
    if (cfg.buildWorkerTo) {
        const built = buildWorker(cfg.buildWorkerTo);
        console.log(`Built worker: ${built}`);
        if (!cfg.before && !cfg.after) return;
    }
    if (!cfg.cases.length && cfg.mode === 'worker') {
        cfg.cases = ['integer_branch:8192:micro-bytecode-stack', 'bitmix:8192:micro-mir', 'map_updates:2048:micro-mir'];
    }
    const configErrors = validateConfig(cfg, { checkFilesExist: true });
    if (configErrors.length) {
        console.error(`Gate configuration error: ${configErrors.join('; ')}`);
        process.exit(2);
    }

    fs.mkdirSync(cfg.output, { recursive: true });

    const aaRows = [];
    const abRows = [];
    const summaryRows = [];
    let overallPass = true;

    for (const rawSpec of cfg.cases) {
        const item = cfg.mode === 'worker'
            ? parseWorkerCase(rawSpec)
            : { id: path.basename(rawSpec), path: path.resolve(rawSpec), engine: 'cli' };
        const samplesPerRun = cfg.mode === 'worker' ? cfg.samplesPerRound : 1;
        const expectedAaSamplesPerSide = cfg.aaRounds * samplesPerRun;
        const expectedAbSamplesPerSide = cfg.abRounds * samplesPerRun;

        const aaLeftSamples = [];
        const aaRightSamples = [];
        for (let r = 0; r < cfg.aaRounds; r++) {
            const first = r % 2 === 0 ? 'A1' : 'A2';
            const second = r % 2 === 0 ? 'A2' : 'A1';
            for (const slot of [first, second]) {
                const samples = cfg.mode === 'worker'
                    ? runWorkerOnce(cfg.before, item, cfg, false)
                    : runCliOnce(cfg.before, item.path, cfg, false);
                for (const s of samples) {
                    aaRows.push({ case: item.id, round: r, side: slot, ...s });
                    (slot === 'A1' ? aaLeftSamples : aaRightSamples).push(s);
                }
            }
        }

        const beforeSamples = [];
        const afterSamples = [];
        for (let r = 0; r < cfg.abRounds; r++) {
            const order = r % 2 === 0 ? ['before', 'after'] : ['after', 'before'];
            for (const side of order) {
                const exe = side === 'before' ? cfg.before : cfg.after;
                const samples = cfg.mode === 'worker'
                    ? runWorkerOnce(exe, item, cfg, side === 'after')
                    : runCliOnce(exe, item.path, cfg, side === 'after');
                for (const s of samples) {
                    abRows.push({ case: item.id, round: r, side, ...s });
                    (side === 'before' ? beforeSamples : afterSamples).push(s);
                }
            }
        }

        const evaluated = evaluateCaseSamples({
            caseId: item.id,
            expectedBackend: expectedBackendForEngine(item.engine, cfg.expectedBackend),
            aaLeftSamples,
            aaRightSamples,
            beforeSamples,
            afterSamples,
            expectedAaSamplesPerSide,
            expectedAbSamplesPerSide,
            cfg,
        });
        if (!evaluated.pass) overallPass = false;
        summaryRows.push(evaluated.summary);
    }

    let irAttribution = null;
    if (cfg.irDigest && cfg.mode === 'worker') {
        const beforeIr = emitIrDigest(cfg.before, cfg.output, 'before');
        const afterIr = emitIrDigest(cfg.after, cfg.output, 'after');
        irAttribution = {
            identical: beforeIr.sha256 === afterIr.sha256,
            before: beforeIr,
            after: afterIr,
            lineDelta: afterIr.lines - beforeIr.lines,
            byteDelta: afterIr.bytes - beforeIr.bytes,
        };
    }

    writeCsv(path.join(cfg.output, 'aa-samples.csv'), aaRows);
    writeCsv(path.join(cfg.output, 'ab-samples.csv'), abRows);
    writeCsv(path.join(cfg.output, 'gate-summary.csv'), summaryRows);

    const report = {
        timestamp: new Date().toISOString(),
        gitCommit: gitCommit(),
        host: { platform: process.platform, arch: process.arch, cpus: os.cpus().length, cpuModel: os.cpus()[0]?.model },
        env: { CEL_JIT: 'unset', CEL_JIT_POLL: 'unset' },
        before: { path: cfg.before, sha256: sha256File(cfg.before) },
        after: { path: cfg.after, sha256: sha256File(cfg.after) },
        config: {
            mode: cfg.mode,
            expectedBackend: cfg.expectedBackend,
            aaRounds: cfg.aaRounds,
            abRounds: cfg.abRounds,
            batch: cfg.batch,
            warmup: cfg.warmup,
            samplesPerRound: cfg.samplesPerRound,
            minRegressionPct: cfg.minRegressionPct,
            maxFuelRegressionPct: cfg.maxFuelRegressionPct,
            maxMemRegressionPct: cfg.maxMemRegressionPct,
            maxRssRegressionPct: cfg.maxRssRegressionPct,
            injectRegressionPct: cfg.injectRegressionPct,
        },
        irAttribution,
        overallVerdict: overallPass ? 'PASS' : 'FAIL',
        cases: summaryRows,
        rawSamples: {
            aa: aaRows,
            ab: abRows,
        },
    };
    fs.writeFileSync(path.join(cfg.output, 'gate-report.json'), JSON.stringify(report, null, 2) + '\n');

    console.table(summaryRows.map(r => ({
        case: r.case,
        backend: `${r.backend_before}->${r.backend_after}`,
        aa_band: r.noise_band_pct !== null ? `±${r.noise_band_pct}%` : 'n/a',
        before_us: r.before_p50_us,
        after_us: r.after_p50_us,
        delta: r.ab_delta_pct !== null ? `${r.ab_delta_pct >= 0 ? '+' : ''}${r.ab_delta_pct}%` : 'n/a',
        rss_mb: r.rss_peak_after ? (r.rss_peak_after / 1048576).toFixed(1) : 'n/a',
        verdict: r.verdict,
        reasons: r.reasons,
    })));
    console.log(`Overall gate verdict: ${report.overallVerdict} (${path.join(cfg.output, 'gate-report.json')})`);
    process.exit(overallPass ? 0 : 1);
}

module.exports = {
    ENGINE_EXPECTED_BACKEND,
    expectedBackendForEngine,
    parseArgs,
    validateConfig,
    parseWorkerCase,
    parseWorkerOutput,
    parseCliOutput,
    validateSample,
    evaluateCaseSamples,
};

if (require.main === module) {
    main();
}
