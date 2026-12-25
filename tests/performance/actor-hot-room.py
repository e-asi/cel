"""Run the local Cel/OTP hot-room fixtures in alternating order."""
import argparse
import json
import os
from pathlib import Path
from statistics import median
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[2]


def run(command, env, timeout, capture=False):
    try:
        return subprocess.run(
            command, cwd=ROOT, env=env, timeout=timeout, check=True,
            text=True, stdout=subprocess.PIPE if capture else None,
        ).stdout
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        if error.stdout:
            print(error.stdout, end="")
        raise SystemExit(f"Command failed: {error}") from error


def percentile(samples, p):
    if not samples:
        return None
    return sorted(samples)[(len(samples) * p + 99) // 100 - 1] / 1_000_000


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--workers", type=int, default=9)
    parser.add_argument("--producers", type=int, default=8)
    parser.add_argument("--messages", type=int, default=800_000)
    parser.add_argument("--rounds", type=int, default=9)
    parser.add_argument("--queue", choices=("off_heap", "on_heap", "both"), default="off_heap")
    parser.add_argument("--ping", action="store_true")
    parser.add_argument("--pace-chunk", type=int, default=0,
                        help="Messages per producer every 5 ms; enables planned Ping probes")
    parser.add_argument("--otp-bin", type=Path, help="Directory containing OTP 29 erl and erlc")
    parser.add_argument("--output", type=Path, required=True, help="New JSONL file (not overwritten)")
    parser.add_argument("--offline", action="store_true", help="Use Cargo's local cache only")
    args = parser.parse_args()
    if not (1 <= args.producers <= 8 and args.workers > 0 and args.rounds > 0
            and args.messages > 0 and args.messages % args.producers == 0):
        parser.error("Use 1–8 producers, positive worker/round counts, and equal message shares")
    if args.pace_chunk < 0 or (args.pace_chunk and
                              args.messages // args.producers % args.pace_chunk):
        parser.error("--pace-chunk must divide each producer's message count")
    if args.output.exists():
        parser.error(f"Output already exists: {args.output}")

    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("ERL_", "CEL_EXPERIMENT_"))}
    env["ERL_CRASH_DUMP"] = os.devnull
    target = Path(env.get("CARGO_TARGET_DIR", ROOT / "target"))
    if not target.is_absolute():
        target = ROOT / target
    env["CARGO_TARGET_DIR"] = str(target)
    erl, erlc = ("erl", "erlc") if args.otp_bin is None else (
        str(args.otp_bin.resolve() / name) for name in ("erl", "erlc")
    )
    erl_base = [erl, "+S", f"{args.workers}:{args.workers}", "-noshell"]
    version = run(erl_base + ["-eval", 'io:format("~s ~s",[erlang:system_info(otp_release),'
                              'erlang:system_info(version)]),halt().'], env, 30, True).strip()
    otp_major = int(version.split()[0]) if version and version.split()[0].isdigit() else 0
    if otp_major < 25:
        parser.error(f"OTP 25+ required, got {version!r}")
    rust = run(["rustc", "--version"], env, 30, True).strip()
    revision = run(["git", "rev-parse", "HEAD"], env, 30, True).strip()
    dirty = bool(run(["git", "status", "--porcelain"], env, 30, True).strip())
    build = ["cargo", "build", "--release", "--locked", "-p", "cel-eval",
             "--example", "actor_hot_room"]
    if args.offline:
        build.append("--offline")
    run(build, env, 1200)
    ping = bool(args.ping or args.pace_chunk)
    limits = ["--workers", str(args.workers), "--producers", str(args.producers),
              "--messages", str(args.messages), "--latency", str(int(ping)),
              "--pace-chunk", str(args.pace_chunk), "--admission", "1"]
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="actor-hot-room-") as beam, args.output.open(
            "x", encoding="utf-8") as raw:
        run([erlc, "-o", beam, "tests/performance/erlang/actor_hot_room.erl"], env, 30)
        cases = {"cel": [str(target / "release/examples/actor_hot_room"), *limits]}
        queues = ("off_heap", "on_heap") if args.queue == "both" else (args.queue,)
        prefix = f"{args.producers},{args.messages}"
        for queue in queues:
            call = (f"run_paced({prefix},{queue},{args.pace_chunk})" if args.pace_chunk
                    else f"run({prefix},{queue},{str(ping).lower()})")
            cases[f"otp-{queue}"] = erl_base + ["-pa", beam, "-eval",
                                               f"actor_hot_room:{call},halt()."]

        def record(row):
            print(json.dumps(row), file=raw, flush=True)

        record(dict(kind="meta", revision=revision, dirty=dirty, otp_erts=version, rust=rust,
                    workers=args.workers, producers=args.producers, messages=args.messages,
                    rounds=args.rounds, ping=ping, pace_chunk=args.pace_chunk, queues=queues))
        measured = {case: [] for case in cases}
        for round_idx in range(args.rounds + 1):
            order = list(cases)
            if (round_idx // len(order)) % 2:
                order.reverse()
            shift = round_idx % len(order)
            order = order[shift:] + order[:shift]
            for case in order:
                output = run(cases[case], env, 120, True)
                rows = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
                if len(rows) != 1:
                    raise SystemExit(f"{case}: expected one result, got {output!r}")
                row = rows[0]
                if (row["messages"] != args.messages or row["producers"] != args.producers
                        or row["runtime"] != ("cel" if case == "cel" else "otp")
                        or (case != "cel" and row["queue"] != case[4:])):
                    raise SystemExit(f"{case}: result does not match workload")
                if args.pace_chunk and (not row["probe_ns"] or
                                        len(row["pace_late_ns"]) != args.messages // args.pace_chunk):
                    raise SystemExit(f"{case}: missing paced samples")
                record(dict(kind="sample", case=case, round=round_idx, **row))
                if round_idx:
                    measured[case].append(row)
        for case, rows in measured.items():
            probes = [sample for row in rows for sample in row["probe_ns"]]
            late = [sample for row in rows for sample in row.get("pace_late_ns", [])]
            summary = dict(kind="summary", case=case,
                           median_msgs_per_sec=median(row["msgs_per_sec"] for row in rows),
                           median_wall_ms=median(row["wall_ms"] for row in rows),
                           median_sender_ms=median(row["sender_ms"] for row in rows),
                           pooled_ping_p99_ms=percentile(probes, 99), ping_samples=len(probes),
                           pooled_submit_late_p99_ms=percentile(late, 99))
            record(summary)
            print(json.dumps(summary))


if __name__ == "__main__":
    main()
