# Map（持久化有序 Map）底层实现

## 1. 概述与设计目标

Cel 语言内置的 `Map<K, V>`（也是标准库 [maps.cer](../../stdlib/std/maps.cer) 封装的底层类型）同时具备两项核心语义特性：

1. **保持插入顺序（Insertion-Ordered）**：遍历、推导式 `[k || k := v <- m]` 及按序下标访问都严格遵循键首次插入的顺序（类似 Python `dict` 或 Rust `IndexMap`），而非按键值大小排序（按键排序由共享表 `OrderedSet` 提供）。
2. **持久化数据结构（Persistent Data Structure / Copy-on-Write）**：这里的“持久化”不是写磁盘，而是指**结构共享与不可变快照语义**。当 Map 只有唯一所有者时支持零拷贝原位修改；当通过 `clone(m)` 保留了旧版本快照（例如函数式 API `maps:put` 或 Actor 回合内暂存候选 `state`）后再修改时，只复制被修改的路径节点，旧版本保持完好且与新版本共享未修改部分。

为了兼顾 VM 值语义与 JIT 热循环性能，Cel 在不同执行层为 `Map<K, V>` 提供了两套协同表示：

- **VM / MIR 值层（`OrderedMap`）**：实现在 [ordered_map.rs](../../src/celc-mir/src/ordered_map.rs)，采用三档自适应存储 + 8 路持久化基数树 + `Arc<Index>` 哈希/序索引。
- **Cranelift JIT 执行层（Arena Map）**：实现在 [cranelift_jit/map.rs](../../src/cel-nested-vm/src/cranelift_jit/map.rs)，采用按值形状特化的稠密表（`ScalarTable`、`MultiTable`、字符串键表等）+ 内联 8 项扁平快速路径，跨 JIT/VM 边界时与 `OrderedMap` 互转。

---

## 2. VM / MIR 层：`OrderedMap` 内存布局与三档表示

`OrderedMap` 本质上是一个可选的枚举指针包装，空 Map 不分配任何堆内存：

```rust
pub struct OrderedMap {
    repr: Option<MapRepr>,
}

enum MapRepr {
    Small(Arc<SmallOrderedMap>),
    Large(Arc<OrderedMapInner>),
}
```

### 2.1 三档自适应存储演进

| 档位 | 元素数量条件 | 底层表示 | 查找方式 | 特点与目的 |
| --- | --- | --- | --- | --- |
| **空表** | `0` | `repr: None` | 直接返回 `None` | 零堆分配 |
| **极小表（Small）** | `1..=4`（`SMALL_INLINE_CAP = 4`） | `Arc<SmallOrderedMap>` 内联 `[Option<(Value, Value)>; 4]` | 线性扫描 | 省去基数树节点与哈希表分配 |
| **未建索引大表（Large, 无 Index）** | `5..=8`（`SMALL_MAP_LIMIT = 8`） | `OrderedMapInner { entries: EntryTree, index: None }`（单叶子 `LeafNode`） | 扫描单个 8 槽叶子 | 避免小表建哈希表的开销 |
| **索引大表（Large, 有 Index）** | `> 8` | `OrderedMapInner { entries: EntryTree, index: Some(Arc<Index>) }` | 开放寻址线性探测哈希 | 摊还 $O(1)$ 查找 + $O(\log_8 N)$ 路径复制 |

状态迁移流程如下：

```mermaid
flowchart LR
    Empty["None (0 项)"] -->|"首次 put"| Small["SmallOrderedMap (1..=4 项内联数组)"]
    Small -->|"第 5 次插入"| LargeNoIdx["Large: 单 LeafNode (5..=8 项, index=None)"]
    LargeNoIdx -->|"第 9 次插入 (> SMALL_MAP_LIMIT)"| LargeIdx["Large: 8 路 EntryTree + Arc<Index>"]
    LargeIdx -->|"删除触发压缩且 len <= 8"| LargeNoIdx
```

### 2.2 8 路持久化基数树（`EntryTree`）

在大表模式下，键值对按插入位置顺序存储在 8 路持久化基数树中（代码常量 `RADIX_BITS = 3`、`RADIX_SIZE = 8`、`RADIX_MASK = 7`）：

- **`LeafNode`**：`len: u8` + `items: [Option<(Value, Value)>; 8]`。删除元素时并非立即搬移所有后续元素，而是将对应槽置为 `None`（留空洞），以保持其余元素的逻辑位置不变。
- **`BranchNode`**：`len: u8` + `children: [Option<EntryNode>; 8]`。
- **`EntryNode`**：`Leaf(Arc<LeafNode>)` 或 `Branch(Arc<BranchNode>)`，每个树节点都由 `Arc` 包裹，支持节点级结构共享。
- **`EntryTree`**：保存 `root: EntryNode`、`len: usize`（已分配槽位总数，含空洞）和 `shift: u32`（每增一层 `+3`）。当 `len == 8 << shift` 时，新建一个 `BranchNode` 作为新根并将旧根挂为第 0 个子节点。

### 2.3 哈希索引与 Fenwick Tree 序索引（`Index`）

超过 `SMALL_MAP_LIMIT = 8` 后，`OrderedMapInner.index` 持有 `Some(Arc<Index>)`：

```rust
struct Index {
    slots: Vec<u32>, // 开放寻址线性探测哈希槽
    order: Vec<u32>, // Fenwick Tree（树状数组），追踪非空条目数
    len: usize,      // 当前存活（未删除）键值对数量
}
```

- **哈希槽编码（`slots: Vec<u32>`）**：
  - `EMPTY = 0`：空槽；
  - `DELETED = u32::MAX`：墓碑（tombstone），探测时可记录首个墓碑供后续插入复用；
  - `entry = position as u32 + 1`：指向 `EntryTree` 中下标为 `position` 的槽位（加 1 避开 `EMPTY = 0`）。
  - 哈希函数使用进程全局 `OnceLock<RandomState>`，对 `MapKey` 哈希；对文本键支持 `get_text(&str)` 直接构造 `MapKey::Text(key)` 探测，无需临时分配 `Value::Text`。
  - 重建时槽数组容量取 `(len * 4).next_power_of_two()`（负载因子约 25%），确保探测长度极短。
- **Fenwick Tree（`order: Vec<u32>`）**：
  - 当没有发生删除（`index.len == entries.len()`）时，第 `ordinal` 个元素的树位置直接等于 `ordinal`，访问复杂度 $O(1)$。
  - 删除产生空洞后，`Index::position(ordinal)` 通过树状数组二进制倍增（Binary Lifting）在 $O(\log N)$ 时间内将逻辑序号 `ordinal` 映射回 `EntryTree` 的真实槽位下标 `pos`。
  - 顺序迭代 `MapIter` 则**完全不查 `Index`**，直接用固定深度为 12 的栈数组遍历 `EntryTree` 叶子并跳过 `None` 空洞，零堆分配完成顺序遍历。

---

## 3. 持久化（Copy-on-Write）触发机制与操作复杂度

`OrderedMap` 的持久化特性完全由运行时的 `Arc` 引用计数自动驱动：

```rust
pub fn is_unique(&self) -> bool {
    match self.repr.as_ref() {
        None => true,
        Some(MapRepr::Small(arc)) => Arc::strong_count(arc) == 1,
        Some(MapRepr::Large(arc)) => Arc::strong_count(arc) == 1,
    }
}
```

### 3.1 `clone` 与写入的触发流程

```mermaid
flowchart TD
    Write["map:put(k, v) / map:remove(k)"] --> CheckUnique{"Arc::strong_count == 1 ?"}
    CheckUnique -- "是（唯一所有权）" --> InPlace["Arc::make_mut 直接原位修改\n零节点复制"]
    CheckUnique -- "否（已 clone 共享快照）" --> CloneOuter["复制外层 OrderedMapInner\n旧快照指针保持不变"]
    CloneOuter --> Kind{"修改类型"}
    Kind -- "覆盖已有键" --> PathCopyOnly["EntryTree 仅路径复制 O(log_8 N) 个节点\nArc<Index> 完全共享不复制"]
    Kind -- "插入新键 / 删除键" --> PathCopyAndIdx["EntryTree 路径复制 O(log_8 N) 节点\nArc::make_mut 复制并更新 Index"]
```

- **`clone(m)` 成本为 $O(1)$**：仅递增最外层 `Arc` 的引用计数，不拷贝任何键值或索引。
- **覆盖已有键的极致共享**：当共享快照上更新一个**已存在的键**时，`put_probed_returning_old` 只调用 `self.entries.get_mut(position)`（沿路径对经过的 `Arc<BranchNode>` 和 `Arc<LeafNode>` 执行 `Arc::make_mut`），**根本不触碰 `self.index`**，因此哈希表和树状数组与旧快照 100% 共享。
- **两阶段探测与计费（`update_work` + `put_probed` / `remove_probed`）**：VM 在执行修改前先调用 `update_work` 预估探测步数（用于燃料/工作量计费）与是否需要分配内存，并将找到的 `(position, slot)` 传给 `put_probed` / `remove_probed`，避免做两次哈希探测。
- **自动压缩与重建（`rebuild`）触发条件**：
  - 插入新键前：`entries.len() * 2 >= index.slots.len()`（总槽位达到哈希表一半）；
  - 跨越小表阈值：`index.is_none()` 且插入后 `entries.len() > SMALL_MAP_LIMIT`；
  - 删除后空洞过多：`index.len * 2 <= entries.len()`（存活条目降到总槽位一半及以下），触发 `compact_from()` 清除所有空洞并重建紧凑的 `EntryTree` 与 `Index`（若存活数 `<= 8` 则释放 `Index` 退回无索引单叶模式）。

### 3.2 `PartialEq` 快速路径

两个 `OrderedMap` 判等时，如果底层指向同一个 `Arc`（`Arc::ptr_eq`），直接返回 `true`（$O(1)$）；否则比较长度并按序逐项比较。

---

## 4. Cranelift JIT 层：Arena Map 与形状特化

在 Tier 1 Cranelift JIT 热代码路径中，操作 `Value` 枚举与 `Arc` 树节点会带来不必要的装箱与引用计数开销。因此 JIT 在 [cranelift_jit/map.rs](../../src/cel-nested-vm/src/cranelift_jit/map.rs) 中维护了托管在 `JitContext` Arena 内的特化 Map 表示：

### 4.1 按键值槽宽特化的存储结构

| 类型 | 适用场景 | 内部结构 | 关键优化 |
| --- | --- | --- | --- |
| `ScalarTable` | `key_slots == 1, val_slots == 1`（如 `Map<u64, u64>`、`Map<atom, i64>`） | `flat: [[u64; 2]; 8]` + `flat_len: u64` + `OrderedTable<u64, u64>` | `<= 8` 项时 JIT 机器码可直接通过 `ScalarMapHeader { ptr, len }` 线性扫描扁平数组，甚至免去 Rust FFI 回调 |
| `MultiTable` | 通用多槽键值（如 `Map<atom, Term>`、`Map<u64, Option<u64>>`） | `flat1x2: [[u64; 3]; 8]` + `flat1x2_len: u8` + `OrderedTable<SmallSlots, SmallSlots>` | 对 `1 槽键 + 2 槽值` 且 `<= 8` 项走内联扁平数组；超过 8 项自动溢出到 `OrderedTable` |
| 字符串键 Map | `Map<String, V>` | 使用 `MapString<'a>` 作为键的 `OrderedTable` | 区分 `MapString::Const(&'a str, u64)` 与 `Owned(Box<str>)`，编译期常量字符串直接借用 `CompiledProgram::const_texts` 并携带 `CONST_TEXT_TAG` 句柄，零堆分配 |

### 4.2 `SmallSlots` 与 `OrderedTable`

- **`SmallSlots`**：最多 4 个 `u64` 字内联存储（`Inline { len: u8, data: [u64; 4] }`），覆盖原子、标量、`Option`、`Result`、`Term` 和小结构体；超过 4 个字才退化到 `Heap(Box<[u64]>)`。
- **`OrderedTable<K, V>`**：底层采用稠密条目向量 `entries: Vec<Option<(K, V)>>` + `FastBuildHasher` 哈希索引，保持与 VM `OrderedMap` 完全一致的插入顺序语义，并通过打包游标 `pack_cursor(rank, start)` 加速顺序迭代。
- **边界互转**：当 Map 进入或离开 JIT 调用帧（例如作为函数参数、返回值、或存入 Actor 状态）时，由值桥在 `OrderedMap` 与 JIT Arena Map 之间完成无损转换，保持插入顺序与键唯一性不变。

---

## 5. 标准库 `maps.cer` 与原语的分工

[maps.cer](../../stdlib/std/maps.cer) 是纯 `.cer` 编写的标准库模块，完全运行在 Cranelift JIT 上：

- **原地修改原语**：`map:put(m, k, v)`、`map:remove(m, k)` 面向拥有所有权的局部变量，配合 `is_unique()` 实现零拷贝原地更新。
- **函数式不可变 API**：`maps:put(k, v, m)`、`maps:remove(k, m)`、`maps:merge(a, b)` 内部均先执行 `out = clone(m)` 再调用 `map:put` / `map:remove`。在 VM 层借助 `OrderedMap` 的 `Arc` 共享 + 路径复制避免全量拷贝；在编译器端若发现原 `m` 不再使用，还可结合 [clone_elision.rs](../../src/celc-mir/src/clone_elision.rs) 进一步消除多余克隆。

---

## 6. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| VM 持久化有序 Map | [ordered_map.rs](../../src/celc-mir/src/ordered_map.rs) | `OrderedMap`、`SmallOrderedMap`、8 路 `EntryTree`、开放寻址 + Fenwick Tree `Index`、`MapIter` |
| JIT Arena Map 运行时 | [cranelift_jit/map.rs](../../src/cel-nested-vm/src/cranelift_jit/map.rs) | `ScalarTable`、`MultiTable`、`SmallSlots`、`MapString` 与 JIT 辅助函数 |
| 标准库 `maps` 封装 | [maps.cer](../../stdlib/std/maps.cer) | 仿 Erlang 风格的不可变 `maps:*` API |
| Map 键校验与哈希类型 | [sum_layout.rs](../../src/celc-mir/src/sum_layout.rs) | `MapKey` 定义与合法键类型校验 `map_key()` |
