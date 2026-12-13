# 内存分配、逻辑内存计量与代码映像生命周期

## 1. 概述

Cel 对运行期内存管理采取**分层隔离**策略：OS 分配器、缓冲池、逻辑内存配额计量器以及热更新代码映像生命周期各自承担清晰职责，互不混淆统计口径：

```mermaid
flowchart TD
    Alloc["宿主混合全局分配器 (cel-allocator)\n<= 512 KiB 走 MiMalloc | > 512 KiB 走 System"]
    Mem["缓冲与 Arena 原语 (cel-memory)\nSharedBytes / ActorArena / 分级 BufferPool"]
    Meter["原生段计量器 (cel-value-runtime/meter)\ncel_native_begin_v2 / alloc / scratch / end 失败自动回收"]
    Audit["可选进程级审计账本 (cel-value-runtime/audit)\n按 CodeImage 归因 C 与 Rust 分配"]
    Code["代码映像生命周期 (cel-code-lifetime)\nCodeImage Arc 钉住 + epoch 防 ABA + PublicationPermit"]

    Alloc --> Mem
    Alloc --> Meter
    Meter --> Audit
    Code -->|"活跃帧/等待/回调持有 Arc<CodeImage>"| Audit
```

---

## 2. 混合宿主分配策略（[cel-allocator/src/lib.rs](../../src/cel-allocator/src/lib.rs)）

`RuntimeAllocator` 作为可选宿主全局分配器，根据 `Layout::size()` 在两个后端间无头部分流（因为 Rust `dealloc`/`realloc` 必定传回原始 `Layout`，跨线程释放同样能精确路由回原后端，无需额外指针头）：

- **小块与元数据（`<= SMALL_LIMIT = 512 KiB`）**：路由至 `mimalloc::MiMalloc`，降低高频小对象（Actor 邮箱节点、Map 树节点、短字符串）的多线程锁竞争。
- **大缓冲（`> 512 KiB`）**：路由至 `std::alloc::System`，保留多连接大缓冲吞吐，避免大块直接占用 mimalloc 段。
- **Linux THP 抖动规避**：在 Linux 上通过 `.init_array` 构造段在启动前调用 `mi_option_set_enabled_default(MI_OPTION_ALLOW_THP, false)` 与 `mi_option_set_default(MI_OPTION_PURGE_DELAY, 100)`，防止 `transparent_hugepage=[madvise]` 下 64 KiB 页回收引发 5–14 ms 同步 THP 拆分卡顿，同时保留 `MIMALLOC_*` 环境变量覆盖权。
- **观测接口**：`observer_report()` 调用 `mi_stats_print_out` 将 mimalloc 统计安全采集到 8 KiB 缓冲供 Observer 展示。

---

## 3. 零拷贝缓冲、Arena 与分级缓冲池（[cel-memory/src/lib.rs](../../src/cel-memory/src/lib.rs)）

- **`SharedBytes`**：`{ data: Arc<[u8]>, start: usize, end: usize }`，不可变共享字节视图，`slice()` 仅调整起止偏移并 `Arc::clone`，零字节复制。
- **`ActorArena`**：封装 `bumpalo::Bump`，支持单 Actor 局部极速线性分配与回合结束后整块 `reset()`。
- **`BufferPool` / `PooledBuffer`**：
  - 按容量分桶存入 `BTreeMap<usize, Vec<Vec<u8>>>`，`checkout(len)` 用 `range(len..).next()` 以 $O(\log C)$ 找到最小可用容量档位；**堆分配、清零和 `resize` 全部在释放池锁后执行**。
  - 归还时（`PooledBuffer::drop`）先 `fill(0)` 清除敏感/陈旧字节，拒绝 `capacity == 0`（防止零容量空 `Vec` 无限膨胀桶元数据）与超过 `max_buffer` 的超大缓冲，并在 `cached_bytes + cap <= max_pool` 预算内回收入池。

---

## 4. 原生段逻辑内存计量与进程级审计

### 4.1 同步作用域计量器（[meter.rs](../../src/cel-value-runtime/src/meter.rs)）

原生 LLVM 检查点段在宿主线程上通过 `cel_native_begin_v2` / `cel_native_end_v1` 包裹执行，使用 `thread_local! ACTIVE: RefCell<ManuallyDrop<Option<Meter>>>`（**刻意用 `ManuallyDrop` 消除 TLS 析构胶水**，防止动态库 `FreeLibrary` 卸载后残留线程析构回调崩溃）：

- **内存与峰值追踪**：每次 `cel_native_alloc_v1`（底层 `system_malloc`）与临时 `Scratch` 分配都会预检 `used + size <= limit` 并更新 `peak`；所有在途分配指针记入 `Meter.allocations: HashMap<usize, usize>`。
- **失败自动防泄漏**：若调用结束时 `success == 0` 或 `m.error != 0`（预算超限、深度超限 `depth >= max_depth` 或回调失败），`cel_native_end_v1` 自动遍历 `m.allocations` 释放本次调用泄漏的全部裸分配。
- **每作用域编解码缓存**：`Meter.heap_codecs` 用 8 槽 FIFO 缓存热 `heap_codec::Prepared` 描述符，随 `cel_native_end_v1` 一并回收。

### 4.2 进程级分配审计账本（[audit.rs](../../src/cel-value-runtime/src/audit.rs)）

在启用 `native-memory-audit` 特性时，宿主与所有动态库通过 `cel_native_audit_v1(observer, image)` 接入同一份进程级 `Ledger`：
- 按 `image: u64` 分别统计每个代码映像的 `c_bytes` / `c_blocks`、`rust_bytes` / `rust_blocks`、活跃调用数 `active`、重复分配与未知释放次数；
- 在 Windows 下还可通过 `RtlCaptureStackBackTrace` 捕获 16 层调用栈辅助定位泄漏来源。
- 运行域统计（`DomainMemoryAttribution`）始终将 **Actor 生命周期计数、共享表载荷/元数据/预留字节、等待队列回复字节** 与 OS RSS 严格分栏统计，绝不混加不可比单位。

---

## 5. 代码映像生命周期与热更新安全卸载

### 5.1 版本钉住与防 ABA 发布（[cel-code-lifetime/src/lib.rs](../../src/cel-code-lifetime/src/lib.rs)）

热更新时旧版本代码可能仍被正在执行的续延帧、挂起在 `WaitRegistry` 的等待项或原生回调引用。`CodeImage` 与 `CodeRegistry` 通过以下协议保证**绝不悬空卸载**：

```mermaid
stateDiagram-v2
    [*] --> Staged: "try_stage_pinned() 登记候选版本\n受 max_versions 上限约束"
    Staged --> Active: "持有 PublicationPermit\nactivate_if_snapshot(expected_active, expected_epoch, ver)"
    Active --> Retired: "新版本激活，旧版本移出活跃位\n活跃帧/等待仍持有 Arc<CodeImage>"
    Retired --> Unloaded: "最后一个 Arc<CodeImage> 释放\nisolate_native_drop 安全卸载 keepalive"
```

- **`CodeImage` 托管资源**：持有 `version: u64`、`release_id: [u8; 32]`、`state_schema: u32` 以及 `keepalive: Arc<dyn Any + Send + Sync>`（承载已加载的动态库句柄、资源表或 FFI 注册）；只要还有任何帧或回调持有 `Arc<CodeImage>`，底层代码段就绝对不会被卸载。
- **独占发布租约（`PublicationPermit`）**：`try_publication_permit()` 非阻塞获取发布写锁（冲突立即返回 `RegistryError::PublicationBusy`，绝不阻塞调度线程），贯穿 Actor 暂停、目录激活、状态迁移与恢复全流程。
- **单调 `epoch` 防 ABA**：每次激活递增 `epoch: u64`，即使版本经历 `A -> B -> A` 回滚，旧快照的 `(A, epoch_0)` 也绝不会通过 `activate_if_snapshot` CAS 检查。
- **不可信卸载隔离（`isolate_native_drop`）**：最后一次释放 `CodeImage` 触发动态库卸载回调时，采用双重 `catch_unwind`（若二次 panic 载荷自身析构也 panic 则 `std::mem::forget` 隔离），保证维护线程绝不崩溃。

### 5.2 动态代码调用快慢路径（[scheduled_actor/code.rs](../../src/cel-nested-vm/src/scheduled_actor/code.rs)）

`std::code::apply` 通过 `Driver` 区分两条路径：
- **无锁只读快路径**：已加载模块的同步调用直接走 `OnceLock<FastHandler>` 的 `prepare_dynamic_call` 返回 `DynamicApplyPlan::Call` 或 `Immediate`，**不跳线程**；
- **惰性专用加载线程（`cel-code`）**：仅当返回 `DynamicApplyPlan::LoadNeeded` 需要磁盘读取、校验或动态编译时，才经由容量 64 的有界 `SyncSender<Effect>` 交给按需启动的单线程 `cel-code` 工作者执行。

---

## 6. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| 混合全局分配器 | [cel-allocator/src/lib.rs](../../src/cel-allocator/src/lib.rs) | 512 KiB 阈值分流 MiMalloc/System、Linux THP 规避、Observer 报告 |
| 内存与缓冲池原语 | [cel-memory/src/lib.rs](../../src/cel-memory/src/lib.rs) | `SharedBytes`、`ActorArena`、`BufferPool` 分桶零泄漏复用 |
| 原生段计量器 | [meter.rs](../../src/cel-value-runtime/src/meter.rs) | `cel_native_begin_v2`/`end_v1`、`ManuallyDrop` TLS 与失败自动回收 |
| 进程级分配审计 | [audit.rs](../../src/cel-value-runtime/src/audit.rs) | 按 `CodeImage` 归因 C/Rust 分配与栈回溯 |
| 代码映像生命周期 | [cel-code-lifetime/src/lib.rs](../../src/cel-code-lifetime/src/lib.rs) | `CodeImage`、`CodeRegistry`、`PublicationPermit`、`epoch` 防 ABA |
| 动态代码调用驱动 | [scheduled_actor/code.rs](../../src/cel-nested-vm/src/scheduled_actor/code.rs) | 无锁已加载快路径与惰性 `cel-code` 加载线程 |
