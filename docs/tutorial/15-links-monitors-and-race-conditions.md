# 第 15 章 · 链接、监控器与命名进程的竞态陷阱

> **本章源码**：`docs/tutorial/examples/ch15_links_monitors_and_critic.cer`  
> **对标《Erlang 趣学指南》**：第 12 章（12.1 链接 + 12.2 监控器 + 12.3 命名进程与乐评人竞态修复）

## 1. 故事引入：如果海豚或冰箱在半路暴毙，为什么我还要傻等 1000 毫秒超时？

在上一章末尾的挑战里，我们留了一根刺：当客户端给服务端发去请求后，万一服务端在处理到一半时因为故障当场崩溃了，客户端却对此一无所知，只能干坐着等满 1000 毫秒（甚至 5000 毫秒）超时才能报错返回。在高并发网关里，这种“对着尸体傻等超时”的行为会在瞬间积压成千上万个挂起请求！

更深一层的问题是：如果五个协同工作的进程组成了一条流水线，其中一个崩溃了，其余四个要么应该**跟它同生共死一起干净重启**，要么应该由一个管理员进程**立刻收到讣告并拉起替补**。

这就是并发容错最核心的两件法宝：**双向生死锁链 `link`** 与 **单向观察探针 `monitor`**。而在本章高潮部分，我们还将亲手抓获并发系统里最著名的一只幽灵——**命名进程（`register`/`whereis`）在崩溃重启缝隙间的竞态条件（Race Condition）**！

## 2. 核心机制循序推导

### 2.1 双向链接 `spawn_link`、`trap_exit` 与终极强杀 `'kill' -> 'killed'`

当你用 `link(pid)` 把两个进程绑在一起时，一条双向命运锁链就建立了：只要其中任何一方非正常退出（原因不是 `'normal'`），退出信号就会顺着锁链传给另一方，默认把另一方也一并带走。

但千万别分开写 `pid = spawn(...)` 再写 `process:link(pid)`！因为万一子进程在你调用 `link` 之前的那几微秒就已经崩了，你就会连上空气或漏掉故障。**永远优先使用原子化的 `spawn_link(...)`！**

如果父进程是负责重启工人的“包工头（监督者前身）”，它肯定不能跟着工人一起殉葬。这时只需调用 `process:trap_exit(true)` 开启异常退出捕获——从此以后，相连进程发来的崩溃信号不再杀死自己，而是自动转化为一条普通的三元组信件躺进自己的信箱：**`{'EXIT', dead_pid, reason}`**！

但这里藏着一个精妙绝伦的安全设计：万一有个流氓子进程自己也调了 `trap_exit(true)`，并且陷入死循环把所有发给它的退出信号都当普通信件扔进垃圾桶拒不退出，监督者该怎么处决它？答案是发送**不可被捕获的终极信号 `'kill'`**（`process:exit(stubborn, 'kill')`）：

| 发送的退出原因 | 目标未开启 `trap_exit` | 目标开启了 `trap_exit(true)` |
| :--- | :--- | :--- |
| `'normal'` | 无事发生（忽略；除非自杀） | 投递信件 `{'EXIT', pid, 'normal'}` |
| `'custom_boom'` / `'shutdown'` | 目标进程以相同原因立即终止并继续传播 | 被拦截！投递信件 `{'EXIT', pid, reason}` |
| **`'kill'`（终极强杀）** | 目标立即终止，**向邻居降级传播 `'killed'`** | **无法拦截！目标立即被强杀，向邻居降级传播 `'killed'`** |

为什么要把 `'kill'` 走过一跳之后自动改写降级为 `'killed'`？试想一下：如果 `'kill'` 不降级、一路保持不可捕获属性顺着链接网扩散，你强杀一个顽固子进程就会把它的监督者、爷监督者乃至整个节点全部无差别屠城！**一步降级为 `'killed'`** 既保证目标必死无疑，又让它的父监督者能安全地用 `{'EXIT', ^stubborn, 'killed'}` 接住讣告。

> **联动第 07 章的双语义辨析（单参 `exit_self('kill')` vs 双参 `exit(pid, 'kill')`）**：  
> - 单参 `process:exit_self('kill')` 只是在进程**内部**抛出一条本地 `'exit':'kill'` 异常——它**可以被同一个进程里的 `try ... catch 'exit':'kill'` 拦截**，并且沿途所有 `after` 与 `defer` 清理块都会按 LIFO 正常运行；  
> - 双参 `process:exit(target, 'kill')`（哪怕写 `process:exit(self(), 'kill')`）走的则是**外部强杀信号通道**——它**既不能被 `trap_exit(true)` 拦截，也不能被进程内的任何 `try ... catch`、`after` 或 `defer` 拦截**，会在几微秒的抢占安全点内直接终结进程并由运行时内核自动关闭其持有的受管套接字/文件句柄！

### 2.2 单向可堆叠监控器：`monitor`、`spawn_monitor` 与 `demonitor(mref, true)`

链接是**双向且不可堆叠**的（A 和 B 之间只有一条 link，谁崩都影响对方），适合组织严密的监督树父子关系；但在**客户端调服务端**的临时请求场景里，客户端只想“万一服务端崩了立刻通知我，别把我也拉下水”，服务端更不想知道客户端死活。

这时就轮到**单向、带独立引用句柄 `MonitorRef` 的监控器**登场了：

```cer
mref = process:monitor(critic),
// 若目标在监控前就已死掉，运行时同样会立刻投递一条 'DOWN' 消息，绝无漏报！
// 用完后撤销监控，并传入 flush = true 顺手把信箱里可能刚到但未读的残留 'DOWN' 排空：
_ = process:demonitor(mref, true)
```

只要被监控的 `critic` 进程在请求半路崩溃，客户端的 `receive` 会在微秒级内收到 `{'DOWN', ^mref, ^critic, reason}`，瞬间返回错误，根本不用傻等超时！

### 2.3 经典排障高潮：乐评人 `critic` 命名进程的四大竞态陷阱

给一个常驻服务贴个全局原子名字（`process:register('critic', pid)`），让所有人通过 `process:whereis('critic')` 查找发信，听起来很省事对不对？Fred Hébert 在原书第 12.3 节带着读者一路踩了四个连环大坑：

1. **坑一**：`whereis('critic')` 返回 `None`（监督者正在重启新乐评人，名字还没注册上）；
2. **坑二**：你刚查到 `Some(pid)`，还没来得及执行 `pid ! msg`，旧乐评人崩了，消息石沉大海，你卡死在 `receive`；
3. **坑三（最阴险的串包故障）**：你刚发完请求，旧乐评人崩了，监督者瞬间把**新乐评人**注册到了同一个 `'critic'` 名字上，或者你之前超时的旧请求回信突然姗姗来迟——如果你在 `receive` 里写的是 `{^critic_pid, review}`，新旧实例切换或并发请求交错立刻导致串包或死等！
4. **根治方案（也就是下一章和第 17 章 `GenServer::call` 的标准心脏）**：
   - 先对目标 `Pid` 挂上单向临时监控 `mref = process:monitor(critic)`（即便目标此刻已死，也会保底收到 `'DOWN'`）；
   - 生成唯一请求身份证 `req_ref = process:make_ref()` 随请求发出；
   - 在 `receive` 中只认 `{^req_ref, review}` 或 `{'DOWN', ^mref, ^critic, _}`；
   - 拿到结果后立即 `process:demonitor(mref, true)` 同步排空拆监控！

这一套四步组合拳，在单机并发下做到了**零锁、零竞态、零残留消息、对端秒崩秒感知**！

## 3. 保持冷静（Keep It Cool）：别滥用全局注册名 `register`

既然 `process:register('name', pid)` 这么方便，为什么不给系统里的每个进程都起个名字？
1. **全局单点表争用与命名冲突**：注册表是全节点唯一的扁平原子映射表，动态会话如果都去抢名字不仅拖慢创建速度，还会让并行跑单元测试时因为争抢同一个全局名字互相炸毁（第 25 章重点避坑！）；
2. **只给长生命周期的单例基础设施或顶层入口起名字**，普通会话和动态任务工人一律直接传递强类型 `Pid`（或交给第 19 章的 `pg` 进程组与第 26 章的 `ETS` 并发索引表管理）。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **`whereis` 返回 `Option<Pid>` 而非裸 `'undefined'` 原子**：Erlang 中 `whereis(critic) ! Msg` 在目标未注册时会对 `'undefined'` 抛 `badarg` 异常；Cel 的 `process:whereis('critic')` 返回 `Option<Pid>`，编译期强迫你显式处理服务暂未就绪的 `None` 分支。
- **内置 `demonitor(mref, true)` 同步排空**：直接对应 Erlang 的 `erlang:demonitor(Ref, [flush])`，彻底防止未消费的 `'DOWN'` 留在调用方邮箱里造成内存泄漏。

## 5. 完整可运行示例与 CLI 实验

`ch15_links_monitors_and_critic.cer` 依次实战检验了两大核心机制：① 子进程开启 `trap_exit(true)` 负隅顽抗时，父进程发出 `'kill'` 强杀信号并收到一步降级后的 `{'EXIT', ^stubborn, 'killed'}`；② 用 `Ref + monitor + demonitor(..., true)` 武装的 `judge_album` 函数，先面对一个已崩溃的乐评人瞬间返回 `"critic crashed mid-review"`（零超时傻等！），再从健康乐评人处拿到 Johnny Crash 专辑的好评：

```cer
as_ref(r: Ref): Ref -> r.

critic_loop(): void ->
    receive
        {from, req_ref, artist, album} ->
            verdict = if
                string:eq(clone(artist), "Rage Against the Turing Machine") -> "Unit Testify!";
                string:eq(artist, "Johnny Crash") andalso string:eq(album, "The Token Ring of Fire") -> "Simply incredible.";
                _ -> "They are terrible!"
            end,
            from ! {as_ref(req_ref), verdict},
            critic_loop();
        'shutdown' ->
            true
    end.

judge_album(critic: Pid, artist: String, album: String): String ->
    mref = process:monitor(critic),
    req_ref = process:make_ref(),
    critic ! {self(), req_ref, artist, album},
    ans = receive
        {^req_ref, review} -> string:trim(review);
        {'DOWN', ^mref, ^critic, _} -> "critic crashed mid-review"
    after 1000 ->
        "review timeout"
    end,
    _ = process:demonitor(mref, true),
    ans.

main(): String ->
    old_trap = trap_exit(true),
    me = self(),
    stubborn = spawn_link(fn[me: Pid]() ->
        _ = trap_exit(true),
        me ! {'ready', self()},
        receive 'never' -> true end
    end),
    _ = receive {'ready', ^stubborn} -> true after 1000 -> false end,
    _ = process:exit(stubborn, 'kill'),
    kill_downgraded = receive
        {'EXIT', ^stubborn, 'killed'} -> true
    after 1000 ->
        false
    end,
    io:println(if kill_downgraded -> "killed-downgrade-ok"; _ -> "unexpected" end),
    dead_critic = spawn(fn() -> process:exit_self('stage_collapse') end),
    timer:sleep(5),
    io:println(judge_album(dead_critic, "Johnny Crash", "The Token Ring of Fire")),
    live_critic = spawn_link(fn() -> critic_loop() end),
    review = judge_album(live_critic, "Johnny Crash", "The Token Ring of Fire"),
    live_critic ! 'shutdown',
    _ = receive {'EXIT', ^live_critic, 'normal'} -> true after 1000 -> false end,
    _ = trap_exit(old_trap),
    review.
```

运行验证：

```bash
cel check docs/tutorial/examples/ch15_links_monitors_and_critic.cer --json
cel run docs/tutorial/examples/ch15_links_monitors_and_critic.cer --no-io --json
```

实测结果（耗时仅毫微秒级，对已死进程调用完全没有触发 1000ms 超时等待！）：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "String", "value": "Simply incredible." },
  "stdout": "killed-downgrade-ok\ncritic crashed mid-review\n"
}
```

## 6. 动手推演挑战：把 `'kill'` 换成普通退出原因 `'please_stop'` 会怎样？

观察 `main()` 里处决 `stubborn` 子进程的那一行：`process:exit(stubborn, 'kill')`。由于 `stubborn` 内部也调用了 `trap_exit(true)`，但它的 `receive` 只匹配 `'never'`——如果你把 `'kill'` 改成 `'please_stop'`，随后的 `kill_downgraded` 等待 `{'EXIT', ...}` 会发生什么？

<details>
<summary>核对推导</summary>

`stubborn` **根本不会退出**！因为 `'please_stop'` 是普通退出信号，被开启了 `trap_exit(true)` 的 `stubborn` 自动拦截转化成了它自己信箱里的一条 `{'EXIT', parent_pid, 'please_stop'}` 消息；而 `stubborn` 只收 `'never'`，继续死睡不退。于是父进程在等待 1000 毫秒超时后 `kill_downgraded` 变为 `false`，第一行打印变成 `"unexpected"`。这正是运行时必须保留 `'kill'` 作为唯一不可捕获处决信号的原因！

</details>
