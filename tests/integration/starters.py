#!/usr/bin/env python3
"""Starter matrix verification runner (`tests/integration/starters.py`).

Enforces four gates on every starter project under `examples/starters/`:
  1. Stdlib-only policy: `.cer` files must not call raw `std::` intrinsics directly.
  2. `cel check <starter>` passes.
  3. `cel test <starter> --json` passes with >= 1 passing test and 0 failures.
  4. `node <starter>/verify.cjs --cel <cel>` exists and passes end-to-end smoke verification.
Also verifies `editors/shared/cel.tmLanguage.json` matches `cel grammar --textmate` when `--check-grammar` is passed.
"""
import argparse
import json
import re
import subprocess
import sys
from pathlib import Path


RAW_STD_CALL_RE = re.compile(r"\bstd::[a-zA-Z_]")


def resolve_cel_bin(explicit: str | None) -> str:
    if explicit:
        return explicit
    candidates = [
        Path(c)
        for c in ("target/release/cel.exe", "target/release/cel", "target/debug/cel.exe", "target/debug/cel")
        if Path(c).is_file()
    ]
    if candidates:
        newest = max(candidates, key=lambda p: p.stat().st_mtime)
        return str(newest.resolve())
    return "cel"


def check_no_raw_std(starter: Path) -> list[str]:
    violations: list[str] = []
    for cer in sorted(starter.rglob("*.cer")):
        for lineno, line in enumerate(cer.read_text(encoding="utf-8").splitlines(), start=1):
            code = line.split("//", 1)[0]
            if RAW_STD_CALL_RE.search(code):
                violations.append(f"{cer}:{lineno}: {line.strip()}")
    return violations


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
        # Gate 1: stdlib-only policy (no raw std:: intrinsics in starter .cer files)
        violations = check_no_raw_std(starter)
        if violations:
            print(f"FAIL starter {starter.name} [stdlib-only]: raw std:: calls found:\n  " + "\n  ".join(violations), file=sys.stderr)
            failures += 1
            continue

        # Gate 2: cel check
        chk = subprocess.run([cel, "check", str(starter)], capture_output=True, text=True)
        if chk.returncode != 0:
            msg = chk.stdout.strip() or chk.stderr.strip()
            print(f"FAIL starter {starter.name} [cel check]: {msg}", file=sys.stderr)
            failures += 1
            continue

        # Gate 3: cel test --json
        proc = subprocess.run([cel, "test", str(starter), "--json"], capture_output=True, text=True)
        summary = proc.stdout.strip() or proc.stderr.strip()
        if proc.returncode != 0:
            print(f"FAIL starter {starter.name} [cel test]: {summary}", file=sys.stderr)
            failures += 1
            continue
        data = json.loads(summary)
        passed = data.get("passed", 0)
        failed = data.get("failed", 0)
        if not data.get("ok") or passed < 1 or failed != 0:
            print(f"FAIL starter {starter.name} [cel test]: invalid summary {summary}", file=sys.stderr)
            failures += 1
            continue

        # Gate 4: verify.cjs
        verify_script = starter / "verify.cjs"
        if not verify_script.is_file():
            print(f"FAIL starter {starter.name} [verify.cjs]: missing {verify_script}", file=sys.stderr)
            failures += 1
            continue
        ver = subprocess.run(["node", str(verify_script), "--cel", cel], capture_output=True, text=True)
        if ver.returncode != 0:
            msg = ver.stdout.strip() or ver.stderr.strip()
            print(f"FAIL starter {starter.name} [verify.cjs]: {msg}", file=sys.stderr)
            failures += 1
            continue

        ver_line = ver.stdout.strip().splitlines()[-1] if ver.stdout.strip() else "ok"
        print(f"PASS starter {starter.name}: check=ok, test={passed} ({data.get('durationMs', 0)} ms), {ver_line}")

    if args.check_grammar:
        proc = subprocess.run([cel, "grammar", "--textmate"], capture_output=True, text=True)
        tm_paths = (Path("editors/shared/cel.tmLanguage.json"), Path("editors/vscode/syntaxes/cel.tmLanguage.json"))
        bad = [str(p) for p in tm_paths if not p.is_file() or p.read_text(encoding="utf-8") != proc.stdout]
        if proc.returncode != 0 or bad:
            print(f"FAIL: {', '.join(bad) or 'cel grammar'} is out of sync with `cel grammar --textmate`", file=sys.stderr)
            failures += 1
        else:
            print("PASS grammar sync: editors/shared and editors/vscode/syntaxes match celc-lexer")

    print(f"SUMMARY: {len(starters) - failures}/{len(starters)} starters passed all 4 gates")
    return 0 if failures == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
