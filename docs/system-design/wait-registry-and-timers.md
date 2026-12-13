# 等待登记表、取消竞争与分层时间轮定时器

## 1. 概述

当 Actor 等待 I/O、远程 RPC、本地请求回复或定时器时，它必须立刻释放调度器 Worker，同时面对**四方并发竞争**：正常完成事件、超时/期限到期、显式取消、以及 VM 关闭。Cel 通过**分片等待登记表（`WaitRegistry`）**与**多 Worker 分片 4 级位图时间轮（`ShardedTimerService` / `HierarchicalWheel`）**来解决以下核心问题：

- 保证任意一次等待**最多且恰好产生一个终态赢家**，任务只会被重新调度一次；
- 在等待期间持有原始 `CodeImage` 引用（热更新时还支持通过 `ImageRebind` 原子重绑），防止挂起帧所依赖的代码映像被提前卸载；
- 消除高并发定时器场景下的全局锁与原子计数器热点，并在 Windows 上利用高分辨率可等待定时器避免默认 15.6ms 时钟粒度抖动。

---

## 2. 分片等待登记表（[wait_registry.rs](../../src/cel-nested-vm/src/wait_registry.rs)）

### 2.1 分片与票据编码

- **分片策略**：`shard_count_for_workers(workers)` 将分片数设为 `(workers * 2).next_power_of_two().clamp(2, 256)`（单 Worker 时为 1，上限 `MAX_SHARDS = 256`，占用票据低 `SHARD_BITS = 8` 位，单分片局部序列上限 `MAX_LOCAL_SEQ = u64::MAX >> 8`），全局总容量上限 `MAX_CAPACITY = 1_048_576`。
- **源类型分离索引（`Sources`）**：为了避免把 8 字节 `WaitSource::Timer(u64)` 强行拉宽到 `WaitSource::Rpc(u128)` 的 16 字节对齐，分片内使用两个独立的 `FastMap`：`timers: FastMap<u64, WaitTicket>` 与 `other: FastMap<WaitSource, WaitTicket>`；当映射缩容到 `len <= 1024 && capacity >= 65_536` 时自动 `shrink_to_fit()` 归还内存。

### 2.2 唯一赢家状态机与交付模型

每个等待项 `Registration` 持有来源、代码映像 `Arc<CodeImage>`、可调度任务 `Arc<dyn Runnable>`、期限与定时器句柄，并通过 `Phase` 在分片锁内实现**单赢家状态转移**：

```mermaid
stateDiagram-v2
    [*] --> Pending: "register() 分配 WaitTicket\n保留 CodeImage 引用"
    Pending --> Ready: "Io / Rpc / LocalReply / Packet4 / Timer / Deadline / Cancelled / Failed\n首个到达者胜出，仅调度一次 runnable"
    Ready --> Ready: "迟到事件 / 重复取消 / 迟到回调\n返回 AlreadySignalled 并安全丢弃载荷"
    Ready --> [*]: "take() 消费 WaitDelivery\n移交事件与 CodeImage 引用"
```

- **轻量化结果载荷（`WaitEvent`）**：
  - 本地定宽标量回复使用 `WaitEvent::LocalReply(LocalReply::Unit | I64 | U64 | Bool)`，零堆分配；
  - Reactor 零拷贝帧使用 `WaitEvent::Packet4(Packet4Reply::Frames(...) | Written(u64))`；
  - 每类事件均通过 `reply_bytes()` 精确计入分片的 `reply_bytes` 预算账本，防止大量未消费回复撑爆内存。
- **RPC 副作用阶段（`RpcEffectPhase`）**：针对远程 RPC 维护 `Unclaimed -> Claimed -> Submitting` 三态，防止取消与提交并发交叉时重复派发或漏释放。
- **热更新代码重绑（`ImageRebind`）**：热更新切换兼容代码版本时，可在锁住涉及分片的前提下批量把在途 `Registration.code` 原子替换为新 `Arc<CodeImage>`。

---

## 3. 4 级 64 槽位图分层时间轮（[wheel.rs](../../src/cel-timer/src/wheel.rs)）

`HierarchicalWheel<T>` 是一个纯内存、零额外指针分配的 4 级时间轮：

### 3.1 分级结构与覆盖范围

| 参数 | 值 | 说明 |
| --- | --- | --- |
| 层数 `LEVELS` | `4` | 4 级级联时间轮 |
| 每层槽数 `SLOTS` | `64` | 每层用单个 `u64` 位图（`bitmaps: [u64; 4]`）标记非空槽，找下一非空桶只需一次 `trailing_zeros` |
| 覆盖跨度 | $64^4 = 16{,}777{,}216\text{ ms} \approx 4.66\text{ 小时}$ | 超出范围的远期定时器挂入 `overflow_head`/`overflow_tail` 链表（桶号 `OVERFLOW_BUCKET = 256`） |
| 节点存储 | `NodeSlab<T>`（每块 `NODES_PER_CHUNK = 256`） | 分块稳定存储，扩容时**不移动已有节点**，配合 `free` 空闲链表与 `generation: u32` 实现带代次的 `TimerHandle(NonZeroU64)`，防止旧句柄误取消复用槽位 |

### 3.2 亚毫秒精确排序与惰性桶分类

时间轮槽位按毫秒分桶，但同一毫秒桶内可能存在多个亚毫秒级不同的 `Instant`（或同一时刻按插入序 `order: u64` 区分先后）。`HierarchicalWheel` 采用两项优化兼顾精确排序与 O(1) 插入：

- **桶内惰性有序分类（`bucket_order: [[AtomicU8; 64]; 4]`）**：插入时仅 O(1) 尾插双向链表；当查询最早到期或级联降级时，才惰性标注桶内元素是 `ASCENDING`（递增）、`DESCENDING`（递减）还是 `UNKNOWN_ORDER`，已排序桶可直接取首/尾而无需全桶扫描。
- **分层最小节点缓存（`earliest` / `bucket_min` / `overflow_min`）**：通过 `AtomicU32` 缓存全局和每桶的最早到期节点下标，使“查询下一次唤醒时刻”的常见路径达到 O(1)。

---

## 4. 多 Worker 分片定时服务（[sharded.rs](../../src/cel-timer/src/sharded.rs)）

为了在多核下消除单时间轮锁竞争，`ShardedTimerService` 为每个定时线程分配一个 `#[repr(align(64))]` 独占缓存行的 `WorkerShard`：

```mermaid
flowchart LR
    Callers["Actor / Worker 线程"] -->|"TLS LOCAL_SHARD 亲和路由"| Shard["WorkerShard (每片独立 Mutex + Wheel + DeadlineParker)"]
    Shard -->|"本地 leased_free > 0"| Fast["O(1) 本地分配槽位\n不碰全局原子变量"]
    Shard -->|"本地租约耗尽"| Lease["claim_global(LEASE_CHUNK=64)\n批量向 global_free 领 64 额度"]
    Lease -->|"全局为 0"| Steal["按分片顺序加锁从富余分片借额度"]
    Shard -->|"检查 WorkerSleep"| Wake{"new_deadline < ParkedUntil ?"}
    Wake -- "是 / ParkedInfinite" --> Notify["DeadlineParker.notify()"]
    Wake -- "否 / Awake" --> Skip["省去冗余 OS 唤醒"]
```

### 4.1 核心并发优化机制

1. **分块租约容量控制（`LEASE_CHUNK = 64`）**：
   - 全局总容量由 `global_free: AtomicUsize` 守护，每个分片维护本地 `leased_free`。
   - 稳态下注册/取消只改本地 `leased_free`，**完全不碰共享原子计数器**；本地用完时向全局一次申请 64 个额度，回收累积到 `LEASE_CHUNK * 2 = 128` 时再批量归还 64 个给全局；若全局为 0，按分片固定顺序加锁（防死锁）从其他富余分片借出额度，确保绝不超卖也不提前报 `TimerError::Full`。
2. **睡眠期限去重唤醒（`WorkerSleep`）**：
   - 每个定时线程记录自己的睡眠状态：`Awake`、`ParkedInfinite` 或 `ParkedUntil(Instant)`。
   - 新增定时器若比当前 `ParkedUntil` 更晚，直接入轮**不调用 OS 唤醒**，大幅减少高频定时插入时的系统调用风暴。
3. **零分配票据回调与批量触发（`FIRE_BATCH = 128`）**：
   - 支持 `TimerEntry::Ticket(u64)` 配合全局 `TicketHandler`（免去每个定时器 `Box<dyn FnOnce()>` 堆分配）；到期时按 128 条分批取出并在**释放分片锁后**执行回调，避免回调内注册/取消定时器导致重入死锁。
4. **跨平台高精度可中断睡眠（[clock.rs](../../src/cel-timer/src/clock.rs)）**：
   - `DeadlineParker` 在 Windows 上使用内核匿名自动重置事件（`CreateEventW`）+ 高分辨率可等待定时器（`CreateWaitableTimerExW(..., CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, ...)`）配合 `WaitForMultipleObjects`，突破 Windows 默认 15.6ms 定时器精度限制并保留先于 `wait` 到达的通知；非 Windows 平台使用 `Mutex<bool> + Condvar`。

---

## 5. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| 分片等待登记表 | [wait_registry.rs](../../src/cel-nested-vm/src/wait_registry.rs) | 256 分片票据、`Phase` 唯一赢家状态机、回复字节账本、`ImageRebind` |
| 登记条目存储 | [registrations.rs](../../src/cel-nested-vm/src/wait_registry/registrations.rs) | 分片内等待条目紧凑表结构 |
| 4 级位图时间轮 | [wheel.rs](../../src/cel-timer/src/wheel.rs) | `HierarchicalWheel`、`NodeSlab`、64 位位图、惰性桶序与亚毫秒排序 |
| 多 Worker 分片定时服务 | [sharded.rs](../../src/cel-timer/src/sharded.rs) | `ShardedTimerService`、`LEASE_CHUNK=64` 租约、`WorkerSleep` 去重唤醒 |
| 跨平台高精度 Parker | [clock.rs](../../src/cel-timer/src/clock.rs) | `DeadlineParker` 与 Windows 高分辨率可等待定时器实现 |
