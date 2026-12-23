# 百万级 Erlang-on-Cel Actor 运行时与编译器系统设计

> **文档定位（可执行系统架构规范 / RFC）**：本文档定义 Cel 下一代百万级（C1000K / C1M）Erlang 进程式 Actor 子系统的目标架构、字节级内存布局、**五大跨核并发协议闭合规则、写实四档内存与进程堆模型、三档规模（100 / 100K / 1M）自适应水位机制、故障与 Panic 隔离语义**，以及带量化验收门禁的分阶段演进路线。关于现有运行时的源码背景，请参见同目录 [actor-messaging.md](actor-messaging.md)、[scheduler-and-resumable-jit.md](scheduler-and-resumable-jit.md) 与 [wait-registry-and-timers.md](wait-registry-and-timers.md)。

## 1. 设计背景、目标与现状诊断

### 1.1 核心设计目标

本设计旨在为 Cel 构建一套兼具 **Erlang/OTP 纯正并发容错哲学** 与 **静态强类型 + Cranelift JIT 原生机器码吞吐** 的下一代百万级 Actor 子系统，同时在 **100（L1/L2 热核档）、100,000（L3 跨界与帕累托长连接档）、1,000,000（DRAM/TLB 极限驻留档）** 三个量级下均达到硬件物理上限：

1. **纯正 Erlang 进程与故障隔离语义**：底层统一为「主动进程（Process）+ 单一统一邮箱 + 选择性接收 `receive ... after` 循环 + 去中心化信号传播（`link` / `monitor` / `trap_exit` / `'kill'` $\rightarrow$ `'killed'`）」；同步 `gen_server:call` 完整具备 `noproc` 即刻失败、服务端中途崩溃微秒级感知返回 `Exit(reason)` 与超时迟到回复自丢弃契约；用户层同时支持轻量化 `spawn` 自由循环进程与编译期零开销展开的 `behaviour(gen_server)` 标准服务。
2. **写实四档百万级低内存常驻**：拒绝仅以理想空壳衡量内存，按生产真实负载建立四档硬预算——100 万纯空闲/`hibernate` 挂 `after` 进程 $\le$ **360 MiB**（`~357 B/proc`），100 万带监督树 `link` 常驻进程 $\le$ **470 MiB**（`~485 B/proc`），100 万带 `link` + 1 条在途消息进程 $\le$ **550 MiB**（`~565 B/proc`），100 万活跃 `.cer gen_server` 生产常态（通过每核热帧租约池 + 冷挂起自动压入 PCB 128B 内联帧）控制在 **$\le$ 1.0 GiB**（`<= 1,024 B/proc`）。
3. **跨核协议严密闭合与全量级零全局锁扩展**：消除单线程控制面驱动器、全局生命周期读写锁与跨核缓存行伪共享；所有跨线程投递、建边、挂起装轮、异核定时器回收与同步直通回复均在**最终动作处闭合代次（Generation / Epoch）校验**，从协议层根除槽位复用串信、定时器误删 ABA 与冷扩展块并发收割 UAF。
4. **严格公平、零栈溢出与确定性低尾延迟**：引入统一的 `4000 Reductions` 抢占账本（覆盖循环回边、条数+字节双维发送背压、大邮箱扫描扣费）、受 `HIGH_RUNQ_BURST_LIMIT` 约束的双优先级 `u32` 队列、受限同核热传递 `next_slot`、显式迭代式析构（防深链表爆栈 + 大容器异步回收），以及控制流与业务流物理隔离的双实例分层时间轮。

### 1.2 现有 Actor 实现与首版原型瓶颈对照

对现有 `src/cel-nested-vm`、`src/cel-scheduler`、`src/celc-actor` 以及首版 C1M 原型跨语言实测（对比 Go、Erlang/OTP 29、Rust Tokio）的交叉审计表明，系统需同时解决旧架构的 6 处结构性卡点与 `.cer` 衔接层的 3 处规模化瓶颈：

| 维度 | 现有实现 / 首版原型机制 | 语义偏差、并发竞态或规模化瓶颈 | 本方案闭合重构方向 |
| --- | --- | --- | --- |
| **执行与控制流** | `scheduled_actor.rs` 被动 `actor Name { on Handler() }`；首版 `.cer` 前 2048 进程默认绑有栈纤程 | 被动 Handler 内 `await` 锁死 Actor；1000 节点轮转时 1000 条独立纤程栈（~9.7 MiB）打穿 L2 Cache | 主动进程循环为唯一底座；顶层 `receive` / `gen_server` 循环**默认跑无栈 `resumable_jit`**，仅跨深层未折叠调用按需借用纤程 |
| **挂起帧与 `spawn` 成本** | `.cer` 每进程堆分配 `VmProcessState` + 完整 `RegisterBuffers`（~5.7 KiB），`spawn` 6 次堆分配 | 100K 常驻膨胀至 `6,140 B/proc`（1M 将 OOM），`spawn_4k` 仅 `134.8K/s`（慢于底座 `2.79M/s` 20 倍） | **每核热帧租约池（Hot Frame Lease）** + 冷挂起自动压入 `PCB.inline_frame[0..16]` + Worker TLS 帧对象池复用 |
| **邮箱与跨代安全** | 旧版 5 套割裂通道；首版无锁 MPSC 仅在 `resolve(pid)` 时校验一次 `generation` | `resolve` 后若目标退出并复用槽位，在途 `push_envelope` 会将旧消息串入新进程；缺字节级背压 | 唯一无锁 MPSC 邮箱 + **`MsgNode` 携带 `target_gen` 与 `byte_len_kib` 消费侧末跳验代** + 系统信号豁免容量上限 |
| **双时间轮与跨核取消** | 旧版单线程 `Mutex + BTreeMap`；首版 `remote_cancels` 传裸 `u32` 槽号且截断 16 位代次 | 异核延迟取消若遇原槽已到期复用作其他进程定时器，`remove_by_slot` 会**误删无辜进程超时** | 每 Worker 零锁 `recv_wheel`(32B) + 细锁 `biz_wheel`(96B)；**存完整 64-bit `TimerHandle`，自失效为正确性兜底** |
| **生命周期与 `ProcessCold`** | 旧版全局 `RwLock<Lifecycle>`；首版 `reap` 时 `drop(Box<ProcessCold>)` 释放堆块 | 并发 `link/monitor` 取到 `&ProcessCold` 指针后遇目标收割释放，存在 **Use-After-Free (UAF)** 窗口 | **`ProcessCold` 改为与槽位等寿命的按页惰性驻留块**（收割持锁清空不 `free`）+ 锁内二次核对双端 `generation` |
| **`gen_server:call` 故障模型** | 首版仅在发起瞬间检查 `noproc`，挂起期未对 `server` 建监视，且 `call_epoch` 未绑 `caller_gen` | 服务端接单后崩溃会导致调用方傻等超时（`'infinity'` 下永久死锁）；槽复用存在极端回复串代风险 | **`call_epoch` 高 28 位嵌入 `caller_gen`**；同核直通直接捕获 `Exited`，**异步 `Park` 前原子挂载轻量 `call_monitor`** |

### 1.3 整体运行时分层架构

```mermaid
flowchart TB
    subgraph UserLayer["用户层语法 (.cer)"]
        AdHoc["spawn / spawn_link / spawn_monitor\n自由尾递归函数 + 多阶段 receive...after"]
        GenSrv["behaviour(gen_server)\nhandle_call / handle_cast / handle_info / terminate"]
    end

    subgraph CompilerLayer["编译器降级层 (celc-actor / celc-async-mir / Cranelift)"]
        Mono["编译期零开销单态化展开 + FastOpTable O(1) 分派\n1-Byte Envelope Tag 跳转表 + 标量/Ref 双槽 recv_marks 书签"]
        Stackless["默认无栈 Resumable Cranelift 状态机 + 静态 DropMap\n4000 Reds Safepoint 慢路径验 EXITING + 热帧租约 / 128B 内联压缩"]
    end

    subgraph RuntimeCore["百万级无锁闭合进程底座 (cel-proc)"]
        PTable["二级惰性分页 ProcessTable (大规模 2MiB THP 对齐)\n64-bit Pid [node:12 | gen:28 | slot:24] + 驻留 ProcessCold"]
        PCB["320B 缓存行冷热分离 ProcessSlot (PCB)\nLine 0 跨核原子区+带代次 call_epoch | Line 1..4 独占游标与 128B 内联帧"]
        MBox["无锁侵入式 MPSC 统一邮箱 (80B MsgNode 含 target_gen + byte_len_kib)\ntail / save_cursor / save_prev + 系统信号保序豁免通道"]
    end

    subgraph WorkerEngine["Per-Worker 调度与双时间轮引擎 (每个 OS 线程独占)"]
        RunQ["4B u32 双优先级队列 (HIGH_RUNQ_BURST_LIMIT=8 防饿死)\nhigh_runq + normal_runq + 2 跳共享余额 next_slot"]
        RecvWheel["实例 A: recv_wheel (线程私有零锁)\nHierarchicalWheel<RecvWait> (32B/节点, 自失效兜底 + 完整 TimerHandle)"]
        BizWheel["实例 B: biz_wheel (分片细锁)\nHierarchicalWheel<BizTimer> (96B/节点, 跨核 O(1) 代次校验 cancel)"]
        Poller["IdlePollHook 分片 I/O (home_worker 绑定, 内部信封统一入箱)\n阻塞超时对齐 min(recv_due, biz_due, io_due)"]
    end

    AdHoc --> Stackless
    GenSrv --> Mono --> Stackless
    Stackless --> PCB
    PTable --> PCB
    PCB --> MBox
    RunQ --> PCB
    RecvWheel --> RunQ
    BizWheel --> MBox
    Poller --> MBox
```

## 2. 统一语义契约与用户层双模式编程模型

### 2.1 核心进程原语契约

所有 Actor 在运行时均为统一身份的轻量进程，对外暴露一致的原语集合：

| 原语分类 | 语言接口签名 | 语义与复杂度契约 |
| --- | --- | --- |
| **创建与原子绑定** | `spawn(fn) -> Pid<M>` / `spawn_link(fn) -> Pid<M>` / `spawn_monitor(fn) -> {Pid<M>, MonitorRef}` | 从本地 Worker FIFO 隔离槽环 $O(1)$ 分配 `ProcessSlot` 并复用 TLS 帧缓冲；`link` 与 `monitor` 保证在新进程入队被调度**之前**在双槽锁内原子建立完毕，杜绝出生即退出的信号丢失 |
| **自身身份与擦除** | `process:self() -> Pid` / `process:as_any(p: Pid<M>) -> Pid` | `Pid` 为 8 字节 `Copy` 值类型；强类型 `Pid<M>` 可零成本擦除为通用 `Pid` 存入 `pg`、注册表、定时器或跨异构模块传递 |
| **异步消息发送** | `target ! msg`（或 `process:send(target, msg)`） | 无阻塞异步投递：节点压入 `target_gen`，目标已死或代次失配静默丢弃；按目标 `approx_qlen` 与 `approx_qbytes_kib` 动态扣减发送方 `1..=64` Reductions 实现双维自适应背压 |
| **选择性接收** | `receive Pattern [when Guard] -> Body; ... [after Timeout -> TimeoutBody] end` | 扫描当前进程唯一邮箱（自动丢弃 `target_gen != self.gen` 陈旧节点）：匹配成功通过 `save_prev` $O(1)$ 摘除并复位 `save_cursor`；无匹配时按 `'infinity'`、`0`、`1..MAX-1` 三档分流 |
| **业务定时器** | `timer:send_after(ms, target, msg) -> TimerRef` / `timer:cancel(tref) -> bool` | 挂载至当前 Worker 的 `biz_wheel` 实例；`cancel` 通过完整代次句柄 $O(1)$ 定位分片摘除，精确返回是否赶在触发前取消成功 |
| **关联与信号控制** | `process:link(pid)` / `process:unlink(pid)` / `process:trap_exit(enable) -> bool` / `process:exit(pid, reason)` | 双向异常传播控制；`trap_exit(true)` 将外部非 `'kill'` 退出信号转化为邮箱 `Info::Exit(from, reason)` 消息（豁免 `max_mailbox_len`） |
| **单向存活监视** | `process:monitor(pid) -> MonitorRef` / `process:demonitor(mref, flush: bool) -> bool` | 目标不存在、已处于 `EXITING` 或代次已变时立即向观察者邮箱投递 `Info::Down(mref, pid, 'noproc')`；`flush = true` 自动清理邮箱内同 `mref` 残留 `Down` 消息 |
| **休眠与线上自省** | `process:hibernate()` / `process:info(pid)` | `hibernate` 立即将活跃变量压入 `PCB.inline_frame`、归还热帧租约与 `spill_frame` 将驻留内存压至 $\le 357\text{ B}$；`info` 无锁读取队列条数、字节数、Reductions 与状态 |

**`receive ... after Timeout` 三档快路径与静态类型单字编码契约**：
* **统一单寄存器 ABI（`INFINITY = u64::MAX`）**：`after <expr>` 同时接受原子字面量 `'infinity'`、整数表达式 `ms: u64` 以及枚举 `Timeout`（`Timeout::Ms(u64) | Timeout::Infinity`），在 MIR 与 Cranelift 层统一折叠为单个 `u64` 寄存器（`'infinity'` 编码为 `u64::MAX`，零额外字节）。
* **档位 1 —— 无 `after` 或 `'infinity'`（`timeout == u64::MAX`，零定时器路径）**：挂起时**完全不触碰 `recv_wheel`**（若 `wait_timer_handle != 0` 立即回收旧槽）；源码字面量 `after 'infinity' -> ...` 在前端直接对 `TimeoutBody` 执行死代码消除（DCE）。
* **档位 2 —— 非阻塞轮询（`timeout == 0`）**：**不触碰 `recv_wheel`、不挂起让出 Worker**；扫完当前邮箱无匹配消息后，直接在当前物理寄存器帧内联跳转至 `TimeoutBody`。
* **档位 3 —— 有限正超时（`0 < timeout < u64::MAX`）**：仅在扫完无匹配消息且确认 `FLAG_NOTIFIED == 0` 准备进入 `WAITING` 时，才挂载或原地改期本地 Worker 的 `recv_wheel`。

### 2.2 模式一：`spawn` 自由进程与多阶段状态机

适用于一次性并发子任务、替 `gen_server` 异步计算后直接回复调用方、或按协议阶段切换可接收消息集合（Selective Receive）的有状态连接进程：

```cer
module gateway_session.
import tcp;
import process;
import gen_server;

// 场景 A：一次性临时关联进程，替主服务异步执行耗时计算并直接回复调用方
export spawn_heavy_worker(from: gen_server::From<i64>, input: i64): Pid ->
    spawn_link(fn[from: gen_server::From<i64>, input: i64]() ->
        ans = expensive_hash_loop(input),
        _ = gen_server:reply_to(from, ans)
    end).

// 场景 B：多阶段协议进程 —— 阶段 1 只接收握手包，其他早到业务包暂留邮箱不丢弃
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

> **`^expr` Pin 模式编译期复杂度约束**：`recv_marks` 书签与选择性接收内层扫描仅对 **标量（整数、`bool`、`char`）、`atom`、`Pid`、`Ref`、`MonitorRef`、`TimerRef` 及短固定字节前缀** 保证常数时间寄存器相等比较；若在 `receive` 模式中对动态堆容器（`Vec`、`Map`、长 `String`）使用 `^var` 深结构相等，编译器前端发出 `W_PERF_PIN_HEAP_SCAN` 性能告警并禁止启用书签快路径，防止大积压下退化为 $O(N \times M)$ 内存扫描。

### 2.3 模式二：`behaviour(gen_server)` 标准服务与编译期零开销展开

`gen_server` 遵循 Erlang/OTP 设计哲学实现为**编译期单态化模板**。用户声明 `State`、`Call`、`Cast`（及可选业务 `Info`），编译器自动合成统一消息分发循环与 `FastOpTable` $O(1)$ 槽位元数据：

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
            // 多播走共享载荷批量引用计数路径，避免 N 次跨核原子争用同一 Arc 头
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

**编译期单态化与同核直通调度核心机制**：
1. **1 字节硬件信封标签分发**：`Envelope.kind`（`GenCall = 0 .. GenReply = 6`）直接驱动编译期跳转表内联进入 `handle_call` / `handle_cast` / `handle_info`，零动态查找。
2. **父进程 `'shutdown'` 标准拦截**：开启 `trap_exit(true)` 的 `gen_server` 收到 `parent_pid` 发来的 `SysExit(parent, Shutdown)` 时自动跳过 `handle_info`，执行 `terminate(ExitReason::Shutdown, state)` 后以 `'shutdown'` 退出。
3. **同核受限深度直通（Direct Same-Worker Run-Queue Step）**：当 `caller` 调用处于同一 `home_worker`（或目标原核空闲）且当前为 `STATE_WAITING` 的 `server` 时，只要嵌套直通深度 `DIRECT_STEP_DEPTH < 4`，当前 Worker 直接原子认领 `server`（`WAITING -> RUNNING | SCHEDULED`）在同一 OS 栈帧上完成请求消费与 `fast_reply` 写回，省去 `caller` 挂起、装拆 `recv_wheel` 定时器及二次调度开销（跨核活跃竞争时则执行最多 `384` 次有界 `CALL_READY` 探测自旋，未就绪再转入标准异步挂起）。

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

1. **槽位等寿命驻留 `ProcessCold`（根除并发收割 UAF）**：`ProcessSlot.cold` 采用按槽位惰性初始化、**与 `ProcessPage` 同生命周期持久复用**策略。一旦某槽位首次触发 `link`/`monitor`/`register`/`pg` 分配了 `ProcessCold`，该堆块指针永久绑定于该槽位，进程收割（`reap`）时**只在持有 `link_lock` 锁内 `mem::take` 清空邻接表并更新 `cold.sealed_gen = even_gen`，绝不 `dealloc` 释放 `ProcessCold` 内存**。任何并发 `link/monitor` 线程解引用 `&ProcessCold` 获取 `link_lock` 在内存安全上 100% 无悬垂风险，且消除了监督树高频生灭下的百万次 `Box` 分配。
2. **Safepoint 归并强杀检测（消除跨核缓存行乒乓）**：`process:exit(target, 'kill')` 对 `target.flags` 执行 `fetch_or(FLAG_EXITING | FLAG_KILLED, AcqRel)`。**Cranelift 生成的紧密循环头绝不每次额外 `load` 位于 Line 0 的 `PCB.flags`**（避免与外部发信核争抢同一缓存行），而是仅在寄存器内递减本地 `reds_left`；**唯有当 `reds_left <= 0` 进入 safepoint 慢路径跳板（或跨进程原语返回）时**，才读取一次 `PCB.flags & FLAG_EXITING`。强杀响应上界仍严格控制在 `<= 4000 Reductions`（微秒级），同时保证计算热循环零跨核总线流量。
3. **大扇出分块多核广播**：关联邻居数 $\le 16$ 时当前 Worker 原地循环投递；$> 16$ 时按每批 `256` 个目标切分为 `SignalChunk` 轮转压入各核 `signal_chunks` 队列并行广播 `'killed'`。

### 3.3 `gen_server:call` 全生命周期故障闭合契约（OTP `monitor + alias` 等价语义）

`gen_server:call(server, req, timeout)` 必须在全路径满足 OTP 故障契约——**绝不允许服务端中途崩溃后调用方傻等至超时或在 `'infinity'` 下永久死锁**：

1. **发起前已死（`noproc` 即刻失败）**：`table.resolve(server)` 代次不匹配或 `push_envelope(server.gen, env)` 检测到 `STATE_EXITING | FLAG_EXITING` 时，不装定时器、不挂起，立即返回 `Err(CallError::Exit(ExitReason::Noproc))`。
2. **同核直通期间服务端崩溃（零锁即刻捕获）**：在 `execute_claimed_target_inline` 同核同步直通执行 `server` 期间，若 `server` 返回 `StepOutcome::Exited { reason }`（且尚未向 `caller` 写入 `CALL_READY`），收割 `server` 后直通路径立即清理 `caller.call_epoch` 并向 `caller` 直接返回 `Err(CallError::Exit(reason.broadcast_reason()))`——**常规短平快调用全程 0 `ProcessCold` 锁开销、0 `monitor` 建拆开销**。
3. **转入异步挂起（`CallPoll::Park`）时的惰性隐式 `call_monitor`**：仅当直通与有界微自旋均未拿到回复、调用方即将让出 Worker 进入 `WAITING` 前，运行时原子对 `(caller, server)` 注册一条关联 `reply_token` 的轻量 `call_monitor`：
   - 若建边锁内发现 `server` 已进入 `EXITING` 或代次已变（覆盖“请求刚入箱、`server` 异核瞬间崩溃”的竞态窗口），立即放弃挂起并返回 `Err(CallError::Exit(reason))`；
   - 挂起期间若 `server` 异常或正常退出，`reap` 广播向 `caller` 投递关联该 `mref` 的 `SysDown(mref, server, reason)` 唤醒 `caller`；`caller` 在 `poll_gen_call` 中识别该 `mref` 后立即清理 `call_epoch` 与 `recv_wheel`，返回 `Err(CallError::Exit(reason))`（若在崩溃前最后时刻 `server` 已写妥 `CALL_READY`，优先采纳成功回复并吞掉该 `SysDown`）；
   - 正常收到回复或超时到期返回时，自动执行 `demonitor(call_mref, flush = true)` 摘除监视边并排空可能并行的残留 `SysDown`。
4. **宿主侧调用强制超时**：Rust 宿主侧 `ProcHandle::call` 废除无超时阻塞签名，强制要求传入 `timeout: Duration`（内部注册等效临时观察槽与截止期限），防止宿主线程因目标 Actor 崩溃或挂死而永久卡死。

### 3.4 Panic 模型、`extern "C"` 零 Unwind 铁律与 OOM 隔离边界

1. **JIT FFI 边界零 Unwind 铁律**：Cranelift JIT 机器码帧不携带 C++/Rust DWARF unwind 表，从 `extern "C"` 宿主 helper 向 JIT 栈帧展开 panic 属于未定义行为（直接导致整进程 `abort`）。因此系统强制规定：
   - 所有挂载于 `cranelift_jit/host_call.rs` 的 `extern "C"` helper 内部**严禁向外层 unwind**：纯数据快路径（如 `try_fast_direct_proc_words`）只使用无 panic 的算术/原子/切片 `get` 操作返回状态码；可能触发用户自定义逻辑或复杂解码的慢路径必须在 `extern "C"` 函数体最外层包裹 `std::panic::catch_unwind`，捕获 panic 后写入当前进程的 `pending_fault = ExitReason::Panic(msg)` 并调用 `force_safepoint` 使 JIT 机器码正常 `ret` 退回解释调度边界。
   - Worker 主循环 `proc_worker_loop` 在调用 `step_fn` 外层保留顶层 `catch_unwind` 双重兜底，任何未预期 Rust panic 均被收敛为当前故障进程自身的 `StepOutcome::Exited { reason: ExitReason::Custom("panic") }`，走标准 `reap` 释放资源并向 `links / monitors` 广播，**绝不波及同核其他百万存活进程**。
2. **单进程内存越界（Per-Process OOM）局部熔断**：每个进程统计自身关联的可变堆配额 `heap_words`（超出 `max_process_heap_bytes` 配置上限时，分配或扩容返回错误并触发该进程 `ExitReason::HeapLimitExceeded` 独立退出回收），避免单个失控 Actor 耗尽整机物理内存触发全局 `handle_alloc_error`。

## 4. 核心数据结构、字节级布局与写实内存模型

### 4.1 核心数据结构选型总览

| 模块层级 | 核心数据结构 | 关键空间指标（`rustc` 静态断言验证） | 并发原语与时间复杂度 |
| --- | --- | --- | --- |
| **1. 全局进程表** | 二级惰性分页 `ProcessTable`（$\ge 8$ 页自动 `2 MiB` THP 大页对齐） | 顶层 `16,384 × 8B = 128 KiB`（支持 1,677 万槽）；百万进程仅占 ~160 个 2MiB TLB 项 | 读路径两次 `Acquire` 解引用 $O(1)$，百万规模近零 TLB Miss |
| **2. 进程控制块 (PCB)** | 冷热缓存行物理分离 `ProcessSlot` + `inline_frame: [u64; 16]` | **320 Bytes/Slot**（5 个整缓存行，含完整 64-bit `TimerHandle` 与 `approx_qbytes_kib`） | Line 0 跨核原子区；Line 1..4 仅持有 `FLAG_SCHEDULED` 的执行核独占读写 |
| **3. 统一邮箱节点** | PCB 内嵌哨兵 Vyukov MPSC 单链表 + **80B `MsgNode`（含 `target_gen`）** | 空闲邮箱 **0 堆节点**；`MsgNode` = `8B next + 4B target_gen + 4B byte_len_kib + 64B Envelope` | 入箱 1 次 `AtomicPtr::swap` $O(1)$；消费侧末跳比对 `target_gen` 丢弃跨代陈旧消息 |
| **4. 消息信封** | 8 字节对齐紧凑结构 `Envelope`（`#[repr(C, align(8))]`） | 固定 **64 Bytes**（40B 标量内联 / 32B 托管值原地析构内联 / 大对象堆盒指针） | $\le 40\text{ B}$ `Copy` 与 $\le 32\text{ B}$ 托管句柄零堆分配；大二进制走 `SharedBytes` CoW |
| **5. 驻留生命周期块** | 按槽惰性初始化、**永不释放的 `ProcessCold`** + `AtomicU8` 局部锁 | 不用时 `null`（0B）；首次建边分配后随槽持久复用（`~128 B`），$\le 2$ 条边零二次分配 | 双槽下标有序锁 + 锁内重验双端 `generation`，**0 UAF、0 全局争用** |
| **6. 双分层时间轮** | 两套单态化 `HierarchicalWheel<T>`（24B 头 + `MaybeUninit<T>` + 256 槽 `NodeSlab`） | `recv_wheel` **32B/节点**；`biz_wheel` **96B/节点**；位图头仅 48B 常驻 L1 | 6×64 位图 $O(1)$ 插入、原地改期；`RecvWait` 自失效兜底 + 完整 `TimerHandle` 取消 |
| **7. 调度、注册表与 `pg`** | `Worker<u32>` 双队列 + `AtomPidTable` + `ArcSwap<Vec<Pid>>` 批量共享广播 | 队列元素 **4 Bytes**；`HIGH_RUNQ_BURST_LIMIT = 8` | `whereis` 单次原子读；`pg` 多播对 CoW 载荷单次批量加引用计数 `fetch_add(N)` |

### 4.2 `64-bit Pid` 位域编码、FIFO 隔离环与 THP 大页对齐

```text
 63        52 51                    24 23                       0
+------------+------------------------+--------------------------+
| node (12b) |    generation (28b)    |     slot_index (24b)     |
+------------+------------------------+--------------------------+
```

* **28-bit 奇偶代次 + 256 槽 FIFO 隔离环**：`ProcessSlot.generation` 存活期为非零奇数，收割完成递增为偶数（单槽 **1.34 亿**次存活周期）；每个 Worker 本地空闲槽缓存采用 **256 槽 FIFO 环形隔离队列**，杜绝 LIFO 栈顶热槽毫秒级代次快速回绕。
* **按需小页起步 + 大规模 `2 MiB` THP 大页自适应**：进程数较少（如 100 Actor 场景，活跃页 `< 8` 页）时，按单页 `1,024 × 320B = 320 KiB` 惰性分配，零启动内存浪费；当活跃页越过 `8` 页（进入 10 万~100 万规模）时，按连续 `2 MiB` 对齐块批量分配页组并在 Linux 下标记 `madvise(MADV_HUGEPAGE)`，将 100 万进程 `320 MiB` PCB 的页表压力从 `81,920` 个 4KiB 小页压缩至 **160 个 2MiB 大页 TLB 项**（完全装入现代 CPU L2 dTLB），消除百万随机投递下的 4 级页表 Walk 延迟。

### 4.3 `ProcessSlot`（320 Bytes 精确对齐与完整句柄无截断布局）

```rust
#[repr(C)]
pub struct MsgHeader {
    pub next: AtomicPtr<MsgHeader>,
}

/// 80-byte heap mailbox node (`align(8)`): carries `target_gen` for final-action generation
/// verification on dequeue and `byte_len_kib` for accurate byte-level backpressure accounting.
#[repr(C, align(8))]
pub struct MsgNode {
    pub header: MsgHeader,          // 8B (0..8): intrusive MPSC link
    pub target_gen: u32,            // 4B (8..12): destination Pid 28-bit odd generation
    pub byte_len_kib: u32,          // 4B (12..16): 0 for <=64B inline, ceil(bytes/1024) for large payloads
    pub env: MaybeUninit<Envelope>, // 64B (16..80): compact message envelope
}
const _: () = assert!(std::mem::size_of::<MsgNode>() == 80 && std::mem::align_of::<MsgNode>() == 8);

#[repr(C)]
#[derive(Copy, Clone)]
pub struct RecvMark {
    pub ref_id: u64,
    pub prev_node: *mut MsgHeader,
}

#[repr(C)]
pub struct ConsumerZone {
    pub mailbox_tail: *mut MsgHeader,   // 8B (64..72): current sentinel / queue head
    pub save_cursor: *mut MsgHeader,    // 8B (72..80): selective receive scan cursor
    pub save_prev: *mut MsgHeader,      // 8B (80..88): predecessor of save_cursor for O(1) splice
    pub wait_timer_handle: u64,         // 8B (88..96): FULL 64-bit TimerHandle [gen:32 | slot:32] (0 = none)
    pub timer_epoch: u32,               // 4B (96..100): monotonic per-slot wakeup & spawn epoch (never reset to 0)
    pub wait_timer_worker: u16,         // 2B (100..102): owner worker index of wait_timer_handle
    pub frame_mode: u8,                 // 1B (102..103): 0=Inline128B, 1=HotFrameLeased, 2=SpillAllocated
    pub _pad1: u8,                      // 1B (103..104)
    pub resume_state: u32,              // 4B (104..108): Stackless state-machine resume point & DropMap index
    pub code_epoch: u32,                // 4B (108..112): pinned CodeImage epoch handle in CodeRegistry
    pub resume_fn: Option<JitResumeFn>, // 8B (112..120): native/trampoline step entry
}
const _: () = assert!(std::mem::size_of::<ConsumerZone>() == 56);

#[repr(C)]
pub struct FrameZone {
    pub inline_frame: [u64; 16],        // 128B (128..256, Lines 2..3): 16x64-bit inline suspended locals
    pub spill_frame_ptr: *mut u64,      // 8B   (256..264, Line 4): per-process reusable spill buffer (>16 slots)
    pub spill_frame_cap: u32,           // 4B   (264..268)
    pub save_skipped_len: u32,          // 4B   (268..272)
    pub reductions_total: AtomicU64,    // 8B   (272..280): lock-free telemetry
    pub max_mailbox_len: AtomicU32,     // 4B   (280..284): optional hard user-msg cap (system signals exempt)
    pub approx_qbytes_kib: AtomicU32,   // 4B   (284..288): touched ONLY when msg >= 1 KiB (<=64B msgs touch Line 0 only!)
    pub recv_marks: [RecvMark; 2],      // 32B  (288..320): 2-slot bookmark ring (cursor/mask packed in high bits or ConsumerZone)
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
    pub home_worker: AtomicU16,             // 2B (28..30): last executing worker (cache & timer affinity)
    pub sched_hops: AtomicU8,               // 1B (30..31): consecutive next_slot handoff count
    pub fast_reply_meta: AtomicU8,          // 1B (31..32): fast reply inline tag
    pub call_epoch: AtomicU64,              // 8B (32..40): [caller_gen:28 | local_seq:34 | state:2] (anti-ABA!)
    pub fast_reply: UnsafeCell<[u64; 3]>,   // 24B (40..64): <=24B Copy fast sync-reply slot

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

生产系统中监督树进程普遍携带 `link/monitor` 与局部变量状态，单一空闲档不能代表真实线上开销。系统按以下四档建立硬预算，并**以档位 D（典型活跃 `gen_server`）作为 Phase 3/4 核心验收门禁**：

| 预算档位 | 进程负载画像 | 单进程物理内存构成 | 单进程预算 | 100 万进程总 RSS 门禁 |
| --- | --- | --- | ---: | ---: |
| **Tier A（纯空闲 / `hibernate`）** | 无关联边、空邮箱、挂起于 `receive ... after 60000` | `320B PCB`（内联 $\le 16$ 槽状态 + 内嵌哨兵）+ `32B recv_wheel` + 页表均摊 `~5B` | **~357 B** | **$\le$ 360 MiB**（已实测 `340.3 MiB`） |
| **Tier B（监督树 Linked 常驻）** | 挂载父 Supervisor `spawn_link`（含 1~2 条 `link/monitor` 边）+ `after 60000` | `Tier A (357B)` + 槽位持久驻留 `ProcessCold (~128B)` | **~485 B** | **$\le$ 480 MiB** |
| **Tier C（Linked + 1 条在途积压）** | 监督树常驻进程 + 邮箱内 1 条未消费内联业务消息 | `Tier B (485B)` + 池化 `80B MsgNode` | **~565 B** | **$\le$ 560 MiB** |
| **Tier D（典型 `.cer gen_server` 生产态）** | Linked `gen_server` + 含 `String`/小容器的业务 `State` + 1% 热活跃帧租约 | `Tier B (485B)` + 进程私有小堆对象均摊 (`~150-350B`) + 全机固定 `2048` 热帧池均摊 (`~12B`) | **700 ~ 950 B** | **$\le$ 1,024 MiB (1.0 GiB)** |

#### 2. 进程内复合值归属、引用计数共享与退出回收契约

Cel 不采用 Erlang BEAM 的“每进程独立 GC 堆 + 跨进程深拷贝消息”模型，而采用 **「全局 `mimalloc` 分片分配器 + 不可变/CoW 引用计数容器零拷贝共享 + 帧槽编译期所有权精确追踪」** 混合模型：

* **值的物理存放位置**：
  - **标量与小值类型**（整数、`f64`、`bool`、`Atom`、`Pid`、`Ref`、纯标量元组/小结构体）：跨挂起时直接编码为裸 `u64` 字存放在 `PCB.inline_frame: [u64; 16]`（超出 16 字存入该进程复用的 `spill_frame_ptr`），**0 堆分配、0 引用计数**。
  - **复合托管对象**（`String`、`SharedBytes`、`SharedVec<T>`、`OrderedMap<K, V>`、`Heap<T>`）：底层缓冲区分配于 `mimalloc` 线程局部堆页，帧槽或 `Envelope.payload` 仅持有 8~24 字节的胖指针/引用计数头。
* **跨进程投递与 `pg` 多播零争用规则**：
  - 单点发送 `target ! msg`：若发送方不再使用 `msg`（编译期所有权 Move），引用计数不变（**0 原子操作零拷贝移交**）；若发送方保留 `msg`（CoW 共享），仅对顶层句柄递增 1 次引用计数。
  - **`pg` / 多目标广播批量引用计数（消除缓存行争用）**：向 $N$ 个成员广播同一托管载荷时，运行时先对底层 `Arc` 执行**单次 `fetch_add(N)` 批量预增引用计数**，再构造 $N$ 个内联信封分发，避免 $N$ 个接收核或发送循环对同一条 `Arc` 计数缓存行执行 $N$ 次 RMW 争用。
* **进程退出整批确定性释放（0 泄漏保证）**：进程进入 `STATE_EXITING` 收割时，收割器依次执行四步确定性清理：① 按 `(code_epoch, resume_state)` 查静态 `StaticDropMap` 精确析构 `inline_frame` 与 `spill_frame` 中所有存活托管句柄（或归还绑定的热 `Frame`）；② 封死邮箱（`mailbox_head.swap(CLOSED_PTR)`）并排空析构所有未消费 `MsgNode` 内的 `Envelope`；③ 清理 `ProcessDict` 与 `owned_resources`（关闭所属 `active` Socket、移交或销毁私有 ETS 表）；④ 归还 `spill_frame` 至 TLS 池。
* **Per-Process 堆配额记账**：每个进程在 `FrameZone` / 扩展统计中维护近似私有堆字数账本，防止单进程无界累积容器拖垮全局内存。

#### 3. 迭代式析构（Iterative Drop Worklist）与大容器异步回收（防爆栈 + 防卡核）

针对深层嵌套结构（如 10 万节点的递归链表/树枚举）与巨型容器（如百万元素 `OrderedMap` / `SharedVec`）的两类析构风险，运行时同时强制执行两条保护：
1. **显式工作栈迭代析构（根除递归 `Drop` 栈溢出）**：`Value::drop` 与容器销毁严禁沿子引用直接做 C 栈递归调用；一旦检测到嵌套复合子节点，立即转入每线程复用的 `TLS_DROP_WORKLIST: Vec<Value>` 循环弹出子节点迭代释放，即便析构 100 万层退化单链表也仅消耗常数级 C 栈空间。
2. **规模阈值后台分批卸载（根除毫秒级 Drop Bomb 卡核）**：当迭代释放累计元素数或单容器长度 `> 256` 时，当前调度 Worker 立即停止原地释放，将剩余 `Worklist` 指针包 $O(1)$ 推入独立低优后台回收队列分批销毁，保证 Worker 调度帧尾延迟恒定在微秒级。

## 5. 五大跨核并发协议闭合规则与无锁不变量清单

本章定义所有跨线程交互的精确闭合协议——**任何跨核操作绝不依赖“提前 `resolve` 一次代次”的乐观假设，必须在最终原子动作处或消费侧完成闭环校验**。

### 5.1 协议一：末跳代次校验（Final-Action Generation Check）与驻留 `ProcessCold` 协议

1. **消息投递末跳验代**：
   - 发送方从 `target: Pid` 提取 `(slot_idx, target_gen)`，先快速读取 `slot.generation.load(Acquire) == target_gen` 及 `(flags & FLAG_EXITING) == 0`（快速过滤已死目标，免分配节点）；
   - 将 `target_gen` 写入 `MsgNode.target_gen` 后执行 Vyukov `prev = mailbox_head.swap(node, AcqRel)` 入链；
   - **消费侧闭合兜底**：消费者在 `pop_front_envelope` 或 `cursor_peek` 取到任何数据节点时，必须比对 **`node.target_gen == live_gen`**；若失配（说明该节点来自上一代已收割进程与当前新进程复用之间的极窄并发窗口），消费者直接原地 `drop(env)`、扣回 `approx_qlen / approx_qbytes_kib` 并回收 `MsgNode`，静默跳过——在可观测语义上完全等价于“向刚死亡的旧进程发信被丢弃”。
2. **`link` / `monitor` 锁内二次验代协议**：
   - 调用方定位双端槽位 `(slot_a, slot_b)` 并获取持久驻留的 `(cold_a, cold_b)` 引用（因 `ProcessCold` 永不释放，获取引用与加锁绝对无 UAF）；
   - 按 `min(idx_a, idx_b) -> max(idx_a, idx_b)` 顺序获取双端 `link_lock`；
   - **锁内闭合校验**：持锁状态下同时核对 `slot_a.generation.load(Acquire) == a.gen`、`slot_b.generation.load(Acquire) == b.gen` 且双端 `flags` 均不含 `STATE_EXITING | FLAG_EXITING`；由于 `reap` 清空邻接表与封存代次也必须获取同一把 `link_lock`，锁内校验通过即严格证明建边与收割满足全序互斥，不漏发任何一条 `EXIT` 或 `DOWN('noproc')`。

### 5.2 协议二：邮箱「空扫描 → 判通知位 → 装定时器 → CAS 挂起」线性化协议

为彻底消除“消费者扫到空邮箱之后、挂起或装定时器之前生产者推入新消息导致丢唤醒并睡满超时”的经典竞态，生产者与消费者围绕 `PCB.flags` 中的 `FLAG_SCHEDULED (1<<7)`（执行核独占令牌）与 `FLAG_NOTIFIED (1<<8)`（生产者唤醒屏障）严格按以下顺序协同：

```text
生产者 (Producer: push + notify_slot)              消费者 (Consumer Worker: scan -> timer -> park)
------------------------------------------------   ----------------------------------------------------------
P1. prev = mailbox_head.swap(node, AcqRel)         C1. RUNNING 态下(持有 FLAG_SCHEDULED, 清零 FLAG_NOTIFIED)
P2. (*prev).next.store(node, Release)                  扫描邮箱至末尾看到 (*tail).next == null (无匹配消息)
P3. loop CAS(slot.flags):                          C2. 快速预检: 若 flags 含 FLAG_NOTIFIED | FLAG_EXITING
    - 若 state == WAITING 且 !SCHEDULED:               或 call_epoch == CALL_READY -> 不装定时器，直接清除
      CAS -> RUNNABLE | SCHEDULED | NOTIFIED           FLAG_NOTIFIED 重新排入本地 runq 重扫!
      成功后唯一认领入队权，推入 runq 并唤醒核      C3. 若 timeout 为有限正值: 在本地 recv_wheel 原地改期或插入
    - 否则 (目标正处于 RUNNING 或 RUNNABLE):           (写 wait_timer_handle = full_64b_handle, epoch = E)
      CAS -> cur | FLAG_NOTIFIED (打上通知屏障)    C4. 原子提交挂起 CAS(slot.flags):
                                                       - 若观察到 FLAG_NOTIFIED | FLAG_EXITING | CALL_READY:
                                                         CAS 清除 FLAG_NOTIFIED 保持 RUNNABLE | SCHEDULED，
                                                         直接推回本地 runq 重扫(保留 wait_timer_handle 供下次改期)
                                                       - 仅当确认无 NOTIFIED 时:
                                                         CAS(RUNNING | SCHEDULED -> WAITING) 原子释放独占令牌!
```

**线性化完备性证明**：由于 P1/P2（`Release` 发布节点）严格先于 P3（`AcqRel` 修改 `flags`），而 C1（`Acquire` 读链尾为空）严格先于 C4（`AcqRel` 尝试卸下 `FLAG_SCHEDULED` 切入 `WAITING`）：
* 若 P3 先于 C4 完成：`flags` 必含 `FLAG_NOTIFIED`，C4 必然拦截挂起并重扫读到 P2 发布的节点；
* 若 C4 先于 P3 完成：P3 必然观察到 `WAITING & !SCHEDULED`，成功认领 `SCHEDULED` 并将进程重新推入 `runq` 唤醒。**不存在任何既不重扫又不唤醒的交错路径。**

### 5.3 协议三：时间轮节点自失效兜底与完整 `TimerHandle` 异核取消协议

1. **`RecvWait` 节点自失效是 100% 正确性保证**：
   - `WheelNode<RecvWait>` 固定 **32 Bytes**（24B 节点头 + 8B `RecvWait { slot: u32, epoch: u32 }`）。
   - `ConsumerZone.timer_epoch` 为槽位持久单调递增计数器（**每次唤醒与每次新进程 `activate_for_spawn` 均递增 `+1`，绝不归零**）。
   - 当 `recv_wheel` 到期弹出 `RecvWait { slot, epoch }` 时：先尝试对 `slot.flags` 执行 `CAS(WAITING & !SCHEDULED -> RUNNABLE | SCHEDULED | TIMEOUT_FIRED)` 取得独占访问权；随后读取 `ConsumerZone.timer_epoch`——**若 `cz.timer_epoch != item.epoch`，证明该节点是历史残留陈旧节点，立即撤销 `TIMEOUT_FIRED` 静默丢弃（若期间无 `FLAG_NOTIFIED` 则归还 `WAITING`）**。
2. **按完整 64-bit `TimerHandle` 删除仅作空间回收优化（杜绝截断 ABA 误删）**：
   - `ConsumerZone.wait_timer_handle` 存储未截断的完整 64 位 `TimerHandle`（`[wheel_gen: 32b | wheel_slot: 32b]`），`wait_timer_worker` 存储所属 Worker 编号；
   - 异核回收队列定义为 `remote_cancels: Injector<TimerHandle>`（8B 完整句柄，**严禁仅传裸 `u32` 槽号调用无代次删除**）；原核排空 `remote_cancels` 或切回 `'infinity'` 释放旧槽时统一调用 `recv_wheel.remove(full_handle)`——若该槽此前已自然到期并被分配给另一进程 Q，`wheel_gen` 必然失配，`remove` 安全返回 `None`，**绝不可能误删进程 Q 的活跃定时器**。

### 5.4 协议四：`call_epoch` 嵌入 `caller_gen` 的四态直通回复防 ABA 协议

* `PCB.call_epoch` 编码升级为：`[caller_gen: 28b | local_seq: 34b | state: 2b]`（高 62 位整体作为 `reply_token` 随请求发出，单进程支持 171 亿次同步调用不回绕，且天然绑定当前调用方 28 位存活代次）。
* 服务端或异步子进程调用 `reply_to` 时：
  - **快路径（`<= 24B Copy` 值）**：直接对 `caller_slot.call_epoch` 执行单次 64 位 `CAS((reply_token << 2) | CALL_WAITING -> (reply_token << 2) | CALL_WRITING)`——**在同一条原子指令内同时锁定了调用方存活代次 `caller_gen`、当前调用序号 `local_seq` 与等待态**；即便调用方超时退出、槽位被新进程复用，`caller_gen` 必然改变，迟到回复的 `CAS` 100% 失败并在发送侧原地丢弃。
  - **大载荷/托管值邮箱回退路径**：先核对 `call_epoch == Waiting(reply_token)`，封装 `Envelope::GenReply`（同时携带 `target_gen = caller_gen` 与 `reply_token`）入箱；调用方消费时双重校验 `node.target_gen == self.gen && env.reply_token == expected_token`。

### 5.5 协议五：系统信号豁免邮箱上限、因果保序与条数+字节双维背压

1. **系统信号无条件入箱与因果保序兼容**：当进程配置了 `max_mailbox_len`（或字节硬上限）时，容量拦截与 `MailboxOverflow` 熔断**仅作用于用户态业务信封（`GenCall / GenCast / UserInfo`）**；系统级控制与容错信号（`SysExit / SysDown / SysControl`）在 `push_envelope` 中**享有无条件豁免权，直接追加进同一条 Vyukov MPSC 邮箱链尾**。这既保证了极端过载下监督树的死亡通知与停机指令 100% 送达，又完整保留了同一条链表上的点对点因果序（进程 A 死前发出的业务消息物理上必然排在 A 的 `SysExit / SysDown` 之前）。
2. **条数 + 字节数双维自适应背压**：
   - $\le 64\text{ B}$ 内联消息（占 95%+ 高频通信）：`MsgNode.byte_len_kib = 0`，发送方**仅递增 Line 0 的 `approx_qlen`**（单缓存行零额外开销）；
   - $\ge 1\text{ KiB}$ 大载荷消息：`byte_len_kib = bytes.div_ceil(1024)`，发送方同步递增 `approx_qbytes_kib`，消费或收割排空时对称扣减；
   - 发送方 Reductions 扣费公式升级为：`cost = (1 + (qlen >> 6) + (qbytes_kib >> 6)).min(64)`（积压每增加 64 条小消息 **或** 每增加 `64 KiB` 待处理载荷，发送方每次 `!` 多扣 1 Reduction，精准遏制大包内存打爆）。

### 5.6 核心无锁协议不变量清单（Loom 与确定性压力测试强制覆盖项）

| 编号 | 协议域 | 必须恒成立的系统不变量（Invariant） |
| --- | --- | --- |
| **INV-1** | **Vyukov 哨兵归位** | `mailbox_stub` 至多在链表中出现 1 次（由 `FLAG_STUB_LINKED` 追踪）；仅当 `mailbox_head.swap(&stub) == last` 时方可回收堆节点 `last`，且 `&mailbox_stub` 绝不进入 `TLS_MSG_NODE_POOL`。 |
| **INV-2** | **双槽书签防悬垂** | 任何堆 `MsgNode`（无论是中间摘除、队首哨兵推进、抑或尾节点变墓碑/归位回收）在退回节点池前，凡 `recv_marks[i].prev_node == retired` 必须同步修正为有效前驱或新 `mailbox_tail`。 |
| **INV-3** | **挂起唤醒零丢失** | 不存在“消息已入链且消费者未消费，同时目标最终停留在 `STATE_WAITING` 且不在任何 `runq` 中”的可达状态。 |
| **INV-4** | **末跳代次隔离** | 任何 `node.target_gen != slot.generation` 的信封或 `reply_token.caller_gen != slot.generation` 的直通回复绝不被新进程用户代码观测到。 |
| **INV-5** | **驻留冷块零 UAF** | `ProcessSlot.cold` 一旦非空即指向生命周期覆盖整个 `ProcessRuntime` 的有效 `ProcessCold` 地址；双向建边与收割清空在双槽有序 `link_lock` 下严格串行化。 |
| **INV-6** | **时间轮零误删** | 任何同核或异核 `remote_cancels` 删除操作必须携带完整 32 位 `wheel_gen`；历史陈旧 `RecvWait` 到期绝不向新等待周期注入虚假 `FLAG_TIMEOUT_FIRED`。 |
| **INV-7** | **单令牌调度互斥** | 任意时刻一个 `slot_index` 在全机所有 `runq` / `next_slot` 与正在执行核中的总出现次数 $\le 1$（由 `FLAG_SCHEDULED` `0 -> 1` 唯一授权）。 |
| **INV-8** | **`call` 故障活性** | 对任意有限或 `'infinity'` 超时的 `gen_server:call`，若目标服务端在回复前终止，调用方必在有限步内收到 `Err(CallError::Exit(_))` 并释放临时监视边。 |

## 6. Stackless Cranelift、三档规模自适应水位与调度/I/O 边界

### 6.1 默认无栈 JIT + Per-Worker 热帧租约池（通吃 100 / 100K / 1M 三档规模）

实测表明，100 个热点 Actor、10 万长连接与 100 万常驻进程处在完全不同的物理缓存区间（`~60 KiB` L1/L2 热区 vs `~50 MiB` L3 边界 vs `~480 MiB` DRAM/TLB 区）。为避免“一刀切拆包拖慢 100 个热点 Actor”与“不拆包导致 100 万进程 OOM”的两难，执行引擎采用三层自适应架构：

1. **顶层循环默认无栈执行（消除千节点纤程栈 L2 抖动）**：
   - 经 `owned_table_points` 折叠后的单段 `receive ... after` 循环与 `behaviour(gen_server)` 主循环，在 **100 / 100K / 1M 全量级下一律直接在 Worker OS 线程栈上运行无栈 `resumable_jit`**，挂起时直接 `ret` 返回调度循环，**0 `corosensei` 纤程上下文切换、0 独立 64KiB 纤程栈占用**（1,000 个轮转 Actor 的活跃栈工作集从 `9.7 MiB` 骤降至 `< 400 KiB`，完全驻留 L2 Cache）。
   - `IoFiberPermit`（上限 `2,048`）仅在进程跨越未折叠深层同步调用栈中途需要挂起等待外部慢 I/O 时按需借用，I/O 恢复退回顶层后立即归还。
2. **Per-Worker 热帧租约池（Hot Frame Lease）与 `PCB.inline_frame` 冷压缩**：
   - **寄存器槽宽核定**：在 Cranelift 强类型 ABI 下，每个标量/`Pid`/`Atom`/`Ref` 占 `1` 个 `u64`（8B），胖指针/句柄占 `1~2` 个 `u64`（8~16B）；`PCB.inline_frame: [u64; 16]`（128B）可原地容纳 **8~16 个跨挂起活跃变量**（覆盖 95%+ 标准库与业务 `gen_server` 的 `State` 字段）。当活跃变量超过 16 字时，存入每进程生命周期内复用的 `spill_frame_ptr`（不在每次挂起时重复 `alloc/free`，仅在 `hibernate` 或 `reap` 时归还）。
   - **双水位自适应策略**：每个 Worker 维护容量为 `HOT_FRAME_LEASE_CAP = 1,024` 的热执行帧租约配额（全机总热帧内存恒定封顶于 `~5.7 MiB × Workers`）：
     - **水位内（$\le 1,024$/核，覆盖 100 Actor 全集及 100K/1M 下的帕累托活跃热集）**：进程挂起于 `WaitReceive` 时保持 `frame_mode = HotFrameLeased`，**原位保留热寄存器缓冲不拆包、不拷贝**，唤醒即刻恢复执行；
     - **超水位（大规模驻留冷进程）或显式 `hibernate`**：自动将当前恢复点活跃槽压入 `PCB.inline_frame[0..K]`（置 `frame_mode = Inline128B`），并将热缓冲当场退回当前 Worker 的 `TLS_FRAME_BUFFER_POOL` 移交给新唤醒进程；
   - **`spawn` 全链路 TLS 对象池**：`spawn` 直接从当前 Worker 的 `TLS_VM_PROC_POOL` 取预热好的帧壳与缓冲，进程 `Exited` 时原路归池，将短命进程生灭从 6 次堆分配降为 **0 次堆分配**。

### 6.2 `4000 Reductions` 公平调度、回退协议与 `high_runq` 防饿死契约

每个 Scheduler Worker 维护以下完备调度规则：
1. **`next_slot` 同核热传递与满位回退**：进程 A 唤醒同核空闲进程 B 时，仅当 ① `!high_prio`、② 当前时间片剩余 `reds_left > 64`、③ `B.sched_hops < 2`、且 ④ 当前 Worker `next_slot.is_none()` 时，才将 `(B, reds_left)` 放入 `next_slot` 并递增 `B.sched_hops += 1`；**若 `next_slot` 已被前一次唤醒占用或已满 2 跳，立即清零 `B.sched_hops = 0` 并回退压入本地 `normal_runq`（若异核空闲则触发 `wake_any_preferred`）**。
2. **跨核亲和入队与低开销唤醒协议**：唤醒归属异核（`B.home_worker != current_worker`）的进程（特别是等待 `CALL_READY` 的调用方或绑定本地 `recv_wheel` 槽的进程）时，压入目标核的 `remote_queues[home].ext_normal / ext_high`；仅当 `parked_count.load(Relaxed) > 0` 时才发出 `fence(SeqCst)` 并通过 `idle_bits.fetch_and(!mask, SeqCst)` 精确唤醒对应休眠核（满载压测时 `parked_count == 0`，热路径 **0 `SeqCst` 屏障、0 系统调用**）。
3. **`HIGH_RUNQ_BURST_LIMIT = 8` 防饿死硬上限**：Worker 消费 `high_runq` / `signal_chunks` 维护连续计数器 `high_burst`；每连续执行 **8** 个高优先级任务或信号块后，即使 `high_runq` 仍有积压，也**强制穿插执行 1 次双时间轮 `tick_wheels_and_io` 与 1 个 `normal_runq` 普通进程时间片**，彻底杜绝大扇出强杀风暴或高频系统进程饿死普通业务与超时自救。

### 6.3 代码映像钉住（`CodeImage` Pinning）、Dirty NIF 与分片 I/O 边界

1. **挂起进程钉住 `CodeImage`（防热升级悬垂指针）**：`ConsumerZone.code_epoch` 关联 `cel-code-lifetime` 中的活跃版本槽。进程创建或热升级切入新版本时递增对应 `CodeImage` 的分片时代活跃计数（Epoch Ref），进程收割（或通过 `Mod:loop` / `code_change` 切出旧版本）时递减；**只要仍有任一挂起进程的 `resume_fn` 或 `StaticDropMap` 指向旧 `code_epoch`，旧机器码映像绝不卸载释放**。
2. **Dirty NIF 显式 Safepoint 边界**：普通同步 NIF/内建函数严禁执行阻塞系统调用（单次执行须 `< 50 µs`）；可能阻塞的磁盘/重计算外部函数必须在编译器层显式标注为 `dirty_io` / `dirty_cpu` 异步点——由编译器为其生成正式挂起 `resume_state` 与 `StaticDropMap` 切片后提交独立 Dirty 线程池，绝不允许在未保存状态的任意普通函数调用点中途挂起。
3. **分片 I/O `home_worker` 归属与统一信封唤醒**：网络 Socket（如 `tcp:active_once` / `active_n`）的 fd 在激活时固定注册到当时所在 Worker 的分片 `DirectPoller`（epoll / IOCP / kqueue）中；**即便所属进程后续因 Work-Stealing 迁移到异核执行，也绝不跨核迁移内核 epoll fd 注册**——当原核 Poller 收到 fd 就绪事件时，直接将其封装为内部 `Envelope`（如 `{'tcp', sock, bytes}`）推入该进程 `Pid` 的统一无锁 MPSC 邮箱并调用标准 `notify_slot` 唤醒，使网络 I/O 与普通消息 100% 共享同一条闭合唤醒链。

## 7. 分阶段详细开发计划与量化验收门禁

基于当前 `next_perf` 已落地的 C1M 骨架（`dc4ae0f6`），后续闭环升级按以下四个可独立验证的工程阶段推进：

### Stage 1：并发协议闭合与故障语义加固（P0 安全与正确性）
* **改造文件**：`src/cel-proc/src/{pcb.rs,envelope.rs,runtime.rs,table.rs}`、`src/cel-timer/src/wheel.rs`、`src/cel-nested-vm/src/cranelift_jit/host_call.rs`。
* **核心任务**：
  1. `ProcessCold` 改为与 `ProcessPage` 等寿命的按槽持久驻留块（收割持锁清空并写 `sealed_gen`，移除 `drop(detached_cold)`），并在 `link` / `monitor` 双槽锁内补齐双端 `generation` 与 `!FLAG_EXITING` 二次校验；
  2. `MsgNode` 扩展为 80B（写入 `target_gen: u32` + `byte_len_kib: u32`），消费端末跳丢弃跨代陈旧节点；系统信号（`SysExit / SysDown / SysControl`）显式豁免 `max_mailbox_len`，背压计入 `approx_qbytes_kib`；
  3. `ConsumerZone` 保存完整 64-bit `TimerHandle` + `wait_timer_worker`，`remote_cancels` 升级为 `Injector<TimerHandle>` 调用代次安全 `wheel.remove(handle)`；收紧 `park_or_reschedule_slot` 先判 `FLAG_NOTIFIED` 再装轮协议；
  4. `call_epoch` 高 28 位嵌入 `caller_gen`；补齐 `gen_server:call` 同核直通 `Exited` 透传与异步 `Park` 前惰性 `call_monitor`（服务端中途死亡微秒级返回 `CallError::Exit`），宿主侧 `call` 强制带 `Duration` 超时；
  5. 审计所有 `extern "C"` JIT helper 补齐零 unwind / `catch_unwind` $\rightarrow$ `force_safepoint` 边界。
* **量化验收门禁**：
  - 新增确定性并发交错与高并发压力测试（覆盖：并发 `reap` 与 `link/send`、旧定时器到期复用后异核延迟取消、`gen_server:call` 中途服务端 `panic`/`'kill'`、槽位快速复用跨代迟到回复）100% 零 UAF、零死锁、零串信；
  - `1,000,000` 定时器原地改期 / 跨核取消吞吐 $\ge 5\text{M ops/s}$，p99 `< 2 µs`。

### Stage 2：默认无栈 JIT、每核热帧租约池与 `spawn` TLS 对象池（P0 跨语言性能与内存）
* **改造文件**：`src/cel-nested-vm/src/{proc_engine.rs,owned_async.rs,resumable_jit.rs}`。
* **核心任务**：
  1. 顶层单段 `receive` / `gen_server` 循环默认直接在 Worker 栈运行无栈 `resumable_jit`（解除前 2,048 个简单进程对 `corosensei` 纤程栈的默认占用）；
  2. 实现 `Per-Worker` 热帧租约池（`HOT_FRAME_LEASE_CAP = 1,024`/核）：水位内挂起零拆包保留热帧，超水位或 `hibernate` 自动将活跃槽压入 `PCB.inline_frame[0..16]`（超出走进程复用 `spill_frame`）并归还 `RegisterBuffers` 至 TLS 池；
  3. 建立 `TLS_VM_PROC_POOL` 复用进程壳与寄存器缓冲，消除 `.cer` `spawn` 的 6 次堆分配。
* **量化验收门禁（2-vCPU Linux `--release` 5 轮中位）**：
  - `.cer C1M` `100,000` 带 60s 超时常驻物理内存从 `6,140 B/proc` 降至 **$\le 750\text{ B/proc}$**；`1,000,000` 活跃 `.cer gen_server` 总 RSS **$\le 1.0\text{ GiB}$**（优于 Rust Tokio `1.23 GiB`、Erlang `2.68 GiB`、Go `~3.03 GiB`）；
  - `.cer` `spawn_4k` 吞吐从 `134.8K ops/s` 提升至 **$\ge 800\text{K ops/s}$**；
  - `actor_ring_1000`（200K 跳）从 `224.5 ms` 压至 **$\le 55\text{ ms}$**（追平 Go `51.2 ms`，超越 Erlang `87.6 ms` 与 Tokio `80.2 ms`），同时 100 Actor 热档 `call_1to1_40k` 保持 **$\ge 1.95\text{M calls/s}$** 零退化。

### Stage 3：调度防饿死、迭代式析构、`pg` 批量共享与大规模 THP 大页（P1 生产韧性）
* **改造文件**：`src/cel-proc/src/{runtime.rs,table.rs}`、`src/celc-mir/src/sum_layout.rs`、`src/cel-code-lifetime/`、`src/celc-parser/src/proc_syntax.rs`。
* **核心任务**：
  1. `pop_next_work` 实装 `HIGH_RUNQ_BURST_LIMIT = 8` 防饿死穿插调度；
  2. `Value::drop` 实装 `TLS_DROP_WORKLIST` 显式迭代析构 + `> 256` 节点后台异步回收；
  3. `ProcessTable` 在 `>= 8` 页时启用 `2 MiB` 对齐块与 Linux `MADV_HUGEPAGE`；`pg` 多播实装 `Arc` 批量预增引用计数；
  4. `ConsumerZone.code_epoch` 接入 `cel-code-lifetime` 挂起映像钉住；前端实装 `^pin` 堆结构相等编译期性能告警。
* **量化验收门禁**：
  - 析构 20 万层嵌套退化单链表 0 栈溢出，同核并发 Actor 帧 p99 抖动 `< 200 µs`；
  - 50,000 关联子进程 `'kill'` 强杀风暴下，同机普通 `gen_server:call` 持续响应零饿死，全树收割完成 `< 50 ms`；
  - 10 万条积压下的 `^ref` 书签选择性接收延迟保持 $O(1)$（`< 5 µs/op`）。

### Stage 4：Feature Flag 影子双跑、差分验收与四语言回归封板（P1 平滑演进）
* **改造文件**：`src/celc-actor/`、`stdlib/std/{supervisor,sys}.cer`、`tests/performance/extended/`。
* **核心任务**：
  1. 保留编译/运行期 feature flag（`legacy-scheduled-actor`），支持旧 `actor Name { on ... }` 语法在旧后端与新版单态化 `gen_server` 后端之间切换及影子双跑行为差分比对；
  2. 对齐 `std/supervisor.cer` 重启风暴策略、`std/sys.cer` 与 `observer` 线上指标，并将 `tests/performance/extended/extended_actors.cer` 接入 C1M 跨语言常态回归门禁；
  3. 全量 15 套件性能回归与影子双跑零差分验证通过后，再将默认后端切换至 C1M 并归档旧控制面。
* **量化验收门禁**：
  - 全工作区 `cargo test`、149 项 stdlib 测试、180 项示例测试及 `cargo clippy -- -D warnings` 100% 零警告通过；
  - 1M Idle (`<= 360 MiB`)、1M Linked (`<= 480 MiB`)、1M `.cer gen_server` (`<= 1.0 GiB`) 及四语言（Cel / Go / Erlang / Rust Tokio）基准全项达标。
