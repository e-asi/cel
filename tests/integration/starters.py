#!/usr/bin/env python3
"""Starter matrix smoke-test runner (`tests/integration/starters.py`).

Verifies every starter project under `examples/starters/` passes `cel test --json`
and checks that `editors/shared/cel.tmLanguage.json` stays in sync with `cel grammar --textmate`.
"""
import argparse
import json
import os
import subprocess
import sys
from pathlib import Path


def resolve_cel_bin(explicit: str | None) -> str:
    if explicit:
        return explicit
    for candidate in ("target/release/cel", "target/debug/cel"):
        if Path(candidate).is_file():
            return str(Path(candidate).resolve())
    return "cel"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--cel", default=None, help="Path to cel binary")
    ap.add_argument("--check-grammar", action="store_true", help="Verify TextMate grammar matches cel grammar --textmate")
    args = ap.parse_args()

    cel = resolve_cel_bin(args.cel)
    starters_root = Path("examples/starters")
    starters = sorted(p for p in starters_root.iterdir() if p.is_dir() and (p / "cel.config").is_file())
    if not starters:
        print("FAIL: no starters found under examples/starters", file=sys.stderr)
        return 1

    failures = 0
    for starter in starters:
        proc = subprocess.run(
            [cel, "test", str(starter), "--json"],
            capture_output=True,
            text=True,
        )
        ok = proc.returncode == 0
        summary = proc.stdout.strip() or proc.stderr.strip()
        if ok:
            data = json.loads(summary)
            print(f"PASS starter {starter.name}: {data.get('passed', 0)} passed ({data.get('durationMs', 0)} ms)")
        else:
            print(f"FAIL starter {starter.name}: {summary}", file=sys.stderr)
            failures += 1

    if args.check_grammar:
        tm_path = Path("editors/shared/cel.tmLanguage.json")
        proc = subprocess.run([cel, "grammar", "--textmate"], capture_output=True, text=True)
        if proc.returncode != 0 or not tm_path.is_file() or tm_path.read_text(encoding="utf-8") != proc.stdout:
            print("FAIL: editors/shared/cel.tmLanguage.json is out of sync with `cel grammar --textmate`", file=sys.stderr)
            failures += 1
        else:
            print("PASS grammar sync: editors/shared/cel.tmLanguage.json matches celc-lexer")

    return 0 if failures == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
