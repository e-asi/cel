# 百万级 Erlang-on-Cel Actor 运行时与编译器系统设计

> **文档定位（可执行系统架构规范 / RFC v2 — 闭合修订版）**：本文档定义 Cel 下一代百万级（C1000K / C1M）Erlang 进程式 Actor 子系统的目标架构、字节级内存布局、**静态强类型与统一异构邮箱决议契约、Cranelift `JitContext` 容器脱离/重导入（Detach / Re-import）与 `StaticDropMap` 全类型无纤程 ABI、六大跨核无锁并发闭合协议、写实四档内存模型、`cel-net` 分片 I/O 桥接与单运行时收敛路线**，以及带生产级有状态门禁的分阶段演进计划。关于历史实现背景，请参见同目录 [actor-messaging.md](actor-messaging.md)、[scheduler-and-resumable-jit.md](scheduler-and-resumable-jit.md)、[wait-registry-and-timers.md](wait-registry-and-timers.md) 与 [ownership-safety-and-clone-ergonomics-design.md](ownership-safety-and-clone-ergonomics-design.md)。

## 1. 设计背景、目标与深层审计诊断

### 1.1 核心设计目标与工程铁律

本设计旨在为 Cel 构建一套兼具 **Erlang/OTP 纯正并发容错哲学** 与 **静态强类型 + Cranelift JIT 原生机器码吞吐** 的工业级百万级 Actor 子系统，在 **100（L1/L2 热核档）、100,000（L3 跨界与帕累托长连接档）、1,000,000（DRAM/TLB 极限驻留档）** 三个量级及任意业务数据类型下均逼近硬件物理上限，并严格遵循五条商业级工程铁律：

1. **纯正 Erlang 进程与全闭合故障隔离语义**：底层统一为「主动进程（Process）+ 单一统一无锁邮箱 + 选择性接收 `receive ... after` 循环 + 去中心化信号传播（`link` / `monitor` / `trap_exit` / `'kill'` $\rightarrow$ `'killed'`）」；同步 `gen_server:call` 完整具备自调用 `calling_self` 即刻拒绝、`noproc` 即刻失败、服务端中途崩溃微秒级感知返回 `Exit(reason)` 与超时迟到回复自丢弃契约；用户层同时支持轻量化 `spawn` 自由循环进程、编译期零开销展开的 `behaviour(gen_server)` 标准服务及旧 `actor Name` 平滑降级。
2. **全类型、全规模一致性（零“前 N 特权悬崖”、零“唯标量快路径”）**：严禁设置“前 `64` / `2048` 个进程绑有栈纤程、超出回退装箱慢路径”或“仅纯 `i64` 标量进程走无栈快路径、一旦携带 `String`/`Vec`/`Map`/`Binary` 或调用 `gen_server:call` 即跌落十倍慢路径”的分叉架构。无论第 `1` 个还是第 `1,000,000` 个进程、无论状态是纯标量还是嵌套堆容器，**100% 运行在同一套零纤程无栈 Cranelift 状态机与 `PCB.inline_frame` / `spill_frame` 之上**。
3. **写实四档百万级低内存常驻**：拒绝仅以理想空壳衡量内存，按生产真实负载建立四档硬预算——100 万纯空闲/`hibernate` 挂 `after` 进程 $\le$ **360 MiB**（`~357 B/proc`），100 万带监督树 `link` 常驻进程 $\le$ **480 MiB**（`~485 B/proc`），100 万带 `link` + 1 条在途消息进程 $\le$ **560 MiB**（`~565 B/proc`），100 万携带 `String`/`Vec`/`Map` 业务状态的活跃 `.cer gen_server` 生产常态控制在 **$\le$ 1.0 GiB**（`<= 1,024 B/proc`）。
4. **跨核协议严密闭合与 >49.7 天长稳零回绕**：消除全局锁与缓存行伪共享；所有跨线程投递、建边、尾节点选择性摘除、挂起装轮、异核定时器取消与同步直通回复均在**最终原子动作处闭合代次（Generation / Epoch）校验**；所有截止期采用 **64-bit 单调微秒时钟**（彻底根除 32 位毫秒 `49.7` 天回绕失效），业务 `TimerRef` 采用 **30-bit 奇代次编码**（结构性保证 `NonZeroU64` 零碰撞）。
5. **严格公平、确定性抢占与微秒级尾延迟**：引入统一的 `4000 Reductions` 抢占账本（覆盖计算循环回边、单分支融合选择性扫描、条数+字节双维发送背压）、受 `HIGH_RUNQ_BURST_LIMIT = 8` 约束的双优先级 `u32` 队列、Worker-TLS `recv_wheel` 直通借用、显式迭代式析构（防深链表爆栈 + 大容器后台异步回收），以及控制流与业务流物理隔离的双分层时间轮。

### 1.2 旧版实现、首轮 C1M 落地版（`dc4ae0f6..dde8bf7d`）与本规范闭合方案对照

通过对旧版 `ScheduledActor` 与首轮 C1M 落地代码的逐行交叉审计，系统此前的质量隐患源自**编译器容器表示、类型推导、MPSC 边界状态机与运行时 PCB 布局之间的跨层契约留白**。本修订版对全部 9 类根因建立一一闭合规范：

| 审计维度 | 旧版 / 首轮 C1M 落地版（`dde8bf7d`）实际行为 | 暴露的语义缺陷、并发漏洞或性能悬崖 | 本规范（v2）闭合架构设计 |
| --- | --- | --- | --- |
| **1. 容器跨挂起 ABI 与无栈覆盖率** | `ColdJitProc` 仅支持 `is_self_contained_flat_shape` 纯标量；Cranelift 中 `String`/`Vec`/`Map`/`Binary` 为 `JitContext` 瞬态表下标，遇容器或 `gen_server:call` 即退化为 `64` 纤程池 + `ColdParkedVm` 全量装箱 `Vec<Value>` | 真实业务 Actor 普遍携带 `String`/`Vec`/`Map` 并调用 `call`，越过 64 并发挂起即跌落 `resumable_jit` 装箱慢路径（内存与吞吐双悬崖）；且 `ColdJitProc` 在 `inline_frame` 内二次嵌套浪费槽位与 `StaticDropMap` | 定义 **`JitContext` 容器脱离/重导入（Detach / Re-import）ABI** + **`gen_server:call` 无装箱字级返回 ABI**；直接复用 `PCB.inline_frame[0..16]` + `spill_frame_ptr` 与 `StaticDropMap`，**100% 废除 Actor 纤程池与装箱回退** |
| **2. `spawn` 闭包枚举全局传染** | `RUN_SPAWNED_ENTRY` 将全程序所有 `spawn` 闭包合成单一联合 `enum`，只要任一 `spawn` 捕获 `String` 即全局禁用字级 `spawn` | 业务代码中一处捕获字符串的日志/任务 `spawn` 会连坐拖慢全程序所有热路径纯标量 `spawn` | **按变体解耦 `VariantSpawnPlan`**：每个 `spawn` 变体独立拥有参数槽宽与脱离句柄掩码，支持任意捕获类型的零装箱字级移交 |
| **3. 异构邮箱类型推导与通配丢弃** | `receive msg -> ...` 遇多消息类型无注解时将 `PartialTy::Unknown` **静默回退为 `i64`**；标签用 `Debug` 字符串截断 31 位 SHA-256；`_msg` 未绑定到 `PROC_RECV_DROP` | 未标类型的通用接收或 `_msg` 会因 schema 标签不等于 `i64` 而漏接非 `i64` 消息永久卡死；31 位哈希在多态实例化下有碰撞风险 | `CodeImage` 确定性分配无碰撞 **`SchemaTypeId`**；裸 `_` 与未引用 `_var` 统一降级为类型无关 **`PROC_RECV_DROP`**；有引用的未决多义绑定编译期硬报错 **`E_AMBIGUOUS_RECV_TYPE`** |
| **4. 单分支融合 `receive` 抢占与强杀** | 单分支 `PROC_RECV_WAIT_TAKE[_OPT]` 在 C helper 内无上限扫链，既不扣减 `reds_left` 让出核，也未在循环内检查 `is_force_exiting()` | 邮箱积压数十万条不匹配消息时单次扫描卡死 Worker 数毫秒、每次重入 $O(N^2)$ 从头重扫，且期间无法响应 `'kill'` | 融合扫描每跳过 `16` 节点扣 `1` Reduction 并检查 `is_force_exiting()`；预算耗尽保存 `save_prev` 游标返回 **`StepOutcome::Yielded`**，下轮 $O(1)$ 续扫 |
| **5. MPSC 尾节点选择性摘除** | `prev != mailbox_tail && cand.next == null` 且 `FLAG_STUB_LINKED != 0` 时，误判存在并发生产者，空转自旋 128 次后残留 80B 墓碑节点 | `mailbox_stub` 位于队首时尾节点天然满足 `STUB_LINKED != 0` 且无并发生产者；高频选择性接收尾消息每次白烧自旋并堆积墓碑 | **三分支先读 `mailbox_head` 状态机**：若 `head == cand` 且队首为 `&mailbox_stub`，**先从队首退役 `stub` 再原子换入链尾回收 `cand`**——**0 自旋、0 墓碑** |
| **6. 同核直通与 `call(self())`** | `gen_server:call(self(), ...)` 无自检直接挂起死锁；直通后目标若带 `timeout_ms` 因拿不到 `&mut recv_wheel` 被迫重推 `norm_q` 空跑第二次 `step_fn` | 自调用在 `'infinity'` 下永久死锁；`room_hub` 等带超时 `gen_server` 每次同核直通退化为两轮调度 | 入口即刻拦截 `target == self_pid` 返回 **`ExitReason::CallingSelf`**；Worker-TLS 暴露可重入安全的 **`recv_wheel` 指针**，直通结束当场装轮直接置 `WAITING` |
| **7. 长稳时钟回绕与 `TimerRef` 碰撞** | 超时截止期存为 `deadline_ms_p1: u32`；`BizTimer` 仅保留 20 位代次且 `raw == 0` 强行改写为 `1 << 32` | 进程连续运行 **`49.71` 天**后 `u32` 毫秒回绕导致超时集体失灵；`worker=0, slot=0, gen_low20=0` 的定时器句柄被篡改导致 `cancel` 必败 | `ConsumerZone` 原生存放 **64-bit `wait_deadline_us`**（58 万年零回绕）；`TimerRef` 升级为 **`[worker:10b \| odd_gen:30b \| slot:24b]`**（奇代次天然非零，5.36 亿次防 ABA） |
| **8. `ProcessCold` 与跨核定时器取消** | `reap` 时释放 `ProcessCold` 存在并发建边 UAF 风险；异核 `remote_cancels` 若传裸槽号可能误删复用后的新定时器 | 高频生灭监督树下并发 `link/monitor` 悬垂引用与异核定时器 ABA 误删 | **`ProcessCold` 与槽位等寿命持久驻留** + 双槽有序锁内重验双端 `generation`；`remote_cancels` 传递完整 64-bit **`TimerHandle [gen:32 \| slot:32]`** |
| **9. 网络 I/O 与双运行时割裂** | `proc_engine` 未接入 `cel_net` `DirectPoller` / `IdlePollHook`；旧 `actor Name` 仍留在 `ScheduledActor` 独立运行时 | 新进程内调 TCP 套接字或混用旧 `actor` 无法闭环协同，维护两套调度/时间轮成本高昂 | 实装 **`ProcIoBridge`（`IdlePollHook` + `OwnedResource` 自动关句柄）**；旧 `actor Name` 前端统一降级为单态化 `gen_server` 跑在 `cel-proc` 单一底座 |

### 1.3 整体运行时分层闭合架构

```mermaid
flowchart TB
    subgraph UserLayer["用户层统一语法 (.cer)"]
        AdHoc["spawn / spawn_link / spawn_monitor\n自由尾递归状态机 + 多阶段 receive...after"]
        GenSrv["behaviour(gen_server) & 旧 actor Name 兼容降级\nhandle_call / handle_cast / handle_info / terminate"]
    end

    subgraph CompilerLayer["编译器降级与全类型无栈 JIT 层 (celc-actor / celc-async-mir / cranelift_jit)"]
        Schema["CodeImage 确定性 SchemaTypeId 表 + 严格 receive 类型决议\n裸 _ 与未用 _var -> PROC_RECV_DROP | 多义未注类型 -> E_AMBIGUOUS_RECV_TYPE"]
        Mono["gen_server 零开销单态化 + 按变体解耦 VariantSpawnPlan\n1-Byte Envelope Tag 跳转 + 无装箱字级 gen_server:call ABI"]
        Stackless["100% 零纤程 Stackless Cranelift 状态机 + 多帧 Spill 延续链\nJitContext 容器 Detach/Re-import ABI + StaticDropMap 精确析构"]
    end

    subgraph RuntimeCore["百万级无锁闭合进程底座 (cel-proc)"]
        PTable["二级惰性分页 ProcessTable (>=8 页 2MiB THP 大页对齐)\n64-bit Pid [node:12 | gen:28 | slot:24] + 等寿命驻留 ProcessCold"]
        PCB["320B 缓存行冷热分离 ProcessSlot (PCB)\nLine 0 跨核原子区+带代次 call_epoch | Line 1 64-bit 截止期+游标 | Line 2..4 128B 内联帧+Spill"]
        MBox["无锁侵入式 Vyukov MPSC 统一邮箱 (80B MsgNode 含 target_gen + byte_len_kib)\n零自旋零墓碑尾摘除状态机 + 融合扫描游标续扫 + 系统信号豁免通道"]
    end

    subgraph WorkerEngine["Per-Worker 调度、双时间轮与分片 I/O 引擎 (每 OS 线程独占)"]
        RunQ["4B u32 双优先级队列 (HIGH_RUNQ_BURST_LIMIT=8 防饿死)\nhigh_runq + normal_runq + 2 跳 next_slot + 同核 4 层直通(含 TLS recv_wheel 借用)"]
        RecvWheel["实例 A: recv_wheel (线程私有零锁, TLS 可重入借用)\nHierarchicalWheel<RecvWait> (32B/节点, 自失效兜底 + 完整 64-bit TimerHandle)"]
        BizWheel["实例 B: biz_wheel (分片细锁, 30-bit 奇代次 TimerRef)\nHierarchicalWheel<BizTimer> (96B/节点, [worker:10 | odd_gen:30 | slot:24])"]
        Poller["ProcIoBridge <-> cel_net DirectPoller / Reactor (home_worker 绑定)\n被动读写 Pid 唤醒 + active_once/n 零拷贝 SharedBytes 入箱 + OwnedResource 退出自关"]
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
| **创建与原子绑定** | `spawn(fn) -> Pid<M>` / `spawn_link(fn) -> Pid<M>` / `spawn_monitor(fn) -> {Pid<M>, MonitorRef}` | 从本地 Worker 256 槽 FIFO 隔离环 $O(1)$ 分配 `ProcessSlot`，按 `VariantSpawnPlan` 字级移交捕获参数；`link` / `monitor` 在新进程置 `SCHEDULED` 入队**之前**于双槽有序锁内原子建妥，杜绝出生即死漏信号 |
| **自身身份与擦除** | `process:self() -> Pid` / `process:as_any(p: Pid<M>) -> Pid` | `Pid` 为 8 字节 `Copy` 值类型；强类型 `Pid<M>` 可零成本擦除为通用 `Pid` 存入 `pg`、注册表、定时器或异构监督树 |
| **异步消息发送** | `target ! msg`（或 `process:send(target, msg)`） | 无阻塞异步投递：信封携带编译期确定的 `SchemaTypeId` 与 `target_gen`，目标已死或代次失配静默丢弃；按目标 `approx_qlen` 与 `approx_qbytes_kib` 动态扣减发送方 `1..=64` Reductions |
| **选择性接收** | `receive Pattern [when Guard] -> Body; ... [after Timeout -> TimeoutBody] end` | 扫描当前进程唯一邮箱（自动清理 `target_gen != self.gen` 陈旧节点）：匹配成功通过 `save_prev` $O(1)$ 摘除并复位 `save_cursor`；每跳过 16 条消息扣 1 Reduction，耗尽保存游标让出核，绝不 $O(N^2)$ 重扫 |
| **同步服务调用** | `gen_server:call(srv, req, timeout) -> Result<Reply, CallError>` | `srv == process:self()` 立即返回 `Err(CallError::Exit('calling_self'))`；支持同核深度 4 直通（含 TLS `recv_wheel` 当场改期）与异核惰性 `call_monitor` 中途崩溃微秒级感知 |
| **业务定时器** | `timer:send_after(ms, target, msg) -> TimerRef` / `timer:cancel(tref) -> bool` / `timer:sleep(ms)` | `send_after` 挂载至当前 Worker `biz_wheel`，返回 `[worker:10 \| odd_gen:30 \| slot:24]` 非零句柄；`cancel` $O(1)$ 精确返回是否取消成功；`sleep(ms)` 走专用 `WaitSleep`（不扫描邮箱，仅响应超时或 `'kill'`/未捕获退出信号） |
| **关联与信号控制** | `process:link(pid)` / `process:unlink(pid)` / `process:trap_exit(enable) -> bool` / `process:exit(pid, reason)` | 双向异常传播控制；`trap_exit(true)` 将外部非 `'kill'` 退出信号转化为邮箱 `Info::Exit(from, reason)` 消息（豁免 `max_mailbox_len`） |
| **单向存活监视** | `process:monitor(pid) -> MonitorRef` / `process:demonitor(mref, flush: bool) -> bool` | 目标不存在、已处于 `EXITING` 或代次已变时立即向观察者邮箱投递 `Info::Down(mref, pid, 'noproc')`；`flush = true` 自动排空邮箱内同 `mref` 残留 `Down` 消息 |
| **休眠与线上自省** | `process:hibernate()` / `process:info(pid)` | `hibernate` 立即将活跃变量脱离压入 `PCB.inline_frame`、释放 `spill_frame` 与热执行器租约，将驻留内存压至 $\le 357\text{ B}$；`info` 无锁读取队列条数、字节数、Reductions 与状态 |

**`receive ... after Timeout` 三档快路径与 64-bit 单调截止期契约**：
* **统一单寄存器输入 ABI（`INFINITY = u64::MAX`）**：`after <expr>` 接受 `'infinity'`、`ms: u64` 或 `Timeout` 枚举，在 MIR 与 Cranelift 层折叠为单个 `u64` 毫秒入参（`'infinity'` 编码为 `u64::MAX`）。
* **64-bit 单调微秒截止期（根除 49.7 天 `u32` 回绕）**：一旦进入首次挂起，`ConsumerZone.wait_deadline_us: u64` 记录相对于 `ProcessRuntime::start_instant` 的 **64 位单调微秒偏移量 `+ 1`**（`0` 专用于表示无截止期/`'infinity'`；64 位微秒覆盖 **584,942 年**连续运行零回绕）。被虚假唤醒或跳过非匹配消息后重入挂起时，剩余等待时间由 `wait_deadline_us.saturating_sub(now_us_p1)` 精确重算，绝不重置超时窗口，也绝不截断为 32 位整数。
* **三档分流规则**：
  - **档位 1（`timeout == u64::MAX`，零定时器路径）**：`wait_deadline_us = 0`，完全不触碰 `recv_wheel`（若 `wait_timer_handle != 0` 立即回收旧槽）；字面量 `after 'infinity'` 前端直接消除 `TimeoutBody`。
  - **档位 2（`timeout == 0`，零挂起非阻塞轮询）**：不触碰 `recv_wheel`、不卸下 `FLAG_SCHEDULED`；扫完当前邮箱末尾无匹配后，直接在当前物理寄存器帧内跳转 `TimeoutBody`。
  - **档位 3（`0 < timeout < u64::MAX`，有限正超时）**：仅在扫至链尾无匹配且 `FLAG_NOTIFIED == 0` 准备切入 `WAITING` 时，才在本地 `recv_wheel` 插入或原地改期定时器。

### 2.2 模式一：`spawn` 自由进程与多阶段协议状态机

适用于一次性异步委托计算、或按协议阶段利用选择性接收（Selective Receive）过滤消息流的有状态连接进程：

```cer
module gateway_session.
import tcp;
import process;
import gen_server;

// 场景 A：一次性临时关联进程，替主服务异步执行重计算并直接回复调用方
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
3. **同核受限深度直通 + Worker-TLS `recv_wheel` 原地借用（零二次空跑）**：
   - 当 `caller` 调用处于同一 `home_worker`（或目标原核空闲）且当前为 `STATE_WAITING` 的 `server` 时，只要嵌套深度 `DIRECT_STEP_DEPTH < 4`，当前 Worker 直接原子认领 `server`（`WAITING -> RUNNING | SCHEDULED`）在同一 OS 栈上执行 `server` 的 `step_fn` 并将回复直接写入 `caller.fast_reply`。
   - **闭合 `timeout_ms` 二次入队退化**：Worker 主循环在进入 `step_fn` 前将当前线程私有的 `&mut recv_wheel` 裸指针存入 `ACTIVE_PROC_WORKER` TLS（因主循环绝不在 `step_fn` 执行中途并发访问 `recv_wheel`，同线程内唯一最内层直通返回点独占借用 100% 无别名冲突）。当直通执行的 `server`（如 `room_hub` 返回 `reply_timeout(..., 30000)`）以 `StepOutcome::WaitReceive { timeout_ms: 30000 }` 结束时，直通路径**直接通过 TLS `recv_wheel` 原地完成定时器改期/挂载并调用 `park_or_reschedule_slot` 将 `server` 一步置回 `STATE_WAITING`**——彻底消除“因拿不到时间轮被迫重推 `norm_q` 空跑第二轮 `step_fn`”的双倍调度开销。

### 2.4 静态强类型与统一异构邮箱的类型决议及单分支融合契约（闭合盲区 #1）

Cel 是静态强类型语言，但擦除类型后的通用 `Pid`（以及开启 `trap_exit` / `monitor` 的进程邮箱）在物理上是**单一异构消息流**。编译器与运行时必须严格遵循以下四条决议契约，严禁任何静默类型猜测：

#### 1. `CodeImage` 作用域内无碰撞 `SchemaTypeId` 分配（废除 31 位字符串截断哈希）
* 废除对 `format!("{shape:?}")` 做 SHA-256 截断 31 位的脆弱做法（既存在多态单态化后的生日碰撞风险，又无法区分同布局不同名义类型）。
* 在链接生成 `CodeImage` 时，编译器收集全程序所有出现在 `!` / `send` / `send_after` / `receive` / `gen_server` 中的规范化消息类型签名 `CanonicalMsgType`（包含名义类型全限定名 `Module::Type<Args>` 或结构化元组/原子布局），按确定性字典序编号分配唯一的 32 位 **`SchemaTypeId`**：
  - `SchemaTypeId(0)`：保留给无类型系统控制帧；
  - `bit 31 == 0`（`1 .. 0x7FFF_FFFF`）：用户静态类型消息（精确绑定 `CodeImage.msg_schemas[id]` 的载荷槽布局与脱离析构函数）；
  - `bit 31 == 1`：首元素为 `Atom` 的标准 OTP 风格标签元组（如 `{'tcp', sock, bytes}`、`{'EXIT', pid, reason}`、`{'DOWN', mref, pid, reason}`），低 31 位直接编码 `(arity, head_atom_id)` 或关联表项，支持跨模块结构化元组模式零开销预筛。
* 每个入箱的用户态 `Envelope` 在 `meta_tag / schema_id` 字段原样携带发送端静态确定的 `SchemaTypeId`。

#### 2. `receive` 分支静态类型推导与通配符 `PROC_RECV_DROP` 硬规则
对 `receive` 表达式的每一个分支 `Pattern [when Guard] -> Body`，前端类型检查与 `proc_lower` 按以下确定性优先级决议：
1. **通配丢弃快路径（裸 `_` 或零引用 `_ident`）**：
   - 凡分支模式为裸通配符 `_`（且无依赖该值的 `Guard`），**或者**为下划线前缀标识符 `_msg` 且 `_msg` 在 `Guard` 与 `Body` 中出现次数为 `0` 时，编译器**无条件将其降级为类型无关的 `PROC_RECV_DROP` 指令**。
   - `PROC_RECV_DROP` 匹配邮箱中当前游标处的**任意**有效业务消息或已捕获系统消息（不校验 `SchemaTypeId`），原地调用信封自身的析构器释放载荷并摘除 `MsgNode`，**绝不要求、也绝不伪造任何具体消息类型**。
2. **显式或结构可唯一推导模式**：
   - 带类型注解模式（`msg: MyMsg -> ...`）、名义构造器模式（`MyEnum::Variant(x) -> ...`、`MyStruct { .. } -> ...`）、字面量/标签元组模式（`{'tcp', ^sock, bin} -> ...`）直接绑定其唯一静态 `SchemaTypeId`。
3. **无注解变量绑定（`receive msg -> use(msg)`）的唯一合一与歧义硬报错**：
   - 若 `msg` 在 `Guard` 或 `Body` 中的使用给出了唯一具体类型 `T`（例如传给 `handle_pkt(msg: Packet)` 或 `msg + 1`），合一推导为 `T`；
   - 若 `Body` 对 `msg` 仅为多态透传（如 `other_pid ! msg` 或 `println(msg)`）导致本地约束仍为 `PartialTy::Unknown`：仅当当前模块/函数静态可见的入站消息类型集合恰好只有 `1` 种候选类型 `T` 时采纳 `T`；**一旦存在 `0` 种或 $\ge 2$ 种不兼容候选类型，编译器前端必须立即报编译错误 `E_AMBIGUOUS_RECV_TYPE`（提示补充 `receive msg: ExpectedType -> ...`、合并为消息 `enum`、或若无需使用值则改写为 `_`）——严禁在后端将 `PartialTy::Unknown` 静默回退为 `i64`！**

#### 3. 单分支融合 `PROC_RECV_WAIT_TAKE[_OPT]` 与通用多分支 `receive` 的统一抢占与强杀契约
单分支选择性接收（如仅匹配特定 `SchemaTypeId` 或特定 `^ref` 的 `PROC_RECV_WAIT_TAKE` / `PROC_RECV_WAIT_TAKE_OPT`）属于热路径融合优化，但**绝不能绕过调度公平性与强杀响应契约**：
* **游标增量扣费与让出（消除 $O(N^2)$ 重扫）**：融合 helper 从 `cz.save_cursor`（非空时自上次保存的前驱 `cz.save_prev` 续扫，而非每次重置回 `mailbox_tail`！）向链尾扫描。每跳过 **16 条**不匹配消息扣减 `1` Reduction：
  - 若扫至中途 `reds_left <= 0`：立即将当前 `(cursor, prev, skipped_len)` 写回 `ConsumerZone`，并向状态机返回 **`RecvPoll::Yielded`（触发 `StepOutcome::Yielded` 重新排入 `normal_runq` 队尾）**。下一时间片恢复时直接从 `cz.save_prev` 指向的第 `16K + 1` 个节点继续向后扫描，使得在百万积压中定位尾消息的总复杂度严格保持 **$O(N)$**（杜绝 $O(N^2)$ 从头重扫与单核毫秒级卡死）。
* **微秒级强杀中止**：融合扫描循环每跳过 `16` 个节点同步读取一次 `slot.is_force_exiting()`；一旦检测到外部 `exit(pid, 'kill')`，立即中止扫描退回 safepoint 执行确定性退出清理。

## 3. 容错信号语义、故障模型与 Panic 隔离契约

### 3.1 Erlang 四大信号语义真值表

| 入站信号与来源 | 接收方 `trap_exit == false`（普通进程默认） | 接收方 `trap_exit == true`（Supervisor / 守护服务） |
| --- | --- | --- |
| **主动自杀** `process:exit_self(R)` | 立即以原因 `R` 终止自身，向所有 `links` 与 `monitors_in` 广播 `R` | **自杀不受 `trap_exit` 拦截**：同样立即以 `R` 终止自身并向外广播 `R` |
| **外部/关联正常退出** `Exit(from, 'normal')` | **静默忽略**，进程继续正常运行 | 转化为 `Envelope::SysExit(from, 'normal')` 推入统一邮箱尾（豁免上限）并唤醒 |
| **外部/关联异常退出** `Exit(from, R)` (`R != 'normal', 'kill'`) | **立即被关联终止**，并向自身所有 `links` 继续级联广播相同原因 `R` | **安全拦截不死**：若 `from == parent && R == 'shutdown'`（`gen_server`）触发 `terminate`；否则转为 `Info::Exit(from, R)` 入箱 |
| **终极强杀** `process:exit(target, 'kill')` | **不可捕获，强制立即终止**；向自身 `links` 与 `monitors_in` 广播时**原因强制改写为 `'killed'`** | **无视 `trap_exit`，强制立即终止**；向自身 `links` 与 `monitors_in` 广播时**原因同样强制改写为 `'killed'`** |
| **收到强杀波及广播** `Exit(from, 'killed')` | `'killed'` 属于非 `'normal'` 异常，**被关联连带杀死**，继续向下游广播 `'killed'` | **可被安全捕获！** 转化为 `Info::Exit(from, 'killed')` 入箱，阻断爆炸半径并触发监督重启 |

### 3.2 槽位驻留 `ProcessCold`、Safepoint 强杀检测与大扇出广播

1. **槽位等寿命驻留 `ProcessCold`（根除并发收割 UAF）**：`ProcessSlot.cold` 采用按槽位惰性初始化、**与 `ProcessPage` 同生命周期持久复用**策略。一旦某槽位首次触发 `link`/`monitor`/`register`/`pg`/`OwnedResource` 分配了 `ProcessCold`，该堆块指针永久绑定于该槽位；进程收割（`reap`）时**只在持有 `link_lock` 锁内 `mem::take` 清空邻接表并更新 `cold.sealed_gen = even_gen`，绝不 `dealloc` 释放 `ProcessCold` 内存**。任何并发 `link/monitor` 线程解引用 `&ProcessCold` 获取 `link_lock` 在内存安全上 100% 无悬垂风险，且消除了监督树高频生灭下的百万次 `Box` 分配。
2. **Safepoint 归并强杀检测（消除跨核缓存行乒乓）**：`process:exit(target, 'kill')` 对 `target.flags` 执行 `fetch_or(FLAG_EXITING | FLAG_KILLED, AcqRel)`。**Cranelift 生成的计算循环头绝不每次额外 `load` 位于 Line 0 的 `PCB.flags`**，而是仅在寄存器内递减本地 `reds_left`；**唯有当 `reds_left <= 0` 进入 safepoint 慢路径跳板、跨进程原语返回或选择性扫描每满 16 步时**，才读取一次 `PCB.flags & FLAG_EXITING`。强杀响应上界严格控制在 `<= 4000 Reductions`（微秒级），同时保证计算热循环零跨核总线流量。
3. **大扇出分块多核广播**：关联邻居数 $\le 16$ 时当前 Worker 原地循环投递；$> 16$ 时按每批 `256` 个目标切分为 `SignalChunk` 轮转压入各核 `signal_chunks` 队列并行广播。

### 3.3 `gen_server:call` 全生命周期故障闭合与无装箱字级 ABI（闭合盲区 #3）

`gen_server:call(server, req, timeout)` 必须在全路径满足 OTP `monitor + alias` 等价故障契约，并**彻底解除对 `ColdJitProc` 无栈路径的类型限制**：

1. **自调用与二跳互锁即刻短路（根除 `call(self())` 永久死锁）**：
   - 发起入口首先比对 `if server == self_pid`：**不修改 `call_epoch`、不入箱、不装定时器**，立即返回 `Err(CallError::Exit(ExitReason::CallingSelf))`（与 Erlang `{calling_self, ...}` 语义严格对齐）。
   - 入箱后若探测到 `server` 当前自身处于 `CALL_WAITING` 且其等待目标恰好为 `self_pid`（`A <-> B` 直接互调环路），立即跳过同核直通认领与 `384` 次微自旋，避免无谓烧核。
2. **发起前已死（`noproc` 即刻失败）**：`table.resolve(server)` 代次不匹配或 `push_envelope(server.gen, env)` 检测到 `STATE_EXITING | FLAG_EXITING` 时，立即返回 `Err(CallError::Exit(ExitReason::Noproc))`。
3. **同核直通期间服务端崩溃（零锁即刻捕获）**：在 `execute_claimed_target_inline` 同核同步直通执行 `server` 期间，若 `server` 返回 `StepOutcome::Exited { reason }` 且尚未向 `caller` 写入 `CALL_READY`，收割 `server` 后立即清理 `caller.call_epoch` 并向 `caller` 直接返回 `Err(CallError::Exit(reason.broadcast_reason()))`——**常规短平快调用全程 0 `ProcessCold` 锁开销、0 `monitor` 建拆开销**。
4. **转入异步挂起（`CallPoll::Park`）时的惰性隐式 `call_monitor`**：仅当直通与有界微自旋均未拿到回复、调用方即将让出 Worker 进入 `WAITING` 前，运行时在双槽有序锁内原子对 `(caller, server)` 注册一条关联 `reply_token` 的轻量 `call_monitor`：
   - 若锁内发现 `server` 已进入 `EXITING` 或代次已变（闭合“请求刚入箱、`server` 异核瞬间崩溃”窗口），立即放弃挂起并返回 `Err(CallError::Exit(reason))`；
   - 挂起期间若 `server` 退出，`reap` 向 `caller` 投递 `SysDown(call_mref, server, reason)` 唤醒 `caller`；`poll_gen_call` 识别该 `call_mref` 后立即清理 `call_epoch` 与 `recv_wheel`，返回 `Err(CallError::Exit(reason))`（若崩溃前最后时刻已写妥 `CALL_READY`，优先采纳成功回复并吞掉该 `SysDown`）；
   - 正常收到回复或超时返回时，自动执行 `demonitor(call_mref, flush = true)` 摘除监视边并排空并行的残留 `SysDown`。
5. **`gen_server:call` 无装箱字级内部 ABI（100% 解锁无栈 `StacklessProcTable`）**：
   - 首轮代码将 `gen_server:call` 降级为直接返回含 `CallError::Exit(String)` 的宿主 `Value` 调用，导致所有调用方因返回值含 `String` 被迫跌出 `ColdJitProc`。
   - **闭合重构**：编译器将 `gen_server:call` 拆分为**无装箱字级挂起原语 `__cel_proc_call_words`** 与**恢复后冷分支构造**：
     - 跨挂起边界与 `fast_reply` / `GenReply` 通道仅传输扁平 `u64` 字序列：`word[0] = status_tag`（`0 = Ok`, `1 = Timeout`, `2 = ExitAtom(atom_id)`, `3 = ExitDetachedText(raw_arc_str_ptr)`），`word[1..1+K]` 为 `Reply` 的未装箱字（含按 §6.1 规则脱离的容器指针字）；
     - 正常 `Ok(Reply)` 热路径（占 99.99%+）直接在寄存器中解包 `word[1..1+K]`（若有脱离容器字则 $O(1)$ 重导入 `JitContext`），**全程 0 `String` 分配、0 `Value` 装箱**；
     - 仅当 `status_tag >= 2` 进入罕见 `Err(CallError::Exit(_))` 分支时，才在当前活跃 `JitContext` 中将 `atom_id` 或脱离的 `Arc<String>` 物化为 `TextSlot` 字符串句柄构造 `CallError::Exit`。由此，**任何调用 `gen_server:call` 的进程 100% 保持在零纤程无栈快路径上**。
6. **宿主侧调用强制超时**：Rust 宿主侧 `ProcHandle::call` 强制要求传入 `timeout: Duration`，杜绝宿主线程永久阻塞。

### 3.4 Panic 模型、`extern "C"` 零 Unwind 铁律与 Per-Process OOM 熔断

1. **JIT FFI 边界零 Unwind 铁律**：Cranelift JIT 机器码帧不携带 DWARF unwind 表，从 `extern "C"` helper 跨 JIT 帧展开 panic 会直接导致整机 `abort`。因此：
   - 所有 `cranelift_jit/host_call.rs` 与 `proc_stackless.rs` 内的 `extern "C"` helper **严禁向外层 unwind**：纯数据快路径只使用无 panic 原子/指针/切片 `get` 操作；可能触发用户回调或复杂解码的慢路径最外层必须包裹 `std::panic::catch_unwind`，捕获后写入 `pending_fault = ExitReason::Panic(msg)` 并触发 `force_safepoint` 使 JIT 机器码正常 `ret` 退回调度器。
   - Worker 主循环在 `step_fn` 外层保留顶层 `catch_unwind` 双重兜底，任何异常均收敛为当前故障进程自身的 `StepOutcome::Exited`，走标准 `reap` 广播，**绝不波及同核其他百万存活进程**。
2. **单进程内存越界（Per-Process OOM）局部熔断**：每个进程统计自身可变堆配额（超出 `max_process_heap_bytes` 时返回分配失败并触发该进程 `ExitReason::HeapLimitExceeded` 独立退出回收），防止单进程失控耗尽整机内存。

## 4. 核心数据结构、字节级精确布局与写实内存模型

### 4.1 核心数据结构选型总览

| 模块层级 | 核心数据结构 | 关键空间指标（`rustc` 静态断言验证） | 并发原语与时间复杂度 |
| --- | --- | --- | --- |
| **1. 全局进程表** | 二级惰性分页 `ProcessTable`（$\ge 8$ 页自动 `2 MiB` THP 大页对齐） | 顶层 `16,384 × 8B = 128 KiB`（支持 1,677 万槽）；百万进程仅占 ~160 个 2MiB TLB 项 | 读路径两次 `Acquire` 解引用 $O(1)$，百万规模近零 TLB Miss |
| **2. 进程控制块 (PCB)** | 冷热缓存行物理分离 `ProcessSlot`（含 64-bit `wait_deadline_us` 与 `inline_frame: [u64; 16]`） | **严格 320 Bytes/Slot**（5 个整缓存行，零填充浪费，16 字完整内联帧全归用户状态） | Line 0 跨核原子区；Line 1..4 仅持有 `FLAG_SCHEDULED` 的执行核独占读写 |
| **3. 统一邮箱节点** | PCB 内嵌哨兵 Vyukov MPSC 单链表 + **80B `MsgNode`（含 `target_gen`）** | 空闲邮箱 **0 堆节点**；`MsgNode` = `8B next + 4B target_gen + 4B byte_len_kib + 64B Envelope` | 入箱 1 次 `AtomicPtr::swap` $O(1)$；尾摘除零自旋零墓碑；消费侧末跳验代 |
| **4. 消息信封** | 8 字节对齐紧凑结构 `Envelope`（`#[repr(C, align(8))]`，含 32-bit `SchemaTypeId`） | 固定 **64 Bytes**（40B 标量内联 / 脱离持久化容器句柄字内联 / 大对象堆盒指针） | $\le 40\text{ B}$ 标量与单字脱离容器（`String`/`Binary`/`Vec`/`Map`）**0 额外信封堆分配** |
| **5. 驻留生命周期块** | 按槽惰性初始化、**永不释放的 `ProcessCold`** + `AtomicU8` 局部锁 | 不用时 `null`（0B）；首次建边分配后随槽持久复用（`~128 B`），$\le 2$ 条边零二次分配 | 双槽下标有序锁 + 锁内重验双端 `generation`，**0 UAF、0 全局争用** |
| **6. 双分层时间轮** | 两套单态化 `HierarchicalWheel<T>`（24B 头 + `MaybeUninit<T>` + 256 槽 `NodeSlab`） | `recv_wheel` **32B/节点**；`biz_wheel` **96B/节点**；`TimerRef` 30-bit 奇代次恒非零 | 6×64 位图 $O(1)$ 插入、原地改期；`RecvWait` 自失效兜底 + 完整 `TimerHandle` 取消 |
| **7. 调度、注册表与 `pg`** | `Worker<u32>` 双队列 + `AtomPidTable` + `ArcSwap<Vec<Pid>>` 批量共享广播 | 队列元素 **4 Bytes**；`HIGH_RUNQ_BURST_LIMIT = 8` | `whereis` 单次原子读；`pg` 多播对 CoW 载荷单次批量加引用计数 `fetch_add(N)` |

### 4.2 `64-bit Pid` 与 `64-bit TimerRef` 位域编码（零回绕、零碰撞）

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

* **`Pid` 28-bit 奇偶代次 + 256 槽 FIFO 隔离环**：`ProcessSlot.generation` 存活期为非零奇数，收割完成递增为偶数（单槽 **1.34 亿**次存活周期）；每个 Worker 本地空闲槽缓存采用 **256 槽 FIFO 环形隔离队列**，杜绝 LIFO 热槽快速回绕。
* **`TimerRef` 30-bit 奇代次无碰撞编码（修复 `raw == 0` 篡改 Bug）**：
  - `ProcessConfig.workers` 上限为 `1,024`（`10 bits`），单核 `biz_wheel` 槽上限为 `16,777,216`（`24 bits`，单核可挂 1,677 万业务定时器）。
  - `biz_wheel` 底层 `NodeSlab` 的槽代次从 `1` 起步，每次释放复用递增 `wrapping_add(2)`（恒为奇数 `odd_generation`，最低位 `bit 24` **永远为 `1`**）。
  - 因此对任意合法三元组（包括 `worker = 0, odd_gen = 1, wheel_slot = 0`），编码后的 64 位整数**在数学上恒非零**，可直接构造 `NonZeroU64` 而无需任何 `if raw == 0` 特判篡改，同时将单槽防 ABA 周期从 20 位（100 万次）提升 512 倍至 **5.36 亿次（$2^{29}$ 个奇周期）**。
* **按需小页起步 + 大规模 `2 MiB` THP 大页自适应**：活跃页 `< 8` 页时按单页 `1,024 × 320B = 320 KiB` 惰性分配；越过 `8` 页后按连续 `2 MiB` 对齐块批量分配并在 Linux 下标记 `madvise(MADV_HUGEPAGE)`，将 100 万进程 `320 MiB` PCB 压缩至 **160 个 2MiB 大页 TLB 项**。

### 4.3 `ProcessSlot`（严格 320 Bytes：原生内嵌 64-bit 截止期 + 完整 16 字内联帧）

通过将原本每槽重复存储的 8 字节 `resume_fn` 函数指针收敛至 `(code_epoch: u32, resume_state: u32)` 索引全局无锁 `CodeRegistry` 分发表，Cache Line 1 的 `ConsumerZone` 在**不增加哪怕 1 字节 PCB 体积**的前提下，原生容纳了 **64-bit 单调微秒截止期 `wait_deadline_us: u64`**，并将 Cache Line 2..3 的 **全部 16 个 `u64` 字（128B）100% 留给用户挂起帧**：

```rust
#[repr(C)]
pub struct MsgHeader {
    pub next: AtomicPtr<MsgHeader>,
}

/// 80-byte heap mailbox node (`align(8)`): carries `target_gen` for final-action generation
/// verification on dequeue and `byte_len_kib` for byte-level backpressure accounting.
#[repr(C, align(8))]
pub struct MsgNode {
    pub header: MsgHeader,          // 8B (0..8): intrusive MPSC link
    pub target_gen: u32,            // 4B (8..12): destination Pid 28-bit odd generation
    pub byte_len_kib: u32,          // 4B (12..16): 0 for <=64B inline, ceil(bytes/1024) for large payloads
    pub env: MaybeUninit<Envelope>, // 64B (16..80): compact message envelope (carries SchemaTypeId)
}
const _: () = assert!(std::mem::size_of::<MsgNode>() == 80 && std::mem::align_of::<MsgNode>() == 8);

#[repr(C)]
#[derive(Copy, Clone)]
pub struct RecvMark {
    pub ref_id: u64,
    /// 8-byte aligned MsgHeader pointer; low 2 bits pack ring cursor / active validity bit.
    pub tagged_prev_node: usize,
}

#[repr(C)]
pub struct ConsumerZone {
    pub mailbox_tail: *mut MsgHeader, // 8B (0..8): current queue front / sentinel
    pub save_cursor: *mut MsgHeader,  // 8B (8..16): selective receive resumption cursor
    pub save_prev: *mut MsgHeader,    // 8B (16..24): predecessor of save_cursor for O(1) splice & yield resume
    pub wait_timer_handle: u64,       // 8B (24..32): FULL 64-bit TimerHandle [wheel_gen:32 | wheel_slot:32] (0 = none)
    pub wait_deadline_us: u64,        // 8B (32..40): 64-bit monotonic deadline (us since RuntimeEpoch + 1; 0 = infinity)
    pub timer_epoch: u32,             // 4B (40..44): monotonic per-slot wakeup & spawn epoch (never reset to 0)
    pub resume_state: u32,            // 4B (44..48): [entry_id: 12b | site_idx: 20b] -> indexes step table & StaticDropMap
    pub code_epoch: u32,              // 4B (48..52): pinned CodeImage epoch in CodeRegistry
    pub wait_timer_worker: u16,       // 2B (52..54): owner worker index of wait_timer_handle
    pub frame_mode: u8,               // 1B (54..55): 0=Inline128B, 1=HotRunnerLeased, 2=SpillChainAllocated
    pub inline_live_len: u8,          // 1B (55..56): count of live words in inline_frame (0..=16)
}
const _: () = assert!(std::mem::size_of::<ConsumerZone>() == 56 && std::mem::align_of::<ConsumerZone>() == 8);

#[repr(C)]
pub struct FrameZone {
    pub inline_frame: [u64; 16],      // 128B (128..256, Lines 2..3): ALL 16 words dedicated to unboxed/detached locals!
    pub spill_frame_ptr: *mut u64,    // 8B   (256..264, Line 4): reusable overflow & multi-frame continuation buffer
    pub spill_frame_cap: u16,         // 2B   (264..266): allocated u64 capacity of spill_frame_ptr
    pub spill_frame_len: u16,         // 2B   (266..268): active live u64 words in spill_frame_ptr
    pub save_skipped_len: u32,        // 4B   (268..272): skipped message count at save_cursor
    pub reductions_total: AtomicU64,  // 8B   (272..280): lock-free cumulative reduction telemetry
    pub max_mailbox_len: AtomicU32,   // 4B   (280..284): optional hard user-msg cap (system signals exempt)
    pub approx_qbytes_kib: AtomicU32, // 4B   (284..288): touched ONLY when msg >= 1 KiB (<=64B msgs touch Line 0 only!)
    pub recv_marks: [RecvMark; 2],    // 32B  (288..320): 2-slot ^ref bookmark ring
}
const _: () = assert!(std::mem::size_of::<FrameZone>() == 192);

#[repr(C, align(64))]
pub struct ProcessSlot {
    // === Cache Line 0 (Bytes 0..64): Cross-Core Shared Atomic Zone ===
    pub generation: AtomicU32,              // 4B (0..4): low 28b; odd = live, even = free
    pub flags: AtomicU32,                   // 4B (4..8): State[2:0] | TRAP_EXIT | KILLED | EXITING | SYS_PRIO | SCHEDULED | NOTIFIED | TIMEOUT_FIRED | STUB_LINKED | GEN_SERVER
    pub mailbox_head: AtomicPtr<MsgHeader>, // 8B (8..16): MPSC producer swap tail
    pub mailbox_stub: MsgHeader,            // 8B (16..24): embedded Vyukov sentinel
    pub approx_qlen: AtomicU32,             // 4B (24..28): approximate message count
    pub home_worker: AtomicU16,             // 2B (28..30): last executing worker (cache, timer & I/O affinity)
    pub sched_hops: AtomicU8,               // 1B (30..31): consecutive next_slot handoff count
    pub fast_reply_meta: AtomicU8,          // 1B (31..32): fast reply word count & detached-carrier bitmask (bits 0..2)
    pub call_epoch: AtomicU64,              // 8B (32..40): [caller_gen:28 | local_seq:34 | state:2] (anti-ABA!)
    pub fast_reply: UnsafeCell<[u64; 3]>,   // 24B (40..64): <=3 words unboxed/detached fast sync-reply slot

    // === Cache Line 1 (Bytes 64..128): Consumer-Exclusive Cursors (56B) + Persistent Cold Ptr (8B) ===
    pub consumer: UnsafeCell<ConsumerZone>, // 56B (64..120)
    pub cold: AtomicPtr<ProcessCold>,       // 8B  (120..128): lazy per-slot persistent block (NEVER freed on reap)

    // === Cache Lines 2, 3 & 4 (Bytes 128..320): 128B Inline Frame + 64B Spill/Telemetry/Marks ===
    pub frame: UnsafeCell<FrameZone>,       // 192B (128..320)
}
const _: () = assert!(std::mem::size_of::<ProcessSlot>() == 320);
```

### 4.4 写实四档物理内存预算、进程堆归属记账与迭代式析构

#### 1. 百万驻留进程写实四档物理内存预算表

系统按以下四档建立硬预算，并**强制以 Tier D（携带 `String`/`Vec`/`Map` 业务状态且执行 `gen_server:call` 的有状态 `gen_server`）作为核心统一验收门禁**：

| 预算档位 | 进程负载画像 | 单进程物理内存构成 | 单进程预算 | 100 万进程总 RSS 门禁 |
| --- | --- | --- | ---: | ---: |
| **Tier A（纯空闲 / `hibernate`）** | 无关联边、空邮箱、挂起于 `receive ... after 60000` | `320B PCB`（内联 $\le 16$ 字状态 + 内嵌哨兵）+ `32B recv_wheel` + 页表均摊 `~5B` | **~357 B** | **$\le$ 360 MiB** |
| **Tier B（监督树 Linked 常驻）** | 挂载父 Supervisor `spawn_link`（含 1~2 条 `link/monitor` 边）+ `after 60000` | `Tier A (357B)` + 槽位持久驻留 `ProcessCold (~128B)` | **~485 B** | **$\le$ 480 MiB** |
| **Tier C（Linked + 1 条在途积压）** | 监督树常驻进程 + 邮箱内 1 条未消费内联业务消息 | `Tier B (485B)` + 池化 `80B MsgNode` | **~565 B** | **$\le$ 560 MiB** |
| **Tier D（有状态 `.cer gen_server` 生产态）** | Linked `gen_server` + 含 `String`/`Vec`/`Map` 的业务 `State`（脱离存于 `inline_frame`）+ 1% 热执行器租约 | `Tier B (485B)` + 脱离容器底层堆对象均摊 (`~180-380B`) + 每核固定 `ProcJitRunner` 池均摊 (`~8B`) | **680 ~ 920 B** | **$\le$ 1,024 MiB (1.0 GiB)** |

#### 2. 跨进程所有权移交、`pg` 批量引用计数与确定性退出清理

* **单点发送零原子移交**：当编译器所有权分析确认发送方在 `target ! msg` 后不再使用 `msg`（Move 语义）时，直接将脱离后的持久化容器单字句柄移交进 `Envelope`（引用计数不变，**0 原子 RMW、0 内存深拷贝**）；若发送方后续仍读取 `msg`，则按 CoW 共享语义对顶层 `Arc` 递增 1 次引用计数。
* **`pg` 多播批量引用计数**：向 $N$ 个成员广播同一托管载荷时，先对底层 `Arc` 执行**单次 `fetch_add(N, Relaxed)` 批量预增引用计数**，再构造 $N$ 个信封入箱，彻底消除 $N$ 核争抢同一条引用计数缓存行。
* **进程退出四步确定性释放（0 泄漏铁律）**：进程进入 `STATE_EXITING` 收割时依次执行：
  1. 按 `(code_epoch, resume_state)` 查静态 `StaticDropMap`，精确释放 `inline_frame` 与 `spill_frame`（含多帧调用延续链）中所有存活的脱离容器字（若当前仍持有热 `ProcJitRunner` 租约，则直接清空并归还该 Runner）；
  2. 若 `fast_reply` 处于未取走的 `CALL_READY` 且 `fast_reply_meta` 标记含有脱离容器字，按位掩码调用对应脱离析构器；
  3. 封死邮箱并排空析构所有未消费 `MsgNode` 内的 `Envelope`；
  4. 清理 `ProcessCold` 中的邻接边、`ProcessDict` 与 `owned_resources`（自动关闭所属 Socket / 定时器），并将 `spill_frame_ptr` 归还 Worker TLS 缓冲池。

#### 3. 迭代式析构（Iterative Drop Worklist）与大容器后台卸载

1. **显式工作栈迭代析构**：`Value::drop` 与脱离容器（`DetachedVec` / `DetachedMap` / `HeapCell`）销毁严禁沿子元素做 C 栈递归；遇到嵌套容器子句柄一律推入线程局部 `TLS_DROP_WORKLIST` 循环弹出释放，即便析构百万层退化链表也仅占常数级 C 栈。
2. **规模阈值后台分批卸载**：单次迭代释放累计元素数 `> 256` 时，Worker 立即将剩余 `Worklist` 指针包 $O(1)$ 移交独立低优后台回收线程分批销毁，确保调度核尾延迟不受大对象销毁干扰。

## 5. 六大跨核并发协议闭合规则与无锁不变量清单

### 5.1 协议一：末跳代次校验（Final-Action Generation Check）与驻留 `ProcessCold` 协议

1. **消息投递末跳验代**：
   - 发送方从 `target: Pid` 提取 `(slot_idx, target_gen)`，先预检 `slot.generation.load(Acquire) == target_gen` 且 `!FLAG_EXITING`；
   - 将 `target_gen` 写入 `MsgNode.target_gen` 后执行 `prev = mailbox_head.swap(node, AcqRel)` 入链；
   - **消费侧闭合兜底**：消费者在 `pop_front_envelope` 或选择性扫描读取任何节点时，必须核对 **`node.target_gen == live_gen`**；失配节点（源于旧进程收割与新进程复用之间的极窄在途窗口）当场 `drop(env)`、扣回 `approx_qlen / approx_qbytes_kib` 并回收 `MsgNode`，静默跳过。
2. **`link` / `monitor` 双槽有序锁内二次验代**：
   - 按 `min(idx_a, idx_b) -> max(idx_a, idx_b)` 顺序获取双端持久驻留 `ProcessCold.link_lock`；
   - 持锁核对双端 `slot.generation == expected_gen` 且均未置 `STATE_EXITING | FLAG_EXITING`。因 `reap` 封存邻接表同样获取该锁，建边与死亡广播满足严格全序互斥，100% 不漏发 `EXIT` 或 `DOWN('noproc')`。

### 5.2 协议二：零自旋、零墓碑的 Vyukov MPSC 尾节点选择性摘除协议（闭合盲区 #4）

在选择性接收中，当消费者匹配（或因跨代陈旧需丢弃）位于 `prev != cz.mailbox_tail` 的节点 `cand`，但观察到 `(*cand).next.load(Acquire) == null` 时，**存在两种截然不同的物理场景**：① 并发生产者刚执行完 `mailbox_head.swap(new_node)` 尚未执行 `(*cand).next.store(new_node)`；② **根本没有任何并发生产者，`cand` 本身就是当前链表的真实尾节点**！

首轮代码未区分场景 ① 与“队首恰好是 `&mailbox_stub`（故 `FLAG_STUB_LINKED != 0`）的场景 ②”，导致每次选择性消费尾消息都白转 128 次 `PAUSE` 并泄漏一个 80B 墓碑节点。本规范强制采用以下**三分支精确闭合状态机**：

```text
输入: 消费者独占持有 FLAG_SCHEDULED，待摘除节点 cand (prev != cz.mailbox_tail)，且 (*cand).next == null
步骤 1: 读取当前队尾快照 head_now = self.mailbox_head.load(Ordering::Acquire)

分支 A [head_now != cand —— 确有并发生产者正处于 swap 与 next.store 之间]:
  - 生产者已完成 swap，纳秒级内必写入 (*cand).next；
  - 执行有界自旋等待 next = (*cand).next != null，随后标准中间摘除:
    (*prev).next.store(next, Relaxed)，修正 recv_marks/save_prev，当场回收 cand (0 墓碑)。

分支 B [head_now == cand 且 (flags & FLAG_STUB_LINKED) == 0 —— cand 是真实尾节点且哨兵空闲]:
  - 置 (*stub).next = null，置 FLAG_STUB_LINKED；
  - 执行 old = self.mailbox_head.swap(stub, Ordering::AcqRel):
    * 若 old == cand (无并发插队): (*prev).next.store(stub, Release)，当场回收 cand (0 自旋、0 墓碑)!
    * 若 old != cand (最后纳秒有新生产者插队): (*old).next.store(stub, Release)，
      此时该生产者必正往 (*cand).next 写指针 -> 转入分支 A 等待 (*cand).next != null 后标准摘除 cand!

分支 C [head_now == cand 且 (flags & FLAG_STUB_LINKED) != 0 —— cand 是真实尾节点，而哨兵正占着队首!]:
  - 不变量推导: 因哨兵至多出现 1 次且当前不在链尾 (head_now == cand != stub)，同时 prev != mailbox_tail，
    故 cz.mailbox_tail 必然等于 &mailbox_stub，且 first_real = (*stub).next 必然非空!
  - 第一步 (队首退役哨兵): 令 cz.mailbox_tail = first_real，将所有指向 &mailbox_stub 的
    save_prev / recv_marks 同步推进至 first_real，清除 FLAG_STUB_LINKED——此时 &mailbox_stub 恢复完全空闲!
  - 第二步 (立即复用哨兵换尾): 直接跳入【分支 B】(若 prev 原本等于 stub 则此时 prev 已变为 first_real != cand；
    若 first_real 恰好就是 cand，则直接按单节点队首出队 swap(stub) 回收 cand)!
```

**协议收益**：在无竞争常态下选择性摘除尾消息**全程 0 次自旋等待、0 个墓碑节点残留、0 次额外堆分配**；在极窄并发插队窗口下严格闭合 Vyukov 链接顺序，绝不丢失后续生产者节点。

### 5.3 协议三：邮箱「空扫描 → 判通知位 → 装定时器 → CAS 挂起」线性化协议

围绕 `FLAG_SCHEDULED`（执行核独占令牌）与 `FLAG_NOTIFIED`（生产者唤醒屏障）严格按以下顺序协同：

```text
生产者 (Producer: push + notify_slot)              消费者 (Consumer Worker: scan -> timer -> park)
------------------------------------------------   ----------------------------------------------------------
P1. prev = mailbox_head.swap(node, AcqRel)         C1. RUNNING 态下(持有 FLAG_SCHEDULED, 清零 FLAG_NOTIFIED)
P2. (*prev).next.store(node, Release)                  扫描邮箱至末尾看到 (*tail).next == null (无匹配消息)
P3. loop CAS(slot.flags):                          C2. 快速预检: 若 flags 含 FLAG_NOTIFIED | FLAG_EXITING
    - 若 state == WAITING 且 !SCHEDULED:               或 call_epoch == CALL_READY -> 不装定时器，直接清除
      CAS -> RUNNABLE | SCHEDULED | NOTIFIED           FLAG_NOTIFIED 重新排入本地 runq 重扫!
      成功后唯一认领入队权，推入 runq 并唤醒核      C3. 若 timeout 为有限正值: 基于 wait_deadline_us 计算剩余时长，
    - 否则 (目标正处于 RUNNING 或 RUNNABLE):           在当前核 recv_wheel 原地改期或插入(含同核直通 TLS 借用路径)，
      CAS -> cur | FLAG_NOTIFIED (打上通知屏障)        写 wait_timer_handle = full_64b_handle, epoch = E
                                                   C4. 原子提交挂起 CAS(slot.flags):
                                                       - 若观察到 FLAG_NOTIFIED | FLAG_EXITING | CALL_READY:
                                                         CAS 清除 FLAG_NOTIFIED 保持 RUNNABLE | SCHEDULED，
                                                         直接推回本地 runq 重扫(保留 wait_timer_handle 供下次改期)
                                                       - 仅当确认无 NOTIFIED 时:
                                                         CAS(RUNNING | SCHEDULED -> WAITING) 原子释放独占令牌!
```

### 5.4 协议四：时间轮自失效兜底与完整 64-bit `TimerHandle` 异核取消协议

1. **`RecvWait` 节点自失效兜底**：`WheelNode<RecvWait>` 固定 **32 Bytes**（24B 头 + 8B `RecvWait { slot: u32, epoch: u32 }`）。`ConsumerZone.timer_epoch` 每次唤醒与每次 `spawn` 递增 `+1` 永不归零。到期弹出时先 `CAS(WAITING & !SCHEDULED -> RUNNABLE | SCHEDULED | TIMEOUT_FIRED)`，再核对 `cz.timer_epoch == item.epoch`；失配则撤销 `TIMEOUT_FIRED` 归还 `WAITING`。
2. **完整 64-bit `TimerHandle` 异核回收**：`ConsumerZone.wait_timer_handle` 保存完整 `[wheel_gen: 32b | wheel_slot: 32b]`（`NodeSlab` 保证活跃 `wheel_gen != 0`），异核迁移或退出释放时向 `workers[wait_timer_worker].remote_cancels` 推入完整 64 位 `TimerHandle`，原核调用 `recv_wheel.remove(full_handle)` 代次匹配方可摘除，**100% 杜绝裸槽号 ABA 误删**。

### 5.5 协议五：`call_epoch` 嵌入 `caller_gen` 的四态直通回复防 ABA 协议

* `PCB.call_epoch` 编码为：`[caller_gen: 28b | local_seq: 34b | state: 2b]`（高 62 位作为 `reply_token`）。
* **快路径（$\le 3$ 个 `u64` 字，含标量或脱离后的持久化容器字！）**：`reply_to` 对 `caller_slot.call_epoch` 执行单次 `CAS((reply_token << 2) | CALL_WAITING -> (reply_token << 2) | CALL_WRITING)`，写入 `fast_reply[0..K]` 与 `fast_reply_meta`（编码字数及哪些槽位是脱离容器句柄以便调用方已死时安全析构），最后 `Release` 置 `CALL_READY` 并唤醒调用方。若期间调用方已超时或被强杀收割，或槽位已被新代次进程复用，`CAS` 100% 失败，发送方原地销毁回复值，零跨代污染。
* **超宽载荷（`> 3` 个 `u64` 字）邮箱回退路径**：封装 `Envelope::GenReply`（同时携带 `target_gen = caller_gen` 与 `reply_token`）入箱；调用方双重校验代次与 `reply_token`。

### 5.6 协议六：系统信号豁免邮箱上限、因果保序与条数+字节双维背压

1. **系统信号豁免与因果保序**：`max_mailbox_len` 容量拦截仅作用于用户态业务信封；系统信号（`SysExit / SysDown / SysControl`）无条件追加进同一条 MPSC 邮箱链尾，既保证过载下死亡通知必达，又严格保留“A 死前发出的业务消息先于 A 的 `EXIT/DOWN` 到达”的点对点因果序。
2. **双维自适应背压**：$\le 64\text{ B}$ 消息仅递增 Line 0 `approx_qlen`；$\ge 1\text{ KiB}$ 消息同步累加 `approx_qbytes_kib`，发送方扣费 `cost = (1 + (qlen >> 6) + (qbytes_kib >> 6)).min(64)`。

### 5.7 核心无锁协议不变量清单（Loom 与确定性压力测试强制覆盖项）

| 编号 | 协议域 | 必须恒成立的系统不变量（Invariant） |
| --- | --- | --- |
| **INV-1** | **Vyukov 哨兵零墓碑归位** | `mailbox_stub` 至多在链中出现 1 次（`FLAG_STUB_LINKED`）；尾摘除遇队首占哨兵时必先从队首退役 `stub` 再换入链尾，`&mailbox_stub` 绝不入节点池，且常规尾摘除零墓碑泄漏。 |
| **INV-2** | **游标与双槽书签防悬垂** | 任何堆 `MsgNode` 或队首 `mailbox_stub` 退役前，凡 `save_prev`、`save_cursor` 或 `recv_marks[i]` 指向该节点者，必须原子修正为有效前驱或新 `mailbox_tail`。 |
| **INV-3** | **挂起唤醒零丢失** | 不存在“消息已入链且消费者未消费，同时目标最终停留在 `STATE_WAITING` 且不在任何 `runq` 中”的可达状态。 |
| **INV-4** | **末跳代次隔离** | 任何 `node.target_gen != slot.generation` 的信封或 `reply_token.caller_gen != slot.generation` 的直通回复绝不被新进程用户代码观测到。 |
| **INV-5** | **驻留冷块零 UAF** | `ProcessSlot.cold` 一旦非空即在 `ProcessRuntime` 全寿命期有效；双向建边与收割清空在双槽有序 `link_lock` 下严格串行化。 |
| **INV-6** | **时间轮零误删与句柄非零** | `recv_wheel` 异核取消必传完整 64-bit `TimerHandle`；`BizTimer` `TimerRef` 的 30-bit 奇代次恒为奇数，任意合法句柄 `raw != 0`。 |
| **INV-7** | **单令牌调度互斥** | 任意时刻一个 `slot_index` 在全机所有 `runq` / `next_slot` 与正在执行核（含同核直通认领）中的总出现次数 $\le 1$（由 `FLAG_SCHEDULED` `0 -> 1` 唯一授权）。 |
| **INV-8** | **`call` 活性与自调保护** | `call(self())` 必同步返回 `CallingSelf`；对任意超时的外部 `gen_server:call`，若服务端回复前终止，调用方必在有限步内收到 `Err(CallError::Exit(_))` 并释放 `call_monitor`。 |
| **INV-9** | **脱离容器零悬垂零泄漏** | 挂起态 `inline_frame` / `spill_frame` 中绝不存放指向 `ProcJitRunner` 瞬态表（`JitContext`）的裸下标；所有跨挂起存活的动态容器必转换为 `Send + 'static` 脱离句柄字且 1:1 登记于 `StaticDropMap`。 |

## 6. 全类型零纤程 Cranelift 状态机、容器脱离 ABI 与分片 I/O 边界

### 6.1 `JitContext` 容器脱离/重导入（Detach / Re-import）ABI 与 100% 零纤程统一执行引擎（闭合盲区 #2）

#### 1. 为什么不能直接把 Cranelift 寄存器字拷入 `PCB.inline_frame`？
在 `cranelift_jit` 执行期间，为实现极致算术与容器内联吞吐，运行期上下文 `JitContext`（由每个 Worker 复用的 `ProcJitRunner` 持有）对复合类型采用**线程局部瞬态 Arena 下标（`u64` handle）**表示：
* `String`（`text.rs`）：最高位 `CONST_TEXT_TAG (1 << 63)` 置位时索引全局只读常量表 `const_texts`；最高位为 `0` 时索引 `JitContext::texts: Vec<TextSlot>`（`Owned(String) | Shared(Arc<String>)`）。
* `Binary`（`binary.rs`）：索引 `JitContext::binaries: Vec<CowBinary>`（`Inline` / `Shared` / `PinnedSlice` / `External` / `ArcSlice`）。
* `Vec<T>`（`vec.rs`）：索引 `JitContext::vecs: Vec<JitVec>`（内部 `ArenaVec<u64>` 的元素若为复合类型，元素自身也是 `JitContext` 下标！）。
* `Map<K, V>`（`map.rs`）：索引 `JitContext::maps: Vec<JitMap>`（字符串键另关联 `JitContext::map_strings`）。
* `Heap<T>` / `Owned<T>`：索引 `JitContext::heap_cells` / `host_cells`。

一旦进程在挂起点归还 `ProcJitRunner` 给同核下一个进程复用，`JitContext` 的瞬态表即被清空重置——若不将活跃下标脱离（Detach）为自包含堆句柄，唤醒后下标就会失效串槽；反之，若一遇容器就放弃无栈快路径回退到 `64` 纤程池或 `ColdParkedVm` 全量 `Value` 装箱，就会制造严重的一致性悬崖。

#### 2. 双层持久化检查点编码与容器 Detach / Re-import 精确协议
在任意编译期已知的挂起/让出恢复点 `site_idx`（含 `receive`、`gen_server:call`、`timer:sleep` 与 `reds_left <= 0` 循环头 safepoint），编译器静态已知唯一活跃寄存器集合 `site.ckpt_regs` 及其精确 `ValueShape`。运行时按槽类型执行零装箱双层持久化：

| 槽位 `ValueShape` 类别 | `JitContext` 运行态 `u64` 表示 | 挂起脱离（Detach）写入 `inline_frame` / `spill_frame` 的 `1 × u64` 持久字 | 唤醒重导入（Re-import）回 `JitContext` 行为 | `StaticDropMap` 退出析构函数 |
| --- | --- | --- | --- | --- |
| **Tier 0：纯标量与常量文本**（`i64/u64/f64/bool/char/Atom/Pid/Ref` 及带 `CONST_TEXT_TAG` 的 `String`） | 裸 64 位值或 `CONST_TEXT_TAG \| idx` | **原样直存 `u64`（0 堆操作、0 原子操作）** | **原样载入寄存器（0 开销）** | 无（跳过；`String` 槽若检测到 `bit 63 == 1` 直接跳过） |
| **动态 `String`**（`bit 63 == 0`） | `JitContext::texts[idx]` | `Owned(s)` 封装为单实例 `Arc<String>`（或复用已有 `Shared(arc)`），存 `Arc::into_raw(arc) as u64`（8 字节对齐，最高位必为 `0`） | `arc = Arc::from_raw(ptr)`：**若 `Arc::strong_count(&arc) == 1`，原地 `Arc::try_unwrap` 还原为 `TextSlot::Owned(String)`**（后续追加保持 $O(1)$ 原地扩容零虚假 CoW！）；否则存 `Shared(arc)` | `drop_detached_text(word)`：若 `word != 0 && (word >> 63) == 0`，执行 `drop(Arc::<String>::from_raw)` |
| **`Binary`** | `JitContext::binaries[idx]` | `len <= 7` 直接打包进单字 `(INLINE_BIN_TAG << 60) \| (len << 56) \| bytes[0..7]`（**0 堆分配**）；`len > 7` 统一转为 `SharedBytes`（`PinnedSlice` 在脱离时提升为独立 `SharedBytes`，严禁借用瞬态缓冲跨挂起），存 `DetachedBinary::into_raw as u64` | 内联标记字直接还原 `CowBinary::Inline`；指针字 $O(1)$ 还原 `CowBinary::Shared` / `External` | `drop_detached_binary(word)`：若非内联标记字，释放 `DetachedBinary` 引用计数 |
| **`Vec<T>`** | `JitContext::vecs[idx]` | 若元素类型 `T` 含嵌套容器（`elem_carrier_mask != 0`），先确保独占或克隆顶层 `ArenaVec<u64>` 并对各元素递归执行原地 `detach_word`；随后将 `DetachedVec` 头转为单字裸指针 `u64` | `Arc::from_raw`：若唯一持有则原地还原 `VecStorage::Owned` 并按需惰性/批量重导入元素（标量 `Vec<i64>` / `Vec<Pid>` 元素重导入为 **$O(1)$ 零遍历**！） | `drop_detached_vec<T_DropPlan>(word)`：推入 `TLS_DROP_WORKLIST` 迭代释放元素与缓冲 |
| **`Map<K, V>`** | `JitContext::maps[idx]` | 将 `OrderedTable` 与关联的字符串键切片打包为自包含 `DetachedMap`（对含容器的 `V` 原地 `detach_word`），存单字裸指针 `u64` | $O(1)$ 移交回 `JitContext::maps`（字符串键表直接挂载，避免逐键重哈希） | `drop_detached_map<K, V>(word)`：迭代释放键值与表头 |
| **`Heap<T>` / `Owned<T>`** | `heap_cells[idx]` / `host_cells[idx]` | 脱离为独立堆盒 `DetachedCell*` 单字指针 | $O(1)$ 重新挂载回 `heap_cells` / `host_cells` | `drop_detached_cell(word)` |

**关键自适应热租约优化（兼顾 100 Actor 极致微基准与 1M Actor 极低内存）**：
* 每个 Worker 维护小容量热执行器租约池（如 `HOT_RUNNER_LEASES_PER_WORKER = 64`，全机 8 核仅 512 个 `ProcJitRunner`，总内存封顶 `< 3 MiB`）：
  - 当同核活跃挂起进程数处于热租约水位内（覆盖 100 Actor 全部进程与 1M 规模下的高频活跃热核）且非 `hibernate` 时，挂起可置 `frame_mode = HotRunnerLeased`，**免去 Detach/Re-import 转换，原位保留 `JitContext` 热表**；
  - 一旦新唤醒进程需要借用 `ProcJitRunner`（LRU 驱逐最老挂起租约）或进程调用 `process:hibernate()`，被驱逐的挂起槽立即按 `(code_epoch, resume_state)` 查脱离表执行一次 `detach_runner_to_pcb` 写入 `PCB.inline_frame[0..16]` / `spill_frame_ptr`（切换为 `frame_mode = Inline128B / SpillChainAllocated`），并将腾出的 `ProcJitRunner` 移交给当前运行进程！
  - 若进程在挂起期间收到 `'kill'` 被收割：处于 `HotRunnerLeased` 时直接清空归还 Runner；处于 `Inline128B / SpillChainAllocated` 时由 `StaticDropMap` 逐槽调用上表析构器——**全生命周期 0 内存泄漏、0 `64` 纤程池上限、0 `Value` 装箱悬崖**。

#### 3. 跨子函数调用的多帧无栈延续链（彻底废除 Actor `ProcFiberPool`）
当顶层进程函数 `loop()` 调用辅助函数 `helper_a() -> helper_b()`，且 `helper_b()` 内部包含 `receive` / `gen_server:call` / `timer:sleep` 时：
* 短小辅助函数优先由 `proc_lower` 内联折叠进单张状态表；
* 递归或跨模块深层可挂起函数采用**无栈多帧 Spill 延续链（Stackless Continuation Chain）**：当被调函数返回 `Park / Yield` 时，将其自身脱离后的帧字追加至当前进程 `PCB.spill_frame_ptr` 栈尾，并在帧头写入 1 个元数据字 `[caller_entry_id: 12b | caller_site_idx: 20b | frame_word_len: 16b | flags: 16b]`。唤醒时从栈顶帧直接恢复最内层函数，返回后再逐层弹出外层帧；中途被 `'kill'` 强杀时，`StaticDropMap` 沿 `spill_frame_ptr` 帧头链表从栈顶向栈底完整析构每一层存活的脱离容器字。由此，**Actor 运行时彻底实现 100% 零有栈纤程**。

#### 4. 按变体解耦的字级 `spawn`（`VariantSpawnPlan`，消除全局闭包枚举传染）
* 废除对全局合成枚举 `RUN_SPAWNED_ENTRY` 整体做 `is_self_contained_flat_shape` 一票否决的机制。
* 编译器为每一个 `spawn` 闭包点 `V` 独立生成 `VariantSpawnPlan { variant_tag: u32, word_len: u16, carrier_ops: &'static [(u16, CarrierKind)] }`：
  - 父进程执行 `spawn` 时，仅对当前变体 `V` 捕获的 `K` 个变量执行字级编码（纯标量直传裸 `u64`，被 Move 捕获的 `String`/`Vec`/`Map`/`Binary` 直接 `detach_word` 零拷贝移交 `1` 个 `u64` 指针字），写入新进程 `PCB.inline_frame[0..1+K]`（`word[0] = variant_tag`）；
  - 若新进程尚未被调度即被外部 `'kill'` 强杀，初始入口 `resume_state = ENTRY_INIT(variant_tag)` 对应的 `StaticDropMap` 切片直接按 `carrier_ops` 释放已移交的捕获容器；一旦开始执行则 $O(1)$ 重导入新进程的 `ProcJitRunner`。**程序中任何捕获复杂对象的 `spawn` 绝不拖慢其他任何 `spawn` 点**。

### 6.2 `4000 Reductions` 公平调度、回退协议与 `high_runq` 防饿死契约

1. **`next_slot` 同核热传递与满位回退**：进程 A 唤醒同核空闲进程 B 时，仅当 `!high_prio && reds_left > 64 && B.sched_hops < 2 && worker.next_slot.is_none()` 时放入 `next_slot` 并递增 `B.sched_hops += 1`；否则清零 `B.sched_hops = 0` 压入本地 `normal_runq`。
2. **跨核亲和入队与低开销唤醒**：唤醒异核进程压入 `remote_queues[home]`；仅当 `parked_count.load(Relaxed) > 0` 时发出 `SeqCst` 屏障并通过 `idle_bits` 精确唤醒休眠核（满载时 0 系统调用）。
3. **`HIGH_RUNQ_BURST_LIMIT = 8` 硬防饿死**：每连续消费 `8` 个 `high_runq` / `signal_chunks` 任务后，强制穿插执行 1 次 `tick_wheels_and_io` 与 1 个 `normal_runq` 普通进程时间片。

### 6.3 `CodeImage` 钉住、Dirty NIF 与 `cel-net` 分片网络反应堆闭合桥接

1. **挂起进程钉住 `CodeImage`**：`ConsumerZone.code_epoch` 绑定 `cel-code-lifetime` 分片引用计数；只要仍有任一存活或挂起进程引用旧 `code_epoch`，其机器码映像与 `StaticDropMap` 表绝不卸载。
2. **Dirty NIF 显式 Safepoint 边界**：耗时 `>= 50 µs` 或可能阻塞的外部调用必须标注为 `dirty_io` / `dirty_cpu`，在生成正式 `resume_state` 与脱离帧后提交独立 Dirty 线程池。
3. **`ProcIoBridge`：`cel-net` 分片反应堆与 `cel-proc` 的统一闭合集成**：
   - **Per-Worker 分片 `DirectPoller` 挂载 `IdlePollHook`**：在 `proc_engine::execute_prepared` 启动 `ProcessRuntime` 时，为每个 Worker 绑定一个 `cel_net::sockets::DirectPoller`（底层 Linux `epoll` / Windows `IOCP` / macOS `kqueue`）并注册为该核的 `IdlePollHook`。当 Worker 本地 `runq` 为空时，`poll_io(max_wait)` 的阻塞超时精确取 `min(next_recv_wheel_due, next_biz_wheel_due)`；跨核唤醒直接触发该 Poller 的 `WakeHandle`（`eventfd` / `IOCP PostQueuedCompletionStatus`），实现 I/O 等待与调度休眠的**单一内核阻塞点合一**。
   - **双模式非阻塞套接字唤醒（被动读写 + `active_once / active_n`）**：
     - **被动模式**（`tcp:connect` / `tcp:accept` / `tcp:read*` / `tcp:write*`）：非阻塞系统调用遇 `WouldBlock` 时，将 `(self_pid, timer_epoch)` 注册到当前 fd 所属分片的 `DirectFdWaiter`，进程以专用挂起态让出核（完全不阻塞 Worker OS 线程）；fd 就绪时 Poller 调用 `runtime.wake_pid(pid)` 将进程推回 `runq` 完成非阻塞读写。
     - **主动信封模式**（`tcp:active_once(sock)` / `tcp:active_n(sock, N)`）：fd 固定归属于激活时的 `home_worker` Poller（进程后续即便被 Work-Stealing 偷到异核也绝不跨核迁移内核 epoll 注册）。Poller 读出就绪字节后封装为零拷贝 `SharedBytes` 脱离句柄信封 `{'tcp', sock, bytes}`（对端关闭发 `{'tcp_closed', sock}`，$N$ 次耗尽发 `{'tcp_passive', sock}`），直接 `push_envelope` 推入所属 `Pid` 邮箱并 `notify_slot`。
   - **`OwnedResource` 进程退出自动关句柄（0 fd 泄漏）**：每个打开或移交（`tcp:controlling_process(sock, new_pid)`）给进程的 `sock` 句柄同步登记在 `ProcessCold.owned_resources` 中；若进程崩溃或被 `'kill'` 强杀，`reap` 自动向对应分片 Poller 投递非阻塞 `Close(sock)`，立即注销 fd 并释放内核套接字缓冲。

### 6.4 旧 `actor Name` 语法向 `cel-proc` 单一底座收敛契约

为终结仓库内同时维护 `ScheduledActor`（`src/cel-nested-vm/src/scheduled_actor.rs`）与 `cel-proc` 两套并发运行时的分裂状态：
* **编译期统一降级**：旧语法 `actor Counter { state count: i64 = 0; on Add(n: i64) -> i64 { ... } }` 在 `celc-actor` 层直接降级为等价的单态化 `behaviour(gen_server)` 模块——带返回值的 `on Handler` 映射为 `Call` 变体，返回 `void` 的异步 `on Handler` 映射为 `Cast` 变体，成员变量合成 `struct State`。
* **语义增益与单底座归一**：迁移后，旧 `actor` 代码无需修改源码即可自动获得百万级驻留能力、跨核无锁 MPSC 邮箱、非阻塞 `await` / I/O 挂起能力以及完整的监督树 `link / monitor` 故障隔离能力，旧 `ScheduledActor` 单线程协调器与旧 `WaitRegistry` 随后彻底退役。

## 7. 分阶段闭环改造计划与生产级量化验收门禁

基于当前 `next_perf` 分支已落地的首轮 C1M 代码基线（`dde8bf7d`），后续闭合重构按以下四个阶段推进，每一阶段均绑定不可绕过的硬性验收门禁：

### Stage 1：无锁并发协议漏洞修复、64-bit 时钟与静态类型决议闭合（P0 正确性与长稳安全）
* **改造文件**：`src/cel-proc/src/{pcb.rs,runtime.rs,table.rs,envelope.rs}`、`src/cel-timer/src/wheel.rs`、`src/celc-actor/src/proc_lower.rs`。
* **核心任务**：
  1. **修复 MPSC 尾节点选择性摘除（§5.2）**：在 `pcb.rs::retire_matched_or_stale_at_cursor` 中实装先读 `mailbox_head` 的三分支状态机（`head == cand && FLAG_STUB_LINKED != 0` 时先从队首退役 `mailbox_stub` 再换入链尾回收 `cand`），消除 128 次空自旋与 80B 墓碑残留；
  2. **修复单分支融合 `PROC_RECV_WAIT_TAKE[_OPT]` 抢占与强杀（§2.4.3）**：扫描循环改为从 `cz.save_prev` 续扫，每跳过 `16` 个节点扣减 `1` Reduction 并检查 `is_force_exiting()`，预算耗尽保存游标返回 `StepOutcome::Yielded`；
  3. **修复 `receive` 静态类型推导与 `SchemaTypeId`（§2.4.1–2.4.2）**：以 `CodeImage` 确定性 `SchemaTypeId` 表替换 31 位 `Debug` 字符串 SHA-256；裸 `_` 与零引用 `_var` 统一降级为类型无关 `PROC_RECV_DROP`；移除 `PartialTy::Unknown -> i64` 静默回退，多义未决接收绑定硬报 `E_AMBIGUOUS_RECV_TYPE`；
  4. **修复 `gen_server:call(self())` 与 Worker-TLS `recv_wheel` 直通借用（§2.3, §3.3）**：入口拦截自调用返回 `ExitReason::CallingSelf`；在 `ACTIVE_PROC_WORKER` TLS 暴露当前核 `*mut HierarchicalWheel<RecvWait>`，使深度 4 同核直通对带超时 `gen_server` 一步装轮归位 `STATE_WAITING`；
  5. **修复 49.7 天 `u32` 回绕、`TimerRef` 零值碰撞与 `ProcessCold` 驻留（§3.2, §4.2, §4.3）**：`ConsumerZone` 实装 64-bit `wait_deadline_us`；`TimerRef` 升级为 `[worker:10b | odd_gen:30b | slot:24b]` 奇代次编码；`ProcessCold` 改为与 `ProcessPage` 等寿命持久驻留并在双槽有序锁内二次验代；`remote_cancels` 传递完整 64-bit `TimerHandle`。
* **量化验收门禁**：
  - 确定性并发与边界测试全绿：尾消息 100 万次连续选择性接收 **0 墓碑分配、0 自旋触发**；20 万条不匹配积压下融合 `receive` 耗时呈严格线性 $O(N)$ 且中途 `'kill'` `< 50 µs` 终止；`call(self())` 0 挂起即刻返回错误；模拟时钟跨越 `50` 天（`> 2^32 ms`）超时 100% 准时触发；`worker=0, slot=0` 首轮及第 $2^{20}$ 轮复用后 `timer:cancel` 100% 成功。

### Stage 2：Cranelift 容器 Detach/Re-import ABI、字级 `call` 与按变体 `spawn`（P0 消除性能与内存悬崖）
* **改造文件**：`src/cel-nested-vm/src/cranelift_jit/{proc_stackless.rs,text.rs,binary.rs,vec.rs,map.rs,host_heap.rs}`、`src/cel-nested-vm/src/{proc_engine.rs,owned_async_calls.rs}`、`src/celc-actor/src/proc_lower.rs`。
* **核心任务**：
  1. **实装 `JitContext` 全容器 Detach / Re-import 与 `StaticDropMap`（§6.1.2）**：支持 `String`、`Binary`、`Vec<T>`、`Map<K, V>`、`Heap<T>` 脱离为单 `u64` 持久字直存 `PCB.inline_frame[0..16]` / `spill_frame_ptr`（移除 `CompactVmProc` 内嵌 `ColdJitProc` 二次包装），唤醒唯一持有时 `Arc::try_unwrap` 原地还原 `Owned` 零虚假 CoW，中途 `'kill'` 由 `StaticDropMap` 100% 精确析构；
  2. **实装无装箱字级 `gen_server:call` 内部 ABI（§3.3.5）**：挂起检查点与 `fast_reply` 传递扁平字 `[status_tag, payload_words...]`，仅在罕见 `Err` 分支物化 `CallError::Exit(String)`，使所有 `call` 调用方 100% 留在无栈快路径；
  3. **实装按变体解耦 `VariantSpawnPlan` 与多帧 Spill 延续链（§6.1.3–6.1.4）**：按单个 `spawn` 变体生成字级参数与容器脱离计划；支持跨子函数可挂起调用的无栈延续链，**彻底移除 Actor 64 纤程池 `ProcFiberPool` 与 `ColdParkedVm` 装箱回退路径**；
  4. **实装 Per-Worker 小容量 `ProcJitRunner` 热租约 LRU 驱逐脱离**：兼顾 100 Actor 零转换开销与 1M Actor `<= 1.0 GiB` 低内存驻留。
* **量化验收门禁（含强制 Tier-D 生产级有状态基准 `c1m_stateful_player_bench.cer`）**：
  - 新增 `tests/performance/scale/c1m_stateful_player_bench.cer`：每个进程 `State` 同时携带动态 `String`（玩家会话名）、`Vec<u64>`（背包/成员表）、`Map<String, i64>`（属性表），执行多分支选择性 `receive`、跨进程 `gen_server:call` 与中途随机 `'kill'` 重启；
  - 在 `100,000` 与 `1,000,000` 驻留规模下运行 `c1m_stateful_player_bench.cer`：**断言 `fiber_fallback_count == 0 && boxed_vm_fallback_count == 0`**，1M 有状态进程总 RSS **$\le 1.0\text{ GiB}$**，中途强杀 10 万有状态挂起进程后 `mimalloc` 净内存泄漏为 **0 Bytes**；
  - 程序中存在捕获 `String`/`Vec` 的 `spawn` 时，纯标量与带容器 `spawn_4k` 吞吐均 **$\ge 1.2\text{M spawns/s}$**；100 Actor `call_1to1_40k` 吞吐 **$\ge 2.0\text{M calls/s}$**。

### Stage 3：`ProcIoBridge` 分片网络集成、调度韧性与大规模 THP 大页（P1 生产全栈闭环）
* **改造文件**：`src/cel-net/src/sockets.rs`、`src/cel-nested-vm/src/proc_engine.rs`、`src/cel-proc/src/{runtime.rs,table.rs}`、`src/cel-code-lifetime/`。
* **核心任务**：
  1. 实装 `ProcIoBridge` 将 `cel_net::sockets::DirectPoller` 挂载为每核 `IdlePollHook`，打通被动非阻塞 `tcp:*` `Pid` 唤醒、`active_once / active_n` 零拷贝信封入箱以及 `ProcessCold.owned_resources` 进程崩溃自动关 fd；
  2. 实装 `HIGH_RUNQ_BURST_LIMIT = 8` 防饿死穿插调度、`TLS_DROP_WORKLIST` 迭代析构 + `> 256` 元素后台异步回收、`pg` 广播 `Arc` 批量预增引用计数，以及 `ProcessTable >= 8` 页时的 `2 MiB` 对齐与 `MADV_HUGEPAGE`；
  3. `ConsumerZone.code_epoch` 接入 `cel-code-lifetime` 挂起映像钉住。
* **量化验收门禁**：
  - 10 万真实本地 TCP 长连接挂载 10 万有状态会话进程（`gateway_session.cer`），单机心跳 + 业务帧转发零 Worker 线程阻塞，强杀任意 1 万会话进程后 `0` fd 泄漏；
  - 析构 20 万层退化链表 0 栈溢出；50,000 关联子进程 `'kill'` 风暴下同机普通 `gen_server:call` p99 `< 500 µs` 零饿死。

### Stage 4：旧 `actor Name` 单底座收敛、全量套件回归与旧运行时退役（P1 架构归一）
* **改造文件**：`src/celc-actor/`、`src/cel-nested-vm/src/scheduled_actor.rs`、`stdlib/std/{supervisor,sys}.cer`、`tests/performance/extended/`。
* **核心任务**：
  1. 在 `celc-actor` 将旧 `actor Name { state ...; on ... }` 统一降级至单态化 `gen_server` 跑在 `cel-proc` 底座（短期保留 `--legacy-scheduled-actor` 差分比对开关）；
  2. 对齐 `std/supervisor.cer`、`std/sys.cer` 与线上自省指标，完成全量示例、标准库与四语言（Cel / Go / Erlang/OTP 29 / Rust Tokio）性能对比套件验证后，正式移除 `ScheduledActor` 旧协调器。
* **量化验收门禁**：
  - 全工作区 `cargo test`、全部 `stdlib/std/*.cer` 测试、示例测试及 `cargo clippy -- -D warnings` 100% 零警告通过；
  - 四档百万级内存门禁（Tier A $\le 360\text{ MiB}$、Tier B $\le 480\text{ MiB}$、Tier C $\le 560\text{ MiB}$、Tier D 有状态生产进程 $\le 1.0\text{ GiB}$）与四语言全维度吞吐/延迟基准全面达标。
