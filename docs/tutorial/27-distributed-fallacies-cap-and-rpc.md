# 第 27 章 · 黑暗森林里的分布式编程：八大谬误、CAP 与安全集群互联

> **本章源码**：`docs/tutorial/examples/ch27_distributed_cap_and_erpc.cer`  
> **对标《Erlang 趣学指南》**：第 26 章（26.1–26.11 分布式编程、僵尸幸存者营地、八大谬误、CAP 与远程调用）

## 1. 故事引入：僵尸危机爆发后的三个幸存者营地，对讲机没声音到底是死了还是进隧道了？

即使你的监督树和 ETS 表写得再无懈可击，只要全套系统只跑在**一台物理服务器**上，清洁工大妈拖地时一脚踢掉机柜插线板，或者云机房某台宿主机主板电容爆浆，你的“九个九高可用”就会在一微秒内归零。

想要真正的硬件级容灾，唯一的出路就是跨物理机器组成**分布式集群（Distributed Cluster）**。

然而，无数习惯了单机 RPC 框架的程序员犯下的最大错误，就是以为“调另一台机器上的函数，跟调本机内存里的函数差不多”。Fred Hébert 在《Erlang 趣学指南》第 26 章用了一个让人脊背发凉的**“僵尸爆发后三个幸存者营地（Alpha、Bravo、Charlie）靠无线电联络”**的故事，把分布式系统的残酷真相剥得一丝不挂：

当 Alpha 营地呼叫 Charlie 营地却迟迟听不到回音时，Alpha **从物理原理上根本无法区分以下三种情况**：
1. Charlie 营地真的已经被僵尸攻陷全灭了；
2. Charlie 营地活得好好的，只是中间山谷的无线电中继站断了（**网络分区 Network Partition / 脑裂 Split-Brain**），两边都以为对方死了、各自自立为王开始改同一份账本！
3. Charlie 营地其实刚收到一条 500 MB 的超长物资清单，无线电频道被堵得水泄不通，心跳包排在后面没发出来，结果被 Alpha 误判为阵亡踢出了集群！

## 2. 核心机制循序推导

### 2.1 击碎分布式计算八大谬误（The 8 Fallacies of Distributed Computing）

Peter Deutsch 总结的八大谬误，每一条都在分布式 Erlang 与 Cel 集群运维中有着血淋淋的对应教训：

| 经典谬误（幻想） | 物理真相与生产事故现场 | Cel 分布式架构的防御对策 |
| :--- | :--- | :--- |
| **1. 网络是可靠的** | 光纤会被挖断，交换机会丢半截包 | 所有跨节点调用强制带超时与 `Result` 错误分支，绝不假设必达 |
| **2. 延迟为零 / 3. 带宽无限** | 单机发信是纳秒级指针移交；跨机房发一条 200 MB 大消息可能阻塞控制流导致心跳超时假死断连！ | 控制面心跳与数据面隔离，严禁通过跨节点 RPC 裸传百兆大块状态 |
| **4. 网络是安全的** | 传统 Erlang 只要拿到共享明文 Cookie 就能连进节点执行 `os:cmd("rm -rf /")` 任意远程代码！ | **Cel 零信任门禁**：`erpc:start(exports, allowed_atoms)` **双重白名单**！未显式导出的函数与未授权的新原子一律在电线层直接拒收！ |
| **5. 拓扑不变 / 6. 只有一个管理员** | 节点随时扩缩容、滚动升级新旧协议并存 | 使用 `distributed:watch(node)` 节点级纪元监控与版本化协议字段 |
| **7. 传输成本为零 / 8. 网络同质** | 跨机序列化编解码消耗真金白银的 CPU | 紧凑二进制帧协议 + 批量合并 `erpc:multicall` 并行扇出 |

### 2.2 CAP 定理与多数派仲裁（Quorum）：脑裂时谁才有资格拍板？

Eric Brewer 的 **CAP 定理**指出：一旦连接营地之间的无线电断了（分区容忍性 **P** 在真实物理网络里不是可选项，而是必然发生的客观事实！），你只能在以下两者之间二选一：
- **CP（强一致性优先）**：宁可少数派孤岛暂时拒绝写入服务，也绝不允许两边改出两本互相冲突的烂账；
- **AP（可用性优先）**：允许两边营地各自先记账活下去，等网络恢复后再用冲突消解规则对账合并（但可能产生重复派发）。

怎么防止一个被断网孤立的单节点自封为王？答案是**奇数节点集群 + 过半多数派仲裁（Quorum）**：

$$\text{Quorum}(N) = \lfloor N / 2 \rfloor + 1$$

- 在 `3` 节点集群（Alpha、Bravo、Charlie）中，法定多数派门槛是 `3 / 2 + 1 = 2` 票；
- 当 Charlie 网络断开被孤立时，Alpha 与 Bravo 互相连通凑够 **`2 >= 2` 票**，合法继续对外提供主调度服务；而孤岛上的 Charlie 只能拿到自己 `1 < 2` 票，立刻主动退位挂起写操作，从根源上避免双主脑裂！
- （思考：为什么生产集群几乎都部署 **3 节点或 5 节点**，而不部署 4 节点？因为 4 节点的多数派门槛是 `3`，最多只允许挂 `1` 台，容灾能力跟 3 节点一模一样，反而白白多了一台机器的故障概率！）

### 2.3 `distributed.cer` 与 `erpc.cer`：零信任跨节点通信原语

在本地多节点环境中，Cel 标准库用两个极简且安全的模块取代了 Erlang 过度开放的全局全网透明 RPC：
1. **`distributed.cer`**：`self_node()`、`connect(peer)`、`peers()`，以及最关键的**节点级监控 `watch(target)` / `await_down(mon, timeout_ms)`**——监控整台对端节点的存活纪元（128-bit NodeId + 64-bit Incarnation），避免在两台机器间建立十万条细粒度跨节点进程 `link` 在断网瞬间引发恐怖的信号风暴；
2. **`erpc.cer`**：服务端必须通过 `erpc:start(exports, allowed_atoms)` 显式亮出允许远程调用的 `{模块名, 函数名, 元数}` 清单与合法原子表；客户端通过 `erpc:call` 单点调用或 **`erpc:multicall(nodes, mod, fun, args, timeout_ms)`** 一次并行扇出收集所有存活营地的投票！

## 3. 保持冷静（Keep It Cool）：严禁把本地进程模型照搬成“跨全网随便 `spawn`”！

早期分布式系统的浪漫幻想是“位置透明性（Location Transparency）”——假装远在两千公里外另一台机器上的 `Pid` 跟本机内存里的 `Pid` 没有任何区别。

**保持冷静**：本机发信不会丢半截，跨网发信会；本机共享 `persistent_term` 零延迟，跨网每次都是毫秒级 RTT！**永远把跨节点边界设计成显式、粗粒度、带超时和幂等校验的 `erpc` 服务接口，把高频细粒度的百次消息交互留在同一台节点内部完成。**

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **堵死 Erlang Distribution 最臭名昭著的两大安全漏洞**：① Erlang 默认全连通集群一旦连上就能调用对方任意模块的任意函数（含 `os:cmd/1`）；Cel `erpc` 默认**全部拒绝**，仅放行 `exports` 白名单中的受控入口；② Erlang 跨节点解码若误用非安全模式可被未见过的原子耗尽第 01 章讲过的 `1,048,576` 全局原子表导致整节点崩溃；Cel 电线解码器强制校验 `allowed_atoms` 白名单，未知外部原子在解码入口即被精准拦截！

## 5. 完整可运行示例与本地集群实验

在线沙箱版 `ch27_distributed_cap_and_erpc.cer` 在 `--no-io` 隔离环境中完整复现了 `erpc` 双重安全门禁与三营地网络分区 Quorum 投票：
1. 只向外部授权开放 `'camp_rpc':'ping_score'/2` 以及 `['survivor_ok', 'heartbeat']` 两个合法原子；
2. 验证合法调用拿到 `42` 分，而企图越权偷调未导出内部函数 `'secret_hatch'` 或塞入陌生原子 `'untrusted_atom'` 均被当场拒之门外；
3. 在 `[true, true, false]`（Charlie 营地断网失联）的三节点分区现场，计算法定门槛 `quorum_size(3) = 2`，实收 `2` 票存活确认，满足多数派安全放行：

```cer
struct RpcExport {
    mod_name: atom,
    fun_name: atom,
    arity: u64
}

quorum_size(total_nodes: u64): u64 ->
    (total_nodes / 2) + 1.

is_export_allowed(exports: Vec<RpcExport>, m: atom, f: atom, arity: u64): bool ->
    for item in &exports {
        if item.mod_name == m andalso item.fun_name == f andalso item.arity == arity ->
            return true
        end
    },
    false.

simulate_camp_call(
    exports: Vec<RpcExport>,
    allowed_atoms: Vec<atom>,
    reachable: bool,
    m: atom,
    f: atom,
    tag: atom,
    score: i64
): Result<i64, String> ->
    if not reachable -> return Err("nodedown") end,
    if not lists:member(allowed_atoms, tag) -> return Err("atom_not_whitelisted") end,
    if not is_export_allowed(exports, m, f, 2) -> return Err("export_denied") end,
    Ok(score).

main(): Result<{i64, bool, bool}, String> ->
    exports: Vec<RpcExport> = vec:new(),
    vec:push(exports, RpcExport { mod_name: 'camp_rpc', fun_name: 'ping_score', arity: 2 }),
    whitelist: Vec<atom> = vec:new(),
    vec:push(whitelist, 'survivor_ok'),
    vec:push(whitelist, 'heartbeat'),
    ok_score = simulate_camp_call(clone(exports), clone(whitelist), true, 'camp_rpc', 'ping_score', 'survivor_ok', 42)?,
    blocked_fn = result:is_err(simulate_camp_call(clone(exports), clone(whitelist), true, 'camp_rpc', 'secret_hatch', 'survivor_ok', 42)),
    blocked_atom = result:is_err(simulate_camp_call(clone(exports), clone(whitelist), true, 'camp_rpc', 'ping_score', 'untrusted_atom', 42)),
    camp_reachability = [true, true, false],
    acks: u64 = 0,
    for alive in camp_reachability {
        res = simulate_camp_call(clone(exports), clone(whitelist), alive, 'camp_rpc', 'ping_score', 'heartbeat', 1),
        if result:is_ok(res) -> acks += 1 end
    },
    need = quorum_size(3),
    io:println_u64(need),
    io:println_u64(acks),
    Ok({ok_score, blocked_fn andalso blocked_atom, acks >= need}).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch27_distributed_cap_and_erpc.cer --json
cel run docs/tutorial/examples/ch27_distributed_cap_and_erpc.cer --no-io --json
```

实测输出：打印法定票数 `2`、实得票数 `2`，返回 `Ok(["42", true, true])`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<{i64, bool, bool},String>",
    "value": { "variant": "Ok", "value": ["42", true, true] }
  },
  "stdout": "2\n2\n"
}
```

## 6. 动手推演挑战：当两座营地同时失联时，剩下的独苗敢继续写账本吗？

把 `camp_reachability = [true, true, false]` 改成 `[true, false, false]`（Bravo 和 Charlie 同时断网，或者其实是你所在的 Alpha 自己网线松了沦为孤岛！）。预测两行打印值与最终返回三元组的最后一项布尔值，并解释这一位变成 `false` 救了整个系统什么命？

<details>
<summary>核对推导</summary>

打印的法定门槛 `need` 仍为 `2`，但实收票数 `acks` 降为 `1`，返回三元组最后一项 `acks >= need` 翻转为 **`false`**！这一位变成 `false` 救了系统的命：因为 Alpha 无法得知“到底是另外两台机器同时炸了，还是它们俩在对面凑够了 2 票正活得好好的、仅仅是我自己的网线断了”，此时 Alpha 看到 `acks < 2` 立即拒绝接受新任务写入，从而 100% 阻止了孤岛双主脑裂（Split-Brain）撕裂全局任务账本！

</details>
