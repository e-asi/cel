#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const root = __dirname;
const out = execFileSync(cel, ['run', path.join(root, 'src', 'rolling_upgrade.cer')], { encoding: 'utf8', timeout: 10000 }).trim();
if (!out.includes('v2_counter=50,v2_ver=2,rb_counter=40,rb_ver=1')) {
  throw new Error(`unexpected rolling-upgrade-starter output: ${out}`);
}
console.log(`PASS rolling-upgrade-starter verify: ${out}`);
