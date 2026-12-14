// Local launcher. The public HTTP application and its routes live in src/*.cer.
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
const releaseBin = path.resolve(project, '../../target/release', binary);
const debugBin = path.resolve(project, '../../target/debug', binary);
const configured = process.env.CEL_BIN;
// Always prefer release over debug so playground execution is not silently slowed by a recent debug build.
const cel = configured && /[\\/]/.test(configured)
  ? path.resolve(configured)
  : configured || (existsSync(releaseBin) ? releaseBin : existsSync(debugBin) ? debugBin : binary);
const address = process.env.CEL_WEBSITE_ADDRESS || '127.0.0.1:4816';
const externalRunner = process.env.CEL_WEBSITE_RUNNER_URL;
const tlsCert = process.env.CEL_WEBSITE_TLS_CERT || '';
const tlsKey = process.env.CEL_WEBSITE_TLS_KEY || '';
const httpAddress = process.env.CEL_WEBSITE_HTTP_ADDRESS || '';
const maxBody = 96 * 1024;
const maxSource = 32 * 1024;
const maxOutputBytes = 192 * 1024;
const maxConcurrent = 4;
const maxJobsPerWorker = 200;
const jobs = new Set();
const idleWorkers = [];
let active = 0;
let batchSupported = process.env.CEL_WEBSITE_BATCH_WORKER !== '0';
let workerCwd = '';
let shuttingDown = false;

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

function send(res, status, report) {
  if (res.destroyed || res.writableEnded) return;
  res.writeHead(status, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
  res.end(JSON.stringify(report));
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
  const child = spawn(cel, ['eval', '--batch', ...playgroundOptions], {
    cwd: workerCwd, env: minimalEnv(), windowsHide: true, stdio: ['pipe', 'pipe', 'ignore']
  });
  jobs.add(child);
  const worker = {
    child,
    handled: 0,
    alive: true,
    buffer: Buffer.alloc(0),
    pending: null,
  };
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

async function executeBatch(job, res) {
  if (res.destroyed) return;
  const worker = acquireWorker();
  let stopReason = '';
  const abortWorker = () => {
    worker.alive = false;
    worker.child.kill('SIGKILL');
  };
  const timer = setTimeout(() => { stopReason = 'Time limit exceeded.'; abortWorker(); }, 3500);
  res.once('close', abortWorker);
  try {
    const line = await new Promise((resolve, reject) => {
      worker.pending = { resolve, reject };
      worker.child.stdin.write(JSON.stringify({ mode: job.mode, source: job.source }) + '\n');
    });
    worker.handled++;
    const report = JSON.parse(line);
    // Graceful fallback if CEL_BIN points to an older cel without --batch support.
    if (report && report.ok === false && Array.isArray(report.diagnostics)
        && report.diagnostics.some(d => d.code === 'E_ARGUMENTS' && String(d.message).includes('--batch'))) {
      batchSupported = false;
      abortWorker();
      return await executeOneShot(job, res);
    }
    releaseWorker(worker);
    send(res, 200, report);
  } catch (err) {
    abortWorker();
    if (stopReason) return send(res, 422, failure(stopReason));
    if (err && err.message === 'OUTPUT_LIMIT') return send(res, 422, failure('Result exceeds the output limit.'));
    throw err;
  } finally {
    clearTimeout(timer);
    res.off('close', abortWorker);
  }
}

async function executeOneShot(job, res) {
  const cwd = await mkdtemp(path.join(tmpdir(), 'cel-website-'));
  try {
    if (res.destroyed) return;
    const command = job.mode === 'program' ? ['run', '-'] : ['eval', '--stdin'];
    const args = [...command, ...playgroundOptions];
    const child = spawn(cel, args, { cwd, env: minimalEnv(), windowsHide: true, stdio: ['pipe', 'pipe', 'ignore'] });
    jobs.add(child);
    let stopReason = '';
    const kill = () => child.kill('SIGKILL');
    const timer = setTimeout(() => { stopReason = 'Time limit exceeded.'; kill(); }, 3500);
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
        child.stdin.on('error', () => {}); // A compile error can close stdin early.
        child.stdin.end(job.source);
      });
      if (stopReason) return send(res, 422, failure(stopReason));
      const report = JSON.parse(Buffer.concat(chunks).toString('utf8'));
      send(res, 200, report);
    } finally {
      clearTimeout(timer);
      res.off('close', kill);
      jobs.delete(child);
    }
  } finally {
    await rm(cwd, { recursive: true, force: true });
  }
}

async function execute(job, res) {
  if (batchSupported) return executeBatch(job, res);
  return executeOneShot(job, res);
}

// A private process adapter lets the Cel HTTP application use the normal CLI stdin/JSON contract.
// A public deployment supplies its own OS-isolated worker at CEL_WEBSITE_RUNNER_URL.
const adapter = http.createServer(async (req, res) => {
  const localHost = '127.0.0.1:' + adapter.address().port;
  if (req.headers.host !== localHost || req.headers.origin || req.headers['sec-fetch-mode']) {
    return send(res, 403, failure('Private runner.'));
  }
  if (req.method !== 'POST' || req.url !== '/run') return send(res, 404, failure('Unknown endpoint.'));
  if (req.headers['content-type']?.split(';')[0] !== 'application/json') {
    return send(res, 415, failure('Expected application/json.'));
  }
  if (active >= maxConcurrent) return send(res, 429, failure('Runner is busy. Try again.'));
  active++;
  try {
    let job;
    try { job = await readJob(req); }
    catch { return send(res, 400, failure('Invalid program or request exceeds the byte limit.')); }
    await execute(job, res);
  } catch {
    send(res, 503, failure('Cel did not return an execution report.'));
  } finally {
    active--;
  }
});
adapter.requestTimeout = 5000;
adapter.headersTimeout = 5000;
adapter.timeout = 6000;

if (!externalRunner && !/^127\.0\.0\.1:\d+$/.test(address)) {
  throw new Error('For a public listener, configure an isolated CEL_WEBSITE_RUNNER_URL.');
}
if (!configured && cel === debugBin) {
  console.warn('Note: using debug cel binary. Build release for faster playground runs: cargo build --release --locked -p cel');
}
if (!externalRunner) {
  workerCwd = await mkdtemp(path.join(tmpdir(), 'cel-website-worker-'));
  if (batchSupported) idleWorkers.push(createBatchWorker());
  await new Promise((resolve, reject) => {
    adapter.once('error', reject);
    adapter.listen(0, '127.0.0.1', resolve);
  });
}
const workerUrl = externalRunner || 'http://127.0.0.1:' + adapter.address().port + '/run';
const siteArgs = [
  'run-project', project, 'main', '--service', '--allow-io',
  '--io-root', path.join(project, 'public'),
  '--allow-env', 'CEL_WEBSITE_ADDRESS',
  '--allow-env', 'CEL_WEBSITE_RUNNER_URL',
  '--allow-env', 'CEL_WEBSITE_TLS_CERT',
  '--allow-env', 'CEL_WEBSITE_TLS_KEY',
  '--allow-env', 'CEL_WEBSITE_HTTP_ADDRESS',
];
const site = spawn(cel, siteArgs, {
  cwd: project, windowsHide: true, stdio: 'inherit',
  env: {
    ...process.env,
    CEL_WEBSITE_ADDRESS: address,
    CEL_WEBSITE_RUNNER_URL: workerUrl,
    CEL_WEBSITE_TLS_CERT: tlsCert,
    CEL_WEBSITE_TLS_KEY: tlsKey,
    CEL_WEBSITE_HTTP_ADDRESS: httpAddress,
  }
});
function shutdown() {
  if (shuttingDown) return;
  shuttingDown = true;
  for (const job of jobs) job.kill('SIGKILL');
  jobs.clear();
  idleWorkers.length = 0;
  site.kill();
  if (adapter.listening) { adapter.close(); adapter.closeAllConnections(); }
  if (workerCwd) rm(workerCwd, { recursive: true, force: true }).catch(() => {});
}
site.on('error', err => {
  console.error('Unable to start Cel. Set CEL_BIN to the executable path.\n' + err.message);
  process.exitCode = 1;
});
site.once('close', code => { shutdown(); process.exitCode ||= code ?? 0; });
process.once('SIGTERM', shutdown);
process.once('SIGINT', shutdown);
const scheme = tlsCert && tlsKey ? 'https://' : 'http://';
console.log('Cel website: ' + scheme + address);
