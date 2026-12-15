#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const root = __dirname;
const out = execFileSync(cel, ['run', path.join(root, 'src', 'mmo_zone.cer')], { encoding: 'utf8', timeout: 10000 }).trim();
if (!out.includes('aoi_broadcasts=2')) {
  throw new Error(`unexpected game-mmo-zone output: ${out}`);
}
console.log(`PASS game-mmo-zone verify: ${out}`);
