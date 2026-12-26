# 第 18 章 · 洋葱理论、错误内核与有界进程池 `ppool`

> **本章源码**：`docs/tutorial/examples/ch18_onion_and_ppool.cer` + 完整多模块工程 `docs/tutorial/examples/projects/ppool-project/`  
> **对标《Erlang 趣学指南》**：第 18 章（18.1–18.6 构建监督树与通用有界进程池 `ppool`）

## 1. 故事引入：无限 `spawn` 很爽，但一万个并发文件句柄会当场把操作系统呛死！

在第二卷我们说过，单机派生几十万个纯内存 C1M 进程轻而易举。但一旦每个进程都要去干点**消耗稀缺外部资源**的活——比如同时打开磁盘文件扫描正则（下一章的 `celcount`）、同时连向只有 100 个连接配额的 PostgreSQL 数据库、或者同时调用下游限流的第三方支付网关——无脑 `spawn` 一万个工作进程就会瞬间耗尽操作系统的文件描述符（`EMFILE: Too many open files`）或把下游服务打崩！

我们需要一个**有界并发阀门（Bounded Process Pool，`ppool`）**：你可以给池子设定硬配额（比如最多允许 `N` 个任务同时在飞），当第 `N + 1` 个请求到来时，为调用方提供两种干净明确的工程策略：
1. **立即非致命拒绝（`RunNow` $\rightarrow$ `Err('noalloc')`）**：适用于网关削峰限流——池子满了立刻诚实告知调用方稍后再试，**绝不因为超载就把池管理员自己炸崩溃**！
2. **有序延迟排队（`SyncQueue`）**：利用我们在第 09 章学的双栈 FIFO 队列 `queue::Queue` 和第 14 章学的 `gen_server::From<R>` 延迟回信句柄，把超出配额的请求排进等待队列；每当有一个在飞工人完工汇报 `Cast::WorkerFinished`，立刻按先进先出顺序把等待队列头部的任务顶上去执行！

而在搭建这棵监督树之前，我们必须先掌握整个 Erlang/OTP 架构学的最高心法——**错误内核（Error Kernel）与洋葱理论（Onion Theory）**。

## 2. 核心机制循序推导

### 2.1 洋葱理论与数据的三种命运

Jesper Louis Andersen 与 Fred Hébert 把一个高可靠并发系统的监督树比作一颗层层包裹的洋葱：

```text
          ┌───────────────────────────────────────────────┐
          │   最外层洋葱皮：网络解析 / 磁盘 I/O / 危险计算 │  <-- 脏活累活全放这！随便崩，秒级重来
          │    ┌─────────────────────────────────────┐    │
          │    │  中层协调器：连接池配额 / 协议状态机  │    │  <-- 极少出错，由上层监督对配恢复
          │    │    ┌───────────────────────────┐    │    │
          │    │    │ 核心错误内核 (Error Kernel) │    │    │  <-- 只做内存记账与表查询，绝不碰外部 I/O！
          │    │    └───────────────────────────┘    │    │
          │    └─────────────────────────────────────┘    │
          └───────────────────────────────────────────────┘
```

设计监督树时，把你的业务状态按丢失代价划分为三类：
1. **静态配置数据**（监听端口、池大小上限 `limit`）：直接来自启动参数或 `application` 环境，重启后原样重读即可；
2. **动态可重算数据**（当前正在飞的某个子任务中间结果）：放在最外层叶子 Worker 里，崩了大不了重跑那一个任务；
3. **动态核心不可丢账本**（排队等待回复的客户端句柄队列 `waiters`、当前已分配配额计数 `in_flight`）：放进**错误内核（`ppool` 协调进程 `State`）**！

**铁律**：错误内核进程里只允许写最纯粹、100% 确定不会抛外部异常的内存计数与队列进出逻辑（哪怕池满超载，也只是正常返回 `Err('noalloc')`，绝不在内核里 `assert` 自杀！）；所有可能超时、报错或崩溃的实际作业一律推给 `spawn` 出去的外层工人进程执行！

### 2.2 经典死锁避坑：为什么不能在 `GenServer::init` 里同步调父监督器？

在《Erlang 趣学指南》第 18.3 节第 244 页，作者故意带着读者踩中了 OTP 历史上最著名的启动死锁：
1. 父监督器 `ppool_sup` 正在启动它的第一个孩子 `ppool_serv`，此时**父监督器正同步阻塞等待 `ppool_serv:init` 返回**，根本没空去读自己的信箱；
2. 结果 `ppool_serv` 在自己的 `init` 函数里，反过来调用 `supervisor:start_child(parent_sup, worker_sup_spec)`（向父监督器发同步消息请求动态挂载工人子监督器，并原地死等父监督器回信）！
3. 父等子初始化完，子等父回信建孙子——**双向死锁，系统直接卡死在启动阶段！**

在原书旧版 OTP 里，作者不得不发一条丑陋的 `self() ! {start_worker_sup, ...}` 自消息绕过去（还得小心别被外部请求抢先插队）；而在现代 OTP 与 Cel 中，第 14 章学到的 **`gen_server:init_continue(state, 'attach_worker_sup')`** 正是为此而生的官方解药：
- `init` 毫秒级立即返回，先把父监督器解放出来进入正常接信状态；
- 运行时保证紧接着在第一条外部业务 `Call` 之前执行 `handle_continue('attach_worker_sup', state)`，此时再安全地完成池初始化，零死锁、零插队风险！

## 3. 保持冷静（Keep It Cool）：无界排队（Unbounded Queue）迟早也是炸弹！

对比 `RunNow`（满载立即回 `Err('noalloc')`）和 `SyncQueue`（满载进 `waiters` 排队）：很多业务开发喜欢偷懒全用 `SyncQueue`，觉得“排队总比报错好”。

**保持冷静**：如果下游消费速度长期只有 100 QPS，而上游洪峰持续以 5000 QPS 灌进来，无上限的 `waiters` 队列会在几秒钟内积压几万个挂起请求——等排在队尾的请求终于轮到执行时，前端调用方的 2000ms 超时早就断开重试了，你的服务器在做 100% 无效的僵尸计算！**成熟的生产进程池应当同时限制并发在飞数 `limit` 与最大排队深度 `max_queue_len`**，超出排队上限后同样立即快速失败（Fail-Fast）施加背压。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **强类型回信句柄入队 `queue::Queue<Waiter>`**：在 Cel 中，被挂起排队的客户端回信通道 `gen_server::From<Result<String, atom>>` 是一个编译期强类型对象，可以直接装进 `struct Waiter` 存入 FIFO 队列，并移交给随后派生的子进程调用 `gen_server:reply_to` 直接点对点回信，无需在协调进程中多绕一趟中转复制。

## 5. 完整可运行示例与本地多模块工程实验

单文件沙箱版 `ch18_onion_and_ppool.cer` 构建了一个并发配额上限 `limit = 1` 的有界进程池：
1. 第一笔 `RunNow("job_a")` 抢到唯一配额，立即受理打印 `"accepted:job_a"` 并在后台耗时执行；
2. 趁 `job_a` 仍在飞行中，第二笔 `RunNow("job_b")` 撞上配额上限，错误内核稳如泰山，立即返回非致命限流信号打印 `"overloaded:noalloc"`；
3. 紧接着第三笔 `SyncQueue("job_c")` 进入双栈 FIFO 等待队列，等 `job_a` 完工汇报 `Cast::WorkerFinished` 的那一刻被自动唤醒派发，最终顺利拿回 `"done:job_c"`！

```cer
behaviour(gen_server).

struct Waiter {
    caller: gen_server::From<Result<String, atom>>,
    job: String
}

struct State {
    booted: bool,
    limit: u64,
    in_flight: u64,
    waiters: queue::Queue<Waiter>
}

enum Call {
    RunNow(String) -> Result<String, atom>,
    SyncQueue(String) -> Result<String, atom>,
    Stats -> {bool, u64, u64}
}

enum Cast {
    WorkerFinished
}

spawn_pool_worker(pool_pid: Pid, caller: Option<gen_server::From<Result<String, atom>>>, job: String): void ->
    _ = spawn(fn[pool_pid: Pid, caller: Option<gen_server::From<Result<String, atom>>>, job: String]() ->
        timer:sleep(10),
        case caller of
            Some(from_handle) ->
                done_reply: Result<String, atom> = Ok(string:join(["done:", job], "")),
                _ = gen_server:reply_to(from_handle, done_reply);
            None ->
                _ = 0
        end,
        gen_server:cast(pool_pid, Cast::WorkerFinished)
    end).

init(limit: u64): gen_server::Init<State> ->
    q: queue::Queue<Waiter> = queue:new(),
    gen_server:init_continue(
        State { booted: false, limit: limit, in_flight: 0, waiters: q },
        'attach_worker_sup'
    ).

handle_continue(tag: atom, state: State): gen_server::CastResult<State> ->
    case tag of
        'attach_worker_sup' ->
            gen_server:noreply(State {
                booted: true,
                limit: state.limit,
                in_flight: state.in_flight,
                waiters: clone(state.waiters)
            });
        _ ->
            gen_server:noreply(state)
    end.

handle_call(req: Call, from: gen_server::FromAny, state: State): gen_server::CallResult<State> ->
    case req of
        Call::RunNow(job) ->
            if state.in_flight >= state.limit ->
                full_reply: Result<String, atom> = Err('noalloc'),
                gen_server:reply(full_reply, state)
            ; _ ->
                spawn_pool_worker(self(), None, clone(job)),
                ok_reply: Result<String, atom> = Ok(string:join(["accepted:", job], "")),
                gen_server:reply(ok_reply, State {
                    booted: state.booted,
                    limit: state.limit,
                    in_flight: state.in_flight + 1,
                    waiters: clone(state.waiters)
                })
            end;
        Call::SyncQueue(job) ->
            typed_from = gen_server:bind_from(req, from),
            if state.in_flight < state.limit ->
                spawn_pool_worker(self(), Some(typed_from), job),
                gen_server:noreply(State {
                    booted: state.booted,
                    limit: state.limit,
                    in_flight: state.in_flight + 1,
                    waiters: clone(state.waiters)
                })
            ; _ ->
                next_q = queue:push(clone(state.waiters), Waiter { caller: typed_from, job: job }),
                gen_server:noreply(State {
                    booted: state.booted,
                    limit: state.limit,
                    in_flight: state.in_flight,
                    waiters: next_q
                })
            end;
        Call::Stats ->
            gen_server:reply({state.booted, state.in_flight, queue:size(clone(state.waiters))}, state)
    end.

handle_cast(msg: Cast, state: State): gen_server::CastResult<State> ->
    case msg of
        Cast::WorkerFinished ->
            {next_q, maybe_waiter} = queue:pop(clone(state.waiters)),
            case maybe_waiter of
                Some(w) ->
                    spawn_pool_worker(self(), Some(w.caller), w.job),
                    gen_server:noreply(State {
                        booted: state.booted,
                        limit: state.limit,
                        in_flight: state.in_flight,
                        waiters: next_q
                    });
                None ->
                    next_active = if state.in_flight > 0 -> state.in_flight - 1; _ -> 0 end,
                    gen_server:noreply(State {
                        booted: state.booted,
                        limit: state.limit,
                        in_flight: next_active,
                        waiters: next_q
                    })
            end
    end.

handle_info(_info: gen_server::Info, state: State): gen_server::CastResult<State> ->
    gen_server:noreply(state).

main(): String ->
    pool = result:unwrap_or(start_link(1), self()),
    first = case gen_server:call(pool, Call::RunNow("job_a")) of
        Ok(Ok(s)) -> s;
        _ -> "unexpected"
    end,
    io:println(first),
    second = case gen_server:call(pool, Call::RunNow("job_b")) of
        Ok(Err('noalloc')) -> "overloaded:noalloc";
        _ -> "unexpected"
    end,
    io:println(second),
    queued = case gen_server:call(pool, Call::SyncQueue("job_c"), 2000) of
        Ok(Ok(s)) -> s;
        _ -> "timeout"
    end,
    _ = process:exit(pool, 'normal'),
    queued.
```

运行单文件沙箱与完整多模块工程 `ppool-project` 的测试套件：

```bash
cel run docs/tutorial/examples/ch18_onion_and_ppool.cer --no-io --json
cel test docs/tutorial/examples/projects/ppool-project --json
```

实测结果：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "String", "value": "done:job_c" },
  "stdout": "accepted:job_a\noverloaded:noalloc\n"
}
```

## 6. 动手推演挑战：扩容配额与工人中途崩溃时的配额回收漏洞

1. 把 `main()` 第一行 `start_link(1)` 的并发配额上限从 `1` 扩容到 `2`，第二行关于 `"job_b"` 的输出会变成什么？
2. （高阶架构思考题）在当前的 `spawn_pool_worker` 简版实现里，工人在最后一行通过 `gen_server:cast(pool_pid, Cast::WorkerFinished)` 归还配额。万一工人在 `timer:sleep(10)` 之后执行危险用户代码时**异常崩溃了**，还没来得及发 `WorkerFinished`——`in_flight` 配额会发生什么？在工业级 `ppool` 中应该用第 12 章的什么原语堵死这处配额泄漏？

<details>
<summary>核对推导</summary>

1. 配额上限升至 `2` 后，`job_a` 和 `job_b` 都能直接获得执行槽位，第二行不再报 `"overloaded:noalloc"` 而是变为 `"accepted:job_b"`；此时第 3 个进来的 `SyncQueue("job_c")` 恰好撞上满载 `2/2` 进入等待队列，等前两个工人任意一个完成后接棒返回 `"done:job_c"`。
2. **一针见血！** 如果仅靠工人临走主动发 `Cast::WorkerFinished` 归还配额，一旦工人中途崩溃，配额就会永久少 1，崩满 `limit` 次整个进程池就彻底锁死了！工业级根治方案是：**池协调进程用 `spawn_monitor` 派生工人（或 `process:monitor(worker_pid)`），把 `MonitorRef` 记入在飞集合，统一在 `handle_info` 收到 `{'DOWN', mref, worker_pid, reason}` 时回收配额并唤醒下一个 `Waiter`**——无论工人是正常完工退出还是炸成碎片，内核必定 100% 发出 `'DOWN'`，配额永远不可能泄漏！

</details>
