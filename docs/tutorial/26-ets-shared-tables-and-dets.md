# 第 26 章 · 突破单进程瓶颈：`ETS` 共享内存表家族与 `DETS` 持久化

> **本章源码**：`docs/tutorial/examples/ch26_ets_shared_tables.cer`  
> **对标《Erlang 趣学指南》**：第 25 章（ETS 与 DETS 并发存储）+ 第 29 章（Mnesia 多表架构思想）  
> **第五卷揭幕**：跨出单进程信箱串行吞吐上限，进入高并发共享存储与分布式集群终章！

## 1. 故事引入：当十万个客户端同时查一个 `GenServer` 注册表，单进程信箱就成了最堵的收费站！

回顾我们在第 13 章“保持冷静”专栏提过的阿姆达尔定律：如果你把全节点的在线会话路由表、高频限流计数器或者十万个定时任务的到期索引统统塞进**某一个中心 `GenServer` 进程的私有 `Map` 状态**里，会发生什么？

哪怕只是最简单的只读查询（99% 的流量都是读，1% 是写），十万个并发工作进程也得全部往这**唯一一个 `GenServer` 的信箱**里排长队发 `Call`、等它一个接一个串行处理回信！32 核服务器的 31 颗核心都在干等这 1 个管理进程拆信封！

有没有一种合法、安全、不破坏 Actor 隔离心智的“受控外挂高速内存表”，能让**复杂的多步不变量写入依然归属拥有者进程串行把关，而高频单次原子读取与原子计数器自增直接向全节点所有进程多核并发开放**？

这就是 Erlang/OTP 性能皇冠上的明珠——**ETS（Erlang Term Storage）并发共享内存表**，而在 Cel 标准库中，它更进一步演化成了开箱即用的**五大专业化高性能并发内存表家族 + 本地磁盘持久化表 `dets` / `disk_log`**！

## 2. 核心机制循序推导

### 2.1 Cel 并发共享存储全家族选型与基础 CRUD API 总表

不要拿一把锤子敲所有钉子。Cel 标准库针对高频服务端访问模式提供了专门优化的表引擎（所有句柄均脱离单进程私有堆，由运行时并发槽目录统一托管，并在拥有者进程退出时自动回收或通过 `set_heir` / `give_away` 移交继承人进程防止数据丢失）：

| 模块名称 | 核心结构与适用场景 | 基础生命周期与 CRUD API 速查 |
| :--- | :--- | :--- |
| **`ets.cer`** | 通用哈希 `set` / 有序 `ordered_set` / 一键多值 `bag` 与免装箱定宽 `u64` 快路径 | `new_set(schema, keypos)`、`insert` / `insert_new` / `insert_u64_4`、`lookup` / `lookup_u64`、`delete`、`update_counter_u64`、`lookup_versioned_row` + `compare_exchange`、`select_page`、`safe_fixtable`、`set_heir`、`close` |
| **`ordered_set_table.cer`** | 按 `Binary` 键字节字典序严格排列的并发有序表 | `new()`、`put(tbl, k, v)`、`get(tbl, k)`、`delete(tbl, k)`、`first` / `last` / `next` / `prev`、**`range(tbl, start, stop, limit)`**、`size`、`clear`、`close` |
| **`bag_table.cer` / `duplicate_bag_table.cer`** | 同一键关联多个不重复值（`bag`）或允许完全重复键值（`duplicate_bag`），适合反向二级索引与审计事件桶 | `new()` / `new(max_entries, max_bytes)`、`insert(tbl, k, v)`、`lookup(tbl, k)` $\rightarrow$ `Result<Vec<Binary>, String>`、`contains(tbl, k, v)`、`count(tbl, k)`、`delete_key(tbl, k)`、`delete_object(tbl, k, v)`、`register_name` / `lookup_name`、`set_heir`、`close` |
| **`cache_table.cer`** | 带条数+字节双容量预算与采样 LRU 淘汰的并发 TTL 缓存表 | `new(max_entries, max_bytes)`、`put(tbl, k, v)`、**`put_ex(tbl, k, v, ttl_ms)`**、`get(tbl, k)`、`delete(tbl, k)`、`stats(tbl)`、`clear`、`close` |
| **`zset_table.cer`** | Redis ZSet 风格的“成员 + `f64` 分值”并发有序榜 | `new(max_entries, max_bytes)`、`zadd(tbl, member, score)`、`zincrby(tbl, member, delta)`、`zscore`、`zrem`、`zrange` / **`zrevrange`** / `zrange_by_score`、`close` |
| **`persistent_term.cer`** | 读操作完全零锁、极低频更新的节点级全局只读常量槽（第 19 章已实战） | `put(key, val)`、`get(key)`、`erase(key)` |

### 2.2 黄金并发架构范式：“单写者守护不变量 + 全并发开放原子读”

在《Erlang 趣学指南》第 25.4 节重构进程注册中心 `regis` 时，作者提炼出了使用 ETS 最重要的一条并发边界准则：

**为什么有了并发安全的 ETS 表，往往还是要配一个拥有者 `GenServer` 进程？**
- 因为单条 `ets:lookup` 或单条 `ets:update_counter_u64` 是原子的；但**“先查 A 表看名字有没有被占、再查 B 表看进程有没有绑过别的名字、最后同时写入两处”**这种跨多行或多表的检查再写入（Check-Then-Act）**不是原子的**！
- 如果放任所有业务进程并发直接做多步复合写入，立刻就会重演第 25 章会议室抢订的竞态分裂！
- **标准范式**：让一个轻量拥有者 `GenServer` 串行承接低频的“复合注册/注销写请求”（天然串行无竞态），而把高频的“按名字查 `Pid`、按时间窗口 `ordered_set_table:range` 扫到期任务、递增重试计数器”直接暴露为查 ETS 表的普通函数——**接口签名一行不改，查询吞吐瞬间随 CPU 核心数线性起飞！**

### 2.3 从纯内存走向磁盘：`dets.cer` 与 `disk_log.cer` 基础 API

当数据量超出物理内存，或需要每次变更直接落盘抗掉电时（结合第 12 章学过的 `term::Term` 与原子白名单使用）：
- **`dets.cer`（磁盘键值表）**：`dets:open_file(path, keypos)?` 打开表文件、`dets:insert(tbl, row_term)?` 写入记录、`dets:lookup(tbl, key_term, allowed_atoms)?` 按白名单安全读取、`dets:delete(tbl, key_term)?` 删除、`dets:sync(tbl)?` 刷盘、`dets:close(tbl)?` 关闭；
- **`disk_log.cer`（仅追加预写日志 WAL）**：`disk_log:open(path)?`、`disk_log:log(lg, val_term)?` $\rightarrow$ 返回日志槽位序号 `Result<u64, String>`、`disk_log:read(lg, index, allowed_atoms)?`、`disk_log:sync(lg)?`、`disk_log:close(lg)?`。顺序写磁盘吞吐极高，配合定期内存快照正是现代存储引擎与事件溯源的基石。

## 3. 保持冷静（Keep It Cool）：ETS 不是带跨表回滚事务的关系型数据库！

在原书第 25 章与第 29 章（Mnesia）的交界处有一条极重要的架构警示：**原生 ETS 表没有跨多行、跨多表的 ACID 回滚事务（Rollback Transaction）**，并且遍历整张大表时如果不加 `safe_fixtable` 或使用有界 `range(..., limit)`，并发插入删除可能导致游标漂移。

需要多步跨行强一致写入时，要么收口到单拥有者 `GenServer` 串行执行，要么对单行使用带版本号的乐观并发控制 `ets:lookup_versioned_row` + `ets:compare_exchange(tbl, version, new_row)`；同时务必记得在局部测试或短生命周期任务中用 `defer { _ = ets:close(tbl) }` 显式释放表槽资源。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **免装箱 `u64` 列式快路径 + 内置 TTL 缓存与 ZSet 排行榜**：在传统 Erlang 里想实现带过期时间与字节上限的 LRU 缓存或者按分值排序的排行榜，往往要手拼两三张 ETS 表外加后台定时清扫进程；Cel 直接在运行时层原生提供 `cache_table`、`zset_table` 以及零 Term 编解码损耗的 `ets:*_u64` 原子快路径。

## 5. 完整可运行示例与 CLI 实验

`ch26_ets_shared_tables.cer` 在一次沙箱运行中亮出了共享表家族的四把利刃（全部搭配 `defer` 确保零句柄泄漏）：
1. **`ets` 定宽表**：为 `101` 号任务插入四列记录并直接调用 `update_counter_u64` 原子自增尝试次数打印 `1`；
2. **`ordered_set_table` 时间窗口索引**：乱序写入 `1500`、`1250`、`1800` 三个截止时刻键，用一次 `range(idx_tbl, <<"due:1200">>, <<"due:1600">>, 10)` 按字典序精准捞出落在 `[1200, 1600]` 窗口内的 `["job_1", "job_2"]`；
3. **`cache_table`**：写入 5000ms TTL 鉴权令牌并命中打印 `"allow"`；
4. **`zset_table`**：为集群两个节点录入健康分 `98.5` 与 `99.2`，用 `zrevrange(board, 0, 0)` 秒取榜首健康节点 `"node_b"`！

```cer
main(): Result<Vec<String>, String> ->
    reg_tbl = ets:new_set("u64,u64,u64,u64", 0)?,
    defer { _ = ets:close(reg_tbl) },
    _ = ets:insert_u64_4(reg_tbl, 101, 1250, 0, 1)?,
    attempts = ets:update_counter_u64(reg_tbl, 101, 2, 1)?,
    io:println_i64(attempts),

    idx_tbl = ordered_set_table:new()?,
    defer { _ = ordered_set_table:close(idx_tbl) },
    _ = ordered_set_table:put(idx_tbl, <<"due:1500">>, <<"job_2">>)?,
    _ = ordered_set_table:put(idx_tbl, <<"due:1250">>, <<"job_1">>)?,
    _ = ordered_set_table:put(idx_tbl, <<"due:1800">>, <<"job_3">>)?,
    window = ordered_set_table:range(idx_tbl, <<"due:1200">>, <<"due:1600">>, 10)?,
    due_jobs: Vec<String> = vec:new(),
    for row in window {
        {_, job_bin} = row,
        job = string:from_binary(job_bin)?,
        vec:push(due_jobs, job)
    },

    cache = cache_table:new(64, 65536)?,
    defer { _ = cache_table:close(cache) },
    _ = cache_table:put_ex(cache, <<"token:alpha">>, <<"allow">>, 5000)?,
    cached = case cache_table:get(cache, <<"token:alpha">>)? of
        Some(v) -> string:from_binary(v)?;
        None -> "miss"
    end,
    io:println(cached),

    board = zset_table:new(64, 65536)?,
    defer { _ = zset_table:close(board) },
    _ = zset_table:zadd(board, <<"node_a">>, 98.5)?,
    _ = zset_table:zadd(board, <<"node_b">>, 99.2)?,
    top = zset_table:zrevrange(board, 0, 0)?,
    if len(top) > 0 ->
        {winner, _} = clone(top[0]),
        winner_name = string:from_binary(winner)?,
        io:println(winner_name)
    end,
    Ok(due_jobs).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch26_ets_shared_tables.cer --json
cel run docs/tutorial/examples/ch26_ets_shared_tables.cer --no-io --json
```

实测结果：请注意我们虽然先插入了 `"due:1500"`（`job_2`）、后插入了 `"due:1250"`（`job_1`），`ordered_set_table:range` 返回的依然是严格按到期时刻排好序的 `["job_1", "job_2"]`！

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<Vec<String>,String>",
    "value": { "variant": "Ok", "value": ["job_1", "job_2"] }
  },
  "stdout": "1\nallow\nnode_b\n"
}
```

## 6. 动手推演挑战：字典序数字键前导零陷阱与 `zincrby` 动态逆转榜首

1. （极经典的工程踩坑题！）在 `ordered_set_table` 里，键是按**原始字节字典序**排列的。如果你偷懒没有对齐位数，往表里同时插入了 `<<"due:950">>`（3 位数）和 `<<"due:1250">>`（4 位数），在字节字典序里谁排在前面、谁排在后面？怎样设计时间戳二进制键才能保证字节序 100% 等于数值大小序？
2. 在 `zrevrange` 查询前加一行 `_ = zset_table:zincrby(board, <<"node_a">>, 1.5)?`，第三行打印的榜首节点会变成谁？

<details>
<summary>核对推导</summary>

1. **在 ASCII 字典序里，`'1'`（49）小于 `'9'`（57），所以 `<<"due:1250">>` 竟然会排在 `<<"due:950">>` 前面！** 一旦位数不等，十进制文本键的范围查询就会完全错乱！工业级正解有两种：① **直接采用大端序定长 64 位无符号整数拼键** `<<"due:", timestamp:64/big>>`（大端序二进制整数的字节字典序与数值大小序在 `0..u64::MAX` 全域 100% 严格一致，且比十进制文本省一半空间！）；② 若用文本键则必须固定宽度补前导零。
2. `node_a` 的分值经 `98.5 + 1.5` 升至 `100.0`，反超 `node_b` 的 `99.2`，`zrevrange(board, 0, 0)` 降序榜首立即变为 `"node_a"`。

</details>
