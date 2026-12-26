# 第 20 章 · 谁来监督监督者：故障隔离策略与暴躁乐队排练

> **本章源码**：`docs/tutorial/examples/ch20_band_supervisors.cer`  
> **对标《Erlang 趣学指南》**：第 17 章（17.1–17.4 监督者原理与摇滚乐队 `band_supervisor` 实战）  
> **吸收现役课程**：全面升级原第 07 课 `supervised_worker.cer`

## 1. 故事引入：好脾气乐队领队 vs 摔吉他就让全团重来的暴躁领队

现在，我们已经拥有了扎实干活的工人进程（`GenServer`、`gen_statem`、`pg` 订阅者）。但如果工人在半夜三点因为一条脏数据崩掉了，谁负责把它拉起来？要是拉起来这个负责拉人的管理员自己也崩了，又谁来管管理员？

答案是一棵自顶向下的**监督树（Supervision Tree）**——也是 Erlang/OTP 能够做到“99.9999999%（九个九）电信级可用性”的真正灵魂。

为了让你一辈子忘不掉枯燥的重启策略参数，Fred Hébert 在《Erlang 趣学指南》第 17.3 节设计了一个绝妙的**摇滚乐队排练（`band_supervisor`）**比喻：乐队里有主唱（`singer`）、鼓手（`drummer`）、贝斯手（`bass`）和键盘手。排练到一半，鼓手突然把鼓槌敲断崩掉了（`10 / 0`）：
- **宽容型领队（`OneForOne`）**：只招一个新鼓手顶上，主唱刚才唱到第 2 小节继续往下唱，互不耽误；
- **暴躁连坐型领队（`OneForAll`）**：“一个人弹错，全团统统停下从第 0 小节重新开始！”——把还活着的主唱也当场停掉重启，确保全乐队节拍回到同一起跑线；
- **流水线链式领队（`RestForOne`）**：如果按“主唱 $\rightarrow$ 鼓手 $\rightarrow$ 录音师”顺序启动，后面的人依赖前面人的输出，那么主唱没崩时鼓手崩了，只需重启鼓手和排在鼓手后面的录音师，排在前面的主唱稳坐不动！

## 2. 核心机制循序推导

### 2.1 三大重启策略 × 三种工人生命周期矩阵

使用 `stdlib/std/supervisor.cer` 配置监督器时，你需要做两组正交决策。第一组是**监督器层面的连坐范围（`Strategy`）**，第二组是**每个子进程自己的重启条件（`Restart`）**：

| 子进程规格构造器 | 正常退出（`'normal'` / `'shutdown'`）时 | 异常崩溃（如除零、断言失败）时 | 乐队成员类比与典型工程角色 |
| :--- | :--- | :--- | :--- |
| **`permanent_child(id)`**（永久） | **依然立即重启！** | **立即重启！** | **核心主唱**：只要系统开着就一刻不能缺席的核心调度服务、数据库连接池 |
| **`transient_child(id)`**（瞬态） | **不重启**（功成身退） | **立即重启！** | **救场鼓手**：跑完正常交卷就下班，只有中途演砸了才派替补重来的一次性定时作业 |
| **`temporary_child(id)`**（临时） | **不重启** | **也不重启！** | **凑数贝斯手**：崩了也由客户端自行重连的短生命周期外部 TCP 连接会话 |

### 2.2 熔断阈值 `SupFlags`：为什么“任其崩溃”不会变成“无限重启死循环”？

初学者听完“崩了就自动重启”总会担心地问：“万一磁盘满了或者配置文件写错了，子进程一启动就崩、一崩又在 1 微秒后被重启，岂不是在后台疯狂空转把 CPU 烧成 100%？”

这就是 `supervisor:flags(strategy, max_restarts, max_seconds)` 中后两个参数——**重启强度熔断器（Max Restart Intensity）**——存在的意义！
- 例如 `supervisor:flags(Strategy::OneForOne, 3, 5)` 表示：**在任意连续 `5` 秒（`5000ms`）滑动窗口内，最多允许累计重启 `3` 次**；
- 一旦在 5 秒内发生了**第 `4` 次崩溃**，当前监督器会判定：“这已经不是偶发抖动在当前层级能自愈的问题了！”于是**当前监督器主动终止所有子进程并带着故障自己向上崩溃**，把问题逐级上报给更高一层的父监督器（直至顶层触发节点级告警或主备故障切换）！

### 2.3 逆序优雅停机：`with_shutdown(spec, ms)` vs `brutal_kill()`

启动子进程时按声明列表**从左到右（正序）**依次启动；而调用 `supervisor:stop(Sup)` 停机时，监督器严格按**从右到左（逆序）**依次通知子进程关停：
- `supervisor:with_shutdown(spec, 500)`：先发送礼貌的 `'shutdown'` 信号，给子进程最多 `500` 毫秒把内存快照刷盘或释放句柄；若超时仍未退出，再补发不可拦截的 `'kill'` 强杀；
- `supervisor:with_shutdown(spec, supervisor:brutal_kill())`（即 `0ms`）：不给宽限期，停机瞬间直接 `'kill'` 强杀，适用于毫无持久化负担的纯无状态计算工人。

## 3. 保持冷静（Keep It Cool）：新替补工人的状态从默认值开始——核心账本该放哪？

仔细体会一个极易犯错的架构推论：当 `Musician` 已经演奏了 `2` 个音符，然后突然崩溃被监督器拉起一个**全新替补实例**后，你去查新实例的 `Count()`，拿到的一定是初始默认值 **`0`**！

**监督器只负责复活“执行能力”，绝不负责帮你保留崩溃那一刻子进程肚子里的半截内存！** 如果我们的定时任务调度器把“哪些任务还没跑、已经重试了几次”全部只塞在那个随时会因脏任务崩溃的 `Worker` 进程里，Worker 一重启所有待办任务就灰飞烟灭了！**必须把极简、绝不执行危险动作的“任务账本（Error Kernel）”留在上层管理进程或持久化快照里，只把高危任务派给下层可随时牺牲重启的 `Worker`**——这正是下一章“洋葱理论”的核心！

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **告别神秘的七元组/字典 `ChildSpec` 拼写错误**：Erlang 早期的 `{Id, {M, F, A}, permanent, 500, worker, [M]}` 六元组只要写错一个位置顺序就会在启动时吐出晦涩的 `invalid_child_spec`；Cel 通过链式强类型构造器 `supervisor:with_shutdown(supervisor:permanent_child("singer"), 500)` 与类型化槽引用 `ChildRef<Musician>`，在编译期锁死所有监督参数合法性。

## 5. 完整可运行示例与 CLI 实验

`ch20_band_supervisors.cer` 正面对比了两位性格截然不同的乐队领队：
1. **宽容领队 `CalmBandSup`（`OneForOne`）**：主唱唱了 `2` 句、鼓手敲了 `1` 下，接着鼓手敲断琴弦除零崩溃；监督器原地拉起新鼓手后，主唱的进度依然完好保留在 `2`，新鼓手归零为 `0`（返回 `[2, 0]`）；
2. **暴躁领队 `AngryBandSup`（`OneForAll`）**：同样主唱先唱了 `2` 句、鼓手崩溃；暴躁领队一挥手把无辜的主唱也连坐重启，两人进度双双清零回到 `[0, 0]`！

```cer
actor Musician {
    state { notes_played: u64 = 0 }

    Play(): u64 ->
        state.notes_played += 1,
        state.notes_played.

    Count(): u64 ->
        state.notes_played.

    SnapString(): u64 ->
        state.notes_played / 0.
}

actor CalmBandSup {
    state { members: Vec<ChildRef<Musician>> = vec_new() }

    Rehearse(): Vec<u64> ->
        flags = supervisor:flags(supervisor::Strategy::OneForOne, 3, 5),
        state.members = supervisor:start(CalmBandSup, flags, Musician, [
            supervisor:with_shutdown(supervisor:permanent_child("singer"), 500),
            supervisor:with_shutdown(supervisor:transient_child("drummer"), 500)
        ]),
        singer = child(state.members[0], Musician),
        drummer = child(state.members[1], Musician),
        _ = call(singer, Musician::Play()),
        _ = call(singer, Musician::Play()),
        _ = call(drummer, Musician::Play()),
        mon = monitor(drummer, Musician),
        r = request(drummer, Musician::SnapString()),
        _ = receive(r, Musician::SnapString, 1000),
        _ = down(mon, Musician),
        _ = child_ready(state.members[1], Musician, 2000),
        new_drummer = child(state.members[1], Musician),
        s_after = call(singer, Musician::Count()),
        d_after = call(new_drummer, Musician::Count()),
        _ = supervisor:stop(CalmBandSup),
        [s_after, d_after].
}

actor AngryBandSup {
    state { members: Vec<ChildRef<Musician>> = vec_new() }

    Rehearse(): Vec<u64> ->
        flags = supervisor:flags(supervisor::Strategy::OneForAll, 3, 5),
        state.members = supervisor:start(AngryBandSup, flags, Musician, [
            supervisor:with_shutdown(supervisor:permanent_child("singer"), 500),
            supervisor:with_shutdown(supervisor:permanent_child("drummer"), supervisor:brutal_kill())
        ]),
        singer = child(state.members[0], Musician),
        drummer = child(state.members[1], Musician),
        _ = call(singer, Musician::Play()),
        _ = call(singer, Musician::Play()),
        mon = monitor(drummer, Musician),
        r = request(drummer, Musician::SnapString()),
        _ = receive(r, Musician::SnapString, 1000),
        _ = down(mon, Musician),
        _ = child_ready(state.members[0], Musician, 2000),
        _ = child_ready(state.members[1], Musician, 2000),
        new_singer = child(state.members[0], Musician),
        new_drummer = child(state.members[1], Musician),
        s_after = call(new_singer, Musician::Count()),
        d_after = call(new_drummer, Musician::Count()),
        _ = supervisor:stop(AngryBandSup),
        [s_after, d_after].
}

main(): {Vec<u64>, Vec<u64>} ->
    calm = spawn(CalmBandSup),
    calm_counts = call(calm, CalmBandSup::Rehearse()),
    stop(calm, CalmBandSup),
    angry = spawn(AngryBandSup),
    angry_counts = call(angry, AngryBandSup::Rehearse()),
    stop(angry, AngryBandSup),
    {calm_counts, angry_counts}.
```

运行验证：

```bash
cel check docs/tutorial/examples/ch20_band_supervisors.cer --json
cel run docs/tutorial/examples/ch20_band_supervisors.cer --no-io --json
```

实测结果清晰对比了 `OneForOne` 的 `["2", "0"]` 与 `OneForAll` 的 `["0", "0"]`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "{Vec<u64>, Vec<u64>}",
    "value": [["2", "0"], ["0", "0"]]
  },
  "stdout": ""
}
```

## 6. 动手推演挑战：如果在重启后继续往旧 `drummer` 引用发消息会怎样？

注意 `CalmBandSup::Rehearse` 里有一行关键动作：`new_drummer = child(state.members[1], Musician)`——我们通过监督槽 `state.members[1]` 重新获取了替补鼓手的最新引用。如果你偷懒没调 `child(...)`，直接拿着崩溃前的旧变量 `drummer` 调用 `call(drummer, Musician::Play())`，新替补鼓手会收到这条指令吗？

<details>
<summary>核对推导</summary>

**绝对收不到，而且 `call` 会立即报错失败！** 因为旧 `drummer` 指向的是已死实例的唯一身份标识（`ActorRef` / `Pid`），绝不会被新启动的替补进程复用。监督器的子槽位 `ChildRef<Musician>` 才是跨重启追踪“当前在岗鼓手是谁”的稳定锚点——每次收到故障恢复信号或派发新活时通过 `child(slot, Musician)` 解析当前在岗实例，才能无缝衔接到替补进程。

</details>
