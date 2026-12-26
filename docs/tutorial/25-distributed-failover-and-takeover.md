# 第 25 章 · 高可用终章：分布式 OTP 应用、故障切换与接管实战

> **本章源码**：`docs/tutorial/examples/ch25_failover_and_takeover.cer` + 完整集群工程 `docs/tutorial/examples/projects/cluster-8ball-project/`  
> **对标《Erlang 趣学指南》**：第 27 章（分布式 OTP 应用与 Magic 8-Ball 主备切换）+ 全书后记与十级修炼深渊  
> **全书主线终极封板**：从第 01 章的一条毫秒加法 `1000 + 250` 出发，我们的定时任务调度器正式加冕为**跨节点故障自动切换（Failover）与主节点回归优雅接管（Takeover）的高可用分布式服务**！

## 1. 故事引入：主节点机房断电的那一秒，备节点怎么不重不漏地接过接力棒？

终于来到全书最后一章！在《Erlang 趣学指南》第 27 章里，Fred Hébert 用三个节点（主节点 `a`、热备节点 `b`、冷备节点 `c`）搭建了一个分布式“神奇 8 号球（Magic 8-Ball）”占卜应用：平时应用只跑在性能最强的主节点 `a` 上；一旦 `a` 突然拔掉电源失联，备份节点 `b` 立刻检测到 `a` 倒下，自动在 `b` 本地拉起同一个应用继续回答玩家提问；等运维修好了主节点 `a` 让它重新上线，`a` 又礼貌地从 `b` 手里把主导权收回自己身上！

这正是电信核心网与金融调度中心最经典的**主备高可用生命周期（Active-Standby High Availability）**。对应到 `stdlib/std/application.cer` 的 `enum StartType`，任何一个分布式 OTP 应用的启动都不止一种姿势，而是整整齐齐的三种启动模式：

| 启动模式（`StartType` / `StartMode`） | 触发物理场景 | 应用启动时必须履行的状态职责 |
| :--- | :--- | :--- |
| **`Normal`** | 集群首次冷启动在主节点 `node_a` 上运行 | 初始化全新纪元（`epoch = 1`）或加载初始快照账本，开始派发当前到期任务 |
| **`Failover(old_node)`** | 监控探针侦测到主节点 `node_a` 意外掉线（`'DOWN'` / `NodeDown`） | 备节点 `node_b` **递增围栏纪元（`epoch + 1`）**，基于同步过来的最新任务账本接管领导权，**只补发尚未 `completed` 的到期任务**！ |
| **`Takeover(standby_node)`** | 原主节点 `node_a` 修复上线，按优先级主动收回主导权 | `node_a` 同步 `node_b` 在代管期间更新的最新账本，递增纪元（`epoch + 1`），通知 `node_b` 优雅停止代管实例，无缝续跑后续任务！ |

## 2. 核心机制循序推导

### 2.1 为什么每次主备切换都必须递增“领导纪元（`epoch`）”？

再看一眼我们在 `ClusterState` 里专门放进去的字段 `epoch: u64`（在分布式系统文献中也叫 **Fencing Token，围栏令牌**）。

假设旧主节点 `node_a` 其实没有断电，只是因为操作系统卡顿或 GC 假死了 5 秒钟。在这 5 秒内：
1. 备节点 `node_b` 判定 `node_a` 失联，触发 `Failover("node_a")`，将纪元从 `epoch = 1` 推高到 **`epoch = 2`** 并接管了调度；
2. 第 6 秒，卡顿结束的旧主 `node_a` 突然缓过神来，手里还拿着过期的 `epoch = 1` 准备往共享存储或下游工作节点发号施令！

有了单调递增的 `epoch` 围栏令牌，所有下游存储和执行器只需遵守一条极简铁律：**一旦见过 `epoch = 2` 的指令，任何携带旧纪元 `epoch < 2` 的迟到僵尸指令一律当场拒收！** 这就把“旧主假死醒来乱写账本”的隐患彻底焊死在了门外。

### 2.2 账本幂等推进：跨越三代领导者，每项任务只跑一次！

把整本书 25 章拼成的定时任务调度器终极形态摊开来看，它的生命力令人惊叹：
- **第 `1000` 毫秒（`Normal` @ `node_a`，`epoch = 1`）**：`node_a` 正常拉起，检查三项复制任务（截止时刻分别为 `1000`、`1250`、`1500`），立即派发已到期的任务 `1` 并将其标记为 `completed: true`；
- **第 `1250` 毫秒前夕**：`node_a` 遭遇突发断电故障（`'power_loss'`），监控器瞬间捕获 `{'DOWN', ^mon, ^primary, 'power_loss'}`；
- **第 `1250` 毫秒（`Failover("node_a")` @ `node_b`，`epoch = 2`）**：备节点 `node_b` 立即接棒！它扫描复制账本：任务 `1` 虽然满足 `1250 >= 1000`，但因 `completed == true` **被幂等跳过，绝不重复执行**；刚到期的任务 `2`（`due_ms: 1250`）被 `node_b` 精准补发并标为完成！
- **第 `1500` 毫秒（`Takeover("node_b")` @ `node_a`，`epoch = 3`）**：修复后的主节点 `node_a` 满血回归，接过 `node_b` 代管后的最新账本（任务 `1`、`2` 均已完成），优雅推进并派发最后到期的任务 `3`！

主机炸过一次、领导权换了三次，对外界客户而言：**任务 `1`、`2`、`3` 按时、按序、不重、不漏地全部完成，服务一秒未停！**

## 3. 保持冷静（Keep It Cool）：高可用终章的“修炼十级深渊”

在《Erlang 趣学指南》第 22 章与全书后记里，Fred Hébert 曾画过一幅流传甚广的“学习曲线悬崖图”：学普通顺序语言像爬缓坡，而掌握 Erlang / Cel 这套并发容错与分布式体系则像攀登十级台阶——
- 第 1–3 级：刚习惯不可变值、多子句模式匹配与借用 `&`，觉得神清气爽；
- 第 4–6 级：第一次亲手抓到命名进程竞态、信箱选择性堆积、`GenServer::init` 双向死锁，惊出一身冷汗；
- 第 7–9 级：领悟洋葱理论与错误内核，学会用 `{active, once}` 给公网洪峰套上缰绳、用 `ETS` 释放多核并发读吞吐；
- 第 10 级（真正的架构师之境）：**深深敬畏物理网络的不可靠性**——从不幻想存在“既不丢一滴性能、又无视网线被剪断、还能全自动零冲突”的分布式银弹，而是根据业务对 CP 与 AP 的真实取舍，用类型系统、监督树、幂等键与 Quorum 围栏搭出诚实、透明、出了故障也能在睡梦中自愈的系统。

**保持冷静，保持敬畏，让编译器替你拦住一切本不该上线的人为笔误，让监督树与故障切换替你扛住物理世界的一切无常。**

## 4. 写给 Erlang/OTP 背景读者的全书收官对照

走完这 25 章旅程，你已经完整见证了 Cel 如何在致敬并吸收 Erlang/OTP 四十年电信级容错智慧的同时，补齐了现代系统工程最渴望的三块拼图：
1. **编译期静态代数类型与泛型 `Trait` 单态化**（第 04、14 章）：把原本留到半夜线上崩溃或靠 Dialyzer 猜的协议失配消灭在编译第 1 秒；
2. **唯一所有权与只读借用 `&` 零拷贝隔离**（第 05、10 章）：不靠共享可变内存锁，也不必为大消息跨进程深拷贝买单；
3. **现代一体化工具链与零信任分布式边界**（第 20、23、24 章）：从 `cel check/test/escriptize/release` 到内置 `cache_table`/`zset_table` 与双白名单 `erpc`，开箱即是生产标准。

## 5. 完整可运行示例与集群工程实验

`ch25_failover_and_takeover.cer` 先摇动一次神奇 8 号球占卜（`"Quorum says definitely"`），随后真实派生并监控主节点模拟进程 `primary`，在 `Normal` 启动跑完任务 `1` 后向 `primary` 注入断电崩溃 `'power_loss'`，由监控探针捕获 `'DOWN'` 立即触发备节点 `node_b` 的 `Failover` 接管（仅执行任务 `2`），最后执行 `node_a` 回归 `Takeover`（仅执行任务 `3`），输出完整三代纪元轨迹：

```cer
enum StartMode {
    Normal,
    Failover(String),
    Takeover(String)
}

struct ReplicatedJob {
    id: u64,
    due_ms: u64,
    completed: bool
}

struct ClusterState {
    leader: String,
    epoch: u64,
    ledger: Vec<ReplicatedJob>
}

magic_8ball(seed: u64): String ->
    answers = [
        "Signs point to yes",
        "Ask again after failover",
        "Quorum says definitely"
    ],
    answers[seed % len(answers)].

apply_start_mode(
    current: ClusterState,
    new_node: String,
    mode: StartMode,
    now_ms: u64
): {ClusterState, Vec<u64>} ->
    bumped_epoch = case mode of
        StartMode::Normal -> current.epoch + 1;
        StartMode::Failover(_) -> current.epoch + 1;
        StartMode::Takeover(_) -> current.epoch + 1
    end,
    dispatched: Vec<u64> = vec:new(),
    updated: Vec<ReplicatedJob> = vec:new(),
    for job in current.ledger {
        if (not job.completed) andalso now_ms >= job.due_ms ->
            vec:push(dispatched, job.id),
            vec:push(updated, ReplicatedJob { id: job.id, due_ms: job.due_ms, completed: true })
        ; _ ->
            vec:push(updated, job)
        end
    },
    {ClusterState { leader: new_node, epoch: bumped_epoch, ledger: updated }, dispatched}.

main(): {String, u64, Vec<u64>, Vec<u64>} ->
    io:println(magic_8ball(2)),
    primary = spawn(fn() ->
        receive 'simulate_power_loss' -> process:exit_self('power_loss') end
    end),
    mon = process:monitor(primary),
    initial = ClusterState {
        leader: "node_a@127.0.0.1",
        epoch: 0,
        ledger: [
            ReplicatedJob { id: 1, due_ms: 1000, completed: false },
            ReplicatedJob { id: 2, due_ms: 1250, completed: false },
            ReplicatedJob { id: 3, due_ms: 1500, completed: false }
        ]
    },
    {s1, _} = apply_start_mode(initial, "node_a@127.0.0.1", StartMode::Normal, 1000),
    io:println(clone(s1.leader)),
    primary ! 'simulate_power_loss',
    detected_crash = receive
        {'DOWN', ^mon, ^primary, 'power_loss'} -> true
    after 1000 ->
        false
    end,
    assert(detected_crash),
    {s2, run_failover} = apply_start_mode(s1, "node_b@127.0.0.1", StartMode::Failover("node_a@127.0.0.1"), 1250),
    io:println(clone(s2.leader)),
    {s3, run_takeover} = apply_start_mode(s2, "node_a@127.0.0.1", StartMode::Takeover("node_b@127.0.0.1"), 1500),
    {s3.leader, s3.epoch, run_failover, run_takeover}.
```

运行在线沙箱与集群工程 `cluster-8ball-project` 完整测试验证：

```bash
cel run docs/tutorial/examples/ch25_failover_and_takeover.cer --no-io --json
cel test docs/tutorial/examples/projects/cluster-8ball-project --json
```

实测输出：领导权经历 `node_a -> node_b (Failover) -> node_a (Takeover)` 最终停在 `"node_a@127.0.0.1"`、纪元号推进至 `"3"`，`Failover` 阶段只精准执行了 `["2"]`，`Takeover` 阶段只精准执行了 `["3"]`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "{String, u64, Vec<u64>, Vec<u64>}",
    "value": ["node_a@127.0.0.1", "3", ["2"], ["3"]]
  },
  "stdout": "Quorum says definitely\nnode_a@127.0.0.1\nnode_b@127.0.0.1\n"
}
```

## 6. 动手推演挑战：如果在 `1500` 毫秒才发生 `Failover`，接管与回切各自会跑哪几项任务？

把 `Failover` 发生时的时刻参数从 `1250` 推迟到 `1500`（模拟监控心跳花了 250 毫秒才确认 `node_a` 彻底断电，此时任务 `2` 和任务 `3` 都已经到点了），保持随后的 `Takeover` 时刻仍为 `1500`。预测返回四元组里的 `run_failover` 和 `run_takeover` 两个列表分别会变成什么？

<details>
<summary>核对推导</summary>

`run_failover` 会变成 **`["2", "3"]`**，而随后的 `run_takeover` 会变成**空列表 `[]`**！因为 `node_b` 在第 `1500` 毫秒接管时，发现任务 `2`（`1250`）和任务 `3`（`1500`）均未完成且均已到期，于是 `node_b` 一口气把两项积压到期任务全部补发完毕并写入 `completed: true`；当 `node_a` 随后发起 `Takeover` 收回领导权时，纪元依然正常递增到 `3`，但账本中已无未完成到期项，干净实现零重复派发——为我们的整部《Cel 趣学指南》画上圆满句号！

</details>
