# 百万级 Erlang-on-Cel Actor 运行时与编译器系统设计

> **文档定位（目标架构规范 / RFC）**：本文档定义 Cel 下一代百万级（C1000K / C1M）Erlang 进程式 Actor 子系统的目标架构、字节级内存布局、并发协议与四阶段重构路线。关于当前已落地运行时的源码剖析，请参见同目录 [actor-messaging.md](actor-messaging.md)、[scheduler-and-resumable-jit.md](scheduler-and-resumable-jit.md) 与 [wait-registry-and-timers.md](wait-registry-and-timers.md)。

## 1. 设计背景、目标与现状诊断

### 1.1 核心设计目标

本设计旨在为 Cel 构建一套兼具 **Erlang/OTP 纯正并发容错哲学** 与 **静态强类型 + Cranelift JIT 原生机器码吞吐** 的下一代百万级 Actor 子系统，达成以下四个硬指标：

1. **纯正 Erlang 进程语义**：底层统一为「主动进程（Process）+ 单一统一邮箱 + 选择性接收 `receive ... after` 循环 + 去中心化信号传播（`link` / `monitor` / `trap_exit` / `'kill'` $\rightarrow$ `'killed'`）」；用户层同时支持轻量化 `spawn` 临时/自由循环进程与编译期零开销展开的 `behaviour(gen_server)` 标准服务。
2. **百万级低内存常驻**：单个挂起在 `receive ... after` 上的带状态空闲 Actor 物理内存（含 320B PCB、128B 内联局部变量帧、内嵌邮箱哨兵与 32B 时间轮槽位）控制在 **320 ~ 360 Bytes** 以内，**100 万个带超时保护的并发驻留 Actor 总内存 $\le$ 360 MiB**。
3. **全核无全局锁线性扩展**：彻底消除单线程控制面驱动器、全局生命周期读写锁与跨核缓存行伪共享，所有寻址、入箱、同核超时改期与调度流转均为 $O(1)$ 无锁或线程私有操作。
4. **严格公平与确定性低尾延迟**：引入统一的 `4000 Reductions` 抢占账本（覆盖循环计算、发送方背压惩罚与大邮箱扫描扣费）、受限同核热传递 `next_slot` 以及控制流与业务流物理隔离的双实例分层时间轮。

### 1.2 现有 Actor 实现的结构性瓶颈对照

对现有 `src/cel-nested-vm`、`src/cel-scheduler` 与 `src/celc-actor` 源码的审计表明，当前实现偏向「面向对象式被动 RPC 方法桩」，距离百万级 Erlang 进程模型存在 6 处结构性卡点：

| 维度 | 现有实现位置与机制 | 语义偏差与百万级扩展瓶颈 | 本方案重构方向 |
| --- | --- | --- | --- |
| **执行与控制流** | `scheduled_actor.rs`：被动 `actor Name { on Handler() }`，挂起时霸占独占回合（Turn） | 控制流反转；Handler 内 `await`/`receive` 会锁死整个 Actor，无法响应其他消息或表达空闲 `after` 心跳 | 主动进程循环函数为唯一底座；`gen_server` 编译期单态化展开为统一 `receive ... after` 循环 |
| **邮箱与事件通道** | `mpsc_inbox.rs` + `ref_actor.rs` + `down()` + `receive_exit()` + 硬编码 `TcpEvent` | 输入被割裂为 5 套互不相通的机制，`receive` 仅能按 `Ref` 等待 RPC 返回值，且 `OnceLock<Recycle>` 每初始化邮箱常驻额外堆结构 | 单进程唯一无锁 MPSC 邮箱（PCB 内嵌 8B 哨兵头实现空闲 0 堆节点），统一承载 `Call`/`Cast`/`Info`/定时器/`EXIT`/`DOWN`/网络 `active` 事件 |
| **寻址与类型路由** | `actor_directory.rs`（`1024 × 1024` 无锁分页 `ArcSwapOption`）+ 强绑定单类型的 `ActorRef<T>` | 每个实例需独立 `Arc<T>` 堆分配且单调 ID 不复用槽位；`pg` 返回裸 `u64` 无法与 `ActorRef<T>` 互通，异构 Actor 无法统一编组广播 | `64-bit Pid`（28-bit 代次 + 24-bit 槽号）+ 二级惰性分页平铺 `ProcessTable`；静态 `Pid<M>` 与动态擦除 `Pid` 双层安全桥接 |
| **定时器架构** | `local_actor.rs:570`：单线程 `"cel-local-actors"` + `Mutex<Sender>` + `BTreeMap` | 完全未接入 `cel-timer` 分层时间轮；百万 Actor 挂载 `send_after` 或超时会造成单锁单核雪崩 | 裁撤单线程驱动；每个 Scheduler Worker 内嵌物理隔离的 `recv_wheel`（32B/节点）与 `biz_wheel`（96B/节点）双分层时间轮 |
| **生命周期与信号** | `scheduled_actor.rs:253` & `actor_lifecycle.rs`：全局单把 `Owner.life: RwLock<Lifecycle>` | 全 VM 所有 `links`/`monitors`/`traps` 共用一把全局读写锁，高频生灭时多核写锁争抢严重 | `PCB` 原子信号位 + `ProcessCold` 局部 `SmallVec` 邻接表与宿主资源表 + 大扇出分块并行广播 |
| **挂起帧与调度公平** | `fiber.rs`（`MAX_IO_FIBERS = 2048`）+ `16B Arc<dyn Runnable>` + `128` 跳满预算尾直传 | 超 2048 挂起回退慢路径；`Runnable::run` 连跳 128 次不扣减总预算会饿死同核定时器与排队任务 | Stackless Cranelift 状态机 + PCB 128B（16 槽）内联帧与静态 `DropMap`；4B `u32` 双优先级队列 + 1~2 跳共享余额 `next_slot` |

### 1.3 整体运行时分层架构

```mermaid
flowchart TB
    subgraph UserLayer["用户层语法 (.cer)"]
        AdHoc["spawn / spawn_link / spawn_monitor\n自由尾递归函数 + 多阶段 receive...after"]
        GenSrv["behaviour(gen_server)\nhandle_call / handle_cast / handle_info / terminate"]
    end

    subgraph CompilerLayer["编译器降级层 (celc-actor / celc-async-mir / Cranelift)"]
        Mono["编译期零开销单态化展开\n1-Byte Envelope Tag 跳转表 + 双槽 recv_marks 书签识别"]
        Stackless["Stackless Cranelift 机器码分段 + 静态 DropMap\n循环头 Reductions 合并计费 + EXITING 位中断检查"]
    end

    subgraph RuntimeCore["百万级无锁进程底座 (Process Runtime)"]
        PTable["二级惰性分页无锁 ProcessTable\n64-bit Pid [node:12 | gen:28 | slot:24] O(1) 直达"]
        PCB["320B 缓存行冷热分离 ProcessSlot (PCB)\nLine 0 跨核原子区+内嵌哨兵 | Line 1..4 独占区 + 128B 内联帧"]
        MBox["无锁侵入式 MPSC 统一邮箱\ntail / save_cursor / save_prev + 双槽 recv_marks + 64B Envelope"]
    end

    subgraph WorkerEngine["Per-Worker 调度与双时间轮引擎 (每个 OS 线程独占)"]
        RunQ["4B u32 槽位双优先级队列\nhigh_runq + normal_runq + 共享余额 next_slot"]
        RecvWheel["实例 A: recv_wheel (线程私有零锁)\nHierarchicalWheel<RecvWait> (32B/节点, 原地改期)"]
        BizWheel["实例 B: biz_wheel (分片细锁)\nHierarchicalWheel<BizTimer> (96B/节点, 跨核 O(1) cancel)"]
        Poller["IdlePollHook 分片 I/O (epoll+eventfd / IOCP+Parker / kqueue)\n阻塞超时对齐 min(recv_due, biz_due)"]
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
| **创建与原子绑定** | `spawn(fn) -> Pid<M>` / `spawn_link(fn) -> Pid<M>` / `spawn_monitor(fn) -> {Pid<M>, MonitorRef}` | 从本地 Worker FIFO 空闲槽环 $O(1)$ 分配 `ProcessSlot`；`link` 与 `monitor` 保证在新进程入队被调度**之前**原子建立完毕，杜绝出生即退出的竞态信号丢失 |
| **自身身份与擦除** | `process:self() -> Pid` / `process:as_any(p: Pid<M>) -> Pid` | `Pid` 为 8 字节 `Copy` 值类型；强类型 `Pid<M>` 可零成本擦除为通用 `Pid` 存入 `pg`、注册表、定时器或跨异构模块传递 |
| **异步消息发送** | `target ! msg`（或 `process:send(target, msg)`） | 无阻塞异步投递：目标已死静默丢弃（符合 Erlang `!` 语义）；根据目标邮箱深度 `approx_qlen` 动态扣减发送方 `1..=64` Reductions 实现自适应背压 |
| **选择性接收** | `receive Pattern [when Guard] -> Body; ... [after Timeout -> TimeoutBody] end` | 扫描当前进程唯一邮箱：匹配成功通过 `save_prev` $O(1)$ 摘除节点并复位 `save_cursor`；无匹配时按 `'infinity'`（零定时器挂起）、`0`（非阻塞内联跳转）、`1..MAX-1`（挂载 `recv_wheel`）三档分流 |
| **业务定时器** | `timer:send_after(ms, target, msg) -> TimerRef` / `timer:cancel(tref) -> bool` | 挂载至当前 Worker 的 `biz_wheel` 实例；`cancel` 通过 `TimerRef` 位域 $O(1)$ 定位所属分片摘除，精确返回是否赶在触发前取消成功 |
| **关联与信号控制** | `process:link(pid)` / `process:unlink(pid)` / `process:trap_exit(enable) -> bool` / `process:exit(pid, reason)` | 双向异常传播控制；`trap_exit(true)` 将外部非 `'kill'` 退出信号转化为邮箱 `Info::Exit(from, reason)` 消息 |
| **单向存活监视** | `process:monitor(pid) -> MonitorRef` / `process:demonitor(mref, flush: bool) -> bool` | 目标不存在或已退出时立即向观察者邮箱投递 `Info::Down(mref, pid, 'noproc')`；`flush = true` 自动清理邮箱内同 `mref` 的残留 `Down` 消息 |
| **休眠与线上自省** | `process:hibernate()` / `process:info(pid)` | `hibernate` 释放溢出扩展帧与容器冗余容量将驻留内存压至 $\le 320\text{ B}$；`info` 无锁读取队列深度、累计 Reductions 与运行状态 |

**`receive ... after Timeout` 三档快路径与静态类型单字编码契约**：
* **统一单寄存器 ABI（`INFINITY = u64::MAX`）**：为在静态强类型下兼顾 Erlang 动态传入 `'infinity'` 的表达力，`after <expr>` 同时接受原子字面量 `'infinity'`、整数表达式 `ms: u64` 以及标准库枚举 `Timeout`（`Timeout::Ms(u64) | Timeout::Infinity`），在 MIR 与 Cranelift 层统一折叠为单个 `u64` 寄存器（`'infinity'` 与 `Timeout::Infinity` 编码为哨兵值 `u64::MAX`，零额外字节）。
* **档位 1 —— 无 `after` 或 `'infinity'`（`timeout == u64::MAX`，零定时器路径）**：挂起时**完全不触碰 `recv_wheel`**（0 时间轮节点分配，100 万挂在 `'infinity'` 上的常驻进程总内存仅 `320.0 MiB`）；若源码直接书写字面量 `after 'infinity' -> ...`，编译器前端直接对 `TimeoutBody` 执行死代码消除（DCE），产出与无 `after` 完全一致的机器码。
* **档位 2 —— 非阻塞轮询（`timeout == 0`）**：同样**不触碰 `recv_wheel`、不挂起让出 Worker**；扫完当前邮箱无匹配消息后，直接在当前物理寄存器帧内联跳转至 `TimeoutBody` 执行（对齐 Erlang 经典的非阻塞排空邮箱惯用法）。
* **档位 3 —— 有限正超时（`0 < timeout < u64::MAX`）**：仅在邮箱扫完无匹配消息且超时为有限正毫秒数时，才挂载或原地改期本地 Worker 的 `recv_wheel` 并让出执行权。

### 2.2 模式一：`spawn` 自由进程与多阶段状态机

适用于一次性并发子任务、异步替 `gen_server` 执行重计算后直接回复调用方、或需要按协议阶段切换可接收消息集合（Selective Receive）的有状态连接协程（Atom 统一采用 Cel 单引号 `'atom'` 语法，`^var` 为 Phase 3 前端新增的相等绑定匹配糖）：

```cer
module gateway_session.
import tcp;
import process;
import gen_server;

// 场景 A：一次性临时关联进程，替主服务异步执行耗时计算并直接回复调用方
export spawn_heavy_worker(from: gen_server::From<i64>, input: i64): Pid ->
    spawn_link(fn() ->
        ans = expensive_hash_loop(input),
        // 直接向调用方四态直通回复槽或 alias 投递结果，然后以 'normal' 自然退出
        gen_server:reply_to(from, ans)
    end).

// 场景 B：多阶段协议协程 —— 阶段 1 只接收握手包，其他早到业务包暂留邮箱不丢弃
export start_connection(sock: u64): Pid ->
    spawn_link(fn() ->
        _ = tcp:active_once(sock),
        wait_handshake(sock)
    end).

wait_handshake(sock: u64) ->
    receive
        {'tcp', ^sock, <<"AUTH:", token/binary>>} ->
            case verify_token(token) of
                Ok(uid) ->
                    _ = tcp:active_n(sock, 32),
                    // 握手通过后切入阶段 2，复位游标即可自动消费握手期间早到的业务消息
                    session_loop(sock, uid, 0);
                Err(_) ->
                    _ = tcp:close(sock),
                    process:exit_self('auth_failed')
            end;
        {'tcp_closed', ^sock} ->
            process:exit_self('normal')
    after 5000 ->
        // 5 秒未完成握手自动超时关闭
        _ = tcp:close(sock),
        process:exit_self('handshake_timeout')
    end.

// 阶段 2：稳态会话循环 —— 平时挂在 receive 等待网络事件、内部推送或 15s 自身心跳到期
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

### 2.3 模式二：`behaviour(gen_server)` 标准服务与编译期零开销展开

`gen_server` 并非独立于进程之外的特殊虚拟机对象，而是遵循 Erlang/OTP 设计哲学的**编译期单态化模板**。用户声明 `State`、`Call`、`Cast`（及可选业务 `Info`），编译器自动生成统一消息分发循环，并在每个 `Call` 分支上将回复凭据细化为静态强类型的 `gen_server::From<ReplyTy>`。

#### 用户层代码形态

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

// 1. 初始化：返回立即就绪，并排入第一顺位 handle_continue 异步加载历史数据，不阻塞 Supervisor
init(room_name: String): gen_server::Init<State> ->
    _ = process:trap_exit(true),
    s = State { room_name, members: vec:new(), pending_tasks: 0 },
    gen_server:init_continue(s, 'load_snapshot').

// 2. 紧接 init 之后、在消费任何外部邮箱消息之前必然优先执行
handle_continue(tag: atom, s: State): gen_server::CastResult<State> ->
    case tag of
        'load_snapshot' ->
            _ = pg:join('rooms', clone(s.room_name), process:self()),
            // 30 秒无消息则进入超时检查以触发 hibernate 压缩内存
            gen_server:noreply_timeout(s, 30000);
        _ ->
            gen_server:noreply(s)
    end.

// 3. 同步请求处理：支持立即返回 reply_timeout，或返回 noreply_timeout 将强类型 From<R> 转交子进程异步回复
handle_call(req: Call, from: gen_server::FromAny, s: State): gen_server::CallResult<State> ->
    case req of
        Call::Join(pid) ->
            process:link(pid),
            s.members.push(pid),
            gen_server:reply_timeout(Ok(len(s.members)), s, 30000);

        Call::AsyncScore(raw) ->
            s.pending_tasks += 1,
            // 传入变体构造器标签（或由编译器按分支自动收窄），不消费已解构拥有型字段的 req，规避部分移动报错
            typed_from: gen_server::From<i64> = gen_server:bind_from(Call::AsyncScore, from),
            _ = spawn_link(fn() ->
                gen_server:reply_to(typed_from, raw * 10)
            end),
            gen_server:noreply_timeout(s, 30000);

        Call::MemberCount ->
            gen_server:reply_timeout(len(s.members), s, 30000)
    end.

// 4. 异步通知处理
handle_cast(msg: Cast, s: State): gen_server::CastResult<State> ->
    case msg of
        Cast::Broadcast(bytes) ->
            for m in clone(s.members) {
                m ! {'push', clone(bytes)}
            },
            gen_server:noreply_timeout(s, 30000)
    end.

// 5. 系统信号、定时器、空闲超时与非结构化消息统一出口
handle_info(info: gen_server::Info, s: State): gen_server::CastResult<State> ->
    case info of
        // 关联的临时计算进程正常结束
        gen_server::Info::Exit({_pid, ExitReason::Normal}) ->
            if s.pending_tasks > 0 -> s.pending_tasks -= 1 end,
            gen_server:noreply_timeout(s, 30000);

        // 关联进程被外部 exit(pid, 'kill') 强杀后，广播信号已自动降级为 'killed'，可在此安全捕获清理
        gen_server::Info::Exit({dead_pid, ExitReason::Killed}) ->
            s.members = remove_member(s.members, dead_pid),
            gen_server:noreply_timeout(s, 30000);

        // 其他关联异常退出
        gen_server::Info::Exit({dead_pid, _reason}) ->
            s.members = remove_member(s.members, dead_pid),
            gen_server:noreply_timeout(s, 30000);

        // 30 秒无任何消息到达，触发 hibernate 收缩内存等待下一条消息
        gen_server::Info::Timeout ->
            gen_server:noreply_hibernate(s);

        gen_server::Info::User(_raw) ->
            gen_server:noreply_timeout(s, 30000)
    end.

// 6. 优雅停机清理钩子（收到父 Supervisor 的 'shutdown' 或主动返回 Stop 时自动调用）
terminate(_reason: ExitReason, s: State) ->
    _ = pg:leave('rooms', s.room_name, process:self()).
```

#### 编译器单态化展开原理（消除动态分发与元组包装税）

在 Erlang BEAM 中，每次 `gen_server` 调用都需要堆分配嵌套元组 `{'$gen_call', {CallerPid, AliasRef}, Payload}` 并通过模块表动态派发 `Mod:handle_call/3`。在 Cel 中，`celc-actor` 在编译期将每个 `behaviour(gen_server)` 模块直接展开为静态内联的 Cranelift 循环函数：

1. **1 字节硬件信封标签分发**：底层 64B `Envelope` 自带 `kind: EnvelopeKind`（`GenCall = 0`、`GenCast = 1`、`UserInfo = 2`、`SysExit = 3`、`SysDown = 4`、`SysControl = 5`、`GenReply = 6`）。生成的主循环直接按 `envelope.kind` 生成机器码跳转表（Jump Table），内联进入本模块的 `handle_call`、`handle_cast` 或 `handle_info`，**零动态查找、零闭包分配**。
2. **父进程 `'shutdown'` 标准拦截**：当开启 `trap_exit(true)` 的 `gen_server` 收到来自 `parent_pid`（记录在 `ProcessCold.parent`）的 `SysExit(parent_pid, ExitReason::Shutdown)` 时，生成的主循环自动跳过 `handle_info`，直接调用 `terminate(ExitReason::Shutdown, state)` 并以 `'shutdown'` 退出，100% 符合 OTP 监督树停机协议。
3. **`gen_server:call` 四态直通回复槽（Fast Sync-Reply Slot）与 `alias` 防呆（对齐 `ReplySlot` 协议）**：
   * `PCB.call_epoch` 编码为 `[seq: 62b | state: 2b]`（`00 = Idle`、`01 = Waiting`、`10 = Writing`、`11 = Ready`）。调用方执行 `gen_server:call(srv, req, 5000)` 时推进至新一代 `seq` 并置为 `Waiting(seq, 01)`，将 `{ caller: self(), reply_token: seq }` 随 `Envelope::GenCall` 发往 `srv` 后立即挂起。
   * 当 `srv`（或接管 `From<R>` 的临时 Worker）调用 `reply_to` 时：
     - **同缓存行直通快路径（编译期判定为纯 `Copy` 无析构类型且载荷 $\le 24\text{ B}$，覆盖标量、小元组、`Pid`、`Result<i64, atom>` 等 90%+ 高频调用）**：先对 `caller.call_epoch` 执行 `CAS(Waiting(seq, 01) -> Writing(seq, 10))` 取得 `caller.fast_reply`（位于同一条 Cache Line 0 的 24B `UnsafeCell<[u64; 3]>`）的独占写权；写完返回值与 `fast_reply_meta` 后，以 `Release` 存储将 `call_epoch` 发布为 `Ready(seq, 11)`，并通过同核 `next_slot` 唤醒 `caller`（**全程仅触碰 Cache Line 0，零邮箱节点分配、零写撕裂**）。
     - **托管引用或大载荷回退路径（含引用计数析构句柄，或载荷 $> 24\text{ B}$）**：校验 `caller.call_epoch` 仍处于 `Waiting(seq, 01)` 后封装 `Envelope::GenReply`（携带 `reply_token = seq` 与完整 `type_tag_id` 析构元数据）推入 `caller` 邮箱唤醒。
   * **超时与强杀零擦除安全回收**：若 `caller` 超时唤醒或收到 `'kill'` 由通用收割器进入 `Exiting` 时观察到 `call_epoch == Writing(seq, 10)`，短暂自旋等待发布到 `Ready(seq, 11)`；由于直通槽在编译期已严格限制为纯 `Copy` 无 Drop 类型，通用收割器无需知晓返回值的具体业务类型即可直接将 `call_epoch` 安全推进至 `Idle(seq + 1, 00)`（而走邮箱的托管大载荷则随邮箱排空按 `Envelope` 类型标签精确析构）；此后任何迟到的 `reply_to` 发现 `seq` 失配，均**在发送侧原地释放丢弃**，彻底根治跨代撕裂、泄漏与迟到回复污染。

## 3. 容错信号语义与去中心化级联广播

### 3.1 Erlang 四大信号语义真值表

运行时严格执行 Erlang 的异常传播与 `'kill'` 一步降级契约，确保故障隔离与监督树自愈的数学完备性：

| 入站信号与来源 | 接收方 `trap_exit == false`（普通进程默认） | 接收方 `trap_exit == true`（Supervisor / 守护服务） |
| --- | --- | --- |
| **主动自杀** `process:exit_self(R)` | 立即以原因 `R` 终止自身，向所有 `links` 与 `monitors_in` 广播 `R` | **自杀不受 `trap_exit` 拦截**：同样立即以 `R` 终止自身并向外广播 `R` |
| **外部/关联正常退出** `Exit(from, 'normal')` | **静默忽略**，进程继续正常运行 | 转化为 `Envelope::SysExit(from, 'normal')` 推入统一邮箱尾并唤醒 |
| **外部/关联异常退出** `Exit(from, R)` (`R != 'normal', 'kill'`) | **立即被关联终止**，并向自身所有 `links` 继续级联广播相同原因 `R` | **安全拦截不死**：若 `from == parent && R == 'shutdown'`（`gen_server`）触发 `terminate`；否则转为 `Info::Exit(from, R)` 入箱 |
| **终极强杀** `process:exit(target, 'kill')` | **不可捕获，强制立即终止**；向自身 `links` 与 `monitors_in` 广播时**原因强制改写为 `'killed'`** | **无视 `trap_exit`，强制立即终止**；向自身 `links` 与 `monitors_in` 广播时**原因同样强制改写为 `'killed'`** |
| **收到强杀波及广播** `Exit(from, 'killed')` | `'killed'` 属于非 `'normal'` 异常，**被关联连带杀死**，继续向下游广播 `'killed'` | **可被安全捕获！** 转化为 `Info::Exit(from, 'killed')` 入箱，阻断爆炸半径并触发监督重启 |

```mermaid
stateDiagram-v2
    [*] --> Runnable: "spawn / spawn_link (原子建边)"
    Runnable --> Running: "Worker 弹出 u32 槽位 CAS 置 RUNNING"
    Running --> Runnable: "4000 Reductions 耗尽让出"
    Running --> Waiting: "receive 邮箱无匹配 (重插内嵌哨兵，可选挂 recv_wheel)"
    Waiting --> Runnable: "新 Envelope 入箱 / recv_wheel 超时触发"
    Running --> Exiting: "自然返回 / exit_self / 未捕获外部异常 / 收到 'kill'"
    Waiting --> Exiting: "收到未捕获外部异常 / 收到 'kill' (CAS 抢占收割权)"
    Runnable --> Exiting: "执行前检测到 flags 含 EXITING_BIT"
    Exiting --> Reaped: "按静态 DropMap 析构帧与宿主资源，广播 'killed' 或 Reason，递增代次归入 FIFO 环"
    Reaped --> [*]
```

### 3.2 零全局锁局部关联表、宿主资源回收与大扇出并行强杀

为彻底移除现有 `Owner.life: RwLock<Lifecycle>` 全局读写锁：

1. **双槽确定性锁序协议与宿主资源绑定**：每个进程在惰性分配的 `ProcessCold` 中各自维护 `link_lock: AtomicU8`、`parent: Option<Pid>`、`links: SmallVec<[Pid; 2]>`、`monitors_in: SmallVec<[(u64, Pid); 2]>`、`monitors_out: SmallVec<[(u64, Pid); 2]>` 以及 **`owned_resources: SmallVec<[OwnedResource; 2]>`**（绑定该进程持有的 `active` Socket 句柄与 ETS/Cache 表所有权）。建立或解除双向 `link(A, B)` 时，严格按槽位下标 `min(A.slot, B.slot)` $\rightarrow$ `max(A.slot, B.slot)` 顺序获取两个 1 字节局部自旋锁，零死锁且跨核并发 `spawn_link` 无全局争用；进程进入 `Exiting` 时自动注销/关闭所属 `active` Socket 并触发 ETS `heir` 继承或释放，杜绝向死 `Pid` 漏发网络事件。
2. **JIT 循环头微秒级强杀响应**：`process:exit(target, 'kill')` 直接对 `target.flags` 执行 `fetch_or(FLAG_EXITING | FLAG_KILLED, AcqRel)`。若 `target` 正在 CPU 上执行紧密循环，Cranelift 生成的每个循环头 Reductions 检查点顺带检测 `flags & FLAG_EXITING`（单条位测试指令），立即保存活跃引用位点跳出机器码，由收割器按静态 `DropMap` 精确析构活跃句柄。
3. **点对点因果保序（Causal Ordering）**：所有可捕获的 `EXIT` 与 `DOWN` 信号均封装为 `Envelope` 推入目标同一个无锁 MPSC 邮箱链尾。由于 `A` 必须在停止执行用户代码进入 `Exiting` 阶段后才发射死亡信号，`A` 生前发往 `B` 的所有业务消息物理上必然排在 `A` 的 `EXIT`/`DOWN` 信封之前。
4. **大扇出分块多核广播**：进程退出通过 `mem::take` 一次性摘除 `links` 与 `monitors_in`。当关联邻居数 $\le 16$（覆盖 99% 常规监督子树）时，当前 Worker 原地非递归循环投递信号；当关联邻居数 $> 16$（如挂载 50,000 个子连接的网关协调进程被 `'kill'`）时，按每批 `256` 个目标切分为 `SystemSignalJob` 压入调度器 `high_runq`，由全机多核 Worker 并行广播 `'killed'` 清理子树，避免单核长时卡顿或调用栈溢出。

## 4. 全链路 7 大核心数据结构与字节级缓存行布局

### 4.1 核心数据结构选型总览

| 模块层级 | 核心数据结构 | 关键空间指标（`rustc` 静态断言验证） | 并发原语与时间复杂度 |
| --- | --- | --- | --- |
| **1. 全局进程表** | 二级惰性分页平铺定址数组 `ProcessTable` | 顶层目录 `16,384 × 8B = 128 KiB`（支持 1,677 万并发槽）；每页 `1024` 槽不搬迁 | 读路径 `AtomicPtr::load(Acquire)` 两次内存解引用 $O(1)$（~3 ns），零锁零哈希 |
| **2. 进程控制块 (PCB)** | 冷热缓存行物理分离 `ProcessSlot` + `inline_frame: [u64; 16]` | **320 Bytes/Slot**（5 个整缓存行，含 128B 内联帧与 8B 内嵌哨兵，0 填充浪费） | Line 0 跨核原子操作；Line 1..4 仅 `RUNNING` Worker 独占无锁读写 |
| **3. 统一邮箱** | PCB 内嵌哨兵 Vyukov 无锁 MPSC 单链表 + `tail`/`save`/`prev` + 双槽 `recv_marks` | 空闲邮箱 **0 堆节点分配**；72B `MsgNode` 由 TLS 池 + 64 批 `Recycle` 链复用 | 入箱 1 次 `AtomicPtr::swap`（仅碰 Line 0）$O(1)$；选择性摘除与双书签跳转 $O(1)$ 无锁 |
| **4. 消息信封** | 8 字节对齐紧凑联合体 `Envelope`（`#[repr(C, align(8))]`） | 固定 **64 Bytes**（含 40B 内联载荷区；不传染 64B 对齐填充） | $\le 40\text{ B}$ 标量/元组/小枚举零堆分配；大二进制走 `SharedBytes` CoW 切片 |
| **5. 局部生命周期表** | `ProcessCold` 内置 `SmallVec`（关联边 + 宿主资源）+ `AtomicU8` 局部锁 | $\le 2$ 条关联边零二次堆分配；不用时不分配 `ProcessCold` | 细粒度单槽/双槽有序锁 $O(\text{deg})$，彻底取代全局 `RwLock<Lifecycle>` |
| **6. 双分层时间轮** | 两套单态化 `HierarchicalWheel<T>`（24B 头 + `MaybeUninit<T>` + 256 槽 `NodeSlab`） | `recv_wheel` 节点 **32B**；`biz_wheel` 节点 **96B**；空轮仅 5.1 KiB | 6×64 位图 `trailing_zeros` $O(1)$ 插入、原地改期与跨核无哈希表取消 |
| **7. 调度、注册表与 `pg`** | `Worker<u32>` 双队列 + `AtomPidTable` 原子数组 + `ArcSwap<Vec<Pid>>` | 队列每元素 **4 Bytes**（单缓存行 16 个进程） | `whereis(atom)` 按 `atom_id` 下标单次原子读 ~1.5 ns；`pg` 广播 RCU 读端零锁 |

### 4.2 `64-bit Pid` 位域编码与防 ABA FIFO 槽位隔离

`Pid` 为 8 字节不透明值类型，兼顾千万级单机并发上限与亿级抗 ABA 代次寿命，位域划分为：

```text
 63        52 51                    24 23                       0
+------------+------------------------+--------------------------+
| node (12b) |    generation (28b)    |     slot_index (24b)     |
+------------+------------------------+--------------------------+
```

* `node_id`（12 bits）：`0` 代表当前本地 VM 节点，支持集群最多 `4,095` 个直连远端节点透明路由 `remote_pid ! msg`。
* `slot_index`（24 bits）：单节点支持最高 **16,777,216** 个并发驻留进程；低 10 位为页内偏移（`0..1024`），高 14 位为页号（`0..16384`）。`ProcessPage` 一旦按需对齐分配，在进程表生命周期内**物理地址永不重分配搬迁**，任何线程无需持有读锁即可安全解引用 `&page.slots[offset]` 并原子比对 `generation`。
* `generation`（28 bits）+ **FIFO 环形隔离池**：`ProcessSlot.generation`（`AtomicU32` 低 28 位）在存活期间为非零奇数，进程退出完成收割后递增为偶数，赋予单槽 **134,217,728（1.34 亿）个存活复用周期**（相比 16-bit 代次提升 `4,096` 倍）。同时，每个 Worker 的本地空闲槽缓存 `local_free_slots`（容量 256~1024 槽）严格采用 **FIFO 环形队列**（而非 LIFO 栈），既将工作集锁定在 L2/L3 热缓存内，又彻底消除高频短命进程反复锤击同一个栈顶槽位引发的毫秒级代次快速回绕。

### 4.3 进程控制块 `ProcessSlot`（320 Bytes 零填充浪费缓存行隔离布局）

将跨核生产者高频写字段（含内嵌 Vyukov 邮箱哨兵与 `<=24B` 同步直通回复槽）全部收敛在第 0 号缓存行（Bytes `0..64`），使跨核异步 `!` 发信与快路径 `gen_server:reply_to` **至多只触碰一条缓存行**，完全不干扰执行核独占的 Line 1..4：

```rust
#[repr(C)]
pub struct MsgHeader {
    pub next: AtomicPtr<MsgHeader>,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct RecvMark {
    pub ref_id: u64,
    pub prev_node: *mut MsgHeader,
}

#[repr(C, align(64))]
pub struct ProcessSlot {
    // === Cache Line 0 (Bytes 0..64): 跨核并发共享区 (外部发信、直通回复与调度唤醒唯一触碰行) ===
    pub generation: AtomicU32,              // 4B: 低 28 位有效，奇数存活，偶数空闲
    pub flags: AtomicU32,                   // 4B: [2:0]=State | TRAP_EXIT | KILLED | EXITING | SYS_PRIO
    pub mailbox_head: AtomicPtr<MsgHeader>, // 8B: MPSC 生产者原子 swap 入箱尾指针 (初始指向 &mailbox_stub)
    pub mailbox_stub: MsgHeader,            // 8B: 内嵌 Vyukov 哨兵头 (空箱 0 堆节点，同缓存行链接发布)
    pub approx_qlen: AtomicU32,             // 4B: 近似待处理消息数 (发送方背压计费与监控读取)
    pub home_worker: AtomicU16,             // 2B: 上次执行的 Worker 编号 (缓存亲和唤醒)
    pub sched_hops: AtomicU8,               // 1B: 当前同核直传链跳数
    pub fast_reply_meta: AtomicU8,          // 1B: 直通回复内联长度与变体标签元数据
    pub call_epoch: AtomicU64,              // 8B: [seq:62 | state:2] (00=Idle,01=Waiting,10=Writing,11=Ready)
    pub fast_reply: UnsafeCell<[u64; 3]>,   // 24B: <=24B 返回值直通槽 (由 Writing 态独占写锁保护，防撕裂)

    // === Cache Line 1 (Bytes 64..128): 执行核独占游标、定时器与续延控制区 (0 锁 / 0 原子) ===
    pub mailbox_tail: *mut MsgHeader,       // 8B: 邮箱当前哨兵/队首节点指针
    pub save_cursor: *mut MsgHeader,        // 8B: 选择性接收当前扫描游标
    pub save_prev: *mut MsgHeader,          // 8B: save_cursor 前驱指针，支撑单链表 O(1) 原地摘除
    pub active_wait_timer: u64,             // 8B: recv_wheel 挂起槽句柄 [worker:12 | gen:20 | idx:32]
    pub timer_epoch: u32,                   // 4B: receive...after 唤醒惰性失效代次
    pub resume_state: u32,                  // 4B: Stackless 状态机恢复点编号 (同步索引编译期静态 DropMap)
    pub resume_fn: Option<JitResumeFn>,     // 8B: 原生机器码恢复入口指针
    pub code_epoch: u64,                    // 8B: 当前绑定的模块代码版本代次
    pub cold: Option<Box<ProcessCold>>,     // 8B: 惰性分配冷数据 (不用时为 None，0 额外堆内存)

    // === Cache Line 2 & 3 (Bytes 128..256): 内联无栈局部变量帧槽 (128B = 16 个 64-bit 寄存器槽) ===
    pub inline_frame: [u64; 16],            // 128B: 跨 receive 存活的标量/句柄直接内联，免堆帧分配

    // === Cache Line 4 (Bytes 256..320): 溢出扩展帧、统计账单与双槽接收书签环 ===
    pub spill_frame_ptr: *mut u64,          // 8B: 仅当跨挂起活跃变量 > 16 槽时按需分配 (由静态 DropMap 覆盖)
    pub spill_frame_cap: u32,               // 4B: 溢出槽容量
    pub save_skipped_len: u32,              // 4B: 当前 Save Queue 累计未匹配消息数 (超阈值告警/熔断)
    pub reductions_total: u64,              // 8B: 累计消耗 Reductions (process:info 实时观测)
    pub max_mailbox_len: u32,               // 4B: 可选单邮箱硬容量上限 (0 表示无硬上限靠背压流控)
    pub recv_mark_cursor: u16,              // 2B: 书签环轮转写游标
    pub recv_mark_mask: u8,                 // 1B: 活跃书签槽位掩码 (bit 0..1)
    pub _pad4: u8,                          // 1B
    pub recv_marks: [RecvMark; 2],          // 32B: 双槽 (ref_id, prev_node) 书签环，防嵌套覆盖与节点摘除 UAF
}
const _: () = assert!(std::mem::size_of::<ProcessSlot>() == 320);
const _: () = assert!(std::mem::offset_of!(ProcessSlot, mailbox_tail) == 64);
const _: () = assert!(std::mem::offset_of!(ProcessSlot, inline_frame) == 128);
const _: () = assert!(std::mem::offset_of!(ProcessSlot, spill_frame_ptr) == 256);
```

* **编译期静态 `DropMap`（零运行时位掩码开销）**：由于 Cel 的托管值（`String`、`SharedBytes`、`SharedVec`、`OrderedMap`、`Heap<T>`）各自拥有不同的释放函数，且超过 16 槽时可能溢出至 `spill_frame_ptr`，`celc-async-mir` 与 Cranelift 为每个 `resume_state`（含 `receive` 挂起点与循环头 `EXITING` 抢占退出点）生成只读静态描述符 `&[(u16, ValueDropKind)]`。进程在挂起或被 `'kill'` 强杀收割时，按 `(code_image, resume_state)` 查表即可 100% 精确释放内联帧与溢出帧中的全部异构引用。

#### 100 万空闲带超时 Actor 物理内存核算

* **进程表槽位（`ProcessSlot`）**：$1,000,000 \times 320\text{ B} = 320.0\text{ MiB}$（已包含 16 个 64 位局部变量状态槽与内嵌邮箱哨兵，空邮箱堆节点数为 **0**）。
* **`recv_wheel` 紧凑超时节点**：24B 瘦身节点头 + `MaybeUninit<RecvWait>`（8B）= **32 Bytes/Node**；$1,000,000 \times 32\text{ B} = 32.0\text{ MiB}$。
* **页目录与 Per-Worker 双时间轮头**：$< 1\text{ MiB}$。
* **总计驻留内存**：**约 `353 MiB`**（相比传统有栈协程或双轨序列化状态方案降低一个数量级）。

### 4.4 64 字节 `Envelope`、内嵌哨兵归位与双槽书签选择性接收

```rust
// 注意采用 align(8) 而非 align(64)，确保嵌入 72B MsgNode 与 96B BizTimer 时不产生对齐填充膨胀
#[repr(C, align(8))]
pub struct Envelope {
    pub kind: u8,              // 0=GenCall, 1=GenCast, 2=Info, 3=SysExit, 4=SysDown, 5=SysCtrl, 6=GenReply
    pub inline_len: u8,        // 内联载荷字节数；0xFF 表示大载荷存放在 payload 句柄中
    pub variant_tag: u16,      // 枚举构造器序号 (编译期静态跳转直查)
    pub type_tag_id: u32,      // 全局唯一 32 位消息类型指纹 ID (供裸 Pid 动态安全匹配校验)
    pub sender_or_mref: u64,   // 发送方 Pid 或 MonitorRef 低位
    pub reply_token: u64,      // GenCall 回复代次 / 关联 Ref 序号
    pub payload: [u8; 40],     // 40B 内联标量/小结构体/SharedBytes 句柄存储区
}
const _: () = assert!(std::mem::size_of::<Envelope>() == 64 && std::mem::align_of::<Envelope>() == 8);
```

**无锁内嵌哨兵 + `save_prev` + 双槽 `recv_marks` 选择性接收机制**：
1. **标准 Vyukov 内嵌哨兵归位（空邮箱 0 堆节点、0 竞态窗口）**：进程初始化时 `mailbox_head` 与 `mailbox_tail` 均指向 `PCB` 内部的 `&slot.mailbox_stub`（位于 Line 0）。生产者入箱永远执行无分支两步：`prev = mailbox_head.swap(node, AcqRel); (*prev).next.store(node, Release)`。当消费者排至末尾节点 `last`（观察到 `last.next == null`）准备进入空闲 `Waiting` 时，执行标准原子重插：`slot.mailbox_stub.next.store(null, Relaxed); prev = mailbox_head.swap(&slot.mailbox_stub, AcqRel); (*prev).next.store(&slot.mailbox_stub, Release)`：
   - **仅当原子交换返回的 `prev == last` 时**（严格证明期间无并发生产者插队），消费者才推进 `mailbox_tail = &slot.mailbox_stub` 并将堆节点 `last` 立即退回 `TLS_MSG_NODE_POOL`（达成百万空闲 Actor 邮箱 **0** 堆节点）；
   - **若 `prev != last`**（说明并发生产者已抢先追加新节点，`&slot.mailbox_stub` 现已合法串在该生产者节点之后），则保留 `last` 作为当前 `mailbox_tail` 等待 `last.next` 链接可见；后续消费者顺链扫描凡遇到指针等于 `&slot.mailbox_stub` 的内嵌哨兵节点时，直接跳过其头部推进至下一个数据节点且**绝不将其退入堆节点池**。
2. **顺序消费与 $O(1)$ 中间节点摘除**：`gen_server` 及常规 `receive` 命中队首第一条消息（`save_cursor == mailbox_tail`）时，推进 `mailbox_tail` 至该消息节点（降级为新队首哨兵），并将退出的旧哨兵（若非 `&slot.mailbox_stub`）归入 Worker 本地池或 64 批原子 `Recycle` 链（无指针 CAS，免除 ABA）。当前分支不匹配时，`save_prev` 与 `save_cursor` 同步后滑；一旦后续节点 `N` 匹配成功，直接通过 `(*save_prev).next.store(N.next, Relaxed)` $O(1)$ 摘除 `N`，并将 `save_cursor` 复位回 `mailbox_tail`。
3. **双槽 `recv_marks` 书签环（全路径节点退池防 UAF）**：当执行 `r = make_ref()` 发起请求-响应时，在 `recv_marks: [RecvMark; 2]` 环形槽中分配一槽记录 `{ ref_id: r, prev_node: mailbox_head.load(Acquire) }`（支持外层请求与内层辅助调用最多 2 层并发活跃书签互不覆盖；更深嵌套安全退化为从 `mailbox_tail` 扫描）。**任何堆节点 `R` 退回节点池前必须执行对称书签修正**：① 从链表中间摘除匹配节点 `N` 时，若活跃书签 `prev_node == N`，立即回退修正为 `save_prev`；② 顺序消费淘汰旧队首哨兵 `old_tail`（或重插 `mailbox_stub` 回收 `last`）时，若活跃书签 `prev_node == old_tail`（或 `last`），必须在退池前同步更新为新 `mailbox_tail`，从根本上杜绝任何路径下的书签悬垂指针（UAF）。

## 5. Per-Worker 双实例分层时间轮架构

### 5.1 同套泛型代码、24B 瘦身节点头与双物理实例隔离

复用 `src/cel-timer/src/wheel.rs` 的 6 级 × 64 槽位图分层时间轮（覆盖 $64^6\text{ ms} \approx 2.18$ 年跨度）与 256 槽块状 `NodeSlab<T>`，对 `Node<T>` 做两项底层紧凑化改造：① 在 `HierarchicalWheel` 顶层保存单一 `origin: Instant` 基准，将每个节点的 `at: Instant`（16B）替换为相对纳秒偏移 `at_ns: u64`（8B），并利用同槽位双向链表尾插天然保序移除 `order: u64`（8B）；② 将 `payload: Option<T>` 替换为 `MaybeUninit<T>`（由 `flags` / `bucket` 标识槽位占用，消除无 Niche 载荷的额外判别式对齐填充）：

```rust
#[repr(C)]
pub struct WheelNode<T> {
    pub at_ns: u64,              // 8B: 相对 wheel.origin 的纳秒偏移
    pub generation: u32,         // 4B: 槽位代次 (TimerHandle 防 ABA)
    pub prev: u32,               // 4B: 桶内侵入式双向链表前驱
    pub next: u32,               // 4B: 桶内后继 / 块内空闲链偏移
    pub bucket: u16,             // 2B: 当前所在层级槽号
    pub flags: u16,              // 2B: 占用位与顺序标志 (节点头精确 24 Bytes)
    pub payload: MaybeUninit<T>, // 零判别式填充载荷
}
// rustc 静态验证：size_of::<WheelNode<RecvWait>>() == 32, size_of::<WheelNode<BizTimer>>() == 96
```

在此基础上，**每个 Scheduler Worker 内部并排实例化两个物理隔离的时间轮**：

| 属性 | 实例 A：`recv_wheel`（`receive ... after` 专用） | 实例 B：`biz_wheel`（`timer:send_after` 业务专用） |
| --- | --- | --- |
| **具体实例化类型** | `HierarchicalWheel<RecvWait>` | `CachePadded<Mutex<HierarchicalWheel<BizTimer>>>` |
| **单节点精确大小** | 24B 头 + 8B `RecvWait { slot: u32, epoch: u32 }` = **32 Bytes** | 24B 头 + 8B `target_pid` + 64B `Envelope(align 8)` = **96 Bytes** |
| **内存对齐收益** | 零填充浪费，100 万挂起超时精确占 **32.0 MiB**（1 缓存行装 2 节点） | 仅按实际业务定时消息数量按需分配 256 槽块 |
| **锁与跨核模型** | **100% Worker 线程私有零锁（`!Sync`）** + 无锁异核回收小队列 `remote_cancels` | 分片细粒度锁，支持业务拿着 `TimerRef` 跨任意核同步调用 `timer:cancel` 立即返回 `bool` |
| **容量与防饥饿优先级** | 容量上限绑定 `max_actors`（每进程至多 1 槽），每轮 tick **最高优先级全量唤醒** | 独立业务配额上限，到期按 `FIRE_BATCH = 128` 分批投递信封，绝不阻塞或饿死控制流超时自救 |

### 5.2 唤醒惰性失效 + 空箱重挂原地改期状态机

为同时解决「多核 Work-Stealing 下的跨核链表所有权冲突」与「高频收包长连接下的僵尸定时器节点爆炸（OOM）」，`recv_wheel` 严格按以下三拍协同工作：

```mermaid
sequenceDiagram
    participant W0 as "Worker 0 (原驻留核)"
    participant PCB as "Actor PCB (timer_epoch / active_wait_timer)"
    participant W3 as "Worker 3 (窃取执行核)"

    W0->>PCB: "1. 邮箱空，挂起于 receive...after 30s\n分配 W0 槽 #77，写 active_wait_timer=(W0,#77), epoch=10"
    Note over PCB,W3: "5ms 后连续到达 50 条业务消息，W3 窃取该 Actor 执行"
    W3->>PCB: "2. 唤醒瞬间：仅本地递增 timer_epoch = 11 (0 锁，不碰 W0 时间轮)"
    W3->>W3: "3. 连续循环消费 50 条消息：每次经过 receive...after 均因邮箱非空直接命中 (0 时间轮操作)"
    W3->>PCB: "4. 第 51 次进入 receive...after 发现邮箱排空需挂起，检查 active_wait_timer=(W0,#77)"
    alt "若仍在原核 (current_worker == W0，占 90%+ 亲和路径)"
        W0->>W0: "直接调用 recv_wheel.reschedule_in_place(#77, now+30s, epoch=11)\n原地改桶 (<10ns，0 分配，0 僵尸槽)"
    else "已迁移至异核 (current_worker == W3 != W0)"
        W3->>W0: "往 W0.remote_cancels 无锁队列推入 4B 槽号 #77 (W0 下次 tick 本地回收)"
        W3->>PCB: "在 W3 本地 recv_wheel 领新槽 #12，更新 active_wait_timer=(W3,#12)"
    end
```

* **有限超时动态切回 `'infinity'`（或无 `after`）时的旧槽立即回收**：若进程上一轮曾挂载有限超时（如 1 小时心跳，此时 `pcb.active_wait_timer != 0`），被消息唤醒后下一轮进入无 `after` 或 `timeout == u64::MAX ('infinity')` 的无限期挂起，在转入 `Waiting` 前必须检查 `pcb.active_wait_timer != 0`：若仍在原核则直接调用 `recv_wheel.remove(idx)` 归还 `NodeSlab` 槽位，若已迁移至异核则向原核 `remote_cancels` 推入 4B 槽号，随后立即清零 `pcb.active_wait_timer = 0`，杜绝长周期旧槽在时间轮内滞留白占 `32B`。
* **实例规模与全 VM 零独立定时器线程收敛**：按 $N$ 个 Scheduler Worker 计，Actor 子系统共实例化 $2N$ 个 `HierarchicalWheel`（每核 1 个零锁 `recv_wheel` + 1 个细锁 `biz_wheel`，空轮头每核仅占 `~10.2 KiB`）。彻底移除现有的 `"cel-local-actors"`、`"cel-await-clock"` 以及 `WaitRegistry` 独立起的 `ShardedTimerService` 后台线程；每个 Scheduler Worker 复用 `src/cel-scheduler` 的 `IdlePollHook::poll_blocking(worker_idx, timeout_ms, should_park)` 与 `wake_worker(worker_idx)` 抽象，统一取本地轮最近到期时间作为阻塞上限，在 Linux（`epoll_wait` + `eventfd`）、Windows（IOCP / 高精度 Parker）与 macOS（`kqueue`）下实现全进程 **0 独立定时器线程** 与对等跨核唤醒。

## 6. Stackless Cranelift 状态机与 4000 Reductions 公平调度器

### 6.1 Stackless Cranelift `receive` 分段编译（突破 `MAX_IO_FIBERS` 限制）

为避免百万挂起 Actor 占用有栈协程虚拟内存池（现有 `fiber.rs` 上限仅 2048），所有包含 `receive` 的进程函数由 `celc-async-mir` 与 Cranelift 编译为 **无栈机器码状态机函数** `extern "C" fn(pcb: *mut ProcessSlot, worker_ctx: *mut WorkerCtx, reds_left: i64) -> i64`：

1. **满速原生热循环**：只要邮箱中有匹配消息且 `reds_left > 0`，尾递归 `session_loop(sock, uid, 0)` 直接在 Cranelift 内部编译为**原生 CPU 寄存器回边跳转**，所有局部变量全程驻留在物理寄存器中，无需读写 `PCB.inline_frame`。
2. **极简挂起切片**：仅当：① `receive` 扫描至邮箱末尾无匹配消息需等待；或 ② 循环头扣减后 `reds_left <= 0` 时间片耗尽时，生成的慢路径跳板代码才将当前恢复点活跃的 $K$ 个局部变量（通常 $K \le 16$）通过连续 `mov` 指令存入 `pcb.inline_frame[0..K]`，记录 `pcb.resume_state` 后直接 `ret` 返回 Worker 主循环。唤醒恢复时通过机器码跳转表一步载入对应寄存器继续执行。

### 6.2 `4000 Reductions` 公平调度与 `u32` 双优先级队列

每个 Scheduler Worker 维护以下极简调度结构：

* `next_slot: Option<u32>`：单槽同核热传递位（Ping-Pong 延迟优化）。当进程 A 发消息唤醒空闲进程 B 时，优先放入当前 Worker 的 `next_slot`，但**严格约束两点**：① 连续直传跳数 `pcb.sched_hops <= 2`（达到 2 跳强制入 `normal_runq` FIFO 队尾）；② **B 只能继承当前时间片剩余的 `reds_left` 余额**（修复现有 `Runnable::run` 128 跳每跳重置满预算饿死同核其他队列的漏洞）。
* `high_runq: crossbeam_deque::Worker<u32>`：存放 `Supervisor` 进程、系统控制请求及大扇出 `'killed'` 信号广播块，优先排空。
* `normal_runq: crossbeam_deque::Worker<u32>`：存放 `u32` 进程槽位下标的本地 FIFO 队列（单缓存行容纳 16 个进程，彻底消除 `16B Arc<dyn Runnable>` 原子引用计数与虚表跳转开销，并在 `worker_loop` 最外层仅保留唯一一层异常兜底）。

**四维统一 Reductions 计费规则（每个调度时间片固定 `CONTEXT_REDS = 4000`）**：

1. **计算与函数回边**：沿用 `jit_fuel.rs` 编译期 RPO 循环头静态合并计费，每条回边或函数调用按直路基本块指令数 `div_ceil(32)` 扣减 `reds_left`。
2. **发送方邮箱背压惩罚**：执行 `target ! msg` 时无锁读取 `target.approx_qlen`（`Relaxed`）：扣减 `cost = (1 + (qlen >> 6)).min(64)` Reductions。目标积压越深，快生产者越快耗尽时间片被抢占下核，自动将 CPU 时间让渡给慢消费者排空邮箱。
3. **大邮箱选择性接收扫描扣费**：在 `receive` 中跳过不匹配消息时，每跳过 `16` 条消息扣减 `1` Reduction；若扫完前 `reds_left` 归零，保留当前 `pcb.save_cursor` 与 `pcb.save_prev` 直接让出到 `normal_runq` 队尾，下一轮从 `save_cursor` 续扫，彻底杜绝大邮箱 $O(N^2)$ 卡核。
4. **自适应 I/O 与时间轮推进节拍**：Worker 累计每消耗 `16,000` Reductions（约 4 个满额时间片）或距上次推进超过 `200 µs` 时，执行一次非阻塞 `recv_wheel.expire(now)`、`biz_wheel.expire_batch(now, 128)` 与 `IdlePollHook::poll_home_nonblocking(worker_idx)`；同时在满载（`parked_count == 0`）热路径跳过无谓的 `fence(Ordering::SeqCst)` 跨核唤醒探测。

## 7. 五大深水区工程权衡与分阶段落地路线

### 7.1 关键深水区设计权衡

1. **CoW 零拷贝共享下的「大对象析构炸弹（Drop Bomb）」防护**：Cel 跨进程传递 `SharedBytes`、`SharedVec` 与 `OrderedMap` 采用引用计数零拷贝共享。为防止某个包含数十万节点的巨型容器恰好在业务 Actor 时间片内引用归零触发数毫秒同步递归析构，所有引用计数容器在 `strong_count == 1` 销毁时检查元素规模：若节点数 `> 256`，直接将底层指针推入后台惰性回收池异步分批释放，确保调度核帧延迟恒定。
2. **静态 `Pid<M>` 与通用 `Pid` 的类型安全边界**：所有可入箱消息类型必须在编译期通过 `Sendable` 校验（仅允许标量、不可变/CoW 值容器、`Pid`、`Ref`、`TimerRef` 及显式移交所有权的资源句柄）。同构 `Pid<M> ! msg` 编译期静态消解类型；异构裸 `Pid ! msg` 通过 `Envelope.type_tag_id`（32 位稳定类型指纹）在接收端 `receive` / `handle_info` 做常数时间校验匹配，兼顾静态零开销与异构组播灵活性。
3. **选择性接收积压监控与熔断**：编译器对 `gen_server` 生成全消费循环（零 Save Queue 积压），对局部 `make_ref()` 模式自动注入双槽 `recv_marks` 书签；运行时统计 `pcb.save_skipped_len`，超过软阈值（默认 4,096）输出限频观测告警，若设置了 `max_mailbox_len` 硬上限则以 `ExitReason::MailboxOverflow` 主动终结异常滞留进程。
4. **重阻塞 NIF 与磁盘同步调用的 Dirty Pool 卸载**：执行耗时不可中断的外部 C/Rust NIF 或阻塞文件系统调用时，自动保存 `ProcessSlot` 挂起状态并将闭包提交至独立的 `dirty_cpu` / `dirty_io` 辅助线程池，完成后将结果推回邮箱并置位 `RUNNABLE`，绝不阻塞主 Actor 调度线程与本地时间轮。
5. **热代码更新（Hot Code Upgrade）切换边界**：`gen_server` 主循环在每次取下一条 `Envelope` 前比较本地 `pcb.code_epoch` 与模块最新发布的 `CodeImage` 代次，发现新版本即触发 `code_change(old_vsn, state)` 迁移状态并跳转新版函数入口；自由 `spawn` 进程内部普通本地尾递归维持原版本运行直至结束，仅在显式调用模块限定入口 `Mod:loop(state)` 时切入新代码映像，旧映像在活跃引用归零后由 `cel-code-lifetime` 安全卸载。

### 7.2 对照现有仓库的四阶段重构落地计划

1. **Phase 1：时间轮 24B 节点瘦身与 Per-Worker 双时间轮引擎（`src/cel-timer` & `src/cel-scheduler`）**
   * 在 `cel-timer/src/wheel.rs` 落地 24B 相对纳秒节点头 + `MaybeUninit<T>` 无填充载荷与 `reschedule_in_place` 原地改期接口，静态断言锁定 `WheelNode<RecvWait> == 32B`、`WheelNode<BizTimer> == 96B`；
   * 在 `cel-scheduler` Worker 上下文接入 `recv_wheel`（含无锁 `remote_cancels`）与 `biz_wheel`，通过 `IdlePollHook::poll_blocking` + `wake_worker` 将休眠超时对齐至双时间轮最近期限（保持 Linux / Windows / macOS 对等），并补齐 100 万并发定时器改期/取消内存与吞吐基准。
2. **Phase 2：百万级无锁进程底座与信号引擎（新建或重构 `src/cel-proc`）**
   * 实现 28-bit 代次 `64-bit Pid`（配合 Worker TLS FIFO 空闲槽隔离环）、二级惰性分页平铺 `ProcessTable`、320B 缓存行隔离 `ProcessSlot`（含 Line 0 内嵌 `mailbox_stub` 与四态 `call_epoch` 直通槽）、64B `Envelope(align 8)` 双槽书签无锁 MPSC 邮箱、`AtomPidTable` 与 `ArcSwap` 进程组；
   * 实现去中心化 `ProcessCold` 双槽有序锁 `link` / `monitor`、`owned_resources` 宿主资源自动回收、`trap_exit` 以及 `'kill'` $\rightarrow$ `'killed'` 分块并行广播，通过 `4B u32` 双优先级队列与 `4000 Reductions` 公平调度器跑通 100 万原生进程压测。
3. **Phase 3：前端语法扩展、Stackless Cranelift `receive ... after` 与 `gen_server` 编译降级（`src/celc-lexer` & `src/celc-parser` & `src/celc-actor` & `src/celc-async-mir` & `src/cel-nested-vm`）**
   * 在词法/语法前端新增 `^var` 相等绑定（Pin）模式、`behaviour(gen_server).` 模块声明、`enum Call { Variant(...) -> ReplyTy }` 请求-响应关联枚举以及统一邮箱 `receive ... after` 选择性接收语法，并在 MIR 层落地双槽 `recv_marks` 书签分析；
   * 实现 `behaviour(gen_server)` 编译期单态化展开（`init` / `handle_continue` / `handle_call` 强类型 `From<R>` 与直通回复槽 / `handle_cast` / `handle_info` / `terminate` / `hibernate`）及 Stackless Cranelift 16 槽 `inline_frame` + 编译期静态 `DropMap` 机器码生成。
4. **Phase 4：旧单线程控制面裁撤与全套 OTP 标准库对齐（`stdlib/std` & `tests/`）**
   * 将现有 `actor Name { on ... }` 声明平滑重映射至新版 `gen_server` 单态化后端，彻底移除 `local_actor.rs` 单线程 `"cel-local-actors"`、`ActorTimers` `BTreeMap`、`ref_actor.rs` 线性 `sweep` 与全局 `RwLock<Lifecycle>`；
   * 对齐 `std/gen_server.cer`、`std/supervisor.cer`、`std/pg.cer`、`std/sys.cer` 与 `observer` 实时指标，完成 100 万驻留 Actor 内存（$\le 360\text{ MiB}$）、跨核 Mesh 通信吞吐与关联 `'kill'` 风暴回归门禁。
