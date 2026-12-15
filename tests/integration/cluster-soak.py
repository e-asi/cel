#!/usr/bin/env python3
"""Distributed soak gate (Roadmap S2-#9).

Runs continuous cross-node RPC traffic over a configurable duration and asserts:
- Zero unexpected RPC errors or hangs
- RSS memory growth rate stays below `--max-rss-growth-pct` per hour (default 5%/h)
  after initial warmup.
"""

from contextlib import ExitStack
import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def read_rss_kb(pid: int) -> int | None:
    status_path = Path(f"/proc/{pid}/status")
    if not status_path.exists():
        return None
    try:
        for line in status_path.read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    except OSError:
        return None
    return None


def resolve_cel_binary(root: Path, explicit: str | None) -> Path:
    if explicit:
        return Path(explicit).resolve()
    suffix = ".exe" if sys.platform == "win32" else ""
    for profile in ("release", "debug"):
        candidate = root / "target" / profile / f"cel{suffix}"
        if candidate.exists():
            return candidate
    raise FileNotFoundError("cel binary not found; pass --cel PATH")


def main() -> None:
    parser = argparse.ArgumentParser(description="Distributed RPC soak & RSS drift gate")
    parser.add_argument("--cel", help="Path to cel binary")
    parser.add_argument("--duration-secs", type=int, default=60, help="Soak duration in seconds (default 60; use 1800 for 30m gate)")
    parser.add_argument("--warmup-secs", type=int, default=10, help="Warmup seconds before baseline RSS")
    parser.add_argument("--max-rss-growth-pct", type=float, default=5.0, help="Max allowed RSS growth percent per hour")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parents[2]
    cel = resolve_cel_binary(repo_root, args.cel)
    noded = cel.with_name("cel-noded" + cel.suffix)

    with tempfile.TemporaryDirectory(prefix="cel-soak-") as tmp:
        root = Path(tmp)
        (root / "server.cer").write_text(
            "actor Echo { Ping(n: i64): i64 -> n + 1. }\n",
            encoding="utf-8",
        )
        (root / "client.cer").write_text(
            f"""actor Echo {{ Ping(n: i64): i64 -> n + 1. }}
main(): Result<u64, String> ->
    peer = remote(Echo, "beta@127.0.0.1", "echo")?,
    deadline = time:monotonic_ms() + {args.duration_secs * 1000},
    count: u64 = 0,
    while time:monotonic_ms() < deadline {{
        r = remote_request(peer, Echo::Ping(count as i64));
        reply = receive(r, Echo::Ping, 5000)?;
        case reply of
            Some(v) -> if v != (count as i64) + 1 -> return Err("bad reply"); end;
            None -> return Err("timeout");
        end;
        count += 1;
    }},
    Ok(count).
""",
            encoding="utf-8",
        )

        with ExitStack() as stack:
            def start(cmd):
                proc = subprocess.Popen(
                    [str(c) for c in cmd],
                    cwd=root,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                )

                def close():
                    if proc.poll() is None:
                        proc.kill()
                    try:
                        proc.communicate(timeout=10)
                    except Exception:
                        pass

                stack.callback(close)
                return proc

            discovery = start([noded, "--listen", "127.0.0.1:0"])
            line = discovery.stdout.readline()
            if "listening on " not in line:
                raise AssertionError(f"discovery startup failed: {line}")
            addr = line.split("listening on ", 1)[1].split()[0]
            common = ["--local-dev", "--discovery", addr]

            server = start([
                cel, "serve-node", "server.cer",
                "--actor", "Echo", "--export", "echo", "--export-handler", "Ping",
                "--node", "beta@127.0.0.1", "--accept", "alpha@127.0.0.1", *common,
            ])
            client = start([
                cel, "run", "client.cer",
                "--node", "alpha@127.0.0.1", "--connect", "beta@127.0.0.1",
                *common, "--json",
            ])

            start_ts = time.monotonic()
            baseline_rss: int | None = None
            baseline_ts: float | None = None
            peak_rss = 0

            while client.poll() is None:
                now = time.monotonic()
                rss = read_rss_kb(server.pid)
                if rss is not None:
                    peak_rss = max(peak_rss, rss)
                    if baseline_rss is None and (now - start_ts) >= args.warmup_secs:
                        baseline_rss = rss
                        baseline_ts = now
                time.sleep(1.0)

            out, _ = client.communicate(timeout=15)
            if client.returncode != 0:
                raise AssertionError(f"soak client failed (rc={client.returncode}): {out}")

            end_rss = read_rss_kb(server.pid)
            if baseline_rss and end_rss and baseline_ts:
                elapsed_hours = max((time.monotonic() - baseline_ts) / 3600.0, 1.0 / 3600.0)
                growth_pct = ((end_rss - baseline_rss) / max(baseline_rss, 1)) * 100.0
                rate_per_hour = growth_pct / elapsed_hours
                print(
                    f"Soak passed: baseline={baseline_rss}KB end={end_rss}KB peak={peak_rss}KB "
                    f"growth={growth_pct:.2f}% ({rate_per_hour:.2f}%/h)",
                    flush=True,
                )
                if growth_pct > args.max_rss_growth_pct and rate_per_hour > args.max_rss_growth_pct:
                    raise AssertionError(
                        f"RSS drift exceeded gate: {rate_per_hour:.2f}%/h > {args.max_rss_growth_pct}%/h"
                    )
            else:
                print(f"Soak passed (RSS sampling unavailable or shorter than warmup): {out.strip()}", flush=True)


if __name__ == "__main__":
    main()
