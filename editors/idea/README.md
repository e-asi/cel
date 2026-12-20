# Cel for IntelliJ IDEA / JetBrains IDEs

IntelliJ IDEA 与所有 JetBrains IDE（CLion / RustRover 等）支持两种接入方式：直接构建安装完整插件包，或零构建通过 TextMate Bundle + LSP4IJ 手动接入。

插件提供：

- **语法高亮**：内置从 `editors/shared` 同步的 TextMate grammar（与 `celc-lexer` 单源），自动注册到 IDE 的 TextMate Bundles 插件，无需手动导入。
- **LSP 集成（需 LSP4IJ）**：自动拉起 `cel lsp --root <项目目录>`（stdio JSON-RPC 2.0），支持诊断、补全、跳转定义、hover、文档/工作区符号、引用、重命名、signature help、格式化。
- **本地跳转（不依赖 LSP）**：插件内置轻量符号索引，支持 Ctrl+Click / Go to Declaration 跳到同文件（或项目内其它 `.cer` 文件）的类型、struct 字段、enum 变体、actor 状态与 handler、函数和常量声明；同文件内优先，跨文件按同目录优先匹配。`cel lsp` 未构建时也能用。
- **CLI 动作**（Tools 菜单 / 编辑器右键 / 项目视图右键）：`Run Cel File`（`cel run`）、`Check Cel Project / File`（`cel check`）、`Run Cel Tests`（`cel test .`）、`Format Cel File`（`cel fmt --write`）。
- **Cel 路径设置**：**Settings -> Languages & Frameworks -> Cel**，默认 `cel`（按 `PATH` 查找），也可填 `cel`/`cel.exe` 的绝对路径或所在目录；未配置时还会尝试 `<项目>/target/release/cel(.exe)` 和 `target/debug/cel(.exe)`。找不到可执行文件时会弹出通知并提供 “Open Settings”。
- **文件类型**：插件注册了 `Cel` 语言与 `Cel` 文件类型（`*.cer;*.cel`），并在项目启动时清理历史上 “Ignore extension” 留下的 `*.cer/*.cel -> 纯文本` 关联，避免编辑器继续显示 “Plugins supporting *.cer files found” 横幅。
- **Erlang 同款配色**：高亮使用的属性键直接复用 Erlang 插件的 `ERL_*` 键（`ERL_KEYWORD`、`ERL_STRING`、`ERL_COMMENT`、`ERL_ATOM`、`ERL_MACRO`、`ERL_FUNCTION`、`ERL_FUNCTION_CALL`、`ERL_MODULE_REF`、`ERL_TYPE`/`ERL_BUILT_IN_TYPE`、`ERL_OP_SIGN`、`ERL_ATTRIBUTE`），颜色跟随当前主题里的 Erlang 配色，主题未定义时回退到与 Erlang 插件相同的默认键。

## 方式 A：构建完整插件包（Gradle Wrapper）

前置：JDK 21（IDEA 自带的 JBR 即可）、能访问 Maven Central / Gradle Plugin Portal / JetBrains Marketplace 的网络。

```bash
cd editors/idea
./gradlew buildPlugin
```

- `./gradlew` 会优先使用本机 `gradle`，否则自动下载并缓存 Gradle 8.10.2 到 `$GRADLE_USER_HOME`。
- 默认目标平台为 IntelliJ IDEA Community `2025.2.6`；如本机已安装 IDEA，可设 `CEL_IDEA_HOME=/path/to/IDEA` 复用本地 IDE，避免下载平台包。
- 构建后生成 `build/distributions/cel-idea-plugin-1.0.0-rc.1.zip`（版本号与 `Cargo.toml` 同步）。
- 若本机需要代理，可追加 `-Dhttps.proxyHost=... -Dhttps.proxyPort=... -Dhttp.proxyHost=... -Dhttp.proxyPort=...`。
- 在 Windows Git Bash 下构建时，把 `JAVA_HOME` 指向 IDEA 的 `jbr` 目录并把 `$JAVA_HOME/bin` 加入 `PATH`。

安装：

1. 在 **Settings -> Plugins -> Marketplace** 安装 **LSP4IJ**（若离线，可安装随附的 `lsp4ij-0.21.0.zip`）。
2. **Settings -> Plugins -> ⚙ -> Install Plugin from Disk...**，选择 `build/distributions/cel-idea-plugin-1.0.0-rc.1.zip`。
3. 重启 IDE。打开 `.cer` / `.cel` 文件即可看到高亮；若已安装 LSP4IJ，`Cel Language Server` 会自动启动。

## 方式 B：零构建快速配置

不构建插件时，用 IDE 内置 TextMate Bundles + LSP4IJ 手动配置：

1. **语法高亮**：**Settings -> Editor -> TextMate Bundles**，点击 `+`，选择本仓库的 `editors/shared/` 目录（现为带 `package.json` 的标准 VS Code/TextMate bundle）。
2. **语言服务器（LSP4IJ）**：
   - 在 Marketplace 安装 **LSP4IJ**（Red Hat 出品）。
   - **Settings -> Languages & Frameworks -> Language Servers**，新增：
     - **Name**: `Cel LSP`
     - **Command**: `cel lsp --root $PROJECT_DIR$`
     - **File name patterns**: `*.cer;*.cel`
3. **CLI 动作（External Tools）**：在 **Settings -> Tools -> External Tools** 添加 `cel run $FilePath$`、`cel check $ProjectFileDir$`、`cel test $ProjectFileDir$`。

## 关于语言服务器（`cel lsp`）

- 语言服务器是 `cel` 编译器 CLI 的内置子命令（`src/cel-eval/src/lsp_cli.rs`），不是独立服务；协议为 **JSON-RPC 2.0 over stdio（`Content-Length` 帧）**。
- 启动：`cel lsp [--root DIR]`；IDE 的 LSP 客户端（LSP4IJ / VS Code 插件 / Neovim 的 `vim.lsp` / Helix）负责把子进程的 stdin/stdout 接到编辑器。
- 已实现方法：`initialize`、`initialized`、`shutdown`、`exit`、`textDocument/didOpen`、`didChange`、`didSave`、`didClose`、`completion`、`definition`、`hover`、`documentSymbol`、`workspace/symbol`、`references`、`rename`、`signatureHelp`、`formatting`；诊断通过 `textDocument/publishDiagnostics` 推送（语法 + 链接后的语义/所有权/Actor 检查 + legacy lint）。
- 插件中的 `CelLanguageServerFactory` 只做三件事：定位可执行文件（`Settings -> Languages & Frameworks -> Cel` 或 `PATH` 中的 `cel`）→ 组装命令 `cel lsp --root <project.basePath>` → 通过 LSP4IJ 的 `OSProcessStreamConnectionProvider` 启动并做失败告警。
- 自检：`python3 tests/integration/lsp_smoke.py --cel <cel 可执行文件>` 会直接以 stdio 冒烟测试 `initialize → didOpen → definition → hover → completion → formatting → shutdown`。
