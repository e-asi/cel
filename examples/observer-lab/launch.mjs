import { spawn, execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import { copyFile, cp, mkdir, mkdtemp, rm } from 'node:fs/promises';
import { createServer } from 'node:net';
import { availableParallelism } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';
import { fileURLToPath, pathToFileURL } from 'node:url';

const example = dirname(fileURLToPath(import.meta.url));
const repo = resolve(example, '../..');
const executable = process.platform === 'win32' ? 'cel.exe' : 'cel';
const debugCel = join(repo, 'target', 'debug', executable);
const observerUrl = /http:\/\/127\.0\.0\.1:\d+\/#[a-f0-9]+/i;
// The service allowlist resolves the linked names of project Actors.
function handlers(module, actor, ...names) {
  const linked = [...module.split('.'), actor].map(part => part.length + '_' + part).join('_');
  return names.map(name => '__cel_type_' + linked + '::' + name);
}
const controls = [
  ...handlers('lab.actors', 'IdlePool', 'Resize'),
  ...handlers('lab.actors', 'DemoSupervisor', 'Init', 'CrashWorker'),
  ...handlers('lab.actors', 'LoadDriver', 'Run'),
  ...handlers('lab.network', 'TcpReader', 'Start'),
  ...handlers('lab.network', 'SampleNetwork', 'Init', 'Resize'),
  ...handlers('lab.tables', 'SampleTables', 'Resize'),
  ...handlers('main', 'ObserverLab', 'Init', 'Load', 'Queue', 'Burst', 'Crash', 'Sockets', 'Actors', 'Rows'),
  ...handlers('main', 'Console', 'Start', 'TcpEvent')
];
export const profiles = {
  reset: { actors: 64, rows: 192, sockets: 8 },
  stress: { actors: 2000, rows: 100000, sockets: 64 },
  max: { actors: 10000, rows: 1000000, sockets: 256 }
};

export async function scaleLab(lab, profile) {
  const results = [];
  for (const [op, count] of Object.entries(profiles[profile])) {
    try {
      results.push(await lab.command(op, { count }));
    } catch (error) {
      throw Error(op + ' ' + count + ': ' + error.message, { cause: error });
    }
  }
  return results.join(' · ');
}

function readFrames(socket) {
  const stream = socket[Symbol.asyncIterator]();
  let buffered = Buffer.alloc(0);
  return async () => {
    while (true) {
      if (buffered.length >= 4) {
        const size = buffered.readUInt32BE();
        if (size > 8192) throw Error('验收控制帧过长');
        if (buffered.length >= 4 + size) {
          const frame = buffered.toString('utf8', 4, 4 + size);
          buffered = buffered.subarray(4 + size);
          return frame;
        }
      }
      const { value, done } = await stream.next();
      if (done) throw Error('验收 VM 已断开');
      buffered = Buffer.concat([buffered, value]);
    }
  };
}

function writeFrame(socket, message) {
  const bytes = Buffer.from(message);
  const header = Buffer.alloc(4);
  header.writeUInt32BE(bytes.length);
  socket.write(Buffer.concat([header, bytes]));
}

export async function startLab(cel = debugCel) {
  const scratch = join(repo, 'target', 'tmp');
  await mkdir(scratch, { recursive: true });
  const work = await mkdtemp(join(scratch, 'observer-lab-'));
  const project = join(work, 'app');
  const bundle = join(work, 'lab.cpl');
  const nonce = randomBytes(24).toString('hex');
  const server = createServer();
  const connections = new Set();
  let child, socket, done, closing;
  function close() { return closing ??= shutdown(); }
  async function shutdown() {
    socket?.end();
    for (const pending of connections) if (pending !== socket) pending.destroy();
    server.close();
    if (done && await Promise.race([done.then(() => true, () => true), sleep(5000, false, { ref: false })]) === false) {
      socket?.destroy();
      child.kill();
      await done.catch(() => {});
    }
    if (dirname(work) === scratch) await rm(work, { recursive: true, force: true, maxRetries: 8, retryDelay: 100 });
  }

  try {
    await mkdir(project);
    await Promise.all([
      copyFile(join(example, 'cel.config'), join(project, 'cel.config')),
      cp(join(example, 'src'), join(project, 'src'), { recursive: true })
    ]);
    execFileSync(cel, ['pack', project, '--out', bundle], { cwd: work, windowsHide: true, stdio: ['ignore', 'ignore', 'inherit'] });
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    const endpoint = '127.0.0.1:' + server.address().port;
    const connection = new Promise(resolveConnection => {
      server.on('connection', peer => {
        connections.add(peer);
        peer.once('close', () => connections.delete(peer));
        const read = readFrames(peer);
        read().then(hello => {
          if (hello !== nonce || socket) { peer.destroy(); return; }
          socket = peer;
          server.close();
          resolveConnection(read);
        }, () => peer.destroy());
      });
    });
    child = spawn(cel, ['run', bundle, '--allow-io', '--service', '--observer', '127.0.0.1:0',
      '--schedulers', String(availableParallelism()), '--max-actors', '12000', '--request-timeout-ms', '120000',
      ...controls.flatMap(selector => ['--control-handler', selector]),
      '--', endpoint, nonce
    ], { cwd: work, windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] });
    done = new Promise((resolveDone, reject) => {
      child.once('error', reject);
      child.once('close', (code, signal) => resolveDone({ code, signal }));
    });
    let logs = '';
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', chunk => { logs = (logs + chunk).slice(-12000); });
    const url = new Promise(resolveUrl => {
      const lines = createInterface({ input: child.stderr });
      lines.on('line', line => {
        const found = line.match(observerUrl);
        if (found) resolveUrl(found[0]);
        else logs = (logs + '\n' + line).slice(-12000);
      });
    });
    const [read, observer] = await Promise.race([
      Promise.all([connection, url]),
      done.then(({ code, signal }) => { throw Error('验收 VM 启动失败 (' + (signal || code) + ')\n' + logs); }),
      sleep(90000, undefined, { ref: false }).then(() => { throw Error('验收 VM 启动超时\n' + logs); })
    ]);
    let pending = Promise.resolve();
    return {
      url: observer, close, done,
      diagnostics: () => logs.replaceAll(nonce, '…').trim(),
      command(op, fields = {}) {
        const task = pending.then(async () => {
          writeFrame(socket, JSON.stringify({ ...fields, op }));
          const result = await read();
          if (result.startsWith('+')) return result.slice(1);
          throw Error(result.startsWith('-') ? result.slice(1) : '无效的验收 VM 回应');
        });
        pending = task.catch(() => {});
        return task;
      }
    };
  } catch (error) {
    await close();
    throw error;
  }
}

const commands = [
  'status               查看默认 Actor ID、规模和网络资源',
  'actors N             将空闲 Actor 调整到 N（0–10000）',
  'rows N               将 obs_sessions 调整到 N 行（0–1000000）',
  'sockets N            将空闲 TCP 对调整到 N（0–256）',
  'queue MS N           挂起 Actor MS 毫秒，留下 N 条真实邮箱消息（默认 8000 120）',
  'burst N              向另一个 Actor 发送 N 条消息（默认 100）',
  'crash                触发受监督 Worker 失败，打印重启前后的 Actor ID',
  'pulse                发送一次 TCP 数据',
  'load on|off          启停持续的 Actor 和 TCP 流量',
  'stress               扩大到 2000 个空闲 Actor、100000 行、64 对 TCP',
  'max                  扩大到 10000 个空闲 Actor、1000000 行、256 对 TCP',
  'reset                将规模恢复为 64 个空闲 Actor、192 行、8 对 TCP',
  'url                  再次显示 Observer 地址',
  'help / quit          显示命令或退出'
];

function integer(raw, min, max) {
  if (!/^\d+$/.test(raw ?? '') || Number(raw) < min || Number(raw) > max) {
    throw Error('请输入 ' + min + ' 到 ' + max + ' 的整数');
  }
  return Number(raw);
}

async function execute(lab, line) {
  const [op, a, b] = line.trim().split(/\s+/);
  switch (op) {
    case '': return;
    case 'help': console.log(commands.join('\n')); return;
    case 'url': console.log(lab.url); return;
    case 'status': case 'crash': case 'pulse': return lab.command(op);
    case 'actors': case 'rows': case 'sockets': case 'burst': {
      const max = { actors: 10000, rows: 1000000, sockets: 256, burst: 20000 }[op];
      return lab.command(op, { count: integer(a ?? (op === 'burst' ? '100' : undefined), op === 'burst' ? 1 : 0, max) });
    }
    case 'queue': return lab.command(op, { ms: integer(a ?? '8000', 1000, 15000), count: integer(b ?? '120', 0, 2048) });
    case 'load':
      if (a !== 'on' && a !== 'off') throw Error('用法为 load on 或 load off');
      return lab.command('load_' + a);
    case 'reset': case 'stress': case 'max': return scaleLab(lab, op);
    default: throw Error('未知命令。输入 help 查看用法。');
  }
}

async function main() {
  const args = process.argv.slice(2);
  if (args.includes('--help')) {
    console.log('node examples/observer-lab/launch.mjs [--cel PATH] [--stress | --max]\n\n' + commands.join('\n'));
    return;
  }
  let cel = debugCel, build = true, profile;
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--cel' && args[i + 1]) { cel = resolve(args[++i]); build = false; }
    else if (!profile && (args[i] === '--stress' || args[i] === '--max')) profile = args[i].slice(2);
    else throw Error('未知启动参数 ' + args[i] + '，可用 --help 查看用法');
  }
  if (build) execFileSync('cargo', ['build', '--locked', '-p', 'cel'], { cwd: repo, stdio: 'inherit' });
  const lab = await startLab(cel);
  const terminal = Boolean(process.stdin.isTTY);
  let input, ended = false, interrupted = false;
  const onInterrupt = () => {
    interrupted = true;
    input?.close();
    void lab.close().catch(() => {});
  };
  process.on('SIGINT', onInterrupt);
  try {
    console.log('Observer 地址\n' + lab.url);
    console.log(await lab.command('status'));
    if (profile) console.log(await scaleLab(lab, profile));
    console.log('用浏览器打开上方地址。输入 help 查看命令。');
    input = createInterface({ input: process.stdin, output: process.stdout, terminal, prompt: 'observer> ' });
    input.on('SIGINT', onInterrupt);
    input.once('close', () => { ended = true; });
    lab.done.then(() => input.close(), () => input.close());
    if (terminal) input.prompt();
    for await (const line of input) {
      if (/^(?:quit|exit)$/i.test(line.trim())) break;
      try {
        const output = await execute(lab, line);
        if (output) console.log(output);
      } catch (error) {
        if (!interrupted) console.error(error.message);
      }
      if (terminal && !ended) input.prompt();
    }
  } catch (error) {
    await lab.close();
    if (!interrupted) throw Error(error.message + '\n' + lab.diagnostics());
  } finally {
    process.off('SIGINT', onInterrupt);
    input?.close();
    await lab.close();
  }
  if (interrupted) { process.exitCode = 130; return; }
  const status = await lab.done;
  if (status.code !== 0) throw Error('验收 VM 退出 (' + (status.signal || status.code) + ')\n' + lab.diagnostics());
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch(error => { console.error(error.message); process.exitCode = 1; });
}
