// Local launcher & website node supervisor.
// For isolated multi-node deployments, run `CEL_WEBSITE_RUNNER_URL=disabled node serve.mjs` on the website node
// and `node runner.mjs` on a separate sandboxed runner node.
import { spawn } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { debugBin, resolveCelBinary, startRunnerServer } from './runner.mjs';

const project = path.dirname(fileURLToPath(import.meta.url));
const cel = resolveCelBinary();
const address = process.env.CEL_WEBSITE_ADDRESS || '127.0.0.1:4816';
const configuredRunner = (process.env.CEL_WEBSITE_RUNNER_URL || '').trim();
const runnerDisabled = ['disabled', 'none', 'off'].includes(configuredRunner.toLowerCase());
const tlsCert = process.env.CEL_WEBSITE_TLS_CERT || '';
const tlsKey = process.env.CEL_WEBSITE_TLS_KEY || '';
const httpAddress = process.env.CEL_WEBSITE_HTTP_ADDRESS || '';

if (!configuredRunner && !/^127\.0\.0\.1:\d+$/.test(address)) {
  throw new Error('For a public listener, configure an isolated CEL_WEBSITE_RUNNER_URL (or set CEL_WEBSITE_RUNNER_URL=disabled when browsers connect directly to a separate runner node).');
}
if (!process.env.CEL_BIN && cel === debugBin) {
  console.warn('Note: using debug cel binary. Build release for faster runs: cargo build --release --locked -p cel');
}

let localRunner = null;
if (!configuredRunner) {
  localRunner = await startRunnerServer({
    cel,
    address: '127.0.0.1:0',
    privateLoopbackOnly: true,
  });
}
const workerUrl = runnerDisabled ? 'disabled' : (configuredRunner || localRunner.url);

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
  cwd: project,
  windowsHide: true,
  stdio: 'inherit',
  env: {
    ...process.env,
    CEL_WEBSITE_ADDRESS: address,
    CEL_WEBSITE_RUNNER_URL: workerUrl,
    CEL_WEBSITE_TLS_CERT: tlsCert,
    CEL_WEBSITE_TLS_KEY: tlsKey,
    CEL_WEBSITE_HTTP_ADDRESS: httpAddress,
  },
});

let shuttingDown = false;
function shutdown() {
  if (shuttingDown) return;
  shuttingDown = true;
  site.kill();
  if (localRunner) void localRunner.close();
}

site.on('error', err => {
  console.error('Unable to start Cel. Set CEL_BIN to the executable path.\n' + err.message);
  process.exitCode = 1;
});
site.once('close', code => { shutdown(); process.exitCode ||= code ?? 0; });
process.once('SIGTERM', shutdown);
process.once('SIGINT', shutdown);
const scheme = tlsCert && tlsKey ? 'https://' : 'http://';
console.log('Cel website: ' + scheme + address + (runnerDisabled ? ' (static-only mode; inline runner proxy disabled)' : ''));
