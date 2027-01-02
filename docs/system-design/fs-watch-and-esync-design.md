# Cel 内置跨平台文件监听（`std.fs_watch`）与 `stdlib/eSync` 标准库化技术设计方案

## 1. 背景与架构演进目标

早期 `e-asi/eSync` 作为 Cel 生态的实时增量热编译、级联热加载与配表热刷引擎，在架构上沿用了外挂子进程方案：通过 `std::port:open_packet4` 启动 `priv/fileSync`（Linux `x86_64` ELF）或 `priv/fileSync.exe`（Windows `x86_64` PE32+）两个预编译 Go `fsnotify` 可执行文件，完成 `4000 ms` `<<"init">>` 握手后被动收包。

结合 `cel`（`next_perf` 分支）与 `eSync` 源码核查，外挂 Go 子进程方案存在六项结构性短板：

1. **跨平台与单二进制分发断裂**：`priv/` 仅包含 `x86_64` Linux 与 Windows 二进制，macOS（Apple Silicon / Intel）与 Linux `aarch64` 环境无法直接启动监听，且违背了 `cel` 单可执行文件自包含分发的工程哲学。

2. **线程与内存开销偏重**：在 `src/cel-nested-vm/src/std_io/protocols/port.rs` 中，每次 `port:open` 均需在 Cel 进程内派生 `cel-port-in-<pid>` 与 `cel-port-out-<pid>` 两个专用阻塞管道线程，叠加外部 Go 子进程自身的 4\~6 个运行时线程与约 10 MiB 堆内存。

3. **权限暴露面扩大**：默认热更主路径本已在进程内通过 `std.compile`（`compile:files_batch/1`）与 `code:atomic_load/1` 完成，却仅因文件监听被迫向 VM 传入 `--allow-port fileSync` 开放外部子进程执行白名单。

4. **Docker 跨系统挂载卷与受限容器缺乏诊断与回退**：Go `fsnotify` 仅绑定宿主机内核事件，遇到 Windows `/mnt/c`（NTFS 跨内核挂载进 WSL2 Docker）或 NFS / SMB / FUSE 网络挂载卷不产生 Linux `inotify` 事件时会直接静默失明；遇到高密度容器 `fs.inotify.max_user_watches` 配额耗尽或 `seccomp` 禁用系统调用时缺乏明确诊断与自动回退；在 macOS 下基于 `kqueue` 逐文件打开 FD 极易触顶 `ulimit -n`。

5. **高频噪声目录在内核层全量监听浪费资源**：版本控制与 IDE 目录（`.git`、`.svn`、`.hg`、`.idea`、`.vscode`、`node_modules` 等）以及编辑器临时交换文件（`*.swp`、`*~`、`.#*`、`4913`）变动极度频繁但对业务完全无用，若不从底层监听树注册阶段直接剪枝，既白白消耗数千个内核 `inotify` watch 描述符，又在每次 `git status` 或 IDE 索引时引发大量无效系统调用与协程唤醒。

6. **目录策略被迫双端重复维护**：`eSync_filter.cer` 需要把 `baseDir`、`monitorExt` 与 `extraDirs`（`addExtra`、`addOnly`、`only`、`del`）编码为命令行字符串传给 Go 子进程，并在双端重复维护过滤逻辑。

### 演进目标

本次改造分两层一次性收口，彻底实现全平台零外部二进制依赖、内核级噪声目录剪枝与平台自适应诊断的原生热更闭环：

| 演进层级 | 目标模块 / 目录 | 核心定位与变更摘要 | 
| ----- | ----- | ----- | 
| **Tier-1 内嵌核心标准库** | `stdlib/std/fs_watch.cer` + `fs_watch_core.rs` + `protocols/fs_watch.rs` | 基于 Rust `notify 8.2` + `walkdir 2.5` 在运行时内置非阻塞跨平台文件监听器（Tier-1 标准库由 89 模块扩充至 **90 模块 / 1,381 导出函数**），原生支持**内核级目录剪枝与丰富文件过滤**、按需滑动防抖合并、不支持平台/受限容器启动诊断与 Docker/NFS `PollWatcher`（含内容哈希对比防亚秒漏检）无缝回退。 | 
| **Tier-2 内置生产级标准库** | `stdlib/eSync/` | 将改造后的 `eSync` 正式迁入 `cel` 仓库 `stdlib/eSync/`，成为继 `eWSrv`、`eWCli`、`eNet`、`eLog`、`gTimer` 之后的 **第 6 大 Tier-2 官方标准库**；彻底移除 `priv/fileSync*` 与 `--allow-port` 依赖，将后缀、排除目录、`del`/`only`/`addOnly` 策略直推内核监听层，随 `cel` 自动发现预编译 `.ccm`，任何项目或交互式 Shell 直接 `import eSync.` 开箱即用。 | 

## 2. 非阻塞 C1M 调度、内核级剪枝过滤与跨平台 / 容器诊断架构

### 2.1 为什么内置监听对 C1M 调度器是严格的 `0 µs` 阻塞？

在 Cel 运行时中，跑 `.cer` 代码的 C1M 调度线程（`ProcEngine` Worker）与阻塞型系统事件严格解耦。`std.fs_watch` 同时打通 `std_io::protocols` 异步协议架构与 C1M 无栈协程 JIT 直通桥（`ProcFsWatchBridge`）：

```
flowchart LR
    K["OS 内核事件 (inotify / FSEvents / ReadDirectoryChangesW / kqueue) 或 PollWatcher"] --> P["底层剪枝目录树 & Raw 事件预过滤 (0 噪声唤醒)"]
    P --> Q["有界 mpsc 原始事件队列 (4096 上限，满载置位 Overflow)"]
    Q --> D["Tokio 协议分片按需滑动防抖合并 (静默期 0 定时器线程空转)"]
    D --> W["完成挂起 Job 并唤醒 <= 320B C1M 无栈协程帧"]
    W --> C["推回 C1M 归属核就绪队列 (FileSyncWatcher Actor 恢复执行)"]

```

1. **内核等待完全隔离在 C1M Worker 之外**：`notify::RecommendedWatcher` 在底层由独立的轻量系统监听后端托管（Linux 阻塞在 `inotify` fd，macOS 挂载 `FSEvents` 目录树事件流，Windows 挂载 IOCP `ReadDirectoryChangesW`），无文件变更时处于内核态休眠，`0%` CPU 占用。

2. **C1M 无栈协程 `(0, 0)` 零回退挂起让核**：`std::fs_watch::*` 完整接入 `proc_syntax` $\rightarrow$ `owned_table_points` $\rightarrow$ `proc_lower` $\rightarrow$ `owned_async::ProcFastOp` $\rightarrow$ `ProcFsWatchBridge` $\rightarrow$ `proc_engine` 全链路，并在 `scheduled_actor.rs` 中将 `"std::fs_watch::recv"` 列入长驻空闲等待豁免（免受单请求超时误杀且不阻塞业务 I/O 排空）。当 `FileSyncWatcher` Actor 调用 `fs_watch:recv(handle)` 时，C1M 无栈协程立即挂起让核，全程 `last_c1m_fallback_counts() == (0, 0)`。

3. **按需滑动时间窗防抖（免除常驻 Tick 线程）**：不引入额外常驻定时器线程，而是在 `recv` 异步任务内按需聚合——收到第 1 条通过过滤器的有效事件后启动 `tokio::time::sleep(debounce_ms)`（附带最大批处理上限 `max_batch_wait_ms = max(debounce_ms * 4, 50ms)`，防止持续高频写入饿死），将窗口内的多步写入风暴原地去重折叠为单次批量唤醒。

4. **生命周期强绑定与零句柄泄漏**：`FsWatchHandle` 绑定创建方 Actor 的 `SocketOwner` 与 C1M 进程 `owns_resources` 标记。一旦持有句柄的 Actor 执行 `stop()`、异常退出或 VM 停机，`Drop` 自动触发底层 `Watcher`、`cel-fswatch-aux` 辅助线程与全部内核 watch fd 的确定性释放。

### 2.2 内核级噪声目录剪枝与多维文件过滤机制（`WatchFilter` / `FilterOpts`）

针对工程目录中 `.git`、`.svn`、`.idea`、`node_modules` 等高频无用变动，`fs_watch_core.rs` 实现了**注册期内核树剪枝 + 运行期动态目录分流 + 回调期零分配预过滤**的三层过滤体系：

1. **第一层：向 OS 注册监听前的物理目录树剪枝（`0` 内核 watch 占用）**：

   * 在基于逐目录描述符的后端（Linux `inotify`、BSD `kqueue` 与跨平台 `PollWatcher`）上，递归监听 `watch(handle, root, true)` **绝不盲目调用底层全树递归**，而是使用 `WalkDir::into_iter().filter_entry(...)` 先按 `WatchFilter::allows_dir` 剪枝：

   * 一旦命中 `exclude_dirs`（默认包含 `.git`、`.svn`、`.hg`、`.bzr`、`.jj`、`.idea`、`.vscode`、`.vs`、`.fleet`、`.cursor`、`node_modules`、`__pycache__`、`.pytest_cache`、`.mypy_cache`、`.ruff_cache`、`.gradle`、`.cache`、`.DS_Store`，并支持如 `"src/generated"` 的相对子树前缀）、隐藏目录（`ignore_hidden = true` 且不在 `allow_hidden` 白名单中）或以 `"/"` 结尾的目录排除 Glob（如 `"build_*/"`），遍历器**连该目录的 `readdir()` 都不进入**，仅对剪枝后放行的有效业务目录逐个挂载 `RecursiveMode::NonRecursive` 监听句柄。

   * 实测在包含 12+ 个 `.git/*`、`.svn/*`、`.idea/*`、`.vscode/*`、`node_modules/*` 子目录的工程中，`watched_count(h)` 严格只注册有效业务目录（如精确为 `5`），`.git/objects` 或 `.idea/workspace.xml` 发生数千次写入时内核事件数为 **0**。

2. **第二层：运行期动态新建子目录的无死锁异步挂载与追赶扫描（`cel-fswatch-aux`）**：

   * 由于 `notify` 的 `inotify` 后端在其 `EventLoop` 线程上同步执行事件回调，若在回调内直接调用 `watcher.watch()` 会导致命令通道自死锁。

   * `fs_watch_core.rs` 采用按需惰性启动的 `cel-fswatch-aux` 辅助线程处理动态目录创建：运行期新建 `.hg` 或 `.idea` 目录时被 `allows_dir` 直接拦截（`watched_count` 保持不变）；新建合法的 `src/new_pkg/sub`（如 `mkdir -p` 紧跟微秒级写文件）时，辅助线程立即补挂 `NonRecursive` 监听并执行一次快速文件追赶扫描（Catch-up Scan），确保 `mkdir -p` 瞬间写入的新文件 **100% 零漏检**。

   * 动态调用 `fs_watch:set_filter(h, new_filter)` 追加排除目录时，底层立即对已被新规则排除的已挂载目录执行 `watcher.unwatch()` 释放内核配额。

3. **第三层：丰富文件后缀、临时文件与 Glob 预过滤**：

   * **编辑器噪声文件自动剔除（`ignore_temp = true`）**：底层直接丢弃 `*~`、`*.swp`、`*.swo`、`*.swx`、`*.tmp`、`*.bak`、`.#*`（Emacs 锁）、`#*#`（自动保存）以及 Vim 探测文件 `4913`；

   * **后缀与路径 Glob 组合**：支持 `include_exts`（如 `[".cer", ".ccm"]`）、`exclude_exts`、`include_globs`（如 `["cel.config", "src/**/*.cer"]`，与 `include_exts` 取并集）、`exclude_globs`、`allow_hidden`（如单独放行 `[".env"]`）以及 `case_insensitive_ext` 大小写无关后缀匹配。

### 2.3 全平台、受限容器启动诊断与 `PollWatcher` 回退契约

`std.fs_watch` 提供 `'auto'`（默认）、`'native'` 与 `'poll'` 三态模式，并针对不支持平台或受限容器在启动阶段立即给出可操作提示：

| 运行环境 / 异常场景 | `'native'` 强制原生模式启动返回 | `'auto'` 默认模式启动行为 | 
| ----- | ----- | ----- | 
| **Linux / macOS / Windows / FreeBSD 正常宿主环境** | 成功激活 `inotify` / `fsevents` / `windows` / `kqueue` | 激活原生内核后端，`0%` 空闲 CPU | 
| **不支持原生内核通知的目标平台（如 WASI / 未知嵌入式 OS）** | 启动立即返回 `Err("fs_watch native backend is not supported on platform os=..., arch=...; switch to mode 'auto' or 'poll'...")` | 自动回退至 `PollWatcher`，打印启动告警并通过 `backend/1` 返回 `"poll(fallback:...)"` | 
| **受限 Docker / K8s 容器 `seccomp` 拦截 `inotify_init1`（`ENOSYS` / `EPERM`）** | 返回明确修复提示：检查容器 seccomp profile 或改用 `'auto'` / `'poll'` 模式 | 自动无缝降级至 `PollWatcher`，`is_fallback_poll(h) == Ok(true)` | 
| **高密度容器 `fs.inotify.max_user_watches` / `max_user_instances` 耗尽（`EMFILE` / `ENOSPC`）** | 返回明确 `sysctl fs.inotify.max_user_watches=524288` 扩容指引或建议开启 `exclude_dirs` / `'poll'` | 自动无缝降级至 `PollWatcher` 并输出告警提示 | 
| **Windows `/mnt/c` 跨内核挂载进 Docker / NFS / SMB / FUSE 网络盘** | 原生初始化虽成功但远端内核不推 VFS 事件 | 设置环境变量 `CEL_FS_WATCH_POLL_MS=300` 或配置 `'poll'` 后启用 `PollWatcher`（已开启 `.with_compare_contents(true)` 内容哈希比对，彻底解决 `PollWatcher` 秒级 `mtime` 截断导致的亚秒连续覆写漏检） | 

### 2.4 编辑器“原子写保存”折叠与事件队列溢出（`Overflow`）自愈

1. **原子替换保存防抵消折叠**：

   * 主流编辑器（Vim、Neovim、JetBrains IDE、VS Code）保存 `foo.cer` 时普遍采用**写临时文件 `.foo.cer.tmp`** $\rightarrow$ **`rename` 原子覆盖 `foo.cer`**。由于临时文件被过滤而目标文件触发 `Create`/`Modify` 或 `Remove -> Create`，防抖合并表 `IndexMap<String, WatchKind>` 严格执行状态机折叠：

   * 同一路径在防抖窗口内先后出现 `Create` + `Modify` 合并为 `'create'`；先后出现 `Remove` + `Create`/`Modify`（原子替换）**强制折叠为 `'modify'`**（绝不相互抵消）；纯读取事件 `EventKind::Access(_)` 在回调入口直接丢弃。

2. **内核或通道事件溢出（`Rescan` 信号自愈）**：

   * 当大规模 `git checkout` 或代码生成瞬间爆发海量事件触发内核 `IN_Q_OVERFLOW`（`Flag::Rescan`）或内部有界通道（容量 `4096`）满载时，监听器原子置位 `overflow_flag`，在下一次 `recv` 返回批次首部插入 `{ kind: 'overflow', path: "" }`。`eSync` 收到 `'overflow'` 后自动触发基于内存 FNV-1a 内容哈希的增量重扫，确保**零内存暴涨、零模块漏热更**。

3. **严格 `--io-root` 沙箱对齐**：

   * 所有监听注册路径均经 `io_root` 规范化与边界校验，拒绝 `..` 或软链接越界逃逸，并将回调事件统一归一化为相对沙箱根的正斜杠 `/` 路径，全程**零 `std.port` / 零 `--allow-port` 依赖**。

## 3. 第一阶段：`cel` 编译器与运行时内置 `std.fs_watch` 实现清单

### 3.1 新增依赖（`src/cel-nested-vm/Cargo.toml`）

```
notify = "8.2"
walkdir = "2.5"

```

### 3.2 编译器、MIR、`ProtocolHub` 与 C1M 无栈 JIT 全链路挂载点

| 序号 | 目标文件 | 核心实现职责 | 
| ----- | ----- | ----- | 
| 1 | `src/celc-parser/src/runtime_primitives.rs` | 定义 10 项 `FS_WATCH_OPS` 原语签名并在 `protocol_signature()` 注册 `"fs_watch"`（自动获得全部 `*_timeout` 包装支持），同步登记至 `docs/runtime-api/system-primitives.md`。 | 
| 2 | `src/celc-async-mir/src/builtins.rs` | 在异步协议内建表注册 `("fs_watch", FS_WATCH_OPS)`。 | 
| 3 | `src/cel-nested-vm/src/fs_watch_core.rs` | 核心引擎：`WatchFilter`（目录剪枝、后缀、Glob、隐藏/临时文件过滤）、`WalkDir` 逐目录剪枝挂载、`cel-fswatch-aux` 无死锁动态子目录挂载与追赶扫描、平台/容器错误分类诊断、开启 `compare_contents(true)` 的 `PollWatcher` 回退与滑动防抖合并器。 | 
| 4 | `src/cel-nested-vm/src/std_io/protocols/fs_watch.rs` & `protocols.rs` | 协议门面与 `SocketOwner` 句柄表集成；为 `open` / `set_filter` / `watch` / `unwatch` / `backend` / `platform_info` / `watched_count` / `inject_overflow` / `close` 提供同步内联快路径，`recv` 走异步防抖聚合；将协议结果 `"Vec<String>"` / `"Vec<Binary>"` 批量上限提升至 `512`（单批最高 256 条事件）。 | 
| 5 | `src/cel-nested-vm/src/scheduled_actor.rs` | 将 `"std::fs_watch::recv"` 纳入常驻空闲等待豁免列表（不计入在途业务 I/O 排空阻塞，不受短请求期限误中断）。 | 
| 6 | `proc_syntax.rs` / `owned_table_points.rs` / `proc_lower.rs` / `owned_async.rs` / `proc_io_bridge.rs` / `proc_engine.rs` | 打通 C1M Cranelift 无栈协程直通指令 `ProcFastOp::FsWatch*` 与 `ProcFsWatchBridge`，标记 `owns_resources = true` 确保 C1M 进程退出时确定性回收全部 watcher 句柄，实现 `(0, 0)` 零回退。 | 
| 7 | `stdlib/std/fs_watch.cer` & `src/celc-project/src/lib.rs` | 新增第 **90** 个 Tier-1 内嵌标准库模块，导出 `FilterOpts`、`WatchOpts`、`WatchEvent` 及 23 个类型安全接口。 | 

`FS_WATCH_OPS` 底层宿主原语签名：

```
pub const FS_WATCH_OPS: &[ProtocolOp] = &[
    ("open", &[("mode", "String"), ("debounce_ms", "u64"), ("poll_interval_ms", "u64")], "u64"),
    ("set_filter", &[("handle", "u64"), ("flags", "u64"), ("rules", "Vec<String>")], "bool"),
    ("watch", &[("handle", "u64"), ("path", "String"), ("recursive", "bool")], "bool"),
    ("unwatch", &[("handle", "u64"), ("path", "String")], "bool"),
    ("recv", &[("handle", "u64")], "Vec<Binary>"),
    ("backend", &[("handle", "u64")], "String"),
    ("platform_info", &[], "String"),
    ("watched_count", &[("handle", "u64")], "u64"),
    ("inject_overflow", &[("handle", "u64")], "bool"),
    ("close", &[("handle", "u64")], "bool"),
];

```

### 3.3 Tier-1 标准库门面（`stdlib/std/fs_watch.cer`）

```
module fs_watch.
export [
    FilterOpts,
    WatchOpts,
    WatchEvent,
    default_exclude_dirs/0,
    default_filter/0,
    raw_filter/0,
    ext_filter/1,
    default_opts/0,
    poll_opts/2,
    platform_info/0,
    is_native_supported/0,
    open/0,
    open_debounce/1,
    open_with/1,
    set_filter/2,
    watch/3,
    watch_recursive/2,
    watch_non_recursive/2,
    unwatch/2,
    recv/1,
    recv_timeout/2,
    backend/1,
    is_fallback_poll/1,
    watched_count/1,
    inject_overflow/1,
    close/1
].

```

## 4. 第二阶段：`eSync` 迁入 `stdlib/eSync/` 原生化重构

### 4.1 `stdlib/eSync/` 目录结构与自动发现链路

```
stdlib/
├── std/
│   ├── fs_watch.cer          # 新增：第 90 个 Tier-1 内嵌跨平台监听标准库
│   └── ...
├── eWSrv/
├── eWCli/
├── eNet/
├── eLog/
├── gTimer/
└── eSync/                    # 新增：第 6 大 Tier-2 官方生产级标准库（彻底移除 priv/ Go 二进制）
    ├── cel.config            # {app, eSync}. {vsn, "2.0.0"}. {src_dirs, ["src"]}. {out_dir, "cbin"}.
    ├── cbin/*.ccm            # 6 个预编译字节码产物（SDK 与 Release 发行包自动挂载）
    └── src/
        ├── eSync.cer         # Engine、HookStore 与基于 std.fs_watch 的原生 FileSyncWatcher
        ├── eSync_config.cer  # 动态内存配置模块 esCfgSync:getv/1 编译与热加载
        ├── eSync_deps.cer    # .cer import / ?mod::MACRO 反向依赖 DAG 分析与 FNV-1a 内容哈希
        ├── eSync_filter.cer  # 内核级 FilterOpts 构建器、extraDirs 四策略与 descendant 路径迁移修复
        ├── eSync_remote.cer  # swSyncNode 集群两跳节点发现与远端 .ccm 落盘 + 热载广播
        └── esync_cli.cer     # 命令行入口

```

### 4.2 `eSync` 核心重构与过滤下推特性

1. **过滤策略直推内核层（`eSync_filter:build_kernel_filter` + `compute_watch_plan`）**：

   * 将 `monitorExt`（如 `.cer`、`.ccm`、`.config`）、`excludeDirs`（默认剪枝 `.git`、`.svn`、`.idea`、`node_modules` 等）、`extraDirs` 中的 `del` 黑名单目录、`ignoreHidden` / `ignoreTemp` 以及自定义 `includeGlobs` / `excludeGlobs` 直接组装为 `fs_watch::FilterOpts` 下推至 Rust 内核注册层；

   * `only` 白名单子目录与 `addExtra` 目录采用剪枝递归挂载（自动剔除已被 `del` 拉黑的 `only` 子树，重叠父子路径自动去重）；`addOnly` 目录直接采用 `fs_watch:watch_non_recursive` 单层挂载，从内核源头阻断子目录穿透。

2. **启动平台诊断与无死锁溢出自愈**：

   * 启动时若 `'native'` 模式在受限环境失败，向日志输出底层诊断修复建议；若 `'auto'` 模式发生 `PollWatcher` 自动降级，自动打印降级原因提示；

   * `FileSyncWatcher::Pump` 收到 `'overflow'` 事件时，通过 `Engine::PrepareOverflowScan()` + `Engine::ProcessFiles(ov_files, false)` 两步无死锁增量哈希重扫自动补齐全部变更。

3. **100% 向后兼容并扩展丰富控制接口**：

   * 保留 `SyncInfo` 全部原有字段（`port_path` 返回 `"native:inotify"` / `"native:poll"` 等实际后端标识，`port_os_pid` 为 `0`）；

   * 新增 `setExcludeDirs/1`、`addExcludeDirs/1`、`getExcludeDirs/0`、`setIncludeGlobs/1`、`setExcludeGlobs/1`、`setIgnoreHidden/1`、`setIgnoreTemp/1`、`setAllowHidden/1`、`setWatchMode/1`、`getWatchMode/0`、`setDebounceMs/1`、`setPollIntervalMs/1`、`watchBackend/0`、`watchedCount/0`、`platformInfo/0`、`injectOverflow/0`。

## 5. 五项强制 Release 验收门禁与实测结果

集成门禁测试位于 `src/cel-eval/tests/tier2_stdlib_gate.rs` 及 `tests/stdlib/{fs_watch_c1m_gate_test.cer, tier2_esync_gate_test.cer}`：

| 门禁编号 | 验收维度 | 硬性指标与实测结果 | 
| ----- | ----- | ----- | 
| **Gate 1** | **C1M 无栈协程零回退** | 运行 `std_fs_watch_kernel_pruning_dual_backend_diagnostics_zero_c1m_fallback` 与 `tier2_esync_native_fs_watch_zero_port_hot_reload_gate` 全套用例，`proc_engine::last_c1m_fallback_counts() == (0, 0)`（零回退派生、零回退消息）。 | 
| **Gate 2** | **内核级噪声目录剪枝证明** | 在包含 12+ 个 `.git/*`、`.svn/*`、`.idea/*`、`.vscode/*`、`node_modules/*` 与 `del` 黑名单目录的测试工程中，`fs_watch:watched_count` 精确为 **`5`**（`eSync` 精确为 **`4`**）；向噪声目录高频写入与运行期新建 `.hg` 目录产生 **`0`** 个新 watch 与 **`0`** 次唤醒；运行期 `mkdir -p` 新建业务子目录动态增至 **`7`** 并毫秒级捕获微秒紧随写入文件。 | 
| **Gate 3** | **零 `--allow-port` 纯沙箱运行** | 在 `PortPolicy.allowed_ports` 为空的默认沙箱下，`eSync:start()`、源码修改反向依赖级联重编（`dep_leaf -> dep_mid`）、外部 `.ccm` 直载与 `app.config`（`esCfgSync:getv/1`）热刷 100% 通过。 | 
| **Gate 4** | **原子保存、目录策略、溢出自愈与双后端一致性** | `.tmp -> rename` 编辑器原子替换、`addOnly` 子目录零穿透、`inject_overflow` 离线写入增量重扫自愈以及非法模式清晰诊断在 `'native'` 与 `'poll'`（开启 `compare_contents(true)`）双后端下全部 100% 一致通过。 | 
| **Gate 5** | **生命周期零泄漏与全站文档门禁** | 30 轮 `open -> watch -> close`、C1M 子进程持句柄直接退出与 30 轮 `eSync` `start -> pause/unpause -> kill -> restart -> stop_sync` 后 `live_fs_watch_instances() == 0`；官网 90 模块 1,381 项 API 示例校验与 `cargo clippy --workspace --all-targets` 零警告通过。 | 
