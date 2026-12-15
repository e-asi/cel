#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const celAbs = path.resolve(cel);
const root = __dirname;
const out = execFileSync(
  celAbs,
  ['run', path.join(root, 'src', 'watch_rebuild.cer'), '--allow-port', celAbs, '--', celAbs, path.join(root, 'src')],
  { encoding: 'utf8', timeout: 10000 }
).trim();
if (!out.includes('"variant":"Ok"') || !out.includes('ready')) {
  throw new Error(`unexpected port-watch-rebuild output: ${out}`);
}
console.log(`PASS port-watch-rebuild verify: real std/port cel watch --once --json -> ${out.slice(0, 120)}`);
