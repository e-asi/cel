# 百万级 Erlang-on-Cel Actor 运行时与编译器系统设计

## 1. 设计背景、目标与现状诊断

### 1.1 核心设计目标

本设计旨在为 Cel 构建一套兼具 **Erlang/OTP 纯正并发容错哲学** 与 **静态强类型 + Cranelift JIT 原生机器码吞吐** 的下一代百万级（C1000K / C1M）Actor 子系统，达成以下四个硬指标：

1. **纯正 Erlang 进程语义**：底层统一为「主动进程（Process）+ 单一统一邮箱 + 选择性接收 `receive ... after` 循环 + 去中心化信号传播（`link` / `monitor` / `trap_exit` / `:kill` $\rightarrow$ `:killed`）」；用户层同时支持轻量化 `spawn` 临时/自由循环进程与编译期零开销展开的 `behaviour(gen_server)` 标准服务。
2. **百万级低内存常驻**：单个挂起在 `receive ... after` 上的带状态空闲 Actor 物理内存（含 PCB、内联局部变量帧与时间轮槽位）控制在 **320 ~ 360 Bytes** 以内，**100 万个带超时保护的并发驻留 Actor 总内存 $\le$ 360 MiB**。
3. **全核无全局锁线性扩展**：彻底消除单线程控制面驱动器、全局生命周期读写锁与跨核缓存行伪共享，所有寻址、入箱、同核超时改期与调度流转均为 $O(1)$ 无锁或线程私有操作。
4. **严格公平与确定性低尾延迟**：引入统一的 `4000 Reductions` 抢占账本（覆盖循环计算、发送方背压惩罚与大邮箱扫描扣费）、受限同核热传递 `next_slot` 以及控制流与业务流物理隔离的双实例分层时间轮。

### 1.2 `next_perf` 现有 Actor 实现的结构性瓶颈对照

对现有 `src/cel-nested-vm`、`src/cel-scheduler` 与 `src/celc-actor` 源码的审计表明，当前实现偏向「面向对象式被动 RPC 方法桩」，距离百万级 Erlang 进程模型存在 6 处结构性卡点：

| 维度 | 现有实现位置与机制 | 语义偏差与百万级扩展瓶颈 | 本方案重构方向 |
| --- | --- | --- | --- |
| **执行与控制流** | `scheduled_actor.rs`：被动 `actor Name { on Handler() }`，挂起时霸占独占回合（Turn） | 控制流反转；Handler 内 `await`/`receive` 会锁死整个 Actor，无法响应其他消息或表达空闲 `after` 心跳 | 主动进程循环函数为唯一底座；`gen_server` 编译期单态化展开为统一 `receive ... after` 循环 |
| **邮箱与事件通道** | `mpsc_inbox.rs` + `ref_actor.rs` + `down()` + `receive_exit()` + 硬编码 `TcpEvent` | 输入被割裂为 5 套互不相通的机制，`receive` 仅能按 `Ref` 等待 RPC 返回值，无法统一多路等待 | 单进程唯一无锁 MPSC 邮箱，统一承载 `Call`/`Cast`/`Info`/定时器/`EXIT`/`DOWN`/网络 `active` 事件 |
| **寻址与类型路由** | `actor_directory.rs`（64 分片 `RwLock<HashMap>`）+ 强绑定单类型的 `ActorRef<T>` | `pg` 返回裸 `u64` 无法与 `ActorRef<T>` 互通，异构 Actor（网关/房间/怪物/玩家）无法统一编组广播 | `64-bit Pid` + 二级惰性分页无锁数组 `ProcessTable`；静态 `Pid<M>` 与动态擦除 `Pid` 双层安全桥接 |
| **定时器架构** | `local_actor.rs:570`：单线程 `"cel-local-actors"` + `Mutex<Sender>` + `BTreeMap` | 完全未接入 `cel-timer` 分层时间轮；百万 Actor 挂载 `send_after` 或超时会造成单锁单核雪崩 | 裁撤单线程驱动；每个 Scheduler Worker 内嵌物理隔离的 `recv_wheel` 与 `biz_wheel` 双分层时间轮 |
| **生命周期与信号** | `scheduled_actor.rs:253` & `actor_lifecycle.rs`：全局单把 `Owner.life: RwLock<Lifecycle>` | 全 VM 所有 `links`/`monitors`/`traps` 共用一把全局读写锁，高频生灭时多核写锁争抢严重 | `PCB` 原子信号位 + `ProcessCold` 局部 `SmallVec<[Pid; 2]>` 邻接表 + 大扇出分块并行广播 |
| **挂起帧与调度公平** | `fiber.rs`（`MAX_IO_FIBERS = 2048`）+ `16B Arc<dyn Runnable>` + `128` 跳满预算尾直传 | 超 2048 挂起回退慢路径；`Runnable::run` 连跳 128 次不扣减总预算会饿死同核定时器与排队任务 | Stackless Cranelift 状态机 + PCB 96B 内联帧；4B `u32` 双优先级队列 + 1~2 跳共享余额 `next_slot` |

### 1.3 整体运行时分层架构

```mermaid
flowchart TB
    subgraph UserLayer["用户层语法 (.cer)"]
        AdHoc["spawn / spawn_link / spawn_monitor\n自由尾递归函数 + 多阶段 receive...after"]
        GenSrv["behaviour(gen_server)\nhandle_call / handle_cast / handle_info / terminate"]
    end

    subgraph CompilerLayer["编译器降级层 (celc-actor / celc-async-mir / Cranelift)"]
        Mono["编译期零开销单态化展开\n1-Byte Envelope Tag 跳转表 + recv_mark 书签识别"]
        Stackless["Stackless Cranelift 机器码分段\n循环头 Reductions 静态合并计费 + EXITING 位中断检查"]
    end

    subgraph RuntimeCore["百万级无锁进程底座 (Process Runtime)"]
        PTable["二级惰性分页无锁 ProcessTable\n64-bit Pid [node:16 | gen:16 | slot:32] O(1) 直达"]
        PCB["320B 缓存行冷热分离 ProcessSlot (PCB)\nLine 0 跨核原子区 | Line 1..4 独占区 + 96B 内联帧"]
        MBox["无锁侵入式 MPSC 统一邮箱\ntail / save_cursor / recv_mark 三游标 + 64B Envelope"]
    end

    subgraph WorkerEngine["Per-Worker 调度与双时间轮引擎 (每个 OS 线程独占)"]
        RunQ["4B u32 槽位双优先级队列\nhigh_runq + normal_runq + 共享余额 next_slot"]
        RecvWheel["实例 A: recv_wheel (线程私有零锁)\nHierarchicalWheel<RecvWait> (8B 载荷, 原地改期)"]
        BizWheel["实例 B: biz_wheel (分片细锁)\nHierarchicalWheel<BizSend> (跨核 O(1) cancel_timer)"]
        Poller["分片网络 DirectPoller (epoll / IOCP / kqueue)\n休眠时长对齐 min(recv_due, biz_due)"]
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
| **创建与原子绑定** | `spawn(fn) -> Pid<M>` / `spawn_link(fn) -> Pid<M>` / `spawn_monitor(fn) -> {Pid<M>, MonitorRef}` | 从本地 Worker 热槽池 $O(1)$ 分配 `ProcessSlot`；`link` 与 `monitor` 保证在新进程入队被调度**之前**原子建立完毕，杜绝出生即退出的竞态信号丢失 |
| **自身身份与擦除** | `self() -> Pid` / `pid_as_any(p: Pid<M>) -> Pid` | `Pid` 为 8 字节 `Copy` 值类型；强类型 `Pid<M>` 可零成本擦除为通用 `Pid` 存入 `pg`、注册表、定时器或跨异构模块传递 |
| **异步消息发送** | `target ! msg`（或 `send(target, msg)`） | 无阻塞异步投递：目标已死静默丢弃（符合 Erlang `!` 语义）；根据目标邮箱深度 `approx_qlen` 动态扣减发送方 `1..=64` Reductions 实现自适应背压 |
| **选择性接收** | `receive Pattern [when Guard] -> Body; ... [after TimeoutMs -> TimeoutBody] end` | 扫描当前进程唯一邮箱：匹配成功摘除节点并复位 `save_cursor`；不匹配保留原位推进游标；无匹配且 `TimeoutMs > 0` 时挂载本地 `recv_wheel` 休眠让出 Worker |
| **业务定时器** | `timer:send_after(ms, target, msg) -> TimerRef` / `timer:cancel(tref) -> bool` | 挂载至当前 Worker 的 `biz_wheel` 实例；`cancel` 通过 `TimerRef` 位域 $O(1)$ 定位所属分片摘除，精确返回是否赶在触发前取消成功 |
| **关联与信号控制** | `process:link(pid)` / `process:unlink(pid)` / `process:trap_exit(enable) -> bool` / `process:exit(pid, reason)` | 双向异常传播控制；`trap_exit(true)` 将外部非 `:kill` 退出信号转化为邮箱 `Info::Exit(from, reason)` 消息 |
| **单向存活监视** | `process:monitor(pid) -> MonitorRef` / `process:demonitor(mref, flush: bool) -> bool` | 目标不存在或已退出时立即向观察者邮箱投递 `Info::Down(mref, pid, :noproc)`；`flush = true` 自动清理邮箱内同 `mref` 的残留 `Down` 消息 |
| **休眠与线上自省** | `process:hibernate()` / `process:info(pid)` | `hibernate` 释放扩展帧与容器冗余容量将驻留内存压至 $\le 320\text{ B}$；`info` 无锁读取队列深度、累计 Reductions 与运行状态 |

### 2.2 模式一：`spawn` 自由进程与多阶段状态机

适用于一次性并发子任务、异步替 `gen_server` 执行重计算后直接回复调用方、或需要按协议阶段切换可接收消息集合（Selective Receive）的有状态连接协程：

```cer
module gateway_session.
import tcp;
import process;
import gen_server;

// 场景 A：一次性临时关联进程，替主服务异步执行耗时计算并直接回复调用方
export spawn_heavy_worker(from: gen_server::From<i64>, input: i64): Pid ->
    spawn_link(fn() ->
        ans = expensive_hash_loop(input),
        // 直接向调用方 sync_reply_slot 或 alias 投递结果，然后以 :normal 自然退出
        gen_server:reply(from, ans)
    end).

// 场景 B：多阶段协议协程 —— 阶段 1 只接收握手包，其他早到业务包暂留邮箱不丢弃
export start_connection(sock: u64): Pid ->
    spawn_link(fn() ->
        _ = tcp:active_once(sock),
        wait_handshake(sock)
    end).

wait_handshake(sock: u64) ->
    receive
        {:tcp, ^sock, <<"AUTH:", token/binary>>} ->
            case verify_token(token) of
                Ok(uid) ->
                    _ = tcp:active_n(sock, 32),
                    // 握手通过后切入阶段 2，复位游标即可自动消费握手期间早到的业务消息
                    session_loop(sock, uid, 0);
                Err(_) ->
                    _ = tcp:close(sock),
                    process:exit_self(:auth_failed)
            end;
        {:tcp_closed, ^sock} ->
            process:exit_self(:normal)
    after 5000 ->
        // 5 秒未完成握手自动超时关闭
        _ = tcp:close(sock),
        process:exit_self(:handshake_timeout)
    end.

// 阶段 2：稳态会话循环 —— 平时挂在 receive 等待网络事件、内部推送或 15s 自身心跳到期
session_loop(sock: u64, uid: u64, missed_pings: u64) ->
    receive
        {:tcp, ^sock, <<"PONG">>} ->
            session_loop(sock, uid, 0);
        {:tcp, ^sock, payload} ->
            _ = dispatch_business(uid, payload),
            session_loop(sock, uid, 0);
        {:push, frame} ->
            _ = tcp:write(sock, frame),
            session_loop(sock, uid, missed_pings);
        {:tcp_passive, ^sock} ->
            _ = tcp:active_n(sock, 32),
            session_loop(sock, uid, missed_pings);
        {:kick, reason} ->
            _ = tcp:close(sock),
            process:exit_self(reason);
        {:tcp_closed, ^sock} ->
            process:exit_self(:normal)
    after 15000 ->
        if missed_pings >= 2 ->
            _ = tcp:close(sock),
            process:exit_self(:heartbeat_timeout);
        _ ->
            _ = tcp:write(sock, <<"PING">>),
            session_loop(sock, uid, missed_pings + 1)
        end
    end.
```

### 2.3 模式二：`behaviour(gen_server)` 标准服务与编译期零开销展开

`gen_server` 并非独立于进程之外的特殊虚拟机对象，而是遵循 Erlang/OTP 设计哲学的**编译期单态化模板**。用户声明 `State`、`Call`、`Cast`（及可选业务 `Info`），编译器自动生成统一消息分发循环。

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
    gen_server:init_continue(s, :load_snapshot).

// 2. 紧接 init 之后、在消费任何外部邮箱消息之前必然优先执行
handle_continue(tag: atom, s: State): gen_server::CastResult<State> ->
    case tag of
        :load_snapshot ->
            _ = pg:join('rooms', clone(s.room_name), process:self()),
            // 30 秒无消息则进入超时检查以触发 hibernate 压缩内存
            gen_server:noreply_timeout(s, 30000);
        _ ->
            gen_server:noreply(s)
    end.

// 3. 同步请求处理：支持立即回复 Reply，或返回 NoReply 将 From 转交临时子进程异步回复
handle_call(req: Call, from: gen_server::From, mut s: State): gen_server::CallResult<State> ->
    case req of
        Call::Join(pid) ->
            process:link(pid),
            s.members.push(pid),
            gen_server:reply(Ok(len(s.members)), s, 30000);

        Call::AsyncScore(raw) ->
            s.pending_tasks += 1,
            _ = spawn_link(fn() ->
                gen_server:reply_to(from, raw * 10)
            end),
            gen_server:noreply_timeout(s, 30000);

        Call::MemberCount ->
            gen_server:reply(len(s.members), s, 30000)
    end.

// 4. 异步通知处理
handle_cast(msg: Cast, s: State): gen_server::CastResult<State> ->
    case msg of
        Cast::Broadcast(bytes) ->
            for m in clone(s.members) {
                m ! {:push, clone(bytes)}
            },
            gen_server:noreply_timeout(s, 30000)
    end.

// 5. 系统信号、定时器、空闲超时与非结构化消息统一出口
handle_info(info: gen_server::Info, mut s: State): gen_server::CastResult<State> ->
    case info of
        // 关联的临时计算进程正常结束
        Info::Exit(_pid, ExitReason::Normal) ->
            if s.pending_tasks > 0 -> s.pending_tasks -= 1 end,
            gen_server:noreply_timeout(s, 30000);

        // 关联进程被外部 exit(pid, :kill) 强杀后，广播信号已自动降级为 :killed，可在此安全捕获清理
        Info::Exit(dead_pid, ExitReason::Killed) ->
            s.members = remove_member(s.members, dead_pid),
            gen_server:noreply_timeout(s, 30000);

        // 其他关联异常退出
        Info::Exit(dead_pid, _reason) ->
            s.members = remove_member(s.members, dead_pid),
            gen_server:noreply_timeout(s, 30000);

        // 30 秒无任何消息到达，触发 hibernate 收缩内存等待下一条消息
        Info::Timeout ->
            gen_server:noreply_hibernate(s);

        Info::User(_raw) ->
            gen_server:noreply_timeout(s, 30000)
    end.

// 6. 优雅停机清理钩子（收到父 Supervisor 的 :shutdown 或主动返回 Stop 时自动调用）
terminate(_reason: ExitReason, s: State) ->
    _ = pg:leave('rooms', s.room_name, process:self()).
```

#### 编译器单态化展开原理（消除动态分发与元组包装税）

在 Erlang BEAM 中，每次 `gen_server` 调用都需要堆分配嵌套元组 `{'$gen_call', {CallerPid, AliasRef}, Payload}` 并通过模块表动态派发 `Mod:handle_call/3`。在 Cel 中，`celc-actor` 在编译期将每个 `behaviour(gen_server)` 模块直接展开为静态内联的 Cranelift 循环函数：

1. **1 字节硬件信封标签分发**：底层 64B `Envelope` 自带 `kind: EnvelopeKind`（`GenCall = 0`、`GenCast = 1`、`UserInfo = 2`、`SysExit = 3`、`SysDown = 4`、`SysControl = 5`）。生成的主循环直接按 `envelope.kind` 生成机器码跳转表（Jump Table），内联进入本模块的 `handle_call`、`handle_cast` 或 `handle_info`，**零动态查找、零闭包分配**。
2. **父进程 `:shutdown` 标准拦截**：当开启 `trap_exit(true)` 的 `gen_server` 收到来自 `parent_pid`（记录在 `ProcessCold.parent`）的 `SysExit(parent_pid, ExitReason::Shutdown)` 时，生成的主循环自动跳过 `handle_info`，直接调用 `terminate(ExitReason::Shutdown, state)` 并以 `:shutdown` 退出，100% 符合 OTP 监督树停机协议。
3. **`gen_server:call` 直通回复槽（Fast Sync-Reply Slot）与 `alias` 防呆**：
   * 调用方执行 `gen_server:call(srv, req, 5000)` 时，递增自身 `PCB.call_epoch`（获得唯一双数等待代次 `epoch_w`），将 `{ caller: self(), reply_token: epoch_w | FAST_SLOT_BIT }` 随 `Envelope::GenCall` 发往 `srv` 后立即挂起。
   * 当 `srv`（或接管 `From` 的临时 Worker）调用 `reply` 时，检查 `caller.call_epoch`：若仍等于 `epoch_w` 且载荷 $\le 48\text{ B}$，CAS 将 `call_epoch` 推进为完成态，**直接把返回值写入 `caller` 的直通回复槽并通过同核 `next_slot` 唤醒 `caller`**（无需经过 `caller` 的 MPSC 邮箱链表，零节点分配、零邮箱扫描）。
   * 若 `caller` 在 5000ms 后已超时唤醒并将 `call_epoch` 推进到下一代，迟到的 `reply` 发现代次失配后**在发送侧原地静默丢弃**，彻底根治 Erlang 迟到回复堆积调用方邮箱的问题。

## 3. 容错信号语义与去中心化级联广播

### 3.1 Erlang 四大信号语义真值表

运行时严格执行 Erlang 的异常传播与 `:kill` 一步降级契约，确保故障隔离与监督树自愈的数学完备性：

| 入站信号与来源 | 接收方 `trap_exit == false`（普通进程默认） | 接收方 `trap_exit == true`（Supervisor / 守护服务） |
| --- | --- | --- |
| **主动自杀** `process:exit_self(R)` | 立即以原因 `R` 终止自身，向所有 `links` 与 `monitors_in` 广播 `R` | **自杀不受 `trap_exit` 拦截**：同样立即以 `R` 终止自身并向外广播 `R` |
| **外部/关联正常退出** `Exit(from, :normal)` | **静默忽略**，进程继续正常运行 | 转化为 `Envelope::SysExit(from, :normal)` 推入统一邮箱尾并唤醒 |
| **外部/关联异常退出** `Exit(from, R)` (`R != :normal, :kill`) | **立即被关联终止**，并向自身所有 `links` 继续级联广播相同原因 `R` | **安全拦截不死**：若 `from == parent && R == :shutdown`（`gen_server`）触发 `terminate`；否则转为 `Info::Exit(from, R)` 入箱 |
| **终极强杀** `process:exit(target, :kill)` | **不可捕获，强制立即终止**；向自身 `links` 与 `monitors_in` 广播时**原因强制改写为 `:killed`** | **无视 `trap_exit`，强制立即终止**；向自身 `links` 与 `monitors_in` 广播时**原因同样强制改写为 `:killed`** |
| **收到强杀波及广播** `Exit(from, :killed)` | `:killed` 属于非 `:normal` 异常，**被关联连带杀死**，继续向下游广播 `:killed` | **可被安全捕获！** 转化为 `Info::Exit(from, :killed)` 入箱，阻断爆炸半径并触发监督重启 |

```mermaid
stateDiagram-v2
    [*] --> Runnable: "spawn / spawn_link (原子建边)"
    Runnable --> Running: "Worker 弹出 u32 槽位 CAS 置 RUNNING"
    Running --> Runnable: "4000 Reductions 耗尽让出"
    Running --> Waiting: "receive 邮箱无匹配 (可选挂 recv_wheel)"
    Waiting --> Runnable: "新 Envelope 入箱 / recv_wheel 超时触发"
    Running --> Exiting: "自然返回 / exit_self / 未捕获外部异常 / 收到 :kill"
    Waiting --> Exiting: "收到未捕获外部异常 / 收到 :kill (CAS 抢占收割权)"
    Runnable --> Exiting: "执行前检测到 flags 含 EXITING_BIT"
    Exiting --> Reaped: "摘除局部 links/monitors 并发射 :killed 或 Reason，递增 generation 归还槽位"
    Reaped --> [*]
```

### 3.2 零全局锁局部关联表与大扇出并行强杀

为彻底移除现有 `Owner.life: RwLock<Lifecycle>` 全局读写锁：

1. **双槽确定性锁序协议**：每个进程在 `ProcessCold` 中各自维护 `link_lock: AtomicU8`、`links: SmallVec<[Pid; 2]>`、`monitors_in: SmallVec<[(u64, Pid); 2]>` 与 `monitors_out: SmallVec<[(u64, Pid); 2]>`。建立或解除双向 `link(A, B)` 时，严格按槽位下标 `min(A.slot, B.slot)` $\rightarrow$ `max(A.slot, B.slot)` 顺序获取两个 1 字节局部自旋锁，无死锁且百万进程跨核并发 `spawn_link` 零全局冲突。
2. **JIT 循环头微秒级强杀响应**：`process:exit(target, :kill)` 直接对 `target.flags` 执行 `fetch_or(FLAG_EXITING | FLAG_KILLED, AcqRel)`。若 `target` 正在 CPU 上执行死循环，Cranelift 生成的每个循环头 Reductions 检查点顺带检测 `flags & FLAG_EXITING`（单条寄存器/缓存行位测试指令），立即跳出机器码进入收割流程。
3. **点对点因果保序（Causal Ordering）**：所有可捕获的 `EXIT` 与 `DOWN` 信号均封装为 `Envelope` 推入目标同一个无锁 MPSC 邮箱链尾。由于 `A` 必须在停止执行用户代码进入 `Exiting` 阶段后才发射死亡信号，`A` 生前发往 `B` 的所有业务消息物理上必然排在 `A` 的 `EXIT`/`DOWN` 信封之前。
4. **大扇出分块多核广播**：进程退出通过 `mem::take` 一次性摘除 `links` 与 `monitors_in`。当关联邻居数 $\le 16$（覆盖 99% 常规监督子树）时，当前 Worker 原地非递归循环投递信号；当关联邻居数 $> 16$（如挂载 50,000 个子连接的网关协调进程被 `:kill`）时，按每批 `256` 个目标切分为 `SystemSignalJob` 压入调度器 `high_runq`，由全机多核 Worker 并行广播 `:killed` 清理子树，避免单核长时卡顿或调用栈溢出。

## 4. 全链路 7 大核心数据结构与字节级缓存行布局

### 4.1 核心数据结构选型总览

| 模块层级 | 核心数据结构 | 关键空间指标 | 并发原语与时间复杂度 |
| --- | --- | --- | --- |
| **1. 全局进程表** | 二级惰性分页定址数组 `ProcessTable` | 顶层目录 `4096 × 8B = 32 KiB`；每页 `1024` 槽定址不搬迁 | 读路径 `AtomicPtr::load(Acquire)` 两次内存解引用 $O(1)$（~3 ns），零锁零哈希 |
| **2. 进程控制块 (PCB)** | 冷热缓存行物理分离 `ProcessSlot` + `inline_frame: [u64; 12]` | **320 Bytes/Slot**（5 个缓存行）；90% 进程零堆帧分配 | Line 0 跨核原子 CAS；Line 1..4 仅 `RUNNING` Worker 独占无锁读写 |
| **3. 统一邮箱** | Vyukov 无锁 MPSC 单链表 + 消费端三游标（`tail` / `save` / `mark`） | 空邮箱 **0 堆分配**；节点由 TLS 池 + 64 批 `Recycle` 链复用 | 入箱 1 次 `AtomicPtr::swap` $O(1)$；顺序出箱与 `recv_mark` 定位 $O(1)$ 无锁 |
| **4. 消息信封** | 单缓存行对齐联合体 `Envelope`（`#[repr(C, align(64))]`） | 固定 **64 Bytes**（含 40B 内联载荷区） | $\le 40\text{ B}$ 标量/元组/小枚举零堆分配；大二进制走 `SharedBytes` CoW 切片 |
| **5. 局部生命周期表** | `ProcessCold` 内置 `SmallVec<[Pid; 2]>` + `AtomicU8` 局部锁 | $\le 2$ 条关联边零二次堆分配；不用时不分配 `ProcessCold` | 细粒度单槽/双槽有序锁 $O(\text{deg})$，彻底取代全局 `RwLock<Lifecycle>` |
| **6. 双分层时间轮** | 两套单态化 `HierarchicalWheel<T>`（24B 瘦身节点头 + 256 槽 `NodeSlab`） | `recv_wheel` 节点 32B；`biz_wheel` 节点 96B；空轮仅 5.1 KiB | 6×64 位图 `trailing_zeros` $O(1)$ 插入、原地改期与跨核无哈希表取消 |
| **7. 调度、注册表与 `pg`** | `Worker<u32>` 双队列 + `AtomPidTable` 原子数组 + `ArcSwap<Vec<Pid>>` | 队列每元素 **4 Bytes**（单缓存行 16 个进程） | `whereis(atom)` 按 `atom_id` 下标单次原子读 ~1.5 ns；`pg` 广播 RCU 读端零锁 |

### 4.2 `64-bit Pid` 位域编码与 `ProcessTable`

`Pid` 为 8 字节不透明值类型，位域划分为：

```text
 63            48 47            32 31                             0
+----------------+----------------+--------------------------------+
|  node_id (16b) | generation(16b)|        slot_index (32b)        |
+----------------+----------------+--------------------------------+
```

* `node_id == 0` 代表当前本地 VM 节点（支持集群最多 65,535 个直连远端节点透明路由 `remote_pid ! msg`）。
* `slot_index` 低 10 位为页内偏移（`0..1024`），中高位为页号。`ProcessPage` 一旦按需通过 `mmap` / `mimalloc` 对齐分配，在进程表生命周期内**物理地址永不重分配搬迁**，因此任何线程无需持有读锁即可安全解引用 `&page.slots[offset]` 并原子校验 `generation`。
* `generation`：槽位存活期间为非零奇数，进程退出完成收割后递增为偶数再归入当前 Worker 的 TLS 空闲槽缓存栈（`local_free_slots`，上限 256 槽），既保证刚释放的热缓存行优先复用，又在 65,536 次复用周期内杜绝悬垂 `Pid` ABA 误投递。

### 4.3 进程控制块 `ProcessSlot`（320 Bytes 缓存行物理隔离布局）

将跨核生产者高频写字段严格封闭在第 0 号缓存行（Bytes `0..64`），避免外部发信打断正在执行该进程的 CPU 核心对私有帧槽和邮箱消费游标的 L1 Cache 独占：

```rust
#[repr(C, align(64))]
pub struct ProcessSlot {
    // === Cache Line 0 (Bytes 0..64): 跨核并发共享区 (外部发信、信号与调度唤醒唯一触碰行) ===
    pub generation: AtomicU32,            // 4B: 奇数存活，偶数空闲
    pub flags: AtomicU32,                 // 4B: [2:0]=State | TRAP_EXIT | KILLED | EXITING | SYS_PRIO
    pub mailbox_head: AtomicPtr<MsgNode>, // 8B: MPSC 生产者原子 swap 入箱尾指针
    pub approx_qlen: AtomicU32,           // 4B: 近似待处理消息数 (发送方背压计费与监控读取)
    pub home_worker: AtomicU16,           // 2B: 上次执行的 Worker 编号 (缓存亲和唤醒)
    pub sched_hops: AtomicU8,             // 1B: 当前直传链跳数
    pub _pad0: u8,                        // 1B
    pub call_epoch: AtomicU64,            // 8B: gen_server:call 同步等待代次与完成标志
    pub fast_reply_u64: [AtomicU64; 4],   // 32B: 小返回值 (<=32B) 免入箱直通写回槽

    // === Cache Line 1 (Bytes 64..128): 执行核独占邮箱游标、定时器与续延控制区 (0 锁 / 0 原子) ===
    pub mailbox_tail: *mut MsgNode,       // 8B: 邮箱哨兵/消费队首指针
    pub save_cursor: *mut MsgNode,        // 8B: 选择性接收当前扫描游标
    pub recv_mark: *mut MsgNode,          // 8B: make_ref() 写入的队尾水位书签
    pub active_wait_timer: u64,           // 8B: recv_wheel 挂起槽句柄 [worker:12 | gen:20 | idx:32]
    pub timer_epoch: u32,                 // 4B: receive...after 唤醒惰性失效代次
    pub resume_state: u32,                // 4B: Stackless Cranelift 状态机分支编号
    pub resume_fn: Option<JitResumeFn>,   // 8B: 原生机器码恢复入口指针
    pub code_epoch: u64,                  // 8B: 当前绑定的模块代码版本代次
    pub cold: Option<Box<ProcessCold>>,   // 8B: 惰性分配冷数据 (不用时为 None，0 额外堆内存)

    // === Cache Line 2 & 3 (Bytes 128..256): 内联无栈局部变量帧槽 (128B = 16 个 64-bit 寄存器槽) ===
    pub inline_frame: [u64; 16],          // 128B: 跨 receive 存活的标量/指针直接内联，免堆帧分配

    // === Cache Line 4 (Bytes 256..320): 溢出扩展帧、统计账单与安全回收链接 ===
    pub spill_frame_ptr: *mut u64,        // 8B: 仅当跨挂起活跃变量 > 16 槽时按需分配
    pub spill_frame_cap: u32,             // 4B: 溢出槽容量
    pub inline_pointer_mask: u32,         // 4B: 标记 inline_frame[0..16] 中哪些槽持有 RC 引用需 Drop
    pub reductions_total: u64,            // 8B: 累计消耗 Reductions (process_info 实时观测)
    pub save_skipped_len: u32,            // 4B: 当前 Save Queue 累计未匹配消息数 (超阈值告警/熔断)
    pub max_mailbox_len: u32,             // 4B: 可选单邮箱硬容量上限 (0 表示无硬上限靠背压流控)
    pub _pad_end: [u8; 32],               // 32B: 补齐至 320B (5 × 64B 整缓存行，防相邻槽位伪共享)
}
const _: () = assert!(std::mem::size_of::<ProcessSlot>() == 320);
```

#### 100 万空闲带超时 Actor 物理内存核算

* **进程表槽位（`ProcessSlot`）**：$1,000,000 \times 320\text{ B} = 320.0\text{ MiB}$（已包含 16 个 64 位局部变量状态槽，空邮箱采用延迟哨兵 0 堆节点）。
* **`recv_wheel` 紧凑超时节点**：24B 瘦身节点头 + 8B `RecvWait { slot: u32, epoch: u32 }` = **32 Bytes/Node**；$1,000,000 \times 32\text{ B} = 32.0\text{ MiB}$。
* **页目录与 Per-Worker 双时间轮头**：$< 1\text{ MiB}$。
* **总计驻留内存**：**约 `353 MiB`**（相比传统有栈协程或双轨序列化状态方案降低一个数量级）。

### 4.4 64 字节 `Envelope` 与三游标选择性接收邮箱

```rust
#[repr(C, align(64))]
pub struct Envelope {
    pub kind: u8,              // 0=GenCall, 1=GenCast, 2=Info, 3=SysExit, 4=SysDown, 5=SysCtrl
    pub inline_len: u8,        // 内联载荷字节数；0xFF 表示大载荷存放在 heap_payload 中
    pub variant_tag: u16,      // 枚举构造器序号 (编译期静态跳转直查)
    pub type_tag_id: u32,      // 全局唯一 32 位消息类型哈希 ID (供裸 Pid 动态安全匹配校验)
    pub sender_or_mref: u64,   // 发送方 Pid 或 MonitorRef 低位
    pub reply_token: u64,      // GenCall 回复代次 / 关联 Ref 序号
    pub payload: [u8; 40],     // 40B 内联标量/小结构体/SharedBytes 句柄存储区
}
const _: () = assert!(std::mem::size_of::<Envelope>() == 64);
```

**无锁三游标选择性接收机制**：
1. **空邮箱零哨兵驻留**：邮箱完全排空进入空闲态时，将最后一个哨兵节点退回当前 Worker 的 `TLS_MSG_NODE_POOL`，`mailbox_head` 与 `mailbox_tail` 均置空，百万空闲 Actor 邮箱节点内存为 **0**。
2. **顺序消费快路径（`save_cursor == mailbox_tail`）**：`gen_server` 及 95% 常规 `receive` 命中队首第一条消息时，直接推进 `mailbox_tail` 并将旧节点放入 Worker 本地池或 64 批原子 `Recycle` 链（无指针 CAS，彻底免除 ABA）。
3. **选择性跳过与 `recv_mark` 书签**：当前分支不匹配时，`save_cursor` 向后滑动保留原消息顺序；一旦某条后续消息匹配成功，在消费者独占段修改前驱 `next` 摘除该节点，并将 `save_cursor` 复位回 `mailbox_tail`。当代码执行 `r = make_ref()` 准备发起自定义请求-响应时，自动将当前 `mailbox_head` 快照写入 `PCB.recv_mark`，随后的 `receive` 若包含以 `^r` 为键的模式，直接将扫描起点跳至 `recv_mark`，$O(1)$ 绕过所有历史未消费消息。

## 5. Per-Worker 双实例分层时间轮架构

### 5.1 同套泛型代码、双物理实例隔离设计

复用 `src/cel-timer/src/wheel.rs` 的 6 级 × 64 槽位图分层时间轮（覆盖 $64^6\text{ ms} \approx 2.18$ 年跨度）与 256 槽块状 `NodeSlab<T>`，首先对 `Node<T>` 头部做紧凑化瘦身：在 `HierarchicalWheel` 顶层保存单一 `origin: Instant` 基准，将每个节点的 `at: Instant`（16B）替换为相对纳秒偏移 `at_ns: u64`（8B），并利用同槽位双向链表尾插天然保序移除 `order: u64`（8B），使 **`Node` 固定头由 40 Bytes 降至 24 Bytes**。

在此基础上，**每个 Scheduler Worker 内部并排实例化两个物理隔离的时间轮**：

| 属性 | 实例 A：`recv_wheel`（`receive ... after` 专用） | 实例 B：`biz_wheel`（`timer:send_after` 业务专用） |
| --- | --- | --- |
| **具体实例化类型** | `HierarchicalWheel<RecvWait>` | `CachePadded<Mutex<HierarchicalWheel<BizTimer>>>` |
| **单节点总大小** | 24B 头 + 8B `{ slot: u32, epoch: u32 }` = **32 Bytes** | 24B 头 + 8B `target_pid` + 64B `Envelope` = **96 Bytes** |
| **内存对齐收益** | 无大枚举填充浪费，100 万挂起超时仅占 **32 MiB**（1 缓存行装 2 节点） | 仅按实际业务定时消息数量按需分配 256 槽块 |
| **锁与跨核模型** | **100% Worker 线程私有零锁（`!Sync`）** + 无锁异核回收小队列 `remote_cancels` | 分片细粒度锁，支持业务拿着 `TimerRef` 跨任意核同步调用 `cancel_timer` 立即返回 `bool` |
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

* **零独立定时器后台线程**：彻底移除现有的 `"cel-local-actors"` 与 `"cel-await-clock"` 线程。每个 Scheduler Worker 在准备进入 `epoll_wait` 或 `park_timeout` 阻塞休眠前，直接取 `min(recv_wheel.next_deadline(), biz_wheel.next_deadline())` 作为内核等待超时参数。

## 6. Stackless Cranelift 状态机与 4000 Reductions 公平调度器

### 6.1 Stackless Cranelift `receive` 分段编译（突破 `MAX_IO_FIBERS` 限制）

为避免百万挂起 Actor 占用有栈协程虚拟内存池（现有 `fiber.rs` 上限仅 2048），所有包含 `receive` 的进程函数由 `celc-async-mir` 与 Cranelift 编译为 **无栈机器码状态机函数** `extern "C" fn(pcb: *mut ProcessSlot, worker_ctx: *mut WorkerCtx, reds_left: i64) -> i64`：

1. **满速原生热循环**：只要邮箱中有匹配消息且 `reds_left > 0`，尾递归 `session_loop(sock, uid, 0)` 直接在 Cranelift 内部编译为**原生 CPU 寄存器回边跳转**，所有局部变量全程驻留在物理寄存器中，无需读写 `PCB.inline_frame`。
2. **极简挂起切片**：仅当：① `receive` 扫描至邮箱末尾无匹配消息需等待；或 ② 循环头扣减后 `reds_left <= 0` 时间片耗尽时，生成的慢路径跳板代码才将当前恢复点活跃的 $K$ 个局部变量（通常 $K \le 12$）通过连续 `mov` 指令存入 `pcb.inline_frame[0..K]`，记录 `pcb.resume_state` 后直接 `ret` 返回 Worker 主循环。唤醒恢复时通过机器码跳转表一步载入对应寄存器继续执行。

### 6.2 `4000 Reductions` 公平调度与 `u32` 双优先级队列

每个 Scheduler Worker 维护以下极简调度结构：

* `next_slot: Option<u32>`：单槽同核热传递位（Ping-Pong 延迟优化）。当进程 A 发消息唤醒空闲进程 B 时，优先放入当前 Worker 的 `next_slot`，但**严格约束两点**：① 连续直传跳数 `pcb.sched_hops <= 2`（达到 2 跳强制入 `normal_runq` FIFO 队尾）；② **B 只能继承当前时间片剩余的 `reds_left` 余额**（修复现有 `Runnable::run` 128 跳每跳重置满预算饿死同核其他队列的漏洞）。
* `high_runq: crossbeam_deque::Worker<u32>`：存放 `Supervisor` 进程、系统控制请求及大扇出 `:killed` 信号广播块，优先排空。
* `normal_runq: crossbeam_deque::Worker<u32>`：存放 `u32` 进程槽位下标的本地 FIFO 队列（单缓存行容纳 16 个进程，彻底消除 `16B Arc<dyn Runnable>` 原子引用计数与虚表跳转开销，并在 `worker_loop` 最外层仅保留唯一一层异常兜底）。

**四维统一 Reductions 计费规则（每个调度时间片固定 `CONTEXT_REDS = 4000`）**：

1. **计算与函数回边**：沿用 `jit_fuel.rs` 编译期 RPO 循环头静态合并计费，每条回边或函数调用按直路基本块指令数 `div_ceil(32)` 扣减 `reds_left`。
2. **发送方邮箱背压惩罚**：执行 `target ! msg` 时无锁读取 `target.approx_qlen`（`Relaxed`）：扣减 `cost = (1 + (qlen >> 6)).min(64)` Reductions。目标积压越深，快生产者越快耗尽时间片被抢占下核，自动将 CPU 时间让渡给慢消费者排空邮箱。
3. **大邮箱选择性接收扫描扣费**：在 `receive` 中跳过不匹配消息时，每跳过 `16` 条消息扣减 `1` Reduction；若扫完前 `reds_left` 归零，保留当前 `pcb.save_cursor` 直接让出到 `normal_runq` 队尾，下一轮从 `save_cursor` 续扫，彻底杜绝大邮箱 $O(N^2)$ 卡核。
4. **自适应 I/O 与时间轮推进节拍**：Worker 累计每消耗 `16,000` Reductions（约 4 个满额时间片）或距上次推进超过 `200 µs` 时，执行一次非阻塞 `recv_wheel.expire(now)`、`biz_wheel.expire_batch(now, 128)` 与本分片 `epoll_wait(..., 0)`；同时在满载（`parked_count == 0`）热路径跳过无谓的 `fence(Ordering::SeqCst)` 跨核唤醒探测。

## 7. 五大深水区工程权衡与分阶段落地路线

### 7.1 关键深水区设计权衡

1. **CoW 零拷贝共享下的「大对象析构炸弹（Drop Bomb）」防护**：Cel 跨进程传递 `SharedBytes`、`SharedVec` 与 `OrderedMap` 采用引用计数零拷贝共享。为防止某个包含数十万节点的巨型容器恰好在业务 Actor 时间片内引用归零触发数毫秒同步递归析构，所有引用计数容器在 `strong_count == 1` 销毁时检查元素规模：若节点数 `> 256`，直接将底层指针推入后台惰性回收池异步分批释放，确保调度核帧延迟恒定。
2. **静态 `Pid<M>` 与通用 `Pid` 的类型安全边界**：所有可入箱消息类型必须在编译期通过 `Sendable` 校验（仅允许标量、不可变/CoW 值容器、`Pid`、`Ref`、`TimerRef` 及显式移交所有权的资源句柄）。同构 `Pid<M> ! msg` 编译期静态消解类型；异构裸 `Pid ! msg` 通过 `Envelope.type_tag_id`（32 位稳定类型指纹）在接收端 `receive` / `handle_info` 做常数时间校验匹配，兼顾静态零开销与异构组播灵活性。
3. **选择性接收积压监控与熔断**：编译器对 `gen_server` 生成全消费循环（零 Save Queue 积压），对局部 `make_ref()` 模式自动注入 `recv_mark` 书签；运行时统计 `pcb.save_skipped_len`，超过软阈值（默认 4,096）输出限频观测告警，若设置了 `max_mailbox_len` 硬上限则以 `ExitReason::MailboxOverflow` 主动终结异常滞留进程。
4. **重阻塞 NIF 与磁盘同步调用的 Dirty Pool 卸载**：执行耗时不可中断的外部 C/Rust NIF 或阻塞文件系统调用时，自动保存 `ProcessSlot` 挂起状态并将闭包提交至独立的 `dirty_cpu` / `dirty_io` 辅助线程池，完成后将结果推回邮箱并置位 `RUNNABLE`，绝不阻塞主 Actor 调度线程与本地时间轮。
5. **热代码更新（Hot Code Upgrade）切换边界**：`gen_server` 主循环在每次取下一条 `Envelope` 前比较本地 `pcb.code_epoch` 与模块最新发布的 `CodeImage` 代次，发现新版本即触发 `code_change(old_vsn, state)` 迁移状态并跳转新版函数入口；自由 `spawn` 进程内部普通本地尾递归维持原版本运行直至结束，仅在显式调用模块限定入口 `Mod:loop(state)` 时切入新代码映像，旧映像在活跃引用归零后由 `cel-code-lifetime` 安全卸载。

### 7.2 对照现有仓库的四阶段重构落地计划

1. **Phase 1：时间轮瘦身与 Per-Worker 双时间轮引擎（`src/cel-timer` & `src/cel-scheduler`）**
   * 在 `cel-timer/src/wheel.rs` 落地 24B 相对纳秒节点头与 `reschedule_in_place` 原地改期接口；
   * 在 `cel-scheduler` Worker 上下文接入 `recv_wheel`（含无锁 `remote_cancels`）与 `biz_wheel`，将空闲休眠 `park_timeout(10ms)` 替换为双时间轮精确最近期限，并补齐 100 万并发定时器改期/取消内存与吞吐基准。
2. **Phase 2：百万级无锁进程底座与信号引擎（新建或重构 `src/cel-proc`）**
   * 实现 `64-bit Pid`、二级惰性分页 `ProcessTable`、320B 缓存行隔离 `ProcessSlot`、64B `Envelope` 三游标无锁 MPSC 邮箱、`AtomPidTable` 与 `ArcSwap` 进程组；
   * 实现去中心化 `ProcessCold` 双槽有序锁 `link` / `monitor`、`trap_exit` 以及 `:kill` $\rightarrow$ `:killed` 分块并行广播，通过 `4B u32` 双优先级队列与 `4000 Reductions` 公平调度器跑通 100 万 Rust 原生闭包进程压测。
3. **Phase 3：Stackless Cranelift `receive ... after` 与 `gen_server` 编译降级（`src/celc-actor` & `src/celc-async-mir` & `src/cel-nested-vm`）**
   * 在前端与 MIR 层开放自由进程 `spawn` / `spawn_link` / `spawn_monitor`、统一邮箱 `receive ... after` 模式匹配与 `recv_mark` 书签分析；
   * 实现 `behaviour(gen_server)` 编译期单态化展开（`init` / `handle_continue` / `handle_call` 直通回复槽 / `handle_cast` / `handle_info` / `terminate` / `hibernate`）及 Stackless Cranelift `inline_frame` 机器码生成。
4. **Phase 4：旧单线程控制面裁撤与全套 OTP 标准库对齐（`stdlib/std` & `tests/`）**
   * 将现有 `actor Name { on ... }` 声明平滑重映射至新版 `gen_server` 单态化后端，彻底移除 `local_actor.rs` 单线程 `"cel-local-actors"`、`ActorTimers` `BTreeMap`、`ref_actor.rs` 线性 `sweep` 与全局 `RwLock<Lifecycle>`；
   * 对齐 `std/supervisor.cer`、`std/pg.cer`、`std/sys.cer` 与 `observer` 实时指标，完成 100 万驻留 Actor 内存（$\le 360\text{ MiB}$）、跨核 Mesh 通信吞吐与关联 `:kill` 风暴回归门禁。
