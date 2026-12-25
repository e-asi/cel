// Standalone & embeddable sandboxed code-execution node for Cel Playground (100% Nginx-free).
// - When run directly (`node runner.mjs`), starts an internal 127.0.0.1 worker pool AND launches
//   Cel's own native HTTP/1.1 + HTTP/2 (TLS 1.3) + HTTP/3 (QUIC) server (`src/runner_main.cer`)
//   on `CEL_RUNNER_ADDRESS` (`CEL_RUNNER_TLS_CERT` / `CEL_RUNNER_TLS_KEY`).
// - When imported by `serve.mjs`, provides an in-process private loopback worker pool for local dev.
import { spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdtemp, rm } from 'node:fs/promises';
import http from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { playgroundOptions } from './scripts/playground-options.mjs';

const project = path.dirname(fileURLToPath(import.meta.url));
const binary = process.platform === 'win32' ? 'cel.exe' : 'cel';
export const releaseBin = path.resolve(project, '../../target/release', binary);
export const debugBin = path.resolve(project, '../../target/debug', binary);

export function resolveCelBinary(configured = process.env.CEL_BIN) {
  return configured && /[\\/]/.test(configured)
    ? path.resolve(configured)
    : configured || (existsSync(releaseBin) ? releaseBin : existsSync(debugBin) ? debugBin : binary);
}

function minimalEnv() {
  const env = {};
  for (const key of ['PATH', 'SystemRoot', 'WINDIR', 'TEMP', 'TMP', 'LD_LIBRARY_PATH']) {
    if (process.env[key]) env[key] = process.env[key];
  }
  return env;
}

function failure(message) {
  return { ok: false, stdout: '', result: null, diagnostics: [{ stage: 'runner', message }] };
}

function buildSpawnCommand(cel, celArgs, sandboxMode, cwd) {
  if (sandboxMode === 'bwrap' && process.platform === 'linux') {
    // Unshares all namespaces including `--unshare-net` (zero network interface inside worker!),
    // mounts system libs & cel binary read-only, and isolates `/tmp` in a private tmpfs.
    const bwrapArgs = [
      '--unshare-all',
      '--die-with-parent',
      '--new-session',
      '--ro-bind', '/usr', '/usr',
      '--ro-bind-try', '/lib', '/lib',
      '--ro-bind-try', '/lib64', '/lib64',
      '--ro-bind-try', '/bin', '/bin',
      '--ro-bind', cel, '/cel-bin',
      '--tmpfs', '/tmp',
      '--chdir', '/tmp',
      '--', '/cel-bin', ...celArgs,
    ];
    return { cmd: 'bwrap', args: bwrapArgs, cwd };
  }
  return { cmd: cel, args: celArgs, cwd };
}

export async function startRunnerServer(options = {}) {
  const cel = options.cel || resolveCelBinary();
  const listenAddress = options.address || '127.0.0.1:0';
  const [listenHost, rawPort = '0'] = listenAddress.split(':');
  const listenPort = Number(rawPort);
  const enforcePerIpLimits = Boolean(options.enforcePerIpLimits ?? false);
  const sandboxMode = (options.sandboxMode ?? process.env.CEL_RUNNER_SANDBOX ?? 'none').trim().toLowerCase();

  const maxBody = 96 * 1024;
  const maxSource = 32 * 1024;
  const maxOutputBytes = 192 * 1024;
  const maxConcurrent = Math.max(1, Number(options.maxConcurrent ?? process.env.CEL_RUNNER_MAX_CONCURRENT ?? 4));
  const maxPerIpConcurrent = Math.max(1, Number(options.maxPerIpConcurrent ?? process.env.CEL_RUNNER_MAX_PER_IP_CONCURRENT ?? 1));
  const rateLimitPerMin = Math.max(1, Number(options.rateLimitPerMin ?? process.env.CEL_RUNNER_RATE_LIMIT_PER_MIN ?? 20));
  const wallTimeoutMs = Math.max(500, Number(options.wallTimeoutMs ?? process.env.CEL_RUNNER_TIMEOUT_MS ?? 3500));
  const maxJobsPerWorker = 200;

  const jobs = new Set();
  const idleWorkers = [];
  const ipInflight = new Map();
  const ipRateBuckets = new Map();
  let active = 0;
  let batchSupported = process.env.CEL_WEBSITE_BATCH_WORKER !== '0';
  let shuttingDown = false;
  const workerCwd = await mkdtemp(path.join(tmpdir(), 'cel-runner-worker-'));

  function clientIp(req) {
    const forwarded = req.headers['x-cel-client-ip'];
    if (typeof forwarded === 'string' && forwarded.trim()) return forwarded.trim();
    return req.socket.remoteAddress || 'unknown';
  }

  function sendJson(res, status, payload) {
    if (res.destroyed || res.writableEnded) return;
    res.writeHead(status, {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store',
    });
    res.end(JSON.stringify(payload));
  }

  function checkRateLimit(ip) {
    const now = Date.now();
    if (ipRateBuckets.size > 4096) {
      for (const [k, entry] of ipRateBuckets) {
        if (now - entry.windowStart >= 60000) ipRateBuckets.delete(k);
      }
      if (ipRateBuckets.size > 4096) ipRateBuckets.clear();
    }
    const existing = ipRateBuckets.get(ip);
    if (!existing || now - existing.windowStart >= 60000) {
      ipRateBuckets.set(ip, { windowStart: now, count: 1 });
      return true;
    }
    if (existing.count >= rateLimitPerMin) return false;
    existing.count += 1;
    return true;
  }

  async function readJob(req) {
    const chunks = [];
    let size = 0;
    for await (const chunk of req) {
      size += chunk.length;
      if (size > maxBody) throw new Error('Request exceeds the byte limit.');
      chunks.push(chunk);
    }
    const job = JSON.parse(Buffer.concat(chunks).toString('utf8'));
    if (!job || !['program', 'snippet'].includes(job.mode) || typeof job.source !== 'string'
        || !job.source.trim() || Buffer.byteLength(job.source) > maxSource) {
      throw new Error('Expected a Cel program or snippet of up to 32 KiB.');
    }
    return job;
  }

  function createBatchWorker() {
    const spec = buildSpawnCommand(cel, ['eval', '--batch', ...playgroundOptions], sandboxMode, workerCwd);
    const child = spawn(spec.cmd, spec.args, {
      cwd: spec.cwd, env: minimalEnv(), windowsHide: true, stdio: ['pipe', 'pipe', 'ignore'],
    });
    jobs.add(child);
    const worker = { child, handled: 0, alive: true, buffer: Buffer.alloc(0), pending: null };
    const failPending = (err) => {
      worker.alive = false;
      jobs.delete(child);
      const idx = idleWorkers.indexOf(worker);
      if (idx >= 0) idleWorkers.splice(idx, 1);
      if (worker.pending) {
        const p = worker.pending;
        worker.pending = null;
        p.reject(err);
      }
    };
    child.on('error', err => failPending(err));
    child.once('close', () => failPending(new Error('Batch worker exited unexpectedly.')));
    child.stdin.on('error', () => {});
    child.stdout.on('data', chunk => {
      if (!worker.pending) return;
      worker.buffer = Buffer.concat([worker.buffer, chunk]);
      const nl = worker.buffer.indexOf(0x0a);
      if (nl >= 0) {
        const lineBytes = worker.buffer.subarray(0, nl);
        worker.buffer = worker.buffer.subarray(nl + 1);
        if (lineBytes.length > maxOutputBytes) {
          const p = worker.pending;
          worker.pending = null;
          worker.alive = false;
          child.kill('SIGKILL');
          p.reject(new Error('OUTPUT_LIMIT'));
          return;
        }
        const p = worker.pending;
        worker.pending = null;
        p.resolve(lineBytes.toString('utf8'));
      } else if (worker.buffer.length > maxOutputBytes) {
        const p = worker.pending;
        worker.pending = null;
        worker.alive = false;
        child.kill('SIGKILL');
        p.reject(new Error('OUTPUT_LIMIT'));
      }
    });
    return worker;
  }

  function acquireWorker() {
    while (idleWorkers.length > 0) {
      const worker = idleWorkers.pop();
      if (worker.alive && !worker.child.killed && worker.child.exitCode === null) return worker;
    }
    return createBatchWorker();
  }

  function releaseWorker(worker) {
    if (!worker.alive || shuttingDown || worker.handled >= maxJobsPerWorker || idleWorkers.length >= maxConcurrent) {
      worker.alive = false;
      jobs.delete(worker.child);
      worker.child.kill('SIGKILL');
      return;
    }
    idleWorkers.push(worker);
  }

  async function executeOneShot(job, res) {
    const cwd = await mkdtemp(path.join(tmpdir(), 'cel-run-job-'));
    try {
      if (res.destroyed) return;
      const command = job.mode === 'program' ? ['run', '-'] : ['eval', '--stdin'];
      const spec = buildSpawnCommand(cel, [...command, ...playgroundOptions], sandboxMode, cwd);
      const child = spawn(spec.cmd, spec.args, {
        cwd: spec.cwd, env: minimalEnv(), windowsHide: true, stdio: ['pipe', 'pipe', 'ignore'],
      });
      jobs.add(child);
      let stopReason = '';
      const kill = () => child.kill('SIGKILL');
      const timer = setTimeout(() => { stopReason = 'Time limit exceeded.'; kill(); }, wallTimeoutMs);
      res.once('close', kill);
      const chunks = [];
      let size = 0;
      try {
        await new Promise((resolve, reject) => {
          child.on('error', reject);
          child.stdout.on('data', chunk => {
            size += chunk.length;
            if (size <= maxOutputBytes) chunks.push(chunk);
            else { stopReason = 'Result exceeds the output limit.'; kill(); }
          });
          child.once('close', resolve);
          child.stdin.on('error', () => {});
          child.stdin.end(job.source);
        });
        if (stopReason) return sendJson(res, 422, failure(stopReason));
        const report = JSON.parse(Buffer.concat(chunks).toString('utf8'));
        sendJson(res, 200, report);
      } finally {
        clearTimeout(timer);
        res.off('close', kill);
        jobs.delete(child);
      }
    } finally {
      await rm(cwd, { recursive: true, force: true });
    }
  }

  async function executeBatch(job, res) {
    if (res.destroyed) return;
    const worker = acquireWorker();
    let stopReason = '';
    const abortWorker = () => {
      worker.alive = false;
      worker.child.kill('SIGKILL');
    };
    const timer = setTimeout(() => { stopReason = 'Time limit exceeded.'; abortWorker(); }, wallTimeoutMs);
    res.once('close', abortWorker);
    try {
      const line = await new Promise((resolve, reject) => {
        worker.pending = { resolve, reject };
        worker.child.stdin.write(JSON.stringify({ mode: job.mode, source: job.source }) + '\n');
      });
      worker.handled++;
      const report = JSON.parse(line);
      if (report && report.ok === false && Array.isArray(report.diagnostics)
          && report.diagnostics.some(d => d.code === 'E_ARGUMENTS' && String(d.message).includes('--batch'))) {
        batchSupported = false;
        abortWorker();
        return await executeOneShot(job, res);
      }
      releaseWorker(worker);
      sendJson(res, 200, report);
    } catch (err) {
      abortWorker();
      if (stopReason) return sendJson(res, 422, failure(stopReason));
      if (err && err.message === 'OUTPUT_LIMIT') return sendJson(res, 422, failure('Result exceeds the output limit.'));
      throw err;
    } finally {
      clearTimeout(timer);
      res.off('close', abortWorker);
    }
  }

  if (batchSupported) idleWorkers.push(createBatchWorker());

  // Strictly private loopback adapter consumed only by local Cel HTTP/H2/H3 process (`main.cer` or `runner_main.cer`).
  const server = http.createServer(async (req, res) => {
    const localHost = `${listenHost}:${server.address().port}`;
    if (req.headers.host !== localHost || req.headers.origin || req.headers['sec-fetch-mode']) {
      return sendJson(res, 403, failure('Private runner.'));
    }
    if (req.method !== 'POST' || req.url !== '/run') {
      return sendJson(res, 404, failure('Unknown endpoint.'));
    }
    if (req.headers['content-type']?.split(';')[0]?.trim().toLowerCase() !== 'application/json') {
      return sendJson(res, 415, failure('Expected application/json.'));
    }

    const ip = clientIp(req);
    if (enforcePerIpLimits) {
      const inflightForIp = ipInflight.get(ip) || 0;
      if (inflightForIp >= maxPerIpConcurrent) {
        return sendJson(res, 429, failure('Too many concurrent runs from this address. Try again.'));
      }
      if (!checkRateLimit(ip)) {
        return sendJson(res, 429, failure('Rate limit exceeded. Please wait a moment.'));
      }
    }

    if (active >= maxConcurrent) {
      return sendJson(res, 429, failure('Runner is busy. Try again.'));
    }

    active++;
    if (enforcePerIpLimits) ipInflight.set(ip, (ipInflight.get(ip) || 0) + 1);
    try {
      let job;
      try { job = await readJob(req); }
      catch { return sendJson(res, 400, failure('Invalid program or request exceeds the byte limit.')); }
      if (batchSupported) await executeBatch(job, res);
      else await executeOneShot(job, res);
    } catch {
      sendJson(res, 503, failure('Cel did not return an execution report.'));
    } finally {
      active--;
      if (enforcePerIpLimits) {
        const rem = (ipInflight.get(ip) || 1) - 1;
        if (rem <= 0) ipInflight.delete(ip);
        else ipInflight.set(ip, rem);
      }
    }
  });

  server.requestTimeout = wallTimeoutMs + 2000;
  server.headersTimeout = 5000;
  server.timeout = wallTimeoutMs + 3000;

  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(listenPort, listenHost, resolve);
  });

  async function close() {
    if (shuttingDown) return;
    shuttingDown = true;
    for (const job of jobs) job.kill('SIGKILL');
    jobs.clear();
    idleWorkers.length = 0;
    if (server.listening) {
      server.close();
      server.closeAllConnections();
    }
    if (workerCwd) await rm(workerCwd, { recursive: true, force: true }).catch(() => {});
  }

  return {
    server,
    port: server.address().port,
    host: listenHost,
    url: `http://${listenHost}:${server.address().port}/run`,
    close,
  };
}

// Standalone Runner Node entry (`node examples/cel-website/runner.mjs`):
// Launches the private loopback worker pool AND Cel's native HTTP/1.1 + HTTP/2 (TLS) + HTTP/3 (QUIC)
// public front-end (`src/runner_main.cer`) — zero Nginx required!
const isDirectMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isDirectMain) {
  const cel = resolveCelBinary();
  if (!process.env.CEL_BIN && cel === debugBin) {
    console.warn('Note: using debug cel binary. Build release for faster playground runs: cargo build --release --locked -p cel');
  }
  const publicAddress = process.env.CEL_RUNNER_ADDRESS || '127.0.0.1:4817';
  const allowedOrigins = process.env.CEL_RUNNER_ALLOWED_ORIGINS || '';
  const tlsCert = process.env.CEL_RUNNER_TLS_CERT || '';
  const tlsKey = process.env.CEL_RUNNER_TLS_KEY || '';
  const httpAddress = process.env.CEL_RUNNER_HTTP_ADDRESS || '';

  const internalPool = await startRunnerServer({
    cel,
    address: '127.0.0.1:0',
    enforcePerIpLimits: true,
  });

  const gatewayArgs = [
    'run-project', project, 'runner_main', '--service', '--allow-io',
    '--io-root', path.join(project, 'public'),
    '--allow-env', 'CEL_RUNNER_ADDRESS',
    '--allow-env', 'CEL_RUNNER_INTERNAL_URL',
    '--allow-env', 'CEL_RUNNER_ALLOWED_ORIGINS',
    '--allow-env', 'CEL_RUNNER_TLS_CERT',
    '--allow-env', 'CEL_RUNNER_TLS_KEY',
    '--allow-env', 'CEL_RUNNER_HTTP_ADDRESS',
  ];

  const gateway = spawn(cel, gatewayArgs, {
    cwd: project,
    windowsHide: true,
    stdio: 'inherit',
    env: {
      ...process.env,
      CEL_RUNNER_ADDRESS: publicAddress,
      CEL_RUNNER_INTERNAL_URL: internalPool.url,
      CEL_RUNNER_ALLOWED_ORIGINS: allowedOrigins,
      CEL_RUNNER_TLS_CERT: tlsCert,
      CEL_RUNNER_TLS_KEY: tlsKey,
      CEL_RUNNER_HTTP_ADDRESS: httpAddress,
    },
  });

  let stopping = false;
  function shutdown() {
    if (stopping) return;
    stopping = true;
    gateway.kill();
    void internalPool.close();
  }
  gateway.on('error', err => {
    console.error('Unable to start Cel runner gateway:\n' + err.message);
    process.exitCode = 1;
  });
  gateway.once('close', code => {
    shutdown();
    process.exitCode ||= code ?? 0;
  });
  process.once('SIGTERM', shutdown);
  process.once('SIGINT', shutdown);

  const scheme = tlsCert && tlsKey ? 'https://' : 'http://';
  console.log(`Cel native HTTP/H2/H3 playground runner: ${scheme}${publicAddress}/api/run`);
}
