#!/usr/bin/env node
'use strict';
const { execFileSync } = require('child_process');
const path = require('path');

const cel = process.argv.includes('--cel') ? process.argv[process.argv.indexOf('--cel') + 1] : 'cel';
const root = __dirname;
const out = execFileSync(cel, ['run', path.join(root, 'src', 'cluster_node.cer')], { encoding: 'utf8', timeout: 10000 }).trim();
if (!out.includes('hmac=true,leader=node-b@127.0.0.1:9102,failovers=1')) {
  throw new Error(`unexpected distributed-cluster-starter output: ${out}`);
}
console.log(`PASS distributed-cluster-starter verify: ${out}`);
