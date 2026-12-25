'use strict';

const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');

const ROOT = path.resolve(__dirname, '../..');

function gitInfo(cwd = ROOT) {
    const runGit = args => {
        const res = spawnSync('git', args, { cwd, encoding: 'utf8', windowsHide: true, timeout: 5_000 });
        return (!res.error && res.status === 0) ? res.stdout.trim() : null;
    };
    const sha = runGit(['rev-parse', 'HEAD']);
    const branch = runGit(['rev-parse', '--abbrev-ref', 'HEAD']);
    return {
        sha,
        sha_short: sha ? sha.slice(0, 8) : null,
        branch,
    };
}

function parseJsonLines(filePath) {
    if (!fs.existsSync(filePath)) return [];
    const rows = [];
    for (const raw of fs.readFileSync(filePath, 'utf8').split(/\r?\n/)) {
        const line = raw.trim();
        if (!line.startsWith('{') || !line.endsWith('}')) continue;
        try {
            rows.push(JSON.parse(line));
        } catch {
            // Skip non-JSON diagnostic lines.
        }
    }
    return rows;
}

function collectMetrics(outputDir, manifest = {}) {
    const metrics = {};

    // 1. four-language/summary.json
    const fourLangSummary = path.join(outputDir, 'four-language', 'summary.json');
    if (fs.existsSync(fourLangSummary)) {
        const rows = JSON.parse(fs.readFileSync(fourLangSummary, 'utf8'));
        if (Array.isArray(rows)) {
            for (const row of rows) {
                if (typeof row.median_us !== 'number' || !Number.isFinite(row.median_us)) continue;
                const key = `language/${row.language}/${row.case}/${row.size}`;
                metrics[key] = {
                    value: row.median_us,
                    unit: 'us',
                    higher_is_better: false,
                    suite: 'language',
                    label: `${row.language}:${row.case}(${row.size})`,
                    backend: row.backend || null,
                    metered: row.metered ?? null,
                    samples: row.samples ?? null,
                };
            }
        }
    }

    // 2. Standardized JSONL outputs in top-level run directory (*.jsonl, *.ndjson, *.stdout)
    if (fs.existsSync(outputDir)) {
        for (const entry of fs.readdirSync(outputDir)) {
            if (!/\.(jsonl|ndjson|stdout)$/.test(entry)) continue;
            const fullPath = path.join(outputDir, entry);
            if (!fs.statSync(fullPath).isFile()) continue;
            const base = entry.replace(/\.(jsonl|ndjson|stdout)$/, '');
            for (const row of parseJsonLines(fullPath)) {
                const suite = row.suite || base.split('-')[0] || 'other';
                const caseName = row.case || row.scenario || row.name || row.benchmark || row.bench || row.mode;
                if (!caseName) continue;
                if (row.ok === false || row.verified === false || (typeof row.errors === 'number' && row.errors > 0)) {
                    if (Array.isArray(manifest.failed)) {
                        manifest.failed.push(`${suite}/${caseName}`);
                    }
                    continue;
                }
                const scopeTag = row.backend || row.engine || row.domain || null;
                const backendPrefix = (row.scenario || row.bench) && scopeTag ? `${scopeTag}/` : '';
                const labelPrefix = (row.scenario || row.bench) && scopeTag ? `${scopeTag}:` : '';
                for (const [field, unit] of [
                    ['ops_per_sec', 'ops/s'],
                    ['ops_per_s', 'ops/s'],
                    ['msgs_per_sec', 'msgs/s'],
                    ['rpc_per_second', 'rpc/s'],
                    ['rps', 'req/s'],
                    ['qps', 'qps'],
                    ['throughput_mb_s', 'MB/s'],
                    ['mb_s', 'MB/s'],
                    ['mb_per_s', 'MB/s'],
                    ['mops', 'Mops/s'],
                    ['rss_reclaim_ratio', 'ratio'],
                ]) {
                    if (typeof row[field] === 'number' && Number.isFinite(row[field])) {
                        const key = `${suite}/${backendPrefix}${caseName}/${field}`;
                        metrics[key] = {
                            value: row[field],
                            unit,
                            higher_is_better: true,
                            suite,
                            label: `${labelPrefix}${caseName} (${unit})`,
                            backend: scopeTag,
                        };
                    }
                }
                for (const [field, unit] of [
                    ['p50_us', 'us'],
                    ['p95_us', 'us'],
                    ['p99_us', 'us'],
                    ['p50_ns', 'ns'],
                    ['p99_ns', 'ns'],
                    ['rpc_p99_us', 'us'],
                    ['timer_jitter_p99_us', 'us'],
                    ['median_us', 'us'],
                    ['median_ms', 'ms'],
                    ['first_us', 'us'],
                    ['cold_us', 'us'],
                    ['reload_us', 'us'],
                    ['elapsed_ms', 'ms'],
                    ['compile_ms', 'ms'],
                    ['drain_ms', 'ms'],
                    ['rss_bytes', 'bytes'],
                    ['slope_ratio', 'ratio'],
                    ['error_rate', 'ratio'],
                ]) {
                    if (typeof row[field] === 'number' && Number.isFinite(row[field])) {
                        const key = `${suite}/${backendPrefix}${caseName}/${field}`;
                        metrics[key] = {
                            value: row[field],
                            unit,
                            higher_is_better: false,
                            suite,
                            label: `${labelPrefix}${caseName} (${field})`,
                            backend: scopeTag,
                        };
                    }
                }
            }
        }
    }

    // 3. Fallback: record suite run durations from manifest.runs if no structured metrics existed
    if (Array.isArray(manifest.runs)) {
        for (const run of manifest.runs) {
            if (!run.started || !run.finished || run.status !== 0) continue;
            const ms = new Date(run.finished).getTime() - new Date(run.started).getTime();
            if (!Number.isFinite(ms) || ms < 0) continue;
            const key = `runs/${run.name}/wall_ms`;
            if (!metrics[key]) {
                metrics[key] = {
                    value: ms,
                    unit: 'ms',
                    higher_is_better: false,
                    suite: 'runs',
                    label: `${run.name} wall time`,
                };
            }
        }
    }

    return metrics;
}

function writeCompareArtifacts(outputDir, manifest = {}, { updateLatest = false } = {}) {
    const metadata = {
        timestamp_utc: new Date().toISOString(),
        run_dir: path.resolve(outputDir),
        git: gitInfo(),
        options: manifest.options || {},
        selected: manifest.selected || [],
        failed: manifest.failed || [],
    };
    const metrics = collectMetrics(outputDir, manifest);
    fs.writeFileSync(path.join(outputDir, 'metadata.json'), JSON.stringify(metadata, null, 2) + '\n');
    fs.writeFileSync(path.join(outputDir, 'metrics.json'), JSON.stringify(metrics, null, 2) + '\n');
    if (updateLatest) {
        const latestDir = path.join(ROOT, 'target', 'perf-runs');
        fs.mkdirSync(latestDir, { recursive: true });
        fs.writeFileSync(
            path.join(latestDir, 'latest.json'),
            JSON.stringify({ run_dir: path.resolve(outputDir), timestamp_utc: metadata.timestamp_utc }, null, 2) + '\n'
        );
    }
    return { metadata, metrics };
}

module.exports = { collectMetrics, writeCompareArtifacts };
