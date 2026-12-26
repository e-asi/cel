// Launcher for Cel Community Forum (`examples/cel-forum`):
// 1. Starts the isolated `--no-io` loopback sandbox runner pool (unless `CEL_FORUM_RUNNER_URL=disabled`)
// 2. Launches the 100% pure-Cel OTP forum node (`src/main.cer`) with HTTP REST + native WebSocket push + DETS/WAL persistence.
import { spawn } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { debugBin, resolveCelBinary, startRunnerServer } from './runner.mjs';

const project = path.dirname(fileURLToPath(import.meta.url));
const cel = resolveCelBinary();
const httpAddress = process.env.CEL_FORUM_ADDRESS || '127.0.0.1:4820';
const wsAddress = process.env.CEL_FORUM_WS_ADDRESS || '127.0.0.1:4821';
const publicWsUrl = process.env.CEL_FORUM_PUBLIC_WS_URL || (wsAddress === 'disabled' ? '' : `ws://${wsAddress}/ws`);
const dataDir = process.env.CEL_FORUM_DATA_DIR || 'data';
const ioRoot = process.env.CEL_FORUM_IO_ROOT ? path.resolve(process.env.CEL_FORUM_IO_ROOT) : project;
const configuredRunner = (process.env.CEL_FORUM_RUNNER_URL || '').trim();
const runnerDisabled = ['disabled', 'none', 'off'].includes(configuredRunner.toLowerCase());

if (!configuredRunner && !/^127\.0\.0\.1:\d+$/.test(httpAddress)) {
  throw new Error('For a public listener, configure an isolated CEL_FORUM_RUNNER_URL or set CEL_FORUM_RUNNER_URL=disabled.');
}
if (!process.env.CEL_BIN && cel === debugBin) {
  console.warn('Note: using debug cel binary. Build release for faster runs: cargo build --release --locked -p cel');
}

let localRunner = null;
if (!configuredRunner) {
  localRunner = await startRunnerServer({
    cel,
    address: '127.0.0.1:0',
  });
}
const runnerUrl = runnerDisabled ? 'disabled' : (configuredRunner || localRunner.url);

const forumArgs = [
  'run-project', project, 'main', '--service', '--allow-io',
  '--control-handler', '__cel_type_9_forum_sup_8_ForumSup::Boot',
  '--control-handler', '__cel_type_9_forum_sup_8_ForumSup::Shutdown',
  '--control-handler', '__cel_type_13_ledger_server_9_LedgerSup::Boot',
  '--control-handler', '__cel_type_13_ledger_server_9_LedgerSup::Shutdown',
  '--control-handler', '__cel_type_4_main_12_HttpAcceptor::Listen',
  '--control-handler', '__cel_type_10_ws_gateway_8_WsWorker::Listen',
  '--io-root', ioRoot,
  '--allow-env', 'CEL_FORUM_ADDRESS',
  '--allow-env', 'CEL_FORUM_WS_ADDRESS',
  '--allow-env', 'CEL_FORUM_PUBLIC_WS_URL',
  '--allow-env', 'CEL_FORUM_RUNNER_URL',
  '--allow-env', 'CEL_FORUM_DATA_DIR',
];

const forumNode = spawn(cel, forumArgs, {
  cwd: project,
  windowsHide: true,
  stdio: 'inherit',
  env: {
    ...process.env,
    CEL_FORUM_ADDRESS: httpAddress,
    CEL_FORUM_WS_ADDRESS: wsAddress,
    CEL_FORUM_PUBLIC_WS_URL: publicWsUrl,
    CEL_FORUM_RUNNER_URL: runnerUrl,
    CEL_FORUM_DATA_DIR: dataDir,
  },
});

let shuttingDown = false;
function shutdown() {
  if (shuttingDown) return;
  shuttingDown = true;
  forumNode.kill('SIGTERM');
  if (localRunner) void localRunner.close();
}

forumNode.on('error', (err) => {
  console.error('Unable to start Cel Forum node. Set CEL_BIN to the executable path.\n' + err.message);
  process.exitCode = 1;
});
forumNode.once('close', (code) => {
  shutdown();
  process.exitCode ||= code ?? 0;
});
process.once('SIGTERM', shutdown);
process.once('SIGINT', shutdown);

console.log(
  `Cel Forum ready -> http://${httpAddress}`
  + (wsAddress !== 'disabled' ? ` | live WS -> ${publicWsUrl}` : '')
  + (runnerDisabled ? ' | sandbox: disabled' : ` | isolated sandbox -> ${runnerUrl}`),
);
