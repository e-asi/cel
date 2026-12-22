# 构建、部署与热更新

Cel 全栈统一采用 **受管 VM（内置 Cranelift 原生栈与可恢复帧 JIT）** 执行，所有编译、打包、服务托管与热更新均由**单一主可执行文件 `cel`** 提供，已退役依赖外部 `clang` 与 `libcel_value_runtime` 的旧 LLVM AOT 路径（`cel build`、`cel build-project`、`emit-llvm` 与 `--native-segments`）。无论是开发调试、单文件包分发还是生产集群在线热更新，均保持同一套执行语义、资源计量与抢占调度契约。

关于官方工具链发行包与业务项目五类构建产物的底层边界、二进制格式及演进规范，详见 [打包、分发与构建产物系统设计](../system-design/packaging-and-distribution-architecture.md)。

## 一、业务项目交付产物与运行方式选型

| 交付目标 | 构建/执行命令 | 产出物与内容现状 | 目标机运行依赖 |
| --- | --- | --- | --- |
| 本地开发与服务配置验证 | `cel run FILE.cer`<br>`cel run-project DIR ENTRY` | 直接读取项目 `.cer` 模块与 `cel.config`，按需链接内嵌标准库并由 Cranelift JIT 执行 | `cel`（若项目声明了平台原生 NIF，则需对应平台动态库加载条件） |
| 项目增量模块产物 | `cel compile [DIR]` | `cbin/*.ccm`：保存单模块版本化结构、接口/编译元数据与校验和（当前 `CCM1` 过渡态携带校验源码，目标规范演进为 `CCM2` 预编译二进制 Typed MIR） | 供 `cel` 模块搜索路径（`-pa` / `-pz` / `CEL_CODE_PATH`）加载与增量检查 |
| 跨平台便携库/应用包 | `cel pack [DIR]` | `dist/<app>.cpl`：单文件跨平台包，带魔数、入口清单与完整性校验 | 目标环境安装兼容版本的 `cel`，执行 `cel run app.cpl` |
| 轻量可执行脚本包 | `cel escriptize [DIR]` | `dist/<name>.cps`：类 Erlang `escript`，Unix 带 `#!/usr/bin/env cel` 与可执行权限，Windows 生成配套 `.cmd` 启动器 | 目标环境 `PATH` 中包含 `cel`（也可显式执行 `cel run app.cps`） |
| 受信任的生产发布与热更新 | `cel release [DIR]`（或 `cel upgrade`）<br>`cel publish serve / apply` | `dist/<app>-v<vsn>-r<counter>.cpr`：Ed25519 签名的 `cel-arb` 发布包，绑定单调反重放计数器、导出清单 `spawn-entries.txt` 与 Actor `code_change` 状态迁移契约 | 目标节点安装 `cel` 并配置信任公钥与最低计数器门槛，无需外部 C 编译器 |
| 零依赖自包含独立可执行程序 `[规划落地中]` | `cel bundle-exe`（替代已退役的 `cel build`） | 克隆目标平台 `cel` 自身二进制 + `CPL2` 预编译归档 + `CELX1` Trailer 索引（启动时自动封口禁用 CLI 子命令） | **零外部依赖**（目标机无需预装 `cel` 或 `clang`，详见系统设计规范 §5.3） |

> **完整性校验与安全授权边界**：`.ccm`、`.cpl` 与 `.cps` 内置校验字段用于检测磁盘或传输损坏，不代表代码来源授信；跨信任边界加载或在线热更新服务必须使用带 Ed25519 签名、信任公钥与反重放计数器的 `.cpr` 发布流程，详见 [签名发布与热更新](hot-update.md)。

## 二、应用部署标准次序

1. **静态检查与回归测试**：在构建机执行 `cel check DIR --force --json` 与 `cel test --json`，校验模块导出契约、类型/所有权约束及业务单元测试。
2. **构建确定性交付包**：
   - 常规无热更单机/容器部署：执行 `cel compile --deterministic` 与 `cel pack`（或 `cel escriptize`）产出 `.cpl` / `.cps`。
   - 需要签名准入或不停机热更新的服务：补齐 `metadata/spawn-entries.txt`，执行 `cel release --key KEY_FILE` 产出带递增计数器的 `.cpr`。
3. **宿主环境与权限隔离**：在目标机准备独立运行账户、只读程序包目录以及显式限定的 `--io-root DIR` 数据根目录；确定 `--service`、监听端口、I/O 授权（或 `--no-io`）、`--request-timeout-ms`、`--memory-bytes` 与优雅停机宽限期 `--grace-ms`（参见 [优雅停机](graceful-shutdown.md) 与 [过载契约](overload-contract.md)）。
4. **多节点发现与准入预检**：分布式部署先启动 `cel-noded`（或确认可达的发现端点），使用 `cel publish serve NODE.conf --check` 与 `cel publish apply BATCH.conf --check` 完成离线契约与签名预检。
5. **上线健康度核验**：启动服务后核对进程退出码、stderr 状态流、业务 `/health` 探针（或 `--observer` Prometheus `/metrics` 指标），确认连接建立、Actor 状态提交与停机端口释放正常。

## 三、发布 Cel 工具链自身

Windows、Linux 与 macOS 均通过 `scripts/release-*`（及 `.github/workflows/release.yml`）构建便携式发行归档包，始终保持**单一主程序 `cel`**（外加本地节点发现守护进程 `cel-noded`）：
- **开发与构建机**：解压整包即可获得 `cel`（含编译器、包管理、`cel lsp` 语言服务器、`cel shell`、`cel test`、`cel fmt`/`doc`）及随包 `stdlib/` 源码目录供 IDE 跳转定义。
- **生产部署服务器**：仅需拷贝单个二进制 `cel`（分布式场景外加 `cel-noded`）即可运行，运行时直接读取内嵌标准库，不依赖外部 `stdlib/` 目录或任何 C 编译工具链。

详细构建步骤与验收要求见 [工具链发布打包指南](发布打包指南.md) · [Windows 候选包说明](Windows候选包.md) · [测试与性能验收](../validation/README.md)。
