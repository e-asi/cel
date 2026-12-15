#!/usr/bin/env python3
"""End-to-end stdio LSP smoke test and editor plugin manifest validation (S10-#70).

Spawns `cel lsp` over stdio and verifies:
  1. initialize -> capabilities returned
  2. initialized + textDocument/didOpen -> publishDiagnostics received
  3. textDocument/definition -> resolves local function definition
  4. textDocument/hover -> returns hover contents
  5. textDocument/completion -> returns completion items
  6. textDocument/formatting -> returns formatting edits
  7. shutdown -> exit cleanly (rc == 0)
Also validates `editors/vscode/package.json`, `editors/vscode/extension.js` (if node is installed),
and `editors/idea/src/main/resources/META-INF/plugin.xml`.
"""
import argparse
import json
import shutil
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path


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


def send_lsp(proc: subprocess.Popen, payload: dict) -> None:
    body = json.dumps(payload).encode("utf-8")
    header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
    assert proc.stdin is not None
    proc.stdin.write(header + body)
    proc.stdin.flush()


def read_lsp(proc: subprocess.Popen) -> dict:
    assert proc.stdout is not None
    content_length = None
    while True:
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError("Unexpected EOF reading LSP header")
        line_str = line.decode("ascii", errors="replace").strip()
        if line_str == "":
            break
        if line_str.lower().startswith("content-length:"):
            content_length = int(line_str.split(":", 1)[1].strip())
    if content_length is None:
        raise RuntimeError("Missing Content-Length header in LSP response")
    body = proc.stdout.read(content_length)
    return json.loads(body.decode("utf-8"))


def read_until_id(proc: subprocess.Popen, expected_id: int, notifications: list[dict]) -> dict:
    while True:
        msg = read_lsp(proc)
        if msg.get("id") == expected_id:
            return msg
        notifications.append(msg)


def check_editor_manifests() -> None:
    pkg_path = Path("editors/vscode/package.json")
    pkg = json.loads(pkg_path.read_text(encoding="utf-8"))
    cmds = {c["command"] for c in pkg.get("contributes", {}).get("commands", [])}
    required_cmds = {"cel.run", "cel.check", "cel.test", "cel.fmt"}
    missing = required_cmds - cmds
    if missing:
        raise RuntimeError(f"VS Code package.json missing commands: {sorted(missing)}")

    node = shutil.which("node")
    if node:
        res = subprocess.run([node, "--check", "editors/vscode/extension.js"], capture_output=True, text=True)
        if res.returncode != 0:
            raise RuntimeError(f"extension.js syntax error: {res.stderr.strip()}")

    plugin_xml = Path("editors/idea/src/main/resources/META-INF/plugin.xml")
    tree = ET.parse(plugin_xml)
    if tree.getroot().tag != "idea-plugin":
        raise RuntimeError("IDEA plugin.xml root tag must be <idea-plugin>")

    print("PASS editor manifests: VS Code commands/syntax & IDEA plugin.xml valid")


def run_lsp_smoke(cel_bin: str) -> None:
    root = Path.cwd().resolve()
    proc = subprocess.Popen(
        [cel_bin, "lsp", "--root", str(root)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    notifications: list[dict] = []
    try:
        send_lsp(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"processId": None, "rootUri": root.as_uri(), "capabilities": {}},
            },
        )
        init_resp = read_until_id(proc, 1, notifications)
        caps = init_resp.get("result", {}).get("capabilities", {})
        if not caps.get("definitionProvider") or not caps.get("hoverProvider"):
            raise RuntimeError(f"Unexpected LSP capabilities: {caps}")

        send_lsp(proc, {"jsonrpc": "2.0", "method": "initialized", "params": {}})

        sample_uri = (root / "examples/starters/cli-tool/src/cli_tool.cer").as_uri()
        sample_text = (
            "module smoke_mod.\n"
            "export [main/0, helper/1].\n"
            "/// Adds one.\n"
            "helper(x: i64): i64 -> x + 1.\n"
            "main(): i64 -> helper(41).\n"
        )
        send_lsp(
            proc,
            {
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": sample_uri,
                        "languageId": "cel",
                        "version": 1,
                        "text": sample_text,
                    }
                },
            },
        )

        # Definition on `helper(41)` at line 4, col 16
        send_lsp(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "textDocument/definition",
                "params": {"textDocument": {"uri": sample_uri}, "position": {"line": 4, "character": 16}},
            },
        )
        def_resp = read_until_id(proc, 2, notifications)
        if not def_resp.get("result"):
            raise RuntimeError(f"definition returned empty result: {def_resp}")

        # Hover on `helper`
        send_lsp(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 3,
                "method": "textDocument/hover",
                "params": {"textDocument": {"uri": sample_uri}, "position": {"line": 4, "character": 16}},
            },
        )
        hover_resp = read_until_id(proc, 3, notifications)
        if not hover_resp.get("result"):
            raise RuntimeError(f"hover returned empty result: {hover_resp}")

        # Completion
        send_lsp(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 4,
                "method": "textDocument/completion",
                "params": {"textDocument": {"uri": sample_uri}, "position": {"line": 4, "character": 18}},
            },
        )
        comp_resp = read_until_id(proc, 4, notifications)
        if not isinstance(comp_resp.get("result"), list) or not comp_resp["result"]:
            raise RuntimeError(f"completion returned empty result: {comp_resp}")

        # Formatting
        send_lsp(
            proc,
            {
                "jsonrpc": "2.0",
                "id": 5,
                "method": "textDocument/formatting",
                "params": {"textDocument": {"uri": sample_uri}, "options": {"tabSize": 4, "insertSpaces": True}},
            },
        )
        fmt_resp = read_until_id(proc, 5, notifications)
        if "result" not in fmt_resp:
            raise RuntimeError(f"formatting failed: {fmt_resp}")

        # Shutdown & exit
        send_lsp(proc, {"jsonrpc": "2.0", "id": 6, "method": "shutdown", "params": None})
        _ = read_until_id(proc, 6, notifications)
        send_lsp(proc, {"jsonrpc": "2.0", "method": "exit", "params": None})
        rc = proc.wait(timeout=5)
        if rc != 0:
            raise RuntimeError(f"cel lsp exited with code {rc}")

        diag_notes = [n for n in notifications if n.get("method") == "textDocument/publishDiagnostics"]
        if not diag_notes:
            raise RuntimeError("No publishDiagnostics notification received after didOpen")

        print(
            f"PASS lsp smoke: initialize, didOpen ({len(diag_notes)} diag), "
            f"definition, hover, completion ({len(comp_resp['result'])} items), formatting, shutdown"
        )
    finally:
        if proc.poll() is None:
            proc.kill()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--cel", default=None, help="Path to cel binary")
    args = ap.parse_args()
    check_editor_manifests()
    run_lsp_smoke(resolve_cel_bin(args.cel))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
