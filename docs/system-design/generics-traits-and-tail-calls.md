# 泛型单态化、Trait 分发与尾调用优化

## 1. 概述

Cel 采用**封闭世界（Closed-World）、确定性静态单态化**方案处理泛型函数、名义类型（Struct / Enum）、泛型 Actor 以及 Trait 方法。整个过程不引入类型擦除（Type Erasure）、虚表（vtable）或隐式装箱，所有特化产物都会进入常规的 HIR、所有权检查和 MIR 布局管线。在进入后端之前，MIR 层还配合执行**自递归/互递归尾调用消除**以及**含堆容器小助手函数内联**。

```mermaid
flowchart LR
    Src["泛型函数 / 泛型 ADT / Trait / Impl"] --> Val["模板签名全量校验\n(含未使用模板)"]
    Val --> TraitSel["静态 Trait 选择与关联类型投影解析\n(traits / associated / supertraits)"]
    TraitSel --> Mono["封闭世界单态化\n(monomorphize / nominal)"]
    Mono --> Check["常规 HIR / 所有权 / 布局检查"]
    Check --> TCO["尾调用识别与 SCC 分组\n(tail_calls)"]
    TCO --> Inline["含堆小助手 MIR 内联\n(inline)"]
```

---

## 2. 泛型单态化与名义类型实例化

### 2.1 模板全量签名校验（[monomorphize.rs](../../src/celc-mir/src/monomorphize.rs)）

延迟特化并不意味着允许未使用的模板携带非法签名。`validate_template_signature` 会校验**每一个**声明的泛型函数和名义模板（即使从未被调用）：

- **类型参数与约束检查**：校验 `type_bounds.len() == type_params.len()`、禁止重复或保留名（如 `__cel_*`、内置类型名、能力句柄名 `ActorRef` / `MonitorRef` 等）、名义类型参数上限为 8 个。
- **深度与占位符保护**：嵌套深度受 `max_generic_type_depth()` 约束；对于 `Heap`、`Fn`、`Shared`、`ActorRef`、`Ref` 等在后续阶段才物化布局的句柄/可调用类型，`callable_placeholder` 在预校验阶段将其映射为 `u64` 占位，同时仍递归验证其完整参数和返回类型树。
- **内置约束**：除用户声明的 Trait 外，原生支持 `Scalar`、`Integer`、`Bool` 三种内置类型约束。

### 2.2 确定性名义实例命名（[nominal.rs](../../src/celc-mir/src/nominal.rs)）

每个具体化后的泛型名义类型或泛型 Actor 实例通过双路 FNV-1a 64 位哈希（种子 `0xcbf29ce484222325` 和 `0x84222325cbf29ce4`）生成确定性的 128 位唯一内部名称：

```text
__cel_instance_<16位十六进制a><16位十六进制b>
```

- **避免重复特化**：相同的规范化 `type_name(ty)` 永远映射到同一个 `__cel_instance_*` 名称，整个编译单元内只生成一份具体定义。
- **泛型 Actor 入口**：`nominal::actor_entry` 允许为指定泛型 Actor（如 `Worker<i64>`）注入合成的根引用 `__cel_nominal_entry(capability: ActorRef<Worker<i64>>)`，使目标实例在无需手写构造调用的情况下进入封闭世界可达集。
- **异步标志保留**：具体化后的异步泛型函数会原样保留 `is_async` 挂起标志，交由后续异步 MIR 与续延管线处理。

---

## 3. 静态 Trait 分发、Supertrait 与关联类型

Cel 的 Trait 系统实现在 [traits.rs](../../src/celc-mir/src/traits.rs)、[associated.rs](../../src/celc-mir/src/associated.rs)、[supertraits.rs](../../src/celc-mir/src/supertraits.rs) 和 [inherent.rs](../../src/celc-mir/src/inherent.rs)，核心数据结构为 `Registry { traits, implementations, inherent }`（将 Trait 实现与固有方法 `impl T` 分离管理）。

### 3.1 连贯性静态选择（`Registry::select`）

当需要为具体类型 `ty` 解析 `trait_name` 的实现时：

1. **防无限递归**：将 `"{trait_name}:{type_name(ty)}"` 插入 `active: HashSet<String>`，若已存在则立即报 `recursive trait requirement` 错误。
2. **模式绑定与 `Self` 展开**：遍历 `trait_name` 下的所有 `ImplDecl`，用 `bind_formal(&impl.for_type, ...)` 尝试匹配 `ty`，绑定 `Self` 及该 `impl` 中所有关联类型 `Self::<Assoc>`。
3. **验证 `where` 与约束**：调用 `finish_inner` 验证该 `impl` 自身的 `type_bounds` 与 `where_clause` 均被满足。
4. **唯一性检查**：如果多个 `impl` 同时匹配，直接报 `ambiguous trait implementation`；无匹配则报 `{ty} does not implement {trait_name}`。
5. **静态方法名生成**：选中实现后，`method_name` 按 `t{len}_{trait}_m{len}_{method}<for_type>` 生成确定性内部函数名 `__cel_trait_impl_<hash>`，直接重写为普通静态函数调用，**运行期零虚表查表开销**。

### 3.2 关联类型投影解析（[associated.rs](../../src/celc-mir/src/associated.rs)）

关联类型投影（如 `T::Item`、`Self::Output`）在**布局计算与所有权检查之前**全部静态消解：

- **`association_owner`**：沿 `self.hierarchy(&trait_name)`（涵盖所有 Supertrait）查找声明了目标关联类型的 Trait；若多个约束同时声明同名关联类型则报 `ambiguous associated type`。
- **`selected_associated`**：在选中 `ImplDecl` 后递归解析关联类型定义，使用 `active` 集合检测循环引用（`recursive associated type`）并校验 `max_type_depth()`，最终把所有 `Owner::Item` 替换为具体 `Type`。

---

## 4. 尾调用识别与互递归 SCC 分组（[tail_calls.rs](../../src/celc-mir/src/tail_calls.rs)）

为了在受限栈深与高并发 Actor 中支持无栈溢出的状态机和递归循环，编译器在降级阶段识别两类尾调用：

### 4.1 尾位置判定规则（`body_has_tail` / `value_has_tail`）

一个直接函数调用 `f(args...)`（剥离括号 `Expr::Group` 后 callee 为 `Expr::Variable`）处于尾位置，当且仅当它位于：
- `Statement::Return(Some(value))` 的返回值位置（支持 `Expr::Case` 各分支末端）；
- 函数体、块（`Statement::Block`）、`if / else` 分支或 `case` / `match` 分支的**最后一条语句**（或紧随其后只有 `Statement::Return(None)`）。
- `while` / `for` 循环体内部**不视为**函数尾位置（`tail = false`），除非显式写了 `return f(...)`。

### 4.2 自尾递归与互尾递归（Kosaraju SCC）

- **自尾递归（`recursive_tail`）**：检测函数自身是否在尾位置调用自己，后续 MIR 降级可直接把尾递归转为循环回边，复用当前栈帧。
- **互尾递归分组（`mutual_groups`）**：构建仅包含**符合条件的尾调用边**的有向图（普通非尾递归调用不建边），运行标准 **Kosaraju 两遍 DFS** 求出所有大小 `> 1` 的强连通分量（SCC）。同一 SCC 内的互尾递归函数组可被合并调度或共享状态跳转，避免相互尾调用不断加深调用栈。

---

## 5. 含堆小助手 MIR 内联（[inline.rs](../../src/celc-mir/src/inline.rs)）

标准库（如 `maps.cer`、`lists.cer`）包含大量包装模块原语的短小助手函数。[inline.rs](../../src/celc-mir/src/inline.rs) 在 Typed MIR 上执行针对性的模块助手内联（默认启用，可通过 `CEL_MIR_INLINE=0` 关闭）：

| 过滤条件 | 具体阈值与规则 | 设计目的 |
| --- | --- | --- |
| **名称范围** | 仅限 `__cel_mod_*` 或 `__cel_mono___cel_mod_*`（排除内置原语与带 `::` 的路径） | 精准命中模块/单态化助手函数 |
| **规模与结构** | 非可恢复、无闭包捕获、无常量表、无循环（`is_acyclic_and_fully_reachable`）、入口块无 `Phi`、块数 `<= 12`（`MAX_INLINE_BLOCKS`）、指令数 `<= 56`（`MAX_INLINE_OPS`） | 防止代码膨胀并保证内联后 CFG 简洁 |
| **调用方预算** | 调用方块数 `<= 512`（`MAX_CALLER_BLOCKS`）、寄存器数 `<= 2048`（`MAX_CALLER_REGS`） | 控制编译耗时与寄存器压力 |
| **形状聚焦** | 签名必须触及至少一个堆容器（`Vector`/`Map`/`Binary`/`HeapText`/`Array`/`Slice` 或含它们的聚合） | **刻意保留纯标量与扁平记录叶子函数**，交由 `resumable_jit` 的标量叶子特化处理；内联含堆助手则能把跨调用的 `clone`/借用暴露给 `clone_elision` 与 `vector_liveness` |

---

## 6. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| 泛型函数单态化 | [monomorphize.rs](../../src/celc-mir/src/monomorphize.rs) | 模板全量签名校验、封闭世界单态化驱动 |
| 名义类型与 Actor 实例 | [nominal.rs](../../src/celc-mir/src/nominal.rs) | 128 位 FNV-1a 实例命名、`actor_entry`、名义约束验证 |
| 名义类型推断 | [nominal_infer.rs](../../src/celc-mir/src/nominal_infer.rs) | 泛型构造函数与模式中的类型参数推导 |
| Trait 静态选择 | [traits.rs](../../src/celc-mir/src/traits.rs) | `Registry::select`、连贯性检查、静态方法名生成 |
| 关联类型投影 | [associated.rs](../../src/celc-mir/src/associated.rs) | `projection`、`association_owner` 与递归投影消解 |
| Supertrait 与固有方法 | [supertraits.rs](../../src/celc-mir/src/supertraits.rs) · [inherent.rs](../../src/celc-mir/src/inherent.rs) | Trait 继承层次遍历与 `impl T` 固有方法解析 |
| 尾调用与互递归分析 | [tail_calls.rs](../../src/celc-mir/src/tail_calls.rs) | `recursive_tail` 尾位置判定与 Kosaraju SCC `mutual_groups` |
| MIR 小助手内联 | [inline.rs](../../src/celc-mir/src/inline.rs) | 含堆容器无环小助手函数的 MIR 内联 |
