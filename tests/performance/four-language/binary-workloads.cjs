'use strict';

module.exports = mix => {
    const group = 'binary';
    const sizes = [128, 512, 2048];
    const workload = (name, unit, oracle) => ({ name, group, sizes, unit, oracle, native: false });
    const digest = bytes => bytes.reduce(mix, bytes.length);

    return [
        workload('binary_match', 'packets', (n, seed) => {
            // Two valid packet variants and two rejected variants in every four iterations.
            const value = word => word + (word % 256) * 3 + 201 * 5 + 17 * 7;
            const expected = [value(seed), 0, value(seed + 1), 0];
            let total = 0;
            for (let i = 0; i < n; i++) total += expected[(i + seed) % 4];
            return total;
        }),
        workload('binary_construct', 'packets', (n, seed) => {
            let total = 0;
            for (let i = 0; i < n; i++) {
                const word = (i * 257 + seed) % 65536;
                total = mix(total, digest([202, 3, word % 256, Math.floor(word / 256), word % 256, 201, 17]));
            }
            return total;
        }),
        workload('binary_append_byte', 'appends', (n, seed) => {
            return digest(Buffer.from(Array.from({ length: n }, (_, i) => (i + seed) % 256)));
        }),
        workload('binary_append_chunk', 'appends', (n, seed) => {
            const bytes = Buffer.alloc(n * 4);
            for (let i = 0; i < n; i++) {
                const word = (i * 257 + seed) % 65536;
                bytes.writeUInt16LE(word, i * 4);
                bytes.writeUInt16BE(65535 - word, i * 4 + 2);
            }
            return digest(bytes);
        }),
        workload('bitfield_match', 'packets', (n, seed) => {
            // Same 7-byte frame size as binary_match, using sub-byte 4+4 bitfields + 24-bit LE int + bitfield-sized body:
            // <<13:4, length:4, word24:24/little, body:length/binary>> (2 valid + 2 rejected per 4 iterations).
            const w0 = (seed * 257) % 16777216;
            const w1 = ((seed + 1) * 257) % 16777216;
            const value = w => w + (w % 256) * 3 + 201 * 5 + 17 * 7;
            const expected = [value(w0), 0, value(w1), 0];
            let total = 0;
            for (let i = 0; i < n; i++) total += expected[(i + seed) % 4];
            return total;
        }),
        workload('bitfield_construct', 'packets', (n, seed) => {
            let total = 0;
            for (let i = 0; i < n; i++) {
                const w = (i * 65793 + seed) % 16777216;
                const b0 = w % 256;
                const b1 = Math.floor(w / 256) % 256;
                const b2 = Math.floor(w / 65536) % 256;
                total = mix(total, digest([0xD3, b0, b1, b2, b0, 201, 17]));
            }
            return total;
        }),
    ];
};
