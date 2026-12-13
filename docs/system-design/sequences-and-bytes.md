# 序列与字节容器实现（List、Vec、String、Binary）

## 1. 概述

Cel 提供四类最常用的序列与字节容器：`List<T>`（函数式单链表）、`Vec<T>`（连续动态数组）、`String`（UTF-8 文本）以及 `Binary`（原始字节序列）。四者在语言层都遵循值语义与内存配额限制，但在编译器 MIR 优化、Cranelift JIT Arena 运行时和 LLVM AOT 后端中各自采用了针对性的底层表示与零拷贝优化。

| 容器 | 语义特征 | JIT / 运行时核心表示 | 代表性优化 |
| --- | --- | --- | --- |
| `List<T>` | 不可变单链表（支持 `[H \| T]` 构造与解构） | 递归名义枚举 `Cons(head, Heap<List<T>>) / Nil` | 上下文元素类型推导、非数值字面量优先推断 |
| `Vec<T>` | 可变连续数组（值语义） | `JitVec { elem_slots, data: ArenaVec<u64> }` + `VecHeader { ptr, len }` | 编译期 `guarded_indices` 越界消除、`index_views` 复用、LLVM `capacity_hints` 预分配、私有 Vec 循环融合 |
| `String` | UTF-8 文本 | `u64` 带标签句柄（`CONST_TEXT_TAG` / `BORROWED_TEXT_TAG` / Arena 索引） | 常量池零拷贝、单槽快速缓存 `text_fast_*`、借用视图免分配 |
| `Binary` | 不可变/写时复制字节串 | `CowBinary`（5 种变体：23 字节内联、共享 CoW、Pinned 切片、External、ArcSlice） | `<= 23` 字节零堆分配、O(1) 子切片、尾部追加原地复用、表值零拷贝直通 |

---

## 2. `List<T>`：上下文推导与链表表示

在语法层面，方括号字面量 `[a, b, c]` 既可以表示 `Vec<T>`，在 `List<T>` 上下文中也可以构造链表（[list_literals.rs](../../src/celc-mir/src/list_literals.rs)）：

- **上下文识别**：`contextual_list(expr)` 识别 `Expr::Array` 或内部链表构造调用 `LINKED_BUILD`。当函数形参为 `List<T>`，或 `case` 分支匹配 `List::Cons` / `List::Nil` 时，编译器把方括号字面量降级为 `List<T>` 构造。
- **元素类型推导优先级**：`infer_list_elements` 优先扫描非延迟数值字面量（`!deferred_numeric_literal(value)`）以确定具体元素类型，避免被默认整数类型误导；对于 `[head | tail]`（`infer_list_link`），若 `tail` 已具备具体 `List<T>` 类型则直接复用。
- **空表约束**：空字面量 `[]` 在缺少 `List<T>` 上下文时显式报诊断错误，要求提供类型注解。

---

## 3. `Vec<T>`：扁平槽存储与编译期优化

### 3.1 Cranelift JIT 内存布局（[cranelift_jit/vec.rs](../../src/cel-nested-vm/src/cranelift_jit/vec.rs)）

每个 `Vec<T>` 在 JIT 中表现为一个 `u64` 句柄（索引到 `JitContext::vecs`），元素以**扁平化 `u64` 槽数组**连续存放：

```rust
#[repr(C)]
pub(super) struct VecHeader<T = u64> {
    pub ptr: *const T,
    pub len: u64,
}

pub(super) struct JitVec {
    pub elem_slots: usize,      // 单个元素占用的 u64 槽数
    pub elem_shape_id: u32,     // 元素类型形状 ID（用于深拷贝/析构）
    pub max_len: usize,         // sequence_capacity 上限
    pub capacity: usize,        // 逻辑容量
    pub data: ArenaVec<u64>,    // 连续扁平槽存储
}
```

- **热路径双数组缓存**：`JitContext` 额外维护与 `vecs` 平行对齐的 `vec_headers: Vec<VecHeader>` 和 `vec_caps: Vec<u64>`（以及裸指针 `vec_headers_ptr` / `vec_caps_ptr`）。JIT 生成的机器码在执行 `v[i]` 或快速 `push` 时，可直接通过 `vec_headers_ptr[id]` 读写 `ptr` 和 `len`，无需每次回调 Rust；在跨边界或需要查看精确容量时再通过 `sync_vec_len` / `sync_all_vec_lens` 把 `VecHeader.len` 回写到 `JitVec.data`。
- **局部元素暂存**：`SavedSlots` 提供 16 个 `u64` 槽的栈内联缓冲（`Inline([u64; 16], usize)`），在交换/插入等操作中避免小元素的堆分配。

### 3.2 编译期范围证明与越界检查消除（[vector_liveness.rs](../../src/celc-mir/src/vector_liveness.rs)）

在 MIR 层，`guarded_indices(f)` 通过线性遍历 CFG 的单前驱支配森林（遇到汇合块或循环头自动开启新区域，保证证明不跨过绕行路径或下一次迭代）收集三类分支事实：

1. **`i < len(v)`**：在真分支上证明 `i` 对 `v` 合法，JIT 可省去 `v[i]` 的重复越界检查。
2. **长度别名传播（`alias` 不动点）**：`Op::WithIndex { dest, source, .. }`（原位替换元素不改变长度）和仅由同一初始向量与 `WithIndex` 构成的 `Op::Phi` 循环，都会被传播为同一长度根 `resolve_root(&alias, r)`，使循环内的索引证明持续生效。
3. **最小长度与常量等式事实**：记录 `len(v) == k`、`len(v) >= k`、`len(v) > k` 等常量下界（`min_len_facts`）与寄存器常量等式（`eq_const_facts`），同时覆盖 `Vector` 和 `Binary`。

### 3.3 序列视图复用与容量提示优化

- **序列视图复用（[sequence_views.rs](../../src/cel-nested-vm/src/cranelift_jit/sequence_views.rs)）**：`index_views` 逆向扫描 CFG（带 `budget = 65536` 防极端图退化），若某次 `Op::Index` 的所有到达路径都经过同一条 `Op::Len` 且中间无写副作用（仅允许纯标量运算、Copy 类型索引、`std_list__cons` 或内联标量叶子调用），则直接复用已缓存的 `(ptr, len)` 视图，避免重复加载 `VecHeader`。
- **LLVM 计数向量容量提示（[counted_vectors.rs](../../src/celc-llvm/src/counted_vectors.rs)）**：在 LLVM 后端，`capacity_hints` 识别经典模式 `v = Vec::new(); i = 0; while i < n { vec:push(v, ...); i += 1 }`（要求 `v` 为私有局部、元素为 Copy 值且容量不可被外部观测），直接为 `Op::VecNew` 注入容量提示 `n`，消除循环中的多次倍增重分配。
- **循环融合与私有 Vec 重置**：在 MIR 的 [simplify_cfg.rs](../../src/celc-mir/src/simplify_cfg.rs) 与 [private_vec.rs](../../src/celc-mir/src/vector_liveness/private_vec.rs) 中，对不逃逸的局部中间向量可执行生产-消费循环融合与缓冲复用。

---

## 4. `String`：带标签句柄与零拷贝文本路径

在 Cranelift JIT（[cranelift_jit/text.rs](../../src/cel-nested-vm/src/cranelift_jit/text.rs)）中，每个 `String` 用单个 64 位句柄表示，通过最高两位区分三种来源：

```mermaid
flowchart LR
    Handle["String 句柄 (u64)"] --> B63{"Bit 63 == 1 ?\nCONST_TEXT_TAG"}
    B63 -- "是" --> ConstPool["CompiledProgram::const_texts[idx]\n编译期只读常量，clone 直接返回原句柄"]
    B63 -- "否" --> B62{"Bit 62 == 1 ?\nBORROWED_TEXT_TAG"}
    B62 -- "是" --> Borrowed["JitContext::borrowed_texts[idx]\n外部只读借用 (ptr, len)，零拷贝"]
    B62 -- "否" --> Owned["JitContext::texts[idx]\nArena 托管可变 String，受 max_memory_bytes 限制"]
```

- **不可变标签快速 `clone`**：`jit_text_clone` 遇到 `IMMUTABLE_TEXT_TAGS`（`CONST_TEXT_TAG | BORROWED_TEXT_TAG`）时直接原样返回句柄，零内存分配、零字节复制。
- **单槽热缓存（`text_fast_*`）**：`JitContext` 缓存最近活跃字符串句柄的 `(text_fast_handle, text_fast_ptr, text_fast_len, text_fast_cap)`，`resolve_str` 和 `resolve_len_and_cap` 先命中快速槽，减少查表间接跳转。
- **内存配额与上限检查**：所有可变分配通过 `try_alloc_string`（`try_reserve` 防 OOM panic）、`precheck_mem` 和 `check_mem` 严格校验 `max_memory_bytes` 与 `MAX_TEXT_BYTES`，超限时置位 `ctx.fault = FAULT_MEMORY`。

---

## 5. `Binary`：`CowBinary` 五态表示与尾部追加复用

[cranelift_jit/binary.rs](../../src/cel-nested-vm/src/cranelift_jit/binary.rs) 实现了托管字节串 `CowBinary`，兼顾小键内联、零拷贝子切片、尾部追加和跨表零拷贝：

```rust
pub(super) const INLINE_BIN_CAP: usize = 23;

pub enum CowBinary {
    Inline { len: u8, buf: [u8; 23] },
    Shared { data: SharedBytes, start: usize, end: usize },
    PinnedSlice { ptr: *const u8, len: usize },
    External { data: celc_mir::sum_layout::SharedBytes, start: usize, end: usize },
    ArcSlice { data: Arc<[u8]>, start: usize, end: usize },
}
```

### 5.1 五种变体的分工

| 变体 | 触发场景 | 内存与拷贝特性 |
| --- | --- | --- |
| `Inline` | 长度 `<= 23` 字节（涵盖 `<<i:64/big>>`、UUID、常见短键） | 24 字节内联，**零堆分配**；`clone` 直接按值复制 |
| `Shared` | JIT 内构建的 `> 23` 字节动态缓冲 | 包装 `SharedBytes(Arc<SharedInner>)`，`SharedInner` 含 `UnsafeCell<Vec<u8>>` 与 `pinned: AtomicBool`；切片仅调整 `(start, end)` |
| `PinnedSlice` | 对已被钉住（pinned）的缓冲进行高频切分 | 仅存裸指针 `(ptr, len)`，底层缓冲固定在 `JitContext::pinned_binary_buffers` 中；**`clone` 与切片零原子引用计数开销** |
| `External` | 跨 Actor / 宿主边界传入的大 `SharedBytes` | 零拷贝包装 `celc_mir::sum_layout::SharedBytes` 与切片范围 |
| `ArcSlice` | 从共享表（如 `cel_table::SmallBytes::Heap`）读出的 `Arc<[u8]>` | 直接复用共享表的不可变缓冲，**不分配也不拷贝载荷字节** |

### 5.2 尾部可追加复用与 Pin 安全约束

```mermaid
flowchart TD
    Push["binary:push / push_pair"] --> Kind{"当前 CowBinary 形态"}
    Kind -- "Inline 且 len + n <= 23" --> InlineAppend["直接写入内联 buf，O(1)"]
    Kind -- "Shared" --> CheckTail{"end == vec.len() 且 !data.is_pinned() ?"}
    CheckTail -- "是" --> TailExtend["直接向底层 Vec 尾部追加\n返回新视图 [start..end+n]\n旧视图 [start..end] 仍不可变"]
    CheckTail -- "否" --> CopyNew["分配新 Vec 复制 [start..end] 并追加"]
    Kind -- "PinnedSlice / External / ArcSlice" --> CopyNew
```

- **安全性保证**：
  - `JitContext` 同一时刻只由单个 Worker 独占执行（挂起迁移时整体转移所有权，因此 `SharedBytes` 实现 `Send` 并在单线程内通过 `UnsafeCell` 避免锁开销）。
  - 既有切片 `[start..end]` 的字节内容永远不可变；尾部追加只允许在 `end == vec.len()` 且缓冲未被钉住（`!is_pinned()`）时向后增长，旧切片按原 `end` 读取完全不受影响。
  - 一旦某块缓冲被转换为 `PinnedSlice`（`mark_pinned()`），后续任何追加都不会对其底层 `Vec` 触发重分配，保证所有 `PinnedSlice` 裸指针在 `JitContext` 生命周期内绝对有效。
- **跨边界无损回传**：`to_shared_bytes()` 在 `External` 或 `ArcSlice` 覆盖整个底层缓冲（`start == 0 && end == data.len()`）时直接 `Arc::clone` 零拷贝返回，避免出 JIT 时重新打包字节。

---

## 6. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| List 字面量与类型推导 | [list_literals.rs](../../src/celc-mir/src/list_literals.rs) | `List<T>` 上下文识别、元素类型推导与穷尽性辅助 |
| MIR 越界消除与活跃性分析 | [vector_liveness.rs](../../src/celc-mir/src/vector_liveness.rs) | `guarded_indices` 范围证明、长度别名传播、最后使用信息 |
| 私有 Vec 重置分析 | [private_vec.rs](../../src/celc-mir/src/vector_liveness/private_vec.rs) | 局部私有 Vec 缓冲复用分析 |
| JIT Vec Arena 运行时 | [cranelift_jit/vec.rs](../../src/cel-nested-vm/src/cranelift_jit/vec.rs) | `JitVec`、`VecHeader`、`SavedSlots` 与容量同步 |
| JIT 序列视图复用 | [sequence_views.rs](../../src/cel-nested-vm/src/cranelift_jit/sequence_views.rs) | `index_views` 只读区段 `(ptr, len)` 缓存复用 |
| LLVM 计数向量提示 | [counted_vectors.rs](../../src/celc-llvm/src/counted_vectors.rs) | `capacity_hints` 识别定长 push 循环预分配 |
| JIT Text / String 运行时 | [cranelift_jit/text.rs](../../src/cel-nested-vm/src/cranelift_jit/text.rs) | `CONST_TEXT_TAG` / `BORROWED_TEXT_TAG`、`text_fast_*` 缓存 |
| JIT Binary 运行时 | [cranelift_jit/binary.rs](../../src/cel-nested-vm/src/cranelift_jit/binary.rs) | `CowBinary` 五态布局、`SharedBytes` 尾部追加与 `PinnedSlice` |
