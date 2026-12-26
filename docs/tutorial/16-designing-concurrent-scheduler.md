# 第 16 章 · 手搓第一个并发应用：定时提醒与任务调度器初版

> **本章源码**：`docs/tutorial/examples/ch16_concurrent_scheduler_v1.cer`  
> **对标《Erlang 趣学指南》**：第 13 章（13.1–13.8 设计并发应用程序 `evserv`）  
> **吸收现役课程**：原第 04 课 `task_scheduler.cer` + 原第 05 课 `alarm.cer`  
> **主线项目第一次大集结**：用纯 C1M 进程与单调时间轮，从零跑通完整的“订阅 — 定时登记 — 幂等取消 — 到点推送 — 优雅停机”闭环！

## 1. 故事引入：别急着敲代码，先把黑屋子之间的信封画在白板上！

学完了 `spawn`、`!`、`receive`、`Ref` 和 `link`/`monitor`，我们已经拥有了徒手搭建任何并发系统的全部原子积木。在《Erlang 趣学指南》第 13 章（第二卷收官实战），作者准备写一个待办事件到期提醒服务器 `evserv`——而这恰恰就是我们贯穿全书的**定时任务调度器（Task Scheduler）**的第一代并发原型！

动手写并发应用前，新手和老手的分水岭在于第一步做什么：新手上来就开始写循环；老手则先合上键盘，**把系统里有哪些进程角色、它们之间往返的每一封信长什么样，先画成不可含糊的协议契约**。

## 2. 核心机制循序推导

### 2.1 冻结三方消息协议：客户端、调度器核心与运行时时间轮

我们的初版并发任务调度器围绕三个角色协作：

```text
  [客户端 Client Pid]                          [调度器进程 Scheduler Pid]
          │  1. {From, Ref, 'subscribe', Client}           │
          │ ─────────────────────────────────────────────> │ (记录订阅者)
          │  2. {Ref, 'subscribed'}                        │
          │ <───────────────────────────────────────────── │
          │  3. {From, Ref, 'schedule', Id, DelayMs}       │
          │ ─────────────────────────────────────────────> │ ──> timer:send_after(DelayMs,
          │  4. {Ref, 'scheduled'}                         │        Self, {'fire', Id})
          │ <───────────────────────────────────────────── │          │
          │  5. {From, Ref, 'cancel', Id}                  │          │ (或 timer:cancel(TRef))
          │ ─────────────────────────────────────────────> │          │
          │              ... 时间流逝到期 ...               │ <────────┘ 投递 {'fire', Id}
          │  6. {'task_due', Id}                           │
          │ <───────────────────────────────────────────── │ (从定时器表移除并推送通知)
```

把每条同步请求都带上 `{from, req_ref, ...}`，让客户端辅助函数 `rpc_schedule` 与 `rpc_cancel` 只匹配 `{^r, ...}`——我们在第 14 章学到的防串包封装立刻派上了用场。

### 2.2 接入单调时间轮：`timer:send_after` 与幂等 `timer:cancel`

在原书第 13.3 节中，Fred Hébert 不得不专门写了一个复杂的分段倒计时循环 `loop([49*24*60*60 | Next])`——因为早期 32 位 BEAM 虚拟机的 `receive ... after` 最大只能睡约 49.7 天（$2^{32} - 1$ 毫秒），超过 50 天的提醒会直接炸掉！

在 Cel 的 C1M 运行时中，业务定时器由独立的 **64 位毫秒单调分层时间轮（`biz_wheel`）** 驱动：
1. 调用 `tref = timer:send_after(wait_ms, self(), {'fire', uid})` 不会阻塞当前调度器进程一微秒，它只是在时间轮上挂一个紧凑的 96B 定时槽，并立即返回句柄 `TimerRef`；
2. 调度器在状态表 `timers: Map<u64, TimerRef>` 中记住 `任务 ID -> TimerRef` 的映射，继续顺畅处理后续上万条并发登记与取消请求；
3. 当客户端在任务触发前调用取消时，`maps:remove(timers, uid)` 取出 `tref` 并调用 `timer:cancel(tref)`：
   - **首次取消**尚未触发的定时器：时间轮 $O(1)$ 摘除该槽并返回 `true`；
   - **重复取消**同一编号（或该定时器刚刚已到期触发）：干净返回 `false`，具备天然的幂等安全性！

### 2.3 手写纯进程调度器暴露出的“六宗样板之痛”（为什么我们需要 OTP？）

把下面第 5 节的 80 行纯进程调度器写完跑通后，你会很有成就感，但同时也会敏锐地察觉到六个每次写新服务都要重复造轮子的痛点：

1. **到处手抄 `make_ref()` 与 `{^r, ...}` 同步 RPC 样板**；
2. **漏挂临时 `monitor`**：万一调度器在 `rpc_schedule` 等待期间崩了，客户端还得干等 1000 毫秒超时；
3. **订阅者崩溃清理遗漏**：如果订阅客户端中途退出了，调度器要是忘了 `monitor` 客户端并在收到 `'DOWN'` 时清空 `subscriber`，就会一直往死信箱发通知；
4. **重启策略手写简陋**：原书第 13.7 节写了一个 6 行的 `restarter` 进程抓 `{'EXIT', Pid, normal}` 之外的崩溃重启服务，但如果服务因为配置写错陷入“启动即崩、一秒无限重启十万次”的死循环，手写 `restarter` 会直接把整台机器 CPU 烧满；
5. **优雅停机与孤儿清理缺乏标准生命周期钩子**；
6. **在线热升级状态转换无统一冻结协议**。

别急——所有这六处痛点，正是前辈工程师从成百上千个电信核心网项目里提炼出**第三卷 OTP（Open Telecom Platform）标准行为模式**的全部原因！先亲手痛过这一回，下一章你看到 `behaviour(gen_server).` 时就会由衷感叹它的精炼。

## 3. 保持冷静（Keep It Cool）：取消定时器的“在途消息幻影（Ghost Message）”

并发时间轮里有一个连资深工程师都偶尔踩中的物理竞态：假设任务 1 定在 20 毫秒后触发，而在第 20.001 毫秒——**时间轮刚刚把 `{'fire', 1}` 塞进调度器信箱、但调度器还没排到处理这条消息的那一瞬间**——客户端发来了 `cancel(1)`！

此时 `timer:cancel(tref)` 会诚实地返回 `false`（因为定时器已经触发离开时间轮了），但那条 `{'fire', 1}` 已经在信箱排队路上！在我们的实现中，`cancel` 分支已经从 `timers` 字典里删掉了 `uid`；如果你希望即使定时消息已在信箱途中也绝不外推通知，只需在 `{'fire', id}` 分支里判断 **`maps:remove(timers, uid)` 是否真的为 `Some(_)`**——若已被提前删掉（返回 `None`），直接丢弃这条在途幻影消息即可！

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **无需为每个待办任务派生一个空睡子进程**：原书 `evserv` 为了绕过 `after` 限制，每登记一个事件都要 `spawn_link` 一个专门在 `receive after` 里睡觉的子进程 `event`；而在 Cel 中，单进程直接配合运行时 `timer:send_after` 时间轮即可管理成千上万个独立 `TimerRef`，内存与调度开销更低，当然你也可以像第 21 章那样按需为重耗时任务执行单独派生工作进程。

## 5. 完整可运行示例与 CLI 实验

`ch16_concurrent_scheduler_v1.cer` 构建了完整的初版纯 C1M 进程调度器：客户端先订阅通知，连续登记 20 毫秒后触发的任务 `1` 和 60 秒后触发的任务 `2`，对任务 `2` 连续执行两次取消（验证首次成功、二次幂等返回 `false`），等待任务 `1` 准时到点投递 `{'task_due', 1}`，最后发送 `'shutdown'` 握手优雅停机：

```cer
as_ref(r: Ref): Ref -> r.
as_pid(p: Pid): Pid -> p.
as_u64(n: u64): u64 -> n.

scheduler_loop(timers: Map<u64, TimerRef>, subscriber: Option<Pid>): void ->
    receive
        {from, req_ref, 'subscribe', client} ->
            from ! {as_ref(req_ref), 'subscribed'},
            scheduler_loop(timers, Some(as_pid(client)));
        {from, req_ref, 'schedule', id, delay_ms} ->
            uid = as_u64(id),
            wait = as_u64(delay_ms),
            tref = timer:send_after(wait, self(), {'fire', uid}),
            maps:put(timers, uid, tref),
            from ! {as_ref(req_ref), 'scheduled'},
            scheduler_loop(timers, subscriber);
        {from, req_ref, 'cancel', id} ->
            uid = as_u64(id),
            cancelled = case maps:remove(timers, uid) of
                Some(tref) -> timer:cancel(tref);
                None -> false
            end,
            from ! {as_ref(req_ref), if cancelled -> 'cancelled_yes'; _ -> 'cancelled_no' end},
            scheduler_loop(timers, subscriber);
        {'fire', id} ->
            uid = as_u64(id),
            _ = maps:remove(timers, uid),
            case clone(subscriber) of
                Some(client) -> client ! {'task_due', uid};
                None -> true
            end,
            scheduler_loop(timers, subscriber);
        {from, req_ref, 'shutdown'} ->
            from ! {as_ref(req_ref), 'stopped'}
    end.

rpc_schedule(srv: Pid, id: u64, delay_ms: u64): bool ->
    r = process:make_ref(),
    srv ! {self(), r, 'schedule', id, delay_ms},
    receive {^r, 'scheduled'} -> true after 1000 -> false end.

rpc_cancel(srv: Pid, id: u64): bool ->
    r = process:make_ref(),
    srv ! {self(), r, 'cancel', id},
    receive
        {^r, 'cancelled_yes'} -> true;
        {^r, 'cancelled_no'} -> false
    after 1000 ->
        false
    end.

main(): Result<Vec<u64>, String> ->
    srv = spawn_link(fn() ->
        empty: Map<u64, TimerRef> = maps:new(),
        scheduler_loop(empty, None)
    end),
    sub_ref = process:make_ref(),
    srv ! {self(), sub_ref, 'subscribe', self()},
    _ = receive {^sub_ref, 'subscribed'} -> true after 1000 -> false end,
    assert(rpc_schedule(srv, 1, 20)),
    assert(rpc_schedule(srv, 2, 60000)),
    first_cancel = rpc_cancel(srv, 2),
    second_cancel = rpc_cancel(srv, 2),
    io:println(if first_cancel andalso not second_cancel -> "cancel-once-ok"; _ -> "cancel-bug" end),
    fired: Vec<u64> = vec:new(),
    got_one = receive
        {'task_due', task_id} ->
            vec:push(fired, as_u64(task_id)),
            true
    after 2000 ->
        false
    end,
    stop_ref = process:make_ref(),
    srv ! {self(), stop_ref, 'shutdown'},
    _ = receive {^stop_ref, 'stopped'} -> true after 1000 -> false end,
    if got_one -> Ok(fired); _ -> Err("timer did not fire") end.
```

运行验证：

```bash
cel check docs/tutorial/examples/ch16_concurrent_scheduler_v1.cer --json
cel run docs/tutorial/examples/ch16_concurrent_scheduler_v1.cer --no-io --json
```

实测结果：打印 `"cancel-once-ok"`，任务 `2` 被干净拦截，仅任务 `1` 准时触发并返回 `Ok(["1"])`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<Vec<u64>,String>",
    "value": { "variant": "Ok", "value": ["1"] }
  },
  "stdout": "cancel-once-ok\n"
}
```

## 6. 动手推演挑战：用新定时器覆盖旧同名任务会漏取消吗？

仔细阅读 `scheduler_loop` 中 `'schedule'` 分支的一行代码：`maps:put(timers, uid, tref)`。如果客户端连续调用两次 `rpc_schedule(srv, 1, 20)` 和 `rpc_schedule(srv, 1, 40)`（同一个任务编号 `1` 登记了两次），随后立即调用一次 `rpc_cancel(srv, 1)`——客户端最终还会收到 `{'task_due', 1}` 吗？如果会，应该怎么补齐这处边界漏洞？

<details>
<summary>核对推导</summary>

**仍然会收到一次 `{'task_due', 1}`！** 因为第二次 `maps:put(timers, 1, tref2)` 直接在字典里覆盖掉了第一次的 `tref1`，而没有先对被覆盖的旧 `tref1` 调用 `timer:cancel(tref1)`！于是随后的 `rpc_cancel(srv, 1)` 只取消了较晚的 `tref2`，较早的 `tref1` 依然在时间轮里存活并在 20 毫秒后触发。修复方法非常简单：在 `maps:put` 之前先 `case maps:remove(timers, uid) of Some(old) -> _ = timer:cancel(old); None -> false end`（或者像原第 05 课 `alarm.cer` 那样每次投递返回独立的定时器句柄由调用方按次取消）。

</details>
