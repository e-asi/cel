# cel

cel 是一门静态类型的 Actor 编程语言（源文件扩展名 `.cer`），兼具 **Erlang 风格简洁语法 / 模块工程 / OTP 并发容错** 与 **静态类型检查 / Tier 1 内嵌 Cranelift JIT**。

对外提供统一主可执行文件 **`cel`**，用于源码执行、项目依赖、打包发布、签名热更新、API 文档生成与交互式 Shell。`cel-noded` 提供分布式节点发现，`celc` 还提供底层调试入口。当前工作区版本为 **1.0.0-rc.1**。[文档总入口](docs/README.md) · [命令行参考](docs/guide/cli.md)

## 核心特性

- **纯 Erlang 风格 + 静态类型**：扁平唯一模块名（`module math.` 可省略）、显式导出列表（`export [add/2, User].` / `export_all.`）、免 `import` 跨模块调用（`mod:func()`、`mod::Type`、`?mod::MACRO`）、**多子句函数头模式匹配**（配置表自动 O(1) `ConstTable` 查表 / 动态分支 O(log₂ N) 二分树）、`if` / `case` 模式匹配（支持 `A | B` 或模式与 `x @ Pat` 整值绑定）、**Erlang 四段式 `try ... of ... catch ... after ... end` 与抗崩溃 `defer` 逆序清理**（热路径零登记指令、CoW 异常边零半截写穿、按需堆栈 `:Stack` 与 `exception` 模块）、**Erlang 风格二进制位域与段语法**（整字节边界内 `1..=64` 位任意位宽位域 `<<Fin:1, Rsv:3, Op:4, Len:24/big, Body:Len/binary, Rest/binary>>`、有符号/无符号、`utf8`/`utf16`/`utf32`、`CowBinary` 零拷贝切片与 `PendingBinary` 头部寄存器融合）、**表达式级块** `( a = o + 1, a + 2 )`、3×3 跨容器与分段二进制推导式（`<<... || <<...>> <= bin>>`）、区间循环 `for i in 0..n` / `0..=n`、字符串插值 `"hi ${name}"`、严格比较 `=:=` / `=/=`、系统宏 `?CASE` / `?IF`。
- **VM 默认使用 Cranelift JIT**。从首次调用起，普通函数、Actor 计算段和 Shell 提交都执行机器码；MIR 与字节码解释器供显式对照测试。网络层支持 `std::net::tcp_write_vectored` 零拷贝向量写（`writev`/`WSASend`）。[执行器契约](docs/architecture/执行器共同约束与后端契约.md)
- **统一工程与内置工具**。支持 `cel.config`、Git／路径依赖和 `cel.lock`。工具链提供测试、源码格式化、形式化语法导出（`cel grammar`）、API 文档生成、增量模块 `.ccm`、便携包 `.cpl`、脚本包 `.cps` 与签名发布包 `.cpr`。[构建和部署](docs/deployment/README.md)
- **Rust NIF 原生扩展（`cel-nif`）**：在 `cel.config` 中声明 `{nifs, [{lib, "native/lib"}]}`，直接编译 Rust `cdylib` 并在 `.cer` 中以 `lib:func(...)` 原生调用。
- **88 个内置标准库模块（1,312 个导出函数，含 OTP 抽象层与 Erlang 高频模块）**：涵盖 `cel`/`exception`/`process`/`lists`/`maps`/`proplists`/`sets`/`ordsets`/`queue`/`filename`/`calendar`/`uri_string`/`zlib`/`zip`/`base64`/`crypto`（含 AEAD/PBKDF2）/`re`/`timer`/`rand`/`logger`/`pg`/`term` 以及 `gen_server`、`supervisor`、`application`、`distributed`，支持免 `import` 直调，配套 `cel doc` 自动生成 [标准库 API 文档](docs/api/README.md)。

## 快速开始

Windows 下使用 Rust 和 MSVC 构建。直接运行 `.cer`、编译 `.ccm`、打包 `.cpl` / `.cps` 和使用 Shell 均由 VM + 内嵌 Cranelift JIT 执行，无需 `clang`。

```powershell
cargo build --locked -p cel -p cel-noded
.\target\debug\cel.exe run examples/hello-stdout/main.cer
.\target\debug\cel.exe shell
```

### 项目工作流与 3 种编译 / 打包模式

```powershell
# 1. 创建新项目 & 拉取依赖（cel.config / uMakefile）
.\target\debug\cel.exe new my_app
.\target\debug\cel.exe get-deps my_app

# 2. 三种编译 / 打包模式
.\target\debug\cel.exe compile my_app               # 方式 1：VM 增量模块产物（cbin/*.ccm）
.\target\debug\cel.exe pack my_app                  # 方式 2：跨平台单文件模块包（dist/*.cpl）
.\target\debug\cel.exe escriptize my_app            # 方式 3：可直接运行的单文件包（dist/*.cps）

# 3. 测试、运行、热更新与 API 文档生成
.\target\debug\cel.exe test tests/stdlib            # 并行运行 .cer 单元测试（支持 --filter / --allow-io / --json）
.\target\debug\cel.exe run-project examples/otp-demo main --json
.\target\debug\cel.exe run my_app/dist/my_app.cpl
.\target\debug\cel.exe release my_app --check --json
.\target\debug\cel.exe doc stdlib/std --out docs/api
```

Actor 工程热发布时，在工程根目录提供与节点一致的 [metadata/spawn-entries.txt](examples/signed-hot-update/package/metadata/spawn-entries.txt)，声明源码相对路径、导出 Handler、容量和 I/O 权限。纯源码便携包不携带平台 NIF 库，含 NIF 的项目通过 `run-project` 加载本机库。

### 交互式 Shell

```text
1> n = 21.
2> if n > 0 -> n * 2; _ -> 0 end.
42
3> math:clamp(n, 0, 10).
10
4> quit().
```

### 资源预算与 Actor 调度

受管运行可以用 `--timeout-ms`、`--memory-bytes`、`--max-depth` 和 `--output-bytes` 设置执行限制。Actor 时间片到期后让出 Worker，后续可以从原位置继续。取消和期限在安全点响应。执行报告中的 `fuelUsed` 表示工作量统计。[运行时设计](docs/architecture/runtime-design.md)

## 仓库结构

| 目录 | 用途 |
| --- | --- |
| [src/](src/README.md) | Rust 系统实现：CLI、编译器、VM / Cranelift JIT、Actor 调度、I/O、网络、热更新与 Rust NIF |
| [stdlib/](stdlib/README.md) | 88 个内置 `.cer` 标准库模块源码（含 OTP 模块、Erlang 风格高频模块、`exception` 与 `term`） |
| [docs/api/](docs/api/README.md) | 由 `cel doc` 自动生成的标准库 API 参考文档 |
| [tests/](tests/README.md) | 功能、语法、端到端回归和四语言性能对照 |
| [examples/](examples/README.md) | 可运行的 `.cer` 示例（含 `otp-demo`、`rust-nif`、HTTP/TCP、热更新与 Rust 嵌入） |
| [docs/](docs/README.md) | 工具链、语言参考、Actor 服务、标准库、部署、宿主、系统设计和验收 |
| [include/](include/) | 对外的 C ABI 头文件 |
| [scripts/](scripts/) | 发布打包工具 |

继续阅读[语言参考](docs/language/语言参考.md)、[标准库 API 文档](docs/api/README.md)、[Shell 指南](docs/guide/Shell.md)、[测试入口](tests/README.md)或[Windows 候选包使用说明](docs/deployment/Windows候选包.md)。

原生 Actor 单独编译新版本时，删除状态字段可以在原位置写一个 `reserved`，后续字段保持原有 ID。新字段追加到末尾。例如，`state { reserved, touched: bool = false, enabled: bool = false }` 保留第一个槽，两个现存字段的 ID 分别为 2 和 3。
