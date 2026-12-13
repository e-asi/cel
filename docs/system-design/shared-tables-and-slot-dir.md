# 共享表（ETS / OrderedSet / Cache / ZSet）与资源槽目录底层实现

## 1. 概述

Cel 中跨 Actor 并发共享的数据结构由宿主运行域统一托管，分为两层：

1. **资源槽目录层（`SlotDirectory`，[slot_dir.rs](../../src/cel-nested-vm/src/concurrent/slot_dir.rs)）**：把 64 位带代次句柄无锁映射到具体表/锁/原子量实例，并在关闭或所有者退出时实现**读路径零阻塞与最后读者延迟释放**。
2. **共享表引擎层（`cel-table`）**：提供 6 种特化表存储——`Set`、`OrderedSet`、`Bag`、`DuplicateBag`、`CacheTable`、`ZSet`，全部基于 24 字节短键内联类型 `SmallBytes` 和分块原子配额租约（`ChunkedQuota` + `ShardLease`）构建。

---

## 2. 带代次资源槽目录：`SlotDirectory`（[slot_dir.rs](../../src/cel-nested-vm/src/concurrent/slot_dir.rs)）

### 2.1 句柄位布局与按需分页

```text
63                              16 15                0
+---------------------------------+------------------+
|      gen_tag (48 bit, >= 1)     |  slot (16 bit)   |
+---------------------------------+------------------+
```

- **容量与分页**：支持最多 `MAX_SLOTS = 65,536`（`1 << 16`）个并发资源槽，按每页 `PAGE_SIZE = 1024` 分为 64 页（`Box<[OnceLock<SlotPage<T>>]>`），仅在首次分配到该页时惰性初始化 `ArcSwapOption<SlotEntry<T>>` 数组。
- **无锁点查与代次校验**：`read(id)` 通过 `slot = id & 0xFFFF` 直接定位页内 `ArcSwapOption` 并调用 `.load()`，核对 `entry.id == id`（同时校验槽位与 48 位代次）。旧句柄绝不会误访问到复用同一槽位的新资源。
- **读路径稳定视图与最后读者析构**：
  - `SlotRead<T>` 包装 `arc_swap::Guard<Option<Arc<SlotEntry<T>>>>`，只保护当前观察到的条目，不阻塞其他槽位或后续代次的回收。
  - 关闭资源时置位 `closed: AtomicBool` 并从目录 `swap` 摘除；若仍有活跃读者持有 `Guard`，真正的大表析构回调 `cleanup: OnceLock<Cleanup<T>>` 会延迟到**最后一个读者释放 `SlotEntry` 的 `Drop`** 中执行，彻底避免在持有目录锁时析构百万行大表。
  - 进程关闭时通过 `Pending { count: Mutex<usize>, idle: Condvar }` 等待所有最后读者清理回调完成，而正常读路径完全不碰该锁。

---

## 3. 24 字节内联短键：`SmallBytes`（[small_bytes.rs](../../src/cel-table/src/small_bytes.rs)）

所有共享表统一使用 `SmallBytes` 存储键与值，编译期静态断言 `size_of::<SmallBytes>() == 24`：

```rust
pub const INLINE_CAP: usize = 15;
enum Repr {
    Inline { len: u8, buf: [u8; 15] }, // <= 15 字节：零堆分配（覆盖全部 8 字节 u64 键与短字符串）
    Heap(Arc<[u8]>),                   // > 15 字节：引用计数共享不可变切片，clone 为 O(1)
}
```

- **零分配点查**：实现 `Borrow<[u8]>` 并将 `Hash` / `Eq` / `Ord` 委托给 `[u8]`，使 `HashMap`、`IndexMap`、`BTreeMap` 可以直接用调用方传入的 `&[u8]` 切片完成查询，无需构造临时键对象。
- **与 JIT Binary 零拷贝对接**：`as_heap_arc()` 允许 Cranelift JIT 直接用 `CowBinary::ArcSlice` 零拷贝引用表中 `> 15` 字节的值。

---

## 4. 各类共享表的底层数据结构

### 4.1 `OrderedSetTable`：键范围动态分区 BTreeMap（[ordered_set.rs](../../src/cel-table/src/ordered_set.rs)）

```mermaid
flowchart TD
    Dir["有序分区目录 index: Vec<Arc<Partition>>\n(按 lower: SmallBytes 字典序升序)"]
    Dir --> P0["Partition 0\nlower = b\"\"\nRwLock<BTreeMap<SmallBytes, Row>>"]
    Dir --> P1["Partition 1\nlower = k1\nRwLock<BTreeMap<SmallBytes, Row>>"]
    Dir --> P2["Partition 2\nlower = k2\nRwLock<BTreeMap<SmallBytes, Row>>"]
```

- **小表单树，大表分裂**：初始仅 1 个 `root` 分区；当单分区行数超过 `SPLIT_ROWS = 16,384` 时，获取目录写锁执行结构性分裂，将 BTreeMap 按中位键一分为二；点操作仅需目录读锁 + 目标单分区锁，不重叠键区间的多 Actor 写入完全并行。
- **分区路由 TLS 缓存**：`partition(index, key)` 在 `thread_local! LAST` 中缓存上次命中的分区下标，并在当前目录读锁下校验上下界 `[index[i].lower, index[i+1].lower)`，顺序遍历与热点键访问无需重复二分查找。
- **单调版本租约与遍历预取**：每分区按 `VERSION_LEASE_CHUNK = 1024` 批量领取全局 CAS 版本号；顺序前/后向翻页（`next` / `prev`）利用线程局部 `NEXT_WALK_CACHE` / `PREV_WALK_CACHE`（绑定 `table_id` + `mutation_epoch`，每次预取最多 `WALK_PREFETCH = 64` 条且单行 `<= 256` 字节），大幅降低逐条遍历时的加锁次数。

### 4.2 `CacheTable`：分片 TTL + 采样近似 LRU（[cache.rs](../../src/cel-table/src/cache.rs)）

- **单分片紧凑存储**：每个 `CachePadded<RwLock<CacheShard>>` 内部采用 `IndexMap<SmallBytes, CacheEntry, FastBuildHasher>`，配合 `RawEntryApiV1` 单次哈希查找和 `swap_remove_index` 实现 $O(1)$ 随机采样与删除；当 `capacity >= 8192 && len <= 256` 时自动 `shrink_to_fit()`。
- **只读锁更新访问时间**：`CacheEntry` 含 `expires_at_ms: u64`（`0` 表示永不过期）与 `last_access_ms: AtomicU64`。`get()` 仅持分片**读锁**并用 `fetch_max` 单调更新 `last_access_ms`，不升级写锁。Linux 64 位下直接调用 `clock_gettime(CLOCK_MONOTONIC_COARSE)` 获取低开销单调毫秒时钟。
- **采样近似 LRU 与有界过期清理**：达到配额上限时，利用每分片内置的 Xorshift `rng_state` 随机采样 `SAMPLE_K = 5` 个稠密下标，淘汰最旧条目（跨分片淘汰重新加锁后会二次核验目标键）；`evict_expired()` 通过轮转游标 `expire_cursor` 控制单次调用的扫描预算。

### 4.3 `ZSetTable`：56 字节父链 Order-Statistic Treap + 单哈希索引（[zset.rs](../../src/cel-table/src/zset.rs)）

为了同时支持 $O(1)$ 的 `zscore` 以及 $O(\log N)$ 的 `zadd` / `zrem` / `zrank` / `zrevrank` / `zrange` / `zrange_by_score`，`ZSetTable` 在单块连续 Slab 上组合了两套结构：

- **56 字节紧凑 `TreapNode`**：存放在连续 `Vec<TreapNode>` 中，字段为 `score: OrderedScore`（拒绝 `NaN`，规范化 `-0.0 -> 0.0`）、`member: SmallBytes`、`priority: u64`、`size: u32`（子树大小，支持 $O(\log N)$ 排名查询）、`left: u32`、`right: u32`、`parent: u32`（精准填满对齐空洞，总计 56 字节）。
- **零重复键哈希索引**：`hashbrown::HashTable<u32>` 只存 Slab 下标 `u32`，比较和哈希直接回查 `slab[idx].member`，**完全不存第二份成员字节**。
- **无堆遍历栈（`RangeStack`）**：内联 `[MaybeUninit<(u32, usize, bool)>; 64]` 覆盖正常树高范围查询，零堆分配且免零初始化 `memset`，超深树自动溢出到 `overflow: Vec`。

### 4.4 `Bag` / `DuplicateBag`：三态桶自晋升（[bag.rs](../../src/cel-table/src/bag.rs)）

同键多值桶 `BagBucket` 按基数自动演进（`BagItems`）：

| 形态 | 适用场景 | 结构与特性 |
| --- | --- | --- |
| `One(SmallBytes)` | 键下只有 1 个值 | 直接内联，零 `Vec` 堆分配 |
| `List(Vec<SmallBytes>)` | 小多值桶或 `duplicate_bag` | 扁平向量线性扫描，缓存友好 |
| `Indexed(Box<IndexSet<SmallBytes, FastBuildHasher>>)` | 去重 `bag` 且元素数达到 `DEDUP_PROMOTE_THRESHOLD = 16` | $O(1)$ 判重、分页与删除 |

查询结果分页前严格按 `LookupBudget { max_items, max_bytes }`（默认 `max_items = 65_536`）预检，避免单个超大键的查询瞬间打爆调用方内存；所有移除或清空的条目均在释放分片锁后析构。

### 4.5 通用分块配额与锁外清理

所有分片表共享 `ChunkedQuota` + 每分片 `ShardLease`（`ROW_LEASE_CHUNK` / `BYTE_LEASE_CHUNK`）两级账本：稳态写入只修改分片本地租约，不争抢全局原子变量，同时严格保证跨分片并发总行数与总字节数绝不突破配额；`clear()` 按分片独立排空并在锁外释放。

---

## 5. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| 带代次资源槽目录 | [slot_dir.rs](../../src/cel-nested-vm/src/concurrent/slot_dir.rs) | 64K 分页 `ArcSwapOption` 槽、48 位代次、最后读者延迟析构 |
| 24 字节内联短键 | [small_bytes.rs](../../src/cel-table/src/small_bytes.rs) | 15B 内联 + `Arc<[u8]>` 与 `Borrow<[u8]>` 零分配查找 |
| 分区有序表 | [ordered_set.rs](../../src/cel-table/src/ordered_set.rs) | 16K 行动态分裂 BTreeMap、TLS 分区缓存与 `WalkCache` |
| 分片缓存表 | [cache.rs](../../src/cel-table/src/cache.rs) | 单调毫秒 TTL、读锁 `fetch_max` 与 `SAMPLE_K=5` 近似 LRU |
| 有序集合表 | [zset.rs](../../src/cel-table/src/zset.rs) | 56 字节父链 Order-Statistic Treap + `HashTable<u32>` 零重复键索引 |
| 多值集合表 | [bag.rs](../../src/cel-table/src/bag.rs) | `One`/`List`/`Indexed` 三态自晋升与 `LookupBudget` 预检 |
| ETS 四表封装 | [cel-table/src/ets/mod.rs](../../src/cel-table/src/ets/mod.rs) | `set` / `ordered_set` / `bag` / `duplicate_bag` 统一行与过滤接口 |
