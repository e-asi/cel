# 第 19 章 · 事件解耦与广播：冰壶记分牌、`pg` 进程组与结构化 `logger`

> **本章源码**：`docs/tutorial/examples/ch19_event_pg_and_logger.cer`  
> **对标《Erlang 趣学指南》**：第 16 章（16.1–16.3 事件处理器与冬奥冰壶记分牌）

## 1. 故事引入：冬奥会冰壶场馆记分牌，为什么不能让一个慢记者拖垮全场大屏幕？

《Erlang 趣学指南》第 16 章讲了一个生动的冬奥会故事：冰壶比赛正在激烈进行，裁判每敲定一局比分，至少有两拨完全不同的消费者需要立刻收到通知：
1. **场馆大屏幕硬件控制器（`arena_board`）**：必须在几毫秒内刷新场内电子牌；
2. **现场各家媒体的实时订阅流（`press_feed`）**：记者随时可能连进来订阅，也可能因为手机断网随时掉线。

在早期 Erlang/OTP 中，人们用 `gen_event`（把所有事件回调模块塞进**同一个事件管理器单进程**里依次串行调用）来实现这套广播。结果连原书作者 Fred Hébert 都在第 16 章的“保持冷静”框里直言不讳地批评了 `gen_event` 的两大硬伤：
- **单进程串行木桶效应**：只要某家媒体的回调处理器在里面做了一次慢磁盘或慢网络写入，同一个 `gen_event` 进程里的场馆大屏幕和其他所有媒体就得全部停下来干等，高吞吐下信箱迅速爆仓！
- **缺乏原生监督树隔离**：因为回调不是独立进程，一旦某个处理器阻塞或需要独立监督重启，就得绕一大圈写蹩脚的 `add_sup_handler` 守护桥。

因此，在现代 Erlang/OTP（OTP 23+）以及 Cel 的标准架构中，事件解耦与日志已经彻底进化为两套各司其职的现代武器：**基于 `pg`（Process Groups）的多进程独立信箱广播** + **基于 `logger` 与 `persistent_term` 的零锁分级结构化日志**！

## 2. 核心机制循序推导

### 2.1 `pg` 进程组：发布者不认识订阅者，慢消费者绝不拖累快消费者

使用 `stdlib/std/pg.cer`，任何需要接收赛事动态的独立 C1M 进程都可以随时加入或离开某个命名作用域下的主题组：

```cer
_ = pg:join('curling_bus', "rink_1", board)?,
_ = pg:join('curling_bus', "rink_1", feed)?,
```

当裁判宣布 A 队得 2 分时，发布者只需两行代码完成扇出广播：

```cer
members = pg:get_local_pids(scope, group)?,
for pid in &members {
    pid ! {'add_points', team, pts}
}
```

看看这套架构为什么全面碾压古典 `gen_event`：
1. **故障与延迟完全隔离**：`board` 和 `feed` 拥有各自独立的信箱与 `4000 Reductions` 调度配额。就算 `feed` 卡死了，`board` 依然在微秒级刷新大屏幕；
2. **崩溃自动退群（Auto-Cleanup on Exit）**：`pg` 底层自动监控所有组员生命周期！一旦某家媒体的 `feed` 进程因为网络断开异常退出（`process:exit(feed, 'network_drop')`），**无需编写一行手工退订代码，`pg` 会自动将死掉的 `Pid` 从 `"rink_1"` 成员表中摘除**，下一次广播的扇出人数自动从 `2` 降为 `1`！

### 2.2 `persistent_term` + `logger`：零锁全局日志阈值与结构化键值输出

传统日志框架最头疼的是：“平时线上开 `warning` 级别省开销，半夜出故障时想动态切到 `debug` 级别抓现场，怎么做到几百万个进程读全局日志级别时**零锁争用、零消息往返**？”

答案是 `stdlib/std/persistent_term.cer`——专为**“极少更新、全节点百万并发高频读取”**设计的全局常量存储区，搭配 `stdlib/std/logger.cer` 的分级门禁与结构化格式器（支持 `format_kv` 键值对与 `format_json` 标准 JSON 行 + W3C `traceparent` 链路追踪头）：

```cer
_ = persistent_term:put(<<"curling.log_level">>, <<"info">>)?,
cfg_level = string:from_binary(persistent_term:get(<<"curling.log_level">>, <<"warning">>)?)?,
min_lvl = logger:parse_level(cfg_level),
if logger:should_log(min_lvl, logger:level_info()) ->
    line = logger:format_kv(logger:level_info(), "curling", "end_scored", [{"rink", "1"}]),
    io:println(line)
end
```

## 3. 保持冷静（Keep It Cool）：别把 `persistent_term` 当成高频改写的 `ETS` 表！

既然 `persistent_term:get` 读取这么快，能不能把每秒都在跳动的冰壶实时比分也往 `persistent_term:put` 里塞？**绝对不行！**

`persistent_term` 的读路径之所以能做到零锁免拷贝，代价是**每次 `put` 更新或 `erase` 删除已有键时，运行时都需要做一次重量级的全局安全发布同步**。记住黄金分界线：
- **启动后几乎不变的全局配置、路由规则表、动态日志级别开关** $\rightarrow$ 用 `persistent_term`；
- **每秒成百上千次更新的实时比分、会话计数、动态缓存** $\rightarrow$ 用独立进程状态或第 26 章的 `ets` 并发共享表！

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **用 `pg` + `logger` 一步到位取代过时的 `gen_event` / `error_logger`**：Erlang 自己在 OTP 21 废弃了基于 `gen_event` 的旧 `error_logger`（因为在故障风暴下它的单个邮箱会积压数百万条崩溃日志直接把整个 BEAM 节点拖进 OOM 死亡螺旋！），改用带负载保护的 `logger`，并在 OTP 23 用简洁的 `pg` 取代了 `pg2`。Cel 直接将这套经生产血泪验证的现代范式定为唯一标准。

## 5. 完整可运行示例与 CLI 实验

`ch19_event_pg_and_logger.cer` 搭建了冬奥冰壶 1 号赛道的实时播报总线：先将场馆大屏幕 `board` 与媒体流 `feed` 加入 `'curling_bus'` 的 `"rink_1"` 进程组，第一轮广播扇出给 `2` 位观众；随后模拟媒体流 `feed` 断网崩溃，验证第二轮广播自动收敛为 `1` 位健康观众且场馆大屏幕丝毫不受牵连，同时输出受 `persistent_term` 门控的结构化日志并收回全场总比分 `{2, 1}`：

```cer
scoreboard_subscriber(report_to: Pid, tag: String): void ->
    score_a: u64 = 0,
    score_b: u64 = 0,
    running = true,
    while running {
        receive
            {'add_points', 'team_a', pts} ->
                score_a += pts;
            {'add_points', 'team_b', pts} ->
                score_b += pts;
            'final_whistle' ->
                report_to ! {'summary', clone(tag), score_a, score_b},
                running = false
        end
    }.

broadcast_curling(scope: atom, group: String, team: atom, pts: u64): Result<u64, String> ->
    members = pg:get_local_pids(scope, group)?,
    for pid in &members {
        pid ! {'add_points', team, pts}
    },
    Ok(len(members)).

main(): Result<{u64, u64}, String> ->
    _ = persistent_term:put(<<"curling.log_level">>, <<"info">>)?,
    cfg_level = string:from_binary(persistent_term:get(<<"curling.log_level">>, <<"warning">>)?)?,
    min_lvl = logger:parse_level(cfg_level),
    me = self(),
    board = spawn(fn[me: Pid]() -> scoreboard_subscriber(me, "arena_board") end),
    feed = spawn(fn[me: Pid]() -> scoreboard_subscriber(me, "press_feed") end),
    _ = pg:join('curling_bus', "rink_1", board)?,
    _ = pg:join('curling_bus', "rink_1", feed)?,
    fanout1 = broadcast_curling('curling_bus', "rink_1", 'team_a', 2)?,
    io:println_u64(fanout1),
    feed_mon = process:monitor(feed),
    _ = process:exit(feed, 'network_drop'),
    _ = receive {'DOWN', ^feed_mon, ^feed, _} -> true after 1000 -> false end,
    fanout2 = broadcast_curling('curling_bus', "rink_1", 'team_b', 1)?,
    io:println_u64(fanout2),
    if logger:should_log(min_lvl, logger:level_info()) ->
        line = logger:format_kv(logger:level_info(), "curling", "end_scored", [{"rink", "1"}]),
        io:println(line)
    end,
    board ! 'final_whistle',
    final_score = receive
        {'summary', "arena_board", a, b} -> {a, b}
    after 1000 ->
        {0, 0}
    end,
    _ = persistent_term:erase(<<"curling.log_level">>),
    Ok(final_score).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch19_event_pg_and_logger.cer --json
cel run docs/tutorial/examples/ch19_event_pg_and_logger.cer --no-io --json
```

实测输出：两次扇出人数精确从 `2` 自动降至 `1`，打印结构化日志 `[INFO] [curling] end_scored rink=1`，并返回场馆大屏幕记下的最终比分 `Ok(["2", "1"])`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<{u64, u64},String>",
    "value": { "variant": "Ok", "value": ["2", "1"] }
  },
  "stdout": "2\n1\n[INFO] [curling] end_scored rink=1\n"
}
```

## 6. 动手推演挑战：动态调高日志阈值与同一进程重复进组

1. 把开头 `persistent_term:put(<<"curling.log_level">>, <<"info">>)` 里的 `"info"` 改成 `"warning"`，标准输出会发生什么变化？
2. 如果某个订阅进程手滑对同一个组连续调了两次 `pg:join('curling_bus', "rink_1", board)`，广播时它会收到一条还是两条加分消息？

<details>
<summary>核对推导</summary>

1. 阈值调高至 `"warning"`（级别 `40`）后，`logger:should_log(40, 20)` 返回 `false`，第三行 `[INFO] ...` 日志不再打印，`stdout` 只输出 `"2\n1\n"`，比分返回值不受影响。
2. **会收到两条加分消息！** 与 Erlang 标准 `pg` 契约一致，`pg` 允许同一个 `Pid` 多次加入同一个组（每次 `join` 增加一次成员计数，对应相同次数的 `leave`），因此 `get_local_pids` 会返回包含两个 `board` 的列表。若业务要求幂等单次订阅，应在订阅进程启动初始化时只调用一次 `pg:join`。

</details>
