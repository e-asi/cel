#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const root = __dirname;
const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'cel-upload-'));

try {
  const out = execFileSync(
    cel,
    ['run', path.join(root, 'src', 'upload_service.cer'), '--allow-io', '--io-root', tmpDir, '--', 'artifact.bin'],
    { encoding: 'utf8', timeout: 10000 }
  ).trim();
  if (!out.includes('verified=true')) {
    throw new Error(`unexpected file-upload-starter output: ${out}`);
  }
  console.log(`PASS file-upload-starter verify: real chunked fs write + SHA-256 -> ${out}`);
} finally {
  fs.rmSync(tmpDir, { recursive: true, force: true });
}
