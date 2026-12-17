'use strict';

const item = (i, seed) => (i * 73 + seed * 29 + (i % 13) * 11) % 257;
const mix = (total, value) => (total * 33 + value) % 1_000_000_007;
const values = (n, project) => Array.from({ length: n }, (_, i) => project(i));

function integerBranch(n, seed) {
    let total = 0;
    let x = seed;
    for (let i = 0; i < n; i++) {
        x = (x * 48271 + 1) % 65521;
        total += [x, x * 2 + 1, Math.floor(x / 3), x + 7][x % 4];
    }
    return total;
}

const micro = [
    { name: 'integer_branch', sizes: [256, 2048, 8192], unit: 'iterations', oracle: integerBranch },
    { name: 'float_accumulate', sizes: [256, 2048, 8192], unit: 'iterations', oracle(n, seed) {
        let state = 0;
        return values(n, i => (state = (i + seed) % 3 === 0 ? state + 1.25 : state / 2 + 0.75))
            .filter(x => x > 2).length;
    } },
    { name: 'insertion_sort', sizes: [64, 256, 512], unit: 'items', oracle(n, seed) {
        return values(n, i => item(i, seed)).sort((a, b) => a - b).reduce(mix, 0);
    } },
    { name: 'binary_search', sizes: [256, 1024, 4096], unit: 'queries', oracle(n, seed) {
        return values(n, i => {
            const offset = (i * 37 + seed) % (2 * n + 5);
            return offset % 2 === 0 && offset < 2 * n ? offset / 2 + 1 : 0;
        }).reduce(mix, 0);
    } },
    { name: 'filter_map', sizes: [256, 1024, 4096], unit: 'input_items', oracle(n, seed) {
        return values(n, i => item(i, seed)).filter(x => x % 3 === 0).map(x => x * 3 + 1).reduce(mix, 0);
    } },
    { name: 'indexed_update', sizes: [256, 1024, 4096], unit: 'updates', powerOfTwo: true, oracle(n, seed) {
        // On power-of-two sizes the odd stride visits each index exactly once,
        // so every element receives the same increment.
        return values(n, i => item(i, seed) + seed % 17 + 1).reduce(mix, 0);
    } },
    { name: 'map_updates', sizes: [128, 512, 2048], unit: 'initial_keys', oracle(n, seed) {
        return values(n, i => i % 2 === 0 ? 0 : i + (i % 3 === 0 ? 2 * seed : seed))
            .reduce(mix, Math.floor(n / 2));
    } },
    { name: 'text_search', sizes: [128, 512, 2048], unit: 'pieces', oracle(n, seed) {
        const text = values(n, i => (i + seed) % 7 === 0 ? 'xyz:tag!' : 'abc|def,').join('');
        return mix(text.length, text.indexOf('tag!') + 1);
    } },
    { name: 'records_result', sizes: [128, 512, 2048], unit: 'records', oracle(n, seed) {
        return values(n, i => (i + seed) % 5 === 0 ? 1025 + i % 19 : item(i, seed) + i % 19).reduce(mix, 0);
    } },
    { name: 'binary_roundtrip', sizes: [128, 512, 2048], unit: 'encoded_words', oracle(n, seed) {
        return values(n, i => (i * 521 + seed * 29) % 65536).reduce(mix, 0);
    } },
    { name: 'recursion', sizes: [16384, 65536, 262144], unit: 'fib_rounds', oracle(n, seed) {
        const fib = value => {
            let a = 0;
            let b = 1;
            for (let i = 0; i < value; i++) [a, b] = [b, a + b];
            return a;
        };
        const depthWalk = value => {
            let total = 0;
            for (let k = value; k > 0; k--) total += (k * 7 + 3) % 1009;
            return total;
        };
        const rounds = Math.floor(n / 4096) + 1;
        let total = 0;
        for (let i = 0; i < rounds; i++) {
            total = mix(total, fib(18 + (i + seed) % 3));
            total = mix(total, depthWalk(90 + i % 9));
        }
        return total;
    } },
    { name: 'alloc_churn', sizes: [4096, 16384, 65536], unit: 'objects', oracle(n, seed) {
        let total = 0;
        let batch = [];
        for (let i = 0; i < n; i++) {
            batch.push({ a: i + seed, b: (i * 31 + seed) % 4096, c: i % 97 });
            if (batch.length >= 256) {
                for (const cell of batch) total = mix(total, cell.a + cell.b + cell.c);
                batch = [];
            }
        }
        for (const cell of batch) total = mix(total, cell.a + cell.b + cell.c);
        return total;
    } },
    { name: 'list_recursion', sizes: [128, 512, 2048], unit: 'nodes', oracle(n, seed) {
        const rounds = Math.floor(n / 64) + 1;
        let total = 0;
        for (let i = 0; i < rounds; i++) {
            let sum = 0;
            for (let k = 64; k >= 1; k--) sum += item(k, seed + i);
            total = mix(total, sum);
        }
        return total;
    } },
    { name: 'owned_recursion', sizes: [128, 512, 2048], unit: 'nodes', oracle(n, seed) {
        const rounds = Math.floor(n / 64) + 1;
        let total = 0;
        for (let i = 0; i < rounds; i++) {
            let sum = 0;
            for (let k = 64; k >= 1; k--) sum += item(k, seed + i);
            total = mix(total, sum);
        }
        return total;
    } },
    { name: 'bitmix', sizes: [2048, 8192, 32768], unit: 'words', oracle(n, seed) {
        const mask = 4294967296n;
        let hash = 2166136261n;
        const bytes = [];
        for (let i = 0; i < n; i++) {
            const value = (i * 2654435761 + seed * 40503) % 65536;
            bytes.push(value >> 8, value & 255);
            hash = ((hash ^ BigInt(value)) * 16777619n) % mask;
            hash = ((hash << 7n) | (hash >> 25n)) & (mask - 1n);
        }
        let total = mix(bytes.length, Number(hash));
        for (const byte of bytes) total = mix(total, byte * 31 + Math.floor(total / 8));
        return total;
    } },
    { name: 'ok_path', sizes: [4096, 16384, 65536], unit: 'records', oracle(n, seed) {
        let total = 0;
        for (let i = 0; i < n; i++) total = mix(total, (item(i, seed) * 3 + 1) % 1000003);
        return total;
    } },
    { name: 'error_path', sizes: [4096, 16384, 65536], unit: 'records', oracle(n, seed) {
        let total = 0;
        for (let i = 0; i < n; i++) {
            const value = item(i, seed);
            total = mix(total, i % 2 === 0 ? (value * 3 + 1) % 1000003 : 1024 + (value * 3 + 2) % 1000003);
        }
        return total;
    } },
];

const fileSizes = [4096, 16384, 65536, 131072];
function fileFixture() {
    const inputs = fileSizes.map((size, index) => {
        const bytes = Buffer.alloc(size);
        for (let i = 0; i < size; i++) bytes[i] = (i * 73 + (i >>> 8) * 17 + index * 29) % 256;
        return bytes;
    });
    const output = Buffer.concat(inputs.flatMap((input, index) => [input, Buffer.from([index, 255])]));
    return { inputs, output };
}

function makeEchoPayload(seed = 37) {
    return `cel-bench:loopback:seed=${seed}\n`;
}
function echoDigest(bytes) {
    let total = 0;
    for (const b of bytes) total = mix(total, b);
    return total;
}
const echoPayload = makeEchoPayload(37);
const processCases = [
    { name: 'startup', size: 1, unit: 'processes', expected: 42, profile: 'process_cold_start', comparability: 'cold_start_process_includes_spawn_and_exit' },
    { name: 'startup_medium', size: 1, unit: 'processes', expected: 42, profile: 'cel_frontend_probe', comparability: 'cel_frontend_only_other_langs_noop' },
    { name: 'startup_large', size: 1, unit: 'processes', expected: 42, profile: 'cel_frontend_probe', comparability: 'cel_frontend_only_other_langs_noop' },
    { name: 'file_pipeline', size: fileSizes.reduce((a, b) => a + b), unit: 'input_bytes', expected: fileSizes.reduce((a, b) => a + b) + 8, profile: 'process_cold_start', comparability: 'cold_start_process_includes_spawn_and_exit' },
    { name: 'worker_fanout', size: 4, unit: 'workers', expected: values(4, i => integerBranch(4096, 37 + i)).reduce(mix, 0), profile: 'process_cold_start', comparability: 'cold_start_process_includes_spawn_and_exit' },
    { name: 'tcp_echo', size: Buffer.byteLength(echoPayload), unit: 'request_bytes', expected: echoDigest(Buffer.from(echoPayload, 'utf8')), profile: 'process_cold_start', comparability: 'cold_start_process_use_tcp_steady_for_runtime' },
];

micro.push(...require('./scalar-workloads.cjs'), ...require('./binary-workloads.cjs')(mix));

module.exports = { micro, processCases, fileFixture, echoPayload, makeEchoPayload, echoDigest, mix };
