# Cel 所有权内存安全加固与只读借用免 Clone 系统设计 `[目标架构规范]`

本文档针对 Cel 当前 `next_perf` 分支在所有权静态检查（`celc-ownership`）、SSA 活跃度原地更新优化（`celc-mir::vector_liveness`）以及底层执行引擎（Cranelift JIT / Resumable Actor VM）三者衔接处进行全链路代码审计，给出已实测复现的 **4 类静默数据错乱漏洞根因拆解**、**标准库 335 处手写 `clone` 泛滥的成因诊断**，以及一套**零底层 ABI 破坏、100% 编译期与 MIR 协同闭合、热路径零退化的安全修复与免 `clone` 增强方案**。

本规范确立三条核心工程边界：
1. **内存与数据安全绝对优先（Fail-Closed）**：彻底对齐编译期所有权契约、MIR 活跃度唯一性判定与 Cranelift JIT Arena 句柄模型，堵死结构体字段投影拼接、只读入参原地拼接、标准库前缀一刀切白名单返回别名、以及 JIT `analyze_binary_slices` 入参原地切片这 4 条静默篡改路径，同时确保 Resumable / Actor VM 绝不触发空寄存器槽位（`None` Tombstone）异常。
2. **克制而精准地消除 75%–85% 机械式 `clone`**：在不引入全局隐式深拷贝（避免掩盖漏接返回值 bug 与循环隐式 $O(N^2)$ 退化）、不向 HIR/MIR/JIT 引入局部裸指针 `&T` 变量的前提下，通过**全程序调用图单调不动点只读参数推导**与**带 `borrowed_view` 守卫的根冻结只读 `case` 模式匹配**，让绝大多数“只读传参”和“只读分支解构”天然免写 `clone`。
3. **Owned 参数、结构体/Actor 字段与局部热路径零性能退化**：将前端推导出的精确只读借用位掩码 `borrowed_params` 下沉至 MIR `Function`（与 JIT `find_elided_clones`、`analyze_binary_slices` 及 `VectorPlan::build` 共享同一真值源），并在 `alias_roots` 中打通 `pending_with_field` 原地写回豁免链，确保 `push1(xs)`、递归 `build(n, acc)`、`maps:merge(m, other)`、`append(s, tail)` 以及结构体/Actor 状态字段 `vec:push(state.items, x)` / `maps:put(app.env, k, v)` **100% 保留 `moved = 1` 原地扩容快路径与 $O(1)$ Arena 槽位水位**。

## 1. 底层物理内存与真实执行路径审计

要确保所有权与活跃度层的每一条规则都严丝合缝，必须基于仓库当前的真实代码调用路径（而非早期已退役的 LLVM AOT 遗留接口）建立物理契约。

```mermaid
flowchart TB
    AST["链接与单态化后 AST (Program)\ncelc-project::link_modules + monomorphize"] -->|"包含本模块与所有导入 CCM2 模块完整函数体"| OWN["前端所有权检查与最大不动点只读推导\nsrc/celc-ownership/src/lib.rs"]
    OWN -->|"输出精确 borrowed_params 位掩码"| MIR["Typed MIR Function (携带 borrowed_params)\nsrc/celc-mir/src/{nested,clone_elision,borrow_shadow}.rs"]
    MIR --> LIVE["VectorPlan::build(func, ...) (native = false)\nsrc/celc-mir/src/vector_liveness.rs\n输出 updates / pushes / call_moves / field_steals"]
    LIVE -->|"moves_update_source + borrowed_params\n同步约束 find_elided_clones 与 analyze_binary_slices"| JIT["原生栈与可恢复 JIT: Cranelift JIT\nsrc/cel-nested-vm/src/{cranelift_jit,resumable_jit}"]
    LIVE -->|"moves_update_source / moves_push_source\ncall_move_mask / steals_field"| RVM["字节码与 MIR 解释执行器\nsrc/cel-nested-vm/src/{eval,eval_bytecode,eval_compiled}.rs"]
```

### 1.1 Cranelift JIT 的 Arena 裸句柄与真实原地更新入口

审计 `src/cel-nested-vm/src/cranelift_jit.rs`（第 189–214 行）及 `cranelift_jit/{lower,ops,vec,binary}.rs` 确认以下关键实现事实：

| 运行时容器 | `JitContext` 存储结构 | 引用计数语义 | `moved = 1` 触发入口与物理行为 | 函数返回回收机制 |
| :--- | :--- | :--- | :--- | :--- |
| `String` (`HeapText`) | `texts: TextArena` | **无 per-buffer 引用计数**（按 `u64` 下标直接寻址缓冲区） | `VectorPlan::moves_update_source` 为真时，直接在原 `u64` 槽位末尾原地追加字节 | `can_rewind_texts` 水位回滚或随上下文释放 |
| `Vec<T>` (`Vector`) | `vecs: Vec<JitVec>` | **无 per-buffer 引用计数**（按 `u64` 下标直接寻址 `JitVec`） | `VectorPlan::moves_update_source` 为真时，直接在原 `JitVec` 缓冲区追加/覆盖元素 | `jit_binary_rewind` 回滚 `>= saved_vec_len` 子帧临时槽位 |
| `Binary` | `binaries: Vec<CowBinary>` | 底层字节带 `Arc`，但**Arena 槽位头（偏移/长度）按 `u64` 下标直接共享** | `VectorPlan::moves_update_source` **或 `binary_slice_plan.moved`** 为真时，原地改写该 `u64` 槽位的 `CowBinary` 头或尾缓冲区 | `jit_binary_rewind` 回滚 `>= saved_bin_len` 子帧临时槽位 |
| `Map<K, V>` | `maps: Vec<OrderedMap>` | 内部持久化树带 `Arc`，槽位按 `u64` 下标寻址 | `VectorPlan::moves_update_source` 为真时，原地更新当前 `u64` 槽位的 `OrderedMap` | `jit_binary_rewind` 回滚 `>= saved_map_len` 子帧临时槽位 |

需要特别指出的三处真实代码路径细节：
1. **JIT 实际调用的是 `VectorPlan::build(func, None)`（`native = false`）**：
   `cranelift_jit/lower.rs:6996` 调用 `VectorPlan::build(func, None)` 并通过 `plan.moves_update_source(b_idx, op_idx)`（读取 `plan.updates` 集合）决定 `moved` 标志；`resumable_jit.rs:1115`、`eval.rs:960`、`eval_bytecode.rs:627`、`eval_compiled.rs:279` 同样全部走 `VectorPlan::build`。而 `VectorPlan::for_native` / `dead_slots_for_native_update` / `plan.retire` 在全仓**没有任何生产调用方**（属于已退役 LLVM AOT 后端的死代码，且其 `native = true` 分支的 `tracked` 过滤掉了 `Struct`/`Enum` 聚合体寄存器，不能用于聚合根活跃度判断）。
2. **所有不深拷贝只搬运槽位句柄的 MIR 操作**：
   - `call_function`（`lower.rs:2279`）将实参的 `u64` 槽位句柄直接传给被调函数；
   - `Op::Field`（`ops.rs:1685`）、`Op::Extract`（`ops.rs:1722`）直接切片复制聚合体内部的 `u64` 字段句柄；
   - `Op::Record`（`ops.rs:1678`）、`Op::Make`（`ops.rs:1697`）、`Op::Array` 直接将源操作数的 `u64` 句柄拼入目标聚合体；
   - `Op::WithField`（`ops.rs:1690-1695`）克隆旧结构体全部槽位句柄（`regs[source.0].clone()`）仅替换被修改字段，**其余未改字段仍与原结构体共享同一 `u64` 句柄**；
   - `Op::MapGet`（`ops.rs:1536`）对非 `Copy` 值始终执行 `lower_deep_clone`；而 `Op::Index`（`ops.rs:1660`）与 `Op::Clone` 默认执行 `lower_clone_value`，**唯独当目标寄存器命中 `find_elided_clones`（`lower.rs:4536-4799`）时会跳过深拷贝，直接共享原容器元素句柄**。
3. **JIT 独立的 `analyze_binary_slices` 原地标志旁路（`lower.rs:12314, 13438`）**：
   `lower.rs:12314` 计算 `moved` 时采用了逻辑或：`vector_plan.moves_update_source(...) || binary_slice_plan.moved.contains(...)`。而 `analyze_binary_slices` 在第 13438 行无条件将 `func.parameters` 中的所有 `Binary` 参数加入 `unique` 集合，对死后切片直接置 `moved = true` 原地改写槽位！

### 1.2 Resumable / Actor VM 的槽位墓碑（`Option<Value>`）模型

审计 `src/cel-nested-vm/src/lib.rs:501-526`、`call_stack.rs:443` 与 `resumable_values.rs:145, 275, 415, 483`：
- 可恢复状态机帧寄存器组为 `registers: Vec<Option<Value>>`。
- `VectorPlan::call_move_mask` 仅当调用方实参寄存器 `r` 在调用点后彻底死亡（`!live.contains(&r)`）且在实参列表中仅出现一次时置位 `1`，触发 `take_return(r)` 将 `registers[r.0]` 置为 `None`；当调用方在只读调用后仍需使用 `r` 时，`live.contains(&r) == true`，掩码位恒为 `0`，`call_stack.rs:443` 走 `self.read(*reg)` 保留原槽位非空。

## 2. 现状漏洞审计：已实测复现的 4 类静默数据错乱根因

在当前 `next_perf` 上，通过 `./target/release/cel eval --program` 已实测确认 **4 类**编译期零报错、运行期直接静默篡改存活数据的漏洞：

### 2.1 漏洞一：结构体字段投影被 `str_concat` / `binary_concat` 原地篡改

- **根因链路**：
  1. `src/celc-ownership/src/lib.rs:1229, 1232` 将 `"str_concat"` 与 `"binary_concat"` 列入整函数只读白名单 `is_readonly_builtin`，允许 `binary_concat(x.b, <<4, 5>>)` 在不移动 `x.b`、也不 `clone` 的情况下通过检查，且后续允许继续读取 `x.b`。
  2. MIR 降级生成 `t0 = Op::Field { source: x, index: 0 }` 与 `y = Op::BinaryConcat { left: t0, right: t1 }`。
  3. `VectorPlan::build`（`vector_liveness.rs:703-709`）仅检查临时寄存器 `!live.contains(&t0)`（忽略了共享同一句柄的聚合根 `x` 仍在 `live` 中！），将 `BinaryConcat` 记入 `plan.updates`（`moved = 1`），原地把 `<<4, 5>>` 追加进 `x.b` 的槽位。
- **最小复现与实测结果**：
```cel
struct BoxBin { b: Binary }

main(): {u64, u64} ->
    x = BoxBin { b: binary_concat(<<1, 2>>, <<3>>) },
    y = binary_concat(x.b, <<4, 5>>),
    {len(x.b), len(y)}.
// 期望输出: ["3", "5"] | 当前实测输出: ["5", "5"]（String 字段同理输出 ["hello_MUT", "hello_MUT"]）
```

### 2.2 漏洞二：被误判为只读的 `str_concat` 辅助函数写穿调用方父帧字符串

- **根因链路**：
  1. `param_is_strictly_readonly`（`lib.rs:1319`）因 `str_concat` 在 `is_readonly_builtin` 中，将 `helper(s: String): String -> str_concat(s, "_MUT")` 的参数 `s` 推导为 `readonly_params = [true]`。
  2. 调用方 `r = helper(s)` 免 `clone` 传入父帧存活句柄；`helper` 内 `VectorPlan::build` 见入参寄存器在 `TextConcat` 后无本函数内后续读取，签发 `plan.updates`（`moved = 1`），直接在父帧 `TextArena` 槽位上原地追加 `"_MUT"`。
- **最小复现与实测结果**：
```cel
helper(s: String): String -> str_concat(s, "_MUT").

main(): {String, String} ->
    s = str_concat("hel", "lo"),
    r = helper(s),
    {s, r}.
// 期望输出: ["hello", "hello_MUT"] | 当前实测输出: ["hello_MUT", "hello_MUT"]
```

### 2.3 漏洞三：`READONLY_STD_PREFIXES` 一刀切白名单导致返回值句柄别名串改

- **根因链路**：
  1. `src/celc-ownership/src/lib.rs:1241-1261` 的 `READONLY_STD_PREFIXES` 将 `std::filename::` 等 23 个标准库模块的所有函数所有参数硬编码为只读。
  2. `stdlib/std/filename.cer:25` 的 `filename:join("", b)` 直接执行 `return b`，导致调用方 `s` 与返回值 `r` 同时存活并指向同一个 `TextArena` 槽位；后续对尾次使用的 `r` 执行 `str_concat(r, "_CORRUPTED")`（合法触发 `moved = 1`）时同步改坏了 `s`。
- **最小复现与实测结果**：
```cel
import std.filename.

main(): {String, String} ->
    s = str_concat("hel", "lo"),
    r = filename:join("", s),
    r2 = str_concat(r, "_CORRUPTED"),
    {s, r2}.
// 期望输出: ["hello", "hello_CORRUPTED"] | 当前实测输出: ["hello_CORRUPTED", "hello_CORRUPTED"]
```

### 2.4 漏洞四：Cranelift JIT `analyze_binary_slices` 将只读借用 `Binary` 入参当作独占槽位原地切片

- **根因链路**：
  1. `binary_slice(b, 1, 3)` 属于合法只读内置函数，因此 `helper(b: Binary): Binary -> binary_slice(b, 1, 3)` 的参数 `b` 被合法推导为只读借用（`readonly_params = [true]`）。
  2. 然而 `src/cel-nested-vm/src/cranelift_jit/lower.rs:13438` 的 `analyze_binary_slices` 无条件假定所有 `&p in &func.parameters` 均为函数独占（`unique.insert(p)`），并在第 13518 行将非临时 `Op::Slice` 加入 `binary_slice_plan.moved`（`lower.rs:12314` 强制置 `moved = true`），调用 `call_binary_slice_u64_moved` 直接把父栈帧 `JitContext.binaries[handle]` 槽位的偏移和长度原地截断成子切片！
- **最小复现与实测结果**：
```cel
helper(b: Binary): Binary ->
    binary_slice(b, 1, 3).

main(): {u64, u64} ->
    b = binary_concat(<<10, 20>>, <<30, 40>>),
    s = helper(b),
    {len(b), len(s)}.
// 期望输出: ["4", "2"] | 当前实测输出: ["2", "2"] —— 调用方的 Binary 长度与内容被原地截断！
```

## 3. 现状易用性审计：手写 `clone` 泛滥成因与设计禁区

统计 `stdlib/std/*.cer`（86 个模块）共有 **335 处显式 `clone(`**。前端导致机械式 `clone` 泛滥的三处断层如下：
1. **单层推导断流（`lib.rs:1319, 1378`）**：`Probe` 只认 `is_readonly_builtin`，完全不查用户函数与跨模块函数的 `readonly_params`，两层以上只读辅助函数调用链立刻退化为要求移动/克隆。
2. **`case` 无条件移动消费（`lib.rs:1143, 1292, 1334`）**：`scan_match` 与 `Probe` 对 `case scrutinee of ...` 写死 `self.expr(scrutinee, true)`，纯只读分支判断或读取变体字段也被迫 `case clone(x)`。
3. **未读参数反被判消费（`lib.rs:1345`）**：`probe.read && !probe.consumed` 导致未在函数体内读取的预留参数（`_ctx`）反而不具备只读属性。

同时维持两条明确禁区：
- **拒绝全局隐式 Auto-Clone**：避免掩盖 `lists:append(xs, item)` 漏接返回值的逻辑 bug，并杜绝循环内隐式触发 `lower_deep_clone`（`cranelift_jit.rs:946`）造成静默 $O(N^2)$ 退化。
- **拒绝一等公民局部裸指针 `&T` 变量**：`celc-hir/src/lib.rs:1168` 尚未实现聚合体 `&T` 的 MIR/Async/JIT 降级，不引入跨栈帧裸内存指针与扩容 UAF 风险。

## 4. 目标架构方案设计（前端精确契约 + MIR 唯一性守卫 + JIT 真值对齐）

### 4.1 跨层单一真值源：MIR `Function.borrowed_params` 元数据与热路径保持

若在 MIR 层把所有函数参数一刀切视为“可能被借用（禁止原地修改）”并沿 `Op::Phi` 传播，会导致所有**按值独占移入**的消费型入参函数与循环发生严重性能退化：
- `push1(xs: Vec<u64>): Vec<u64> -> vec_push(xs, 1)` 会丧失原地 `push` 退化为整表复制；
- 递归构造 `build(n, acc) -> build(n - 1, vec_push(acc, n))` 以及标准库 `maps:merge(m, other)`（`maps.cer:55`）、`maps:without`（`maps.cer:81`）、`vec:concat`（`vec.cer:79`）中的入参累加循环会全部被 `Op::Phi` 染成 `moved = 0`，从 $O(N)$ 退化为 $O(N^2)$；
- `append(s: String, tail: String) -> str_concat(s, tail)` 会丧失左缓冲原地扩容并在子帧回卷前不断推高 Arena 槽位水位。

**解决方案：下沉精确借用参数位掩码 `borrowed_params`**
1. 在 `celc_mir::nested::Function`（`src/celc-mir/src/nested.rs:215`，同步纳入 `exec_wire.rs` 序列化）新增字段：
   ```rust
   /// Bit i is true iff `parameters[i]` may hold a caller-retained (read-only borrowed) handle.
   /// Empty vector means unannotated MIR (conservatively treated as `true` for safety in standalone MIR tests).
   pub borrowed_params: Vec<bool>,
   ```
   并提供辅助方法：
   ```rust
   pub fn is_param_borrowed(&self, param_idx: usize) -> bool {
       self.borrowed_params.get(param_idx).copied().unwrap_or(true)
   }
   ```
2. **生成规则**：在 `celc_mir::nested::lower`（及 `celc-async-mir` 段降级）时，直接写入前端 4.3 节求解出的 `readonly_params[func_name]` 布尔向量（对于明确消费的 Owned 参数，如 `push1` 的 `xs`、`build` 的 `acc`、`maps:merge` 的 `m`、`append` 的 `s` 以及 Actor Handler 的独占 `state`，该位精确为 `false`；对于只读借用参数，如 `helper_slice` 的 `b`、`append` 的 `tail`，该位精确为 `true`；对于无调用方借用的 `main` 或异步恢复段独占槽，均为 `false`）。
3. **三处后端消费者严格对齐同一真值源**：
   - **`VectorPlan::build`（`vector_liveness.rs`）**：仅当 `function.is_param_borrowed(idx) == true` 时，才将真实参数寄存器 `function.parameters[idx]`（绝不假设 `0..len` 连续编号）标为 `param_aliased = true`！因此所有消费型 Owned 参数与 Actor `state` 均保持 `param_aliased == false`，**100% 保持循环与尾递归的 `moved = 1` 原地更新**！
   - **`analyze_binary_slices`（`cranelift_jit/lower.rs:13438`）**：仅当 `!func.is_param_borrowed(idx)` 时才允许将 `Binary` 参数 `func.parameters[idx]` 放入 `unique`（且严禁任何 `Field`/`Extract`/消除克隆的 `Index` 存活根投影寄存器进入 `unique`），彻底修复**漏洞四**，同时保留独占 `Binary` 参数的原地切片优化！
   - **`find_elided_clones`（`cranelift_jit/lower.rs:4587`）**：在判定 `Op::Call { name, args }` 的第 `idx` 个实参是否允许省去调用前 `Op::Index`/`Op::Clone` 深拷贝时，强制要求 **`callee.is_param_borrowed(idx) && is_readonly_param(callee, idx)`**。这从构造上保证了：只要调用方省去了 `xs[i]` 的深拷贝并把共享元素句柄传给 `callee` 的第 `idx` 位，`callee` 内部该参数位就必然满足 `is_param_borrowed(idx) == true`（禁止原地修改），彻底封死跨函数局部 Clone 消除带来的别名漏洞！

### 4.2 第一道防线：`celc-mir::vector_liveness` 穷举式 Fail-Closed 别名与 `WithField` 原地写回守卫

清理并统一 `src/celc-mir/src/vector_liveness.rs`：移除全仓无调用方的死代码 `VectorPlan::for_native` / `dead_slots_for_native_update` / `retire`（或若保留测试辅助接口，其根活跃度必须独立在全量非 Copy 寄存器集 `!kind.is_copy_value()` 上求解，绝不复用只跟踪 4 类容器的精简 `tracked`），主战场锁定在 `VectorPlan::build`（`native = false`，此时 `is_tracked(r)` 即 `!function.kinds[r.0].is_copy_value()`，已完整包含所有含堆字段的 `Struct`、`Enum`、`Option`、`Result`、`Array` 及全部容器）。

#### 4.2.1 穷举式 Fail-Closed 别名、聚合根与单步字段来源传播

为每个寄存器 `r` 维护三项静态属性：
- `param_aliased[r]: bool`：该寄存器是否可能持有调用方父栈帧仍存活的只读借用句柄；
- `alias_roots[r]: SmallVec<[Reg; 4]>`：与该寄存器共享内部或自身 `u64` 句柄的所有本函数内聚合体/源寄存器集合；
- `field_origin[r]: Option<(Reg, usize)>`：当且仅当 `r` 由单条 `Op::Field { dest: r, source: parent, index: f }` 直接定义时记录 `Some((parent, f))`（用于 4.2.2 节识别结构体与 Actor `state.field` 的 `Field -> 变异 -> WithField` 原地回写链）。

初始化：遍历 `for (idx, &param_reg) in function.parameters.iter().enumerate()`，若 `!function.kinds[param_reg.0].is_copy_value() && function.is_param_borrowed(idx)`，置 `param_aliased[param_reg.0] = true`。

随后在函数 CFG 上对**全部 `celc_mir::nested::Op` 变体做穷举匹配不动点传播**（对非 Copy 目标寄存器，禁止使用静默放行的 `_ => {}`；任何未来新增或未显式归类的非 Copy 指令一律走 **Fail-Closed 保守分支**：`param_aliased = true` 并合并全部非 Copy 操作数及其根）：

| 指令分类 | 覆盖的 `celc_mir::nested::Op` 变体 | `param_aliased[dest]` 规则 | `alias_roots[dest]` 规则与原理 |
| :--- | :--- | :--- | :--- |
| **1. 纯标量 / Copy 输出或无输出** | `Len`, `Capacity`, `Test`, `Equal`, `Binary`, `Unary`, `TextQuery`, `CallUnit`, 以及 `dest` 为 `is_copy_value()` 的任意指令 | `false` | `∅`（纯值无 Arena 槽位句柄） |
| **2. 分配全新独立容器句柄的操作** | `Const`(非 Copy), `MapNew`, `BinaryNew`, `VecNew`, `VecFrom`, `TextClone`, `VecClone`, `TextConcat`, `TextSplice`, `TextTruncate`, `BinaryPush`, `BinaryConcat`, `Slice`, `MapPut`, `MapGet`(JIT 恒 `lower_deep_clone`), `VecPush`, `VecInsert`, `VecReserve`, `VecClear`, `VecExtend`, `VecTruncate`, `VecReverse`, `VecSwap`, `WithIndex`, `MapRemove`(`updated`/`dest`), `VecPop`(`updated`/`dest`), `VecRemove`(`updated`/`dest`), 以及保留在 MIR 中的 `Clone` 与 `Index` | `false` | `∅`（当 `moved = 0` 时后端总是分配独立新槽位；当 `moved = 1` 时其输入 `source` 自身已在原地消费点通过唯一性校验并彻底死亡。注：JIT `find_elided_clones` 仅在 `dest` 所有下游使用均为纯只读指令时才消除 `Clone`/`Index`，一旦下游存在 `VecPush`/`TextConcat` 等更新操作就绝不消除，因此 `vec_push(clone(x.xs), 1)` 的新副本可安全原地复用） |
| **3. 控制流 SSA 汇合** | `Phi { dest, sources }` | `any(param_aliased[s])` | `⋃ alias_roots[s]`（**不把 `s` 自身加入根集**：`Phi` 是控制流多前驱同一逻辑值的汇合而非聚合拆包；这样局部循环累加器 `acc_phi = Phi(acc_init, VecPush(acc_phi, x))` 保持 `alias_roots = ∅` 与 `moved = 1`，而外部存活结构体字段经分支 `Phi` 汇合后仍完整保留 `{box_reg}` 根！） |
| **4. 聚合提取、构造与部分字段更新** | `Field { dest, source, index }`（同步记录 `field_origin[dest] = Some((source, index))`）, `Extract { dest, source, .. }`, `WithField { dest, source, value, .. }`, `Record { dest, fields }`, `Array { dest, elements }`, `Make { dest, payload: Some(p), .. }` | `any(param_aliased[op_src])`（遍历该指令所有非 Copy 输入操作数 `op_src`） | `⋃ ({op_src} ∪ alias_roots[op_src])`（覆盖 `Field`/`Extract` 裸取子槽位、`WithField` 保留未改字段句柄、以及 `Record`/`Make`/`Array` 拼装存活字段句柄的全部别名路径！） |
| **5. 受前端非逃逸契约保护的函数调用** | `Call { dest, name, args }` | `false` | `∅`（由 4.3 节禁令 2 严格保证：任何 `borrowed_params[k] == true` 的实参及其解构/投影绝不可能随被调函数返回值逃逸） |
| **6. 未来新增未知指令兜底（Fail-Closed）** | 未来扩展的未显式分类 `Op` | `true` | `⋃ ({op_src} ∪ alias_roots[op_src])` |

#### 4.2.2 兼容结构体与 Actor `state.field` 原地回写（`pending_with_field`）的唯一性条件

在 `src/celc-mir/src/nested.rs:757-826`（`vector_mutation` + `update_local_place`）中，对结构体字段和 Actor 状态字段的原地修改（如 `maps:put(app.env, k, v)`、`maps:put(state.catalog, k, v)`、`vec:push(state.items, x)`，乃至多层嵌套字段 `vec:push(state.inner.items, x)`）会被降级为标准三步序列：
1. `t0 = Op::Field { source: s, index: f }`
2. `t1 = Op::VecPush / Op::MapPut / ... { source: t0, ... }`
3. `s_new = Op::WithField { source: s, index: f, value: t1 }`

在逆向活跃度扫描到达第 2 步判断 `t0` 能否原地修改时，**根对象 `s` 必然在 `live` 集合中**（因为紧随其后的第 3 步 `WithField` 还要读取 `s` 以拷贝其余未修改字段）。若不区分“后续仅被同一字段 `WithField` 覆写并死去”与“后续仍被其他代码读取原字段”，所有结构体字段和 Actor `state.field` 的容器更新都会从 $O(1)$ 退化为 $O(N)$ 拷贝！

为此，我们直接复用并扩展 `vector_liveness.rs:663, 749, 820-827` 已有的 `pending_with_field: HashMap<Reg, usize>` 逆向追踪表：
- 逆向扫描先经过第 3 步 `WithField { source: s, index: f, value: t1 }`：若 `s` 在 `WithField` 之后不再存活且 `s` 自身满足唯一拥有，则 `WithField` 记入 `plan.updates`，并登记 `pending_with_field.insert(s, f)`；在第 2 步与第 3 步之间若有任何其他指令读取 `s`，现有第 821 行 `pending_with_field.remove(&reg)` 会立即将其注销。
- 在第 2 步判定 `source`（如 `t0`，或嵌套路径 `s.a.b` 下的内层投影）能否原地修改时，先沿 `field_origin` 向上收集连续命中 `pending_with_field` 的合法待覆写祖先链 `overwrite_chain`：
  ```rust
  // 沿 field_origin 回溯连续命中 pending_with_field 的待覆写祖先链 (例如 t_b -> (t_a, f_b) -> (s, f_a))
  let mut overwrite_chain: SmallVec<[Reg; 4]> = SmallVec::new();
  let mut cursor = source;
  while let Some((parent, f_idx)) = field_origin[cursor.0] {
      if pending_with_field.get(&parent) == Some(&f_idx) {
          overwrite_chain.push(parent);
          cursor = parent;
      } else {
          break;
      }
  }

  let uniquely_owned = !param_aliased[source.0]
      && !live.contains(&source)
      && alias_roots[source.0].iter().all(|root| {
          if !live.contains(root) {
              return true;
          }
          // 若 root 当前仍在 live 中，当且仅当它处于合法的紧邻 WithField 待覆写祖先链上，
          // 且当前 live 中不存在该链以外的任何其他存活寄存器共享该 root（防止提前保存的别名被篡改），才予以放行！
          overwrite_chain.contains(root)
              && !live.iter().any(|other| {
                  *other != source
                      && !overwrite_chain.contains(other)
                      && (*other == *root || alias_roots[other.0].contains(root))
              })
      });
  ```
- **双重验证效果**：
  - 对 `vec:push(state.items, x)`、`vec:push(state.inner.items, x)`、`maps:put(app.env, k, v)`：`state` / `app` 恰在 `overwrite_chain` 上且无旁路存活别名 → **`uniquely_owned == true`，100% 保持 $O(1)$ `moved = 1` 原地修改**！
  - 对漏洞一 `y = binary_concat(x.b, <<4, 5>>); {len(x.b), len(y)}`（无 `WithField` 回写，`overwrite_chain` 为空）以及先 `saved = state.items` 再 `vec:push(state.items, x)`（`saved ∈ live` 且共享 `state` 根）：**`uniquely_owned == false`，100% 阻断原地篡改**！

### 4.3 第二道防线：`celc-ownership` 逐参数位内置掩码与带解构/闭包污点闭包的最大不动点推导

#### 4.3.1 内置函数逐参数位只读表 `is_readonly_builtin_arg(name, arg_idx)`

修正 `src/celc-ownership/src/lib.rs:1225`，**明确将 `str_concat` 与 `binary_concat` 设为 `[false, true]`**（第 0 位 `left` 消费所有权，第 1 位 `right` 严格只读）：
- **`str_concat(left, right)` / `binary_concat(left, right)` → `[false, true]`**：
  - `left`（`arg_idx == 0`）为 `false`（消费）：在编译期直接拒绝 `binary_concat(x.b, ...)` 后继续读 `x.b`（漏洞一）以及 `helper(s) -> str_concat(s, ...)` 免克隆借用（漏洞二）；同时让 `append(s, tail) -> str_concat(s, tail)` 的第 0 个参数保持**独占 Owned（`borrowed_params[0] = false`）**，从而在 `append` 内部及循环累加时 **100% 触发 `moved = 1` 原地扩容**，零额外分配！而对 `Pair { a, b }` 部分移动 `p.a` 后仍需读 `p.b` 的合法代码，则由 4.2 节的 `alias_roots` 在 MIR 层兜底保护 `p`。
  - `right`（`arg_idx == 1`）为 `true`（只读）：拼接右侧片段永远免写 `clone`。
- **纯查询/切片/克隆内置函数 → 全参数位 `true`**：
  `len`、`str_len`、`str_eq`、`str_slice`、`str_contains`、`str_starts_with`、`str_ends_with`、`str_find`、`str_is_empty`、`str_clone`、`binary_slice`（漏洞四已由 4.1 节 `analyze_binary_slices` 同步 `borrowed_params` 彻底修复）、`binary_len`、`binary_is_empty`、`binary_eq`、`vec_len`、`vec_capacity`、`vec_is_empty`、`vec_get`、`vec_clone`、`map_get`、`map_has`、`map_is_empty`、`map_keys`、`map_values`、`map_entries`、`clone`、`print*`、`assert`、模式探针原语，以及 `value_builtins::signature(name)` 中返回新值或标量的纯值内建函数。

#### 4.3.2 移除 `READONLY_STD_PREFIXES`，实施覆盖模式解构与闭包捕获的最大不动点求解器

删除 `READONLY_STD_PREFIXES`（`lib.rs:1241-1261`）。利用 `celc_ownership::check(program)` 运行于 `link_modules` 与 `monomorphize` 之后（所有导入的 `std/*.ccm` 与 `cbin/*.ccm` 函数体及闭包展开函数均在 `program.items` 中）的架构特性，执行**乐观初始化 + 单调收缩（Greatest Fixed-Point）**求解：

1. **候选初始化 $R^{(0)}$**：
   对 `program.items` 中所有**非 `is_async` 且不含 `await` 表达式**的 `Item::Function(f)`，将其每个 `Owned` 参数位初始化为 `true`（`Copy` 参数恒无需移动）。未知外部函数/间接调用一律视为 `false`。
2. **以现有 `Probe` 消费判定为保守下界，维护完备的本地别名与解构污点闭包 `tainted: HashSet<String>`**：
   检查函数 `f` 的第 `i` 个参数 `param` 时，初始化 `tainted = { param.to_owned() }`，迭代收集所有从 `tainted` 派生出的非 `Copy` 本地绑定直至不动点：
   - **污点产生判定 `expr_produces_tainted_alias(expr, &tainted)`（必须覆盖模式脱糖原语与分支汇合！）**：
     1. **直接变量与投影**：`t ∈ tainted` 本身、字段访问 `t.f`、以及产出非 `Copy` 元素的下标访问 `t[k]`（除非外层显式包了 `clone(...)` / `vec_clone(...)` / `str_clone(...)` / `str_slice(...)` / `binary_slice(...)` 等分配独立新快照的原语）；
     2. **`case` 变体载荷解构绑定（`Op::Extract` 别名拦截）**：当 `case scrutinee of ...` 的 `scrutinee` 满足 `expr_produces_tainted_alias` 时，所有分支中 `Pattern::Variant { binding: Some(s), .. }` 绑定的非 `Copy` 载荷变量 `s` 必须加入 `tainted`！例如：
        ```cel
        unwrap_or(opt: Option<String>): String ->
            case opt of Some(s) -> s; None -> "" end.
        ```
        在 JIT 中 `Some(s)`（`Op::Extract`）提取出的 `s` 与 `opt` 内部共享同一个 `TextArena` `u64` 裸句柄；将 `s` 染入 `tainted` 后，分支尾返回 `s` 立即触发禁令 2，将 `unwrap_or` 的 `opt` 精确判为 `false`（非只读），彻底堵死通过枚举解构返回入参句柄的逃逸通道！
     3. **`celc-parser::list_patterns` 模式脱糖提取原语透传**：在 AST 中，列表、元组与嵌套模式匹配已被解析器脱糖为对内部辅助标记的调用（`list_patterns.rs:19-33`，包括 `MATCH_SUBJECT`、`VARIANT_PROBE`、`MATCH_UNWRAP`［在 `nested.rs:1427` 直接降级为 `Op::Extract`］、`CASE_BIND`、`MATCH_BIND`、`SEQUENCE_INPUT`、`MATCH_INDEXED_ITEM`、`SEQUENCE_ITEM`、`MATCH_INDEXED_TAIL`、`SEQUENCE_TAIL`）。尽管这些原语本身不原地改写被匹配对象，但只要其输入含 `tainted` 且产出非 `Copy` 值，**必须判定为产出污点别名**，将其绑定的临时变量与用户模式变量一并染入 `tainted`！
     4. **分支与块尾汇合值**：`if ... -> e1; _ -> e2 end`、`case ... of ... end` 以及代码块 `{ ...; tail }`，只要任一分支产出的值满足 `expr_produces_tainted_alias`，整个复合表达式即视为产出污点别名（从而拦截 `q = if c -> p; _ -> "x" end; return q`）。
   - **Cel 闭包捕获（`__cel_lambda_*_cap*`）精确处理**：
     核查 `celc-parser/src/lib.rs:294-310` 与 `bindings.rs:190-215` 可知，Cel 的 `Expr` 中无 `Expr::Lambda` 节点——所有匿名函数/闭包在解析绑定阶段均已脱糖为顶层函数 `__cel_lambda_<hash>_cap<N>`，且捕获的外部变量已作为额外尾实参 `arguments.push(Expr::Variable(var))` 追加到高阶调用点上：
     - 对于已单态化直连的高阶调用（如 `lists:any(xs, |x| x == target)`），捕获参数 `target` 作为普通实参进入下方**禁令 4**，不动点求解器会自动联立检查 `__cel_lambda_*_cap*` 的函数体：若闭包仅只读使用 `target` 则保持 `true` 免 `clone`；若闭包修改或将 `target` 返回逃逸，则自动收缩为 `false`！
     - 对于未单态化消解或作为一等函数值逃逸的闭包符号引用，按未知/消费位置直接 Fail-Closed 收缩为 `false`。
   - **四条单步收缩禁令（任一 `t ∈ tainted` 触犯即令 $R[f][i] = \text{false}$）**：
     - **禁令 1（任何变异或重赋值）**：`t`（或其字段 `t.f` / 下标 `t[k]`）出现在赋值左值（`=`、`+=` 等）或原地变异内置函数（`vec_push`、`map_put`、`str_push`、`binary_push` 等）的目标位。
     - **禁令 2（返回值、`try` 早退与分支尾逃逸）**：满足 `expr_produces_tainted_alias` 的表达式出现在 `Statement::Return(Some(e))`、函数体尾返回表达式、作为返回值的 `if`/`case`/块尾表达式、或 **`Expr::Unary { operator: "try", operand }`** 中。
     - **禁令 3（聚合构造器、字面量容器、推导式与跨 Actor 逃逸）**：满足 `expr_produces_tainted_alias` 的表达式出现在 `Expr::Record`（结构体/元组）、枚举变体构造器（`Some(...)` / `Ok(...)` 等）、`Expr::Array`、`Expr::BinaryLiteral`、`Expr::MapLiteral` 的 value 位、`Expr::Comprehension`、或 `send`/`spawn` 实参中。
     - **禁令 4（下游非只读槽位调用）**：满足 `expr_produces_tainted_alias` 的表达式作为第 `k` 个实参传给 `callee` 时，若既不满足 `is_readonly_builtin_arg(callee, k)`，也不满足当前轮 $R[\text{callee}][k] == \text{true}$（含间接调用），立即置 `false`。
     - **保守下界兜底**：凡未在只读规则中显式豁免的其他 `consume == true` 表达式位置，一律继承现有 `Probe` 置 `false`。

### 4.4 修正后的根冻结只读 `case` 模式匹配（`Binding.borrowed_view` + 沙箱试扫）

针对现有 `celc-ownership/src/lib.rs` 中 `live_borrow_of`（第 439–444 行）、`contains_borrow`（第 462 行）和 `EscapingBorrow`（第 997、1161 行）**只检查 `binding.kind == Kind::Borrow`** 的代码事实（仅填 `borrowed_from` 而保持 `kind` 为 `Owned` 不会触发任何守卫），本方案对 `Binding` 与 `Scanner` 做如下显式闭环改造：

1. **在 `Binding` 上新增显式只读借用视图标记 `borrowed_view: bool`**：
   ```rust
   struct Binding {
       kind: Kind,                   // 保留真实聚合/容器 Kind，以便 b.field / b[i] 精确推导成员类型
       moved: bool,
       moved_fields: HashSet<String>,
       borrowed_from: Vec<String>,   // 冻结的根变量名，如 ["x"]
       borrowed_view: bool,          // 新增：是否为只读 case 模式匹配绑定的借用视图
   }
   impl Binding {
       fn is_active_borrow(&self) -> bool {
           !self.moved && (self.kind == Kind::Borrow || self.borrowed_view)
       }
   }
   ```
2. **打通 `Scanner` 全路径借用与逃逸守卫**：
   - **根冻结守卫（`live_borrow_of`，第 439 行）**：条件由 `binding.kind == Kind::Borrow && !binding.moved` 升级为 **`binding.is_active_borrow()`**。只要只读模式绑定 `b` 在分支作用域内存活，对根变量 `root`（或其任何字段）执行修改立即触发 `AssignWhileBorrowed`（第 543、897 行），执行移动立即触发 `MoveWhileBorrowed`（第 614、655 行）！
   - **消费、构造、容器、`Let` 转绑、`try` 与返回逃逸守卫（`Scanner::expr`）**：
     - 当 `Expr::Variable(name)` 命中 `binding.borrowed_view == true` 且 **`consume == true`** 时（自动覆盖 `return b`、分支尾返回 `b`、`try b`、`q = b` `Let` 绑定、`Record { f: b }`、`{b, 1}`、`Some(b)`、`[b]`、`MapLiteral` value、以及传给非只读函数参数 `g(b)`），立即报告诊断 `MoveWhileBorrowed` / `EscapingBorrow`！
     - 当 `Expr::Field` 或 `Expr::Index` 的根变量为 `binding.borrowed_view == true`，且投影出的成员 `kind.is_owned()` 同时 **`consume == true`** 时（例如 `return b.sub_str`、`q = b.sub_str`、`Some(b.sub_str)`、`try b.res`、`non_ro_fn(b.sub_str)`），同样立即报告诊断拦截！（仅 `consume == false` 的只读访问或投影出 `Kind::Copy` 标量成员时放行）。
   - **跨挂起与跨进程守卫（`contains_borrow` / `await` / `send` / `spawn`，第 457、694、736 行）**：将 `binding.kind == Kind::Borrow` 统一替换为 `binding.is_active_borrow()`，杜绝 `borrowed_view` 跨越 `await` 或传入 `send`/`spawn`。
3. **`scan_match` 沙箱预扫与无损回退机制**：
   - 当 `scrutinee` 具有左值根变量 `root = Self::borrowed_root(scrutinee)`（且根变量当前未移动）时，`scan_match` 先克隆一份当前 `Scanner` 状态（沙箱副本）：
     - 在沙箱副本中以 `self.expr(scrutinee, false)` 只读校验 `scrutinee`；
     - 在每个分支中将绑定的非 `Copy` 模式变量（含脱糖后的临时模式提取绑定）设为 `borrowed_view: true, borrowed_from: vec![root.to_owned()]`，完整跑一遍真实 `Scanner` 分支检查。
   - **判定提交**：
     - 若沙箱副本在所有分支上产出 **0 条新增错误诊断**，说明该 `case` 100% 满足只读非逃逸与根冻结契约，直接采用沙箱扫描后的绑定状态（分支结束后模式变量随作用域自动销毁解除根冻结，原变量 `root` 保持未移动存活）！
     - 若沙箱副本产生了任何一条诊断（例如某分支确实要 `return b` 或解构消费 `b`），则丢弃沙箱副本，无损回退执行原有的按值消费路径 `self.expr(scrutinee, true)`（所有诊断码与既有移动语义 100% 保持兼容）。

## 5. 改动范围、稳定性核验与性能定量评估

### 5.1 修正后的逐文件改动清单

| 模块 / 文件路径 | 改动性质 | 预估净改动行数 | 具体修改内容 |
| :--- | :--- | ---: | :--- |
| `src/celc-mir/src/nested.rs` & `exec_wire.rs` | 元数据扩展 | ~35 行 | `Function` 新增 `borrowed_params: Vec<bool>` 及 `is_param_borrowed(idx)`，在 `nested::lower` 填充并在 `exec_wire` 编解码持久化 |
| `src/celc-mir/src/vector_liveness.rs` | 安全加固 + 字段回写豁免 | ~105 行 | 清理无调用方的 `for_native`/`retire`；在 `VectorPlan::build` 中基于真实 `function.parameters` + `is_param_borrowed` 初始化 `param_aliased`，实现穷举式 Fail-Closed `alias_roots` + `field_origin` 传播，并通过 `pending_with_field` 链豁免结构体/Actor 字段原地回写 |
| `src/cel-nested-vm/src/cranelift_jit/lower.rs` | JIT 真值对齐（含修漏洞四） | ~30 行 | `analyze_binary_slices`（第 13438 行）仅对 `!func.is_param_borrowed(idx)` 且无存活根投影的寄存器置 `unique`；`find_elided_clones`（第 4587 行）调用点消除要求 `callee.is_param_borrowed(idx) && is_readonly_param(callee, idx)` |
| `src/celc-ownership/src/lib.rs` | 安全修复 + 不动点 + 只读 `case` | ~240 行 | `str_concat`/`binary_concat` 改为 `[false, true]`；先支持 shadow 审计统计后移除 `READONLY_STD_PREFIXES`；实现覆盖 `Let`/模式解构原语（`MATCH_UNWRAP` 等）/分支汇合/`__cel_lambda_*_cap*` 闭包捕获/`p[i]`/`try` 的最大不动点求解器；新增 `Binding.borrowed_view` 与 `scan_match` 沙箱只读匹配 |
| `stdlib/std/*.cer` | Shadow 审计与精准修补 | 以 Dry-Run 实测报告为准 | 先用影子模式扫描全部 86 个标准库模块输出受影响调用点清单，补齐真实返回逃逸处的必要 `clone` |
| 三后端差分与性能槽位回归测试 | 全面验证 | ~200 行 | 覆盖 4 类数据篡改漏洞、`unwrap_or` 解构逃逸、深层别名链、`CEL_CLONE_ELISION=0/1`、`CEL_BORROW_SHADOW=1` 以及 `push1`/`build`/`maps:merge`/`state.field` 原地更新槽位水位断言 |

### 5.2 安全性与性能核验要点

1. **4 类静默篡改漏洞与解构逃逸全面闭环**：
   - **漏洞一（`BoxBin` 字段拼接）**：前端 `[false, true]` 在 `x.b` 后续仍被读取时直接编译期报错 `UseAfterMove`；部分移动结构体（`Pair { a, b }` 移动 `p.a` 后读 `p.b`）在 MIR 层由 `alias_roots`（无 `WithField` 回写）识别 `p ∈ live` 置 `moved = 0` 保护。
   - **漏洞二（`helper(s) -> str_concat(s, "_MUT")`）**：前端 `[false, true]` 将 `helper` 第 0 参精确判为 `false`（消费），调用方保留 `s` 时编译期直接拦截；而在合法尾次调用或 `s = helper(s)` 中，`helper` 因 `borrowed_params[0] == false` **继续享受 `moved = 1` 原地扩容**！
   - **漏洞三与模式解构逃逸（`filename:join("", s)` / `unwrap_or(opt)`）**：移除 `READONLY_STD_PREFIXES` 后，不动点禁令 2 通过 `expr_produces_tainted_alias` 完整捕获直接返回、本地转绑（`q = b; return q`）、枚举/列表模式解构载荷（`Some(s) -> s`、`MATCH_UNWRAP`、`MATCH_INDEXED_ITEM`/`TAIL`）以及 `try` 早退，编译期强制隔离句柄。
   - **漏洞四（`helper(b) -> binary_slice(b, 1, 3)` 原地截断）**：`helper` 保持只读 `[true]` 免 `clone` 调用，同时 `cranelift_jit/lower.rs:analyze_binary_slices` 读取 `func.is_param_borrowed(0) == true` 不再将 `b` 放入 `unique`，置 `moved = 0` 创建新 `CowBinary` 槽位头（共享底层字节 `Arc` 零字节拷贝，且绝不覆写父帧槽位！）。
2. **Owned 入参循环与结构体 / Actor `state.field` 热路径 100% 零性能回退**：
   - `push1(xs)`、递归 `build(n, acc)`、`maps:merge(m, other)`、`vec:concat(a, b)`：消费型参数 `borrowed_params = false` → `VectorPlan::moves_update_source == true`（`moved = 1`，严格保持 $O(N)$ 时间与 $O(1)$ 槽位复用）。
   - `vec:push(state.items, x)`、`vec:push(state.inner.items, x)`、`maps:put(app.env, k, v)`：命中 `field_origin` + `pending_with_field` 待覆写祖先链豁免 → **100% 保持 $O(1)$ `moved = 1` 原地修改**。
   - `append(s, tail) -> str_concat(s, tail)`：`borrowed_params = [false, true]` → 左参 `s` 走 `moved = 1` 原地扩容，右参 `tail` 免 `clone` 借用。

## 6. 分步落地与验证计划

1. **Step 1 — 标准库 Shadow Dry-Run 影响面扫描（不盲猜行数）**：
   - 在 `celc-ownership` 中先实现包含模式提取原语与本地别名闭包的 `infer_readonly_params` 与 `[false, true]` 内置掩码，对比旧版 `READONLY_STD_PREFIXES` 在全量 86 个 `stdlib/std/*.cer` 与 `tests/stdlib/*.cer` 上跑一次 Dry-Run 统计，列出所有真实逃逸却依赖了旧白名单的调用点并先行核实。
2. **Step 2 — 下沉 `borrowed_params` 至 MIR `Function`，加固 `VectorPlan::build` 与 JIT `lower.rs`**：
   - 扩展 `celc_mir::nested::Function` 与 `exec_wire.rs` 携带 `borrowed_params`；
   - 在 `vector_liveness.rs` 实现基于真实 `function.parameters`、穷举 Fail-Closed `Op` 分类以及 `field_origin` + `pending_with_field` 字段原地回写豁免的 `uniquely_owned` 守卫（清理 `for_native` 死代码）；
   - 在 `cranelift_jit/lower.rs` 同步修正 `analyze_binary_slices`（修漏洞四）与 `find_elided_clones`（对齐 `callee.is_param_borrowed`）。
3. **Step 3 — 正式切换前端不动点推导与 `Binding.borrowed_view` 只读 `case`**：
   - 删除 `READONLY_STD_PREFIXES`，启用 `Binding.borrowed_view` 全路径守卫与 `scan_match` 沙箱只读匹配，一次性修齐 Step 1 定位的标准库调用点。
4. **Step 4 — 三后端差分、双开关与热路径槽位水位回归验证**：
   - **三后端差分一致性**（Cranelift JIT vs Resumable/Bytecode VM vs MIR 解释器）：验证全部 4 类数据篡改用例及 `unwrap_or` 解构返回别名用例均输出正确未污染结果；
   - **优化开关正交矩阵**：在 `CEL_CLONE_ELISION=0` 与 `CEL_CLONE_ELISION=1` 下分别跑深层别名链用例（聚合根 `alive`/`dead`、`Field -> 变异 -> WithField` 单层与多层回写 vs 提前保存 `saved = s.items` 别名冲突、`Phi`/循环回边、只读 `case` 绑定与 `try`/构造逃逸拒绝、`Index`/`MapGet` 跨函数传递），并开启 `CEL_BORROW_SHADOW=1` 跑通编译器与全量 144 项 `tests/stdlib`；
   - **热路径原地更新硬断言**：在 `celc-mir` 与 `cel-nested-vm` 单测中直接断言 `push1`、`build(n, acc)`、`maps:merge`、`append(s, tail)` 以及结构体/Actor `vec:push(state.items, x)` / `maps:put(app.env, k, v)` 的 `VectorPlan::moves_update_source == true`，并断言循环执行前后 `JitContext` Arena 槽位数零线性膨胀。
