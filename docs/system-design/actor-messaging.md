# Actor 消息收发、邮箱与寻址全链路

## 1. 概述

Cel 的 Actor 通信在设计上同时满足三个目标：**高并发多发送者吞吐、严格的单 Actor 回合串行状态一致性、以及低开销的本地/选择性接收**。一条消息从发送方发出到目标 Actor 完成状态提交并回复，依次经过寻址、准入、入箱、调度执行、选择性回复接收五个环节：

```mermaid
flowchart LR
    Sender["发送方 (Worker / 宿主)"] --> Dir["ActorDirectory\n64 分片 + 三态分页寻址"]
    Dir --> Fast{"本地空闲且支持同步直达?"}
    Fast -- "是" --> Leaf["直达路径 / Scalar Leaf\n免排队、当前 Worker 直接执行"]
    Fast -- "否" --> Admit["有界准入控制\n(条数 + 字节配额)"]
    Admit --> Inbox["MPSC 链式邮箱 (mpsc_inbox)\n延迟哨兵 + 节点回收 + 批量短链"]
    Inbox --> Sched["调度器唤醒目标 Actor"]
    Sched --> Turn["单活动回合串行执行\n暂存候选 state"]
    Turn --> Commit["正常返回: 提交 state & 投递回复\n故障/取消: 丢弃候选 state"]
    Commit --> RefMB["RefMailbox (选择性接收)\nO(1) 精确 Ref 摘链 + 两阶段 Claim"]
```

---

## 2. 分片分页寻址：`ActorDirectory`

[actor_directory.rs](../../src/cel-nested-vm/src/actor_directory.rs) 实现了分段分页的 Actor 实例目录 `Directory<T>`，保证 Actor ID 永远单调递增且旧 ID 绝不会指向复用位置的新 Actor，同时避免稀疏大 ID 造成内存爆炸：

- **两级寻址映射**：
  - 64 个独立分片（`SHARDS = 64`），每片一个 `RwLock<HashMap<u64, Page<T>>>`。
  - 连续 Actor ID 先按 `id & 63` 条带化打散到 64 个分片减少锁竞争，再将分片内局部编号 `local = id / 64` 按每页 64 槽（`PAGE_SLOTS = 64`）分组为 `(page = local / 64, slot = local % 64)`。
- **三态自适应页（`Page<T>`）**：
  - `One(u8, Arc<T>)`：仅 1 个活跃实例，零 `Vec`/数组分配；
  - `Sparse(Vec<(u8, Arc<T>)>)`：按 `slot` 排序的小向量，二分查找；
  - `Dense { slots: Box<[Option<Arc<T>>; 64]>, live: usize }`：下标 $O(1)$ 直接寻址。
  - **升降级迟滞阈值**：`Sparse` 达到 `PROMOTE = 24` 槽时晋升为 `Dense`；`Dense` 存活数降到 `DEMOTE = 8` 时降级回 `Sparse`（降至 1 退回 `One`，降至 0 直接从 `HashMap` 删除整页）。
- **锁外析构铁律**：`insert` 替换出的旧 `Arc` 与 `remove` 移除的 `Arc` 都在释放分片写锁之后再 `drop`，防止 Actor 析构回调 VM 代码导致重入死锁。

---

## 3. 无锁 MPSC 链式邮箱与紧凑入站载荷

### 3.1 `Ingress` 64 字节紧凑载荷（[scheduled_actor.rs](../../src/cel-nested-vm/src/scheduled_actor.rs)）

为了减少邮箱节点的内存占用和堆分配，入站消息枚举 `Ingress` 通过编译期静态断言强制约束在 **单个缓存行（`<= 64` 字节）** 内：

```rust
enum Ingress {
    Send(DirectMessage),                                     // 通用消息（仅覆盖默认选项时才 Box DirectExtra）
    SendU64 { handler: u32, value: u64 },                    // 单 u64 标量快速载荷
    SendScalars { handler: u32, meta: u32, values: [u64; 4] },// 最多 4 个标量/小结构体零堆分配内联
    SendFlat { handler: u32, payload: Box<FlatJitPayload> }, // 扁平 JIT 载荷
    Host(u64),                                               // 宿主/保留调用标记（实际调用留在 actor 锁下以便立即取消）
}
const _: () = assert!(std::mem::size_of::<Ingress>() <= 64);
```

### 3.2 MPSC 链式邮箱与无 ABA 节点回收（[mpsc_inbox.rs](../../src/cel-nested-vm/src/mpsc_inbox.rs)）

普通消息投递使用多生产者、单消费者链式队列：

- **延迟哨兵与非自旋消费**：空邮箱延迟分配哨兵节点；生产者采用 `head` 原子交换（`swap`）+ 链接发布（`next.store`）。调度器消费者遇到尚未完成链接发布的生产者时**绝不忙等自旋**，而是安全返回让出。
- **两级有界节点缓存（避免频繁 `alloc`/`dealloc` 且无 ABA）**：
  - 线程局部缓存 `NODE_POOL`（单线程上限 `NODE_POOL_CAP = 512`，单节点大小 `<= MAX_CACHED_NODE_BYTES = 4096`）。
  - 跨线程回收箱 `Recycle`：独占消费者销毁载荷 `ptr::drop_in_place` 后，将退役节点挂入局部 `pending` 链，每攒够 `RETURN_BATCH = 64` 个批量发布到 `returned: AtomicPtr<NodeHeader>`；生产者通过 `returned.swap(null, AcqRel)` **一次性取走整条链**，全程不做指针 CAS，从根本上杜绝 ABA 问题。
- **标量循环短链批量发布（`BoundSend`）**：对于已验证的标量发送循环且目标为无界邮箱时，首条消息仍立即唤醒目标，后续相同 `u64` 载荷最多暂存 64 条，通过 `push_unbounded_chain` 串成短链一次原子发布并触发一次 `schedule_inbox()`；接收端依然严格逐条执行并保留发送顺序。当队列近似长度 `>= 4096` 时置位 `congested` 触发背压让出。

---

## 4. 本地同步直达与标量叶子快速路径

当发送方与目标 Actor 处于同一 VM，且满足“目标空闲、可立即取得执行权、无更早排队消息、Handler 支持同步路径”时，调用方 Worker 直接在当前线程执行 Handler 并取得结果，省去入箱、调度唤醒和回复投递。

对于短小、无副作用、无循环的标量 Handler，[actor_scalar_leaf.rs](../../src/cel-nested-vm/src/actor_scalar_leaf.rs) 提供极速内联解释器：

- **准入硬阈值**：寄存器数 `<= 32`（`MAX_REGISTERS`）、指令数 `<= 32`（`MAX_OPERATIONS`）、基本块数 `<= 8`（`MAX_BLOCKS`）、CFG 必须无环（`acyclic` 位掩码拓扑判定）、内联燃料 `INLINE_FUEL = 64`，仅支持 `I64` / `U64` / `Bool` 标量运算（`StraightLine` 线性步骤表）。
- **安全回退**：任何算术溢出、除零或资源限制触发时，立即无副作用回退到普通 Handler 执行路径处理故障语义。

---

## 5. `Ref` 身份与 `RefMailbox` 选择性接收

### 5.1 24 字节不透明 `Reference`（[reference.rs](../../src/cel-mailbox/src/reference.rs)）

每个请求关联的 `Ref` 为 24 字节值类型 `Reference { incarnation: [u64; 2], serial: u64 }`：
- `incarnation`：进程启动时通过 `getrandom::fill` 生成的 128 位非零随机实例标识；
- `serial`：全局 `AtomicU64` 按 `SERIAL_BLOCK = 256` 批量分给线程局部 `SERIALS` 缓存，单调递增且在 `u64::MAX` 处显式返回 `RefError::Exhausted`，**绝不回绕复用**。

### 5.2 双入侵链 + 哈希索引的 `TaggedMailbox` / `RefMailbox`（[cel-mailbox/src/lib.rs](../../src/cel-mailbox/src/lib.rs)）

`RefMailbox<M>` 是 `TaggedMailbox<M, Reference>` 的特化，在**单把 `Mutex<Queue<M, K>>`** 下原子维护两套入侵式双向链表与两张 `FastBuildHasher` 哈希表：

```rust
struct Node<M, K> {
    tag: K,
    value: Option<M>,
    previous: Option<u64>, next: Option<u64>,         // 全局 FIFO 双向链
    tag_previous: Option<u64>, tag_next: Option<u64>, // 按 Ref/Tag 分组的 FIFO 双向链
}

struct Queue<M, K> {
    nodes: HashMap<u64, Node<M, K>, FastBuildHasher>, // sequence -> Node
    by_tag: HashMap<K, TagList, FastBuildHasher>,     // Ref/Tag -> { first, last, len }
    first: Option<u64>, last: Option<u64>,
    next_sequence: u64, closed: bool, capacity: usize, claimed: usize, waiters: usize,
}
```

- **期望 $O(1)$ 选择性接收**：按精确 `Ref` 接收时，直接查 `by_tag[ref].first` 定位队首 `sequence`，再在 `nodes` 中 $O(1)$ 摘除全局链与同 `Ref` 链，**绝不扫描无关消息，也绝不复制消息体**。
- **多 `Ref` 选择（`select` / `wait_any`）**：仅比较各候选 `Ref` 的 `TagList.first` 序号，取全局最早到达者，复杂度 $O(|\text{refs}|)$。
- **两阶段领取与无损回滚（`ReceiveClaim`）**：

```mermaid
stateDiagram-v2
    [*] --> Queued: "入箱 (分配单调 sequence)"
    Queued --> Claimed: "claim_tag() 取出载荷\n保留原节点/序号/容量槽"
    Claimed --> Detached: "commit() 等待表确认交付\n摘链并释放容量"
    Claimed --> Queued: "Drop (取消/编码错/背压)\n原位放回 value，顺序不变"
    Detached --> [*]
```

- **单批公平上限与安全析构**：单次批量接收上限 `MAX_RECEIVE_BATCH = 4096`，避免慢消费者长期霸占邮箱锁；`ReceiveClaim` 期间原子邮箱迁移（`handoff`）返回 `HandoffError::Busy`；所有用户载荷析构均在释放队列锁后执行。

---

## 6. 回合状态事务与服务策略

- **单活动回合串行化**：一个 Actor 同时只运行一个活动回合；回合中所有 `state` 修改写入候选副本，正常返回时原子提交并发布回复；运行时故障、取消或超时则直接丢弃候选状态。
- **控制面与业务面隔离**：`ServicePolicy` 区分可信 `control_handlers` 与带默认 `request_timeout` 的普通业务请求；有界邮箱在进入执行回合时释放排队字节、回合结束或取消丢弃时释放条数配额。

---

## 7. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| 分片分页 Actor 目录 | [actor_directory.rs](../../src/cel-nested-vm/src/actor_directory.rs) | 64 分片 + `One`/`Sparse`/`Dense` 自适应页寻址 |
| 无锁 MPSC 链式邮箱 | [mpsc_inbox.rs](../../src/cel-nested-vm/src/mpsc_inbox.rs) | 延迟哨兵、线程本地 + 批量 `Recycle` 无 ABA 节点复用 |
| 调度 Actor 与投递主链路 | [scheduled_actor.rs](../../src/cel-nested-vm/src/scheduled_actor.rs) | `Ingress` 64 字节载荷、`BoundSend` 短链发布、本地直达与准入 |
| 标量叶子快速执行器 | [actor_scalar_leaf.rs](../../src/cel-nested-vm/src/actor_scalar_leaf.rs) | 无环短标量 Handler 内联执行与回退 |
| 选择性接收邮箱 | [cel-mailbox/src/lib.rs](../../src/cel-mailbox/src/lib.rs) | `TaggedMailbox` / `RefMailbox` 双入侵链与 `ReceiveClaim` |
| 24 字节不透明 `Ref` | [cel-mailbox/src/reference.rs](../../src/cel-mailbox/src/reference.rs) | 128 位进程实例 ID + 256 批量 TLS 序号分配 |
| Ref Actor 集成与超时期限 | [ref_actor.rs](../../src/cel-nested-vm/src/ref_actor.rs) | `request`/`receive`/`post` 与通用 Ref 邮箱字节额度管理 |
