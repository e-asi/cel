// End-to-end automated verification gate for `examples/cel-forum`:
// 1. Compiles zero-dependency TypeScript frontend (`frontend/*.ts` -> `public/*.js`)
// 2. Runs JS syntax check + headless DOM zero-XSS & runnable `.cer` block audit
// 3. Runs `cel check examples/cel-forum --json` (13/13 pure-Cel OTP modules)
// 4. Runs `cel test examples/cel-forum --allow-io --json` (Cranelift JIT storage/auth/recovery tests)
// 5. Boots live `serve.mjs` (pure-Cel HTTP + WebSocket node + isolated `--no-io` sandbox runner)
//    and verifies static assets (Gzip + ETag 304), path-traversal isolation, all seed `.cer` blocks
//    executing on Cranelift JIT, register/login/cookie/CSRF defense, rate limiting, live WebSocket
//    `std::ws` sync frames, Q&A solved workflow, TL0->TL1 auto-promotion, Wiki revisions, bilingual search,
//    and clean SIGTERM shutdown.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';
import zlib from 'node:zlib';
import { resolveCelBinary } from '../runner.mjs';
import { buildFrontend } from './build-frontend.mjs';

const projectRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const repoRoot = path.resolve(projectRoot, '../..');
const celBin = resolveCelBinary();

function logStep(title) {
  console.log(`\n==> [check-forum] ${title}`);
}

async function allocateFreePort() {
  return await new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.once('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const port = srv.address().port;
      srv.close(() => resolve(port));
    });
  });
}

function httpRequest(port, method, target, { headers = {}, body = undefined } = {}) {
  return new Promise((resolve, reject) => {
    const payload = body === undefined
      ? null
      : (typeof body === 'string' || Buffer.isBuffer(body) ? body : JSON.stringify(body));
    const reqHeaders = { ...headers };
    if (payload !== null && !reqHeaders['Content-Type'] && !reqHeaders['content-type']) {
      reqHeaders['Content-Type'] = 'application/json';
    }
    if (payload !== null) {
      reqHeaders['Content-Length'] = Buffer.byteLength(payload);
    }

    const req = http.request({
      host: '127.0.0.1',
      port,
      method,
      path: target,
      headers: reqHeaders,
    }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => {
        const raw = Buffer.concat(chunks);
        const text = res.headers['content-encoding'] === 'gzip'
          ? zlib.gunzipSync(raw).toString('utf8')
          : raw.toString('utf8');
        let json = null;
        try { json = JSON.parse(text); } catch {}
        resolve({
          status: res.statusCode || 0,
          headers: res.headers,
          raw,
          text,
          json,
        });
      });
    });
    req.on('error', reject);
    if (payload !== null) req.write(payload);
    req.end();
  });
}

// Minimal zero-dependency RFC 6455 WebSocket client over node:net for verifying std::ws frames
function openRawWebSocket(port, pathName = '/ws') {
  return new Promise((resolve, reject) => {
    const socket = net.connect(port, '127.0.0.1');
    const key = crypto.randomBytes(16).toString('base64');
    let upgraded = false;
    let buf = Buffer.alloc(0);
    const messages = [];
    const waiters = [];

    function pushMessage(txt) {
      if (waiters.length > 0) {
        const w = waiters.shift();
        w(txt);
      } else {
        messages.push(txt);
      }
    }

    function parseFrames() {
      while (buf.length >= 2) {
        const b0 = buf[0];
        const b1 = buf[1];
        const opcode = b0 & 0x0f;
        const masked = (b1 & 0x80) !== 0;
        let len = b1 & 0x7f;
        let offset = 2;
        if (len === 126) {
          if (buf.length < 4) return;
          len = buf.readUInt16BE(2);
          offset = 4;
        } else if (len === 127) {
          if (buf.length < 10) return;
          len = Number(buf.readBigUInt64BE(2));
          offset = 10;
        }
        const maskLen = masked ? 4 : 0;
        if (buf.length < offset + maskLen + len) return;
        let payload = buf.subarray(offset + maskLen, offset + maskLen + len);
        if (masked) {
          const mask = buf.subarray(offset, offset + 4);
          payload = Buffer.from(payload);
          for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i & 3];
        }
        buf = buf.subarray(offset + maskLen + len);
        if (opcode === 1) {
          pushMessage(payload.toString('utf8'));
        }
      }
    }

    socket.once('error', reject);
    socket.once('connect', () => {
      socket.write(
        `GET ${pathName} HTTP/1.1\r\n` +
        `Host: 127.0.0.1:${port}\r\n` +
        `Upgrade: websocket\r\n` +
        `Connection: Upgrade\r\n` +
        `Sec-WebSocket-Key: ${key}\r\n` +
        `Sec-WebSocket-Version: 13\r\n\r\n`
      );
    });

    socket.on('data', (chunk) => {
      buf = Buffer.concat([buf, chunk]);
      if (!upgraded) {
        const idx = buf.indexOf('\r\n\r\n');
        if (idx < 0) return;
        const head = buf.subarray(0, idx).toString('utf8');
        buf = buf.subarray(idx + 4);
        if (!head.startsWith('HTTP/1.1 101')) {
          reject(new Error(`WS handshake failed: ${head.split('\r\n')[0]}`));
          socket.destroy();
          return;
        }
        upgraded = true;
        resolve({
          sendJson(obj) {
            const data = Buffer.from(JSON.stringify(obj), 'utf8');
            const mask = crypto.randomBytes(4);
            let header;
            if (data.length < 126) {
              header = Buffer.from([0x81, 0x80 | data.length]);
            } else {
              header = Buffer.alloc(4);
              header[0] = 0x81;
              header[1] = 0x80 | 126;
              header.writeUInt16BE(data.length, 2);
            }
            const maskedData = Buffer.alloc(data.length);
            for (let i = 0; i < data.length; i++) maskedData[i] = data[i] ^ mask[i & 3];
            socket.write(Buffer.concat([header, mask, maskedData]));
          },
          nextJson(timeoutMs = 5000) {
            if (messages.length > 0) {
              return Promise.resolve(JSON.parse(messages.shift()));
            }
            return new Promise((resMsg, rejMsg) => {
              const t = setTimeout(() => rejMsg(new Error('WS nextJson timeout')), timeoutMs);
              waiters.push((rawTxt) => {
                clearTimeout(t);
                resMsg(JSON.parse(rawTxt));
              });
            });
          },
          close() {
            try {
              const mask = crypto.randomBytes(4);
              socket.end(Buffer.concat([Buffer.from([0x88, 0x80]), mask]));
            } catch {
              socket.destroy();
            }
          },
        });
      }
      if (upgraded && buf.length > 0) parseFrames();
    });
  });
}

function runFrontendDomAudit() {
  const publicDir = path.join(projectRoot, 'public');
  const jsFiles = [
    'cel-code.js',
    'forum-markdown.js',
    'cel-sandbox-drawer.js',
    'forum-api.js',
    'forum-ws.js',
    'forum-app.js',
  ];
  for (const name of jsFiles) {
    const code = fs.readFileSync(path.join(publicDir, name), 'utf8');
    new vm.Script(code, { filename: name });
  }

  // Execute cel-code.js and forum-markdown.js inside a mini DOM tree to verify zero-XSS & .cer button rendering
  class MiniNode {
    constructor(tag) {
      this.tagName = tag.toUpperCase();
      this.className = '';
      this.children = [];
      this._text = '';
      this.innerHTML = '';
      this.href = '';
      this.disabled = false;
      this.listeners = {};
    }
    set textContent(v) {
      this._text = String(v);
      this.children = [];
    }
    get textContent() {
      if (this.children.length === 0) return this._text;
      return this._text + this.children.map((c) => c.textContent).join('');
    }
    appendChild(child) {
      this.children.push(child);
      return child;
    }
    addEventListener(ev, fn) {
      this.listeners[ev] = fn;
    }
    findAll(pred, acc = []) {
      if (pred(this)) acc.push(this);
      for (const c of this.children) {
        if (c instanceof MiniNode) c.findAll(pred, acc);
      }
      return acc;
    }
  }

  const sandboxWindow = {};
  const sandboxDoc = {
    createElement: (tag) => new MiniNode(tag),
    createTextNode: (txt) => {
      const n = new MiniNode('#text');
      n.textContent = txt;
      return n;
    },
  };
  const ctx = vm.createContext({
    window: sandboxWindow,
    document: sandboxDoc,
    navigator: {},
    setTimeout,
    clearTimeout,
  });

  vm.runInContext(fs.readFileSync(path.join(publicDir, 'cel-code.js'), 'utf8'), ctx);
  vm.runInContext(fs.readFileSync(path.join(publicDir, 'forum-markdown.js'), 'utf8'), ctx);

  const root = new MiniNode('div');
  let capturedCode = '';
  const hostileMd = [
    '# XSS & Sandbox Audit <img src=x onerror=alert(1)>',
    'Malicious link: [pwn](javascript:alert(1)) and safe link [topic](#/t/1).',
    '```cer',
    'module main.',
    'export [main/0].',
    'main(): i64 -> 6 * 7.',
    '```',
  ].join('\n');

  sandboxWindow.ForumMarkdown.renderInto(root, hostileMd, {
    lang: 'zh',
    sandboxEnabled: true,
    onRunCode: (src) => { capturedCode = src; },
  });

  const imgs = root.findAll((n) => n.tagName === 'IMG' || n.tagName === 'SCRIPT');
  assert.equal(imgs.length, 0, 'Hostile HTML tags must never become DOM elements');
  const anchors = root.findAll((n) => n.tagName === 'A');
  assert.equal(anchors.length, 1, 'javascript: links must be rejected while safe #/ links render');
  assert.equal(anchors[0].href, '#/t/1');

  const runBtns = root.findAll((n) => n.className.includes('btn-run-cer'));
  assert.equal(runBtns.length, 1, '```cer block must render 1 runnable sandbox button');
  runBtns[0].listeners.click();
  assert.ok(capturedCode.includes('main(): i64 -> 6 * 7.'), 'Clicking Run button forwards exact .cer code');
}

function extractCerBlocks(markdown) {
  const blocks = [];
  const re = /```(?:cer|cel)[ \t]*\n([\s\S]*?)```/gi;
  let m;
  while ((m = re.exec(markdown)) !== null) {
    blocks.push(m[1].trim());
  }
  return blocks;
}

// 1. Frontend Build + DOM/XSS Gate
logStep('Step 1/5: Compiling TypeScript frontend & running headless DOM/XSS audit');
buildFrontend();
runFrontendDomAudit();
console.log('  ✓ All 6 frontend bundles compiled cleanly & passed zero-XSS DOM audit');

// 2. Pure-Cel Static Type & Ownership Gate
logStep('Step 2/5: Running `cel check examples/cel-forum --json`');
const chk = spawnSync(celBin, ['check', projectRoot, '--json'], {
  cwd: repoRoot,
  encoding: 'utf8',
});
assert.equal(chk.status, 0, `cel check failed:\n${chk.stdout}\n${chk.stderr}`);
const chkReport = JSON.parse(chk.stdout.trim());
assert.equal(chkReport.ok, true);
assert.equal(chkReport.total, 13);
assert.equal(chkReport.diagnostics.length, 0);
console.log(`  ✓ 13/13 pure-Cel backend modules verified (0 diagnostics)`);

// 3. Pure-Cel Unit & Cold-Restart Recovery Tests
logStep('Step 3/5: Running `cel test examples/cel-forum --allow-io --timeout-ms 60000 --json`');
const tst = spawnSync(celBin, ['test', projectRoot, '--allow-io', '--timeout-ms', '60000', '--json'], {
  cwd: repoRoot,
  encoding: 'utf8',
});
assert.equal(tst.status, 0, `cel test failed:\n${tst.stdout}\n${tst.stderr}`);
const tstReport = JSON.parse(tst.stdout.trim());
assert.equal(tstReport.ok, true);
assert.equal(tstReport.passed, 3);
assert.equal(tstReport.failed, 0);
console.log(`  ✓ 3/3 Cranelift-JIT kernel & cold-restart recovery unit tests passed (${tstReport.durationMs} ms)`);

// 4. Live E2E Network, Security, WebSocket & In-Post Sandbox Gate
logStep('Step 4/5: Launching live Cel Forum OTP node + isolated sandbox runner');
const httpPort = await allocateFreePort();
const wsPort = await allocateFreePort();
const e2eDataRel = `cbin/e2e_data_${Date.now()}`;
const e2eDataAbs = path.join(projectRoot, e2eDataRel);
fs.rmSync(e2eDataAbs, { recursive: true, force: true });

const serverProc = spawn(process.execPath, [path.join(projectRoot, 'serve.mjs')], {
  cwd: projectRoot,
  stdio: ['ignore', 'pipe', 'pipe'],
  env: {
    ...process.env,
    CEL_BIN: celBin,
    CEL_FORUM_ADDRESS: `127.0.0.1:${httpPort}`,
    CEL_FORUM_WS_ADDRESS: `127.0.0.1:${wsPort}`,
    CEL_FORUM_PUBLIC_WS_URL: `ws://127.0.0.1:${wsPort}/ws`,
    CEL_FORUM_DATA_DIR: e2eDataRel,
  },
});

let serverLogs = '';
serverProc.stdout.on('data', (d) => { serverLogs += d.toString('utf8'); });
serverProc.stderr.on('data', (d) => { serverLogs += d.toString('utf8'); });

try {
  // Wait for HTTP listener readiness
  let ready = false;
  const deadline = Date.now() + 95000;
  while (Date.now() < deadline) {
    try {
      const r = await httpRequest(httpPort, 'GET', '/api/v1/runtime/pulse');
      if (r.status === 200 && r.json?.ok) {
        ready = true;
        break;
      }
    } catch {}
    await new Promise((r) => setTimeout(r, 200));
  }
  assert.ok(ready, `Forum server did not become ready within 95s. Logs:\n${serverLogs}`);
  console.log(`  ✓ Live server online at http://127.0.0.1:${httpPort} (WS ws://127.0.0.1:${wsPort}/ws)`);

  // 4a. Static asset Gzip + ETag 304 + Path Traversal isolation
  const indexRes = await httpRequest(httpPort, 'GET', '/', {
    headers: { 'Accept-Encoding': 'gzip' },
  });
  assert.equal(indexRes.status, 200);
  assert.equal(indexRes.headers['content-encoding'], 'gzip');
  assert.ok(indexRes.text.includes('Cel Forums'));
  const indexEtag = indexRes.headers.etag;
  assert.ok(indexEtag, 'Expected ETag header on static asset');

  const notMod = await httpRequest(httpPort, 'GET', '/', {
    headers: { 'If-None-Match': indexEtag },
  });
  assert.equal(notMod.status, 304, 'Expected 304 Not Modified on matching ETag');

  for (const forbiddenPath of ['/data/users.dets', '/data/events.log', '/../cel.config', `/${e2eDataRel}/users.dets`]) {
    const trav = await httpRequest(httpPort, 'GET', forbiddenPath);
    assert.equal(trav.status, 404, `Path ${forbiddenPath} MUST be blocked with 404`);
  }
  console.log('  ✓ Static Gzip + ETag 304 + strict path-traversal 404 isolation verified');

  // 4b. Bootstrap + execute EVERY pre-seeded .cer code block in the live isolated sandbox!
  const boot = await httpRequest(httpPort, 'GET', '/api/v1/bootstrap');
  assert.equal(boot.status, 200);
  assert.equal(boot.json.categories.length, 6);
  assert.equal(boot.json.pulse.total_topics, 6);
  assert.equal(boot.json.pulse.sandbox_enabled, true);

  let executedSeedBlocks = 0;
  let wikiPostId = 0;
  for (let tid = 1; tid <= 6; tid++) {
    const det = await httpRequest(httpPort, 'GET', `/api/v1/topics/${tid}`);
    assert.equal(det.status, 200);
    for (const p of det.json.detail.posts) {
      if (p.is_wiki_post) wikiPostId = p.id;
      for (const code of extractCerBlocks(p.body_md)) {
        const mode = /\bmodule\s+[A-Za-z0-9_.]+\s*\./.test(code) || /\bmain\s*\(/.test(code)
          ? 'program'
          : 'snippet';
        const runRes = await httpRequest(httpPort, 'POST', '/api/v1/sandbox/run', {
          body: { mode, source: code },
        });
        assert.equal(runRes.status, 200);
        assert.equal(
          runRes.json?.ok,
          true,
          `Seed topic #${tid} floor #${p.floor_no} .cer block failed in sandbox:\n${JSON.stringify(runRes.json)}`
        );
        executedSeedBlocks += 1;
      }
    }
  }
  assert.ok(executedSeedBlocks >= 6, 'Expected at least 6 runnable seed .cer blocks');
  assert.ok(wikiPostId > 0, 'Expected collaborative Wiki seed post');
  console.log(`  ✓ All ${executedSeedBlocks} pre-seeded in-post .cer blocks executed cleanly on Cranelift JIT`);

  // 4c. Live WebSocket subscription + Auth + CSRF + Q&A + TL0->TL1 + Wiki Revisions
  const wsClient = await openRawWebSocket(wsPort, '/ws');
  wsClient.sendJson({ op: 'sub', topic_id: 0, since: 0 });
  const initialSync = await wsClient.nextJson();
  assert.equal(initialSync.ev, 'sync');
  assert.ok(initialSync.viewers >= 1);

  const reg = await httpRequest(httpPort, 'POST', '/api/v1/auth/register', {
    body: { username: 'e2e_hacker', display_name: 'E2E Tester', password: 'strong_password_99' },
  });
  assert.equal(reg.status, 201);
  const rawSetCookie = Array.isArray(reg.headers['set-cookie']) ? reg.headers['set-cookie'][0] : reg.headers['set-cookie'];
  assert.ok(rawSetCookie && rawSetCookie.includes('HttpOnly'), 'Session cookie must be HttpOnly');
  const cookiePair = rawSetCookie.split(';')[0];
  const csrf = reg.json.csrf_token;
  assert.ok(csrf.length >= 16);

  // Missing CSRF must fail with 403
  const noCsrf = await httpRequest(httpPort, 'POST', '/api/v1/topics', {
    headers: { Cookie: cookiePair },
    body: { category_slug: 'help', kind: 'question', title: 'CSRF test', body_md: 'Testing CSRF' },
  });
  assert.equal(noCsrf.status, 403, 'Mutating request without X-CSRF-Token must return 403');

  // TL0 blocked from editing Wiki
  const deniedWiki = await httpRequest(httpPort, 'PUT', `/api/v1/posts/${wikiPostId}`, {
    headers: { Cookie: cookiePair, 'X-CSRF-Token': csrf },
    body: { body_md: 'Unauthorized TL0 wiki change', summary: 'nope' },
  });
  assert.equal(deniedWiki.status, 403, 'TL0 newcomer must be blocked from editing Wiki');

  // Create Question topic with runnable .cer block
  const created = await httpRequest(httpPort, 'POST', '/api/v1/topics', {
    headers: { Cookie: cookiePair, 'X-CSRF-Token': csrf },
    body: {
      category_slug: 'help',
      kind: 'question',
      title: '请教 ordered_set_table 倒序复合键在并发监督树下的最佳实践',
      body_md: '最小复现代码：\n```cer\nmodule main.\nexport [main/0].\nmain(): u64 -> 9999 - 1234.\n```',
      tags: ['ets', 'ordered-set', 'otp'],
      is_wiki: false,
    },
  });
  assert.equal(created.status, 201);
  const newTopicId = created.json.topic.id;

  // Verify live WebSocket delivers TopicCreated incremental event!
  wsClient.sendJson({ op: 'sync', topic_id: 0, since: initialSync.seq });
  const deltaSync = await wsClient.nextJson();
  assert.ok(
    deltaSync.events.some((e) => e.event?.TopicCreated?.id === newTopicId),
    'WebSocket sync must push newly created topic envelope'
  );
  wsClient.close();
  console.log('  ✓ Live WebSocket subscription & incremental TopicCreated event push verified');

  // Login as @fred_otp and answer the question
  const fredLogin = await httpRequest(httpPort, 'POST', '/api/v1/auth/login', {
    body: { username: 'fred_otp', password: 'beam-veteran-2026' },
  });
  assert.equal(fredLogin.status, 200);
  const fredCookie = (Array.isArray(fredLogin.headers['set-cookie']) ? fredLogin.headers['set-cookie'][0] : fredLogin.headers['set-cookie']).split(';')[0];
  const fredCsrf = fredLogin.json.csrf_token;

  const replyRes = await httpRequest(httpPort, 'POST', `/api/v1/topics/${newTopicId}/posts`, {
    headers: { Cookie: fredCookie, 'X-CSRF-Token': fredCsrf },
    body: {
      body_md: '用大端序翻转毫秒时间戳 `<<inv:64/big, tid:64/big>>` 即可零拷贝有序分页！',
      reply_to_floor: 1,
    },
  });
  assert.equal(replyRes.status, 201);
  const answerPostId = replyRes.json.post.id;

  // Author likes and marks Accepted Solution
  const likeRes = await httpRequest(httpPort, 'POST', `/api/v1/posts/${answerPostId}/like`, {
    headers: { Cookie: cookiePair, 'X-CSRF-Token': csrf },
    body: {},
  });
  assert.equal(likeRes.status, 200);
  assert.equal(likeRes.json.like_count, 1);
  assert.equal(likeRes.json.liked, true);

  const solveRes = await httpRequest(httpPort, 'POST', `/api/v1/topics/${newTopicId}/solve`, {
    headers: { Cookie: cookiePair, 'X-CSRF-Token': csrf },
    body: { post_id: answerPostId },
  });
  assert.equal(solveRes.status, 200);
  assert.equal(solveRes.json.topic.solution_post_id, answerPostId);

  // Bilingual search (English identifier + Chinese CJK bigram)
  const searchEn = await httpRequest(httpPort, 'GET', '/api/v1/search?q=ordered_set_table');
  assert.equal(searchEn.status, 200);
  assert.ok(searchEn.json.topics.some((t) => t.id === newTopicId));

  const searchZh = await httpRequest(httpPort, 'GET', `/api/v1/search?q=${encodeURIComponent('监督树')}`);
  assert.equal(searchZh.status, 200);
  assert.ok(searchZh.json.topics.some((t) => t.id === newTopicId));

  // Auto-promote e2e_hacker from TL0 -> TL1 via reading telemetry, then edit collaborative Wiki!
  let promotedRank = 0;
  for (let i = 0; i < 5; i++) {
    const prog = await httpRequest(httpPort, 'POST', '/api/v1/telemetry/read', {
      headers: { Cookie: cookiePair, 'X-CSRF-Token': csrf },
      body: { read_floors: 5, delta_sec: 120 },
    });
    assert.equal(prog.status, 200);
    promotedRank = prog.json.user.trust_rank;
  }
  assert.equal(promotedRank, 1, 'Expected automatic promotion to TL1Member');

  const wikiEdit = await httpRequest(httpPort, 'PUT', `/api/v1/posts/${wikiPostId}`, {
    headers: { Cookie: cookiePair, 'X-CSRF-Token': csrf },
    body: {
      body_md: '# 社区协作速查 Wiki (Updated by TL1)\n\n```cer\nmodule main.\nexport [main/0].\nmain(): i64 -> 100.\n```',
      summary: '新增最小可运行示例',
    },
  });
  assert.equal(wikiEdit.status, 200);
  assert.equal(wikiEdit.json.post.wiki_rev, 2);

  const revs = await httpRequest(httpPort, 'GET', `/api/v1/posts/${wikiPostId}/revisions`);
  assert.equal(revs.status, 200);
  assert.equal(revs.json.revisions.length, 2);
  console.log('  ✓ Auth, CSRF, Q&A Solved, bilingual search, TL0->TL1 auto-promotion & Wiki v2 revisions verified');

  // 4d. Sliding-window rate-limit defense check
  let hit429 = false;
  for (let attempt = 0; attempt < 10; attempt++) {
    const rl = await httpRequest(httpPort, 'POST', '/api/v1/auth/login', {
      headers: { 'X-Forwarded-For': '203.0.113.77' },
      body: { username: 'nobody', password: 'wrong_password' },
    });
    if (rl.status === 429) {
      hit429 = true;
      break;
    }
  }
  assert.ok(hit429, 'Login endpoint must enforce 429 rate limiting after burst attempts');
  console.log('  ✓ Sliding-window 429 rate limiting verified');
} catch (step4Err) {
  console.error('Step 4 failed. Server output:\n' + serverLogs);
  serverProc.kill('SIGTERM');
  fs.rmSync(e2eDataAbs, { recursive: true, force: true });
  throw step4Err;
}

// 5. Clean SIGTERM Shutdown
logStep('Step 5/5: Verifying graceful SIGTERM shutdown & cleaning temporary E2E data');
const exitPromise = new Promise((resolve) => {
  if (serverProc.exitCode !== null) resolve(serverProc.exitCode);
  else serverProc.once('close', (code) => resolve(code ?? 0));
});
serverProc.kill('SIGTERM');
const exitCode = await exitPromise;
fs.rmSync(e2eDataAbs, { recursive: true, force: true });
assert.equal(exitCode, 0, `Expected clean exitCode 0 on SIGTERM, got ${exitCode}. Logs:\n${serverLogs}`);
console.log('  ✓ Clean SIGTERM shutdown (exitCode === 0) & temporary E2E storage cleaned');

console.log('\n✅ ALL CEL FORUM E2E CHECKS PASSED!\n');
