#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const out = execFileSync(cel, ['run', path.join(__dirname, 'src', 'cache_service.cer')], { encoding: 'utf8', timeout: 10000 }).trim();
if (out !== '{"variant":"Ok","value":["premium","1","1"]}') throw new Error(`unexpected output: ${out}`);
console.log(`PASS cache-and-ratelimiter verify: ${out}`);
