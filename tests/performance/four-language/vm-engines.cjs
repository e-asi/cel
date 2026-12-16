'use strict';

const { spawnSync } = require('node:child_process');
const { writeFileSync } = require('node:fs');
const path = require('node:path');
const { micro, mix } = require('./workloads.cjs');

const directory = process.argv[2];
if (!directory) throw new Error('usage: node vm-engines.cjs FOUR_LANGUAGE_OUTPUT');
const output = path.resolve(directory);
const worker = path.join(output, 'cel-vm-worker' + (process.platform === 'win32' ? '.exe' : ''));
const modes = ['mir', 'bytecode', 'bytecode_stack', 'erlang'];
const cases = [
    ['integer_branch', 8192, 16],
    ['float_accumulate', 8192, 16],
    ['recursion', 262144, 2],
    ['alloc_churn', 65536, 2],
];
const seed = 37;
const warmup = 2;
const samples = 5;
const rounds = 4;
const raw = ['case,mode,round,trial,warmup,us_per_call,digest,atp,logical_peak_bytes'];
const summary = ['case,size,mir_us,bytecode_us,bytecode_stack_us,erlang_us,bytecode_speedup,stack_speedup,total_speedup'];

function measure(mode, name, size, batch) {
    const workload = [name, size, seed, batch, warmup, samples];
    const erl = mode === 'erlang';
    const args = erl
        ? ['-noshell', '+S', '1:1', '-pa', output, '-s', 'four_bench', 'main', '-extra', 'micro', ...workload]
        : ['micro-' + mode.replace('_', '-'), ...workload];
    const child = spawnSync(erl ? 'erl' : worker, args.map(String), {
        encoding: 'utf8', windowsHide: true, timeout: 180_000,
    });
    if (child.error || child.status !== 0) {
        throw new Error(`${mode}/${name} failed: ${child.error || child.status}\n${child.stdout}\n${child.stderr}`);
    }
    const lines = child.stdout.trim().split(/\r?\n/);
    if (lines.length !== warmup + samples) throw new Error(`${mode}/${name} sample count`);
    return lines.map(line => {
        const fields = line.split(',');
        if (![5, 7].includes(fields.length) || !fields.slice(0, 5).every(field => /^\d+$/.test(field)))
            throw new Error(`bad sample: ${line}`);
        const expectedBackend = mode.replace('_', '-');
        if (!erl && fields.length === 7 && (fields[5] !== expectedBackend || fields[6] !== 'yes'))
            throw new Error(`expected metered ${expectedBackend}, got ${line}`);
        return fields.slice(0, 5).map(Number);
    });
}

function median(values) {
    const sorted = [...values].sort((a, b) => a - b);
    return (sorted[Math.floor((sorted.length - 1) / 2)] + sorted[Math.floor(sorted.length / 2)]) / 2;
}

for (const [name, size, batch] of cases) {
    const oracle = micro.find(workload => workload.name === name).oracle;
    let digest = 0;
    for (let i = 0; i < batch; i++) digest = mix(digest, oracle(size, seed + i % 23));
    const times = new Map(modes.map(mode => [mode, []]));
    for (let round = 0; round < rounds; round++) {
        for (let index = 0; index < modes.length; index++) {
            const mode = modes[(round + index) % modes.length];
            for (const [sample, row] of measure(mode, name, size, batch).entries()) {
                const [trial, elapsed, result, atp, memory] = row;
                if (sample !== trial || result !== digest || elapsed <= 0) throw new Error(`${mode}/${name}: ${row}`);
                const us = elapsed / batch / 1000;
                if (trial >= warmup) times.get(mode).push(us);
                raw.push([name, mode, round, trial, trial < warmup, us, result, atp, memory].join(','));
            }
        }
    }
    const [mir, bc, stack, erlang] = modes.map(mode => median(times.get(mode)));
    summary.push([name, size, mir, bc, stack, erlang, mir / bc, bc / stack, mir / stack].join(','));
}

writeFileSync(path.join(output, 'vm-engines-samples.csv'), raw.join('\n') + '\n');
writeFileSync(path.join(output, 'vm-engines.csv'), summary.join('\n') + '\n');
console.log(summary.join('\n'));
