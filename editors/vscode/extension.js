// Minimal zero-dependency VS Code LSP bootstrap for `cel lsp`.
const vscode = require("vscode");
const { spawn } = require("child_process");

let lspProc = null;

function activate(context) {
  const cfg = vscode.workspace.getConfiguration("cel.lsp");
  const bin = cfg.get("path", "cel");
  const extra = cfg.get("extraArgs", []);
  const root = vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
  const args = ["lsp", ...(root ? ["--root", root] : []), ...extra];

  // If `vscode-languageclient` is installed, prefer it; otherwise expose a clear command.
  try {
    const { LanguageClient, TransportKind } = require("vscode-languageclient/node");
    const client = new LanguageClient(
      "cel-lsp",
      "Cel Language Server",
      { command: bin, args, transport: TransportKind.stdio },
      { documentSelector: [{ scheme: "file", language: "cel" }] }
    );
    client.start();
    context.subscriptions.push({ dispose: () => client.stop() });
  } catch (_) {
    const out = vscode.window.createOutputChannel("Cel LSP");
    out.appendLine(`Launching fallback stdio probe: ${bin} ${args.join(" ")}`);
    lspProc = spawn(bin, args, { stdio: ["pipe", "pipe", "pipe"] });
    lspProc.stderr.on("data", (d) => out.append(d.toString()));
    context.subscriptions.push({
      dispose: () => {
        if (lspProc && !lspProc.killed) lspProc.kill();
      },
    });
  }
}

function deactivate() {
  if (lspProc && !lspProc.killed) {
    lspProc.kill();
  }
}

module.exports = { activate, deactivate };
