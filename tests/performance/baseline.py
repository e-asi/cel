#!/usr/bin/env python3
"""Release resource baseline gate (`tests/performance/baseline.py`).

Measures:
  1. `cel` binary size (MiB)
  2. Cold-start `cel eval '1 + 2'` latency (median of N runs, ms)
  3. Peak RSS (MiB) via `/usr/bin/time -v` or `resource.getrusage(RUSAGE_CHILDREN)`
"""
import argparse
import json
import os
import resource
import statistics
import subprocess
import sys
import time
from pathlib import Path


def resolve_cel_bin(explicit: str | None) -> Path:
    if explicit:
        return Path(explicit).resolve()
    for candidate in ("target/release/cel", "target/debug/cel"):
        p = Path(candidate)
        if p.is_file():
            return p.resolve()
    raise FileNotFoundError("cel binary not found; pass --cel PATH")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--cel", default=None, help="Path to cel binary")
    ap.add_argument("--runs", type=int, default=5, help="Number of cold-start iterations")
    ap.add_argument("--max-cold-ms", type=float, default=500.0, help="Cold start budget (ms)")
    ap.add_argument("--max-rss-mb", type=float, default=256.0, help="Peak child RSS budget (MiB)")
    ap.add_argument("--json", action="store_true", help="Output JSON report")
    args = ap.parse_args()

    cel = resolve_cel_bin(args.cel)
    bin_mb = cel.stat().st_size / (1024.0 * 1024.0)

    latencies_ms = []
    for _ in range(max(1, args.runs)):
        t0 = time.perf_counter()
        proc = subprocess.run([str(cel), "eval", "1 + 2"], capture_output=True, text=True)
        dt_ms = (time.perf_counter() - t0) * 1000.0
        if proc.returncode != 0 or proc.stdout.strip() != "3":
            print(f"FAIL: cel eval '1 + 2' failed: {proc.stderr}", file=sys.stderr)
            return 1
        latencies_ms.append(dt_ms)

    # On Linux, ru_maxrss is in KiB.
    peak_rss_mb = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024.0
    median_ms = statistics.median(latencies_ms)
    ok = median_ms <= args.max_cold_ms and peak_rss_mb <= args.max_rss_mb

    report = {
        "ok": ok,
        "binary": str(cel),
        "binarySizeMiB": round(bin_mb, 2),
        "coldStartMedianMs": round(median_ms, 2),
        "coldStartBudgetMs": args.max_cold_ms,
        "peakRssMiB": round(peak_rss_mb, 2),
        "peakRssBudgetMiB": args.max_rss_mb,
        "runs": len(latencies_ms),
    }
    if args.json:
        print(json.dumps(report))
    else:
        print(
            f"baseline: {'PASS' if ok else 'FAIL'} | bin={report['binarySizeMiB']} MiB | "
            f"cold_median={report['coldStartMedianMs']} ms (budget {args.max_cold_ms} ms) | "
            f"peak_rss={report['peakRssMiB']} MiB (budget {args.max_rss_mb} MiB)"
        )
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
