'use strict';

/**
 * Cross-platform HTTP/1.1 keep-alive + Observer A/B + TLS/HTTP2/HTTP3 soak driver.
 * Tracks tail latency (P50/P99), error rate, RSS, open FDs/handles, and thread count.
 *
 * Usage:
 *   node tests/performance/http_tls_soak.cjs [--quick] [--cel PATH] [--seconds N] [--concurrency N] [--with-observer] [--with-h2-h3]
 */
const { spawn, spawnSync } = require('node:child_process');
const fs = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');

const ROOT = path.resolve(__dirname, '../..');
const SUFFIX = process.platform === 'win32' ? '.exe' : '';

function parseArgs(argv) {
    const cfg = {
        quick: false,
        cel: null,
        seconds: 15,
        concurrency: 8,
        withObserver: false,
        withH2H3: false,
    };
    const args = [...argv];
    while (args.length) {
        const flag = args.shift();
        if (flag === '--quick') {
            cfg.quick = true;
            cfg.seconds = 3;
            cfg.concurrency = 4;
        } else if (flag === '--with-observer') {
            cfg.withObserver = true;
        } else if (flag === '--with-h2-h3') {
            cfg.withH2H3 = true;
        } else if (flag === '--cel') {
            cfg.cel = path.resolve(args.shift());
        } else if (flag === '--seconds') {
            cfg.seconds = Number(args.shift());
        } else if (flag === '--concurrency') {
            cfg.concurrency = Number(args.shift());
        } else {
            throw new Error(`unknown flag: ${flag}`);
        }
    }
    if (!cfg.cel) {
        const rel = path.join(ROOT, 'target', 'release', 'cel' + SUFFIX);
        const dbg = path.join(ROOT, 'target', 'debug', 'cel' + SUFFIX);
        cfg.cel = fs.existsSync(rel) ? rel : dbg;
    }
    return cfg;
}

function sampleProcess(pid) {
    const unavailable = { rssBytes: null, threads: null, handles: null };
    if (process.platform === 'win32') {
        if (!Number.isSafeInteger(pid) || pid <= 0) return unavailable;
        const script = `$p = [Diagnostics.Process]::GetProcessById(${pid}); ` +
            '@{ rssBytes = $p.WorkingSet64; threads = $p.Threads.Count; handles = $p.HandleCount } | ConvertTo-Json -Compress';
        const result = spawnSync('pwsh', ['-NoLogo', '-NoProfile', '-NonInteractive', '-Command', script], {
            cwd: ROOT, encoding: 'utf8', windowsHide: true, timeout: 5_000,
        });
        if (result.status !== 0) return unavailable;
        try { return JSON.parse(result.stdout); } catch { return unavailable; }
    }
    if (process.platform === 'linux') {
        let rssBytes = 0;
        let threads = 0;
        let fds = 0;
        try {
            const status = fs.readFileSync(`/proc/${pid}/status`, 'utf8');
            const rssMatch = status.match(/^VmRSS:\s+(\d+)\s+kB/m);
            const thrMatch = status.match(/^Threads:\s+(\d+)/m);
            if (rssMatch) rssBytes = Number(rssMatch[1]) * 1024;
            if (thrMatch) threads = Number(thrMatch[1]);
            fds = fs.readdirSync(`/proc/${pid}/fd`).length;
        } catch {
            // Process may have exited.
        }
        return { rssBytes, threads, handles: fds };
    }
    return unavailable;
}

function openPort() {
    return new Promise((resolve, reject) => {
        const srv = net.createServer();
        srv.on('error', reject);
        srv.listen(0, '127.0.0.1', () => {
            const port = srv.address().port;
            srv.close(() => resolve(port));
        });
    });
}

function percentile(values, p) {
    if (!values.length) return 0;
    const sorted = [...values].sort((a, b) => a - b);
    const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil((sorted.length * p) / 100) - 1));
    return sorted[idx];
}

function httpRequest(agent, port, reqPath) {
    return new Promise((resolve, reject) => {
        const t0 = process.hrtime.bigint();
        const req = http.request({
            host: '127.0.0.1',
            port,
            path: reqPath,
            method: 'GET',
            agent,
        }, res => {
            const chunks = [];
            res.on('data', c => chunks.push(c));
            res.on('end', () => {
                const us = Number(process.hrtime.bigint() - t0) / 1000;
                resolve({ status: res.statusCode, us, bytes: Buffer.concat(chunks).length });
            });
        });
        req.setTimeout(5000, () => req.destroy(new Error('HTTP timeout')));
        req.on('error', reject);
        req.end();
    });
}

async function runHttpSoak(cfg, observerOn) {
    const port = await openPort();
    const args = [
        'run',
        path.join(ROOT, 'examples', 'http-service', 'main.cer'),
        '--service',
        '--control-handler', 'Server::Run',
        '--control-handler', 'Worker::Run',
        '--request-timeout-ms', '5000',
    ];
    if (observerOn) {
        args.push('--observer', '127.0.0.1:0');
    }
    const relConf = path.join('examples', 'http-service', `.soak-${process.pid}-${port}.conf`);
    const confPath = path.join(ROOT, relConf);
    fs.writeFileSync(confPath, `[server]\nhost = 127.0.0.1\nport = ${port}\ntls = false\ncert = examples/http-service/tls/cert.pem\nkey = examples/http-service/tls/key.pem\n[service]\nname = cel-http-soak\nworkers = ${Math.min(256, Math.max(8, cfg.concurrency + 4))}\nrequest_ms = 5000\nwrite_ms = 1000\n[records]\nnode =\nexport = records\n`);
    args.push('--', relConf);

    const child = spawn(cfg.cel, args, {
        cwd: ROOT,
        stdio: ['ignore', 'pipe', 'pipe'],
        windowsHide: true,
    });
    let stderr = '';
    child.stderr.on('data', d => { stderr += d.toString(); });

    const agent = new http.Agent({ keepAlive: true, maxSockets: cfg.concurrency });
    try {
        // Wait for server readiness
        const readyDeadline = Date.now() + 15_000;
        let ready = false;
        while (Date.now() < readyDeadline) {
            if (child.exitCode !== null) {
                throw new Error(`http-service exited early (${child.exitCode}): ${stderr}`);
            }
            try {
                const res = await httpRequest(agent, port, '/health');
                if (res.status === 200) {
                    ready = true;
                    break;
                }
            } catch {
                await new Promise(r => setTimeout(r, 50));
            }
        }
        if (!ready) throw new Error(`http-service failed to become ready: ${stderr}`);

        const beforeProc = sampleProcess(child.pid);
        const endAt = Date.now() + cfg.seconds * 1000;
        const lats = [];
        const errorsByReason = new Map();
        let ok = 0;
        let errs = 0;
        const recordError = reason => {
            errs += 1;
            errorsByReason.set(reason, (errorsByReason.get(reason) ?? 0) + 1);
        };

        const workers = Array.from({ length: cfg.concurrency }, async () => {
            while (Date.now() < endAt) {
                try {
                    const res = await httpRequest(agent, port, '/health');
                    if (res.status === 200) {
                        ok += 1;
                        lats.push(res.us);
                    } else {
                        recordError(`HTTP ${res.status}`);
                    }
                } catch (error) {
                    recordError(error.code ?? error.message);
                }
            }
        });
        await Promise.all(workers);
        const afterProc = sampleProcess(child.pid);

        const total = ok + errs;
        const errorRate = total > 0 ? errs / total : 1;
        const opsPerSec = ok / cfg.seconds;
        const label = observerOn ? 'http_keepalive_observer_on' : 'http_keepalive_observer_off';
        console.log(JSON.stringify({
            suite: 'network',
            case: label,
            seconds: cfg.seconds,
            concurrency: cfg.concurrency,
            ok,
            errors: errs,
            errors_by_reason: Object.fromEntries(errorsByReason),
            error_rate: Number(errorRate.toFixed(6)),
            ops_per_sec: Number(opsPerSec.toFixed(1)),
            p50_us: Number(percentile(lats, 50).toFixed(2)),
            p99_us: Number(percentile(lats, 99).toFixed(2)),
            rss_before_bytes: beforeProc.rssBytes,
            rss_after_bytes: afterProc.rssBytes,
            handles_before: beforeProc.handles,
            handles_after: afterProc.handles,
            threads_after: afterProc.threads,
            verified: errs === 0 && ok > 0,
        }));
        if (errs > 0 || ok === 0) {
            throw new Error(`${label} had ${errs} errors (${ok} ok)`);
        }
    } finally {
        agent.destroy();
        try { fs.unlinkSync(confPath); } catch {}
        child.kill('SIGTERM');
    }
}

function runH2H3Verification() {
    const t0 = Date.now();
    const res = spawnSync(
        'cargo',
        ['test', '--locked', '-p', 'cel-eval', '--test', 'http2_std', '--test', 'http3_std', '--', '--test-threads=1'],
        { cwd: ROOT, encoding: 'utf8', windowsHide: true, timeout: 300_000 }
    );
    const ms = Date.now() - t0;
    console.log(JSON.stringify({
        suite: 'network',
        case: 'tls_http2_http3_concurrent_streams',
        wall_ms: ms,
        status: res.status,
        verified: res.status === 0,
    }));
    if (res.status !== 0) {
        throw new Error(`http2_std/http3_std failed:\n${res.stdout}\n${res.stderr}`);
    }
}

async function main() {
    const cfg = parseArgs(process.argv.slice(2));
    if (!fs.existsSync(cfg.cel)) {
        throw new Error(`cel binary not found at ${cfg.cel}; build with cargo build -p cel`);
    }
    const cases = [() => runHttpSoak(cfg, false)];
    if (cfg.withObserver) cases.push(() => runHttpSoak(cfg, true));
    if (cfg.withH2H3) cases.push(runH2H3Verification);
    for (const run of cases) {
        try {
            await run();
        } catch (error) {
            console.error(error.message);
            process.exitCode = 1;
        }
    }
}

main().catch(err => {
    console.error(err.message);
    process.exit(1);
});
