# 值表示与聚合类型实现（Scalar、Tuple、Struct、Enum、Atom、Heap）

## 1. 概述

Cel 语言的值系统在编译器前端（`celc-parser`）、中端 MIR（`celc-mir`）、字节码虚拟机与 Cranelift Tier 1 JIT（`cel-nested-vm`）以及 LLVM AOT 运行时（`cel-value-runtime`）之间共享同一套**有界、编译器自持（compiler-owned）的规范类型形状与布局规划器** `ValueShape`。

核心设计原则如下：

1. **无哨兵整数（No Sentinel Integers）**：`Option<T>`、`Result<T, E>` 与用户定义 `Enum` 一律使用独立的判别字节（discriminant）存储 tag，完整保留标量载荷的全部位宽，绝不用特殊整数编码 `None`/`Err`。
2. **所有布局与资源显式有界**：类型嵌套深度、内联字节大小、堆容器元素数与字节数均通过 `celc_parser::value_limits` 统一约束并在启动时 fail-closed 校验。
3. **按执行层特化表示，按边界严格校验**：
   - 解释器 / MIR 层使用类型化逻辑值树 `Value`（辅以 `SharedVec` / `SharedBytes` 写时复制容器与 `RecordLayout` 标量行打包）。
   - Cranelift JIT 层将所有值拍平为 `u64` 槽位数组（`Slots`），并在调用局部 Arena 中管理 `Heap<T>`/`Owned<T>` 与紧凑 cons 单元。
   - LLVM AOT 层采用 C 风格对齐的内联字节布局与统一 **24 字节头（refs / len / cap）** 堆块，通过 `cel-value-runtime` 与宿主/VM 桥接。
4. **命名空间隔离与能力安全**：VM 进程内单元句柄强制置位 bit 63（`CELL_HANDLE_TAG = 1 << 63`）并混入进程秘密 `cell_nonce()`，与用户态原生指针严格不相交；`Heap<T>`/`Owned<T>` 禁止携带能力句柄或回调。

---

## 2. 核心数据结构与内存布局

### 2.1 `ValueShape` 与 `Layout` 规划器

定义于 [sum_layout.rs](../../src/celc-mir/src/sum_layout.rs) 的 `ValueShape` 枚举描述了 Cel 中所有可布局的值类型，并通过 `ValueShape::layout()` 生成统一的 `Layout { size, align, tag_offset, payload_offset }`：

| `ValueShape` 变体 | 对应语言类型 | `size` (B) | `align` (B) | `llvm_storage_type()` | `is_copy_value` | `contains_heap` |
| --- | --- | --- | --- | --- | --- | --- |
| `I64` / `U64` | `i64` / `u64` | 8 | 8 | `i64` | `true` | `false` |
| `Narrow(kind)` | `i8`/`i16`/`i32`/`u8`/`u16`/`u32` | `bits / 8` | `bits / 8` | `i{bits}` | `true` | `false` |
| `Wide(kind)` | `i128` / `u128` | 16 | 8 | `i128` | `true` | `false` |
| `Float(kind)` | `f32` / `f64` | 4 / 8 | 4 / 8 | `float` / `double` | `true` | `false` |
| `Char` | `char` | 4 | 4 | `i32` | `true` | `false` |
| `Bool` | `bool` | 1 | 1 | `i8` | `true` | `false` |
| `Text` | 遗留内联定长文本 | `8 + 240 = 248` | 8 | `[248 x i8]` | `false` | `false` |
| `HeapText` | `String` / `string` / `Text` | 8 | 8 | `ptr` | `false` | `true` |
| `Atom` | `atom` | 8 | 8 | `ptr`（LLVM ABI） | `true` | `true`（注1） |
| `Binary` | `Binary` | 8 | 8 | `ptr` | `false` | `true` |
| `Vector(T)` / `Slice(T)` / `Map(Entry)` | `Vec<T>` / `Slice<T>` / `Map<K,V>` | 8 | 8 | `ptr` | `false` | `true` |
| `Array(T, N)` | `Array<T, N>` | `N * size(T)` | `align(T)` | `[{size} x i8]` | 同 `T`（且要求 `T` 为非零 `Copy`） | 同 `T` |
| `Struct { name, fields }` | `struct` / Tuple / `Json` | 按字段声明顺序对齐后向上取整到 `align` | `max(align(field))` | `[{size} x i8]` | 非 `Owned` 载体且全部字段 `Copy` | 任一字段含堆 |
| `Option(T)` / `Result(T, E)` | `Option<T>` / `Result<T, E>` | `round_up(payload_offset + max_payload, align)` | `max(1, align(payloads))` | `{ i8, [N x i64] }` 或 `{ i8, [N x i8] }` | 所有变体 `Copy` | 任一变体含堆 |
| `Enum { name, variants }` | `enum` | `round_up(payload_offset + max_payload, align)` | `max(tag_bytes, align(payloads))` | `[{size} x i8]` | 所有变体 `Copy` | 任一变体含堆 |

> **注 1**：`Atom` 在逻辑 VM 和 Cranelift JIT 中是 8 字节无堆引用的 `Copy` 值（`AtomId`），但在独立静态 LLVM 镜像 ABI 中仍以带 24 字节头的 UTF-8 名称缓冲区传递，因此 `contains_heap()` 返回 `true` 以保留原生 retain/release。
>
> **注 2**：`Json` 在 `ValueShape::parse_with_defs()` 中解析为单字段结构体 `Struct { name: "Json", fields: [("__encoded_json", HeapText)] }`；`Map<K, V>` 解析为 `Map(Struct { name: "__cel_map_entry", fields: [("key", K), ("value", V)] })`。

#### 资源与布局预算常量（[value_limits.rs](../../src/celc-parser/src/value_limits.rs)）

| 常量 / 环境变量 | 默认值 | 上限 | 作用 |
| --- | --- | --- | --- |
| `DEFAULT_MAX_INLINE_BYTES` (`CEL_MAX_INLINE_BYTES`) | 1 MiB (`1024 * 1024`) | `i32::MAX` | 单个内联聚合（Struct/Enum/Array）最大字节数 |
| `DEFAULT_MAX_NATIVE_STACK_BYTES` (`CEL_MAX_NATIVE_STACK_BYTES`) | 256 KiB | `i32::MAX` | 原生栈帧内联分配预算 |
| `DEFAULT_MAX_HEAP_BYTES` (`CEL_MAX_HEAP_BYTES`) | `isize::MAX - 24` | `isize::MAX - 24` | 堆容器默认无人工 16 MiB 限制（预留 24 字节头） |
| `DEFAULT_MAX_CONTAINER_ITEMS` (`CEL_MAX_CONTAINER_ITEMS`) | `isize::MAX` | `isize::MAX` | 容器元素数量上限 |
| `DEFAULT_MAX_TYPE_DEPTH` (`CEL_MAX_TYPE_DEPTH`) | 256 | 4096 | 递归类型形状展开最大深度 |
| `DEFAULT_MAX_WIRE_DESCRIPTOR_BYTES` | 4 MiB | `u32::MAX` | `Heap` 内建函数名中 JSON schema 编码上限 |

### 2.2 逻辑值树 `Value` 与 CoW 容器基元

在 MIR 解释器与跨层桥接中，逻辑值统一表示为 `sum_layout::Value`：

```rust
pub enum Value {
    I64(i64), U64(u64), Owned(OwnedHandle), Wide(WideValue), Float(FloatValue),
    Bool(bool), Char(char), Text(String), Atom(AtomId),
    Array(Vec<Value>), Slice(Vec<Value>),
    Vector { elements: SharedVec, capacity: usize },
    Map(OrderedMap), Bytes(SharedBytes),
    None, Some(Box<Value>), Ok(Box<Value>), Err(Box<Value>),
    Record(Vec<Value>),
    Variant { tag: u32, payload: Option<Box<Value>> },
}
```

- **`SharedVec(Option<Arc<Vec<Value>>>)`**：空向量（`len == 0 && cap == 0`）不分配堆内存（`None`）；克隆为 $O(1)$ 的 `Arc::clone`；写入通过 `Arc::make_mut` 实现写时复制（唯一所有者 `Arc::strong_count == 1` 时原位修改）。
- **`SharedBytes(ByteStorage)`**：为 Actor 消息与 VM 帧共享字节而设计，底层有 4 种存储形态：
  1. `Vector(Arc<Vec<u8>>)`：常规可变 CoW 缓冲区。
  2. `Word(Arc<FrozenBytes<[u8; 8]>>)`：8 字节冻结定长词。
  3. `Snapshot(Arc<FrozenBytes<Arc<[u8]>>>)`：冻结快照切片，仅在 `as_arc()`/`make_mut()` 时通过 `OnceLock` 惰性物化为 `Arc<Vec<u8>>`。
  4. `BatchSlice { batch: Arc<SharedBatch>, index: u32 }`：批量共享同一底层 slab；`from_batch_arc()` 中带有**防内存钉死（pin）启发式**——若单个切片长度 `< capacity.div_ceil(64)` 或总共享字节 `< capacity.div_ceil(8)`，则直接拷贝为独立 `Vec<u8>`，避免保留一个极小切片而钉住整块 socket slab。

### 2.3 Tuple 与 Struct / Record 的降级与访问

#### 1. 前端降级（[tuples.rs](../../src/celc-parser/src/tuples.rs)、[record_lowering.rs](../../src/celc-parser/src/record_lowering.rs)）

- **Tuple 降级为匿名 Struct**：Cel 中的元组 `{T0, T1, ...}` 要求至少 1 个字段，在解析阶段直接构造 `Type { name: TUPLE_TYPE, arguments }` 与 `Expr::Record { name: TUPLE_TYPE, fields }`，字段名由 `celc_parser::tuple_field(arity, index)` 生成。在 `ValueShape` 中 `ValueShape::is_tuple()` 仅检查 `Struct.name == TUPLE_TYPE`，因此 Tuple 与 Struct 共享同一套内存对齐与字段偏移计算（`field_slots()` / `field_slot()`）。
- **字段默认值助手**：`materialize_defaults()` 为带默认值的结构体字段生成私有零参函数 `{StructName}__cel_default_field_{index}`，而非直接把默认值 AST 拼接到调用点；若默认值是纯标量/字符串字面量且无泛型参数，`finalize_records()` 会直接内联该字面量，否则生成函数调用，并通过 Kahn 拓扑排序（`validate_cycles()`）拒绝循环默认字段依赖。
- **Record Update（`Point { x: 1, ..p }`）降级**：
  - 非泛型结构体：展开为 `Expr::Case` 绑定块，先按声明类型求值显式更新字段（`__cel_update_{id}_{i}`）与基础记录（`{TUPLE_BINDING_PREFIX}update_{id}`），再逐字段构造完整 `Expr::Record`。
  - 泛型结构体：按 `(struct_name, updated_field_indices)` 缓存生成私有适配器函数 `__cel_record_update_{n}`，使泛型参数可由 `base` 表达式统一推导。

#### 2. 字节码 VM 的标量 Struct 紧凑行优化（[eval_bytecode/records.rs](../../src/cel-nested-vm/src/eval_bytecode/records.rs)）

对于**仅含 1~4 个纯标量字段**的结构体（`MAX_FIELDS = 4`），字节码 VM 寄存器将其识别为 `Layout::Record(RecordLayout)` 或 `Layout::Vector(RecordLayout)`：

- 单条记录直接打包为定长行 `type Row = [u64; 4]`（`ROW_BYTES = 32`），以 `Stored::Record(Row)` 存储，省去 `Value::Record(Vec<Value>)` 的堆分配。
- `Vec<SmallStruct>` 以 `Stored::Records(RecordBuffer { rows: Vec<Row>, capacity })` 连续数组存储，大幅提升缓存局部性；仅在跨出边界时通过 `to_value()` 惰性物化为 `Value::Record` / `Value::Vector`。

### 2.4 Enum（Sum Type）的 tag + payload 布局与浅层原生路径

#### 1. 通用布局规则（[sum_layout.rs](../../src/celc-mir/src/sum_layout.rs)）

`ValueShape::layout()` 通过统一的 `tagged(tag_bytes, payloads)` 规划器计算所有 Sum Type 的布局：

- **Tag 宽度与编码**：
  - `Option<T>`：`tag_bytes = 1`，`None => 0`，`Some => 1`。
  - `Result<T, E>`：`tag_bytes = 1`，`Ok => 0`，`Err => 1`。
  - `Enum`：变体数 $\le 256$ 时 `tag_bytes = 1`，$> 256$ 时 `tag_bytes = 4`（`u32`），tag 为声明顺序索引 `0..variants.len()`。
- **对齐与偏移**：
  - `tag_offset = Some(0)`。
  - `align = max(tag_bytes, max(payload.align))`。
  - `payload_offset = Some(round_up(tag_bytes, align))`。
  - `size = round_up(payload_offset + max(payload.size), align)`。
- **无载荷变体**：如 `Option::None` 或无载荷 Enum 变体，虽然外层存储仍占用固定 `size`，但 `variant_slot()` 返回 `payload: None, payload_offset: None`，严禁读取非活跃载荷字节。

#### 2. 浅层原生 Tagged MIR 路径（[tagged.rs](../../src/celc-mir/src/tagged.rs)）

针对同步、非泛型、仅含 `i64`/`u64`/`bool` 及其浅层 `Option<Scalar>`/`Result<Scalar, Scalar>` 的函数，`celc-mir::tagged` 提供了一条独立的 SSA CFG 降级路径：

- 指令集包含显式 `Op::Make`、`Op::IsTag`、`Op::Payload` 以及显式前向 `Op::Phi`（在 `if`/`match`/循环头处合并，并按词法变量名排序以保证编译确定性）。
- `?`（`try`）操作符直接降级为 `Op::IsTag` + `Exit::Branch`：失败分支构造外层 `None` 或提取 `Err` 载荷后 `Exit::Return` 提前返回，成功分支执行 `Op::Payload` 解包。
- `Sum::value_shape()` 复用 `sum_layout::ValueShape`，确保浅层快速路径与通用递归布局完全一致。

### 2.5 `Atom` 驻留表（[atom.rs](../../src/celc-mir/src/atom.rs)）

`AtomId` 是进程内全局唯一、不可移动、永不回收的 8 字节非零机器字：

```rust
#[repr(transparent)]
pub struct AtomId(NonZeroU64);
```

#### 位段编码布局（64 bits）

| 位区间 | 位数 | 常量 / 含义 | 说明 |
| --- | --- | --- | --- |
| `0..=5` | 6 | `SHARD_BITS = 6` (`SHARDS = 64`) | 分片号（由 `RandomState::hash_one(name) & 63` 选定） |
| `6..=37` | 32 | `INDEX_BITS = 32` (`INDEX_MASK = 0xFFFF_FFFF`) | 分片内 1-based 索引 `at + 1`（保证整个 `AtomId` 非零） |
| `38..=45` | 8 | `LEN_SHIFT = 38` | 缓存 UTF-8 字节长度（0..=255，`MAX_ATOM_BYTES = 255`） |
| `46..=63` | 18 | 必须为 `0` | 高位校验位，`from_raw()` 拒绝任何非零高位 |

#### 并发驻留与无锁反向查找

- **写入路径（`try_intern`）**：先读锁查 `Shard.forward: RwLock<Forward>`；未命中则取写锁二次检查，通过全局 `AtomicUsize` CAS 准入（默认配额 `DEFAULT_MAX_ATOMS = 1_048_576`，可在首次访问前经 `configure_limit()` 冻结，最大不超过 `MAX_REPRESENTABLE_ATOMS = (2^32 - 1) * 64`）。字符串通过 `Box::leak(owned.into_boxed_str())` 永久驻留。
- **4 级 256 路稀疏基数目录（`Root -> Level2 -> Level1 -> NamePage`）**：每级为 `Box<[OnceLock<...>; 256]>`，按需分配页。**反向查找 `as_str()` 完全无锁**，直接按 `(index >> 24) & 255`、`(index >> 16) & 255`、`(index >> 8) & 255`、`index & 255` 四次 `OnceLock::get()` 定位 `&'static str`，且 `from_raw()` 会校验高位为 0、槽位有效且长度与缓存的 8-bit 长度一致。
- **跨进程/跨镜像约束**：`AtomId` 仅限本进程有效，序列化或跨 LLVM 镜像 ABI 必须传递 UTF-8 名称。

### 2.6 `Heap<T>` 与 `Owned<T>` 的多后端实现

Cel 中 `Heap<T>`（可冻结/跨边界携带）和 `Owned<T>`（进程内线性/引用计数句柄）用于打破递归类型的内联大小限制。

#### 1. 编译器载体降级（[heap.rs](../../src/celc-mir/src/heap.rs)）

- **纯数据约束**：`heap::identity()` 递归遍历可达类型图，明确拒绝 `Fn`、`Shared`、`ActorRef`、`MonitorRef`、`ChildRef`、`RemoteRef`、`RemoteMonitorRef`、`Ref` 及 `__cel_local_`/`__cel_shared_`/`__cel_fn_`/`__cel_callable_` 前缀类型。
- **双路 FNV-1a 128-bit 模式哈希**：对完整可达类型描述计算双 64-bit FNV-1a 摘要，生成匿名载体结构体：
  - `Heap<T>` 降级为 `struct __cel_heap_{a:016x}{b:016x} { __cel_heap_bytes: Binary }`
  - `Owned<T>` 降级为 `struct __cel_owned_{a:016x}{b:016x} { __cel_heap_bytes: u64 }`（刻意设为 `u64` 而非 `Binary`，使其不进入 `contains_heap()`，消除外层聚合的引用计数流量）
- **编解码内建名**：[heap_codec.rs](../../src/celc-mir/src/heap_codec.rs) 将 `ValueShape` 序列化为紧凑 JSON 并十六进制编码到内建函数名中（前缀 `__cel_heap_wire_pack_` / `__cel_heap_wire_unpack_` / `__cel_owned_pack_` / `__cel_owned_unpack_`），`Prepared::new()` 解析并计算 16 字节 `descriptor_digest` 作为运行时类型印记。

#### 2. 进程内 VM 单元表与代次防 ABA（[heap_codec.rs](../../src/celc-mir/src/heap_codec.rs)）

VM 为 `Owned<T>`（`CellKind::Owned`）和惰性 `Heap<T>`（`CellKind::LazyHeap`）维护 16 个 64 字节缓存行对齐的分片表（`PaddedCellShard(Mutex<CellTable>)`，`CELL_SHARDS = 16`）：

- **句柄编码（`encode_handle` / `decode_handle`）**：
  - `raw_index = (index << 4) | shard`，`slot = raw_index + 1`（上限 `MAX_CELL_SLOT = 1 << 31`）。
  - `payload = ((generation & ((1 << 30) - 1)) << 32) | (slot & 0xFFFF_FFFF)`（30-bit 代次 `1..=0x3FFF_FFFF`，32-bit 槽位）。
  - `handle = CELL_HANDLE_TAG | (payload ^ cell_nonce())`，其中 `CELL_HANDLE_TAG = 1 << 63`，`cell_nonce()` 是进程启动时结合 PID 与纳秒时间戳哈希并强制置位 bit 62 的随机混淆值，防止外部猜测或伪造句柄。
- **代次递增与永久退役**：当 `OwnedCell.refs`（上限 `i64::MAX`）原子递减至 0 时，槽位 `cell.take()` 被清空；若 `generation < MAX_GENERATION`，则 `generation += 1` 并压入 `free` 空闲表；若代次耗尽，则将 `generation` 置 `0` **永久退役该槽位**，彻底杜绝 ABA 回绕。
- **RAII 与迭代析构**：`OwnedHandle(u64)` 实现 `Clone`（原子 retain）与 `Drop`（调用 `owned_release_raw()`）。`owned_release_raw()` 使用线程本地 `ACTIVE` 标志和 `QUEUE: Vec<u64>`，将深层嵌套链表的级联释放转化为迭代循环，避免 Rust 调用栈溢出和分片锁重入。
- **唯一所有者零拷贝解包**：`cell_take_or_clone()` 在持锁状态下若观察到 `cell.refs == 1`，直接回收槽位、`std::mem::forget(handle)` 并通过 `Arc::try_unwrap` 零拷贝移出 `OwnedCell.value`。
- **惰性物化**：`CellKind::LazyHeap` 在进程内不立即序列化为字节，直到跨边界时由 `materialize_heap_bytes()`（带 `MAX_MATERIALIZE_DEPTH = 4096` 深度保护）编码为与 eager 路径逐位一致的 wire 字节。

#### 3. Cranelift JIT 单元 Arena 与 Host Heap 桥（[heap_cells.rs](../../src/cel-nested-vm/src/cranelift_jit/heap_cells.rs)、[host_heap.rs](../../src/cel-nested-vm/src/cranelift_jit/host_heap.rs)）

- **纯 JIT 内部 Arena（`Cells`）**：
  - 普通小单元（$\le 4$ 个 `u64` 槽位，`INLINE_WORDS = 4`）直接存放在扁平数组 `inline_data: Vec<[u64; 4]>` + `meta: Vec<u8>`（`META_INLINE_HEAP=0`, `META_INLINE_OWNED=1`, `META_WIDE_HEAP=2`, `META_WIDE_OWNED=3`），指针/长度/容量镜像到 `JitContext`，使 Cranelift IR 可以几条指令直接内联 pack/unpack。
  - 超宽单元（$> 4$ 槽）将载荷写入 `ctx.heap_cell_words`，在 `inline_data` 中记录 `[start, len, 0, 0]`。
  - 链表节点特化为 16 字节紧凑 cons 单元 `cons_data: Vec<[u64; 2]>`，句柄以 `CONS_HANDLE_BIT = 1 << 63` 标记字节偏移（`CONS_HANDLE_BIT | 0` 为 `Nil` 哨兵 `[0, 0]`）。
  - 线程本地 `CELL_POOL` 池化复用容量 $\le 65536$ 的缓冲区；对于被证明不逃逸 `Heap` 句柄的函数，退出时调用 `jit_heap_rewind()` 直接回滚 `heap_cells_len` 与 `cons_bytes_len`，实现近零开销的栈式区域回收。
- **跨 VM 边界的 Host Heap（`host_heap.rs`）**：
  - 当编译入口 ABI 携带 VM 堆值时，采用 `FastHostCell { meta: u64, words: [u64; 3] }`（`FAST_MAX_WORDS = 3`）数组 + `host_vm_cells: HashMap<usize, Value>` 回退表。
  - 若载荷为纯标量/载体且宽度 $\le 3$ 槽（或 4 槽单字节 tag 的紧凑 Sum，此时将 tag 压入 `meta` 的 `bits 24..31`），则直接走快速槽位读写；导出到 VM 时在 `export()` 中惰性执行 `entry.prepared.execute_lazy()`。

#### 4. LLVM AOT 快速本地快照（[heap_fast.rs](../../src/cel-value-runtime/src/heap_fast.rs)）

在未开启计量器（`!meter::is_active()`）且 `CEL_HEAP_FAST` 未关闭时，LLVM AOT 的 `cel_heap_codec_v1` / `cel_heap_alloc_site_v1` 跳过 wire 序列化，直接分配带 16 字节前置头的本地快照块：

```text
[-16..-8]  Prefix.plan: &'static Plan      (含 16B digest、layout size、children 列表)
[-8..0]    Prefix.destroy: extern "C" fn(*mut u8)  (LLVM release 助手在 header - 8 处读取)
[0..8]     refs: AtomicU64                 (SNAPSHOT (1 << 63) | refcount)
[8..16]    len:  u64                       (plan.size)
[16..24]   cap:  u64                       (plan.size)
[24..]     payload: [u8; plan.size]        (与 LLVM 内存布局逐字节一致)
```

- **线程本地 Slab 缓存**：按 `CLASSES = [64, 128, 256, 512]` 分 4 档空闲链表 `NodeCache`，每档每线程上限 16 KiB，大块直接回退 `system_malloc`/`system_free`。
- **无分配侵入式迭代析构**：`destroy()` 利用即将释放块的头 8 字节作为单链表指针串入 TLS `PENDING` worklist，循环释放活跃子引用（根据 `Child.guards` 检查活跃 Enum/Option/Result tag），防止深层 `Heap` 链导致原生栈溢出。
- **按需物化**：当快照跨越 `Binary` 边界进入 `decode()` 时，检测到 `refs & SNAPSHOT != 0` 后调用 `heap_fast::materialize()` 转换为标准 wire 字节。

---

## 3. 关键算法与执行流程

### 3.1 `Owned<T>` / `Heap<T>` 句柄解析与跨后端流转

```mermaid
flowchart TD
    Start["源码 Heap&lt;T&gt; / Owned&lt;T&gt;"] --> Lower["celc-mir/heap.rs: identity() 纯数据校验 + FNV128 载体生成"]
    Lower --> Backend{"执行后端选择"}

    Backend -->|"字节码 VM"| VMAlloc["heap_codec::cell_alloc_owned()"]
    VMAlloc --> VMTable["16 分片 PaddedCellShard 分配槽位 + generation"]
    VMTable --> VMHandle["编码句柄: (1<<63) | ((gen<<32 | slot) ^ cell_nonce)"]
    VMHandle --> VMRead{"解包 / 移出"}
    VMRead -->|"refs == 1 (唯一所有)"| VMTake["cell_take_or_clone(): 回收槽位 + gen++ + 零拷贝移出"]
    VMRead -->|"refs > 1 (共享)"| VMClone["锁外 clone payload + 释放当前 OwnedHandle"]
    VMHandle -->|"跨边界冻结"| VMMaterialize["materialize_heap_bytes(): 编码为规范 wire 字节"]

    Backend -->|"Cranelift JIT"| JITPath{"是否跨 VM 边界"}
    JITPath -->|"纯 JIT 内部"| JITArena["heap_cells::Cells (inline_data[u64;4] / cons_data[u64;2])"]
    JITArena -->|"非逃逸函数退出"| JITRewind["jit_heap_rewind(): O(1) 截断回滚 Arena"]
    JITPath -->|"VM/JIT 混合边界"| HostHeap["host_heap::FastHostCell (meta + 3 words) / host_vm_cells"]

    Backend -->|"LLVM AOT"| AOTCheck{"CEL_HEAP_FAST 且未计量?"}
    AOTCheck -->|"是"| AOTFast["heap_fast: 16B Prefix + 24B Header(SNAPSHOT|1) + 原始载荷"]
    AOTFast -->|"引用归零"| AOTDestroy["TLS PENDING 侵入式链表迭代析构 + NodeCache 回收"]
    AOTCheck -->|"否 / 跨 Binary 边界"| AOTWire["cel_heap_codec_v1: 规范 wire 编解码 + 预算计量"]
```

### 3.2 `ValueShape::layout()` 对齐与大小计算流程

1. 启动检查：`value_limits::validate_all()` 校验所有环境变量预算。
2. 递归深度护栏：若 `depth > max_type_depth()` 直接返回 `LayoutError`。
3. `Struct` 布局：
   - 校验名称非空、字段非空且无重名（字段数 $\le 16$ 时 $O(n^2)$ 线性判重，$> 16$ 时使用 `HashSet`）。
   - 按声明顺序逐字段计算 `offset = round_up(end, field.align)`，`end = offset + field.size`，每步校验 `check_inline_budget(end)`。
   - 最终 `size = round_up(end, max_align)`。
4. `Option` / `Result` / `Enum` 布局：
   - 确定 `tag_bytes`（`Enum` 变体数 $> 256$ 取 4，否则取 1）。
   - 计算所有有效载荷的最大 `align` 与最大 `size`。
   - `payload_offset = round_up(tag_bytes, align)`，`size = round_up(payload_offset + max_payload_size, align)`。

---

## 4. 跨后端协作与性能权衡

### 4.1 三层值表示对比与边界桥接

| 维度 | 解释器 / MIR VM | Cranelift Tier 1 JIT | LLVM AOT (`cel-value-runtime`) |
| --- | --- | --- | --- |
| **基本载体** | `Value` Rust 枚举树（标量小结构体优化为 `Row = [u64; 4]`） | 拍平的 `u64` 槽位 `Slots`（`ScratchLayout` 划出 `args / ret / vec / key` 四段，默认内联 `INLINE_WORDS = 96` 词） | 对齐字节缓冲 + 统一 24 字节头（`refs: AtomicU64`, `len: u64`, `cap: u64`）堆块 |
| **值桥工具** | `eval_bytecode/records.rs` (`Stored`) | `slots.rs` + `host_heap.rs` | `native::Buffer` / `native::BorrowedBuffer`（内联 `INLINE_WORDS = 8` 即 64B 小缓冲优化，零堆分配覆盖所有标量与小记录） |
| **内存回收** | Rust `Arc`/RAII + 16 分片单元表代次回收 | 调用级 Arena + `jit_heap_rewind` + `CELL_POOL` 复用 | 原子引用计数 `release_heap_ref` + `Allocations` 事务式回滚 + `heap_fast::NodeCache` |
| **边界安全护栏** | `validate_verified_value()` / `validate_built_value()` | `preflight()` 内存与 fuel 检查 | `is_vm_cell_handle_ptr()` 在 C ABI 入口拦截 bit 63 句柄；`Budget { bytes, nodes }` 限制解码工作量 |

### 4.2 关键设计权衡

- **为什么 `BorrowedBuffer` 引入 64 字节小缓冲优化**：热点 checkpoint 与原生调用边界上绝大多数参数是标量、指针或小型 Struct，`Storage::Inline([u64; 8])` 直接在栈上完成编解码，并且对 `I64`/`U64`/`Bool` 跳过 `validate_value()` 与 `Allocations` 创建。
- **为什么 `cel-value-runtime` 在 `encode()` 时使用 `Allocations` 事务列表**：嵌套容器（如 `Vec<String>`）编码中途可能 OOM 或超配额；在提交前（`allocations.0.clear()`）若发生错误或 unwind，`Allocations::drop` 自动释放所有已分配子块，避免 C 堆泄漏。
- **为什么 `Owned<T>` 的载体字段是 `u64` 而不是 `Binary`**：使其在 LLVM/MIR 中不被 `contains_heap()` 视作堆指针，避免外层包含 `Owned<T>` 的结构体产生多余的原子 retain/release，同时依靠 bit 63 的 `CELL_HANDLE_TAG` 确保该 `u64` 永远不会被误解引用为原生指针（`cel-value-runtime` 在 `c7_ffi_rejects_vm_cell_handle_pointers_without_dereferencing` 中显式断言这一点）。

---

## 5. 源码索引表

| 模块 / 文件 | 职责说明 |
| --- | --- |
| [sum_layout.rs](../../src/celc-mir/src/sum_layout.rs) | `ValueShape`、`Value`、`SharedBytes`、`SharedVec`、对齐布局规划器、`validate_*` 与 `llvm_storage_type` |
| [tagged.rs](../../src/celc-mir/src/tagged.rs) | 同步浅层标量与 `Option`/`Result` 的原生 SSA CFG MIR 降级 |
| [atom.rs](../../src/celc-mir/src/atom.rs) | 64 分片 `AtomId` 驻留表、4 级 256 路无锁基数目录与配额管理 |
| [heap.rs](../../src/celc-mir/src/heap.rs) | `Heap<T>`/`Owned<T>` 纯数据校验、FNV-128 载体结构体与辅助函数生成 |
| [heap_codec.rs](../../src/celc-mir/src/heap_codec.rs) | 编解码内建名编码、16 分片 `OwnedCell` 表、`OwnedHandle` RAII、代次防 ABA 与惰性物化 |
| [tuples.rs](../../src/celc-parser/src/tuples.rs) | Tuple 类型与字面量解析，统一降级为 `TUPLE_TYPE` 记录 |
| [record_lowering.rs](../../src/celc-parser/src/record_lowering.rs) | 结构体默认字段助手、环依赖检测、普通/泛型 Record Update 降级 |
| [value_limits.rs](../../src/celc-parser/src/value_limits.rs) | 全局内联字节、堆字节、容器元素数、类型深度与 wire 预算配置 |
| [records.rs](../../src/cel-nested-vm/src/eval_bytecode/records.rs) | 字节码 VM 的 1~4 字段纯标量结构体 `Row = [u64; 4]` 紧凑存储 |
| [slots.rs](../../src/cel-nested-vm/src/cranelift_jit/slots.rs) | Cranelift JIT 的 `Slots` 视图与 `ScratchLayout` 槽位分区 |
| [heap_cells.rs](../../src/cel-nested-vm/src/cranelift_jit/heap_cells.rs) | JIT 调用局部 `Cells` Arena（4-word 内联、宽单元、16B cons 单元与 `jit_heap_rewind`） |
| [host_heap.rs](../../src/cel-nested-vm/src/cranelift_jit/host_heap.rs) | 跨 VM/JIT 边界的 `FastHostCell` 快速缓存与 `host_vm_cells` 惰性桥接 |
| [lib.rs](../../src/cel-value-runtime/src/lib.rs) | LLVM AOT 原生值编解码（24B 堆头）、`cel_value_codec_v1` / `cel_heap_codec_v1` 与 C ABI 安全防护 |
| [heap_fast.rs](../../src/cel-value-runtime/src/heap_fast.rs) | AOT 本地 `SNAPSHOT` 快照（16B `Prefix` + 24B 头）、TLS `NodeCache` 与无分配迭代析构 |
| [native.rs](../../src/cel-value-runtime/src/native.rs) | `Buffer` 与 64B 小缓冲 `BorrowedBuffer` 原生值桥及递归原子释放 |
