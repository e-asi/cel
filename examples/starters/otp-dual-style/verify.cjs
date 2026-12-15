#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const root = __dirname;
const out = execFileSync(cel, ['run', path.join(root, 'src', 'dual_style.cer')], { encoding: 'utf8', timeout: 10000 }).trim();
if (!out.includes('erlang_style=21,rust_style=21')) {
  throw new Error(`unexpected otp-dual-style output: ${out}`);
}
console.log(`PASS otp-dual-style verify: ${out}`);
