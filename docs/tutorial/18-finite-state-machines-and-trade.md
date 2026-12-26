# 第 18 章 · 驯服有限状态机：`gen_statem` 与双人交易异步协议

> **本章源码**：`docs/tutorial/examples/ch18_statem_and_trade.cer`  
> **对标《Erlang 趣学指南》**：第 15 章（15.1–15.6 有限状态机、汪星人与双人玩家交易系统 `trade_fsm`）

## 1. 故事引入：当同一条消息在不同阶段有完全不同的含义，而且对面是个不按套路出牌的对等节点！

在上一章的 `GenServer` 里，服务基本处于单一稳态：不管什么时候收到 `Schedule` 都照单全收。但现实世界里充满了**行为完全取决于当前所处阶段（Phase）**的实体：
- 原书开篇的小狗：坐着（`Sitting`）时看到松鼠会狂吠（`Barking`），狂吠时被主人摸头会摇尾巴（`Wagging`），坐着无聊超时自己又会趴下；
- 门禁密码锁、TCP 三次握手协议栈、订单支付状态流转；
- 以及原书第 15.5 节最烧脑也最经典的并发协议案例——**网游双人玩家点对点物品交易状态机 `trade_fsm`**！

为什么双人交易不能简单地让玩家 A 的进程调 `gen_server:call(player_b, ...)`、玩家 B 的进程也调 `gen_server:call(player_a, ...)`？**因为一旦两个人同时向对方发起同步交易请求，两边都停在原地等对方回信，当场双双死锁！**

可是如果改成全异步发消息，新的噩梦立刻接踵而至：
1. **消息乱序早到**：玩家 B 同意开启谈判的确认包还在路上，心急放入的装备 `"magic_boots"`（代号 `101`）已经先一步滑进了状态机！在空闲阶段 `Idle` 直接丢掉它会吞装备，直接报错又太脆弱，怎么让它“先在一边排好队，等切进谈判态 `Negotiate` 再自动重放”？
2. **幽灵旧定时器**：在 `Idle` 阶段设了一个 5 秒无响应超时，第 2 秒就成功切进了 `Negotiate` 阶段——万一旧定时器残留的消息在后面冒出来，怎么防止它把正在正常交易的会话误杀？
3. **两阶段提交平局**：两边都点了“锁定就绪 `Ready`”，到底谁来牵头执行最终原子扣背包提交（Commit），才能避免两边同时抢主撞车？

Cel 标准库 `stdlib/std/gen_statem.cer` 把解决这三大难题的工业级机制浓缩成了类型安全的状态机引擎！

## 2. 核心机制循序推导

### 2.1 `gen_statem::Machine<S, E>` 的三大王牌：换态、`postpone` 推迟重放与超时世代号

在现代 OTP（Erlang/OTP 20+ 已用更强大的 `gen_statem` 取代了原书老旧的 `gen_fsm`）以及 Cel 的 `gen_statem.cer` 中，状态机 `Machine<S, E>` 原生内置了三项杀手级能力：

| 核心 API | 解决的协议难题 | 精确状态流转机制 |
| :--- | :--- | :--- |
| **`gen_statem:postpone(ev, m)`** | 异步消息比状态切换早一步抵达 | 把当前阶段暂不能处理的事件 `ev` 暂存进 `deferred` 缓冲区，绝不丢失、绝不破坏外部逻辑 |
| **`gen_statem:next_state(next_s, m)`** | 状态跃迁与推迟事件唤醒 | 当 `next_s != m.phase` 真正发生阶段跃迁时，自动将之前所有 `deferred` 事件按原序转移进 `ready` 重放队列，并使旧定时器失效！ |
| **`timeout_generation(m)` + `accepts_timeout(gen, m)`** | 拦截换态前残留在路上的幽灵超时消息 | 每次挂载新定时器或发生阶段切换，`generation` 世代号单调递增；迟到的旧世代超时一验即拒！ |

看一眼这在双人交易 `Idle -> Negotiate` 切换时有多丝滑：
- 当状态机还在阶段 `0`（`Idle`）时，收到了早到的放入装备事件 `101`：只需一行 `gen_statem:postpone(101, m)` 把它温柔地收进暂存匣；
- 下一刻收到开启谈判事件 `10`（`AskNegotiate`）：调用 `gen_statem:next_state(1, m)` 切入阶段 `1`（`Negotiate`）；
- 紧接着调用 `gen_statem:next_event(m)`，刚才被推迟的装备 `101` 立刻自动弹出来重放进 `Negotiate` 阶段入账！

### 2.2 打破对等僵局的极简对称破缺：按进程槽号全序选主

在双人对等协议进入 `Ready` 准备两阶段提交（2PC）时，两边地位完全平等，如果都去主导提交就会冲突，都等对方主导又会饿死。原书第 15.5 节给出了分布式协议最优雅的对称破缺技巧：**利用两个进程标识符天然严格不相等的全局全序关系（`self_slot < peer_slot`）直接静态定主从**！

```cer
elect_coordinator(self_slot: u64, peer_slot: u64): atom ->
    if self_slot < peer_slot -> 'lead_commit'; _ -> 'follow_commit' end.
```

无需额外发一轮网络投票：槽号较小的一方天然知道自己是 `'lead_commit'`（负责先询问锁死双方库存并下达最终提交令），槽号较大的一方天然知道自己是 `'follow_commit'`，零额外往返、零平局可能！

## 3. 保持冷静（Keep It Cool）：警惕无限 `postpone` 撑爆内存，以及任何一方反悔必须回退状态

`postpone` 虽然能优雅化解异步乱序，但绝不是免死金牌：
1. **如果某类非法消息在所有后续状态里都永远不被消费、每个状态都无脑 `postpone` 它**，那它就会在每一次换态时被来回倒腾，久而久之把 `deferred` 向量撑到内存耗尽！只对“明确属于下一阶段合法早到”的协议事件调用 `postpone`，真正的非法协议包应直接拒绝或中止交易。
2. **双人交易中“就绪后改主意”的陷阱**：如果玩家 A 已经点了“就绪”，但紧接着玩家 B 往桌上新加了一件垃圾装备或者撤回了宝剑——状态机绝不能停在 `Ready` 阶段直接成交，必须立即退回 `Negotiate` 阶段要求双方重新确认！

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **直接对齐现代 `gen_statem` 而非废弃的 `gen_fsm`**：原书成书于 OTP 19 之前，使用的 `gen_fsm` 既不支持 `postpone` 事件推迟，也不支持世代化状态超时（导致原书 `trade_fsm` 不得不手写大量复杂的中间桥接状态）；Cel 直接内建 `gen_statem::Machine<S, E>` 的 `postpone` 与 `timeout_generation`，把原本三百行的易错异步协调压缩成一眼可证伪的纯状态步进函数。

## 5. 完整可运行示例与 CLI 实验

`ch18_statem_and_trade.cer` 完整推演了一局双人交易状态机：
1. 先按进程槽编号 `101 < 205` 无锁选出提交主导者 `"leader"`；
2. 在阶段 `0`（`Idle`）挂载第一代超时令牌，并故意先塞入乱序早到的装备 `101`（自动被 `postpone` 推迟）；
3. 收到 `10`（`AskNegotiate`）跃迁至阶段 `1`（`Negotiate`），通过 `gen_statem:next_event` 自动重放将装备 `101` 收入囊中，同时验证旧世代超时已被 `"stale-blocked"` 精准拦截；
4. 继续追加装备 `202`、经 `20`（`MarkReady`）和 `30`（`ConfirmCommit`）抵达终态阶段 `3`（`Committed`），返回成交物品清单 `["101", "202"]`：

```cer
elect_coordinator(self_slot: u64, peer_slot: u64): atom ->
    if self_slot < peer_slot -> 'lead_commit'; _ -> 'follow_commit' end.

// Phase codes: 0 = Idle, 1 = Negotiate, 2 = Ready, 3 = Committed
// Event codes: 10 = AskNegotiate, 20 = MarkReady, 30 = ConfirmCommit, >= 100 = Offer(item_id)
step_trade(
    m: gen_statem::Machine<u64, u64>,
    items: Vec<u64>,
    ev: u64
): {gen_statem::Machine<u64, u64>, Vec<u64>} ->
    if
        m.phase == 0 ->
            if ev == 10 -> {gen_statem:next_state(1, m), items}
            ; _ -> {gen_statem:postpone(ev, m), items}
            end;
        m.phase == 1 ->
            if
                ev >= 100 ->
                    vec:push(items, ev),
                    {m, items};
                ev == 20 ->
                    {gen_statem:next_state(2, m), items};
                _ ->
                    {m, items}
            end;
        m.phase == 2 ->
            if ev == 30 -> {gen_statem:next_state(3, m), items}; _ -> {m, items} end;
        _ ->
            {m, items}
    end.

actor TimeoutTarget {
    state { ticks: u64 = 0 }
    Tick(): u64 -> state.ticks += 1, state.ticks.
}

main(): Vec<u64> ->
    role = elect_coordinator(101, 205),
    io:println(if role == 'lead_commit' -> "leader"; _ -> "follower" end),
    target = spawn(TimeoutTarget),
    m0: gen_statem::Machine<u64, u64> = gen_statem:new(0),
    stale_gen: u64 = gen_statem:timeout_generation(clone(m0)),
    t1: u64 = send_after(5000, target, TimeoutTarget::Tick()),
    m0 = gen_statem:arm_timeout(t1, m0),
    items: Vec<u64> = vec:new(),
    {m1, items} = step_trade(m0, items, 101),
    {m2, items} = step_trade(m1, items, 10),
    {replayed, m3} = gen_statem:next_event(m2),
    {m3, items} = case replayed of
        Some(ev) -> step_trade(m3, items, ev);
        None -> {m3, items}
    end,
    io:println(if gen_statem:accepts_timeout(stale_gen, clone(m3)) -> "stale-accepted"; _ -> "stale-blocked" end),
    {m4, items} = step_trade(m3, items, 202),
    {m5, items} = step_trade(m4, items, 20),
    {m6, final_items} = step_trade(m5, items, 30),
    io:println_u64(m6.phase),
    stop(target, TimeoutTarget),
    final_items.
```

运行验证：

```bash
cel check docs/tutorial/examples/ch18_statem_and_trade.cer --json
cel run docs/tutorial/examples/ch18_statem_and_trade.cer --no-io --json
```

实测输出：依次打印 `"leader"`、`"stale-blocked"`、最终阶段号 `3`，并返回完整交易物品列表 `["101", "202"]`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "Vec<u64>", "value": ["101", "202"] },
  "stdout": "leader\nstale-blocked\n3\n"
}
```

## 6. 动手推演挑战：如果在换态前没有换进新状态，`postpone` 的事件会重放吗？

假设把 `main()` 中的 `{m2, items} = step_trade(m1, items, 10)`（开启谈判）改成又发了一次装备 `{m2, items} = step_trade(m1, items, 105)`（依然停留在阶段 `0` `Idle`），紧接着调用 `gen_statem:next_event(m2)`——此时 `replayed` 会取出 `Some(101)` 还是 `None`？那一刻 `accepts_timeout(stale_gen, m3)` 又会打印什么？

<details>
<summary>核对推导</summary>

1. `replayed` 会是 **`None`**！`gen_statem` 的核心契约是：**被 `postpone` 的事件只有在 `m.phase` 真正跃迁到另一个不同阶段时才会搬入 `ready` 队列重放**（否则在原状态立刻重放只会造成无限推迟死循环！）。因此 `101` 和 `105` 都会安稳地留在 `deferred` 里等待真正的 `10`（`AskNegotiate`）到来。
2. 由于状态一直停留在 `0` 未发生跃迁，最初挂载在阶段 `0` 上的第一代定时器依然有效，`accepts_timeout(stale_gen, m3)` 会打印 `"stale-accepted"`，最终 `m6.phase` 仍为 `0`、成交列表为空 `[]`。

</details>
