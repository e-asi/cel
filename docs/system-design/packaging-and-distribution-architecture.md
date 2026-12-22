# Cel 打包、分发与构建产物系统设计 `[目标架构规范]`

本文档针对当前 Cel 仓库在“工具链自身发行包”与“用户业务项目构建产物”两个层面上出现的职责混淆、历史 AOT 残留、体积异常膨胀及明文源码泄漏问题，给出完整的现状根因审计与目标架构规范。

本规范确立两条核心边界：
1. **官方工具链发行（SDK vs. Runtime）**：区分面向开发者的全功能工具链 `cel` 与面向生产部署及单文件封装的精简运行时底座 `cel-rt`，彻底清除已退役 LLVM AOT 遗留的 64.4 MiB 静态库。
2. **业务项目交付产物（`.ccm` / `.cpl` / `.cps` / 自包含可执行文件 / `.cpr`）**：在全栈统一于受管 VM（Cranelift JIT）的前提下，将构建产物从当前的“明文 `.cer` 源码包装器”升级为**确定性预编译二进制 IR（`CCM2`）**，并在**零外部 `clang` / C 链接器依赖**的条件下，提供真正的跨平台单文件独立可执行程序交付路径（`cel bundle-exe`）。

## 1. 现状审计与问题根因诊断

### 1.1 历史成因：双轨制退役后的“半清理”断层

早期 Cel 同时演化了两条互不兼容的编译与交付路线：
- **路线 A（LLVM AOT 原生路线）**：通过 `cel build`、`cel build-project`、`--native-segments` 发射 LLVM IR，调用外部 `clang` 与系统链接器，静态链接 `libcel_value_runtime.a`（Windows 为 `cel_value_runtime.lib`）产出原生二进制或 `.so`/`.dll` 动态库。
- **路线 B（受管 VM / Cranelift JIT 路线）**：对标 Erlang/BEAM，通过 `cel compile`（`.ccm`）、`cel pack`（`.cpl`）、`cel escriptize`（`.cps`）、`cel release`（`.cpr`）交付包文件，由 `cel` 内置的 Cranelift 原生栈/可恢复帧 JIT 与 Actor 调度器受管执行。

2026-12-15 架构决策正式退役路线 A（`src/cel-cli/src/main.rs:116-118` 已拦截 `build` / `build-project` / `emit-llvm` 并返回退役提示），确立**受管 VM 为唯一执行底座**。但由于缺乏统一的打包系统设计：
1. **发行脚本与部署文档未同步清理路线 A 遗产**，导致工具链发行包仍携带巨型废弃静态库，文档仍在引导用户安装 `clang` 执行已不存在的命令。
2. **路线 B 的产物格式停留在早期“过渡态源码缓存”**，未升级为真正的预编译字节码/IR，且在失去 `cel build` 后缺少零依赖单文件可执行程序的替代方案。

### 1.2 官方工具链发行包实测审计（Linux x64 Release 实测）

对 `scripts/release-linux.sh` 构建的三个核心目标（`cel`、`cel-noded`、`cel-value-runtime`）进行 ELF 段与静态归档拆解，实测数据如下：

| 发行包条目 | 实测字节数 | 折合体积 | 内部真实构成 | 审计结论 |
| :--- | ---: | ---: | :--- | :--- |
| `lib/libcel_value_runtime.a` | `67,523,796` B | **64.40 MiB** | `celc_mir` (16.25 MB)、`libstd` (12.18 MB)、`celc_parser` (8.56 MB)、`regex` (7.07 MB)、`ring` 椭圆曲线汇编 (~4.0 MB)；实际 `cel_value_runtime.o` 仅 511 KB | **严重异常（僵尸产物）**：占解压包体积 65%，因 `Cargo.toml` 声明 `staticlib` 且依赖编译器前端而全量打入未裁剪 `.o`，但运行时完全不使用 |
| `cel`（主可执行文件） | `35,952,344` B | **34.29 MiB** | `.text` 22.87 MiB、`.strtab`+`.symtab` 4.78 MiB、展开表 2.80 MiB、`.rodata` 2.10 MiB、重定位与只读数据 1.64 MiB | **虚胖（未 strip + 巨石耦合）**：漏配 `strip = "symbols"`，且把编译器、LSP、REPL、Observer 与全量网络/存储栈全部静态编入单一生产二进制 |
| `cel-noded` | `599,128` B | **585.1 KiB** | `cel-distributed` 本地节点端口注册守护进程（未 strip） | 职责单一、体积正常（strip 后约 380 KiB） |
| `stdlib/std/*.cer` | `377,480` B | **368.6 KiB** | 86 个标准库明文 `.cer` 源文件 | `cel` 已通过 `include_str!` 将全部 86 个文件内嵌至 `.rodata`，包外副本仅供 IDE/LSP 跳转源码使用 |

对 `target/release/cel` 的符号表（`nm --print-size --demangle`）按 Crate 聚合，主要代码体积来源如下：
- **VM 与 Cranelift JIT 引擎**：`cel_nested_vm`（4.84 MiB）、`cranelift_codegen` + `regalloc2`（1.19 MiB）、`celc_actor`（0.32 MiB）、`cel_table`（0.37 MiB）。
- **编译器前端与旧调试 CLI**：`celc_mir`（1.82 MiB）、`celc_parser`（1.28 MiB）、`celc_project`（0.52 MiB）、`celc_async_mir`（0.50 MiB）、`celc_hir`（0.19 MiB），且 `src/cel-cli/Cargo.toml` 为单个 `emit-mir` 子命令额外静态引入了 `celc-cli`。
- **开发期 CLI、LSP 与内嵌前端资源**：`cel_eval`（1.71 MiB，含 94 KB `lsp_cli.rs` 语言服务器、`shell_cli.rs`、`doc/fmt/fix/grammar_cli`、`observer` 采样器）、`rustyline`（0.14 MiB），以及 `src/celc-project/build.rs` 将 `assets/observer.html`（74,370 B）转义生成的 `observer_assets.cer` 字符串字面量。
- **网络、加密与持久化运行时**：`rustls` + `ring`（TLS 密码学，> 0.7 MiB）、`redb`（0.53 MiB，支撑 `std::dets`）、`cel_distributed`（0.49 MiB）、`quinn_proto` + `h3`（QUIC/HTTP3，0.45 MiB）、`h2`（HTTP/2，0.31 MiB）、`tokio`（0.19 MiB）、`cel_net`（0.17 MiB）、`regex_automata` + `regex_syntax` + `aho_corasick`（0.58 MiB）。

### 1.3 业务项目构建产物实测审计（`cel compile` / `pack` / `escriptize`）

使用 `cel new demo` 创建仅含 **110 字节**业务源码（`src/main.cer` 49 B + `src/math.cer` 61 B）的最小工程，实测 `src/celc-project/src/bundle.rs` 生成的产物内容如下：

| 命令 | 产出文件 | 实测大小 | 真实二进制载荷构成 | 核心缺陷 |
| :--- | :--- | ---: | :--- | :--- |
| `cel compile` | `cbin/main.ccm`<br>`cbin/math.ccm` | `434` B<br>`448` B | `CCM1` 魔数 + 版本 `2` + FNV-1a 哈希 + 模块名 + **UTF-8 明文 `.cer` 源码** + JSON 元数据（含源文件路径） | **伪编译缓存**：未持久化 AST/MIR/字节码；运行时读取 `.ccm` 后仍需从明文源码重新词法/语法解析、类型检查与 JIT 编译 |
| `cel pack` | `dist/demo.cpl` | `76,397` B | `CPL1` 魔数 + 元数据 + `main`/`math` **明文 `.cer` 源码** + **74.4 KiB `std.observer_assets` 明文 HTML 转义模块** | **源码全裸奔 + 强制塞入 74 KB 网页**：`bundle.rs:520` 无条件向所有用户包硬塞 `OBSERVER_ASSET_SOURCE`（占最小包 99.8% 体积），且宿主 `cel` 本就内嵌了该模块 |
| `cel escriptize` | `dist/demo.cps` | `76,416` B | `#!/usr/bin/env cel\n` + `CPS1`（与 `.cpl` 完全同构的明文源码 + 74.4 KiB `observer.html`） | 同上；且目标机必须预装 35 MB 的 `cel` 才能执行，无法作为零依赖独立二进制直接交付裸机/distroless 容器 |
| `cel release` | `dist/demo-*.cpr` | 视模块而定 | Ed25519 签名的 `cel-arb` 容器（`target = "cel-source-v1"`），内含扁平 `<mod>.cer` 明文源码与 `metadata/spawn-entries.txt` | 与底层 `cel bundle sign`（仍沿用 `cel.toml` 与 `.so`/`.dll` `kind=1` 原生动态库分类）模型割裂，且同样暴露全部业务源码 |

## 2. 核心设计原则与双层职责架构

为彻底理顺打包体系，Cel 遵循以下四条架构铁律：

1. **双层职责严格正交**：明确切分**“官方工具链与运行时发行（SDK / Runtime）”**与**“用户业务项目构建与交付产物（Artifacts）”**，杜绝将工具链内部构建中间物（如 `rlib`/`staticlib`）或宿主内置前端资源（如 `observer.html`、`stdlib`）混入下层产物。
2. **单一受管 VM 执行底座**：所有产物最终均运行于 Cel 受管 VM（Cranelift JIT + 抢占式 Actor 调度器）之上，不再引入外部 `clang` / LLVM AOT 第二后端。这保证了开发态、脚本态、独立可执行态与热更新态的语言语义、内存计量、Reductions 抢占和崩溃转储 100% 一致。
3. **编译产物二进制 IR 化（默认无源码交付）**：编译阶段（`cel compile`）产出的模块文件必须承载已完成语法解析、宏展开、类型与所有权检查的**确定性类型化中间表示（Typed MIR / 字节码）与导出接口摘要**，彻底消除启动期重复前端解析开销，并保护商业代码不以明文裸奔。
4. **独立可执行交付“零外部编译器化”**：参考 Go / Deno / Bun / Erlang Burrito 范式，单文件独立可执行程序通过 **“预编译精简运行时底座 `cel-rt` + 尾部追加预编译应用归档 + 固定 Trailer 索引”** 生成，毫秒级完成打包，支持单机无交叉工具链直接产出 Windows / Linux / macOS 独立可执行文件。

```mermaid
flowchart TB
    subgraph Layer1["第一层：官方工具链与运行时发行包"]
        SDK["cel (全功能开发与运维 CLI ~25MB stripped)\n含编译器前端 / LSP / Shell / Test / Fmt / Doc / Packager"]
        RT["cel-rt (纯生产受管运行时底座 ~10MB stripped)\n仅含字节码-MIR加载器 / Cranelift JIT / Actor调度器 / IO网络栈"]
        NODED["cel-noded (节点发现守护进程 ~400KB stripped)"]
    end

    subgraph Layer2["第二层：业务项目五类构建与交付产物"]
        CER["项目源码 (*.cer + cel.config)"]
        CCM["1. 单模块编译产物 (cbin/*.ccm)\nCCM2 预编译 Typed MIR + 接口签名表"]
        CPL["2. 便携库/应用包 (dist/*.cpl)\nCPL2 多模块归档 + 入口清单 + 偏移索引"]
        CPS["3. 轻量可执行脚本 (dist/*.cps)\n#!/usr/bin/env cel + CPS2 归档 (类 Erlang escript)"]
        EXE["4. 零依赖独立可执行文件 (dist/app 或 app.exe)\ncel-rt 底座 + CPL2 归档 + 64B CELX1 Trailer"]
        CPR["5. 签名生产发布与热更包 (dist/*.cpr)\nEd25519 签名 ARB + 反重放计数器 + CCM2 + code_change 契约"]
    end

    CER -->|"cel compile"| CCM
    CCM -->|"cel pack"| CPL
    CCM -->|"cel escriptize"| CPS
    CPL -->|"cel bundle-exe (拼接目标平台 cel-rt)"| EXE
    CCM -->|"cel release / cel upgrade"| CPR
    RT -.->|"提供嵌入式底座"| EXE
    RT -.->|"生产环境直接托管运行"| CPL
    RT -.->|"受控节点热加载"| CPR
```

## 3. 第一层设计：官方工具链与运行时发行架构

### 3.1 组件拆分规范：`cel`（SDK） vs. `cel-rt`（Runtime） vs. `cel-noded`

不再用同一个 35 MB 未裁剪二进制同时充当“IDE 语言服务器 + 编译器 + 生产容器最小运行时”，而是通过 Workspace Crate 边界与 Cargo Features 划分为三个清晰目标：

| 二进制名称 | 目标受众 | 包含模块 | 明确剥离的模块 | Release 构建要求与目标体积 |
| :--- | :--- | :--- | :--- | :--- |
| `cel` | 开发者本机、CI 构建机、运维管理端 | 完整编译器前端（Lexer/Parser/HIR/Ownership/MIR）、包管理器（`get-deps`/`compile`/`pack`/`escriptize`/`bundle-exe`/`release`）、`lsp`、`shell`（`rustyline`）、`test`、`fmt`、`fix`、`doc`、内嵌标准库与 Web Observer、完整 VM 运行时 | 剥离废弃的 `celc-cli` 二进制依赖（`emit-mir` 直接调用 `celc-mir` 库接口） | `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`；约 **24 ~ 28 MiB** |
| `cel-rt` | 生产服务器、Docker/OCI 镜像、`cel bundle-exe` 单文件封装底座 | `CELX1` 自包含 Trailer 检测器、`CCM2`/`CPL2`/`.cpr` 二进制加载器、Cranelift 原生栈与可恢复帧 JIT、C1M Actor 调度器、标准库预编译映像、TCP/UDP/TLS/HTTP/分布式节点与共享表运行时 | **剥离全部源码前端与开发工具**：无 `celc-lexer`/`celc-parser`/`celc-hir`、无 `lsp`/`doc`/`fmt`/`fix`、无 `rustyline` 交互 Shell、默认可选剥离 `observer.html` 静态资源 | `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`；约 **8 ~ 12 MiB** |
| `cel-noded` | 多节点部署宿主 | `cel-distributed::discovery` 本地节点注册与租约查询服务 | 无编译器、无 VM、无业务协议栈 | `strip = "symbols"`；约 **350 ~ 450 KiB** |

> **兼容过渡策略**：在 `cel-rt` 完成独立 Feature 拆分前，`cel` 本身即可兼任开发与运行宿主，并优先执行 `strip = "symbols"` 与移除 `libcel_value_runtime.a` 的止血瘦身。

### 3.2 官方发行包目录结构规范

官方提供两档发行归档包：**标准开发发行包（SDK Archive，`cel-<version>-<os>-<arch>`）**与**生产运行时发行包（Runtime Archive，`cel-rt-<version>-<os>-<arch>`）**。

标准开发发行包（SDK Archive）目标目录结构如下（已彻底剔除 `lib/libcel_value_runtime.*`）：

```text
cel-<version>-<os>-<arch>/
├── bin/
│   ├── cel(.exe)                    # 全功能开发、编译、打包、测试、LSP 与运行 CLI（已 strip）
│   ├── cel-rt(.exe)                 # 精简生产受管运行时与本机 bundle-exe 封装底座（已 strip）
│   └── cel-noded(.exe)              # 分布式节点端口发现守护进程（已 strip）
├── targets/                         # [可选扩展包] 跨平台 cel-rt 预编译底座，供无交叉工具链打包异构平台可执行文件
│   ├── linux-x64/cel-rt
│   ├── linux-arm64/cel-rt
│   ├── windows-x64/cel-rt.exe
│   └── macos-arm64/cel-rt
├── stdlib/                          # 标准库 .cer 源码副本（仅供 IDE / cel lsp 跳转定义与离线查阅，运行时不依赖）
│   ├── README.md
│   └── std/*.cer
├── examples/
│   └── http-service/
│       ├── main.cer
│       └── service.conf
├── README.md
├── BUILD-INFO.json                  # 版本、Target Triple、rustc 版本、Cargo.lock SHA-256、Git Commit
├── THIRD-PARTY-NOTICES.txt          # 第三方开源组件许可证清单
└── SHA256SUMS.txt                   # 包内全部文件 SHA-256 校验清单
```

> **路径平铺兼容说明**：为兼容现有 CI 与用户脚本习惯，当前阶段顶层目录可保持 `cel(.exe)` 与 `cel-noded(.exe)` 直接位于解压根目录；但 **`lib/libcel_value_runtime.a` / `lib/cel_value_runtime.lib` 必须从构建与打包脚本中彻底移除**，且 `src/cel-value-runtime/Cargo.toml` 应改为纯内部 `crate-type = ["rlib"]`。

## 4. 第二层设计：业务项目五类构建与交付产物规范

对标 Erlang/OTP 成熟的构建分层，Cel 为业务项目定义五类职责边界清晰、绝不互相越位的标准产物：

| 产物类别 | 扩展名 | 生成命令 | 类比对象 | 包含内容（目标规范） | 适用场景与运行方式 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **1. 单模块编译产物** | `.ccm` | `cel compile` | Erlang `.beam` / Python `.pyc` | 单模块的导出接口签名表、类型与 Actor Schema 描述、常量池、**预编译 Typed MIR / 字节码**、可选行号表（**不含明文源码**） | 项目 `cbin/` 目录下的增量编译单元与代码路径（`-pa`/`-pz`）动态加载单元 |
| **2. 便携库/应用归档** | `.cpl` | `cel pack` | Erlang `.ez` / Java `.jar` | 应用清单（App/Vsn/Entry）、模块偏移目录表、项目及三方依赖的全部 `.ccm` 模块（**不含内置 `stdlib` 与 `observer.html`**） | 跨平台单文件应用或三方预编译库分发，通过 `cel run app.cpl` 或 `cel-rt run app.cpl` 启动 |
| **3. 可执行脚本包** | `.cps` | `cel escriptize` | Erlang `escript` | Unix `#!/usr/bin/env cel\n` 头 + 与 `.cpl` 同构的 `CPS2` 预编译模块归档（Windows 附带薄 `.cmd` 启动器） | 目标服务器或开发机已安装 `cel`/`cel-rt` 时的超轻量（KB 级）命令行工具与微服务脚本 |
| **4. 自包含独立可执行文件** | 无 / `.exe` | `cel bundle-exe` | Go 单二进制 / Bun `--compile` / Erlang Burrito | 目标平台 `cel-rt` 二进制 + 尾部拼接 `CPL2` 预编译归档 + 64 字节 `CELX1` Trailer 索引 | **零外部依赖交付**：直接丢进 `scratch`/`distroless` 容器或裸机即可原生启动，无需预装 `cel` 或 `clang` |
| **5. 签名生产发布与热更包** | `.cpr` | `cel release` / `cel upgrade` | OTP Release + Ed25519 代码签名 | `cel-arb` 签名信封（公钥 ID、单调反重放计数器、内容 Merkle/SHA-256 根）+ 准入清单 `spawn-entries.txt` + 预编译 `.ccm` 模块 + Actor `code_change` 契约 | 生产集群受控准入启动（`cel publish serve`）与不停机原子状态迁移热更新（`cel publish apply`） |

### 4.1 关键纠偏规则

1. **严禁向业务包注入宿主内置模块**：
   - `std.*` 标准库模块（含 `std.observer_assets`）属于宿主 VM 运行时（`cel` / `cel-rt`）的内置能力，由宿主按 ABI 版本统一提供。
   - `cel pack` 与 `cel escriptize` **只允许打包项目自身模块与 `cel.lock` 锁定的外部依赖模块**。修正 `src/celc-project/src/bundle.rs:520` 后，最小两模块项目的 `.cpl` / `.cps` 体积将从 `76.4 KiB` 直接回归至 **`< 1.5 KiB`**。
2. **源码保密与可复现构建（Deterministic Build）**：
   - 默认构建不写入宿主机绝对路径、时间戳或明文 `.cer` 源码文本；相同源码树与编译器版本在不同机器上编译出的 `.ccm` / `.cpl` / `.cps` 必须逐字节一致（Bit-for-Bit Reproducible）。
   - 调试堆栈仅依赖紧凑的 `(FuncId, BasicBlockId/OpIdx) -> (FileNameId, Line, Col)` 映射段（`LINE` 段），无需保留源码正文。
3. **统一 `.cpr` 签名模型，终结双套签名口径**：
   - 废止 `src/cel-cli/src/main.rs` 中旧 `cel bundle sign` 将 `.so`/`.dll` 视为 `kind = 1` 原生 Actor 可执行体的遗留约定。
   - 所有生产签名包统一使用 `.cpr` 扩展名（底层复用 `cel-arb` Ed25519 信封格式）：常规开发发布使用 `cel release` 自动完成增量编译、Actor Schema / `code_change` 兼容性静态审计、持久化计数器递增与签名；高级离线签名流水线使用 `cel bundle sign` 对已生成的确定性构建目录离线签名，两者产出完全同构的 `.cpr` 格式。
4. **含原生 NIF 扩展项目的边界**：
   - 纯 Cel 项目产出的 `.cpl` / `.cps` / `.cpr` 100% 跨平台（OS/CPU 无关，加载后由目标机 Cranelift JIT 生成本地机器码）。
   - 若项目在 `cel.config` 中声明了平台原生 NIF 动态库（`nifs`），打包器须在包头 `target_abi` 字段写入精确的 Target Triple（如 `x86_64-unknown-linux-gnu`），拒绝跨架构混用；在 `cel bundle-exe` 单文件模式下，宿主仅在显式配置 `--allow-nif` 时将受信任 NIF 提取至受权限保护的运行时缓存目录后 `dlopen` 加载。

## 5. 二进制容器字节级格式规范

所有多字节整数统一采用 **小端序（Little-Endian）** 编码。

### 5.1 单模块预编译格式 `CCM2`（`.ccm`）

`CCM2` 采用固定 32 字节文件头 + 分段目录表（Section Table）+ 尾部 32 字节 SHA-256（或 BLAKE3）校验摘要设计，便于向后扩展调试段或预热提示段，同时兼容旧加载器通过前 4 字节魔数分流识别历史 `CCM1`/`UCM1`。

| 字节偏移 | 字段名 | 类型 | 说明 |
| ---: | :--- | :--- | :--- |
| `0..4` | `magic` | `[u8; 4]` | 固定魔数 `b"CCM2"`（旧明文缓存格式为 `b"CCM1"` / `b"UCM1"`） |
| `4..6` | `format_major` | `u16` | 容器主版本号（当前为 `2`，不兼容变更时递增） |
| `6..8` | `format_minor` | `u16` | 容器次版本号（当前为 `0`，向后兼容新增可选段时递增） |
| `8..12` | `compiler_abi` | `u32` | Typed MIR / 标准库内建符号 ABI 版本号，不匹配时明确报版本错误 |
| `12..16` | `flags` | `u32` | `bit 0`: `HAS_DEBUG_LINES`；`bit 1`: `DETERMINISTIC`；`bit 2`: `HAS_ACTORS` |
| `16..20` | `section_count` | `u32` | 分段目录条目数（通常为 4 ~ 5 个标准段） |
| `20..24` | `module_name_id` | `u32` | 模块名在 `STRT` 字符串表中的索引 |
| `24..32` | `source_digest64` | `u64` | 原始源码与宏依赖闭包的 64 位指纹（仅用于本地增量编译命中判定） |

紧随文件头的是 `section_count` 个 16 字节的 `SectionEntry { tag: [u8; 4], flags: u32, offset: u32, len: u32 }`：
- **`STRT`（String & Atom Table）**：模块内引用的去重 UTF-8 标识符、Atom 字面量与导出名表。
- **`SIGN`（Export & Schema Summary）**：导出的函数签名（名称、元数、参数与返回 `ValueShape`）、公开名义类型定义、Actor `Schema`（`actor_type_id`、`state_version`、Handler ID 与消息契约）。跨模块增量类型检查（`cel check`）只需 `mmap` 读取 `SIGN` 段，无需反序列化函数体 `TMIR`。
- **`CNST`（Constant Pool）**：大整数、浮点数、二进制字面量（`<<...>>`）与静态查找表常量池。
- **`TMIR`（Typed MIR Body）**：已完成单态化模板记录、借用检查、`Adopt`/`Retain` 引用计数规划及异步状态机切点分析的紧凑二进制 MIR 指令流。运行时加载后直接喂给 Cranelift JIT 编译执行。
- **`LINE`（Optional Line Mapping）**：仅在 `--debug-info` 开启时输出，采用前缀差分（Delta-Encoded）编码指令偏移到源行号的映射，体积通常不足源码的 8%。

文件末尾 32 字节为覆盖 `0..file_len-32` 全部字节的 **SHA-256 完整性摘要**（替代 `CCM1` 中抗碰撞较弱的 64 位 FNV-1a）。

### 5.2 多模块归档容器 `CPL2` / `CPS2`（`.cpl` 与 `.cps`）

`.cps` 与 `.cpl` 共享完全相同的二进制主体，唯一区别是 `.cps` 在文件起始处带有 `#!/usr/bin/env cel\n`（19 字节）Shebang 行且 `flags` 置 `FLAG_EXECUTABLE = 1`。

相较于 `CPL1` 必须从头到尾顺序 `read_str` 分配全部字符串入堆，`CPL2` 引入**定长模块偏移目录（Module Directory）**，使运行时可通过 `mmap` 直接按需定位入口模块与被调用模块：

```text
+-------------------------------------------------------------------+
| [仅 .cps] "#!/usr/bin/env cel\n" (可选 Shebang 前缀)              |
+-------------------------------------------------------------------+
| Header (40 Bytes):                                                |
|   magic: b"CPL2" 或 b"CPS2" (4B)                                  |
|   version: u16 = 2, flags: u16 (bit0=EXECUTABLE, bit1=HAS_NIF)    |
|   compiler_abi: u32 (4B)                                          |
|   module_count: u32 (4B)                                          |
|   manifest_offset: u32, manifest_len: u32 (8B: app/vsn/entry/abi) |
|   index_offset: u32, index_len: u32 (8B)                          |
|   reserved: [u8; 8]                                               |
+-------------------------------------------------------------------+
| Manifest Block: UTF-8 编码的 app / vsn / entry_module / target    |
+-------------------------------------------------------------------+
| Module Index (module_count * 24 Bytes, 按 module_name_hash 升序): |
|   name_hash64: u64 | name_off: u32 | name_len: u32                |
|   ccm_offset: u64  (指向下方 Payload 区内对应 CCM2 块的起始偏移)  |
|   (注：ccm_len 由相邻偏移或条目内 u32 给出，64 字节对齐)          |
+-------------------------------------------------------------------+
| Aligned CCM2 Payloads (每个模块均为完整的 64B 对齐 CCM2 镜像)     |
+-------------------------------------------------------------------+
| Package SHA-256 Digest (32 Bytes, 覆盖 Header 至 Payloads 末尾)   |
+-------------------------------------------------------------------+
```

### 5.3 零 `clang` 自包含独立可执行文件格式 `CELX1`（`cel bundle-exe`）

为了在不依赖 `clang`、MSVC `link.exe` 或任何 C 工具链的前提下生成原生独立可执行文件，`cel bundle-exe` 采用 **尾追加归档（Appended Archive Trailer）** 机制：

1. 读取目标操作系统与架构对应的已 `strip` 精简运行时二进制 `cel-rt`（例如 `targets/linux-x64/cel-rt` 或当前宿主自身）。
2. 将原始 `cel-rt` 字节流写入目标文件，向上填充至 **4096 字节（页大小）对齐边界**，确保附加的 `CPL2` 归档在运行时可直接按页对齐 `mmap`。
3. 写入完整的 `CPL2` 预编译应用归档字节流（长度记为 `payload_len`，起始文件偏移记为 `payload_offset`）。
4. 在文件最末尾写入固定 **64 字节的 `CELX1` Trailer Footer**：

| Footer 内偏移 | 字段名 | 类型 | 说明 |
| ---: | :--- | :--- | :--- |
| `0..8` | `payload_offset` | `u64` | 内嵌 `CPL2` 归档相对于可执行文件起始处（`0`）的字节偏移（4096 对齐） |
| `8..16` | `payload_len` | `u64` | 内嵌 `CPL2` 归档的总字节长度 |
| `16..20` | `flags` | `u32` | 运行默认策略位（如 `bit 0`: `--service` 常驻模式；`bit 1`: 默认 `--no-io` 沙箱） |
| `20..24` | `header_version` | `u32` | Trailer 结构版本号（固定为 `1`） |
| `24..56` | `payload_sha256` | `[u8; 32]` | 内嵌 `CPL2` 归档的 SHA-256 校验值 |
| `56..64` | `trailer_magic` | `[u8; 8]` | 固定结尾魔数 `b"CELX1\0\r\n"` |

**启动自检流程与平台工程约束**：
- `cel-rt` 进程启动时打开 `std::env::current_exe()`，仅做一次 `seek(SeekFrom::End(-64))` 读取末尾 64 字节。
- 若 `trailer_magic == b"CELX1\0\r\n"`，校验 `payload_offset + payload_len + 64 == file_size` 及 `payload_sha256`，随后直接将 `argv[1..]` 作为业务应用参数（`application:args()`）传入内嵌 `CPL2` 的入口模块执行，耗时 `< 0.2 ms`。
- 若末尾无 `CELX1` 魔数，则退化为标准命令行宿主 `cel-rt run <file.cpl> ...`。
- **禁止二次 `strip` 约束**：`cel-rt` 底座在出厂发行时已完成 `strip`。生成自包含可执行文件后，**不得**对成品再次执行 `strip`，否则系统 `strip` 工具会按 ELF/PE Section Header 截断文件末尾追加的 `CPL2` 载荷。
- **macOS 代码签名支持**：在 `aarch64-apple-darwin` / `x86_64-apple-darwin` 上，由于 Apple Silicon 强制要求 Mach-O 可执行文件具备有效 Ad-hoc 签名，若向 `__LINKEDIT` 段之后直接裸追加数据会破坏原有 Mach-O 签名。`cel bundle-exe` 在针对 macOS 目标封装时，自动更新 `__LINKEDIT` / 或在写入 Trailer 后执行内置轻量化 Ad-hoc Mach-O `LC_CODE_SIGNATURE` 重签（macOS 本机亦可自动调用 `codesign -f -s -`）。

### 5.4 签名生产发布包 `.cpr`（`CEL-ARB` 容器契约）

`.cpr` 面向需要密码学防篡改、防回滚重放与在线热更新的生产集群，沿用 `src/cel-arb` 的 Ed25519 签名容器，但对内部条目规范化如下：

| 条目路径 | Entry `kind` | 规范内容 |
| :--- | :---: | :--- |
| `(Bundle Header)` | — | `target = "cel-bytecode-v2"`（兼容过渡期 `"cel-source-v1"`）、`abi_major = 2`、`key_id`、单调递增 `release_counter`、Ed25519 签名 |
| `manifest` | — | `app`、`vsn`、`entry`、`counter`、`compiler_abi` |
| `metadata/spawn-entries.txt` | `2` | 显式声明允许导出的 Actor、Handler 白名单、实例池容量上限与 I/O 权限（无此清单拒绝作为 Actor 服务发布） |
| `metadata/actor-schemas.bin` | `2` | 各导出 Actor 的 `Schema` 版本、字段布局哈希与 `code_change(from_vsn -> to_vsn)` 迁移入口索引 |
| `modules/<module>.ccm` | `2` | 确定性编译的 `CCM2` 模块镜像（过渡期 `cel-source-v1` 为 `<module>.cer`） |
| `nifs/<target>/<name>.so\|.dll` | `1` | **仅限显式启用 NIF 的平台特定包**：受同一 Ed25519 根签名保护的原生 NIF 扩展库（不再用于普通 Cel Actor 代码） |

## 6. 分阶段整改与工程落地路线图

为保证现有分支与测试门禁平稳过渡，打包体系按 **P0 $\rightarrow$ P1 $\rightarrow$ P2** 三个独立阶段推进：

### P0：立即止血与历史遗产清理（零架构风险，立竿见影）

1. **开启 Release 符号剥离**：在根目录 `Cargo.toml` 的 `[profile.release]` 中增加 `strip = "symbols"`，使 `cel` 主二进制直接缩减约 **4.8 MiB**。
2. **下线 64.4 MiB 僵尸静态库**：
   - 修改 `scripts/release-linux.sh`、`scripts/release-macos.sh`、`scripts/release-windows.ps1`、`scripts/package-windows-candidate.ps1`，从构建列表与归档目录中移除 `cel-value-runtime` 及 `lib/libcel_value_runtime.a`（`lib/cel_value_runtime.lib`），使工具链解压总体积从 **~100 MiB 降至 ~30 MiB**。
   - 将 `src/cel-value-runtime/Cargo.toml` 的 `crate-type` 从 `["rlib", "staticlib"]` 收敛为 `["rlib"]`。
3. **修复 `.cpl` / `.cps` 强塞 `observer.html` 的缺陷**：
   - 删除 `src/celc-project/src/bundle.rs:520-522` 中 `modules.insert(OBSERVER_ASSET_NAME, OBSERVER_ASSET_SOURCE)` 的无条件注入代码。
   - 确保包加载器在解析 `std.observer_assets` 时直接回退到宿主内置的 `standard_module("std.observer_assets")`，使最小 `.cpl`/`.cps` 产物从 **76.4 KiB 降至 < 500 B**。
4. **解除 `cel` 对 `celc-cli` 的冗余耦合**：将 `emit-mir` 直接对接 `celc-mir`，从 `src/cel-cli/Cargo.toml` 移除 `celc` 依赖。
5. **全量纠正文档口径**：同步清理 `docs/deployment/`、`docs/guide/cli.md`、`docs/architecture/` 中残留的 `cel build`、`--native-segments`、`CEL_CLANG`、`libcel_value_runtime` 误导说明。

### P1：预编译二进制产物实质化（`CCM2` / `CPL2` / `CPS2`）

1. 在 `celc-mir` 与 `celc-project` 中实现确定性二进制序列化/反序列化，落地 **§5.1 `CCM2`**（`STRT` / `SIGN` / `CNST` / `TMIR` / `LINE` + SHA-256）。
2. 将 `cel compile`、`cel pack`、`cel escriptize`、`cel release` 默认输出切换至 `CCM2` / `CPL2` / `CPS2` / `cel-bytecode-v2`（不再默认写入明文 `.cer` 源码）。
3. 加载器保留对 `CCM1` / `CPL1` / `CPS1` / `cel-source-v1` 的只读识别，确保平滑升级。

### P2：精简运行时 `cel-rt` 与零依赖单文件打包 `cel bundle-exe`

1. 在 `cel-eval` / 新建 `src/cel-rt` crate 中通过 Cargo Feature 隔离编译器前端、LSP、Formatter、DocGen 与 `rustyline` Shell，构建 `~10 MiB` 级纯生产运行时 `cel-rt`。
2. 实现 `cel bundle-exe [DIR|FILE.cpl] [--target <platform>] [--out <exe>]`，按 **§5.3 `CELX1` Trailer 规范**拼接目标平台 `cel-rt` 与 `CPL2` 归档，补齐无 `clang` 跨平台独立可执行文件交付闭环。
