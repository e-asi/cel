# 编辑器与 IDE 集成指南

Cel 工具链内置完整的 Language Server（`cel lsp`）以及与词法器 `celc-lexer` 单源同步的语法导出器（`cel grammar --textmate`），支持 VS Code、IntelliJ IDEA、Neovim 与 Helix。

## 1. 版本策略与最低要求

- **插件版本跟随编译器**：`editors/vscode/package.json` 与 `editors/idea/build.gradle.kts` 的版本号与 `cel --version`（当前 `1.0.0-rc.1`）保持同步。
- **最低 `cel` 版本**：需要 `cel >= 1.0.0`（支持 `cel lsp` 完整能力与 `cel grammar --textmate`）。启动时若 `PATH` 中未找到 `cel`，插件会在输出面板与通知栏给出明确告警并提示配置 `cel.lsp.path`。

## 2. 支持的 LSP 能力

- `textDocument/publishDiagnostics`（实时语法/语义诊断 + `cel-lint` 遗留语法告警，覆盖 `didOpen` / `didChange` / `didSave`）
- `textDocument/completion`（关键字、本地符号、跨模块及标准库导出补全）
- `textDocument/definition`（本地与跨模块跳转定义）
- `textDocument/hover`（函数签名与 `///` 文档注释悬停）
- `textDocument/documentSymbol` 与 `workspace/symbol`（单文件与工作区符号大纲）
- `textDocument/references` 与 `textDocument/rename`（工作区引用查找与安全重命名）
- `textDocument/signatureHelp`（函数调用参数签名提示）
- `textDocument/formatting`（无损格式化）

## 3. 同步 TextMate 语法

词法关键字变更后，运行以下命令即可重新生成与 `celc-lexer` 100% 一致的 TextMate 语法文件（CI 门禁 `tests/integration/starters.py --check-grammar` 会自动校验零漂移）：

```bash
cel grammar --textmate > editors/shared/cel.tmLanguage.json
```

## 4. VS Code

- **命令面板**：内置 `Cel: Run Current File`、`Cel: Check Project / File`、`Cel: Run Tests`、`Cel: Format Current File`，结果输出到 `Cel` 输出通道，状态栏实时显示当前执行后端（`CEL_BACKEND_OBSERVABILITY=1`）。
- **打包 `.vsix`**：
  ```bash
  cd editors/vscode
  npm run lint
  npm run package   # 生成 cel-lang-1.0.0-rc.1.vsix
  code --install-extension cel-lang-1.0.0-rc.1.vsix
  ```
- **常见设置**：在 `settings.json` 中可配置 `cel.lsp.path`、`cel.lsp.extraArgs` 与 `cel.backendObservability`。

## 5. IntelliJ IDEA / JetBrains

```bash
cd editors/idea
./gradlew buildPlugin
# 产物：editors/idea/build/distributions/cel-idea-plugin-1.0.0-rc.1.zip
```

1. 在 **Settings -> Plugins -> Marketplace** 安装 **LSP4IJ**（或离线安装 `lsp4ij-0.21.0.zip`）。
2. **Settings -> Plugins -> ⚙ -> Install Plugin from Disk...** 选择上面的 zip，重启 IDE。
3. 插件自动注册 TextMate 语法高亮（`editors/shared` 单源同步）、拉起 `cel lsp --root <project>`（LSP4IJ 可选依赖），并在 **Tools** 菜单与右键菜单提供 `Run Cel File` / `Check Cel Project / File` / `Run Cel Tests` / `Format Cel File` 动作。
4. 找不到 `cel` 时在 **Settings -> Languages & Frameworks -> Cel** 配置可执行文件路径（默认按 `PATH` 查找 `cel`）。
5. 不想构建插件时，也可手动把 `editors/shared/` 导入 **Settings -> Editor -> TextMate Bundles**，并在 **Settings -> Languages & Frameworks -> Language Servers** 新增 `cel lsp --root $PROJECT_DIR$`（`*.cer;*.cel`）。详见 `editors/idea/README.md`。

## 6. Neovim (`nvim-lspconfig`) 与 Helix

### Neovim
```lua
vim.api.nvim_create_autocmd("FileType", {
  pattern = { "cel", "cer" },
  callback = function()
    vim.lsp.start({
      name = "cel-lsp",
      cmd = { "cel", "lsp" },
      root_dir = vim.fs.root(0, { "cel.config", "ucell.config", ".git" }),
    })
  end,
})
```

### Helix (`languages.toml`)
```toml
[[language]]
name = "cel"
scope = "source.cel"
file-types = ["cer", "cel"]
language-servers = ["cel-lsp"]

[language-server.cel-lsp]
command = "cel"
args = ["lsp"]
```

## 7. 发布检查清单（Marketplace / JetBrains Marketplace）

1. 运行 `cel grammar --textmate > editors/shared/cel.tmLanguage.json` 并通过 `python3 tests/integration/starters.py --check-grammar`。
2. 运行端到端 LSP 冒烟与插件清单校验：`python3 tests/integration/lsp_smoke.py --cel target/debug/cel`。
3. 核对 `editors/vscode/package.json`、`editors/idea/build.gradle.kts` 与 `Cargo.toml` 版本一致。
4. 打包 `.vsix`（`vsce package`）与 IDEA 插件压缩包（`gradle buildPlugin`）并随 GitHub Release 附件上传。

## 8. 常见问题排查

- **无补全或跳转**：检查 `Cel` 输出通道确认 `cel lsp` 已启动，且工作区根目录包含 `cel.config`。
- **高亮缺失新关键字**：重新执行 `cel grammar --textmate > editors/shared/cel.tmLanguage.json` 并重载窗口。
- **状态栏始终显示 `auto`**：确认 `cel.backendObservability` 为 `true`，并执行一次 `Cel: Run` 或 `Cel: Test`。
