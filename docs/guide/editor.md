# 编辑器与 IDE 集成指南

Cel 工具链内置完整的 Language Server（`cel lsp`）以及与词法器 `celc-lexer` 单源同步的语法导出器（`cel grammar --textmate`），支持 VS Code、IntelliJ IDEA、Neovim 与 Helix。

## 1. 支持的 LSP 能力

- `textDocument/publishDiagnostics`（实时语法/语义诊断，含 `didOpen` / `didChange` / `didSave`）
- `textDocument/completion`（关键字、本地符号、跨模块及标准库导出补全）
- `textDocument/definition`（本地与跨模块跳转定义）
- `textDocument/hover`（函数签名与 `///` 文档注释悬停）
- `textDocument/documentSymbol` 与 `workspace/symbol`（单文件与工作区符号大纲）
- `textDocument/references` 与 `textDocument/rename`（工作区引用查找与安全重命名）
- `textDocument/signatureHelp`（函数调用参数签名提示）
- `textDocument/formatting`（无损格式化）

## 2. 同步 TextMate 语法

词法关键字变更后，只需运行以下命令即可重新生成与 `celc-lexer` 100% 一致的 TextMate 语法文件：

```bash
cel grammar --textmate > editors/shared/cel.tmLanguage.json
```

## 3. VS Code

使用 `editors/vscode/` 目录（见 `editors/vscode/package.json`），确保 `cel` 可执行文件在 `PATH` 中，或在设置中配置 `cel.lsp.path`。

## 4. IntelliJ IDEA / JetBrains

见 `editors/idea/README.md`，通过 TextMate Bundles 加载 `editors/shared/`，并通过 LSP4IJ 配置 `cel lsp --root $PROJECT_DIR$`。

## 5. Neovim (`nvim-lspconfig`)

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

## 6. Helix (`languages.toml`)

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
