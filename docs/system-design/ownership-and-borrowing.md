# 所有权、借用检查与 Clone 消除原理

## 1. 概述：分层所有权体系

Cel 的所有权与内存安全并非由单一 pass 完成，而是由 **AST 前端静态检查 + Typed MIR 数据流审计 + MIR 引用计数计划 + 跨边界冻结 + 冗余 Clone 消除** 五个协同阶段构成：

```mermaid
flowchart LR
    AST["源级 AST\ncelc-ownership"] -->|"保守移动/部分移动/借用根检查"| MIR["Typed MIR"]
    MIR --> Shadow["borrow_shadow\nCFG may-moved & NLL 借用影子审计"]
    MIR --> Elision["clone_elision\n精确逆向活跃性 Clone 消除"]
    MIR --> RCPlan["heap_ownership\nAdopt / Retain 引用计数计划"]
    MIR --> Boundary["owned_boundary\nUCOW 跨边界冻结与重建"]
```

| 阶段 | 源码位置 | 职责与定位 |
| --- | --- | --- |
| **前端保守所有权检查** | [celc-ownership/src/lib.rs](../../src/celc-ownership/src/lib.rs) | 面向源码 AST 的 v0.1 保守检查：分类 `Copy`/`Owned`/`Borrow`，追踪整值移动、结构体/元组字段级部分移动、循环不动点与借用根冲突 |
| **Typed MIR 借用影子检查器** | [borrow_shadow.rs](../../src/celc-mir/src/borrow_shadow.rs) | 在已验证 SSA 图上执行前向 `may-moved` 数据流与 NLL 风格逆向借用区域分析，捕获跨 `await` 借用与逃逸借用（由 `CEL_BORROW_SHADOW` 控制） |
| **引用计数义务计划** | [heap_ownership.rs](../../src/celc-mir/src/heap_ownership.rs) | 为原生/受管后端生成每个含堆寄存器的 `Adopt`/`Retain` 义务与出口释放清单 |
| **跨边界 `Owned<T>` 冻结** | [owned_boundary.rs](../../src/celc-mir/src/owned_boundary.rs) | 将进程局部的 `Owned<T>` 句柄冻结为自描述 `UCOW` 二进制容器，在接收端重建局部句柄 |
| **最后使用 Clone 消除** | [clone_elision.rs](../../src/celc-mir/src/clone_elision.rs) | 基于精确逆向活跃性自动把死源的 `Clone`/`VecClone`/`TextClone` 转化为零拷贝移动 |

---

## 2. 前端保守所有权与部分移动检查（`celc-ownership`）

[celc-ownership/src/lib.rs](../../src/celc-ownership/src/lib.rs) 在 AST 阶段对函数体和 Actor Handler 做保守静态扫描：

### 2.1 类型所有权分类（`Kind`）

- **`Kind::Copy`**：所有标量（`bool`、`atom`、`char`、`i8..i128`、`u8..u128`、`f32`、`f64`），以及**所有成员均为 `Copy`** 的 `Option<T>`、`Result<T, E>`、元组、`Array`、`Slice` 和名义结构体/枚举。例如 `Result<i64, String>` 因 `Err` 分支含 `String`，被归类为 `Kind::Result(...)`（非 Copy）。
- **`Kind::Borrow`**：以 `&` 开头的借用类型（`&T`）。
- **`Kind::Owned` / 容器与聚合变体**：`Vec`、`Map`、`Binary`、含非 Copy 成员的 `Nominal` / `Tuple` / `Option` / `Result`。

### 2.2 绑定状态与字段级部分移动

每个局部变量绑定在 `Scanner.bindings` 中维护四项状态：

```rust
struct Binding {
    kind: Kind,
    moved: bool,                     // 整个变量是否已移动
    moved_fields: HashSet<String>,   // 部分移动的字段路径，如 "left"、"inner.text"
    borrowed_from: Vec<String>,      // 保守追踪该借用可能指向的所有根变量名
}
```

- **字段路径冲突判定（`conflicts_field`）**：支持嵌套字段路径（如 `inner.text`），如果已移动 `inner` 再访问 `inner.text`，或已移动 `inner.text` 再整体移动 `inner`，均按前缀边界（`b'.'`）精确判定为冲突。
- **循环不动点与燃料预算**：`Scanner` 为 `while` 循环维护 `LoopExits { visible, breaks, continues }` 做不动点迭代合并各分支的移动状态，并设置全局 `fuel = 100_000` 防止恶意深层嵌套循环导致指数级分析时间。
- **借用来源保守合并**：`borrow_roots` 将局部借用（含字段借用和别名传递）统一归约到外层拥有根变量，不同分支借用不同变量时取并集保留至作用域结束。

---

## 3. Typed MIR 借用影子检查器（`borrow_shadow`）

由于源码 AST 缺少完整 SSA 与控制流图信息，[borrow_shadow.rs](../../src/celc-mir/src/borrow_shadow.rs) 在 Typed MIR 上实现了两阶段数据流分析：

1. **前向 CFG `may-moved` 工作表分析**：依据精确的 `ValueShape::is_copy_value()` 分类，追踪每个非 Copy SSA 寄存器在各基本块入口/出口的可能已移动集合。
2. **NLL 风格逆向活跃性区域分析**：仅当函数存在 `is_borrow_shape` 寄存器时触发（无借用寄存器时走零开销快速路径），反向计算借用寄存器的活跃区间，检测以下 7 类违规（`BorrowDiagnosticKind`）：

| 违规类别 | 含义 |
| --- | --- |
| `UseAfterMove` | 读取了可能已移动的非 Copy 寄存器 |
| `DoubleMove` | 非 Copy 寄存器在未重新定义的情况下被二次移动 |
| `MoveWhileBorrowed` | 在借用仍活跃时移动了被借用的拥有值 |
| `MutateWhileBorrowed` | 在借用仍活跃时修改了被借用的容器或记录 |
| `EscapingBorrow` | 源自局部变量的借用随函数返回逃逸 |
| `BorrowIntoAwait` | 将借用值作为参数传入 `await` 挂起调用 |
| `BorrowAcrossSuspend` | 借用值跨越 `await` 挂起边界存活 |

该检查器通过环境变量 `CEL_BORROW_SHADOW` 控制（默认关闭 `Off` 零分配跳过，设为 `1`/`true` 输出摘要，设为 `2`/`verbose` 输出完整统计），用于编译管线的非阻塞影子审计。

---

## 4. MIR 引用计数义务计划（`heap_ownership`）

对于包含堆引用的寄存器（`shape.contains_heap()`），[heap_ownership.rs](../../src/celc-mir/src/heap_ownership.rs) 在 Typed MIR 验证之后构建确定性的 `OwnershipPlan`，指导原生后端正确维护引用计数而不依赖运行期 GC：

- **函数入口约定**：为所有 `managed` 寄存器在入口分配并零初始化槽位；所有含堆参数（`parameters`）由调用方借入，被调方在入口执行一次 `Retain`。
- **定义模式（`DefinitionMode`）**：
  - **`Adopt`（接管新引用，不额外 +1）**：`Const`、`Call`、`VecNew`/`VecPush`/`VecClone`、`TextConcat`/`TextClone`、`MapNew`/`MapPut`、`BinaryNew`/`BinaryPush`/`BinaryConcat`，以及 `VecPop`/`VecRemove`/`MapRemove` 的更新后容器结果、`Slice`、`WithIndex`。
  - **`Retain`（借用/共享提取，引用计数 +1）**：`MapGet`、`VecPop`/`VecRemove`/`MapRemove` 取出的元素、`Op::Clone` 及其他借用提取指令。
- **循环与 Phi 安全**：
  - 每次覆盖受管槽位时遵循“先 `Retain` 新值，再 `Release` 旧值”，避免自赋值或循环复用槽位时提前释放。
  - `Op::Phi` 组按并行语义处理：先统一 `Retain` 所有入边受管值，再统一释放旧 Phi 槽，安全支持循环变量互换（mutual swap）。
- **函数出口清理（`ExitCleanup`）**：在 `Exit::Return` / `Exit::ReturnCaptured` 处，先对 `retain_return` 中的返回值执行 `Retain`，随后释放本函数所有 `managed` 局部槽位。

---

## 5. `Owned<T>` 跨边界冻结与重建（`owned_boundary`）

在单进程内，`Owned<T>` 只是一个指向进程局部单元表（解释器）或 Bump Arena（JIT）的 `u64` 句柄（表示为单字段名义结构体 `__cel_owned_<hash>`）。句柄本身不能跨进程、跨 Actor Wire 或写入检查点，因此 [owned_boundary.rs](../../src/celc-mir/src/owned_boundary.rs) 实现了透明的**边界冻结（Boundary Freezing）**：

```mermaid
flowchart LR
    Local["进程局部 Owned&lt;T&gt;\n(__cel_owned_* 单 u64 句柄)"] -->|"freeze_handle"| Wire["UCOW 自描述 Binary\nMAGIC('UCOW') + len + name + len + value_wire"]
    Wire -->|"跨 Actor / Wire / Checkpoint 传输"| Recv["接收端"]
    Recv -->|"thaw 重建"| Fresh["接收端全新局部 Owned&lt;T&gt; 句柄"]
```

- **零开销守卫**：对不含 `__cel_owned_` 的普通数据类型，`descriptor_has_carrier`（单次子串匹配）和 `contains_carrier` 直接返回 `false`，数据编码路径完全零额外开销。
- **自描述编码格式**：由于载体名义名是载荷类型的哈希，无法逆推 `ValueShape`，冻结时从单元表取出载荷形状并写入 `MAGIC("UCOW") || u32(name_len) || name || u32(inner_len) || inner`（`wire_shape` 将嵌套载体递归映射为 `ValueShape::Binary`），使接收端无需编译器侧注册表即可还原并重建局部句柄。
- **安全边界**：冻结递归深度上限 `MAX_FREEZE_DEPTH = 4096`，防止恶意嵌套链栈溢出；同时提供 `legacy_carrier_bytes` 拦截未冻结的历史裸句柄字节，防止复活悬空句柄。

---

## 6. 最后使用 Clone 消除（`clone_elision`）

用户代码或标准库（如 `maps:put`）常包含显式的 `clone(x)`。如果 `x` 在 `clone` 之后再也没有被读取，深拷贝或引用计数操作就是完全多余的。[clone_elision.rs](../../src/celc-mir/src/clone_elision.rs) 在 Typed MIR 上执行自动移动优化（默认开启，可通过 `CEL_CLONE_ELISION=0` 关闭做 A/B 对比）：

1. **零开销快筛**：先扫描函数是否包含 `Op::Clone`、`Op::VecClone` 或 `Op::TextClone`，若无则直接跳过活跃性分析。
2. **精确逆向活跃性分析**：`compute_liveness` 计算每个基本块出口的活跃寄存器集合 `live_out`（完整覆盖循环回边、分支出口及后继 `Op::Phi` 入边使用）。
3. **安全消除条件**：在逆向扫描基本块遇到 `dest = Clone/VecClone/TextClone(source)` 时，同时满足以下全部条件即可消除：
   - `dest` 与 `source` 拥有完全相同的 `ValueShape`；
   - 严格单定义 SSA：`dest != source` 且 `def_counts[dest] == 1 && def_counts[source] == 1`；
   - `source` 在该指令之后严格死亡（`!live.contains(&source)`），且未被其他消除替换冲突。
4. **重写与语义保持**：记录 `dest -> source` 替换映射并移除克隆指令，同时将 `source` 加入当前点之前的活跃集。该变换对 MIR 解释器、字节码 VM、Cranelift JIT 和 LLVM AOT 全部后端 100% 语义等价。

---

## 7. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| AST 保守所有权检查 | [celc-ownership/src/lib.rs](../../src/celc-ownership/src/lib.rs) | `Kind` 分类、字段级部分移动、循环不动点、借用根追踪 |
| MIR 借用影子审计 | [borrow_shadow.rs](../../src/celc-mir/src/borrow_shadow.rs) | 前向 `may-moved`、NLL 逆向借用区域、跨 `await` 借用检查 |
| MIR 引用计数计划 | [heap_ownership.rs](../../src/celc-mir/src/heap_ownership.rs) | `OwnershipPlan`、`Adopt`/`Retain` 分类、Phi 与出口清理 |
| `Owned<T>` 边界冻结 | [owned_boundary.rs](../../src/celc-mir/src/owned_boundary.rs) | `UCOW` 自描述冻结格式、深度保护与旧裸句柄拦截 |
| 自动 Clone 消除 | [clone_elision.rs](../../src/celc-mir/src/clone_elision.rs) | 逆向活跃性分析与 `Clone`/`VecClone`/`TextClone` 消除 |
