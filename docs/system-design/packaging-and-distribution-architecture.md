# Cel 打包、分发与构建产物系统设计 `[目标架构规范]`

本文档针对当前 Cel 仓库在“工具链自身发行包”、“官方标准库与扩展功能库组织”以及“用户业务项目构建产物”三个层面上出现的职责混淆、历史 AOT 残留、体积异常膨胀及明文源码泄漏问题，给出完整的现状根因审计与目标架构规范。

本规范确立三条核心边界：
1. **官方工具链单一主程序发行（Unified `cel` Binary）**：保持单一全能 `cel` 可执行文件（外加超轻量节点发现守护进程 `cel-noded`），不拆分额外的运行时二进制；通过开启符号表剥离（`strip = "symbols"`）、解除冗余依赖并彻底移除已退役 LLVM AOT 遗留的 64.4 MiB `libcel_value_runtime` 静态库，将主程序稳定控制在 ~29 MiB。
2. **官方库两级编译与分发（`std` 内嵌 `.ccm` + 扩展功能目录外置 `cbin/*.ccm` 自动挂载）**：核心 `std` 模块在构建 `cel` 时预编译为 `.ccm` 直接打进 `cel(.exe)`；仓库后续新增的各类功能域 `.cer` 目录（`stdlib/<feature>/` 等）在打发行包时统一编译为 `.ccm` 放入发行包的 `lib/<feature>/cbin/`，`cel(.exe)` 启动时基于自身可执行文件的物理相对路径自动执行 `code:add_pathz` 挂载，防止主程序随生态扩张无限膨胀。
3. **业务项目交付产物二进制 IR 化与自克隆单文件封装**：在全栈统一于受管 VM（Cranelift JIT）的前提下，将 `.ccm` / `.cpl` / `.cps` / `.cpr` 从当前的“明文 `.cer` 源码包装器”升级为**确定性预编译二进制 IR（`CCM2`）**，并在**零外部 `clang` 依赖**下以 `cel` 自身为自克隆底座（Self-Cloning Executable + `CELX1` Trailer）提供零依赖独立可执行文件交付。

## 1. 现状审计与问题根因诊断

### 1.1 历史成因：双轨制退役后的“半清理”断层

早期 Cel 同时演化了两条互不兼容的编译与交付路线：
- **路线 A（LLVM AOT 原生路线）**：通过 `cel build`、`cel build-project`、`--native-segments` 发射 LLVM IR，调用外部 `clang` 与系统链接器，静态链接 `libcel_value_runtime.a`（Windows 为 `cel_value_runtime.lib`）产出原生二进制或 `.so`/`.dll` 动态库。
- **路线 B（受管 VM / Cranelift JIT 路线）**：对标 Erlang/BEAM，通过 `cel compile`（`.ccm`）、`cel pack`（`.cpl`）、`cel escriptize`（`.cps`）、`cel release`（`.cpr`）交付包文件，由 `cel` 内置的 Cranelift 原生栈/可恢复帧 JIT 与 Actor 调度器受管执行。

2026-12-15 架构决策正式退役路线 A（`src/cel-cli/src/main.rs:116-118` 已拦截 `build` / `build-project` / `emit-llvm` 并返回退役提示），确立**受管 VM 为唯一执行底座**。但由于缺乏统一的打包系统设计：
1. **发行脚本与部署文档未同步清理路线 A 遗产**，导致工具链发行包仍携带 64.4 MiB 的废弃静态库，文档仍在引导用户安装 `clang` 执行已不存在的命令。
2. **标准库全量以明文 `.cer` 硬编码进 `cel`**（`src/celc-project/src/lib.rs:63` 使用 `include_str!` 嵌入 86 个 `.cer` 源码与 74.4 KiB `observer.html`），既导致每次运行都要重新解析源码，也没有为后续 `stdlib/`（或官方库目录）下按功能域拆分的扩展 `.cer` 包留出外置 `cbin/` 预编译与相对路径自动发现机制。
3. **路线 B 的产物格式停留在早期“过渡态源码缓存”**，未升级为真正的预编译字节码/IR，且在失去 `cel build` 后缺少零依赖单文件可执行程序的替代方案。

### 1.2 官方工具链发行包实测审计（Linux x64 Release 实测）

对 `scripts/release-linux.sh` 构建的三个核心目标（`cel`、`cel-noded`、`cel-value-runtime`）进行 ELF 段与静态归档拆解，实测数据如下：

| 发行包条目 | 实测字节数 | 折合体积 | 内部真实构成 | 审计结论 |
| :--- | ---: | ---: | :--- | :--- |
| `lib/libcel_value_runtime.a` | `67,523,796` B | **64.40 MiB** | `celc_mir` (16.25 MB)、`libstd` (12.18 MB)、`celc_parser` (8.56 MB)、`regex` (7.07 MB)、`ring` 椭圆曲线汇编 (~4.0 MB)；实际 `cel_value_runtime.o` 仅 511 KB | **严重异常（僵尸产物）**：占解压包体积 65%，因 `Cargo.toml` 声明 `staticlib` 且依赖编译器前端而全量打入未裁剪 `.o`，但运行时完全不使用 |
| `cel`（主可执行文件） | `35,952,344` B | **34.29 MiB** | `.text` 22.87 MiB、`.strtab`+`.symtab` 4.78 MiB、展开表 2.80 MiB、`.rodata` 2.10 MiB、重定位与只读数据 1.64 MiB | **未 strip 符号表 + 内嵌明文源码**：`Cargo.toml` 漏配 `strip = "symbols"` 白白多出 4.78 MiB 符号表（`strip -s` 后实测降至 ~29.5 MiB），且冗余静态链接了旧 `celc-cli` |
| `cel-noded` | `599,128` B | **585.1 KiB** | `cel-distributed` 本地节点端口注册守护进程（未 strip） | 职责单一、体积正常（strip 后约 380 KiB） |
| `stdlib/std/*.cer` | `377,480` B | **368.6 KiB** | 86 个标准库明文 `.cer` 源文件 | 全部内嵌进 `cel` `.rodata` 的同时又在包外裸拷源码，缺少外置预编译 `cbin/*.ccm` 与相对路径自动挂载体系 |

对 `target/release/cel` 的符号表（`nm --print-size --demangle`）按 Crate 聚合，主要代码体积来源如下：
- **VM 与 Cranelift JIT 引擎**：`cel_nested_vm`（4.84 MiB）、`cranelift_codegen` + `regalloc2`（1.19 MiB）、`celc_actor`（0.32 MiB）、`cel_table`（0.37 MiB）。
- **编译器前端**：`celc_mir`（1.82 MiB）、`celc_parser`（1.28 MiB）、`celc_project`（0.52 MiB）、`celc_async_mir`（0.50 MiB）、`celc_hir`（0.19 MiB）；其中 `src/cel-cli/Cargo.toml` 为单个 `emit-mir` 子命令额外引入了独立二进制包 `celc-cli`。
- **CLI、LSP 与内嵌观测面板**：`cel_eval`（1.71 MiB，含 `lsp_cli`、`shell_cli`、`doc/fmt/fix`、`observer` 采样器）、`rustyline`（0.14 MiB），以及内嵌的 `observer.html`（74.4 KiB）和 86 个标准库源码字符串（368.6 KiB）。
- **网络、加密与持久化运行时**：`rustls` + `ring`（TLS 密码学，> 0.7 MiB）、`redb`（0.53 MiB，支撑 `std::dets`）、`cel_distributed`（0.49 MiB）、`quinn_proto` + `h3`（QUIC/HTTP3，0.45 MiB）、`h2`（HTTP/2，0.31 MiB）、`tokio`（0.19 MiB）、`cel_net`（0.17 MiB）、`regex` 全家桶（0.58 MiB）。

### 1.3 业务项目构建产物实测审计（`cel compile` / `pack` / `escriptize`）

使用 `cel new demo` 创建仅含 **110 字节**业务源码（`src/main.cer` 49 B + `src/math.cer` 61 B）的最小工程，实测 `src/celc-project/src/bundle.rs` 生成的产物内容如下：

| 命令 | 产出文件 | 实测大小 | 真实二进制载荷构成 | 核心缺陷 |
| :--- | :--- | ---: | :--- | :--- |
| `cel compile` | `cbin/main.ccm`<br>`cbin/math.ccm` | `434` B<br>`448` B | `CCM1` 魔数 + 版本 `2` + FNV-1a 哈希 + 模块名 + **UTF-8 明文 `.cer` 源码** + JSON 元数据（含源文件路径） | **伪编译缓存**：未持久化 AST/MIR/字节码；运行时读取 `.ccm` 后仍需从明文源码重新词法/语法解析、类型检查与 JIT 编译 |
| `cel pack` | `dist/demo.cpl` | `76,397` B | `CPL1` 魔数 + 元数据 + `main`/`math` **明文 `.cer` 源码** + **74.4 KiB `std.observer_assets` 明文 HTML 转义模块** | **源码全裸奔 + 强制塞入 74 KB 网页**：`bundle.rs:520` 无条件向所有用户包硬塞 `OBSERVER_ASSET_SOURCE`（占最小包 99.8% 体积），且宿主 `cel` 本就内嵌了该模块 |
| `cel escriptize` | `dist/demo.cps` | `76,416` B | `#!/usr/bin/env cel\n` + `CPS1`（与 `.cpl` 完全同构的明文源码 + 74.4 KiB `observer.html`） | 同上；且目标机必须预装 `cel` 才能执行，缺少不依赖目标机预装环境的独立可执行二进制交付选项 |
| `cel release` | `dist/demo-*.cpr` | 视模块而定 | Ed25519 签名的 `cel-arb` 容器（`target = "cel-source-v1"`），内含扁平 `<mod>.cer` 明文源码与 `metadata/spawn-entries.txt` | 与底层 `cel bundle sign`（仍沿用 `cel.toml` 与 `.so`/`.dll` `kind=1` 原生动态库分类）模型割裂，且同样暴露全部业务源码 |

## 2. 核心设计原则与整体架构

为彻底理顺打包体系并支撑未来大规模官方功能库扩展，Cel 遵循以下五条架构铁律：

1. **单一主程序发行**：官方始终只维护和分发**一个主可执行文件 `cel`**（外加节点发现小进程 `cel-noded`），不拆分多套运行时二进制。
2. **官方库“内核内嵌 + 功能包外置 `cbin` 自动挂载”两级分层**（对标 Erlang/OTP `erts` 预加载模块与 `lib/<app>/ebin/*.beam`）：
   - **内核基础库（`std`）**：编译为预编译二进制 `.ccm`（`CCM2`）直接静态内嵌进 `cel(.exe)`，确保单拷一个 `cel(.exe)` 文件即可独立启动基础程序且零源码解析开销。
   - **官方扩展功能库（`<feature>` 目录，如未来的 `web`、`db`、`observer_ui`、`xml`、`yaml`、`grpc`、`telemetry` 等）**：不塞入 `cel(.exe)`，而是在构建官方发行包时统一编译为 `.ccm` 放入发行包的 `lib/<feature>/cbin/*.ccm`；`cel(.exe)` 启动时根据自身可执行文件所在相对路径自动挂载（等价于启动引导期自动 `code:add_pathz`）。
3. **单一受管 VM 执行底座**：所有 `.ccm` 产物最终均运行于 `cel` 内置的受管 VM（Cranelift JIT + 抢占式 Actor 调度器）之上，不再引入外部 `clang` / LLVM AOT 第二后端。
4. **编译产物二进制 IR 化与分级调试契约**：`.ccm` 承载预编译 Typed MIR / 字节码与接口签名摘要，默认带紧凑 `LINE` 行号表而不含明文源码；显式调试源码段 `SRCT` 在生成下游交付包时默认自动剥离。
5. **自克隆式零编译器独立可执行封装**：当用户需要把业务项目打成单个原生可执行文件（`cel bundle-exe`）时，`cel` 直接克隆自身二进制，按依赖图自动收集项目模块与被引用到的外置 `<feature>` `.ccm` 模块封入 `CPL2`，追加在文件末尾并写入 64 字节 `CELX1` Trailer 索引。

```mermaid
flowchart TB
    subgraph Layer1["第一层：官方工具链与标准库发行包 (cel-<vsn>-<platform>)"]
        CEL["cel(.exe) 单一主程序 (~29MB stripped)\n内嵌预编译 std/*.ccm + Cranelift JIT + Actor 调度 + 工具链 CLI"]
        EXT["外置官方功能包预编译目录\nlib/<feature>/cbin/*.ccm"]
        NODED["cel-noded(.exe) (节点发现守护进程 ~380KB stripped)"]
        CEL -->|"启动时按 exe 物理相对路径\n自动 code:add_pathz 挂载"| EXT
    end

    subgraph Layer2["第二层：业务项目五类构建与交付产物"]
        CER["业务项目源码 (src/*.cer + cel.config)"]
        CCM["1. 单模块编译产物 (cbin/*.ccm)\nCCM2 预编译 Typed MIR + 接口签名表 + LINE 行号表"]
        CPL["2. 便携库/应用包 (dist/*.cpl)\nCPL2 多模块归档 + 入口清单 + 偏移索引"]
        CPS["3. 轻量可执行脚本 (dist/*.cps)\n#!/usr/bin/env cel + CPS2 归档 (类 Erlang escript)"]
        EXE["4. 零依赖自包含独立可执行文件 (dist/app 或 app.exe)\ncel 自身克隆 + CPL2 (含按需引用的外置功能库 .ccm) + 64B CELX1 Trailer"]
        CPR["5. 签名生产发布与热更包 (dist/*.cpr)\nEd25519 签名 ARB + 反重放计数器 + CCM2 + code_change 契约"]
    end

    CER -->|"cel compile"| CCM
    CCM -->|"cel pack"| CPL
    CCM -->|"cel escriptize"| CPS
    CPL -->|"cel bundle-exe"| EXE
    EXT -.->|"按依赖图 Tree-Shaking 自动打入"| EXE
    CCM -->|"cel release / cel upgrade"| CPR
    CEL -.->|"克隆自身作为可执行底座"| EXE
```

## 3. 第一层设计：官方工具链发行包与两级标准库自动挂载

### 3.1 单一 `cel` 主程序与 `cel-noded` 构建规范

| 二进制名称 | 角色定位 | 核心构成与瘦身措施 | Release 构建配置与目标体积 |
| :--- | :--- | :--- | :--- |
| `cel`（Windows `cel.exe`） | 唯一主程序：开发编译/打包/LSP/Shell 工具链 + 生产受管 VM 宿主 + `cel bundle-exe` 自克隆底座 | 内置编译器前端、包管理器、Cranelift JIT、C1M Actor 调度器、**预编译内嵌的 `std/*.ccm` 核心库**与网络/存储运行时；移除冗余 `celc-cli` 依赖，非核心大体积标准库逐步外迁至 `lib/<feature>/cbin/` | `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`；约 **27 ~ 29 MiB** |
| `cel-noded`（Windows `cel-noded.exe`） | 本地分布式节点端口发现守护进程（类似 Erlang `epmd`） | 仅链接 `cel-distributed::discovery` 轻量注册表与租约维持逻辑 | `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`；约 **380 KiB** |

**交互式 Shell 启动横幅与无参数直入契约（对标 Erlang `erl`）**：
- **无参数 TTY 自动进入 Shell**：当用户在交互式终端（`stdin` 与 `stdout` 均为 TTY，含 Windows 双击 `cel.exe`）无参数直接运行 `cel` 时，自动进入 `cel shell` 交互会话；在非 TTY 管道或 CI 脚本中无参数调用仍返回用法提示并以退出码 `1` 退出，避免自动化流水线意外挂起。
- **双行版本与运行时能力横幅**：交互式终端启动 `cel shell` 时，首屏输出与 Erlang/OTP `erl` 风格对齐的双行系统信息横幅：
  ```text
  Cel <version> [cel-vm] [<ptr_bits>-bit] [<target_triple>] [smp:<schedulers>:<cpus>] [jit:cranelift]

  Cshell V<version> (press Ctrl+G to abort, type help(). for help)
  ```
  （`--check` 静态检查会话追加 `[check-only]` 标识；非交互管道输入模式保持零横幅、零提示符纯净输出；`--json` 模式在 `cer-shell-v1` 的 `ready` 事件中附带 `"version":"<version>"` 字段）。

### 3.2 仓库官方库源码组织与发行包标准目录结构

为支持仓库内除 `std` 之外不断扩充新的官方功能域 `.cer` 模块库（例如在仓库 `stdlib/<feature>/` 下按功能名建目录存放 `.cer` 源码），发行打包流水线（`scripts/release-*`）必须执行**两级预编译打包**：

1. **构建阶段一（编译宿主）**：`cargo build --release -p cel -p cel-noded`（`build.rs` 或引导脚本将核心 `stdlib/std/*.cer` 预编译为 `CCM2` 模块表内嵌进 `cel`；彻底移除 `-p cel-value-runtime`）。
2. **构建阶段二（预编译外置官方功能库）**：打包脚本调用刚生成的 `cel compile --deterministic`，遍历所有非 `std` 的官方功能目录 `<feature>`，将其下的 `.cer` 全部编译为 `.ccm` 输出至发行包的 **`lib/<feature>/cbin/*.ccm`**。

最终官方发行包（`.zip` / `.tar.gz`）解压目录规范如下：

```text
cel-<version>-<os>-<arch>/
├── cel(.exe)                        # 唯一主程序（已 strip，内嵌预编译 std/*.ccm 核心标准库）
├── cel-noded(.exe)                  # 分布式节点端口发现守护进程（已 strip）
├── lib/                             # 官方功能域扩展库目录（类 Erlang/OTP lib/<app>/ebin 布局）
│   ├── std/
│   │   └── src/*.cer                # 核心库 .cer 源码副本（仅供 IDE / cel lsp 跳转定义，运行时不读）
│   ├── observer_ui/                 # 示例官方功能包：Web Observer 前端与扩展诊断视图（可从内核迁出）
│   │   ├── cbin/*.ccm               # 发行打包时已预编译好的 CCM2 二进制模块
│   │   └── src/*.cer                # 可选随包源码（供 LSP 跳转查阅）
│   └── <feature>/                   # 后续任意新增官方功能目录（如 xml、yaml、http_ext、db、cluster 等）
│       ├── cbin/*.ccm               # 预编译 CCM2 模块（运行时按相对路径自动挂载按需加载）
│       └── src/*.cer                # 可选随包源码
├── examples/
│   └── http-service/
│       ├── main.cer
│       └── service.conf
├── README.md
├── BUILD-INFO.json                  # 版本、Target Triple、rustc/cargo 版本、Cargo.lock SHA-256
├── THIRD-PARTY-NOTICES.txt          # 第三方开源组件许可证清单（Windows 含 licenses/ 目录）
└── SHA256SUMS.txt                   # 包内全部文件的 SHA-256 校验清单
```

### 3.3 `cel(.exe)` 启动期相对路径自动挂载协议（Boot `code:add_pathz`）

为了让解压即用的便携发行包在任何目录（或通过软链接）启动时都能零配置找到外置官方功能库的 `.ccm`，`cel(.exe)` 在启动初始化 `CodePath` 与 `code_server` 时严格执行以下协议：

1. **穿透软链解析物理安装根 `exe_dir`**：
   - 调用 `std::env::current_exe().and_then(std::fs::canonicalize)` 获取物理可执行文件绝对路径，取其父目录作为 `exe_dir`（例如将 `/usr/local/bin/cel` 软链到 `/opt/cel-1.0.0/cel` 时，`exe_dir` 精确解析为 `/opt/cel-1.0.0`，Windows 下自动剥离 `\\?\` UNC 前缀）。
2. **自动扫描并追加挂载 `cbin` 搜索路径（等价于内置 `code:add_pathz`）**：
   - 自动扫描 `<exe_dir>/lib/*`，按 `<feature>` 目录名 ASCII 字典序升序排列，将所有真实存在的 `<exe_dir>/lib/<feature>/cbin` 目录追加入 `CodePath.append` 尾部（保证跨平台模块解析顺序 100% 确定，不设顶层散装 `cbin/` 目录以避免归属不清）。
   - **同步注册 `code_server` 受信任代码根**：当前 `src/cel-eval/src/code_server.rs:794` 校验动态模块路径必须位于 `self.roots` 之内；因此启动时须同步将 `<exe_dir>/lib` 加入 `code_server` 的只读受信任 `roots`，确保运行期动态调用 `code:which`、`code:ensure_loaded`、`code:apply` 及运行时 `code:add_patha/add_pathz` 正常工作。
3. **五级确定性模块查找优先级**：
   - 当编译器链接器、`cel run`、`cel shell`、`cel lsp` 或运行时 `code_server` 解析模块 `M` 时，严格按以下优先级顺序命中首个有效模块：
     1. **用户显式前置路径**：命令行 `-pa DIR` 或运行期 `code:add_patha(DIR)`（后调用者排最前）。
     2. **当前业务项目与锁定依赖**：项目自身的 `cbin/*.ccm`、`src_dirs` 及 `cel.lock` 第三方依赖模块。
     3. **内嵌核心标准库**：`cel(.exe)` 二进制内部静态嵌入的 `std/*.ccm`（若用户项目存在同名本地模块但通过 `std::xxx` 显式限定调用，则强制命中内嵌 `std`）。
     4. **用户显式后置路径**：命令行 `-pz DIR`、环境变量 `CEL_CODE_PATH` 以及运行期 `code:add_pathz(DIR)`。
     5. **发行包相对路径官方功能库**：启动自动挂载的 `<exe_dir>/lib/<feature>/cbin/*.ccm`。
4. **`.ccm` 优先加载与 LSP 源码反查协同**：
   - 修正当前 `src/celc-project/src/code_path.rs:88` 中同目录 `.cer` 优先于 `.ccm` 的查找顺序：在挂载的 `cbin/` 目录中直接命中预编译 `<module>.ccm` 实现零前端解析加载；当 `cel lsp` 执行“跳转到定义（Go to Definition）”命中 `<exe_dir>/lib/<feature>/cbin/<mod>.ccm` 时，自动映射至兄弟目录 `<exe_dir>/lib/<feature>/src/<mod>.cer`（及 `<exe_dir>/lib/std/src/<mod>.cer`）打开对应行列源码。
5. **`CELX1` 自包含应用模式下的安全封口（防同目录劫持）**：
   - 当 `cel(.exe)` 检测到自身末尾带有 `CELX1` Trailer（即它是一个通过 `cel bundle-exe` 分发给最终用户的业务独立可执行程序 `my_app.exe`）时，**必须关闭 `<exe_dir>/lib/*/cbin` 的相对路径自动扫描**，仅加载内嵌 `std/*.ccm` 与自身 `CPL2` 归档内的模块，彻底杜绝攻击者在用户下载目录放置同名 `.ccm` 进行模块劫持（类似 Windows DLL Hijacking）。

## 4. 第二层设计：业务项目五类构建与交付产物规范

对标 Erlang/OTP 与现代单二进制工具链，Cel 为业务项目定义五类职责边界清晰的标准产物：

| 产物类别 | 扩展名 | 生成命令 | 类比对象 | 包含内容（目标规范） | 适用场景与运行方式 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **1. 单模块编译产物** | `.ccm` | `cel compile` | Erlang `.beam` / Python `.pyc` | 单模块的导出接口签名表、类型与 Actor Schema 描述、常量池、**预编译 Typed MIR / 字节码**、默认行号表 `LINE`（**默认不含源码**；仅显式 `--embed-source` 时写入压缩源码段 `SRCT`） | 项目 `cbin/` 与官方 `lib/<feature>/cbin/` 下的编译单元及 `code_path` 动态加载单元 |
| **2. 便携库/应用归档** | `.cpl` | `cel pack` | Erlang `.ez` / Java `.jar` | 应用清单（App/Vsn/Entry）、模块偏移目录表、项目及三方依赖的 `.ccm` 模块（默认不含内嵌 `std` 与外置官方库；传 `--include-sdk-libs` 时可一并打入引用的外置 `<feature>` `.ccm`） | 跨平台单文件应用或三方预编译库分发，通过 `cel run app.cpl` 启动 |
| **3. 可执行脚本包** | `.cps` | `cel escriptize` | Erlang `escript` | Unix `#!/usr/bin/env cel\n` 头 + 与 `.cpl` 同构的 `CPS2` 预编译模块归档（Windows 附带薄 `.cmd` 启动器） | 目标机已解压安装 `cel` 发行包时的超轻量（KB 级）命令行工具与微服务脚本 |
| **4. 自包含独立可执行文件** | 无 / `.exe` | `cel bundle-exe` | Deno `compile` / Bun `--compile` | 目标平台 `cel` 二进制克隆 + 尾部拼接 `CPL2`（**自动按依赖图打入项目模块 + 被引用的外置 `lib/<feature>/cbin/*.ccm`**）+ 64 字节 `CELX1` Trailer | **零外部依赖交付**：直接丢进裸机或 `distroless` 容器即可运行，目标机无需安装 `cel` 发行目录或 `clang` |
| **5. 签名生产发布与热更包** | `.cpr` | `cel release` / `cel upgrade` | OTP Release + Ed25519 代码签名 | `cel-arb` 签名信封（公钥 ID、单调反重放计数器、内容 SHA-256 根）+ 准入清单 `spawn-entries.txt` + 闭合依赖 `.ccm` 模块 + Actor `code_change` 契约 | 生产集群受控准入启动（`cel publish serve`）与不停机原子状态迁移热更新（`cel publish apply`） |

### 4.1 关键纠偏规则

1. **按交付形态精确控制官方库打包边界（彻底杜绝无脑塞入 `observer.html`）**：
   - **内嵌核心库 `std/*.ccm`**：永不打入任何业务产物（`.cpl` / `.cps` / `bundle-exe` / `.cpr`），始终由宿主 `cel` 本体提供。修正 `src/celc-project/src/bundle.rs:520` 后，最小两模块项目的 `.cpl` / `.cps` 体积从 `76.4 KiB` 直接回归至 **`< 1.5 KiB`**。
   - **外置官方功能库 `lib/<feature>/cbin/*.ccm`**：
     - `cel pack` / `cel escriptize` 默认不打入（目标机 `cel` 会通过相对路径 `lib/*/cbin` 自动挂载提供；若需拷给只有裸 `cel` 单文件的环境，可传 `--include-sdk-libs` 按需打入）。
     - `cel bundle-exe` 与 `cel release` 则通过编译期入口可达性依赖图（Module-Level Tree-Shaking），**只把业务代码实际引用到的外置 `<feature>` `.ccm` 模块自动封入包内**——没用到的功能包（例如未启用 Web Observer 或未用 XML/YAML）零字节打入。
2. **调试信息分级解耦与防误发源码剥离保险（Decoupled Debug & Auto-Strip Guard）**：
   - **严禁将“线上堆栈行号”与“携带源码正文”绑死在同一默认开关中**，否则会导致生产环境陷入“不开 debug 崩溃无行号、开了 debug 泄漏商业源码”的两难。`CCM2` 将调试与可复现构建拆分为三层独立契约：
     1. **生产默认带行号表（`LINE` 段默认开启，`--strip-debug` 可显式剥离）**：差分编码的 `(FuncId, OpIdx) -> (FileId, Line, Col)` 映射体积不足源码的 8%，不暴露任何业务逻辑，确保线上 Actor `EXIT` 堆栈、`cel_crash.dump` 与 `Observer` 火焰图天然具备源码行级定位；同时默认省略宿主机绝对路径与时间戳，保证逐字节可复现构建（Bit-for-Bit Reproducible）。
     2. **调试符号不带源码（`--debug-info` 开启 `LOCL` 段）**：额外保留寄存器及可恢复帧槽位到局部变量名的映射，供崩溃转储与调试器检视帧状态，仍不包含 `.cer` 源码正文。
     3. **显式内嵌压缩源码（仅 `--embed-source` 或 `--debug-info=full` 开启 `SRCT` 段）**：写入 zlib/deflate 压缩的 UTF-8 `.cer` 源码，供本地开发、测试联调环境直接从单包渲染带 `^^^^` 指示符的报错源码片段，以及支持 Web `Observer` / `cel shell` 在线点开模块查看源码与行覆盖率。
   - **交付打包自动剥离 `SRCT` 保险**：`cel pack`、`cel escriptize`、`cel bundle-exe`、`cel release` 在组装交付产物（`.cpl` / `.cps` / 独立可执行文件 / `.cpr`）时，**即便本地 `cbin/*.ccm` 缓存中带有 `SRCT` 源码段，打包器也默认自动剔除 `SRCT` 段并重算模块摘要**（除非打包命令自身也显式传入 `--embed-source`），从机制上彻底杜绝本地调试缓存导致生产包误泄源码。
3. **私有符号默认擦除匿名化与旁路 `symbols.map`（零性能损耗防逆向）**：
   - 鉴于 `celc-mir` 底层寄存器（`Reg(usize)`）、基本块（`Block(usize)`）与结构体字段读写指令（`Op::Field { index: usize }` / `Op::WithField`）本就采用纯数字下标，写出 `CCM2` 前默认执行一次轻量**私有符号擦除 Pass**：
     - **私有函数名索引化**：凡未列入模块 `export [...]` 的私有函数及泛型单态化内部特化实例，一律从字符串调用收敛为模块内连续 `FuncId(u32)` 下标（`STRT` 表不写入私有函数名；线上堆栈帧显示为 `<module>:$f<id> (<file>:<line>)`）。
     - **纯内部类型 `ValueShape` 匿名化**：通过静态边界可达性分析，凡不出现在公开导出签名、不属于 Actor `state` 热更 `Schema`、且不参与跨节点 Wire / `term_to_binary` / JSON 字段名反射编解码的内部 `Struct`/`Enum`，全部清空类型名与字段名字符串，仅保留物理槽位形状列表。
     - **性能与体积收益**：Cranelift JIT 编译后的机器码运行期 **0 损耗**；模块冷加载阶段省去约 30% 的短字符串反序列化分配，且模块内函数解析由 `HashMap<String, _>` 变为数组 `O(1)` 直取。
     - **旁路 `symbols.map` 离线还原**：支持 `cel compile --emit-symbol-map`（`cel release` 默认自动归档至构建机本地 `_build/releases/snapshots/<counter>/symbols.map`，**绝不打入交付包**），记录 `(module, $f<id>) -> 原始函数名/单态化签名`，供研发团队离线还原线上脱敏堆栈（开发调试如需在包内保留私有函数名，可显式传 `--keep-private-names`）。
4. **统一 `.cpr` 签名模型，终结双套签名口径**：
   - 废止 `src/cel-cli/src/main.rs` 中旧 `cel bundle sign` 将 `.so`/`.dll` 视为 `kind = 1` 原生 Actor 可执行体的遗留约定。
   - 所有生产签名包统一使用 `.cpr` 扩展名（底层复用 `cel-arb` Ed25519 信封格式）：常规开发发布使用 `cel release` 自动完成增量编译、Actor Schema / `code_change` 兼容性静态审计、持久化计数器递增与签名；高级离线签名流水线使用 `cel bundle sign` 对已生成的确定性构建目录离线签名，两者产出完全同构的 `.cpr` 格式。
5. **含原生 NIF 扩展项目的边界**：
   - 纯 Cel 项目产出的 `.cpl` / `.cps` / `.cpr` 100% 跨平台（OS/CPU 无关，加载后由目标机 `cel` 内置的 Cranelift JIT 生成本地机器码）。
   - 若项目在 `cel.config` 中声明了平台原生 NIF 动态库（`nifs`），打包器须在包头 `target_abi` 字段写入精确的 Target Triple（如 `x86_64-unknown-linux-gnu`），拒绝跨架构混用。

## 5. 二进制容器字节级格式规范

所有多字节整数统一采用 **小端序（Little-Endian）** 编码。

### 5.1 单模块预编译格式 `CCM2`（`.ccm`）

`CCM2` 既用于业务项目的 `cbin/*.ccm`、发行包外置功能库的 `lib/<feature>/cbin/*.ccm`，也作为 `cel(.exe)` 内部静态嵌入 `std/*.ccm` 的统一二进制格式。它采用固定 32 字节文件头 + 分段目录表（Section Table）+ 尾部 32 字节 SHA-256 校验摘要设计，同时兼容加载器通过前 4 字节魔数分流识别历史 `CCM1`/`UCM1`。

| 字节偏移 | 字段名 | 类型 | 说明 |
| ---: | :--- | :--- | :--- |
| `0..4` | `magic` | `[u8; 4]` | 固定魔数 `b"CCM2"`（旧明文缓存格式为 `b"CCM1"` / `b"UCM1"`） |
| `4..6` | `format_major` | `u16` | 容器主版本号（当前为 `2`，不兼容变更时递增） |
| `6..8` | `format_minor` | `u16` | 容器次版本号（当前为 `0`，向后兼容新增可选段时递增） |
| `8..12` | `compiler_abi` | `u32` | Typed MIR / 标准库内建符号 ABI 版本号，不匹配时明确报版本错误 |
| `12..16` | `flags` | `u32` | `bit 0`: `HAS_LINE_TABLE`（默认置 1，`--strip-debug` 置 0）；`bit 1`: `HAS_DEBUG_LOCALS`（`--debug-info`）；`bit 2`: `HAS_EMBEDDED_SOURCE`（`--embed-source`）；`bit 3`: `DETERMINISTIC`（默认置 1）；`bit 4`: `HAS_ACTORS`；`bit 5`: `PRIVATE_SYMBOLS_STRIPPED`（默认置 1，`--keep-private-names` 置 0） |
| `16..20` | `section_count` | `u32` | 分段目录条目数（标准构建为 5 段，全量调试最高 7 段） |
| `20..24` | `module_name_id` | `u32` | 模块名在 `STRT` 字符串表中的索引 |
| `24..32` | `source_digest64` | `u64` | 原始源码与宏依赖闭包的 64 位指纹（仅用于本地增量编译命中判定） |

紧随文件头的是 `section_count` 个 16 字节的 `SectionEntry { tag: [u8; 4], flags: u32, offset: u32, len: u32 }`：
- **`STRT`（String & Atom Table，必选）**：仅存放 `export` 导出符号、跨模块外部调用目标名、Atom 字面量及跨边界序列化/Actor `Schema` 必需的字段名（默认已剔除全部模块私有函数名与纯内部 Struct 字段名）。
- **`SIGN`（Export, Dependency & Macro Summary，必选）**：导出的函数签名（名称、元数、同步/异步属性）、公开名义类型与 Trait 定义、Actor `Schema`（`actor_type_id`、`state_version`、Handler 列表）、**预提取依赖闭包（`imports`、`referenced_modules`、`macro_refs`）**、预计算 `module_info` 摘要以及**二进制序列化的导出宏定义表（`MacroDefinitions`）**。增量检查（`cel check`）、依赖拓扑扫描与 `cel lsp` 补全只需读取 `SIGN` 段，无需解码 `TMIR`。
- **`CNST`（Constant Pool，必选）**：去重的整数、浮点数、字符串与二进制字面量（`<<...>>`）常量池。
- **`TMIR`（Precompiled Binary Module & Lowered MIR，必选）**：为同时满足**跨模块泛型单态化/Actor 状态机链接**与**具体函数零降级直跑**，采用双层紧凑二进制编码：
  1. **驻留化二进制模块 IR**：已完成词法、语法解析、条件编译、模块内宏展开与**私有符号匿名化**（私有函数名擦除为 `_f<id>`、纯内部类型擦除为 `_T<id>`、所有标识符映射为 `STRT` 的 `StrId(u32)`、源码位置映射为 `LINE` 索引），加载时完全跳过 `celc-lexer` 与 `celc-parser`，同时完整保留泛型模板与 Actor 声明供跨模块单态化链接器消费。
  2. **可选预降级同步函数流（`nested::Function` 二进制表）**：对于无未决泛型参数的纯同步具体函数/封闭入口，直接持久化已完成 HIR/Effect/Ownership 检查、Clone 消除、CFG 化简及内部 `ValueShape` 字段匿名化的 `nested::Function` SSA 指令流。
- **`LINE`（Line Mapping，默认开启，`--strip-debug` 可剥离）**：采用前缀差分（Delta-Encoded）编码指令偏移到源文件名相对标识及行列号的映射，体积通常不足源码的 8%，不携带任何源码字符。
- **`LOCL`（Local Slot Symbols，可选，`--debug-info` 开启）**：记录寄存器与可恢复帧槽位的局部变量名与类型调试元数据，不含源码正文。
- **`SRCT`（Compressed Source Text，可选，仅 `--embed-source` / `--debug-info=full` 开启）**：存放 4 字节未压缩长度 + zlib 压缩后的原始 UTF-8 `.cer` 源码字节流。所有下游交付打包器（`pack` / `escriptize` / `bundle-exe` / `release`）默认执行无损段裁剪：若未显式透传 `--embed-source`，在封装时直接移除 `SRCT` 段目录项与数据块、清除 `flags` 的 `HAS_EMBEDDED_SOURCE` 位并重新计算末尾 SHA-256，无需重新编译 `TMIR`。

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
| Pre-Linked Execution Image (EXEC 可选快路径块, Header flags bit2): |
|   - 同步入口应用：已封闭链接、Tree-Shaking、单态化与所有权校验后  |
|     的二进制 Vec<nested::Function> SSA MIR（启动直入 Cranelift）  |
|   - 异步/Actor 应用：已封闭链接、Tree-Shaking 与私有符号擦除后的  |
|     单一预链接二进制 Program 镜像（跳过运行期多模块解析与重链接） |
+-------------------------------------------------------------------+
| Package SHA-256 Digest (32 Bytes, 覆盖 Header 至 EXEC 块末尾)     |
+-------------------------------------------------------------------+
```

借助 `Module Index + EXEC 预链接块` 双结构：`cel run app.cpl`（及 `app.cps`、`bundle-exe`）冷启动时直接走 `EXEC` 快路径——**零词法分析、零语法解析、零跨模块重链接、同步入口零 MIR 重降级**，亚毫秒级直达 Cranelift JIT；而当业务代码在运行期动态调用 `code:which`、`code:exports` 或 `code:apply` 时，则通过 `Module Index` 二分查找按需解码对应单模块的 `CCM2` 镜像。

### 5.3 零 `clang` 自克隆单文件可执行格式 `CELX1`（`cel bundle-exe`）

由于采用单一 `cel` 可执行程序架构，构建本机独立可执行文件**无需任何外部底座文件**——`cel` 直接以自身（`std::env::current_exe()`）为底座克隆生成：

1. **获取纯净 `cel` 底座字节流**：本机打包直接读取当前运行的 `std::env::current_exe()`（若底座本身已带 `CELX1` Trailer 则按 `payload_offset` 截回原始 `cel` 长度）；跨平台打包（`--base-binary <target-cel-path>`）读取对应目标平台官方发行包中的 `cel` / `cel.exe`。
2. **闭合收集外置功能库依赖**：对业务入口执行静态可达性分析，将项目自身 `.ccm`、三方依赖 `.ccm` 以及实际引用到的 `<exe_dir>/lib/<feature>/cbin/*.ccm` 一并打入 `CPL2` 载荷（内嵌 `std/*.ccm` 已在 `cel` 底座内，无需重复打入）。
3. **页对齐拼接与写入固定 64 字节 `CELX1` Trailer Footer**：将 `cel` 底座填充至 **4096 字节页边界**，追加 `CPL2` 归档，并在最末尾写入 64 字节 `CELX1` Footer：

| Footer 内偏移 | 字段名 | 类型 | 说明 |
| ---: | :--- | :--- | :--- |
| `0..8` | `payload_offset` | `u64` | 内嵌 `CPL2` 归档相对于可执行文件起始处（`0`）的字节偏移（4096 对齐） |
| `8..16` | `payload_len` | `u64` | 内嵌 `CPL2` 归档的总字节长度 |
| `16..20` | `flags` | `u32` | 固化运行策略位（如 `bit 0`: `--service` 常驻模式；`bit 1`: 默认 `--no-io` 沙箱） |
| `20..24` | `header_version` | `u32` | Trailer 结构版本号（固定为 `1`） |
| `24..56` | `payload_sha256` | `[u8; 32]` | 内嵌 `CPL2` 归档的 SHA-256 校验值 |
| `56..64` | `trailer_magic` | `[u8; 8]` | 固定结尾魔数 `b"CELX1\0\r\n"` |

**`cel` 启动入口双模自检协议与安全封口**：
- `cel` 的 `main()` 在解析任何命令行子命令之前，首先打开 `std::env::current_exe()` 执行一次 `seek(SeekFrom::End(-64))` 读取末尾 64 字节（耗时 `< 0.1 ms`）。
- **命中 `CELX1`（自包含应用模式）**：校验 `payload_offset + payload_len + 64 == file_size` 及 `payload_sha256` 后，**立即锁死禁用所有工具链 CLI 子命令，并禁止自动扫描 `<exe_dir>/lib/*/cbin`**（防同目录模块劫持），将全部 `argv[1..]` 原样注入 `application:args()` 并直接运行内嵌 `CPL2` 的入口模块。
- **未命中 `CELX1`（工具链宿主模式）**：按 **§3.3** 自动挂载 `<exe_dir>/lib/*/cbin`，正常进入 `cel` 命令行子命令分派。
- **平台注意事项**：
  - **禁止二次 `strip`**：官方 `cel` 在编译出厂时已通过 `strip = "symbols"` 剥离符号表；对 `cel bundle-exe` 生成后的成品可执行文件不得再次执行系统 `strip`，否则会截断末尾追加的 `CPL2` 载荷。
  - **macOS 代码签名**：在 Apple Silicon（`aarch64-apple-darwin`）上，修改 Mach-O 文件末尾后需重新生成 Ad-hoc `LC_CODE_SIGNATURE`（macOS 本机打包自动调用 `codesign -f -s -`，跨平台打包由内置 Mach-O Ad-hoc 签名器补齐）。

### 5.4 签名生产发布包 `.cpr`（`CEL-ARB` 容器契约）

`.cpr` 面向需要密码学防篡改、防回滚重放与在线热更新的生产集群，沿用 `src/cel-arb` 的 Ed25519 签名容器，内部条目规范化如下：

| 条目路径 | Entry `kind` | 规范内容 |
| :--- | :---: | :--- |
| `(Bundle Header)` | — | `target = "cel-bytecode-v2"`（兼容过渡期 `"cel-source-v1"`）、`abi_major = 2`、`key_id`、单调递增 `release_counter`、Ed25519 签名 |
| `manifest` | — | `app`、`vsn`、`entry`、`counter`、`compiler_abi` |
| `metadata/spawn-entries.txt` | `2` | 显式声明允许导出的 Actor、Handler 白名单、实例池容量上限与 I/O 权限（无此清单拒绝作为 Actor 服务发布） |
| `metadata/actor-schemas.bin` | `2` | 各导出 Actor 的 `Schema` 版本、字段布局哈希与 `code_change(from_vsn -> to_vsn)` 迁移入口索引 |
| `modules/<module>.ccm` | `2` | 确定性编译且剥离 `SRCT` 的项目模块及按需引用的非内嵌功能库 `CCM2` 镜像（过渡期 `cel-source-v1` 为 `<module>.cer`） |
| `nifs/<target>/<name>.so\|.dll` | `1` | **仅限显式启用 NIF 的平台特定包**：受同一 Ed25519 根签名保护的原生 NIF 扩展库（不再用于普通 Cel Actor 代码） |

## 6. 分阶段整改与工程落地路线图

按 **P0 $\rightarrow$ P1 $\rightarrow$ P2** 三步平滑演进：

### P0：立即止血、发行包瘦身与相对路径 `cbin` 自动挂载就绪

1. **开启 Release 符号剥离**：在根目录 `Cargo.toml` 的 `[profile.release]` 中增加 `strip = "symbols"`，使 `cel` 主二进制直接从 34.3 MiB 降至 **~29.5 MiB**。
2. **下线 64.4 MiB 僵尸静态库**：
   - 修改 `scripts/release-linux.sh`、`scripts/release-macos.sh`、`scripts/release-windows.ps1`、`scripts/package-windows-candidate.ps1`，移除 `cel-value-runtime` 构建与 `lib/` 复制，并将 `src/cel-value-runtime/Cargo.toml` 的 `crate-type` 收敛为 `["rlib"]`。
3. **落地官方功能库预编译与 `<exe_dir>` 相对路径自动 `add_pathz`**：
   - 在 `cel` 启动路径（`cel-eval` / `code_path` / `code_server`）实现穿透软链解析 `<exe_dir>`，自动扫描挂载 `<exe_dir>/lib/*/cbin` 至 `CodePath.append` 及受信任只读 `code_roots`，并调整 `code_path::which` 在 `cbin` 中优先匹配 `.ccm`。
   - 更新 `scripts/release-*` 打包脚本：将 `stdlib/` 下除 `std` 以外的所有官方功能目录统一执行 `cel compile --deterministic` 编译至发行包的 `lib/<feature>/cbin/*.ccm`（同时把随包供 LSP 查阅的源码规整至 `lib/std/src/*.cer` 与 `lib/<feature>/src/*.cer`）。
4. **修复 `.cpl` / `.cps` 强塞 `observer.html` 的缺陷并解除 `celc-cli` 冗余耦合**：
   - 删除 `src/celc-project/src/bundle.rs:520-522` 无条件注入 `OBSERVER_ASSET_SOURCE` 的逻辑（后续进一步可将 `observer_assets` 作为首个外置模块迁入 `lib/observer_ui/cbin/`）。
   - 将 `emit-mir` 直接对接 `celc-mir`，从 `src/cel-cli/Cargo.toml` 移除 `celc` 依赖。

### P1：预编译二进制产物实质化（`CCM2` + `std/*.ccm` 预编译内嵌）

1. 在 `celc-mir` 与 `celc-project` 中实现私有符号擦除 Pass（内部函数转 `FuncId(u32)`、纯内部 `ValueShape` 字段名擦除与旁路 `symbols.map` 输出）及确定性二进制序列化/反序列化，落地 **§5.1 `CCM2`**（`STRT` / `SIGN` / `CNST` / `TMIR` / `LINE` / `LOCL` / `SRCT` + SHA-256 及打包自动剥离 `SRCT` 机制）。
2. 将 `cel(.exe)` 内嵌的 `stdlib/std/*.cer` 由明文字符串 `include_str!` 升级为构建期预编译的 `std/*.ccm`（`CCM2` 二进制表），彻底消除运行期重复解析核心标准库的开销。
3. 将 `cel compile`、`cel pack`、`cel escriptize`、`cel release` 默认输出切换至 `CCM2` / `CPL2` / `CPS2` / `cel-bytecode-v2`（加载器保留对 `CCM1` / `CPL1` / `CPS1` / `cel-source-v1` 的只读兼容）。

### P2：单一 `cel` 自克隆独立可执行打包（`cel bundle-exe`）

1. 在 `src/cel-cli/src/main.rs` 入口顶部加入 64 字节 `CELX1` Trailer 检测、CLI 子命令封口与禁用外部相对路径扫描逻辑。
2. 在 `build_cli.rs` 新增 `cel bundle-exe [DIR|FILE.cpl] [--base-binary FILE] [--out OUTPUT]`，自动按依赖图收集项目模块与被引用的 `lib/<feature>/cbin/*.ccm` 模块打入 `CPL2`，克隆 `cel` 底座拼接 `CELX1` Trailer 生成零外部依赖独立可执行程序。
