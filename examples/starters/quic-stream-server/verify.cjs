#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const root = __dirname;
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'cel-quic-'));

try {
  execFileSync('bash', [path.join(root, 'gen-cert.sh'), tmpDir], { stdio: 'pipe' });
  const out = execFileSync(
    cel,
    ['run', path.join(root, 'src', 'quic_server.cer'), '--allow-io', '--io-root', tmpDir, '--', 'ca.pem', 'cert.pem', 'key.pem'],
    { encoding: 'utf8', timeout: 15000 }
  ).trim();
  if (!out.includes('status=200,body=quic-ack:ping-quic')) {
    throw new Error(`unexpected QUIC loopback output: ${out}`);
  }
  console.log(`PASS quic-stream-server verify: real HTTP/3 over QUIC + CA/leaf TLS -> ${out}`);
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
