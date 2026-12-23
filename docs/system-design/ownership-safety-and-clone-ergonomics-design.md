# Cel 所有权内存安全加固与只读借用免 Clone 系统设计 `[目标架构规范]`

本文档针对 Cel 当前 `next_perf` 分支在所有权静态检查（`celc-ownership`）、SSA 活跃度原地更新优化（`celc-mir::vector_liveness`）以及底层执行引擎（Cranelift JIT / Resumable Actor VM）三者衔接处进行全链路代码审计，给出已复现的 **3 类静默数据错乱漏洞根因拆解**、**标准库 335 处手写 `clone` 泛滥的成因诊断**，以及一套**零底层 ABI 侵入、100% 编译期闭合的安全修复与免 `clone` 增强方案**。

本规范确立三条核心工程边界：
1. **内存与数据安全绝对优先（Fail-Closed）**：彻底对齐编译期所有权契约与 Cranelift JIT 无引用计数 Arena 句柄模型，堵死结构体字段投影、只读入参原地扩容、标准库前缀一刀切白名单导致的静默内存篡改，同时确保 Resumable / Actor VM 绝不触发空寄存器槽位（`None` Tombstone）异常。
2. **克制而精准地消除 75%–85% 机械式 `clone`**：在不引入全局隐式深拷贝（避免掩盖漏接返回值 bug 与循环隐式 $O(N^2)$ 退化）、不向 HIR/MIR/JIT 引入局部裸指针 `&T` 变量的前提下，通过**全程序调用图单调不动点只读参数推导**与**根冻结只读 `case` 模式匹配**，让绝大多数“只读传参”和“只读分支解构”天然免写 `clone`。
3. **热路径零性能倒退**：100% 保留局部变量尾次更新（如循环内 `s = str_concat(s, chunk)`、`xs = vec_push(xs, item)`）的 `moved = 1` 零拷贝原地扩容快路径，同时消除多层只读调用链上的冗余深拷贝与父栈帧 Arena 水位膨胀。

## 1. 底层物理内存与执行模型审计

要判断所有权层面的任何放宽是否安全，必须先锚定后端两个执行引擎对同一份 Typed MIR 的真实物理操作语义。

```mermaid
flowchart TB
    AST["链接与单态化后 AST (Program)\ncelc-project::link_modules + monomorphize"] -->|"包含本模块与所有导入 CCM2 模块完整函数体"| OWN["前端所有权与只读参数推导\nsrc/celc-ownership/src/lib.rs"]
    OWN -->|"阻断非法共享写与悬垂借用"| MIR["Typed MIR + Clone 消除\nsrc/celc-mir/src/{clone_elision,borrow_shadow}.rs"]
    MIR --> LIVE["VectorPlan 逆向活跃度与原地复用规划\nsrc/celc-mir/src/vector_liveness.rs"]
    LIVE -->|"for_native(f, true): retire 原地覆写集合"| JIT["原生栈后端: Cranelift JIT\nsrc/cel-nested-vm/src/cranelift_jit/"]
    LIVE -->|"build(f): updates / pushes / call_moves / field_steals"| RVM["可恢复帧后端: Resumable & Actor VM\nsrc/cel-nested-vm/src/{lib,call_stack,resumable_values}.rs"]
```

### 1.1 Cranelift JIT 的 Arena 裸句柄与帧水位回收模型

审计 `src/cel-nested-vm/src/cranelift_jit.rs`（第 189–214 行）及子模块 `lower.rs`、`vec.rs`、`binary.rs` 可确认以下四项物理事实：

| 运行时容器 | `JitContext` 存储结构 | 引用计数语义 | `moved = 1` 时的行为 | 函数返回回收机制 |
| :--- | :--- | :--- | :--- | :--- |
| `String` (`HeapText`) | `texts: TextArena` | **无 per-buffer 引用计数**（直接以 `u64` 槽位下标寻址底层缓冲区） | 直接在原 `u64` 槽位的缓冲区末尾原地 `push_str` 追加字节 | 受父帧水位保护或随上下文生命周期统一释放 |
| `Vec<T>` (`Vector`) | `vecs: Vec<JitVec>` | **无 per-buffer 引用计数**（直接以 `u64` 下标索引 `JitVec`） | `jit_vec_push1` 等直接在原 `JitVec` 上原地追加/修改元素 | `jit_binary_rewind` 回滚 `>= saved_vec_len` 的子帧临时槽位 |
| `Binary` | `binaries: Vec<CowBinary>` | 底层带 `Arc` 写时复制，但槽位句柄本身按 `u64` 下标寻址 | `moved != 0` 快路径直接修改原 `CowBinary` 槽位长度与内容 | `jit_binary_rewind` 回滚 `>= saved_bin_len` 的子帧临时槽位 |
| `Map<K, V>` | `maps: Vec<OrderedMap>` | 内部 `Arc` 共享结构，槽位按 `u64` 下标寻址 | `moved != 0` 快路径直接在当前槽位原地更新键值映射 | `jit_binary_rewind` 回滚 `>= saved_map_len` 的子帧临时槽位 |

由此决定两条关键执行行为：
1. **函数调用裸句柄直传**：`lower.rs:2279` 的 `call_function` 将调用方的 SSA 寄存器值（即 `u64` Arena 下标句柄）原封不动传给被调函数，调用点本身不做任何克隆或引用计数递增。
2. **结构体字段提取裸句柄直拷**：当执行 `t = Op::Field { base: x, .. }` 或枚举 `Op::Extract` 时，`t` 拿到的是与 `x` 内部字段**完全相同的 `u64` Arena 下标句柄**。相比之下，实测确认 `Vec` 下标读取 `xs[i]` 与 `map_get(m, k)` 在提取元素时会物化独立句柄，不会与外层容器内部槽位产生写穿透别名；唯独**结构体/元组/枚举投影**与**跨函数参数直传**会产生同一 `u64` 句柄的多处存活别名。

### 1.2 Resumable / Actor VM 的槽位墓碑（`Option<Value>`）模型

审计 `src/cel-nested-vm/src/lib.rs`（第 501–526 行）、`call_stack.rs`（第 443 行）与 `resumable_values.rs`（第 145、275、415、483 行）：
- 可恢复状态机帧的寄存器组定义为 `registers: Vec<Option<Value>>`。
- 当 `VectorPlan::call_move_mask` 判定某个实参寄存器 `r` 在调用点之后不再存活（`!live.contains(&r)`）且单次出现时，VM 调用 `take_return(r)` 将 `registers[r.0]` **置为 `None` 墓碑**；若后续仍有代码读取 `r`，运行时直接触发错误 `"SSA register N unavailable"`。
- 当 `r` 在调用点之后**依然存活**（`live.contains(&r) == true`）时，`call_move_mask` 对应位恒为 `0`，`call_stack.rs:443` 走 `self.read(*reg)`（克隆 `Arc` 支撑的 `Value` 句柄），父帧槽位始终保持 `Some(...)` 非空状态。
- 同理，`Field` 指令仅在 `VectorPlan::steals_field` 证明同一基本块后续紧跟覆盖同一字段的 `WithField` 且中间零读取时，才会执行 `steal_field` 置入 `Value::None`。

### 1.3 底层导出的两条物理安全不变量

综合上述两套后端，编译器前端与 MIR 活跃度分析必须且只需共同守住两条不变量：
- **不变量 I（原地修改全局唯一性）**：当且仅当某个 `u64` 容器句柄在整个调用栈的所有存活变量、存活聚合体根对象以及调用方父栈帧中**不存在任何其他别名**时，`VectorPlan` 才允许对该指令授予原地修改权限（`retire` / `updates` / `pushes`）。
- **不变量 II（只读借用零逃逸与零跨挂起）**：只读借用参数可以在同步调用链中任意向下游只读槽位传递，但**绝不允许跨越 `await` / Actor 挂起边界**，也**绝不允许直接或通过子字段投影逃逸进返回值、结构体/枚举构造器、数组/Map 字面量或闭包捕获环境**。

## 2. 现状漏洞审计：已复现的 3 类静默数据错乱根因

在当前 `next_perf`（`eabaf0c1`）上，通过 `./target/release/cel eval --program` 已实测复现 3 个不同路径触发的静默数据污染漏洞。它们在编译期零报错、运行期零崩溃，但会直接篡改其他存活变量的数据。

### 2.1 漏洞一：结构体字段投影被 `str_concat` / `binary_concat` 原地篡改

- **代码根因**：
  1. `src/celc-ownership/src/lib.rs:1229, 1232` 将 `"str_concat"` 与 `"binary_concat"` 列入 `is_readonly_builtin` 全参数只读白名单，导致 `Scanner::expr`（第 734 行）对第 1 个参数 `left` 传入 `consume = false`，允许直接传入结构体字段 `x.b` 或 `b.s` 而不报错、也不要求 `clone`。
  2. 在 Typed MIR 中，`x.b` 被降级为临时寄存器 `t0 = Op::Field(x, "b")`，随后执行 `y = Op::BinaryConcat { left: t0, right: t1 }`。
  3. `src/celc-mir/src/vector_liveness.rs:457-462` 将 `Op::TextConcat` 与 `Op::BinaryConcat` 的 `left` 视为可原地更新源（`native_update_source`），并在第 675 行仅检查 `!live.contains(&t0)`。由于临时寄存器 `t0` 用完即死（尽管拥有同一底层缓冲区的根结构体 `x` 依然在 `live` 中存活！），`VectorPlan` 错误签发原地覆写许可，直接把 `<<4, 5>>` 原地写进 `x.b` 的缓冲区。
- **最小复现代码（`.cer`）与实测输出**：

```cel
struct BoxBin { b: Binary }

main(): {u64, u64} ->
    x = BoxBin { b: binary_concat(<<1, 2>>, <<3>>) },
    y = binary_concat(x.b, <<4, 5>>),
    {len(x.b), len(y)}.
// 期望输出: ["3", "5"]
// 当前 next_perf 实测输出: ["5", "5"] —— x.b 被静默篡改！
// 同理 String 字段投影 str_concat(b.s, "_MUT") 实测输出 ["hello_MUT", "hello_MUT"]
```

### 2.2 漏洞二：只读入参在被调函数内被原地扩容篡改父帧数据

- **代码根因**：
  1. `src/celc-ownership/src/lib.rs:1267-1345` 的 `param_is_strictly_readonly` 在扫描 `helper(s: String): String -> str_concat(s, "_MUT").` 时，因 `str_concat` 在 `is_readonly_builtin` 中，误判参数 `s` 未被消费（`readonly_params["helper"] = [true]`）。
  2. 调用方执行 `r = helper(s)` 时，前端认为 `helper` 只读借用 `s`，无需 `clone(s)`，且调用后父帧的 `s` 继续存活；JIT 将 `s` 的 `TextArena` 裸句柄传入 `helper` 的 `Reg(0)`。
  3. `VectorPlan::for_native` 是纯函数内（Intra-procedural）活跃度分析：在 `helper` 内部，`Reg(0)` 在 `Op::TextConcat { left: Reg(0), .. }` 之后确实不再被 `helper` 读取（`!live.contains(&Reg(0))`），于是 JIT 原地在 `Reg(0)` 指向的父帧 `TextArena` 槽位末尾追加 `"_MUT"`，直接写穿调用方的 `s`。
- **最小复现代码（`.cer`）与实测输出**：

```cel
helper(s: String): String ->
    str_concat(s, "_MUT").

main(): {String, String} ->
    s = str_concat("hel", "lo"),
    r = helper(s),
    {s, r}.
// 期望输出: ["hello", "hello_MUT"]
// 当前 next_perf 实测输出: ["hello_MUT", "hello_MUT"] —— 调用方的 s 被子函数静默写穿！
```

### 2.3 漏洞三：`READONLY_STD_PREFIXES` 模块级一刀切白名单导致返回句柄别名污染

- **代码根因**：
  1. `src/celc-ownership/src/lib.rs:1241-1261` 硬编码了 `READONLY_STD_PREFIXES`，将 `std::filename::`、`std::lists::`、`std::maps::`、`std::binary::`、`std::str::` 等 23 个标准库模块下的**所有导出函数的所有参数**无条件标记为只读借用。
  2. 然而标准库中有多处函数在特定分支会把入参**原样作为返回值交出所有权**。典型如 `stdlib/std/filename.cer:24-27`：`filename:join(a, b)` 在 `a` 为空或 `b` 为绝对路径时直接执行 `return b`（在 `b` 为空时执行 `return a`）。
  3. 调用方传入存活变量 `r = filename:join("", s)` 时，因白名单豁免了移动检查，`s` 与返回值 `r` 在父栈帧中同时存活并持有**同一个 `TextArena` `u64` 句柄**。随后对 `r` 做尾次 `r2 = str_concat(r, "_CORRUPTED")`（此时 `r` 已死，满足原地扩容条件），原地修改 `r` 就同步污染了毫不知情的 `s`。
- **最小复现代码（`.cer`）与实测输出**：

```cel
import std.filename.

main(): {String, String} ->
    s = str_concat("hel", "lo"),
    r = filename:join("", s),
    r2 = str_concat(r, "_CORRUPTED"),
    {s, r2}.
// 期望输出: ["hello", "hello_CORRUPTED"]
// 当前 next_perf 实测输出: ["hello_CORRUPTED", "hello_CORRUPTED"] —— 返回值别名导致跨变量篡改！
```

## 3. 现状易用性审计：为什么当前手写 `clone` 泛滥

统计 `stdlib/std/*.cer`（86 个模块）可见共有 **335 处显式 `clone(` 调用**。仅以 `stdlib/std/filename.cer:13-28` 为例，`trim_trailing_seps` 与 `join` 短短十余行内就不得不手写 `is_drive_root_prefix(clone(bytes), n)`、`string:is_empty(clone(a))`、`pathtype(clone(b))` 等 6 处纯只读场景的机械式 `clone`。

结合 `celc-ownership/src/lib.rs` 逐行排查，当前迫使用户高频手写 `clone` 的根源在于前端静态分析器的**三处过度悲观断层**：

| 序号 | 前端断层位置 | 当前保守行为 | 导致的无效 `clone` 场景 |
| :--- | :--- | :--- | :--- |
| **痛点 1** | `Probe::expr`（`lib.rs:1319`）与单遍推导循环（`lib.rs:1378`） | `Probe` 只检查 `is_readonly_builtin`，**完全不查询其他用户函数或模块函数的 `readonly_params`** | 只要把一段只读逻辑拆成两层辅助函数 `f(x) -> g(x)`（如 `pathtype(b)` 内部调另一个只读辅助函数），外层函数就立刻丧失只读属性，所有调用方被迫写 `clone` |
| **痛点 2** | `Scanner::scan_match`（`lib.rs:1143`）与 `Probe`（`lib.rs:1292, 1334`） | 对 `case scrutinee of ...` 无条件执行 `self.expr(scrutinee, true)` 整值消费移动 | 哪怕 `case opt of Some(v) -> len(v); None -> 0 end` 只是看一眼分支标签或读取字段长度，`opt` 也会被立刻判为 `Moved`，逼迫用户在 `case clone(opt)` 上做整树深拷贝 |
| **痛点 3** | `Probe` 末尾判定（`lib.rs:1345`）与局部投影处理 | 要求 `probe.read && !probe.consumed`（未读取的参数反而判为非只读），且不支持字段只读传递链 | 接口预留的未用参数（`_ctx: Config`）、或者读取 `req.header.name` 仅传给下游只读函数的中间访问，统统触发调用点 `clone` |

### 3.1 明确拒绝的两条高风险路线

在设计免 `clone` 方案时，明确排除以下两条路线：
1. **拒绝“全局隐式 Auto-Clone（用后还存活就自动插深拷贝）”**：
   - **语义陷阱**：Cel 采用显式值更新语义（例如 `xs2 = lists:append(xs, item)`）。如果编译器静默插入隐式 `clone`，当用户误写成 `lists:append(xs, item),` 漏接返回值时，编译器不报错，而是在一份立刻被丢弃的隐式深拷贝上修改，原变量 `xs` 毫无变化，极难排查。
   - **性能悬崖**：`cranelift_jit.rs:946`（`needs_deep_clone` / `lower_deep_clone`）对嵌套容器（如 `Vec<String>`、`Map<String, Vec<User>>`）执行完整 $O(N)$ 树状深拷贝。若在循环体内静默触发隐式克隆，会悄无声息退化为 $O(N^2)$ 延迟毛刺。
2. **拒绝“引入一等公民局部引用变量 `let r: &T = &xs[i]`”**：
   - 审计 `src/celc-hir/src/lib.rs:1168-1174` 可知，当前一元 `&` 在 HIR 中仅占位返回 `Ty::Other("<borrowed-reference>")`（对结构体/容器直接报 `UnsupportedAggregateReference`），在 `src/celc-mir/` 中**没有任何降级实现**（`for x in &xs` 能工作仅仅因为语法解析器在 AST 层就将其脱糖成了下标循环）。
   - 若把裸指针局部引用贯穿 HIR → MIR → Async 状态机保存帧 → Cranelift JIT，不仅改动横跨近十个核心 crate，还会引入容器扩容重分配后的悬垂指针（UAF）风险。

## 4. 目标架构方案设计（两层协同闭合）

本方案采用**“编译后端物理守卫 + 编译前端精确不动点推导”**双保险架构：即使前端未来继续演进，MIR 层也绝不允许对任何非唯一句柄发出原地覆写指令。

### 4.1 第一层：`celc-mir::vector_liveness` 别名感知的原地修改守卫

在 `src/celc-mir/src/vector_liveness.rs` 的 `VectorPlan::analyze`（第 533 行）中，在逆向活跃度扫描前增加一次轻量级（$O(|V| + |E|)$）前向寄存器来源标记，识别两类**非独占底层缓冲区**的 SSA 寄存器：

1. **函数入参派生集 `param_aliased: Vec<bool>`**：
   - 初始将所有函数参数寄存器 `0..function.signature.parameters.len()` 标记为 `param_aliased[r] = true`。
   - 对所有不重新分配独立容器的透传/投影指令（`Op::Field`、`Op::Extract`、`Op::Phi`、寄存器别名拷贝），沿数据流前向传播：`param_aliased[dest] |= param_aliased[src]`。
   - **物理含义**：只要 `param_aliased[source] == true`，该 `u64` 句柄就可能由调用方通过只读借用传入并在父栈帧继续存活，子函数**绝对不能**对其标记 `retire`（JIT `moved = 1`）或 `updates`/`pushes` 原地覆写，必须分配新槽位输出更新结果。
2. **局部聚合体投影根映射 `projection_roots: Vec<SmallVec<Reg>>`**：
   - 当执行 `dest = Op::Field { base, .. }` 或 `dest = Op::Extract { value: base, .. }` 时，令 `projection_roots[dest]` 继承 `projection_roots[base]`（若 `base` 自身无上层根，则记录 `{base}`）；经过 `Op::Phi` 时合并各入边的根集合。
   - 当执行分配全新独立缓冲区的指令（如 `VecNew`、`TextConcat`、`BinaryConcat`、`Clone`、`VecClone`、`TextClone`、`Call`）时，`dest` 的 `param_aliased = false` 且 `projection_roots[dest]` 为空（4.2 节的不动点规则同时保证返回入参的函数绝不会被标为只读参数，因此调用方传入时必定已转移独占所有权或显式 `clone`）。

在此基础上，`vector_liveness.rs` 第 673–710 行的原地修改放行条件（同步覆盖 `native` 分支的 `retire` 与非 `native` 分支的 `pushes` / `updates`）统一升级为：

```rust
let uniquely_owned = !param_aliased[source.0]
    && !live.contains(&source)
    && projection_roots[source.0]
        .iter()
        .all(|root| !live.contains(root));
```

**关键协同收益**：
- 在 Cranelift JIT 与 Resumable VM 中，当 `moved = 0`（即未进入 `retire` / `updates`）时，`Op::TextConcat` 与 `Op::BinaryConcat` **总是分配一个全新的 `String` / `Binary` 结果槽位**，仅将 `left` 与 `right` 作为只读字节源拷贝，且返回值绝不与 `left` 共享句柄！
- 因此加上 `uniquely_owned` 守卫后：
  - **尾次局部变量**（`s = str_concat(s, "a")`）：`uniquely_owned == true` → `moved = 1` **100% 零拷贝原地追加**；
  - **存活结构体字段或只读函数入参**（`y = str_concat(b.s, "_ext")` 或 `helper(s) -> str_concat(s, "_MUT")`）：`uniquely_owned == false` → `moved = 0` **自动分配新缓冲并只读拼接，既不改坏 `b.s` / 父帧 `s`，也无需用户手写 `clone`**！

### 4.2 第二层：`celc-ownership` 精确参数位契约与全程序不动点推导

#### 改进 A：内置函数逐参数位只读判定 `is_readonly_builtin_arg(name, arg_idx)`

将 `src/celc-ownership/src/lib.rs:1225` 的粗粒度 `is_readonly_builtin(name)` 精确到参数位 `(name, arg_idx)`：
- 纯查询/比较/新建快照类内置函数（`len`、`str_len`、`str_eq`、`str_slice`、`str_contains`、`binary_slice`、`binary_len`、`binary_eq`、`vec_len`、`vec_is_empty`、`map_get`、`map_has`、`map_keys`、`print`、`clone` 等）：所有参数位均为 `true`（只读且返回值不与入参共享可变无计数句柄）。
- `VectorPlan` 受 `uniquely_owned` 保护的非原地返回拼接原语（`str_concat`、`binary_concat`）：由于 `moved = 0` 时分配独立新缓冲且不逃逸原句柄，两个参数位在前端保持只读安全的充分条件已由 4.1 节物理闭合；而所有原地变异内置函数（`vec_push`、`map_put`、`str_push`、`binary_push` 等第 719–724 行拦截项）的容器目标位严格维持可变独占检查。

#### 改进 B：删除 `READONLY_STD_PREFIXES`，升级为全链接 AST 单调不动点推导

**天然跨模块优势（零 `CCM2` 格式变更）**：
审计 `src/celc-project/src/lib.rs:242-256` 与 `src/cel-eval/src/lib.rs:228-233, 561-571` 已证实：`celc_ownership::check(ast)` 运行在 `link_modules` 与泛型单态化 `monomorphize::specialize` **之后**。每个内嵌的 `std/*.ccm` 和外置 `cbin/*.ccm` 在 `CCM2` 中均保存了二进制序列化 AST `decoded.program`，链接后所有被调用的标准库函数与跨模块函数（如 `__cel_mod_3_std_8_filename__join`、`__cel_mod_3_std_5_lists__contains`）的完整函数体都在同一个 `program.items` 列表中。

因此直接删除 `READONLY_STD_PREFIXES`（第 1241–1261 行），在 `celc_ownership::check(program)` 中运行确定性的**乐观初始化 + 单调收缩最大不动点（Greatest Fixed-Point）求解器**：

```mermaid
flowchart LR
    Init["初始化 R(0)\n所有非 async / 无 await 函数的 Owned 参数\n初始设为只读候选 true"] --> Step["每轮扫描候选参数 p_i\n核查 4 条严格非逃逸只读禁令"]
    Step --> Check{"本轮是否有任何\n参数从 true 降为 false?"}
    Check -->|"是 (通常 2~4 轮)"| Step
    Check -->|"否 (已达最大不动点)"| Freeze["冻结 readonly_params 表\n交付 Scanner 严格检查全程序"]
```

1. **初始集合 $R^{(0)}$**：
   - 对 `program.items` 中的每个 `Item::Function(f)`（排除 `f.is_async` 及函数体内含 `await` 挂起表达式的函数），将其每个 `Owned` 类型参数 $p_i$ 初始设为 $R^{(0)}[f][i] = \text{true}$。
   - 不在 `program.items` 中的未知外部符号/FFI/函数变量间接调用，除非命中 `is_readonly_builtin_arg`，否则只读位恒为 `false`（Fail-Closed）。
2. **单步收缩禁令（触犯任一条即永久降级为 `false`）**：
   - **禁令 1（原地变异或重赋值）**：$p_i$（或其字段/下标路径）作为 `=`、`+=` 等赋值左值，或作为 `vec_push`、`map_put`、`str_push`、`binary_push` 等原地变异原语的目标容器。
   - **禁令 2（返回值或尾表达式逃逸）**：$p_i$（或其非 `Copy` 字段投影 `p_i.field`、或绑定自 $p_i$ 的局部非 `Copy` 别名）出现在 `Statement::Return(Some(e))`、函数体尾返回表达式、或作为返回值的 `if`/`case` 分支尾表达式中。
     *（效果：`filename:join(a, b)` 因存在 `return a` 和 `return b`，第一轮即被精准标为 `[false, false]`，彻底堵死漏洞三；而 `filename:is_drive_root_prefix(bytes, n)`、`filename:pathtype(path)`、`string:is_empty(s)` 返回的是 `bool` / 字面量 / 新切片，自动推导为 `[true, ...]`！）*
   - **禁令 3（构造器、容器与跨进程逃逸）**：$p_i$（或其非 `Copy` 子投影）被放入 `Expr::Record`（结构体/元组构造）、枚举变体构造器（如 `Some(p_i)`）、`Expr::Array`、`Expr::BinaryLiteral`、`Expr::MapLiteral` 的 value 位、列表推导式输出或 `send`/`spawn` 实参中。
   - **禁令 4（下游非只读调用传播）**：$p_i$（或其非 `Copy` 子投影）作为第 `k` 个实参传给 `callee` 时，若 `callee` 既不满足 `is_readonly_builtin_arg(callee, k)`，也不满足当前 $R^{(t)}[\text{callee}][k] == \text{true}$，则立即降级为 `false`。
3. **收敛性与递归友好性**：
   - 全程序参数槽位总数为有限值 $M$，布尔位只会单调从 `true` 翻转为 `false`，最多 $M$ 轮必终止（常规调用深度 2–4 轮收敛）。
   - 移除旧版 `probe.read == true` 的限制：未读取参数（`_unused`）天然满足四条禁令，保持 `true`。
   - **原生支持只读递归函数**：例如递归查找 `lists:contains(xs, item)` 或树高度遍历 `height(node)`，因自身递归调用时 $R^{(0)}$ 为 `true` 且无任何分支触发禁令 1–3，不动点收敛后保持 `true`，彻底消除递归只读遍历的 `clone`。

#### 改进 C：根冻结只读 `case` 模式匹配（Read-Only `scan_match`）

将 `src/celc-ownership/src/lib.rs:1142` 的 `scan_match` 升级为**“可借用预判 + 根变量借用冻结”**两阶段机制：
1. **可借用预判（`can_borrow_match`）**：
   当 `scrutinee` 是具备明确根变量 `root` 的左值路径（局部变量 `x` 或字段路径 `x.field`），且预扫描所有 `arms` 确认：
   - 没有任何分支消费（移动、随分支返回值逃逸、装入构造器/容器）模式绑定的非 `Copy` 载荷变量 `binding`；
   - 没有任何分支在分支体内对根变量 `root` 执行赋值修改或整值移动；
   则启用只读匹配模式，以 `self.expr(scrutinee, false)` 扫描被匹配对象，**匹配结束后原变量 `x` 依然完整存活可用**。
2. **分支内根冻结保护（复用现有 `borrowed_from` 基础设施）**：
   在只读匹配模式下，若分支模式绑定了非 `Copy` 载荷变量 `b`（如 `Some(b)`），将其 `Binding.borrowed_from` 设为 `vec![root.to_owned()]`。如此无需新增额外规则，`Scanner` 现有的 `AssignWhileBorrowed`（第 543 行）、`MoveWhileBorrowed`（第 615 行）与 `EscapingBorrow`（第 1161 行）守卫自动闭环生效；一旦预检发现某分支确实需要夺取载荷所有权，则平滑回退至原有的 `self.expr(scrutinee, true)` 按值移动语义。

## 5. 改动范围、稳定性保障与性能评估

### 5.1 逐文件改动清单与规模预估

| 模块 / 文件路径 | 改动性质 | 预估净改动行数 | 具体修改内容 |
| :--- | :--- | ---: | :--- |
| `src/celc-mir/src/vector_liveness.rs` | 安全加固 | ~45 行 | 在 `VectorPlan::analyze` 中计算 `param_aliased` 与 `projection_roots`，对 `retire`（JIT）与 `pushes`/`updates`（VM）统一施加 `uniquely_owned` 唯一性门控 |
| `src/celc-ownership/src/lib.rs` | 安全修复 + 推导升级 | ~165 行 | 拆分逐参数位 `is_readonly_builtin_arg`；移除 `READONLY_STD_PREFIXES`；实现跨函数单调不动点 `infer_readonly_params`；升级 `scan_match` 支持只读根冻结匹配 |
| `stdlib/std/*.cer`（按需） | 暴露隐患修复 | ~5–20 行 | 移除 `READONLY_STD_PREFIXES` 后，编译器若抓出标准库内真实存在“入参随返回值逃逸却未 `clone`”的潜伏调用点，按编译器定位逐处修补（同时后续可顺手清理标准库中多余的只读 `clone`） |
| `src/cel-eval/tests/ownership_deep.rs` & `src/celc-mir/` 单元测试 | 回归测试覆盖 | ~120 行 | 新增 3 类静默数据错乱双引擎（JIT + MIR）回归测试、跨多层/递归只读调用免 `clone` 测试、只读 `case` 与分支内冲突拦截测试 |
| `celc-hir` / `celc-async-mir` / `cranelift_jit` / `CCM2` 编解码 | **零修改** | **0 行** | 完全复用现有 Typed MIR、Arena 布局、可恢复帧结构与 `CCM2` 模块序列化协议 |

### 5.2 边界场景与异常安全性核验矩阵（空指针 / 空值 / 并发 / 热更）

| 潜在风险维度 | 底层触发机制 | 本方案的闭合保障 | 核验结论 |
| :--- | :--- | :--- | :--- |
| **Cranelift JIT 内存串改 / 缓冲区写穿** | 两个存活寄存器或父子栈帧持有同一 `TextArena`/`JitVec` `u64` 句柄，其一触发 `moved = 1` | `vector_liveness` 严禁 `param_aliased` 与父根仍存活的 `Field`/`Extract` 投影走 `moved = 1`；不动点推导严禁只读参数随返回值逃逸产生同帧双句柄别名 | **彻底根除** |
| **Resumable / Actor VM 空值墓碑（`None`）** | `call_move_mask` 误把仍存活的借用实参标为死亡，触发 `take_return` 将槽位置 `None` | `call_move_mask` 严格基于调用方自身逆向活跃度 `!live.contains(&arg)`；只读调用后若调用方仍需读 `arg`，则 `arg ∈ live`，掩码位必为 `0`，槽位恒非空 | **零空值风险** |
| **悬垂指针 / 容器扩容 UAF** | 局部裸指针指向 `Vec` 内部元素内存地址，扩容 `realloc` 后失效 | 全程不引入 `&T` 裸内存地址局部变量；所有借用均为编译期句柄级只读契约 + 作用域内根冻结（`AssignWhileBorrowed`） | **物理上不可能发生 UAF** |
| **跨 `await` / Actor `receive` 挂起失效** | 异步函数挂起压栈时捕获借用状态，或 Actor 状态跨消息点悬空 | 不动点推导入口硬性排除 `is_async` 及含 `await` 的函数（第 1384 行保留并加固），挂起边界强制要求独占 `Owned` 值 | **严格隔离** |
| **循环 `Op::Phi` 与回边别名** | 循环体内读取外部结构体字段或在回边传递参数句柄 | `param_aliased` 与 `projection_roots` 在 `Op::Phi` 节点上执行不动点并集传播；循环回边活跃集由 `VectorPlan` 现有 `live_in`/`live_out` 完整覆盖 | **循环不动点闭合** |
| **热代码升级（`code_change` / `.cpr`）** | Actor `upgrade` 转换旧状态时发生部分移动或别名泄漏 | `scan_actor`（第 1363 行）使用同一套升级后的 `Scanner` 与 `readonly_params` 对 `upgrade` 块执行完整所有权校验 | **一致受保护** |

### 5.3 编译期与运行期性能影响定量分析

1. **运行期热路径（零回退 + 正向降载）**：
   - **局部累加循环（零回退）**：`while i < n { buf = str_concat(buf, piece), i += 1 }` 中，`buf` 为函数局部独立变量，旧寄存器在拼接后立即死亡，`param_aliased == false` 且 `projection_roots` 为空，`VectorPlan` 100% 继续签发 `moved = 1` 原地扩容。
   - **跨层只读传参（显著正收益）**：消除多层辅助函数与 `std` 模块只读调用前的冗余 `clone(...)`，特别是对 `Vec<T>` / `Map<K, V>` / 嵌套业务结构体省去了 $O(N)$ `lower_deep_clone`，并减少了父栈帧在 `jit_binary_rewind` 前积压的临时槽位数。
   - **共享投影拼接（用必要分配换取正确性）**：对 `y = str_concat(b.s, "_ext")`（且 `b` 后续仍存活），从原先“错误覆写 `b.s`”变为分配一个新 `String` 槽位存放 `y`，这是保证语义正确所必需的唯一分配。
2. **编译期耗时（`< 0.1 ms` 量级）**：
   - `vector_liveness` 新增的 `param_aliased` 与 `projection_roots` 仅在函数级小整数 `Reg(usize)` 数组上做位传播，无哈希表开销。
   - `celc-ownership` 不动点求解器仅遍历 AST 表达式节点传播布尔位向量，常规工程在 2–4 轮内收敛，单次编译增量耗时 `< 50 µs`，且 `std/*.ccm` 在构建期已预编译为二进制 `CCM2` AST，零源码重解析开销。

## 6. 分步落地与验证计划

1. **Step 1 — 建立 3 类数据错乱失败基线测试并加固 `vector_liveness.rs`**：
   - 将第 2 节的三个最小复现用例写入双后端（JIT + MIR）集成测试，确认修复前稳定复现篡改行为。
   - 在 `src/celc-mir/src/vector_liveness.rs` 中实现 `param_aliased` 与 `projection_roots` 传播，守住 `for_native`（`retire`）与 `build`（`pushes` / `updates`）的 `uniquely_owned` 条件。
2. **Step 2 — 实现逐参数内置掩码与跨函数单调不动点推导，移除 `READONLY_STD_PREFIXES`**：
   - 在 `src/celc-ownership/src/lib.rs` 中替换 `READONLY_STD_PREFIXES` 为全程序 `infer_readonly_params` 最大不动点求解器，修复任何暴露出的标准库潜伏越权返回调用点。
   - 验证 `filename:join("", s)` 返回值逃逸被精准拦截，同时验证多层只读用户函数链、只读递归函数自动免 `clone` 编译通过。
3. **Step 3 — 升级 `scan_match` 支持根冻结只读 `case` 匹配**：
   - 实现 `can_borrow_match` 预检与模式绑定 `borrowed_from` 根变量挂接，覆盖只读 `case` 免 `clone` 与分支内写冲突拦截测试。
4. **Step 4 — 全量测试套件与影子借用审计回归**：
   - 跑通 `cargo test -p celc-ownership -p celc-mir -p cel-nested-vm -p cel-eval`。
   - 开启 `CEL_BORROW_SHADOW=1` 运行 `./target/release/cel test tests/stdlib`（全量 144 项标准库套件），确认零诊断回归、零内存篡改、零空槽位异常。
