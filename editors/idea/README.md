# Cel for IntelliJ IDEA / JetBrains IDEs

IntelliJ IDEA 与所有 JetBrains IDE（CLion / RustRover / Fleet）支持两种接入方式：直接构建打包插件，或零构建通过 TextMate Bundle + LSP4IJ 接入。

## 方式 A：构建完整插件包（Gradle Wrapper）

```bash
cd editors/idea
./gradlew buildPlugin
```

`./gradlew` 会优先使用本机已安装的 `gradle`，若未安装则按 `gradle/wrapper/gradle-wrapper.properties` 自动拉取并缓存 Gradle 8.10.2。构建任务 `syncTextMateGrammar` 会自动同步 `editors/shared/cel.tmLanguage.json` 与 `language-configuration.json` 进插件资源包，并在 `build/distributions/` 生成可安装的插件压缩包（**Settings -> Plugins -> Install Plugin from Disk...**）。

## 方式 B：零构建快速配置

1. **语法高亮（TextMate Bundle）**：
   - 打开 **Settings -> Editor -> TextMate Bundles**，点击 `+`，选择本仓库的 `editors/shared/` 目录。
   - 确认 `.cer` 与 `.cel` 扩展名映射到 `source.cel`。
2. **语言服务器（LSP4IJ）**：
   - 在 Marketplace 安装 **LSP4IJ** 插件。
   - 打开 **Settings -> Languages & Frameworks -> Language Servers**，新增：
     - **Name**: `Cel LSP`
     - **Command**: `cel lsp --root $PROJECT_DIR$`
     - **File name patterns**: `*.cer;*.cel`
3. **运行配置（External Tools）**：
   - 可在 **Settings -> Tools -> External Tools** 中添加 `cel run $FilePath$`、`cel check $ProjectFileDir$`、`cel test $ProjectFileDir$`。
