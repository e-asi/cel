#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const out = execFileSync(cel, ['run', path.join(__dirname, 'src', 'counter_app.cer')], { encoding: 'utf8', timeout: 10000 }).trim();
if (out !== '42') throw new Error(`expected 42, got ${out}`);
console.log(`PASS actor-supervisor verify: ${out}`);
