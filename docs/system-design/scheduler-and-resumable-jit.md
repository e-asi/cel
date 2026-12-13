# 调度器、可恢复执行（续延 / Resumable JIT）与时间片抢占

## 1. 概述

为了在少量 OS 线程上并发驱动数十万甚至百万级 Actor，同时允许单个长耗时 Handler 在时间片用尽或等待 I/O 时无阻塞让出 Worker 并在稍后原地恢复，Cel 构建了一套协作式 M:N 执行引擎，由四层组成：

```mermaid
flowchart TD
    Sched["Work-Stealing 调度器 (cel-scheduler)\n本地 FIFO + 1..=256 分片外部注入器 + Dekker 位图唤醒"]
    Sched -->|"run(budget)"| Frame["Owned 异步续延帧 (owned_async)\n精确 MIR 游标 + AwaitTicket + 共享/请求预算"]
    Frame -->|"默认受管热路径"| RJIT["Cranelift Resumable JIT (resumable_jit)\n安全点 + PlannedBudget + Funded 标量循环寄存器保活"]
    Frame -->|"显式启用原生段"| LLVM["LLVM 检查点段 (native_segments)\n动态库 ABI v2 + charge/emit 回调"]
    RJIT -->|"YIELDED / AWAIT"| Frame
    LLVM -->|"segment_fuel 到期"| Frame
    Frame -->|"Poll::Yielded / Poll::Awaiting"| Sched
```

---

## 2. Work-Stealing 调度器（[cel-scheduler/src/lib.rs](../../src/cel-scheduler/src/lib.rs)）

`cel-scheduler` 基于 `crossbeam_deque` 实现协作式 M:N 调度器，核心约定是**任务自身维护单消费者调度令牌**，`Runnable::run(&self, budget: usize) -> bool` 返回 `true` 表示仍有剩余工作且仍持有调度令牌。

### 2.1 分片外部注入器与缓存行隔离

在 32/64/128 核主机上，定时器、网络 Reactor 和宿主线程若全部争抢单个全局注入队列会产生严重竞争。调度器采用：

- **幂次分片外部队列**：`external: Box<[ExternalShard]>`（1 到 256 片，每个 `ExternalShard` 用 `#[repr(align(64))]` 独占缓存行）。每个外部提交线程通过 `thread_local! EXTERNAL_SHARD` 一次性分配固定分片编号，把竞争均匀分散。
- **无锁关闭栅栏（`ExternalShard.admission`）**：最高位为 `STOPPED_BIT`，低位为该分片正在入队的活跃计数，实现无锁准入同时保证 shutdown 时绝不遗漏在途入队任务。
- **Worker 本地快径**：正在执行任务的 Worker 线程通过 `thread_local! ACTIVE_WORKER` 保存本地 `Worker<Job>` 指针，同线程派生或就绪的任务直接压入本地 FIFO。

### 2.2 Dekker 双重检查位图与防丢失唤醒

为避免任务刚入外部队列而 Worker 正准备 `thread::park()` 导致“丢唤醒”，调度器使用 256 位非空位图 `external_nonempty: [AtomicU64; 4]` 与空闲 Worker 位图 `idle: CachePadded<Vec<AtomicUsize>>`：

- **发布侧（`mark_external_nonempty`）**：入队后执行 `fence(Ordering::SeqCst)`（防止 StoreLoad 重排），再将对应分片 bit 置 1。
- **清空侧（`clear_external_if_empty`）**：先 `fetch_and(!bit, SeqCst)`，随后再次检查 `!injector.is_empty()`，若并发出现新任务立即 `fetch_or(bit, Release)` 恢复标记。
- **缓存亲和唤醒（`wake_idle_preferred`）**：优先尝试通过 CAS 清除目标 `preferred` Worker 的 idle bit 并 `unpark()`，提升 L1/L2 缓存命中；若非偏好唤醒则通过 `wake_cursor` 轮转起始 Worker，防止永远只唤醒 0 号 Worker。
- **安全析构隔离（`dispose_untrusted`）**：销毁任务或异常载荷时使用双重 `catch_unwind`，防止不可信 Drop 二次 panic 拖垮调度线程。

---

## 3. 异步 MIR 与 Owned 续延帧

### 3.1 无栈异步 MIR 状态机（[celc-async-mir/src/lib.rs](../../src/celc-async-mir/src/lib.rs)）

对于包含挂起效果（`await` / `receive` / I/O）的函数，编译器将其降级为无栈状态机 `FunctionMir`：
- **显式帧槽（`slots`）**：所有跨挂起存活的局部变量提升为编号槽位；**原生代码指针、借用引用和 Actor 状态句柄禁止进入帧操作数**（在代码生成前直接拒绝）。
- **状态与出口（`State` / `Exit`）**：每个状态记录 `resume_slot`（宿主回复写入的槽位）、纯计算 `actions` 以及 `Exit::Await { callee, arguments, request_ordinal, result_slot, next_state }` 或 `Exit::Complete`。

### 3.2 `owned_async` 可恢复帧（[owned_async.rs](../../src/cel-nested-vm/src/owned_async.rs)）

在受管 VM 内，可恢复执行围绕以下核心原语展开：

- **精确游标恢复**：每次时间片耗尽（`Poll::Yielded`）都保存精确的 MIR `(block, next_op)` 游标，恢复时从断点继续，**绝不重放已执行指令**。
- **一次性外部意图（`AwaitRequest` / `AwaitTicket`）**：`AwaitRequest` 刻意不实现 `Clone`，取出即转移副作用意图；`AwaitTicket { invocation, ordinal, version, release }` 绑定调用代次与代码映像版本，防止迟到回调唤醒错误帧。
- **多维度预算控制（`Options` / `SharedBudget` / `OutputBudget`）**：
  - 区分 `Finite`、`Control`（可信控制面滚动燃料）、`Request`、`Startup` 四类预算；有限请求配额在挂起或子消息中**绝不重置**。
  - 协作式取消与期限在指令安全点检查；大块 Rust 原语不可分割，但在执行前先按输入字节数预扣累积燃料；共享 `Machine` 强制执行 64 MiB 逻辑活跃值上限。

---

## 4. Cranelift 可恢复 JIT（[resumable_jit.rs](../../src/cel-nested-vm/src/resumable_jit.rs)）

`resumable_jit` 将 MIR 控制流图和恢复分发（Cranelift `Switch`）直接编译为原生机器码，同时与宿主通过 `Execution` 上下文和 6 种返回码协作：

| 返回码 | 常量值 | 含义 |
| --- | --- | --- |
| `YIELDED` | `2` | 时间片预算耗尽，保存游标让出 Worker |
| `SWITCHED` | `3` | 切换到被调函数帧或返回父帧 |
| `COMPLETE` | `4` | 当前回合/片段正常完成 |
| `ARITHMETIC` | `5` | 算术溢出/除零等精确故障 |
| `AWAIT` | `6` | 发起外部等待，挂起帧并释放 Worker |
| `FAILED` | `u32::MAX` | 运行时错误或取消/超时 |

- **直达宿主站点（`SiteAction::Direct`）**：对本地 `direct_send`、`direct_call`、`direct_request`、`direct_receive`、`direct_sleep_ms`、`table_point`、`packet4_io`、`code_apply` 绕过通用派发，直接在原地挂起或同步写回目标寄存器。
- **预计算指令预算（[budget.rs](../../src/cel-nested-vm/src/resumable_jit/budget.rs)）**：`PlannedBudget` 在编译期把固定燃料与常量字节算好，运行期仅按 `Inputs::Constant / One / Two / Live` 查 0~2 个动态寄存器字节数，计算 `scratch = bytes * 4` 与额外燃料 `1 + bytes / 64`（原地标量索引替换只扣 `1`），大幅降低安全点计费开销。

### 4.1 Funded 标量循环寄存器保活优化（[funded.rs](../../src/cel-nested-vm/src/resumable_jit/scalar/funded.rs)）

如果每个基本块都检查时间片余额并把所有中间标量写回内存帧，紧凑算术循环性能会大幅下降。`funded.rs` 对满足条件的标量循环实施**循环头预付（Funded Loop）**优化：

1. **准入规模上限**：寄存器数 `<= 64`、函数总操作数 `<= 128`、每个非精确块内非 Phi 指令数 `<= 32`。
2. **逆后序（RPO）与回边识别**：显式计算 CFG 的逆后序，找出所有回边目标作为循环头 `header[j]`，并标记从循环头可达的活跃区 `active`。
3. **最长前向路径上界（`bound[i]`）**：逆向遍历 RPO，为每个循环头计算走到下一个循环头的**最大前向燃料消耗** `bound[header]`。
4. **运行期双路径执行**：
   - 在循环头一次性检查剩余预算是否 `>= bound[header]`；**充足时**，整个迭代期间的中间标量全部保留在原生 CPU 寄存器中，且通过 `carries` 把跨块的公共燃料扣减延迟合并结算，只在循环头和退出边结清，同时仍保留原有边界的取消检查和精确路径计费。
   - 当剩余预算临界（`< bound[header]`）时，自动切回精确逐块路径，确保可恢复游标、取消和算术错误语义 100% 精确。

---

## 5. 可选 LLVM 检查点原生段（[native_segments.rs](../../src/cel-nested-vm/src/native_segments.rs)）

对于显式启用原生段的受管系统，Cel 支持将纯计算片段编译为 LLVM 动态库（ABI 版本 `llvm-owned-checkpoints-v2`），通过 `libloading::Library` 加载并按 `(block, next_op)` 检查点坐标与宿主协同：

- **宿主掌控调度与副作用**：原生段只负责计算，通过注入的两个 C 回调 `charge(ctx, amount)`（扣减燃料并检查取消/期限）和 `emit(ctx, data, len)`（受 `max_output_bytes` 约束的输出）与宿主交互；单次调用时间片受 `quantum = min(budget, segment_fuel)`（默认 `segment_fuel = 16384`）限制。
- **零重分配缓冲桥接**：入参和出参通过 `BorrowedBuffer::encode_with_size` 编解码，16 个以内参数直接用栈上 `[ptr; 16]` 指针数组传给原生入口，且在调用前按输入逻辑字节的 3 倍预检内存上限。
- **双模式与磁盘缓存**：支持 `Mode::Strict`（不允许回退）和 `Mode::Preferred`（不满足条件时优雅回退至 Cranelift）；动态库默认按 `CEL_NATIVE_CACHE` 缓存（上限 `DEFAULT_CACHE_MAX_ENTRIES = 32`）。

---

## 6. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| Work-Stealing 调度器 | [cel-scheduler/src/lib.rs](../../src/cel-scheduler/src/lib.rs) | 本地队列、分片外部注入器、Dekker 位图、亲和唤醒 |
| 无栈异步 MIR | [celc-async-mir/src/lib.rs](../../src/celc-async-mir/src/lib.rs) | 异步状态机、显式帧槽、挂起边界校验 |
| Owned 异步可恢复帧 | [owned_async.rs](../../src/cel-nested-vm/src/owned_async.rs) | 精确 MIR 游标、`AwaitTicket`、`SharedBudget` 与 `OutputBudget` |
| Cranelift 可恢复 JIT | [resumable_jit.rs](../../src/cel-nested-vm/src/resumable_jit.rs) | 原生 CFG/恢复分发、6 种停机码与直达宿主站点 |
| 预计算指令预算 | [resumable_jit/budget.rs](../../src/cel-nested-vm/src/resumable_jit/budget.rs) | `PlannedBudget` 静态+动态燃料与临时内存估算 |
| Funded 标量循环优化 | [resumable_jit/scalar/funded.rs](../../src/cel-nested-vm/src/resumable_jit/scalar/funded.rs) | 循环头最长路径预算检查与原生寄存器保活 |
| LLVM 检查点原生段 | [native_segments.rs](../../src/cel-nested-vm/src/native_segments.rs) | `llvm-owned-checkpoints-v2` 动态库加载、`charge`/`emit` 回调与缓存 |
