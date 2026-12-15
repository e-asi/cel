#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const out = execFileSync(cel, ['run', path.join(__dirname, 'src', 'app_config.cer')], { encoding: 'utf8', timeout: 10000 }).trim();
if (out !== '{"variant":"Ok","value":["prod","8443",true]}') throw new Error(`unexpected output: ${out}`);
console.log(`PASS server-config-patterns verify: ${out}`);
