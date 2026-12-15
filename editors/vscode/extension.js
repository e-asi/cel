// Zero-dependency VS Code extension for Cel: LSP bootstrap, CLI commands, status bar, and version check.
const vscode = require("vscode");
const { spawn } = require("child_process");

const MIN_CEL_VERSION = "1.0.0";
let lspProc = null;

function getCelConfig() {
  const cfg = vscode.workspace.getConfiguration("cel");
  return {
    bin: cfg.get("lsp.path", "cel"),
    extra: cfg.get("lsp.extraArgs", []),
    backendObservability: cfg.get("backendObservability", true),
  };
}

function getWorkspaceRoot() {
  return vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
}

function runCelCommand(subArgs, output, statusBar) {
  const { bin, backendObservability } = getCelConfig();
  const cwd = getWorkspaceRoot();
  const env = { ...process.env };
  if (backendObservability) {
    env.CEL_BACKEND_OBSERVABILITY = "1";
  }

  output.show(true);
  output.appendLine(`> ${bin} ${subArgs.join(" ")}`);

  const child = spawn(bin, subArgs, { cwd, env, stdio: ["ignore", "pipe", "pipe"] });
  let combined = "";
  const onData = (chunk) => {
    const text = chunk.toString();
    combined += text;
    output.append(text);
    const m = text.match(/cranelift-jit|interpreter|vm/i);
    if (m && statusBar) {
      statusBar.text = `$(zap) Cel: ${m[0].toLowerCase()}`;
    }
  };
  child.stdout.on("data", onData);
  child.stderr.on("data", onData);
  child.on("close", (code) => {
    output.appendLine(`[exit ${code}]\n`);
    if (code !== 0) {
      vscode.window.showWarningMessage(`Cel command exited with code ${code}. See "Cel" output channel.`);
    }
  });
  child.on("error", (err) => {
    output.appendLine(`[error] ${err.message}\n`);
    vscode.window.showErrorMessage(`Failed to run '${bin}': ${err.message}`);
  });
}

function checkCelVersion(bin, output) {
  const probe = spawn(bin, ["--version"], { stdio: ["ignore", "pipe", "pipe"] });
  let out = "";
  probe.stdout.on("data", (d) => (out += d.toString()));
  probe.on("error", () => {
    vscode.window.showWarningMessage(
      `Cel executable '${bin}' not found in PATH. Configure "cel.lsp.path" (requires cel >= ${MIN_CEL_VERSION}).`
    );
  });
  probe.on("close", (code) => {
    if (code === 0 && out.trim()) {
      output.appendLine(`Detected ${out.trim()}`);
    }
  });
}

function activate(context) {
  const { bin, extra } = getCelConfig();
  const root = getWorkspaceRoot();
  const output = vscode.window.createOutputChannel("Cel");
  context.subscriptions.push(output);

  const statusBar = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  statusBar.text = "$(zap) Cel: auto";
  statusBar.tooltip = "Cel execution backend (click to run Cel: Check)";
  statusBar.command = "cel.check";
  statusBar.show();
  context.subscriptions.push(statusBar);

  checkCelVersion(bin, output);

  // Command palette: Cel: Run / Check / Test / Fmt
  context.subscriptions.push(
    vscode.commands.registerCommand("cel.run", () => {
      const file = vscode.window.activeTextEditor?.document.uri.fsPath;
      if (!file) {
        vscode.window.showInformationMessage("Open a .cer file to run.");
        return;
      }
      runCelCommand(["run", file], output, statusBar);
    }),
    vscode.commands.registerCommand("cel.check", () => {
      const target = root || vscode.window.activeTextEditor?.document.uri.fsPath;
      if (!target) {
        vscode.window.showInformationMessage("Open a Cel workspace or .cer file to check.");
        return;
      }
      runCelCommand(["check", target], output, statusBar);
    }),
    vscode.commands.registerCommand("cel.test", () => {
      const target = root || vscode.window.activeTextEditor?.document.uri.fsPath;
      if (!target) {
        vscode.window.showInformationMessage("Open a Cel workspace or .cer file to test.");
        return;
      }
      runCelCommand(["test", target], output, statusBar);
    }),
    vscode.commands.registerCommand("cel.fmt", () => {
      const file = vscode.window.activeTextEditor?.document.uri.fsPath;
      if (!file) {
        vscode.window.showInformationMessage("Open a .cer file to format.");
        return;
      }
      runCelCommand(["fmt", "--write", file], output, statusBar);
    })
  );

  // Launch `cel lsp`
  const lspArgs = ["lsp", ...(root ? ["--root", root] : []), ...extra];
  try {
    const { LanguageClient, TransportKind } = require("vscode-languageclient/node");
    const client = new LanguageClient(
      "cel-lsp",
      "Cel Language Server",
      { command: bin, args: lspArgs, transport: TransportKind.stdio },
      { documentSelector: [{ scheme: "file", language: "cel" }] }
    );
    client.start();
    context.subscriptions.push({ dispose: () => client.stop() });
  } catch (_) {
    output.appendLine(`Launching fallback stdio probe: ${bin} ${lspArgs.join(" ")}`);
    lspProc = spawn(bin, lspArgs, { stdio: ["pipe", "pipe", "pipe"] });
    lspProc.stderr.on("data", (d) => output.append(d.toString()));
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
