# cel.exe 命令行参考

Windows 可执行文件名是 `cel.exe`，Linux / macOS 上为 `cel`。下文统一写 `cel`。方括号表示可选项，尖括号表示由调用者替换的值。带空格的路径和完整源码参数应按所在 Shell 的规则引用。

## 命令总表

| 命令 | 结果 |
| --- | --- |
| `cel --help`、`cel --version` | 打印简要帮助、工具版本。 |
| [`run`](#run)、[`eval`](#eval)、[`run-project`](#run-project) | 运行或检查受管入口。 |
| [`shell`](#shell)、[`serve`](#serve)、[`serve-node`](#serve-node) | 启动保留状态的会话或节点。 |
| [`new`](#new)、[`get-deps`](#get-deps)、[`check`](#check) | 初始化项目、准备依赖、检查程序与 JIT 分层计划。 |
| [`compile`](#compile)、[`pack`](#pack-与-escriptize)、[`escriptize`](#pack-与-escriptize)、[`bundle-exe`](#bundle-exe) | 输出 `CCM2` `.ccm`、`CPL2` `.cpl`、`CPS2` `.cps` 及零依赖自克隆独立可执行程序（`CELX1`）。 |
| [`emit-mir`](#emit-mir-与已退役的-llvm-aot-命令) | 输出同步函数中间表示（原 `build`/`build-project`/`emit-llvm` 已退役）。 |
| [`test`](#test)、[`fmt`](#fmt)、[`fix`](#fmt)、[`doc`](#doc)、[`lsp`](#lsp) | 运行测试、无损格式化/代码修复、生成文档或启动语言服务器。 |
| [`release`、`upgrade`](#release-与-upgrade) | 检查兼容性、签名发布包（`.cpr`），可选向集群提交热更新批次。 |
| [`bundle sign`、`bundle verify`](#bundle-sign-与-bundle-verify) | 离线签名指定构建目录或验证签名发布包。 |
| [`publish serve`、`publish apply`、`publish request`](#publish) | 启动发布节点、协调升级或发送类型化请求。 |
| [`node names`、`node lookup`](#node-与-cel-noded) | 查询登记节点。 |

各子命令有自己的参数解析。`fmt --help`、`check --help`、`compile --help`、`publish --help` 会打印帮助并成功退出，`test --help` 通过参数诊断打印用法。`release --help` 会报未知选项。[主入口](../../src/cel-cli/src/main.rs) · [受管命令分派](../../src/cel-eval/src/cli.rs)

## 源码执行与会话

### run

```text
cel run FILE.cer [运行选项] [-- APP_ARGS...]
cel run FILE.cpl|FILE.cps [运行选项] [-- APP_ARGS...]
cel run - [运行选项] [-- APP_ARGS...]
cel run FILE.cer --actor ActorName --handler HandlerName [--arg CONSTANT]... [运行选项]
```

源码入口通常是零参数 `main()`。运行时自动识别挂起并由内置 Cranelift JIT（`native-stack` 或 `resumable`）编译执行。文件参数为 `-` 时，从 stdin 读取完整 UTF-8 程序。便携包（`.cpl`）与脚本包（`.cps`）使用包内预编译 `CCM2` 模块与预链接执行镜像。单次 Actor 调用从新状态开始，Handler 也可用数字 ID，参数按 Cel 常量解析。使用 `--check` 只检查入口而不启动 VM。

```powershell
cel run examples/hello-stdout/main.cer --json
'main(): i64 -> 42.' | cel run - --json
```

文件参数后用 `--` 分隔启动参数。它们是字符串，用 `application:args()` 或 `std::env::args()` 读取。文件与网络 I/O 默认启用，可用 `--io-root DIR` 限定文件根目录或 `--no-io` 关闭。

### eval

```text
cel eval SOURCE [运行选项]
cel eval --stdin [--program] [运行选项]
cel eval SOURCE --program [运行选项]
cel eval --batch [--json]
```

默认求值一个片段并返回末尾表达式。用一个参数传入整段源码，或用 `--stdin` 从管道读取。`--program` 按完整程序处理，可包含顶层声明和零参数 `main`。也可组合 `--program --actor NAME --handler NAME` 单次调用 Actor。`--batch` 启动长驻 NDJSON 求值 worker（每行独立 VM）。`--async` 是片段模式兼容开关，通常由编译器自动推断挂起。

```powershell
cel eval '21 * 2' --json
'main(): i64 -> 42.' | cel eval --stdin --program --json
```

### run-project

用法为 `cel run-project ROOT_DIR ENTRY_MODULE [运行选项] [-- APP_ARGS...]`。从项目解析指定入口模块、依赖和标准库，运行该模块的 `main/0`。项目中的 Actor 由入口自行创建。支持 `--service`、`--io-root`、`--no-io` 和程序参数。初建项目可执行 `cel run-project my_app main --json`。

### shell

用法为 `cel shell [--module-root DIR] [--io-root DIR] [--no-io] [--json] [--check] [--timeout-ms N] [节点选项]`。保留绑定、函数、类型、宏和本地 Actor。提交用点结尾。文本模式适合人工使用，`--json` 输出带请求编号的 NDJSON。`--check` 分析提交并保留适用的声明。执行 `help().` 查看会话指令，用 `quit().` 退出。[Shell 命令与协议](Shell.md)

### serve

```text
cel serve FILE.cer --actor NAME [运行选项]
cel serve FILE.cer --actor NAME --check [--request 'Handler(constants)']...
```

保留一个 Actor 的状态。标准输入每行是一次调用，例如 `Get()`，标准输出按行返回 JSON。请求之间可访问已提交状态。`--request` 只用于 `serve --check`，可重复提供。用 `:info` 查看会话，用 `:stop` 或 `:quit` 结束，配置签名更新时可用 `:upgrade` 提交候选。输入必须是源码文件。程序参数放在 `--` 后，Handler 参数放在请求行。

### serve-node

```text
cel serve-node FILE.cer --actor NAME --node NAME@HOST --connect PEER@HOST --local-dev --export NAME --export-handler HANDLER [其他选项]
cel serve-node FILE.cer --actor NAME --node NAME@HOST --accept PEER@HOST --cookie-env VAR --export NAME --export-handler HANDLER [其他选项]
```

配置本节点、对端、认证方式和至少一个准入 Handler。每写一次 `--export-handler` 就准入一个 Handler。远程业务请求通过节点协议进入，stdout 发节点事件与结果。配置 `--control-stdin` 时，本地操作者可发送 `:info`、`:stop` 或 `:quit`，输入 EOF 不代表停机。双端配置与示例见[网络与节点](../services/network.md)。

### 通用运行选项

| 参数 | 输入、默认值和适用范围 |
| --- | --- |
| `--json` | `run`、`eval`、`run-project` 输出单个报告。Shell 分行输出事件。`serve` 与 `serve-node` 自带 NDJSON。 |
| `--check` | 检查入口的链接、类型、效果或执行计划。全项目检查用 `cel check DIR`。 |
| `--warn-unused` | 在 `check`、`run`、`compile`、`test` 中开启未读取局部变量告警 `W_UNUSED_VAR`（含外层相近变量拼写提示）；不开启时仍默认在编译期剥离未使用的纯数据构造语句。 |
| `--stdin`、`--program`、`--batch`、`--async` | [eval](#eval) 的输入与执行模式。 |
| `--actor NAME`、`--handler NAME_OR_ID`、`--arg CONSTANT` | `run` 或 `eval --program` 的单次 Actor 选择。常驻命令只用 `--actor` 选 Actor。 |
| `--request 'Handler(constants)'` | 只对 `serve --check` 生效，可重复。 |
| `--workers N` | 调度器工作线程数，默认等于宿主逻辑 CPU 核心数。 |
| `--module-root DIR` | Shell 的模块加载根，默认当前目录。 |
| `--io-root DIR`、`--no-io`、`--allow-io` | 文件与网络 I/O 默认启用（含 Shell）；`--io-root DIR` 指定文件根目录（默认当前目录），`--no-io` 可显式关闭 I/O，`--allow-io` 保留兼容。 |
| `--allow-env NAME`、`--allow-port CMD`、`--max-ports N` | 向 `os:getenv` 暴露指定环境变量、允许外部 Port 命令（`*` 仅供开发）及并发外部端口上限（默认 32）。 |
| `--timeout-ms N` | 正整数毫秒。普通运行设置执行期限，Shell 和常驻请求按提交或回合设置。同步入口默认为无显式期限，普通异步调用与 Shell 提交默认 30 秒。 |
| `--memory-bytes N`、`--output-bytes N` | 逻辑内存与输出字节预算，正整数，默认无显式字节上限。逻辑内存与进程 RSS 分别统计。 |
| `--max-depth N` | 正整数调用深度上限。普通 CLI 执行选项默认 4096。Rust 宿主直接构造的异步选项有独立默认值。 |
| `--max-atoms N` | 进程级动态 atom 表容量，默认 1,048,576。初始化后固定。 |
| `--max-actors N`、`--mailbox-capacity N` | 本地组实例容量与每邮箱条数。默认 1,048,576 个 Actor、邮箱条数无限。显式值必须为正整数。 |
| `--grace-ms N` | `run`、`run-project`、`eval`、`serve-node` 的退出宽限期，默认 5000，范围 1–600000。 |
| `--service` | `run` 或 `run-project` 的可信长驻控制入口，与单次 Actor 选择互斥。 |
| `--control-handler Actor::Handler` | 在 `--service` 后声明控制 Handler，可重复。 |
| `--request-timeout-ms N` | 在 `--service` 后设置业务请求期限，范围 1 毫秒至 24 小时，默认 30000 毫秒，包含排队。 |
| `--service-status-ms N` | 向 stderr 发周期状态，默认关闭。范围 100–60000 毫秒。普通入口要求 `--service`，`serve-node` 可直接启用。 |
| `--observer IP:PORT` | 为 `run`、`run-project`、`serve`、`serve-node` 开启 Observer，端口可为 0。Shell 用 `observer:start()`，用 `observer:stop()` 关闭当前 VM 的监听。 |
| `--schema-version N` | `run`、`serve`、`serve-node` 的正 `u32` 契约版本，默认为 1。远程调用双方需要匹配。 |
| `-- APP_ARGS...` | 文件或项目位置参数齐全后分隔程序参数，对 `run`、`run-project`、`serve`、`serve-node` 有效。 |

旧资料中的 `--fuel` 与 `--native-segments` / `--native-segments-mode` 在当前版本均已下线并返回参数错误；执行报告保留 `fuelUsed` 作为工作量统计。帮助中的 `-pa`、`-pz` 请关注当前参数位置约定，或优先使用 `--module-root`、`CEL_CODE_PATH`（兼容 `UCELL_CODE_PATH`）设置加载路径。[实际参数解析](../../src/cel-eval/src/cli.rs) · [模块加载](模块加载与Observer.md)

### 节点、准入与签名扩展选项

节点参数用于节点版 Shell、受支持的完整程序、`serve` 和 `serve-node`。`run-project` 当前拒绝节点参数。非 Shell 节点要显式选择连接模式及认证方式。

| 参数 | 作用与默认值 |
| --- | --- |
| `--node NAME@HOST` | 自己的节点名。其他节点选项依附于它。 |
| `--connect PEER@HOST`、`--accept PEER@HOST` | 主动连接或等待指定对端，两者取其一。Shell 可先启动自己的节点。 |
| `--local-dev`、`--cookie-env VAR` | 回环开发模式或从指定环境变量读取共享凭据。 |
| `--discovery IP:PORT`、`--peer-discovery IP:PORT` | 本机登记默认 `127.0.0.1:45369`，对端查询默认复用本机配置。 |
| `--node-listen IP:PORT`、`--node-advertise IP:PORT` | 业务监听默认 `127.0.0.1:0`。发布地址须具体且与监听地址族一致，端口 0 继承实际端口。 |
| `--node-timeout-ms N` | 节点准备期限，默认 30000。 |
| `--node-heartbeat-ms N`、`--node-dead-ms N` | 心跳和失活期限，默认 5000 和 20000。组合由传输配置校验。 |
| `--node-reg-retry-ms N`、`--node-reg-retry-max-ms N` | 本机登记恢复的初始、最大间隔，默认 100 和 5000。 |
| `--no-node-reconnect` | 关闭对端断线后的自动重连。 |
| `--node-reconnect-ms N`、`--node-reconnect-max-ms N`、`--node-reconnect-attempt-ms N` | 重连的初始、最大间隔和单次期限，默认 100、5000、500 毫秒。 |
| `--node-credit-frames N`、`--node-credit-bytes N` | 帧与字节两维接收信用额度，默认 64 帧和 4 MiB，最小为 1 帧和 1 MiB。 |
| `--node-batch-messages N`、`--node-batch-bytes N` | 聚合写的消息数与字节数，默认 8 和 1 MiB。允许 1–512 条消息，字节数至少为 1 MiB。 |
| `--export NAME`、`--export-handler HANDLER` | `serve-node` 的导出名与可调用 Handler，可重复列 Handler。 |
| `--max-requests N` | `serve-node` 处理指定数量请求后退出。 |
| `--control-stdin` | `serve-node` 启用本地控制行。 |
| `--spawn-bundle FILE.cpr`、`--spawn-trust ID=PUBFILE`、`--spawn-allow ENTRY` | `serve-node` 预装远程创建的签名包、公钥和入口白名单，各项可重复。 |
| `--spawn-min-counter N`、`--spawn-capacity N` | 远程创建包最低计数器及存活根实例容量，默认 1 和 32。 |
| `--upgrade-bundle FILE.cpr`、`--upgrade-trust ID=PUBFILE`、`--upgrade-entry ENTRY` | 候选包、公钥和单个入口。支持本地 `serve`、`serve-node`、非节点的单文件 `run --service`。公钥可列多个。 |
| `--upgrade-min-counter N` | 候选发布最低计数器，默认 1。 |
| `--upgrade-spawn` | 在 `serve-node` 切换已安装并获准的远程创建入口实例池。 |

选项组合由[节点配置](../../src/cel-distributed/src/rpc_node.rs)、[传输配置](../../src/cel-distributed/src/rpc.rs)和[创建目录](../../src/cel-eval/src/spawn.rs)校验。

## 项目与编译打包工具

完整的构建与交付制品架构规范见 [打包、分发与构建产物系统设计](../system-design/packaging-and-distribution-architecture.md)。

### new

用法为 `cel new NAME [--json]`。在指定的空闲路径下生成模板。目录已存在时返回错误。应用名取路径最后一段，并把连字符转换成下划线。模板包含 `cel.config`、`src/main.cer` 和 `src/math.cer`。

### get-deps

用法为 `cel get-deps [DIR] [--update|-u] [--json]`。默认目录是当前目录。读取路径、注册表与 Git 依赖，普通模式使用锁定提交，更新模式重新获取声明的引用并刷新 `cel.lock`。JSON 包含 `fetched`、`updated`、`cached`、`local`、`lockFile`。

### check

用法为 `cel check [DIR|FILE] [--force] [--explain-jit] [--json]`。默认检查当前项目。目录模式检查全部模块，并用传递依赖指纹缓存成功结果。`--force` 忽略项目检查缓存。单文件模式支持 `--explain-jit` 输出各函数选用的 JIT 层级与回退原因。需要单文件语法错误的源码行列时使用 `cel run FILE --check --json`。

### compile

用法为 `cel compile [DIR] [-o|--out-dir|--out DIR] [--strip-debug|--debug-info|--embed-source] [--keep-private-names] [--emit-symbol-map] [--deterministic] [--force] [-v|--verbose] [--json]`。验证全部模块及入口后默认以确定性 `CCM2` 二进制 IR 格式写入项目 `cbin/*.ccm`（默认带紧凑 `LINE` 行号表并**擦除匿名化模块内部私有函数/类型名为 `_f0`/`_T0`**，不含明文源码）。`--strip-debug` 进一步移除 `LINE` 段，`--debug-info` 输出 `LOCL` 局部变量槽位与反射调试信息，`--embed-source` 写入 zlib 压缩调试源码段 `SRCT`（下游打包自动剥离），`--keep-private-names` 保留内部私有符号原名，`--emit-symbol-map` 生成本地 `cbin/symbols.map` 映射表。

### pack 与 escriptize

用法为 `cel pack [DIR] [--out|-o FILE.cpl] [--include-sdk-libs] [--strip-debug] [--keep-private-names] [--embed-source] [--json]` 和 `cel escriptize [DIR] [--out|-o FILE.cps] [...]`。两者先校验项目的入口与库模块，自动剥离 `SRCT` 调试源码段并生成带 24B 二分模块目录与 `EXEC` 预链接快路径的 `CPL2` / `CPS2` 单文件交付包：
- `pack` 默认输出 `dist/<app>.cpl` 便携包（不再注入冗余 `observer.html`）。
- `escriptize` 默认按 `escript_name`（或应用名）输出 `dist/<name>.cps` 可执行脚本包（Unix 写入 `#!/usr/bin/env cel` 头并置 `0755` 可执行位，Windows 同步生成同目录 `.cmd` 启动器）。
- `--include-sdk-libs` 可将引用到的 `<exe_dir>/lib/<feature>/cbin/*.ccm` 官方外置功能库一并封入包内。

### bundle-exe

用法为 `cel bundle-exe [DIR] [--out|-o FILE] [--base-binary PATH] [--service] [--no-io] [--strip-debug] [--keep-private-names] [--emit-symbol-map] [--json]`。在零外部 `clang` 依赖下直接以当前 `cel`（或 `--base-binary` 指定的跨平台目标 `cel`）为底座自克隆，4096 字节页对齐后追加闭合 `CPL2` 归档（自动打入被引用的 `lib/<feature>/cbin/*.ccm`）与 64 字节 `CELX1` Trailer Footer，生成可直接在裸机运行的单文件可执行程序。运行时检测到 `CELX1` 会自动封锁所有 CLI 工具链子命令并关闭同目录 `lib/*/cbin` 扫描以防模块劫持。

### emit-mir 与已退役的 LLVM AOT 命令

用法为 `cel emit-mir FILE.cer`，将同步函数的类型化 MIR 打印到 stdout 供编译诊断使用。

> **退役提示**：旧版依赖外部 `clang` 与 `libcel_value_runtime` 的 `cel build`、`cel build-project`、`cel emit-llvm` 已正式退役（调用时会直接返回迁移提示）。日常构建与交付统一使用 `cel compile`、`cel pack`、`cel escriptize`、`cel release` 与 `cel run`；零外部编译器依赖的单文件自包含可执行封装（`cel bundle-exe`）见 [打包架构规范 §5.3](../system-design/packaging-and-distribution-architecture.md)。

### test

用法为 `cel test [PATH] [--filter|-f PATTERN] [--no-io] [--timeout-ms N] [--memory-bytes N] [--json]`。默认目标是当前目录。支持文件和目录，识别零参数的 `test_*` 或 `*_test`，没有命名测试入口时可回退到 `main`。过滤按测试名匹配。I/O 默认启用（`--allow-io` 保留兼容，`--no-io` 可显式关闭）。结果包括后端、耗时和失败原因。[测试与验收](../validation/README.md)

### fmt

用法为 `cel fmt FILE.cer|- [--style erlang|rust] [--check] [--write]`，也支持 `cel fix [PATH] [--style erlang|rust] [--check] [--json]` 做安全机械风格修复。`fmt` 默认向 stdout 输出格式化正文，保留注释、字面量、词法邻接和源行数；`--check` 退出 0 表示一致，1 表示存在差异或读取失败。

### lsp

用法为 `cel lsp [--root DIR]`。通过标准输入输出启动 `.cer` 语言服务器（JSON-RPC 2.0 / `Content-Length` 帧协议），提供实时语法诊断（`publishDiagnostics`）、本地符号与跨模块/标准库限定补全（`completion`，支持 `:` 触发）、定义跳转（`definition`，含本地与跨模块跳转）以及文档符号大纲（`documentSymbol`）。

### Observer 指标接口

启用 Observer HTTP 服务时，除交互式看板外，还提供可供监控系统抓取的鉴权指标接口（携带 `Authorization: Bearer <token>` 或 `?token=<token>`）：

- `GET /metrics`：Prometheus 文本格式（`text/plain; version=0.0.4`），导出邮箱积压（`cel_mailbox_*`）、调度队列与 CPU（`cel_scheduler_*`）、异步等待与 I/O 队列（`cel_waits_*`、`cel_io_*`）、Actor/表规模及宿主 RSS。
- `GET /metrics.json`：稳定 JSON 结构（`schema_version: 1`），字段与 Prometheus 指标一一对应。

### doc

用法为 `cel doc [DIR] [--out|-o OUT_DIR] [--json]`。递归读取模块、导出及 `//!`、`///` 注释，生成 Markdown 索引与模块文件。默认输出到输入目录下的 `docs/api/`。仓库内用 `cel doc stdlib/std --out docs/api --json` 更新标准库参考。

## 发布和节点管理

### release 与 upgrade

```text
cel release [DIR] [--key FILE|--dev-key] [--from OLD] [--key-id ID] [--counter N] [--out|-o FILE.cpr] [--batch BATCH.conf] [--check] [--json]
cel upgrade [DIR] [与 release 相同的选项]
```

当前两者共用实现。默认目录是当前目录。自动准备依赖、编译校验项目、比对候选 Actor 与上一版源快照的 `Schema` / `code_change` 契约，递增持久化反重放计数器并用 Ed25519 签名生成 `dist/<app>-v<vsn>-r<counter>.cpr`。`--from` 选择旧源码目录或文件，默认使用 `_build/releases/` 下的上一份发布快照。`--key-id` 默认为 `release`。`--dev-key` 生成或复用本地开发测试密钥。`--check` 仅做兼容性预检而不签名或推进计数器。`--batch` 在签名完成后向配置节点批次提交热更新。[热更新流程](../deployment/hot-update.md)

### bundle sign 与 bundle verify

```text
cel bundle sign DIR TARGET KEY_FILE KEY_ID COUNTER OUTPUT.cpr
cel bundle verify FILE.cpr KEY_ID PUBLIC_KEY_FILE MIN_COUNTER
```

底层离线签名与验签工具。`DIR` 需包含常规文件 `cel.toml`，签名拒绝符号链接，输出文件采用独占新建防止覆盖已有发行件。公钥和私钥文件使用 32 字节原始值或 64 个 ASCII 十六进制字符（私钥必须存放在签名输入目录之外）。`verify` 核验信任公钥签名和最低计数器门槛，输出目标标识、ABI 版本、内容哈希根和条目清单。

### publish

```text
cel publish serve NODE.conf [--check] [--max-atoms N]
cel publish apply BATCH.conf [--check]
cel publish request BATCH.conf NODE EXPORT ENTRY 'Handler(constants)' --bundle FILE.cpr --schema-version N
```

选择 `serve` 启动多入口发布节点，用 `apply` 协调发布批次。两者的 `--check` 在建立连接前验证配置、签名和计划。`request` 使用签名包中的入口契约和 Schema 版本编码业务调用，向配置中的参与节点和导出名提交一次请求。输出是 NDJSON 事件。配置字段、相对路径和提交阶段见[签名发布与热更新](../deployment/hot-update.md)。

### node 与 cel-noded

用法为 `cel node names DISCOVERY_IP:PORT [LIMIT]` 和 `cel node lookup DISCOVERY_IP:PORT NAME@HOST`。返回已登记节点名、业务地址、ID、实例代次和租约信息，列表默认上限 128，查询期限 5 秒。

配套前台程序 `cel-noded [--listen IP:PORT] [--allow-remote-queries] [--check]` 维护节点端口注册表。默认绑定 `127.0.0.1:45369`，端口 0 可让系统分配。准许远程查询时，远端可以查询和列出，本机登记仍受回环限制。`--check` 验证配置而不绑定，`--version` 输出版本，`--help` 或 `-h` 输出用法。发现连接持有租约，Actor 业务消息使用另一路传输。[发现入口](../../src/cel-noded/src/main.rs)

## 自动化输出与常用环境变量

`run`、`eval`、`run-project --json` 的报告包含 `ok`、`exitCode`、`result`、`stdout`、`diagnostics`、`checkedOnly`、`resultType`、`stats`。整数按十进制字符串表示，`Option`、`Result` 和枚举使用变体对象。业务正常返回 `Err` 仍是一次成功执行，调用方读取 `result.value` 判断业务结果。编译或运行失败使用非零进程退出码和诊断。Shell、常驻服务和协调发布的逐行协议应逐条读取。

| 环境变量 | 用途 |
| --- | --- |
| `CEL_CODE_PATH`、`UCELL_CODE_PATH` | 追加模块搜索路径，使用宿主的路径列表分隔符。 |
| `CEL_BACKEND_OBSERVABILITY=1` | 为执行报告的 `stats` 增加实际执行后端（`backend`）与帧模式（`jitFrames`）字段。 |
| `CEL_CRASH_DUMP`（兼容 `UCELL_CRASH_DUMP`） | 崩溃转储输出路径（设为 `off`/`none`/`0` 关闭）；默认文件名为 `cel_crash.dump` / `cel_snapshot.dump`。 |

编译布局、类型、wire 与 codec 配额见[值布局与资源预算](../language/语义契约.md#值布局与资源预算)。Rust 宿主与原生扩展见[宿主手册](../embedding/README.md)。仓库内部编译器调试工具 `celc` 的专用检查命令以该程序自己的 `--help` 为准。
