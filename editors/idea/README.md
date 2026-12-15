# Cel for IntelliJ IDEA / JetBrains IDEs

IntelliJ IDEA 与所有 JetBrains IDE（CLion / RustRover / Fleet）可通过共享 TextMate 语法包 + LSP4IJ 直接接入 `cel lsp`。

## 1. 语法高亮（TextMate Bundle）

1. 打开 **Settings -> Editor -> TextMate Bundles**。
2. 点击 `+`，选择本仓库的 `editors/shared/` 目录（内含 `cel.tmLanguage.json`，与 `celc-lexer` 单源同步）。
3. 确认 `.cer` 与 `.cel` 扩展名映射到 `source.cel`。

## 2. 语言服务器（LSP4IJ）

1. 在 Marketplace 安装 **LSP4IJ** 插件。
2. 打开 **Settings -> Languages & Frameworks -> Language Servers**，点击 `+` 新增：
   - **Name**: `Cel LSP`
   - **Command**: `cel lsp --root $PROJECT_DIR$`
   - **File name patterns**: `*.cer;*.cel`
3. 启用后即可获得实时诊断、补全、跳转定义、悬停文档、引用查找、重命名、签名提示、文档/工作区符号与保存格式化。
