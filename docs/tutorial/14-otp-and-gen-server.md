# 第 14 章 · 步入 OTP 殿堂：从手写 `my_server` 到零开销 `GenServer`

> **本章源码**：`docs/tutorial/examples/ch14_otp_gen_server.cer`  
> **对标《Erlang 趣学指南》**：第 14 章（14.1 什么是 OTP + 14.2 提炼通用服务器 + 14.3–14.5 `gen_server` 详解）  
> **主线演进**：告别手搓信封与 `Ref` 样板，把定时任务调度器升级为编译期零开销单态化的 `behaviour(gen_server).`！

## 1. 故事引入：把每个服务都重复写八遍的脏活交给框架，你只写纯业务逻辑

回顾上一章末尾我们总结的“手搓并发服务六宗痛”：每次写一个猫咪租赁店 `kitty_server`、一个购物车服务或者我们的任务调度器，你都得重新写一遍：
- 启动握手的 `spawn_link`；
- 同步请求自动挂临时 `monitor`、生成 `make_ref()`、超时清理 `demonitor(..., true)`；
- 异步单向通知（Fire-and-Forget）；
- 系统原生超时或监控消息分发；
- 收到父监督者 `'shutdown'` 信号时的统一清理退场。

在《Erlang 趣学指南》第 14.2 节中，Fred Hébert 带着读者把上面所有与业务无关的“并发管道工脏活”抽进一个叫 `my_server` 的通用容器，只留几个纯状态转换回调函数给具体业务模块填——恭喜你，你刚刚重新发明了 OTP 最著名的基石行为模式：**`gen_server`（通用服务器）**！

更令人振奋的是：在传统 Erlang 里，`gen_server` 与业务回调模块之间隔着一层运行时动态 `Mod:handle_call(...)` 跨模块间接调用与元组封箱；而在 Cel 中，声明一句 **`behaviour(gen_server).`** 后，**编译器直接在编译期将你的 `State`、`Call`、`Cast` 单态化内联展开成零虚表、强类型校验的 C1M 专用事件循环**——既有 OTP 工业级可靠性，又跑出裸手写状态机的极限速度！

## 2. 核心机制循序推导

### 2.1 一张蓝图看懂 `behaviour(gen_server).` 的强类型契约

在模块顶部写下 `behaviour(gen_server).` 后，你只需声明三样强类型数据与一组标准回调：

```cer
behaviour(gen_server).

struct State {
    bootstrapped: bool,
    jobs: Vec<ScheduledJob>
}

// 1. 同步调用契约：每个变体直接用 `-> ReturnType` 钉死它的专属返回类型！
enum Call {
    Schedule({u64, u64, u64}) -> u64,
    Ready(u64) -> Vec<u64>,
    AsyncScore(u64) -> u64,
    TotalCount -> u64
}

// 2. 异步投递契约：发完即走，不等待回复
enum Cast {
    Cancel(u64)
}
```

睁大眼睛看 `enum Call` 里的 `Schedule({u64, u64, u64}) -> u64` 和 `Ready(u64) -> Vec<u64>`！在动态类型 Erlang 里，`gen_server:call(Srv, Req)` 返回的是毫无静态约束的 `term()`，服务端回错了类型只有线上调用方崩了才知道；而在 Cel 中，**当你调用 `gen_server:call(srv, Call::Ready(1250))` 时，编译器自动推导出返回值精确为 `Result<Vec<u64>, gen_server::CallError>`**，如果在 `handle_call` 的 `Ready` 分支里误回了整数，编译当场报错！

### 2.2 生命周期全回调地图与 `init_continue` 非阻塞预热

编译器为你自动生成 `start(arg)` 与 `start_link(arg)` 启动入口，并按严格生命周期驱动各回调：

| 回调函数 | 触发时机 | 典型返回构造器与核心价值 |
| :--- | :--- | :--- |
| **`init(arg)`** | `start_link` 创建子进程时**同步阻塞父进程**直至返回 | `gen_server:init_ok(state)`，或用 **`init_continue(state, 'tag')`** 秒回父进程、把耗时预热推迟到下一步！ |
| **`handle_continue(tag, state)`** | `init_continue`（或 `reply_continue`）返回后**先于邮箱第一条外部请求**必定立即执行 | 预加载种子任务、连接平级服务、向父监督者申请动态子进程（第 18 章防死锁神器！） |
| **`handle_call(req, from, state)`** | 客户端调用 `gen_server:call(pid, req)`（默认 5000ms 超时，内嵌自动 `monitor`） | `gen_server:reply(val, next_state)` 立即回信；或 `noreply(next_state)` 将 `from` 转交后台异步回信！ |
| **`handle_cast(msg, state)`** | 客户端调用 `gen_server:cast(pid, msg)` 异步通知 | `gen_server:noreply(next_state)` 或 `stop(reason, next_state)` |
| **`handle_info(info, state)`** | 收到空闲超时 `Info::Timeout`、监控 `'DOWN'` 或原生 `!` 消息 | `noreply(next_state)` 或 `noreply_hibernate(next_state)` 空闲内存压缩 |

### 2.3 高阶绝技：`gen_server:bind_from` + `reply_to` 异步移交回复

如果某个同步 `Call::AsyncScore(weight)` 需要算很久或查外部慢接口，直接在 `handle_call` 里阻塞计算会把当前 `GenServer` 卡住，导致后面排队的轻量 `Ready` 查询全部跟着排队受罪！

OTP 为此设计了优雅的**延迟回复转交机制**：
1. 在 `handle_call` 中调用 `typed_from = gen_server:bind_from(req, from)`，把无类型信封绑定为强类型回信句柄 `gen_server::From<u64>`；
2. `spawn` 一个一次性后台子进程去干慢活，算完后由子进程直接调用 `gen_server:reply_to(typed_from, result)` 把结果寄回给当初等待的客户端；
3. `handle_call` 本身立即返回 `gen_server:noreply(state)`，主服务一微秒都不卡顿，继续接待下一位客人！

## 3. 保持冷静（Keep It Cool）：严禁 `GenServer` 对自己发起同步 `call` 自死锁！

这是一条写进无数事故复盘报告里的铁律：**在 `GenServer` 的任何回调函数（`init`、`handle_call`、`handle_cast`、`handle_info`）内部，绝对禁止对 `self()`（或者两个 `GenServer` 互相在 `handle_call` 里同步 `call` 对方）发起 `gen_server:call`！**

道理一想就通：进程同一时刻只能处理一条回调。你在 `handle_call` 里调用 `gen_server:call(self(), ...)`，就是在发出一封信后原地阻塞等待“我自己把当前回调跑完去收下一封信并给我回信”——结果必定是 100% 死锁直到 5000 毫秒超时报错 `CallError::Timeout`！内部逻辑复用请直接提炼普通私有纯函数调用。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **1 字节判别码零装箱快路径**：Erlang `gen_server` 每次请求回复都要构造 `{'$gen_call', {Pid, Ref}, Request}` 嵌套元组；Cel 的 `behaviour(gen_server).` 在编译期为每个 `Call`/`Cast` 变体分配紧凑标签与单态化分发分支，并内置 `init_continue`（对应 OTP 21+ `{ok, State, {continue, Tag}}`），彻底告别在 `init` 里发 `self() ! init_step2` 被外部早到消息插队的古典隐患！

## 5. 完整可运行示例与 CLI 实验

`ch14_otp_gen_server.cer` 将我们的定时任务调度器正式重构为单态化 `GenServer`：启动时通过 `init_continue` 注入 `0` 号系统种子任务，接着同步登记 3 项业务任务、异步 `cast` 取消 `0` 号种子任务、把 `AsyncScore(4)` 移交后台子进程计算回复 `40`，查询第 `1250` 毫秒到期任务列表，最后通过 `'shutdown'` 信号干净停止服务：

```cer
behaviour(gen_server).

struct ScheduledJob {
    id: u64,
    due_ms: u64,
    cancelled: bool
}

struct State {
    bootstrapped: bool,
    jobs: Vec<ScheduledJob>
}

enum Call {
    Schedule({u64, u64, u64}) -> u64,
    Ready(u64) -> Vec<u64>,
    AsyncScore(u64) -> u64,
    TotalCount -> u64
}

enum Cast {
    Cancel(u64)
}

init(_seed: u64): gen_server::Init<State> ->
    gen_server:init_continue(
        State { bootstrapped: false, jobs: vec:new() },
        'seed_system_job'
    ).

handle_continue(tag: atom, state: State): gen_server::CastResult<State> ->
    case tag of
        'seed_system_job' ->
            jobs = clone(state.jobs),
            vec:push(jobs, ScheduledJob { id: 0, due_ms: 1000, cancelled: false }),
            gen_server:noreply(State { bootstrapped: true, jobs: jobs });
        _ ->
            gen_server:noreply(state)
    end.

handle_call(req: Call, from: gen_server::FromAny, state: State): gen_server::CallResult<State> ->
    case req of
        Call::Schedule(spec) ->
            {id, now_ms, delay_ms} = spec,
            due_ms = now_ms + delay_ms,
            jobs = clone(state.jobs),
            vec:push(jobs, ScheduledJob { id: id, due_ms: due_ms, cancelled: false }),
            gen_server:reply(due_ms, State { bootstrapped: state.bootstrapped, jobs: jobs });
        Call::Ready(now_ms) ->
            ids: Vec<u64> = vec:new(),
            for job in &state.jobs {
                if (not job.cancelled) andalso now_ms >= job.due_ms ->
                    vec:push(ids, job.id)
                end
            },
            gen_server:reply(ids, state);
        Call::AsyncScore(weight) ->
            typed_from = gen_server:bind_from(req, from),
            _ = spawn(fn[typed_from: gen_server::From<u64>, weight: u64]() ->
                _ = gen_server:reply_to(typed_from, weight * 10)
            end),
            gen_server:noreply(state);
        Call::TotalCount ->
            gen_server:reply(len(state.jobs), state)
    end.

handle_cast(msg: Cast, state: State): gen_server::CastResult<State> ->
    case msg of
        Cast::Cancel(target_id) ->
            updated: Vec<ScheduledJob> = vec:new(),
            for job in &state.jobs {
                if job.id == target_id ->
                    vec:push(updated, ScheduledJob { id: job.id, due_ms: job.due_ms, cancelled: true })
                ; _ ->
                    vec:push(updated, clone(job))
                end
            },
            gen_server:noreply(State { bootstrapped: state.bootstrapped, jobs: updated })
    end.

handle_info(_info: gen_server::Info, state: State): gen_server::CastResult<State> ->
    gen_server:noreply(state).

main(): Vec<u64> ->
    old_trap = trap_exit(true),
    srv = result:unwrap_or(start_link(0), self()),
    _ = gen_server:call(srv, Call::Schedule({1, 1000, 250})),
    _ = gen_server:call(srv, Call::Schedule({2, 1000, 500})),
    _ = gen_server:call(srv, Call::Schedule({3, 1100, 150})),
    gen_server:cast(srv, Cast::Cancel(0)),
    score = result:unwrap_or(gen_server:call(srv, Call::AsyncScore(4)), 0),
    io:println_u64(score),
    ready = result:unwrap_or(gen_server:call(srv, Call::Ready(1250)), vec:new()),
    total_jobs = result:unwrap_or(gen_server:call(srv, Call::TotalCount), 0),
    io:println_u64(total_jobs),
    _ = process:exit(srv, 'shutdown'),
    _ = receive {'EXIT', ^srv, 'shutdown'} -> true after 1000 -> false end,
    _ = trap_exit(old_trap),
    ready.
```

运行验证：

```bash
cel check docs/tutorial/examples/ch14_otp_gen_server.cer --json
cel run docs/tutorial/examples/ch14_otp_gen_server.cer --no-io --json
```

实测结果：异步后台计分打印 `40`，总登记任务数（含被标记取消的 0 号种子任务 + 3 项业务任务）打印 `4`，未取消且在 `1250` 毫秒到期的任务准确返回 `["1", "3"]`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "Vec<u64>", "value": ["1", "3"] },
  "stdout": "40\n4\n"
}
```

## 6. 动手推演挑战：`cast` 之后为什么能确保 `Ready` 一定看到取消结果？

观察 `main()` 中的两行顺序：我们先发出了**异步不等待**的 `gen_server:cast(srv, Cast::Cancel(0))`，随后发起了同步查询 `gen_server:call(srv, Call::Ready(1250))`。既然 `cast` 不等服务端处理完就立刻返回了，有没有可能 `Ready(1250)` 反而抢在 `Cancel(0)` 前面被处理，把 `0` 号任务也漏进返回值里？如果注释掉那行 `cast`，返回值会变成什么？

<details>
<summary>核对推导</summary>

1. **绝不可能抢在前面！** 在 Cel（以及 Erlang）的并发内存模型中，**同一对发送者与接收者之间的消息严格保证 FIFO（先进先出）投递顺序**。因为 `Cast::Cancel(0)` 和随后的 `Call::Ready(1250)` 都是由同一个 `main` 进程发往同一个 `srv` 进程，`Cancel(0)` 必定排在 `srv` 信箱的前面先被消费完毕，然后才轮到 `Ready(1250)` 读取状态。
2. 如果注释掉 `gen_server:cast(srv, Cast::Cancel(0))`，由 `handle_continue` 在一切请求之前种下的 `0` 号系统任务（`due_ms: 1000`）依然保持活跃，最终返回值就会变成 `["0", "1", "3"]`——这同时证明了 `handle_continue` 严格先于第一条外部请求执行！

</details>
