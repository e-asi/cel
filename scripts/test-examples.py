#!/usr/bin/env python3
"""Unified end-to-end verification runner for all Cel examples.

Suites:
  starters       - Run `cel test` on every project under examples/starters/
  standalone     - Run all runnable `.cer` examples with `main()`
  servers        - Boot long-running server examples and verify clean startup
  negative       - Verify intentional guard/rejection examples fail as expected
  watch-rebuild  - Run examples/watch-rebuild/src with `--allow-port cel`
  rust-nif       - Build native fast_math NIF and run examples/rust-nif
  remote         - Start cel-noded + cel serve-node and verify remote-ref,
                   remote-monitor, and remote-link end-to-end
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import time
from pathlib import Path
from typing import Iterable

REPO_ROOT = Path(__file__).resolve().parent.parent
EXAMPLES_DIR = REPO_ROOT / "examples"

ALL_SUITES = (
    "starters",
    "standalone",
    "servers",
    "negative",
    "watch-rebuild",
    "rust-nif",
    "remote",
)

# Directories handled by dedicated suites or non-CER/demo tooling.
EXCLUDED_TOP_DIRS = {
    "starters",
    "cel-website",
    "observer-lab",
    "watch-rebuild",
    "rust-nif",
    "remote-ref",
    "remote-monitor",
    "remote-link",
    "vm-actor-bridge",
    "shell",
}

# Long-running server examples verified by startup smoke check.
SERVER_SPECS: list[tuple[str, list[str]]] = [
    ("examples/http-service", ["run", "examples/http-service/main.cer"]),
    ("examples/json-service", ["run", "examples/json-service/main.cer"]),
    ("examples/json-service-project", ["run-project", "examples/json-service-project", "app"]),
    ("examples/service-lifecycle", ["run-project", "examples/service-lifecycle", "app"]),
    ("examples/tcp-service", ["run", "examples/tcp-service/main.cer"]),
]

SERVER_DIR_NAMES = {
    "http-service",
    "json-service",
    "json-service-project",
    "service-lifecycle",
    "tcp-service",
}

# Under native-checks/guards/, string-capacity.cer passes under default VM memory limits.
PASSING_GUARD_FILES = {
    "examples/native-checks/guards/string-capacity.cer",
}

MAIN_DEF_RE = re.compile(r"^\s*(?:async\s+)?main\s*\(\s*\)", re.MULTILINE)
MODULE_DECL_RE = re.compile(r"^\s*module\s+([A-Za-z0-9_.-]+)\s*[.;]\s*$", re.MULTILINE)


def resolve_binary(explicit: str | None, name: str) -> Path:
    if explicit:
        p = Path(explicit).resolve()
        if not p.is_file():
            raise FileNotFoundError(f"{name} binary not found: {p}")
        return p

    exe = f"{name}.exe" if os.name == "nt" else name
    for profile in ("debug", "release"):
        candidate = REPO_ROOT / "target" / profile / exe
        if candidate.is_file():
            return candidate

    found = shutil.which(name)
    if found:
        return Path(found).resolve()

    raise FileNotFoundError(
        f"Could not locate `{name}` binary in target/debug, target/release, or PATH. "
        f"Build it first (e.g. `cargo build --bin {name}`) or pass --{name.replace('cel-', '')}."
    )


def build_env(cel_bin: Path) -> dict[str, str]:
    env = os.environ.copy()
    bin_dir = str(cel_bin.parent)
    env["PATH"] = bin_dir + os.pathsep + env.get("PATH", "")
    return env


def run_cmd(
    cmd: list[str],
    *,
    env: dict[str, str],
    timeout: float,
    stdin_text: str | None = None,
) -> tuple[int, str, str]:
    try:
        proc = subprocess.run(
            cmd,
            cwd=REPO_ROOT,
            env=env,
            input=stdin_text,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
        return proc.returncode, proc.stdout, proc.stderr
    except subprocess.TimeoutExpired as exc:
        out = exc.stdout if isinstance(exc.stdout, str) else (exc.stdout or b"").decode("utf-8", "replace")
        err = exc.stderr if isinstance(exc.stderr, str) else (exc.stderr or b"").decode("utf-8", "replace")
        return 124, out, f"TIMEOUT after {timeout}s\n{err}"


def stop_proc(proc: subprocess.Popen[str] | None) -> None:
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=3.0)
    except subprocess.TimeoutExpired:
        proc.kill()
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            pass


def wait_for_tcp(host: str, port: int, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            with socket.create_connection((host, port), timeout=0.25):
                return True
        except OSError:
            time.sleep(0.1)
    return False


def summarize_output(stdout: str, stderr: str) -> str:
    combined = (stderr.strip() or stdout.strip()).splitlines()
    if not combined:
        return "(no output)"
    return " | ".join(line.strip() for line in combined[:3])


class SuiteResult:
    def __init__(self, name: str) -> None:
        self.name = name
        self.passed = 0
        self.failed: list[tuple[str, str]] = []
        self.skipped: list[tuple[str, str]] = []

    def ok(self, label: str, detail: str = "") -> None:
        self.passed += 1
        suffix = f" ({detail})" if detail else ""
        print(f"  [PASS] {label}{suffix}")

    def fail(self, label: str, detail: str) -> None:
        self.failed.append((label, detail))
        print(f"  [FAIL] {label}: {detail}")

    def skip(self, label: str, reason: str) -> None:
        self.skipped.append((label, reason))
        print(f"  [SKIP] {label}: {reason}")


def run_starters(cel_bin: Path, env: dict[str, str], timeout: float) -> SuiteResult:
    res = SuiteResult("starters")
    starters_root = EXAMPLES_DIR / "starters"
    projects = sorted(p for p in starters_root.iterdir() if p.is_dir())
    for proj in projects:
        rel = proj.relative_to(REPO_ROOT).as_posix()
        rc, out, err = run_cmd([str(cel_bin), "test", rel], env=env, timeout=timeout)
        if rc == 0:
            res.ok(rel)
        else:
            res.fail(rel, f"exit {rc}: {summarize_output(out, err)}")
    return res


def discover_standalone_targets() -> list[tuple[str, list[str]]]:
    targets: list[tuple[str, list[str]]] = []
    for cer in sorted(EXAMPLES_DIR.rglob("*.cer")):
        rel = cer.relative_to(EXAMPLES_DIR)
        rel_str = cer.relative_to(REPO_ROOT).as_posix()
        top = rel.parts[0]
        if top in EXCLUDED_TOP_DIRS or top in SERVER_DIR_NAMES:
            continue
        if "rejected" in rel.parts:
            continue
        if "guards" in rel.parts and rel_str not in PASSING_GUARD_FILES:
            continue

        text = cer.read_text(encoding="utf-8", errors="replace")
        if not MAIN_DEF_RE.search(text):
            continue

        top_dir = EXAMPLES_DIR / top
        has_cel_toml = (top_dir / "cel.toml").is_file()
        mod_match = MODULE_DECL_RE.search(text)

        if has_cel_toml and mod_match:
            proj_rel = top_dir.relative_to(REPO_ROOT).as_posix()
            targets.append((rel_str, ["run-project", proj_rel, mod_match.group(1)]))
        elif mod_match and (cer.parent != top_dir or len(list(cer.parent.glob("*.cer"))) > 1):
            mod_name = mod_match.group(1)
            depth = len(mod_name.split("."))
            if (top_dir / "src").is_dir() and cer.parent == (top_dir / "src") and depth == 1:
                proj_dir = top_dir
            elif depth > 1 and depth - 1 < len(cer.parents):
                proj_dir = cer.parents[depth - 1]
            else:
                proj_dir = cer.parent
            proj_rel = proj_dir.relative_to(REPO_ROOT).as_posix()
            targets.append((rel_str, ["run-project", proj_rel, mod_name]))
        else:
            targets.append((rel_str, ["run", rel_str]))

    return targets


def run_standalone(cel_bin: Path, env: dict[str, str], timeout: float) -> SuiteResult:
    res = SuiteResult("standalone")
    for label, args in discover_standalone_targets():
        rc, out, err = run_cmd([str(cel_bin), *args], env=env, timeout=timeout)
        if rc == 0:
            res.ok(label)
        else:
            if args[0] == "run-project" and label.endswith(".cer"):
                rc2, out2, err2 = run_cmd([str(cel_bin), "run", label], env=env, timeout=timeout)
                if rc2 == 0:
                    res.ok(label, "via cel run")
                    continue
            res.fail(label, f"exit {rc}: {summarize_output(out, err)}")
    return res


def run_servers(cel_bin: Path, env: dict[str, str], server_wait: float) -> SuiteResult:
    res = SuiteResult("servers")
    for label, args in SERVER_SPECS:
        proc = subprocess.Popen(
            [str(cel_bin), *args],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            time.sleep(server_wait)
            rc = proc.poll()
            if rc is None:
                res.ok(label, f"running cleanly after {server_wait:.1f}s")
            elif rc == 0:
                res.ok(label, "exited 0")
            else:
                out, err = proc.communicate(timeout=2.0)
                res.fail(label, f"exited early with {rc}: {summarize_output(out, err)}")
        finally:
            stop_proc(proc)
    return res


def run_negative(cel_bin: Path, env: dict[str, str], timeout: float) -> SuiteResult:
    res = SuiteResult("negative")
    guard_dir = EXAMPLES_DIR / "native-checks" / "guards"
    if guard_dir.is_dir():
        for cer in sorted(guard_dir.rglob("*.cer")):
            rel = cer.relative_to(REPO_ROOT).as_posix()
            if rel in PASSING_GUARD_FILES:
                continue
            rc, out, err = run_cmd([str(cel_bin), "run", rel], env=env, timeout=timeout)
            if rc != 0:
                res.ok(rel, f"rejected as expected (exit {rc})")
            else:
                res.fail(rel, "unexpectedly succeeded (exit 0)")

    remote_rejected_dirs = [
        EXAMPLES_DIR / "remote-ref" / "rejected",
        EXAMPLES_DIR / "remote-monitor" / "rejected",
        EXAMPLES_DIR / "remote-link" / "rejected",
    ]
    for base in remote_rejected_dirs:
        if not base.is_dir():
            continue
        for cer in sorted(base.rglob("*.cer")):
            rel = cer.relative_to(REPO_ROOT).as_posix()
            rc, out, err = run_cmd(
                [
                    str(cel_bin),
                    "run",
                    rel,
                    "--node",
                    "alpha@host-a",
                    "--connect",
                    "beta@host-b",
                    "--cookie-env",
                    "CEL_CHECK_UNSET",
                    "--check",
                ],
                env=env,
                timeout=timeout,
            )
            if rc != 0:
                res.ok(rel, f"rejected as expected (exit {rc})")
            else:
                res.fail(rel, "unexpectedly succeeded (exit 0)")
    return res


def run_watch_rebuild(cel_bin: Path, env: dict[str, str], timeout: float) -> SuiteResult:
    res = SuiteResult("watch-rebuild")
    label = "examples/watch-rebuild/src/main.cer"
    rc, out, err = run_cmd(
        [str(cel_bin), "run-project", "examples/watch-rebuild/src", "main", "--allow-port", "cel"],
        env=env,
        timeout=timeout,
    )
    if rc == 0:
        res.ok(label)
    else:
        res.fail(label, f"exit {rc}: {summarize_output(out, err)}")
    return res


def run_rust_nif(
    cel_bin: Path,
    env: dict[str, str],
    timeout: float,
    keep_artifacts: bool,
) -> SuiteResult:
    res = SuiteResult("rust-nif")
    nif_dir = EXAMPLES_DIR / "rust-nif"
    try:
        rc, out, err = run_cmd(
            [str(cel_bin), "compile", "examples/rust-nif"],
            env=env,
            timeout=max(timeout, 180.0),
        )
        if rc != 0:
            res.fail("examples/rust-nif (compile)", f"exit {rc}: {summarize_output(out, err)}")
            return res
        res.ok("examples/rust-nif (compile)")

        rc, out, err = run_cmd(
            [str(cel_bin), "run-project", "examples/rust-nif", "main", "--json"],
            env=env,
            timeout=timeout,
        )
        if rc == 0 and '"ucell"' in out and '"42"' in out:
            res.ok("examples/rust-nif (run-project)", '["ucell","42"]')
        elif rc == 0:
            res.fail("examples/rust-nif (run-project)", f"unexpected output: {summarize_output(out, err)}")
        else:
            res.fail("examples/rust-nif (run-project)", f"exit {rc}: {summarize_output(out, err)}")
    finally:
        if not keep_artifacts:
            for artifact in (nif_dir / "ebin", nif_dir / "native" / "fast_math" / "target"):
                if artifact.exists():
                    shutil.rmtree(artifact, ignore_errors=True)
    return res


def run_remote(
    cel_bin: Path,
    noded_bin: Path,
    env: dict[str, str],
    timeout: float,
) -> SuiteResult:
    res = SuiteResult("remote")
    noded_proc: subprocess.Popen[str] | None = None
    serve_proc: subprocess.Popen[str] | None = None

    try:
        # 1. Start cel-noded on default --local-dev discovery port 127.0.0.1:45369
        noded_proc = subprocess.Popen(
            [str(noded_bin), "--listen", "127.0.0.1:45369"],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        if not wait_for_tcp("127.0.0.1", 45369, timeout=5.0):
            rc = noded_proc.poll()
            out, err = ("", "")
            if rc is not None:
                out, err = noded_proc.communicate(timeout=2.0)
            res.fail("cel-noded", f"failed to listen on 127.0.0.1:45369 ({summarize_output(out, err)})")
            return res

        # 2. remote-ref (service.cer + client.cer, node-info.cer, flow-info.cer)
        serve_proc = subprocess.Popen(
            [
                str(cel_bin),
                "serve-node",
                "examples/remote-ref/service.cer",
                "--actor",
                "Counter",
                "--export",
                "counter",
                "--export-handler",
                "Add",
                "--export-handler",
                "Echo",
                "--export-handler",
                "Merge",
                "--export-handler",
                "Total",
                "--export-handler",
                "Mirror",
                "--node",
                "beta@127.0.0.1",
                "--accept",
                "alpha@127.0.0.1",
                "--local-dev",
            ],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        time.sleep(0.8)

        for rel in (
            "examples/remote-ref/client.cer",
            "examples/remote-ref/node-info.cer",
            "examples/remote-ref/flow-info.cer",
        ):
            rc, out, err = run_cmd(
                [
                    str(cel_bin),
                    "run",
                    rel,
                    "--node",
                    "alpha@127.0.0.1",
                    "--connect",
                    "beta@127.0.0.1",
                    "--local-dev",
                    "--json",
                ],
                env=env,
                timeout=timeout,
            )
            if rc == 0:
                res.ok(rel)
            else:
                res.fail(rel, f"exit {rc}: {summarize_output(out, err)}")

        res.skip("examples/remote-ref/client-lan.cer", "dual-host LAN variant")
        stop_proc(serve_proc)
        serve_proc = None

        # 3. remote-monitor (cancel.cer, node.cer, then client.cer with --max-requests 1)
        serve_proc = subprocess.Popen(
            [
                str(cel_bin),
                "serve-node",
                "examples/remote-monitor/service.cer",
                "--actor",
                "Worker",
                "--export",
                "worker",
                "--export-handler",
                "Ping",
                "--node",
                "beta@host-b",
                "--accept",
                "alpha@host-a",
                "--local-dev",
            ],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        time.sleep(0.8)

        for rel in (
            "examples/remote-monitor/cancel.cer",
            "examples/remote-monitor/node.cer",
        ):
            rc, out, err = run_cmd(
                [
                    str(cel_bin),
                    "run",
                    rel,
                    "--node",
                    "alpha@host-a",
                    "--connect",
                    "beta@host-b",
                    "--local-dev",
                    "--json",
                ],
                env=env,
                timeout=timeout,
            )
            if rc == 0:
                res.ok(rel)
            else:
                res.fail(rel, f"exit {rc}: {summarize_output(out, err)}")

        stop_proc(serve_proc)
        serve_proc = None

        # remote-monitor/client.cer expects the remote Worker to exit after 1 Ping and emit DOWN
        serve_proc = subprocess.Popen(
            [
                str(cel_bin),
                "serve-node",
                "examples/remote-monitor/service.cer",
                "--actor",
                "Worker",
                "--export",
                "worker",
                "--export-handler",
                "Ping",
                "--node",
                "beta@host-b",
                "--accept",
                "alpha@host-a",
                "--local-dev",
                "--max-requests",
                "1",
            ],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        time.sleep(0.8)

        rc, out, err = run_cmd(
            [
                str(cel_bin),
                "run",
                "examples/remote-monitor/client.cer",
                "--node",
                "alpha@host-a",
                "--connect",
                "beta@host-b",
                "--local-dev",
                "--json",
            ],
            env=env,
            timeout=timeout,
        )
        if rc == 0:
            res.ok("examples/remote-monitor/client.cer")
        else:
            res.fail("examples/remote-monitor/client.cer", f"exit {rc}: {summarize_output(out, err)}")

        stop_proc(serve_proc)
        serve_proc = None

        # 4. remote-link (target.cer + controller.cer via stdin Probe("beta@host-b"))
        serve_proc = subprocess.Popen(
            [
                str(cel_bin),
                "serve-node",
                "examples/remote-link/target.cer",
                "--actor",
                "Worker",
                "--export",
                "worker",
                "--export-handler",
                "Ping",
                "--node",
                "beta@host-b",
                "--accept",
                "alpha@host-a",
                "--local-dev",
                "--max-requests",
                "1",
            ],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        time.sleep(0.8)

        rc, out, err = run_cmd(
            [
                str(cel_bin),
                "serve",
                "examples/remote-link/controller.cer",
                "--actor",
                "Controller",
                "--node",
                "alpha@host-a",
                "--connect",
                "beta@host-b",
                "--local-dev",
            ],
            env=env,
            timeout=timeout,
            stdin_text='Probe("beta@host-b")\n',
        )
        if rc == 0:
            res.ok("examples/remote-link/controller.cer")
        else:
            res.fail("examples/remote-link/controller.cer", f"exit {rc}: {summarize_output(out, err)}")
    finally:
        stop_proc(serve_proc)
        stop_proc(noded_proc)

    return res


def parse_suites(raw: str | None) -> list[str]:
    if not raw:
        return list(ALL_SUITES)
    selected = [s.strip() for s in raw.split(",") if s.strip()]
    unknown = [s for s in selected if s not in ALL_SUITES]
    if unknown:
        raise ValueError(f"Unknown suites: {', '.join(unknown)}. Valid: {', '.join(ALL_SUITES)}")
    return selected


def main(argv: Iterable[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run end-to-end verification across Cel examples.")
    parser.add_argument("--cel", help="Path to cel binary (default: target/debug/cel or target/release/cel)")
    parser.add_argument("--noded", help="Path to cel-noded binary (default: target/debug/cel-noded or target/release/cel-noded)")
    parser.add_argument(
        "--only",
        help=f"Comma-separated subset of suites to run ({','.join(ALL_SUITES)})",
    )
    parser.add_argument("--timeout", type=float, default=30.0, help="Per-command timeout in seconds (default: 30)")
    parser.add_argument("--server-wait", type=float, default=1.5, help="Startup wait seconds for server smoke tests (default: 1.5)")
    parser.add_argument("--keep-artifacts", action="store_true", help="Keep rust-nif build artifacts after testing")
    args = parser.parse_args(list(argv) if argv is not None else None)

    suites = parse_suites(args.only)
    cel_bin = resolve_binary(args.cel, "cel")
    noded_bin = resolve_binary(args.noded, "cel-noded") if "remote" in suites else None
    env = build_env(cel_bin)

    print(f"Using cel: {cel_bin}")
    if noded_bin:
        print(f"Using cel-noded: {noded_bin}")

    results: list[SuiteResult] = []
    for suite in suites:
        print(f"\n=== Suite: {suite} ===")
        if suite == "starters":
            results.append(run_starters(cel_bin, env, args.timeout))
        elif suite == "standalone":
            results.append(run_standalone(cel_bin, env, args.timeout))
        elif suite == "servers":
            results.append(run_servers(cel_bin, env, args.server_wait))
        elif suite == "negative":
            results.append(run_negative(cel_bin, env, args.timeout))
        elif suite == "watch-rebuild":
            results.append(run_watch_rebuild(cel_bin, env, args.timeout))
        elif suite == "rust-nif":
            results.append(run_rust_nif(cel_bin, env, args.timeout, args.keep_artifacts))
        elif suite == "remote":
            assert noded_bin is not None
            results.append(run_remote(cel_bin, noded_bin, env, args.timeout))

    total_pass = sum(r.passed for r in results)
    total_fail = sum(len(r.failed) for r in results)
    total_skip = sum(len(r.skipped) for r in results)

    print("\n=== Summary ===")
    for r in results:
        print(f"  {r.name:15s}: {r.passed} passed, {len(r.failed)} failed, {len(r.skipped)} skipped")
    print(f"  {'TOTAL':15s}: {total_pass} passed, {total_fail} failed, {total_skip} skipped")

    if total_fail > 0:
        print("\nFailures:")
        for r in results:
            for label, detail in r.failed:
                print(f"  - [{r.name}] {label}: {detail}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
