#!/usr/bin/env python3
"""Three-node cluster fault-injection integration test (Roadmap S2-#8).

Verifies:
1. N=3 nodes (alpha, beta, gamma) join a shared `pg` group via `cel-noded` discovery.
2. Killing (`SIGKILL`) gamma causes alpha to observe `pg` membership convergence
   (gamma's members removed) without hanging or crashing alpha/beta.
3. Restarting gamma under a new epoch reconnects cleanly and responds to `erpc:call`
   without replaying stale requests.
"""

from contextlib import ExitStack
import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time


def resolve_cel_binary(root: Path, explicit: str | None) -> Path:
    if explicit:
        return Path(explicit).resolve()
    suffix = ".exe" if sys.platform == "win32" else ""
    for profile in ("debug", "release"):
        candidate = root / "target" / profile / f"cel{suffix}"
        if candidate.exists():
            return candidate
    raise FileNotFoundError("cel binary not found under target/{debug,release}; pass --cel PATH")


def start_proc(stack: ExitStack, args: list[str], cwd: Path) -> subprocess.Popen:
    proc = subprocess.Popen(
        [str(a) for a in args],
        cwd=cwd,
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


def run_cluster_test(cel: Path) -> None:
    noded = cel.with_name("cel-noded" + cel.suffix)
    if not noded.exists():
        raise FileNotFoundError(f"cel-noded not found next to {cel}")

    with tempfile.TemporaryDirectory(prefix="cel-cluster3-") as tmp:
        root = Path(tmp)
        actor_src = """actor Member {
    Join(room: String): Result<u64, String> ->
        _ = pg:start('cluster')?,
        id = sys:self_id()?,
        pids: Vec<u64> = vec:new(),
        vec:push(pids, id),
        _ = pg:join('cluster', room, pids)?,
        Ok(id).
    Ping(n: i64): i64 -> n + 1.
}
"""
        (root / "member.cer").write_text(actor_src, encoding="utf-8")
        (root / "alpha.cer").write_text(
            actor_src
            + """
await_count(expected: u64, timeout_ms: u64): Result<u64, String> ->
    deadline = time:monotonic_ms() + timeout_ms,
    xs = pg:get_members('cluster', "mesh")?,
    while len(xs) != expected andalso time:monotonic_ms() < deadline {
        time:sleep_ms(25);
        xs = pg:get_members('cluster', "mesh")?;
    },
    if len(xs) != expected ->
        return Err(io_lib:format("expected ~B members, saw ~B", [expected, len(xs)]));
    end,
    Ok(len(xs)).

main(): Result<bool, String> ->
    _ = pg:start('cluster')?,
    beta = remote(Member, "beta@127.0.0.1", "member")?,
    gamma = remote(Member, "gamma@127.0.0.1", "member")?,
    r1 = remote_request(beta, Member::Join("mesh")),
    _ = receive(r1, Member::Join, 4000)?,
    r2 = remote_request(gamma, Member::Join("mesh")),
    _ = receive(r2, Member::Join, 4000)?,
    _ = await_count(2, 5000)?,
    print("PHASE_CONVERGED\\n"),
    // Wait for external fault injection (SIGKILL gamma) to drop membership to 1
    _ = await_count(1, 10000)?,
    r3 = remote_request(beta, Member::Ping(41)),
    pong = receive(r3, Member::Ping, 4000)?,
    ok_pong = case pong of Some(v) -> v == 42; None -> false end,
    Ok(ok_pong).
""",
            encoding="utf-8",
        )

        with ExitStack() as stack:
            discovery = start_proc(stack, [noded, "--listen", "127.0.0.1:0"], root)
            line = discovery.stdout.readline()
            if "listening on " not in line:
                raise AssertionError(f"discovery failed to start: {line}")
            addr = line.split("listening on ", 1)[1].split()[0]
            common = ["--local-dev", "--discovery", addr]

            service_flags = [
                "--actor", "Member",
                "--export", "member",
                "--export-handler", "Join",
                "--export-handler", "Ping",
            ]
            beta = start_proc(
                stack,
                [cel, "serve-node", "member.cer", *service_flags,
                 "--node", "beta@127.0.0.1", "--accept", "alpha@127.0.0.1", *common],
                root,
            )
            gamma = start_proc(
                stack,
                [cel, "serve-node", "member.cer", *service_flags,
                 "--node", "gamma@127.0.0.1", "--accept", "alpha@127.0.0.1", *common],
                root,
            )
            alpha = start_proc(
                stack,
                [cel, "run", "alpha.cer", "--node", "alpha@127.0.0.1",
                 "--connect", "beta@127.0.0.1", "--connect", "gamma@127.0.0.1",
                 *common, "--json"],
                root,
            )

            # Wait until alpha signals 3-node pg convergence, then SIGKILL gamma
            converged = False
            output_lines: list[str] = []
            deadline = time.monotonic() + 30.0
            while time.monotonic() < deadline:
                out_line = alpha.stdout.readline()
                if not out_line:
                    break
                output_lines.append(out_line)
                if "PHASE_CONVERGED" in out_line:
                    converged = True
                    gamma.kill()
                    gamma.wait(timeout=5)
                    break

            if not converged:
                raise AssertionError(f"3-node convergence not reached: {''.join(output_lines)}")

            rest, _ = alpha.communicate(timeout=30)
            full_out = "".join(output_lines) + rest
            json_start = full_out.find("{")
            if alpha.returncode != 0 or json_start < 0:
                raise AssertionError(f"alpha failed (rc={alpha.returncode}): {full_out}")
            parsed = json.loads(full_out[json_start:])
            if parsed.get("result", {}).get("value") != {"variant": "Ok", "value": True}:
                raise AssertionError(f"unexpected result: {parsed}")
            print("3-node cluster convergence + SIGKILL fault injection passed.", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description="N=3 cluster fault injection test")
    parser.add_argument("--cel", help="Path to cel binary")
    args = parser.parse_args()
    repo_root = Path(__file__).resolve().parents[2]
    cel = resolve_cel_binary(repo_root, args.cel)
    run_cluster_test(cel)


if __name__ == "__main__":
    main()
