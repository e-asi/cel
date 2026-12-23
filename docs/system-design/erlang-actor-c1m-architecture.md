# 百万级 Erlang-on-Cel Actor 运行时与编译器系统设计

> **文档定位（可执行系统架构规范 / RFC v2.1 — 基于 `a3684b09` `ActorJitHeap` 架构复审与全链路闭合修订版）**：本文档定义 Cel 下一代百万级（C1000K / C1M）Erlang 进程式 Actor 子系统的目标架构、字节级内存布局、**精简每进程原生容器堆（`SlimActorHeap` $O(1)$ 挂载 + 含 `map_strings` 键回收的水位标记压缩 GC）、多帧无栈延续栈（含纯计算循环/递归子函数抢占）、零拷贝 CoW `UnboxedProcMsg` 消息通道、静态强类型异构邮箱决议契约、六大跨核无锁并发闭合协议、`cel-net` 分片 I/O 桥接与单底座收敛路线**。关于历史实现背景，请参见同目录 [actor-messaging.md](actor-messaging.md)、[scheduler-and-resumable-jit.md](scheduler-and-resumable-jit.md)、[wait-registry-and-timers.md](wait-registry-and-timers.md) 与 [ownership-safety-and-clone-ergonomics-design.md](ownership-safety-and-clone-ergonomics-design.md)。

## 1. 设计背景、目标与 `a3684b09` 基线深度复审诊断

### 1.1 核心设计目标与商业级工程铁律

本设计旨在为 Cel 构建一套兼具 **Erlang/OTP 纯正并发容错哲学** 与 **静态强类型 + Cranelift JIT 原生机器码吞吐** 的工业级百万级 Actor 子系统，在 **100（L1/L2 热核档）、100,000（L3 跨界与帕累托长连接档）、1,000,000（DRAM/TLB 极限驻留档）** 三个量级及任意业务数据类型下均逼近硬件物理上限，并严格遵循五条商业级工程铁律：

1. **纯正 Erlang 进程与全闭合故障隔离语义**：底层统一为「主动进程（Process）+ 单一统一无锁邮箱 + 选择性接收 `receive ... after` 循环 + 去中心化信号传播（`link` / `monitor` / `trap_exit` / `'kill'` $\rightarrow$ `'killed'`）」；同步 `gen_server:call` 完整具备自调用 `calling_self` 即刻拒绝、`noproc` 即刻失败、服务端中途崩溃微秒级感知返回 `Exit(reason)`、背景收信干扰下严格单调超时与迟到回复自丢弃契约。
2. **全类型、全规模、全调用栈零回退一致性**：无论第 `1` 个还是第 `1,000,000` 个进程、无论状态是纯标量还是携带 `String`/`Vec`/`Map`/`Binary`/`Heap<T>`、无论处于顶层循环还是跨多层递归辅助函数，**100% 运行在同一套零纤程无栈 Cranelift 状态机（`StacklessProcTable` + `SlimActorHeap` + `PushedCkptArena`）之上**，`fallback_counts` 恒为 `(0, 0)`。
3. **写实四档百万级低内存常驻（百万有状态业务进程 $\le 1.0\text{ GiB}$）**：按生产真实负载建立四档硬预算——100 万纯空闲/`hibernate` 挂 `after` 进程 $\le$ **360 MiB**（`~357 B/proc`），100 万带监督树 `link` 常驻进程 $\le$ **480 MiB**（`~485 B/proc`），100 万带 `link` + 1 条在途消息进程 $\le$ **560 MiB**（`~565 B/proc`），100 万携带 `String`/`Vec`/`Map`/`Binary` 业务状态的活跃有状态进程生产常态控制在 **$\le$ 1.05 GiB**（`<= 1,050 B/proc`）。
4. **跨核协议严密闭合与 >49.7 天长稳零回绕零泄漏**：所有跨线程投递、建边、尾节点选择性摘除、挂起装轮、异核定时器取消与同步直通回复均在**最终原子动作处闭合代次（Generation / Epoch）校验**；所有挂起态截止期统一采用 **64-bit 单调微秒时钟**（彻底根除 32 位毫秒 `49.71` 天回绕与唤醒重置漏洞），业务 `TimerRef` 采用 **30-bit 奇代次编码**（结构性保证 `NonZeroU64` 零碰撞），水位 GC 完整回收动态 `Map` 死键。
5. **全函数无死角 `4000 Reductions` 抢占与微秒级强杀响应**：无论是顶层消息循环、单分支融合大邮箱扫描，还是**纯 CPU 密集型循环/递归子函数**，均严格受 `4000 Reductions` 时间片与 safepoint `FLAG_EXITING` 检查约束，绝不允许任何单进程饿死同核其他 50 万进程或对 `'kill'` 免疫。

### 1.2 最新基线（`a3684b09`）架构突破与深度复审发现的 12 项待闭合缺陷

在 `a3684b09` 提交中，运行时已落地 **`ActorJitHeap`（$O(1)$ `mem::swap` 容器堆挂载 + 静态根水位标记压缩 GC）**、**多帧无栈延续栈（`SavedCkptFrame` / `PushedCkptArena`）**、**`main()` 原生无栈编译** 及 **24B 内联 `UnboxedProcMsg` + `FastMsgPlan`**，将 20 万重载玩家 `#200,000` 单跳 RTT 从 `15,810 ns` 压至 `789.4 ns` 且实现了 `(0, 0)` 零回退。

然而对 `a3684b09` 全代码库的逐行深度复审表明，系统在**纯计算子函数抢占/`'kill'` 免疫、单 `Binary` 40KiB 块膨胀、`Map` 动态键 GC 漏扫、`GsCall` 超时无限续期、有状态进程 `3.11 KB/proc` 内存冗余**以及**底层 MPSC/时间轮/前端类型决议**上仍存在 12 项必须闭合的工程缺陷：

| 审计编号与严重度 | 源码精确位置（`a3684b09`） | 实测/推导暴露的缺陷机理 | 本规范（v2.1）闭合改进设计 |
| --- | --- | --- | --- |
| **#1 [P0 饿死与免死]** 纯计算子函数无限续片且免疫 `'kill'` | `cranelift_jit.rs:515-534` (`jit_safepoint`) & `proc_stackless.rs:2559` | 非挂起辅助函数（`needed_helpers`）执行时 `proc_allow_yield == false`；`jit_safepoint` 在 `fuel_used >= quantum_limit` 时**无条件重发 `FUEL_SLICE` 且完全不读 `FLAG_EXITING`**——纯计算死循环/重递归子函数永久霸占 Worker OS 线程且 `exit(pid, 'kill')` 永远无效 | ① `jit_safepoint` 每次触发必查 `host.is_force_exiting()`，置位则立即返回 `FAULT_PROC_KILLED` 退栈；② 含循环或递归且未内联的纯计算函数并入 `stackless_sub_fns`，满 4000 Reductions 通过 `PushedCkptArena` 多帧无栈让出核 |
| **#2 [P0 内存炸弹]** 单 `Binary` 进程分配 `40 KiB` 块 | `cranelift_jit/binary.rs:274, 322, 558` & `host_heap.rs:195` | `BIN_CHUNK_SIZE = 1024`（`CowBinary` 约 40B），进程跨挂起持有 **1 个** `Binary`（含 `compact_binaries(..., shrink=true)` 后）即强制分配 `1024` 槽（`~40 KiB/proc`，100 万连接直冲 **`40 GiB` OOM**）；`host_cells` 首槽亦固定预留 64 槽（`2 KiB`） | `BinaryPool` 改为小块指数增长（`4 → 16 → 64 → 256 → 1024`），`shrink=true` 按存活数精确收缩（单 `Binary` 从 `40 KiB` 降至 `160 B`）；`host_cells` 首槽预留降至 `2` |
| **#3 [P0 持续泄漏]** 存活任一 `Map` 时 `map_strings` 永不回收 | `proc_stackless.rs:751-803` | 水位 GC 仅在 `new_n == 0`（所有 `Map` 全死）时清空 `map_strings`；只要 `State` 保留 1 张 `Map<String, V>`，增删过的动态键与临时 `Map` 键在 `IndexSet` 中永久累积，连 `hibernate()` 也无法回收 | 水位 GC 扫描存活 `Map` 时同步标记存活键序号、生成 `key_remap` 重写存活 `Map` 键并原地压缩 `map_strings` |
| **#4 [P0 超时活锁]** `GsCall` / `GsEvent` 被无关消息无限重置超时 | `proc_engine.rs:6717, 6204-6258, 6678` | `PendingWait::GsCall` 挂起时写 `deadline_ms_p1 = 0`；等待期间每收到 1 条无关普通消息被唤醒重扫，都以原始全额 `timeout_ms` 重新 `WaitCall` 刷新时间轮，后台每秒 1 条广播即可令 `call` 永不超时 | 废除 `deadline_ms_p1: u32`，所有有限等待态（`Recv` / `RecvWaitTake` / `Sleep` / **`GsCall`** / **`GsEvent`**）统一写入 64-bit **`wait_deadline_us`**，重扫未果按剩余微秒单调递减 |
| **#5 [P1 3倍内存膨胀]** 重载玩家占 `3,105.7 B/proc`（1M 折算 `2.89 GiB`） | `proc_engine.rs:5337-5450`、`proc_stackless.rs:224`、`map.rs:131` | ① `COLD_JIT_INLINE_WORDS = 10` 迫使 16 字 `PlayerState` 分配 `Box<ColdJitAux>(~288B)` + `spill_words(~160B)`；② `ActorJitHeap` 平铺 15 个空表头（`~440B`）；③ 每进程独立建 `IndexSet(~320B)` 重复存常量键；④ `<=8` 项 `ScalarTable` 已有 128B 内联 `flat` 仍建 `OrderedTable(~256B)` | ① 启用完整 16 字内联帧并拆分 `SlimActorHeap`（空子表 0B）与罕见 `ColdJitRareAux`；② 常量键标记 `CONST_MAP_KEY_BIT` 直指全局 `const_texts`（0B 私有表）；③ `ScalarTable` `<=8` 项免分配 `OrderedTable`——单进程压至 **`<= 1,024 B`** |
| **#6 [P1 跨进程拷贝与 `spawn` 溢出]** `Vec`/`Map` 深拷贝与 `spawn` 栈溢出堆分配 | `proc_stackless.rs:1092, 1126, 1918, 2248` & `host_call.rs:3996` | ① `UnboxedProcMsg` 对 `Vec<FlatT>` 与 `Map<ScalarK, ScalarV>` 做 2 次 $O(N)$ 堆拷贝而非复用 `Arc` CoW；② `host_call` 栈缓冲仅 16 字且 `spawn` 传全局 `closure_total_words`（1 处大闭包连累全程序所有 `spawn` 每次分配 `Vec`）；③ `export_child_heap` 每次 `format!("f{i}")`；④ `FastMsgPlan` 不支持 `Enum` | ① `UnboxedProcMsg` 直接通过 `Arc<ArenaVec>` / `Arc<ScalarTable>` $O(1)$ CoW 共享；② `host_call` 栈缓冲扩至 64 字 + 按变体字宽 `spawn` + 静态预编译捕获形状；③ `FastMsgPlan` 覆盖 `Enum`/`Option`/`Result` 并接通全同步/回复路径 |
| **#7 [P0 类型静默猜 `i64`]** 异构邮箱 `receive` 漏接挂死与哈希碰撞 | `celc-actor/src/proc_lower.rs` & `proc_engine.rs:635` | 未注类型的 `PartialTy::Unknown` 静默回退为 `i64`；未引用 `_msg` 未走 `PROC_RECV_DROP`；消息标签用 `Debug` 字符串截断 31 位 SHA-256 | `CodeImage` 确定性分配 32 位 **`SchemaTypeId`**；裸 `_` 与零引用 `_var` 统一降级 `PROC_RECV_DROP`；多义未决接收绑定硬报编译错误 **`E_AMBIGUOUS_RECV_TYPE`** |
| **#8 [P0 融合扫描卡核]** 单分支 `RecvWaitTake` 缺抢占与强杀检查 | `proc_engine.rs:2069, 5957` | 扫链循环不扣 `reds_left`、不查 `is_force_exiting()`，且同步入口 `cursor_rewind(None)` 每次重头扫，大积压下退化为 $O(N^2)$ 并阻塞 `'kill'` | 自 `cz.save_prev` 增量续扫；每跳过 16 节点扣 `1` Reduction 并查 `is_force_exiting()`，耗尽保存游标返回 `StepOutcome::Yielded` |
| **#9 [P1 尾摘除墓碑]** MPSC 选择性消费尾节点空自旋与 80B 墓碑 | `cel-proc/src/pcb.rs` | 队首占 `&mailbox_stub`（`FLAG_STUB_LINKED != 0`）时尾摘除误判并发写，空转 128 次后残留 80B 墓碑 | 先读 `mailbox_head == cand`：若队首为 `&mailbox_stub`，**先从队首退役 `stub` 再原子 `swap` 入链尾当场回收 `cand`（0 自旋、0 墓碑）** |
| **#10 [P0 自调用死锁]** `call(self())` 死锁、`call_gen_server_envelope` 协议不一致与直通双跑 | `cel-proc/src/runtime.rs:1219, 1237, 1312` | `call(self())` 无拦截死锁；`call_gen_server_envelope` 置 `CALL_WAITING` 却从不读 `fast_reply`；同核直通结束因缺 `&mut recv_wheel` 被迫重推 `norm_q` 空跑第二轮 | 入口拦截 `server == self.pid` 返回 `CallingSelf`；`call_gen_server_envelope` 不置 `CALL_WAITING`（或统一先检 `fast_reply`）；Worker-TLS 暴露 `*mut recv_wheel` 直通原地装轮 |
| **#11 [P0 长稳与句柄碰撞]** 49.7 天 `u32` 回绕与 `TimerRef` `raw == 0` 篡改 | `proc_engine.rs:5413` & `cel-timer/src/wheel.rs` | `u32` 毫秒 49.71 天回绕；`TimerRef` 20 位代次且 `raw == 0` 强改 `1 << 32` 致 `worker=0, slot=0` 无法取消 | 64-bit `wait_deadline_us`（58 万年不回绕）；`TimerRef` 升级为 **`[worker:10b \| odd_gen:30b \| slot:24b]`**（奇代次恒非零，5.36 亿周期防 ABA） |
| **#12 [P1 资源安全与单底座]** `ProcessCold` 释放、`remote_cancels` 与网络/旧 `actor` 割裂 | `cel-proc`、`cel-net`、`celc-actor` | `reap` 释放 `ProcessCold` 有并发建边 UAF 窗口；`proc_engine` 未挂 `DirectPoller`；旧 `actor Name` 仍跑 `ScheduledActor` | `ProcessCold` 随页持久驻留 + 双槽锁二次验代；`remote_cancels` 传 64-bit `TimerHandle`；实装 `ProcIoBridge` 并统一降级旧 `actor Name` |

### 1.3 整体运行时分层闭合架构（v2.1 `SlimActorHeap` 统一架构）

```mermaid
flowchart TB
    subgraph UserLayer["用户层统一语法 (.cer)"]
        AdHoc["spawn / spawn_link / spawn_monitor\n自由尾递归状态机 + 多阶段 receive...after"]
        GenSrv["behaviour(gen_server) & 旧 actor Name 兼容降级\nhandle_call / handle_cast / handle_info / terminate"]
    end

    subgraph CompilerLayer["编译器降级与全类型零回退无栈 JIT 层 (celc-actor / cranelift_jit)"]
        Schema["CodeImage 确定性 SchemaTypeId 表 + 严格 receive 类型决议\n裸 _ 与未用 _var -> PROC_RECV_DROP | 多义未注类型 -> E_AMBIGUOUS_RECV_TYPE"]
        Mono["gen_server 单态化 + 按变体字宽 VariantSpawn + Enum 全覆盖 FastMsgPlan\n指令级逆向活跃度 Clone 消除 + 静态预编译捕获形状"]
        Stackless["100% 零纤程 StacklessProcTable (main + 全部 spawn + 循环/递归纯计算子函数)\nSlimActorHeap O(1) 挂载 + 含 map_strings 压缩的水位 GC + PushedCkptArena 多帧延续"]
    end

    subgraph RuntimeCore["百万级无锁闭合进程底座 (cel-proc)"]
        PTable["二级惰性分页 ProcessTable (>=8 页 2MiB THP 大页对齐)\n64-bit Pid [node:12 | gen:28 | slot:24] + 等寿命驻留 ProcessCold"]
        PCB["320B 缓存行冷热分离 ProcessSlot (PCB)\nLine 0 跨核原子区+带代次 call_epoch | Line 1 64-bit wait_deadline_us+游标 | Line 2..4 16字内联帧+Spill"]
        MBox["无锁侵入式 Vyukov MPSC 统一邮箱 (80B MsgNode + 24B 内联 CoW UnboxedProcMsg)\n零自旋零墓碑尾摘除状态机 + 16步扣费融合续扫 + 系统信号豁免通道"]
    end

    subgraph WorkerEngine["Per-Worker 调度、双时间轮与分片 I/O 引擎 (每 OS 线程独占)"]
        RunQ["4B u32 双优先级队列 (HIGH_RUNQ_BURST_LIMIT=8 防饿死)\nhigh_runq + normal_runq + 2 跳 next_slot + 同核 4 层直通(含 TLS recv_wheel 原地装轮)"]
        RecvWheel["实例 A: recv_wheel (线程私有零锁, TLS 可重入借用)\nHierarchicalWheel<RecvWait> (32B/节点, 自失效兜底 + 完整 64-bit TimerHandle)"]
        BizWheel["实例 B: biz_wheel (分片细锁, 30-bit 奇代次 TimerRef)\nHierarchicalWheel<BizTimer> (96B/节点, [worker:10 | odd_gen:30 | slot:24])"]
        Poller["ProcIoBridge <-> cel_net DirectPoller (home_worker 绑定)\n被动读写 Pid 唤醒 + active_once/n 零拷贝 SharedBytes 入箱 + OwnedResource 退出自关"]
    end

    AdHoc --> Schema --> Stackless
    GenSrv --> Mono --> Schema
    Stackless --> PCB
    PTable --> PCB
    PCB --> MBox
    RunQ --> PCB
    RecvWheel --> RunQ
    BizWheel --> MBox
    Poller --> MBox
```

## 2. 统一语义契约、静态类型决议与双模式编程模型

### 2.1 核心进程原语契约

所有 Actor 在运行时均为统一身份的轻量进程，对外暴露一致的原语集合：

| 原语分类 | 语言接口签名 | 语义与复杂度契约 |
| --- | --- | --- |
| **创建与原子绑定** | `spawn(fn) -> Pid<M>` / `spawn_link(fn) -> Pid<M>` / `spawn_monitor(fn) -> {Pid<M>, MonitorRef}` | 从本地 Worker 256 槽 FIFO 隔离环 $O(1)$ 分配 `ProcessSlot`，按当前变体实际字宽直接移交标量与容器槽；`link` / `monitor` 在新进程置 `SCHEDULED` 入队**之前**于双槽有序锁内原子建妥 |
| **自身身份与擦除** | `process:self() -> Pid` / `process:as_any(p: Pid<M>) -> Pid` | `Pid` 为 8 字节 `Copy` 值类型；强类型 `Pid<M>` 可零成本擦除为通用 `Pid` 存入 `pg`、注册表、定时器或异构监督树 |
| **异步消息发送** | `target ! msg`（或 `process:send(target, msg)`） | 无阻塞异步投递：$\le 5$ 字标量走 `InlineWords40`，复合值走 24B 内联 `UnboxedProcMsg`（`Arc<String>` / `SharedBytes` / `Arc<ArenaVec>` / `Arc<ScalarTable>` $O(1)$ CoW 共享）；按目标队列条数与字节数扣减 `1..=64` Reductions |
| **选择性接收** | `receive Pattern [when Guard] -> Body; ... [after Timeout -> TimeoutBody] end` | 扫描当前进程唯一邮箱（自动清理 `target_gen != self.gen` 陈旧节点）：匹配成功 $O(1)$ 摘除（尾节点零自旋零墓碑）；每跳过 16 条消息扣 1 Reduction，耗尽保存 `save_prev` 让出核，绝不 $O(N^2)$ 重扫 |
| **同步服务调用** | `gen_server:call(srv, req, timeout) -> Result<Reply, CallError>` | `srv == process:self()` 立即返回 `Err(CallError::Exit('calling_self'))`；挂起统一绑定 64-bit `wait_deadline_us`（防背景消息唤醒重置超时）；支持同核深度 4 直通与异核惰性 `call_monitor` 中途崩溃感知 |
| **业务定时器** | `timer:send_after(ms, target, msg) -> TimerRef` / `timer:cancel(tref) -> bool` / `timer:sleep(ms)` | `send_after` 挂载至当前 Worker `biz_wheel`，返回 `[worker:10 \| odd_gen:30 \| slot:24]` 恒非零句柄；`cancel` $O(1)$ 精确返回是否取消成功；`sleep(ms)` 走专用 `Sleep` 挂起态 |
| **关联与信号控制** | `process:link(pid)` / `process:unlink(pid)` / `process:trap_exit(enable) -> bool` / `process:exit(pid, reason)` | 双向异常传播控制；`trap_exit(true)` 将外部非 `'kill'` 退出信号转化为邮箱 `Info::Exit(from, reason)` 消息（豁免 `max_mailbox_len`） |
| **单向存活监视** | `process:monitor(pid) -> MonitorRef` / `process:demonitor(mref, flush: bool) -> bool` | 目标不存在、已处于 `EXITING` 或代次已变时立即向观察者邮箱投递 `Info::Down(mref, pid, 'noproc')`；`flush = true` 自动排空邮箱内同 `mref` 残留 `Down` 消息 |
| **休眠与线上自省** | `process:hibernate()` / `process:info(pid)` | `hibernate` 立即触发 `SlimActorHeap` 全表（含 `BinaryPool` 与 `map_strings`）`shrink_to_fit` 深度标记压缩 GC，释放空闲缓冲；`info` 无锁读取队列条数、堆字节数、Reductions 与状态 |

**全挂起态统一的 64-bit 单调截止期契约（闭合缺陷 #4 与 #11）**：
* **统一单寄存器输入 ABI（`INFINITY = u64::MAX`）**：`after <expr>` 与 `call(..., timeout)` 在 MIR 与 Cranelift 层折叠为单个 `u64` 毫秒入参（`'infinity'` 编码为 `u64::MAX`）。
* **全等待态共享 `wait_deadline_us: u64`（根除 49.7 天回绕与 `GsCall` 无限续期）**：凡有限正超时（`0 < timeout < u64::MAX`）进入首次挂起——无论是 **`Recv`、`RecvWaitTake`、`Sleep`、还是 `GsCall` 与 `GsEvent`**——一律在首次挂起瞬间计算相对于 `start_instant` 的 **64 位单调微秒截止期 `+ 1`** 存入 `wait_deadline_us`（`0` 专用于 `'infinity'`；覆盖 **584,942 年**零回绕）。此后在收到最终匹配消息/回复前，无论被多少条无关入箱消息唤醒重扫，下次 `WaitReceive / WaitCall` 的剩余毫秒数必须由 `(wait_deadline_us - 1).saturating_sub(now_us)` 单调递减计算（归零即刻判定 `TimedOut`），**严禁在重入挂起时重新传入原始全额 `timeout_ms`**。

### 2.2 模式一：`spawn` 自由进程与多阶段协议状态机

适用于一次性异步委托计算、或按协议阶段利用选择性接收（Selective Receive）过滤消息流的有状态连接进程：

```cer
module gateway_session.
import tcp;
import process;
import gen_server;

// 场景 A：一次性临时关联进程，替主服务异步执行重计算并直接回复调用方
// 注：expensive_hash_loop 即使为纯计算递归函数，每满 4000 Reductions 亦支持多帧抢占让出与 'kill' 即刻中止
export spawn_heavy_worker(from: gen_server::From<i64>, input: i64): Pid ->
    spawn_link(fn[from: gen_server::From<i64>, input: i64]() ->
        ans = expensive_hash_loop(input),
        _ = gen_server:reply_to(from, ans)
    end).

// 场景 B：多阶段协议进程 —— 阶段 1 仅消费握手帧，早到的其他业务消息暂留邮箱不丢失
export start_connection(sock: u64): Pid ->
    spawn_link(fn[sock: u64]() ->
        _ = tcp:active_once(sock),
        wait_handshake(sock)
    end).

wait_handshake(sock: u64) ->
    receive
        {'tcp', ^sock, <<"AUTH:", token/binary>>} ->
            case verify_token(token) of
                Ok(uid) ->
                    _ = tcp:active_n(sock, 32),
                    session_loop(sock, uid, 0);
                Err(_) ->
                    _ = tcp:close(sock),
                    process:exit_self('auth_failed')
            end;
        {'tcp_closed', ^sock} ->
            process:exit_self('normal')
    after 5000 ->
        _ = tcp:close(sock),
        process:exit_self('handshake_timeout')
    end.

session_loop(sock: u64, uid: u64, missed_pings: u64) ->
    receive
        {'tcp', ^sock, <<"PONG">>} ->
            session_loop(sock, uid, 0);
        {'tcp', ^sock, payload} ->
            _ = dispatch_business(uid, payload),
            session_loop(sock, uid, 0);
        {'push', frame} ->
            _ = tcp:write(sock, frame),
            session_loop(sock, uid, missed_pings);
        {'tcp_passive', ^sock} ->
            _ = tcp:active_n(sock, 32),
            session_loop(sock, uid, missed_pings);
        {'kick', reason} ->
            _ = tcp:close(sock),
            process:exit_self(reason);
        {'tcp_closed', ^sock} ->
            process:exit_self('normal')
    after 15000 ->
        if missed_pings >= 2 ->
            _ = tcp:close(sock),
            process:exit_self('heartbeat_timeout');
        _ ->
            _ = tcp:write(sock, <<"PING">>),
            session_loop(sock, uid, missed_pings + 1)
        end
    end.
```

> **`^expr` Pin 模式编译期复杂度门禁**：`recv_marks` 书签与内层常数时间相等比较仅对 **标量（整数、`bool`、`char`）、`atom`、`Pid`、`Ref`、`MonitorRef`、`TimerRef` 及 $\le 16\text{ B}$ 固定字节前缀** 启用；若在 `receive` 模式中对动态堆容器（`Vec`、`Map`、任意长 `String`）使用 `^var` 深相等，编译器前端发出 `W_PERF_PIN_HEAP_SCAN` 告警并禁用书签快路径，防止积压下退化为 $O(N \times M)$ 堆扫描。

### 2.3 模式二：`behaviour(gen_server)` 标准服务与旧 `actor Name` 统一单态化展开

`gen_server`（以及历史语法 `actor Name { state ...; on Msg(...) }`）统一通过 `celc-actor` 在**编译期单态化展开**为零动态分派状态机：

```cer
module room_hub.
behaviour(gen_server).
import process;
import gen_server;
import pg;

struct State {
    room_name: String,
    members: Vec<Pid>,
    pending_tasks: u64
}

enum Call {
    Join(Pid) -> Result<u64, String>,
    AsyncScore(i64) -> i64,
    MemberCount -> u64
}

enum Cast {
    Broadcast(Binary)
}

init(room_name: String): gen_server::Init<State> ->
    _ = process:trap_exit(true),
    s = State { room_name: room_name, members: vec:new(), pending_tasks: 0 },
    gen_server:init_continue(s, 'load_snapshot').

handle_continue(tag: atom, s: State): gen_server::CastResult<State> ->
    case tag of
        'load_snapshot' ->
            _ = pg:join('rooms', clone(s.room_name), process:self()),
            gen_server:noreply_timeout(s, 30000);
        _ ->
            gen_server:noreply(s)
    end.

handle_call(req: Call, from: gen_server::FromAny, s: State): gen_server::CallResult<State> ->
    case req of
        Call::Join(pid) ->
            _ = process:link(pid),
            vec:push(s.members, pid),
            gen_server:reply_timeout(Ok(len(s.members)), s, 30000);

        Call::AsyncScore(raw) ->
            s.pending_tasks += 1,
            typed_from: gen_server::From<i64> = gen_server:bind_from(Call::AsyncScore, from),
            _ = spawn_link(fn[typed_from: gen_server::From<i64>, raw: i64]() ->
                _ = gen_server:reply_to(typed_from, raw * 10)
            end),
            gen_server:noreply_timeout(s, 30000);

        Call::MemberCount ->
            gen_server:reply_timeout(len(s.members), s, 30000)
    end.

handle_cast(msg: Cast, s: State): gen_server::CastResult<State> ->
    case msg of
        Cast::Broadcast(bytes) ->
            pg:broadcast_raw(s.members, {'push', bytes}),
            gen_server:noreply_timeout(s, 30000)
    end.

handle_info(info: gen_server::Info, s: State): gen_server::CastResult<State> ->
    case info of
        gen_server::Info::Exit({_pid, ExitReason::Normal}) ->
            if s.pending_tasks > 0 -> s.pending_tasks -= 1 end,
            gen_server:noreply_timeout(s, 30000);
        gen_server::Info::Exit({dead_pid, _reason}) ->
            s.members = remove_member(s.members, dead_pid),
            gen_server:noreply_timeout(s, 30000);
        gen_server::Info::Timeout ->
            gen_server:noreply_hibernate(s);
        gen_server::Info::User(_raw) ->
            gen_server:noreply_timeout(s, 30000)
    end.

terminate(_reason: ExitReason, s: State): void ->
    _ = pg:leave('rooms', s.room_name, process:self()).
```

**编译期单态化与同核直通闭合机制**：
1. **1 字节硬件信封标签分发**：`Envelope.kind`（`GenCall = 0 .. GenReply = 6`）直接驱动编译期跳转表内联进入 `handle_call` / `handle_cast` / `handle_info`，零虚表或哈希查找。
2. **父进程 `'shutdown'` 标准拦截**：开启 `trap_exit(true)` 的 `gen_server` 收到 `parent_pid` 发来的 `SysExit(parent, Shutdown)` 时自动跳过 `handle_info`，执行 `terminate(ExitReason::Shutdown, state)` 后以 `'shutdown'` 退出。
3. **同核受限深度直通 + Worker-TLS `recv_wheel` 原地借用（闭合缺陷 #10，零二次空跑）**：
   - 当 `caller` 调用处于同一 `home_worker`（或目标原核空闲）且当前为 `STATE_WAITING` 的 `server` 时，只要嵌套深度 `DIRECT_STEP_DEPTH < 4`，当前 Worker 直接原子认领 `server`（`WAITING -> RUNNING | SCHEDULED`）在同一 OS 栈上执行 `server` 的 `step_fn` 并将回复写回 `caller`。
   - Worker 主循环在进入 `step_fn` 前将当前线程私有的 `*mut HierarchicalWheel<RecvWait>` 存入 `ACTIVE_PROC_WORKER` TLS（主循环绝不在 `step_fn` 中途并发访问 `recv_wheel`，最内层直通返回点独占借用 100% 无别名冲突）。当直通执行的 `server`（如 `room_hub` 返回 `reply_timeout(..., 30000)`）以 `StepOutcome::WaitReceive { timeout_ms: 30000 }` 结束时，直通路径**直接通过 TLS `recv_wheel` 原地完成定时器改期并调用 `park_or_reschedule_slot` 一步归位 `STATE_WAITING`**，消除重推 `norm_q` 空跑第二轮的双倍调度。

### 2.4 静态强类型与统一异构邮箱的类型决议及单分支融合契约（闭合缺陷 #7 与 #8）

#### 1. `CodeImage` 作用域内无碰撞 `SchemaTypeId` 分配（废除 31 位字符串截断哈希）
* 废除对 `format!("{shape:?}")` 做 SHA-256 截断 31 位的做法。
* 在链接生成 `CodeImage` 时，收集全程序所有消息规范类型签名 `CanonicalMsgType`（含名义类型全限定名 `Module::Type<Args>` 或结构化元组/原子布局），按确定性字典序分配唯一 30 位基础 **`SchemaTypeId`**（高 2 位保留给信封载荷编码模态：`00 = InlineWords40/Fast24`、`01 = UnboxedProcMsg`、`10 = BoxedValueFallback`、`11 = TupleAtomTagged`），从根源上保证全程序 0 碰撞。

#### 2. `receive` 分支静态类型推导与通配符 `PROC_RECV_DROP` 硬规则
1. **通配丢弃快路径（裸 `_` 或零引用 `_ident`）**：凡分支模式为裸 `_`（无依赖该值的 `Guard`），或下划线前缀标识符 `_msg` 在 `Guard` 与 `Body` 中读取次数为 `0`，一律降级为类型无关的 **`PROC_RECV_DROP`**，匹配并原地析构任意入箱业务/捕获信号消息。
2. **显式或结构唯一推导模式**：带 `: Type` 注解、名义 `Enum/Struct` 构造器、字面量或标签元组模式直接绑定唯一静态 `SchemaTypeId`。
3. **无注解有引用绑定（`receive msg -> use(msg)`）的唯一合一与歧义硬报错**：若本地使用约束与静态入站候选无法唯一确定类型（存在 `0` 种或 $\ge 2$ 种不兼容候选使类型保持 `PartialTy::Unknown`），前端**必须报编译错误 `E_AMBIGUOUS_RECV_TYPE`**——**严禁后端静默回退为 `i64`**。

#### 3. 单分支融合 `PROC_RECV_WAIT_TAKE[_OPT]` 的增量续扫、抢占与强杀契约
* 同步入口与唤醒轮询**严禁无脑调用 `cursor_rewind(None)` 重置游标**，必须从 `cz.save_cursor`（或 `cz.save_prev` 后继）增量续扫；唯有匹配摘除成功或超时触发时才复位游标。
* 扫描循环每跳过 **16 条**不匹配消息扣减 `1` Reduction 并同步检查 `ctx.is_force_exiting()`：
  - 检测到 `is_force_exiting()` 立即中止扫描走强杀退出；
  - `reds_left <= 0` 时保留当前 `cz.save_prev` 游标并返回 `Yielded` 让出 Worker，下一时间片 $O(1)$ 原地续扫，保证大积压下总扫描复杂度严格为 **$O(N)$**。

## 3. 容错信号语义、全函数 Safepoint 强杀与 `gen_server:call` 闭合契约

### 3.1 Erlang 四大信号语义真值表

| 入站信号与来源 | 接收方 `trap_exit == false`（普通进程默认） | 接收方 `trap_exit == true`（Supervisor / 守护服务） |
| --- | --- | --- |
| **主动自杀** `process:exit_self(R)` | 立即以原因 `R` 终止自身，向所有 `links` 与 `monitors_in` 广播 `R` | **自杀不受 `trap_exit` 拦截**：同样立即以 `R` 终止自身并向外广播 `R` |
| **外部/关联正常退出** `Exit(from, 'normal')` | **静默忽略**，进程继续正常运行 | 转化为 `Envelope::SysExit(from, 'normal')` 推入统一邮箱尾（豁免上限）并唤醒 |
| **外部/关联异常退出** `Exit(from, R)` (`R != 'normal', 'kill'`) | **立即被关联终止**，并向自身所有 `links` 继续级联广播相同原因 `R` | **安全拦截不死**：若 `from == parent && R == 'shutdown'`（`gen_server`）触发 `terminate`；否则转为 `Info::Exit(from, R)` 入箱 |
| **终极强杀** `process:exit(target, 'kill')` | **不可捕获，强制立即终止**；向自身 `links` 与 `monitors_in` 广播时**原因强制改写为 `'killed'`** | **无视 `trap_exit`，强制立即终止**；向自身 `links` 与 `monitors_in` 广播时**原因同样强制改写为 `'killed'`** |
| **收到强杀波及广播** `Exit(from, 'killed')` | `'killed'` 属于非 `'normal'` 异常，**被关联连带杀死**，继续向下游广播 `'killed'` | **可被安全捕获！** 转化为 `Info::Exit(from, 'killed')` 入箱，阻断爆炸半径并触发监督重启 |

### 3.2 槽位驻留 `ProcessCold`、全函数 Safepoint 强杀/抢占（闭合缺陷 #1）与大扇出广播

1. **槽位等寿命驻留 `ProcessCold`（根除并发收割 UAF）**：`ProcessSlot.cold` 一旦首次分配即与 `ProcessPage` 同生命周期持久绑定；进程收割（`reap`）仅在 `link_lock` 锁内清空邻接表并写 `sealed_gen = even_gen`，**绝不 `dealloc` 释放 `ProcessCold`**，从物理上消除并发 `link/monitor` 解引用 UAF。
2. **全函数无死角 Safepoint 强杀与纯计算子函数多帧抢占（闭合缺陷 #1）**：
   - 计算循环内部仅在寄存器中递减 `slice_fuel`（热路径零跨核读取 `PCB.flags`）；
   - **闭合 `jit_safepoint` 免死漏洞**：每当 `slice_fuel < 0` 进入 `cranelift_jit::jit_safepoint` 时，在 `stackless_proc_mode` 下**第一件事即调用 `host.is_force_exiting()`（读取 `PCB.flags & FLAG_EXITING`）**。一旦置位，不论当前处于顶层无栈函数还是任意深度的 `needed_helpers` 非挂起子函数，立即置 `ctx.fault = FAULT_CANCELLED` 返回非零错误码沿 Cranelift 调用栈瞬时退回 `step_cold_jit_proc` 收割——确保全程序任意死循环对 `'kill'` 的响应延迟严格 `<= FUEL_SLICE`（微秒级）。
   - **闭合纯计算子函数饿死漏洞**：在 `StacklessProcTable::compile_from_roots` 分类辅助函数时，不仅 `reaches_suspend` 函数编译为多帧无栈函数，**任何含有循环回边或递归调用（`!is_bounded_acyclic_leaf`）且未被内联的纯计算辅助函数也一律并入 `stackless_sub_fns`**。当其在内部跑满 `4,000 Reductions` 时，`proc_allow_yield` 为 `true`，通过 `cel_jit_proc_push_ckpt` 将多层活跃帧压入 `PushedCkptArena` 正常返回 `STATUS_PROC_YIELDED` 让出 Worker OS 线程！唯有静态有界无环短叶子函数（$O(1)$ 指令数，必然在几十纳秒内返回）保留在 `needed_helpers` 中。
3. **大扇出分块多核广播**：关联邻居数 $\le 16$ 时原地投递；$> 16$ 时按每批 `256` 个目标切分为 `SignalChunk` 分发各核并行广播。

### 3.3 `gen_server:call` 全生命周期故障与回复通道一致性契约（闭合缺陷 #4 与 #10）

1. **自调用与二跳互锁即刻短路**：`call_gen_server_fast` 与 `call_gen_server_envelope` 入口首行均检查 `if server == self.pid { return Err(ExitReason::CallingSelf); }`；若探测到 `server` 正处于等待 `self.pid` 的 `CALL_WAITING` 直接互调环路，立即跳过直通与 `384` 次自旋。
2. **`fast_reply` 与邮箱 `GenReply` 双通道严密对齐**：
   - 在 `call_gen_server_envelope`（用于 `> 3` 字或携带容器的回复）中，**不得调用 `arm_call_waiting()` 悬空开启 `fast_reply` 槽而不读取它**（或者在 `poll_gen_call_envelope` 首步统一先检查 `try_take_fast_reply::<InlineReply24>(token)` 再扫邮箱 `GenReply`），确保无论服务端走 `GsStageReply::Fast24` 还是 `Unboxed` 回复都 100% 被调用方接收，零丢包死锁。
3. **发起前 `noproc`、同核直通 `Exited` 即刻捕获与异步 `Park` 惰性 `call_monitor`**：保持短平快同核调用 `0` 锁开销，异核挂起前原子挂载 `call_monitor`（锁内重验 `server` 存活代次），服务端中途崩溃微秒级唤醒返回 `CallPoll::ServerExited(reason)`，正常返回或超时自动 `demonitor(mref, flush = true)`。
4. **单调 `wait_deadline_us` 绑定**：首次转入 `PendingWait::GsCall` 挂起时写入 64-bit `wait_deadline_us`，后续被任何非匹配消息唤醒均按剩余时间重装 `recv_wheel`，杜绝超时无限重置。

### 3.4 Panic 隔离与 Per-Process OOM 局部熔断

* **JIT FFI 零 Unwind 铁律**：所有 `extern "C"` helper 严禁向 Cranelift 机器码栈帧 unwind；可能触发 panic 的慢路径由 `catch_unwind` 收敛为 `FAULT_TRAP`，Worker 顶层 `step_fn` 保留双重 `catch_unwind` 兜底，单进程故障绝不波及同核其他进程。
* **单进程堆配额熔断**：`SlimActorHeap.heap_bytes` 超出 `max_memory_bytes` 时置 `FAULT_MEMORY` 独立退出并回收该进程私有容器堆。

## 4. 核心数据结构、字节级精确布局与写实内存模型

### 4.1 `64-bit Pid` 与 `64-bit TimerRef` 位域编码（零回绕、零碰撞）

```text
 64-bit Pid:
  63        52 51                    24 23                       0
 +------------+------------------------+--------------------------+
 | node (12b) |    generation (28b)    |     slot_index (24b)     |
 +------------+------------------------+--------------------------+

 64-bit BizTimer TimerRef (NonZeroU64 structurally guaranteed!):
  63          54 53                        24 23                 0
 +--------------+----------------------------+--------------------+
 | worker (10b) |   odd_generation (30b)     |  wheel_slot (24b)  |
 +--------------+----------------------------+--------------------+
                 ^ bit 24 is ALWAYS 1 (1, 3, 5, ..., 2^30 - 1)
```

* **`TimerRef` 30-bit 奇代次无碰撞编码（闭合缺陷 #11）**：`workers <= 1024`（10b），单核 `biz_wheel` 槽 `< 16,777,216`（24b），`NodeSlab` 代次从 `1` 起步每次复用 `+2`（恒为奇数，`bit 24` 永远为 `1`）。任意 `(worker, odd_gen, wheel_slot)` 组合编码出的 `u64` 数学上恒非零，彻底移除 `if raw == 0 { 1 << 32 }` 碰撞篡改，单槽防 ABA 能力提升 512 倍至 **5.36 亿次**。

### 4.2 `ProcessSlot`（严格 320 Bytes：原生内嵌 64-bit 截止期 + 完整 16 字内联帧）

```rust
#[repr(C)]
pub struct MsgHeader {
    pub next: AtomicPtr<MsgHeader>,
}

#[repr(C, align(8))]
pub struct MsgNode {
    pub header: MsgHeader,          // 8B (0..8): intrusive MPSC link
    pub target_gen: u32,            // 4B (8..12): destination Pid 28-bit odd generation
    pub byte_len_kib: u32,          // 4B (12..16): 0 for <=64B inline, ceil(bytes/1024) for large payloads
    pub env: MaybeUninit<Envelope>, // 64B (16..80): compact message envelope (InlineWords40 or 24B UnboxedProcMsg)
}
const _: () = assert!(std::mem::size_of::<MsgNode>() == 80 && std::mem::align_of::<MsgNode>() == 8);

#[repr(C)]
#[derive(Copy, Clone)]
pub struct RecvMark {
    pub ref_id: u64,
    pub tagged_prev_node: usize,
}

#[repr(C)]
pub struct ConsumerZone {
    pub mailbox_tail: *mut MsgHeader, // 8B (0..8): current queue front / sentinel
    pub save_cursor: *mut MsgHeader,  // 8B (8..16): selective receive resumption cursor
    pub save_prev: *mut MsgHeader,    // 8B (16..24): predecessor of save_cursor for O(1) splice & yield resume
    pub wait_timer_handle: u64,       // 8B (24..32): FULL 64-bit TimerHandle [wheel_gen:32 | wheel_slot:32]
    pub wait_deadline_us: u64,        // 8B (32..40): 64-bit monotonic deadline (us since start_instant + 1; 0 = infinity)
    pub timer_epoch: u32,             // 4B (40..44): monotonic per-slot wakeup & spawn epoch (never reset to 0)
    pub resume_state: u32,            // 4B (44..48): [entry_idx: 16b | resume_site: 16b]
    pub code_epoch: u32,              // 4B (48..52): pinned CodeImage epoch in CodeRegistry
    pub wait_timer_worker: u16,       // 2B (52..54): owner worker index of wait_timer_handle
    pub wait_kind: u8,                // 1B (54..55): JitWaitKind (Unstarted/Yielded/RecvWaitTake/Recv/GsEvent/Sleep/GsStart/GsCall)
    pub inline_live_len: u8,          // 1B (55..56): 0..=16 inline words in FrameZone.inline_frame (u8::MAX = spill_frame_ptr)
}
const _: () = assert!(std::mem::size_of::<ConsumerZone>() == 56 && std::mem::align_of::<ConsumerZone>() == 8);

#[repr(C)]
pub struct FrameZone {
    pub inline_frame: [u64; 16],      // 128B (128..256, Lines 2..3): ALL 16 words available for checkpoint locals!
    pub spill_frame_ptr: *mut u64,    // 8B   (256..264, Line 4): >16 words spill or SlimActorHeap/RareAux pointer
    pub actor_heap_ptr: *mut SlimActorHeap, // 8B (264..272): null for pure-scalar actors, lazy compact container heap!
    pub reductions_total: AtomicU64,  // 8B   (272..280): lock-free cumulative reduction telemetry
    pub max_mailbox_len: AtomicU32,   // 4B   (280..284): optional hard user-msg cap (system signals exempt)
    pub approx_qbytes_kib: AtomicU32, // 4B   (284..288): touched ONLY when msg >= 1 KiB
    pub recv_marks: [RecvMark; 2],    // 32B  (288..320): 2-slot ^ref bookmark ring (save_skipped_len/wait_op_idx packed or in Aux)
}
const _: () = assert!(std::mem::size_of::<FrameZone>() == 192);
```

> **消除二次包装浪费说明**：在 `a3684b09` 中，`ColdJitProc (112B)` 被塞进 `PCB.inline_frame (128B)` 内部，导致每个进程白白重复存储 16B `Arc<EngineShared>`（实际整个 `ProcessRuntime` 共享唯一 `EngineShared`！）且内联寄存器槽从 16 字缩水至 10 字，使 16 字的 `PlayerState` 被迫触发堆溢出分配。将 `EngineShared` 提升至 `ProcessRuntime` 级上下文、把 `wait_deadline_us` / `resume_state` / `wait_kind` 下沉进 `ConsumerZone` 后，**16 字 `inline_frame` 全部释放给业务状态**，16 字 `PlayerState` 实现 **0 帧溢出堆分配**！

### 4.3 写实四档物理内存预算表（含百万有状态玩家瘦身前后对比）

| 预算档位 | 进程负载画像 | `a3684b09` 现状 | v2.1 瘦身后单进程构成 | 100 万进程总 RSS 门禁 |
| --- | --- | ---: | --- | ---: |
| **Tier A（纯空闲 / 标量 `after`）** | 无关联边、标量状态 $\le 16$ 字、挂 `after 60000` | `~419 B` (`399.9 MiB`) | `320B PCB` + `32B recv_wheel` + 页表/队列均摊 | **$\le$ 400 MiB** |
| **Tier B（监督树 Linked 常驻）** | 父 Supervisor `spawn_link` + `after 60000` | `~545 B` | `Tier A` + 持久驻留 `ProcessCold (~128B)` | **$\le$ 520 MiB** |
| **Tier C（单 `Binary` 网络连接会话）** | Linked 会话 + 1 个存活 `Binary` 帧缓冲 + `after 15000` | **`~41,500 B` (OOM!)** | `Tier B` + `SlimActorHeap (64B)` + 4 槽 `BinaryPool (160B)` | **$\le$ 780 MiB** |
| **Tier D（重载游戏玩家：`String`+`Vec`+`Map`）** | 16 字 `PlayerState`（2 `String` + 4 项 `Vec` + 4 项常量键 `Map`） | **`3,105.7 B` (`2.89 GiB`/1M)** | `320B PCB`(16 字直存) + `32B wheel` + `SlimActorHeap (64B)` + `JitVec (208B)` + 免哈希桶 `ScalarTable (160B)` + `0B` 常量键表 + 分配器余量 | **$\le$ 1,050 MiB (~1.02 GiB)** |

## 5. 六大跨核并发协议闭合规则与无锁不变量清单

### 5.1 协议一：末跳代次校验（Final-Action Generation Check）与驻留 `ProcessCold` 协议
* `MsgNode` 携带 `target_gen: u32`，消费侧出队或游标扫描时核对 `node.target_gen == slot.generation`，失配陈旧节点原地销毁回收。
* `link` / `monitor` 按槽下标有序获取双端持久驻留 `ProcessCold.link_lock`，锁内重验双端 `generation` 与 `!FLAG_EXITING`。

### 5.2 协议二：零自旋、零墓碑的 Vyukov MPSC 尾节点选择性摘除协议（闭合缺陷 #9）

当选择性接收需摘除 `prev != cz.mailbox_tail` 且 `(*cand).next.load(Acquire) == null` 的节点 `cand` 时，先读取 `head_now = self.mailbox_head.load(Acquire)`：
1. **分支 A（`head_now != cand`，确有并发生产者处于 `swap` 与 `next.store` 之间）**：有界微自旋等待 `next = (*cand).next != null`，随后 `(*prev).next.store(next)` 标准摘除回收 `cand`。
2. **分支 B（`head_now == cand` 且 `FLAG_STUB_LINKED == 0`，`cand` 为真实尾节点且哨兵空闲）**：置 `stub.next = null` 与 `FLAG_STUB_LINKED`，执行 `old = mailbox_head.swap(stub, AcqRel)`——若 `old == cand`，`(*prev).next.store(stub, Release)` 并当场回收 `cand`（**0 自旋、0 墓碑**）；若 `old != cand`（纳秒级新生产者插队），`(*old).next.store(stub, Release)` 后转分支 A 摘除 `cand`。
3. **分支 C（`head_now == cand` 且 `FLAG_STUB_LINKED != 0`，`cand` 为真实尾节点且队首正占着 `&mailbox_stub`）**：因 `prev != cz.mailbox_tail`，此时 `cz.mailbox_tail` 必等于 `&mailbox_stub` 且 `first_real = (*stub).next != null`。**第一步先从队首退役哨兵**（`cz.mailbox_tail = first_real`，同步推进指向 `&mailbox_stub` 的 `save_prev` 与 `recv_marks`，清除 `FLAG_STUB_LINKED`）；**第二步立即复用刚空闲的 `&mailbox_stub` 执行分支 B 换尾回收 `cand`**——常态 **0 自旋、0 墓碑**！

### 5.3 协议三：邮箱「空扫描 → 判通知位 → 装定时器 → CAS 挂起」线性化协议
* 挂起前先验 `FLAG_NOTIFIED | FLAG_EXITING | CALL_READY`；装填 `recv_wheel`（含同核直通 Worker-TLS 借用路径）后执行最终 `CAS(RUNNING | SCHEDULED -> WAITING)`，若观察到期间新置 `FLAG_NOTIFIED` 立即拦截挂起留在本地 `runq` 重扫，数学上保证 0 丢唤醒。

### 5.4 协议四：时间轮自失效兜底与完整 64-bit `TimerHandle` 异核取消协议
* `RecvWait { slot, epoch }` 到期比对单调不归零的 `ConsumerZone.timer_epoch`；异核取消队列 `remote_cancels` 传递完整 64 位 `TimerHandle [wheel_gen:32 | wheel_slot:32]`，杜绝截断或裸槽号误删。

### 5.5 协议五：`call_epoch` 嵌入 `caller_gen` 的四态直通回复防 ABA 协议
* `call_epoch` 编码 `[caller_gen: 28b | local_seq: 34b | state: 2b]`；`CAS` 同时锁定调用方存活代次、调用序号与等待态，任何超时后或跨代复用后的迟到回复 100% 原子失败自毁。

### 5.6 协议六：系统信号豁免邮箱上限、因果保序与条数+字节双维背压
* `SysExit / SysDown / SysControl` 豁免 `max_mailbox_len` 进入同一 MPSC 链尾保持点对点因果序；`>= 1 KiB` 大消息计入 `approx_qbytes_kib` 参与 `1..=64` Reductions 发送背压扣费。

### 5.7 核心无锁与内存不变量清单（强制测试门禁）

| 编号 | 协议域 | 必须恒成立的系统不变量（Invariant） |
| --- | --- | --- |
| **INV-1** | **Vyukov 哨兵零墓碑归位** | `mailbox_stub` 至多在链中出现 1 次；尾摘除遇队首占哨兵必先退役队首 `stub` 再换入链尾，常规尾摘除 0 自旋、0 墓碑残留。 |
| **INV-2** | **游标与双槽书签防悬垂** | 任何堆 `MsgNode` 或队首 `mailbox_stub` 退役前，指向它的 `save_prev`、`save_cursor`、`recv_marks` 必须同步修正。 |
| **INV-3** | **挂起唤醒零丢失** | 不存在“消息已入链未消费、同时目标停留在 `STATE_WAITING` 且不在任何 `runq` 中”的可达状态。 |
| **INV-4** | **末跳代次隔离** | 任何 `node.target_gen != slot.generation` 的信封或跨代迟到回复绝不被新进程观测到。 |
| **INV-5** | **驻留冷块零 UAF** | `ProcessSlot.cold` 随页持久有效；双向建边与收割在双槽有序 `link_lock` 下严格串行化。 |
| **INV-6** | **时间轮零误删与单调超时** | `TimerRef` 奇代次恒非零；任何挂起态（含 `GsCall`）被无关消息唤醒后剩余超时严格按 `wait_deadline_us` 单调递减。 |
| **INV-7** | **全函数抢占与强杀活性** | 任何进程（包括执行纯 CPU 循环/递归辅助函数或扫描百万不匹配邮箱）必在 `<= 4000 Reductions` 内响应抢占让出与 `'kill'` 强杀。 |
| **INV-8** | **有状态容器堆零死键泄漏** | `SlimActorHeap` 在水位 GC 与 `hibernate` 后，`texts`、`binaries`、`vecs`、`maps`、**`map_strings`** 与 `host_cells` 中不可达条目数恒为 `0`。 |

## 6. `SlimActorHeap` 瘦身容器堆、全覆盖水位 GC 与零拷贝 `UnboxedProcMsg`

### 6.1 `SlimActorHeap` 架构：保留 $O(1)$ 挂载速度，削减 70% 有状态进程内存（闭合缺陷 #2、#3、#5）

`a3684b09` 的 `ActorJitHeap` 证明了“每进程持有原生容器 Arena、唤醒时通过 `std::mem::swap` $O(1)$ 挂载进 Worker-TLS `ProcJitRunner`”在延迟上远优于每次挂起逐指针拆箱重导入（`#200,000` RTT 仅 `789 ns`）。为消除其 `3.11 KB/proc` 的内存开销与两处 P0 缺陷，升级为 **`SlimActorHeap` 五项瘦身与 GC 闭合设计**：

#### 1. 按需分配子表与冷热辅助块分离（消除 `~728 B` 固定空壳税）
* **冷热分离**：99% 进程从不使用的 `process_dict`、`table_slot`、`lifetime`、`gs_init_ack`、`gs_call_wait`、`multi_frames` 抽离至按需惰性分配的 `Option<Box<ColdJitRareAux>>`；常规单帧有状态 Actor 仅持有 `SlimActorHeap`。
* **惰性子表指针化**：`SlimActorHeap` 顶层仅内联最常用的紧凑 `texts: TextArena (24B)`、`vecs`、与 `maps`，而将低频的 `BinaryArena`、`HostCellArena`、`RuntimeCloneCache` 封装为 `Option<Box<...>>`（不用时仅占 `8B` 空指针而非数百字节空 `Vec`/`HashMap` 头），使 `SlimActorHeap` 顶层结构体从 `~440 B` 压降至 **`~96 B`**。

#### 2. `BinaryPool` 与 `HostCell` 小容量指数起步（闭合 `40 KiB/proc` OOM 炸弹）
* `BinaryPool` 废除首次 `push` 即分配 `BIN_CHUNK_SIZE = 1024`（`40 KiB`）的批处理常量：首块 `chunk[0]` 采用指数扩容上限（初始容量 `4`，满后在块内扩至 `16 → 64 → 256 → 1024`，超过 `1024` 后再追加新固定 `1024` 块以保持大二进制池指针稳定性）。
* `compact_binaries(..., shrink)` 重建 `new_pool` 时按 `new_len.next_power_of_two().clamp(2, 1024)` 精确预留首块容量（`shrink = true` 时精确预留 `new_len`），使持有 1 个 `Binary` 的连接进程 `BinaryPool` 内存从 `40,960 B` 骤降至 **`160 B`**。
* `host_heap::store_raw` 首次分配预留从 `64` 槽（`2,048 B`）改为 `2` 槽（`64 B`）按需倍增。

#### 3. 全局常量键直通（`CONST_MAP_KEY_BIT`）与 `map_strings` 标记压缩 GC（闭合动态键永久泄漏）
* **常量键 0 字节共享**：在 `map::string_key_id` 中，当输入 `text_handle` 带有 `CONST_TEXT_TAG (1 << 63)`（编译期静态字符串常量，如 `"slash"`、`"shield"`、`"total"`）时，**不向每进程私有的 `ctx.map_strings` 插入任何副本**，直接返回 `CONST_MAP_KEY_BIT | const_idx` 作为 `u64` 键 ID！`resolve_map_key_str` 检测到 `CONST_MAP_KEY_BIT` 直接读取 `StacklessProcTable::const_texts[const_idx]`。由此，20 万游戏玩家原本各自占用的 `~320 B` `IndexSet<MapString>` 瞬间降为 **`0 Bytes`**，且常量键 `maps:get / put` 省去了哈希查 `IndexSet` 的整步开销！
* **动态键 `map_strings` 完整标记压缩 GC**：当进程确实使用了运行期动态生成的字符串作为 `Map` 键（无 `CONST_MAP_KEY_BIT`）时，在 `compact_ctx_from_frame_roots` 中：
  1. 遍历所有存活 `JitMap`（`Scalar`、`ScalarPersistent`、`Multi`）的键槽，收集所有不带 `CONST_MAP_KEY_BIT` 的存活本地键序号 `live_dynamic_keys`；
  2. 若 `live_dynamic_keys.count < ctx.map_strings.len()`（或 `shrink == true`），按序构建 `key_remap: Vec<u32>` 压缩 `ctx.map_strings`，并原地重写所有存活 `JitMap` 中的动态键序号（对 `ScalarTable` / `MultiTable` 更新键 ID 并重建索引与 `flat` 缓存），**100% 回收所有已删除键与已死临时 Map 的动态字符串键**。

#### 4. 小容量 `ScalarTable`（`<= 8` 项）免 `OrderedTable` 哈希桶分配
* `ScalarTable` 已内嵌 `flat: [[u64; 2]; 8]`（128B，容纳 8 个键值对且 Cranelift 生成内联线性探测快路径）。重构 `ScalarTable`：当条目数 `<= 8` 时，`table.entries` 与 `table.indices` 保持 **0 容量空 `Vec`（0 堆分配）**，增删查改全部在 `flat[0..flat_len]` 原地完成；唯有当第 `9` 个不同键插入时，才惰性调用 `spill_flat_to_ordered_table` 分配哈希桶。每个小型属性/技能 `Map` 直接节省 **`~256 Bytes`** 堆内存与哈希表维护开销。

### 6.2 零拷贝 CoW `UnboxedProcMsg`、全类型 `FastMsgPlan` 与按变体字宽 `spawn`（闭合缺陷 #6）

1. **`Vec<FlatT>` 与 `Map<ScalarK, ScalarV>` 跨进程 $O(1)$ CoW 零拷贝传递**：
   - 升级 `UnboxedVecData`：当元素为扁平标量/结构体（`is_self_contained_flat_shape(elem)`，如 `Vec<u64>`、`Vec<Pid>`、`Vec<BagItem>`）时，发送端不调用 `.to_vec()` 深拷贝，而是直接将 `ctx.vecs[idx].data` 升级为 `VecStorage::Shared { buf: Arc<ArenaVec<u64>>, start, end }` 并克隆 `Arc` 指针存入 `UnboxedVecData::SharedFlat(Arc<ArenaVec<u64>>, usize, usize)`；接收端直接以 `VecStorage::Shared` 推入自身 `ctx.vecs`——**跨进程传递 10,000 元素数组实现 0 字节拷贝、0 堆分配**（接收方仅在后续原地修改该数组时按既有 CoW 机制克隆）。
   - 同理，纯标量键值（或仅含 `CONST_MAP_KEY_BIT` 常量字符串键）的 `JitMap::Scalar` 在 `UnboxedMapData` 中直接共享 `Arc<ScalarTable>`。
2. **`FastMsgPlan` 扩展支持 `Enum` / `Option` / `Result` 并打通全路径**：
   - 升级 `FastMsgPlan` 为变体表驱动（`FastMsgPlan::TaggedVariants`）：按 `word[0]`（变体 `tag`）索引各变体的 `(slot_words, text_count, text_offsets[4])`，使所有字段 `<= 12` 字且含 `0..=4` 个 `String` 的 **`gen_server` `Call` / `Cast` / `Reply` 枚举与业务消息枚举** 100% 命中零树遍历快路径；
   - 将 `FastMsgPlan` 同步接入 `ProcOpMeta::RecvWaitTake`（同步即刻命中分支）、`RecvTake`、`SendAfter`、`GsCall`、`GsTakeCall`、`GsCast`、`GsTakeCast`、`GsStageReply` 与 `GsReplyTo`。
3. **按变体实际字宽 `spawn` 与预编译捕获形状**：
   - `host_call.rs::try_fast_direct_proc_words` 栈内联缓冲 `arg_inline / ret_inline` 从 `16` 字扩至 **`64` 字**（512B 栈空间），并在编译器生成按变体专门化的 `__cel_proc_spawn_v{tag}(f0, f1, ...)` 内建调用，彻底摆脱全局最大闭包 `closure_total_words` 的填充拷贝与堆溢出传染；
   - `StacklessProcEntry` 在编译期预存捕获元组形状与直接槽克隆计划，`export_child_heap` 直接从父 `JitContext` 提取 `SlimActorHeap` 而无需运行期 `format!("f{i}")` 或二次检出 `ProcJitRunner`。

### 6.3 公平调度、`CodeImage` 钉住与 `cel-net` 分片反应堆闭合桥接

1. **公平调度与防饿死**：`next_slot` 限制连续 2 跳同核热传递；`HIGH_RUNQ_BURST_LIMIT = 8` 强制穿插 `tick_wheels_and_io` 与 `normal_runq`；`TLS_DROP_WORKLIST` 迭代析构在单次释放 `> 256` 节点时移交后台低优回收线程。
2. **`ProcIoBridge`（`cel-net` `DirectPoller` 统一挂载 `IdlePollHook`）**：
   - 每个 Worker 绑定分片 `cel_net::sockets::DirectPoller`，空闲阻塞超时取 `min(next_recv_due, next_biz_due)`，跨核唤醒复用 Poller `WakeHandle`；
   - 被动 `tcp:connect/accept/read/write` 遇 `WouldBlock` 绑定 `(Pid, timer_epoch)` 挂起让出核；`tcp:active_once / active_n` 由 `home_worker` Poller 读取后封装零拷贝 `SharedBytes` 信封 `{'tcp', sock, bytes}` 直推 `Pid` 邮箱；
   - 打开或移交的 `sock` 登记入 `ProcessCold.owned_resources`，进程退出或被 `'kill'` 时由 `reap` 自动触发非阻塞关闭，保证 **0 fd 泄漏**。

### 6.4 旧 `actor Name` 语法向 `cel-proc` 单一底座收敛契约
* `celc-actor` 将旧 `actor Name { state ...; on ... }` 统一降级为单态化 `behaviour(gen_server)` 跑在 `cel-proc` + `StacklessProcTable` 上，验证全量回归零差分后移除 `ScheduledActor` 旧协调器。

## 7. 基于 `a3684b09` 的四阶段优化实施计划与量化验收门禁

### Phase 1：P0 活性/安全/OOM 紧急止血（抢占强杀、`BinaryPool`、`map_strings` GC、64-bit `GsCall` 截止期）
* **改造文件**：`src/cel-nested-vm/src/cranelift_jit.rs`、`src/cel-nested-vm/src/cranelift_jit/{proc_stackless.rs,binary.rs,host_heap.rs,map.rs}`、`src/cel-nested-vm/src/proc_engine.rs`。
* **核心任务**：
  1. `jit_safepoint` 增加 `host.is_force_exiting()` 即刻退栈检查，并将含循环/递归且未内联的纯计算辅助函数并入 `stackless_sub_fns` 支持 4,000 Reductions 多帧无栈抢占（闭合缺陷 #1）；
  2. `BinaryPool` 改为 `4 → 16 → 64 → 256 → 1024` 指数首块分配与精确 `shrink`，`host_cells` 首槽预留改为 `2`（闭合缺陷 #2）；
  3. `compact_ctx_from_frame_roots` 实装存活 `Map` 动态字符串键标记重映射与 `map_strings` 压缩回收（闭合缺陷 #3）；
  4. 将 `ColdJitProc.deadline_ms_p1: u32` 升级为全等待态统一的 64-bit `wait_deadline_us: u64`，覆盖 `GsCall` 与 `GsEvent` 跨唤醒单调递减，并对齐 `call_gen_server_envelope` 与 `fast_reply` 读取逻辑（闭合缺陷 #4 与 #11 前半）。
* **量化验收门禁**：
  - 纯计算死循环子函数在 `4000 Reductions` 内正常与同核其他 Actor 轮转，收到 `process:exit(pid, 'kill')` 后 `< 100 µs` 终止；
  - 10 万个各持 1 个 16B `Binary` 的挂起进程总 `BinaryPool` 内存 `< 25 MiB`（对比修复前 `~4 GiB`）；
  - 长驻 `Map<String, u64>` 进程循环插入并删除 20 万个动态字符串键后，`ActorJitHeap` 内存净增长为 `0`；
  - 背景每毫秒投递 1 条无关邮箱消息干扰下，`gen_server:call(stuck_srv, req, 50)` 在 `50..65 ms` 内 100% 准时返回 `Timeout`。

### Phase 2：`SlimActorHeap` 三倍内存瘦身与跨进程 CoW / `Enum` `FastMsgPlan` 提速（冲击百万有状态玩家 1 GiB）
* **改造文件**：`src/cel-nested-vm/src/cranelift_jit/{proc_stackless.rs,map.rs,host_call.rs}`、`src/cel-nested-vm/src/proc_engine.rs`、`src/cel-proc/src/pcb.rs`。
* **核心任务**：
  1. 打通 16 字内联帧（消除 16 字 `PlayerState` 的 `spill_words` 溢出），将 `ColdJitAux` 拆分为紧凑按需子表 `SlimActorHeap` 与罕见 `ColdJitRareAux`；
  2. `map.rs` 实装 `CONST_MAP_KEY_BIT` 全局常量键 0 字节直通，且 `ScalarTable` 在 `<= 8` 项时免分配 `OrderedTable` 哈希桶（闭合缺陷 #5）；
  3. `UnboxedProcMsg` 对 `Vec<FlatT>` 与 `Map<ScalarK, ScalarV>` 启用 `Arc` CoW $O(1)$ 零拷贝共享；`FastMsgPlan` 扩展至 `Enum`/`Option`/`Result` 并接通同步 `RecvWaitTake`、`RecvTake` 与 `GsCall`/`GsCast`/`GsReply`；`host_call` 栈缓冲扩至 64 字并按变体实际字宽执行 `spawn`（闭合缺陷 #6）。
* **量化验收门禁**：
  - `c1m_game_player_bench.cer` 单玩家驻留内存从 `3,105.7 B/proc` 降至 **`<= 1,050 B/proc`**；扩展至 **`1,000,000` 在线重载玩家** 实测总 RSS **`<= 1.05 GiB`**，`fallback_counts == (0, 0)`，且 `#1,000,000` 单跳 RTT 保持 `< 850 ns`。

### Phase 3：`cel-proc` 无锁协议、30-bit 奇代次 `TimerRef` 与编译器静态类型闭合
* **改造文件**：`src/cel-proc/src/{pcb.rs,runtime.rs,table.rs}`、`src/cel-timer/src/wheel.rs`、`src/celc-actor/src/proc_lower.rs`。
* **核心任务**：
  1. `pcb.rs` 实装先读 `mailbox_head` 的队首哨兵退役 + 换尾零自旋零墓碑摘除状态机（闭合缺陷 #9）；
  2. `RecvWaitTake` 实装 `cz.save_prev` 增量续扫 + 每 16 步扣 1 Reduction 与 `is_force_exiting()` 检查（闭合缺陷 #8）；
  3. `call_gen_server_*` 入口拦截 `call(self())` 返回 `CallingSelf`，Worker-TLS 暴露 `*mut recv_wheel` 使同核直通带超时 `gen_server` 一步装轮入 `WAITING`（闭合缺陷 #10）；
  4. `TimerRef` 升级为 `[worker:10b | odd_gen:30b | slot:24b]` 恒非零奇代次编码；`ProcessCold` 随页持久驻留，`remote_cancels` 传完整 64-bit `TimerHandle`（闭合缺陷 #11 后半与 #12 前半）；
  5. `CodeImage` 分配确定性 `SchemaTypeId`，裸 `_` 与未引用 `_var` 统一走 `PROC_RECV_DROP`，未决多义接收绑定报编译错误 `E_AMBIGUOUS_RECV_TYPE`（闭合缺陷 #7）。
* **量化验收门禁**：
  - 100 万次尾消息选择性接收 `0` 墓碑分配、`0` 自旋；20 万条不匹配积压下融合 `receive` 严格线性 $O(N)$；`worker=0, slot=0` 首轮及高代次复用 `timer:cancel` 100% 精确成功；多义无注解 `receive` 100% 编译期报错拦截。

### Phase 4：`ProcIoBridge` 分片网络集成、旧 `actor Name` 归一与全量跨语言封板
* **改造文件**：`src/cel-net/src/sockets.rs`、`src/cel-nested-vm/src/{proc_engine.rs,scheduled_actor.rs}`、`src/celc-actor/`、`stdlib/std/{supervisor,sys}.cer`。
* **核心任务**：
  1. 实装 `ProcIoBridge` 挂载每核 `DirectPoller` 为 `IdlePollHook` 并接入 `ProcessCold.owned_resources` 退出自动关 fd；
  2. `celc-actor` 统一将旧 `actor Name` 降级至 `cel-proc` 单态化 `gen_server` 并退役 `ScheduledActor`。
* **量化验收门禁**：
  - 10 万真实 TCP 长连接会话进程零阻塞转发、强杀 1 万连接 `0` fd 泄漏；
  - 全工作区 `cargo test`、`stdlib/std/*.cer`、示例与 `cargo clippy -- -D warnings` 零警告全绿，1M 轻量与 1M 重载有状态进程双基准全面超越 Erlang/OTP 29、Go 与 Rust Tokio。
