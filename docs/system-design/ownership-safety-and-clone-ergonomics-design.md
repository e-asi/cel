# Cel 所有权安全加固与零心智负担只读借用系统设计（Ownership Safety & Read-Only Borrowing Architecture）

## 1. 背景与全链路漏洞审计

Cel 运行时采用**无 GC、按值语义 + Arena 槽位句柄复用（`TextArena` / `JitVec` / `CowBinary` / `OrderedMap`）**的高性能内存模型：

- 在 Cranelift JIT 与字节码/MIR 后端中，`String`、`Binary`、`Vec<T>`、`Map<K, V>` 在寄存器与聚合体槽位中表现为 `u64` Arena 句柄；结构体投影（`Op::Field`）、枚举解包（`Op::Extract`）、部分字段更新（`Op::WithField`）以及函数传参（`Op::Call`）默认只按位复制 `u64` 句柄而不做深拷贝。
- 仅当某个变异指令被编译期唯一性分析判定为 **`moved = 1`**（独占原地修改）或显式 `clone(...)` 被编译期判定为可消除时，运行时才直接原地覆写该 `u64` 槽位底层缓冲区，从而在累加循环与 Actor 状态更新上获得媲美手写 Rust/C 的 $O(1)$ 零拷贝吞吐。

在本次全链路代码审计与实机复现中，我们定位并复现了 **7 类破坏句柄唯一性不变量的静默写穿（Silent Data Corruption）漏洞**，以及既有 `READONLY_STD_PREFIXES` 前缀白名单和消费型 `case` 带来的心智负担问题：

| 编号 | 所在模块与根因位置 | 触发机理与实机复现现象 |
| :--- | :--- | :--- |
| **漏洞 #1** | `celc-mir/src/vector_liveness.rs` (`VectorPlan::build`) | 仅检查局部临时投影寄存器 `!live.contains(&t0)`，未追踪聚合根 `x` 的存活度：`x = BoxBin { b: ... }, y = binary_concat(x.b, <<4, 5>>)` 误判 `t0` 死亡并置 `moved = 1`，将存活的 `x.b` 静默篡改为长度 `5`（`BoxStr` 同理被篡改为 `"hello_MUT"`）。 |
| **漏洞 #2** | `celc-mir/src/vector_liveness.rs` (`VectorPlan::build`) | 未区分调用方保留句柄的只读借用入参与转移所有权的消费型入参：`helper(s) -> str_concat(s, "_MUT")` 在子函数末尾判定入参寄存器死亡并置 `moved = 1`，直接原地扩容写穿父栈帧中的 `s`。 |
| **漏洞 #3** | `celc-ownership/src/lib.rs` (`READONLY_STD_PREFIXES`) | 按模块前缀（如 `filename:`）一刀切豁免所有权移动，忽略了 `filename:join("", s)` 等恒等返回入参 `u64` 句柄的函数：返回值 `r` 与原变量 `s` 共享同一槽位，后续 `str_concat(r, "_CORRUPTED")` 直接污染 `s`。 |
| **漏洞 #4** | `cranelift_jit/lower.rs` (`analyze_binary_slices`) | JIT 在 `VectorPlan::build` 之外拥有独立的 `binary_slice_plan.moved` 分析，且硬编码将全部 `func.parameters` 插入 `unique` 集：`sub(b) -> binary_slice(b, 1, 3)` 被推导为只读入参后，JIT 走 `call_binary_slice_u64_moved` 原地截断父栈帧的 `b`。 |
| **漏洞 #5** | `celc-mir/src/clone_elision.rs` (`elide_function`) | 显式克隆消除仅检查投影临时寄存器 `!live.contains(&t0)` 而忽略存活聚合根 `x`：`dup(x: BoxStr) -> c = clone(x.s), Pair { b: x, c: c }` 中的显式 `clone(x.s)` 被当成死克隆直接删掉，导致 `p.b.s` 与 `p.c` 共享同一句柄。 |
| **漏洞 #6** | `celc-mir/src/clone_elision.rs` (`elide_function`) | 显式克隆消除未识别只读借用入参：`copy_it(s: String): String -> clone(s)` 被推导为只读入参 `[true]` 后，`clone_elision` 看到 `s` 在 `clone(s)` 后无后续读取，直接将 `copy_it` 优化为恒等返回 `s`，后续拼接返回值写穿调用方 `s`。 |
| **漏洞 #7** | `cranelift_jit/lower.rs` (`analyze_binary_slices`) | `analyze_binary_slices` 的反向活跃度原本仅追踪 `ValueShape::Binary` 寄存器而忽略 `Struct`/`Option`/`Result`/`Enum` 聚合包装器：当 `Binary` 句柄被封入存活结构体后对原寄存器切片时，无法感知存活聚合持有者。 |

## 2. 架构路线选型

针对上述问题，我们拒绝以下两条有根本缺陷的路线，采用**前端全程序最大不动点 + NLL 根冻结只读视图 + MIR 统一双向句柄唯一性分析（`alias_safety`）**的双保险架构：

1. **拒绝全局隐式 Auto-Clone**：隐式深拷贝会掩盖真实内存开销，使热路径与 Actor 状态循环退化为不可预测的 $O(N^2)$ 分配，违背 Cel 确定性配额与零隐藏分配哲学。
2. **拒绝贯穿 HIR/MIR/JIT 的一等 `&T` 裸指针 ABI**：将生命周期泛型与裸指针引入 SSA MIR、异步分段帧（`OwnedPlan`）及 Cranelift 寄存器分配会破坏按值可恢复协程帧与 `CEXE` 二进制格式简洁性。
3. **选定架构（零 ABI 膨胀、100% 物理唯一性闭环、零热路径回退）**：
   - **前端（`celc-ownership`）**：彻底移除 `READONLY_STD_PREFIXES`，在单态化全链接 AST 上运行**全程序最大不动点（Greatest Fixed-Point）只读参数推导 `infer_readonly_params`**；同时为 `case` 模式解构与 `list_patterns` 临时绑定引入带**非词法生命周期（NLL）续航追踪的根冻结只读视图（`Binding.borrowed_view`）**。
   - **中端（`celc-mir::alias_safety`）**：在 `nested::Function`（含 `CEXE` 二进制序列化）上携带 `borrowed_params: Vec<bool>`，经内联后运行**跨过程调用点活跃度精化 `refine_borrowed_params_interprocedural`**，并由无通配符穷举 44 种 MIR `Op` 的 **`FunctionAliasFacts`** 统一门控 `clone_elision` 与 `VectorPlan::build`（同时彻底删除无调用方的历史死代码 `VectorPlan::for_native` / `retire`）。
   - **后端（`cranelift_jit::lower`）**：`analyze_binary_slices` 与 `DirectSend` Arena 槽位弹出回收统一接入 `FunctionAliasFacts`，确保 JIT 与 MIR/字节码引擎遵循完全一致的物理句柄唯一性证明。

## 3. 前端设计：全程序最大不动点与 NLL 根冻结只读 `case`

### 3.1 移除 `READONLY_STD_PREFIXES`，建立精确原语契约与最大不动点 `infer_readonly_params`

1. **精确原语参数表（`is_readonly_builtin_arg`）**：仅对编译器已知不修改输入缓冲区、且返回值绝不复用输入 `u64` 句柄的内置原语（如 `len`、`str_len`、`str_eq`、`str_contains`、`str_find`、`str_slice`、`str_concat`、`binary_slice`、`binary_concat`、`map_get`、`map_has`、`vec_get`、`print` 等）标记对应入参槽位为只读。任何可能返回子值句柄或消费容器的原语默认 `false`。
2. **传递性挂起排除（Suspension Exclusion）**：先在全程序调用图上对 `is_async`、`await`、`std::time::sleep_ms`、`receive` 及 C1M 进程挂起原语（`__cel_proc_recv_wait`、`__cel_proc_gs_call`、`__cel_proc_gs_wait_event`）求传递闭包。任何可能挂起的函数一律退出 `readonly_params`（全置 `false`），杜绝借用句柄跨越协程帧挂起点。
3. **最大不动点求解（Greatest Fixed-Point）**：
   - 对所有非挂起函数的每个参数初始化乐观假设 `readonly = true`（空函数体消费桩除外，要求参数在函数体内实际发生只读读取 `require_read = true`）。
   - 在每轮迭代中，对候选参数 `p` 构建局部污染闭包 `tainted`（初值为 `{p}`，沿局部别名赋值 `q = t`、模式解构绑定、`list_patterns` 投影内建、`if`/`case` 分支表达式汇合及 `__cel_lambda_*_cap*` 闭包捕获单调传播），一旦触发以下**四条禁令**之一即永久翻转为 `false` 直至收敛：
     - **禁令 1（原地变异）**：`t ∈ tainted` 或其字段/下标投影出现在赋值左值（`=` / `+=`）或可变集合原语首参（`vec_push`、`map_put`、`str_push`、`binary_push` 等）。
     - **禁令 2（消费传参 / 早退传播）**：`t ∈ tainted` 传入任何 `readonly == false` 的函数参数位、间接函数指针调用，或被 `?`（`try`）/ `await` 消费。
     - **禁令 3（聚合逃逸 / 跨进程发送）**：`t ∈ tainted`（当其类型为 `Owned` 时）被装入 `Record`、元组、数组/二进制/Map 字面量、推导式、枚举变体构造器（`Some`/`Ok`/`Err`/自定义变体），或传入 `send`/`spawn` 跨 Actor/进程边界。
     - **禁令 4（返回值逃逸）**：`t ∈ tainted`（或其非快照投影表达式）出现在显式 `return` 或函数尾部隐式返回表达式中（仅 `clone(...)`、`str_slice`、`binary_slice`、`to_string` 等分配全新独立缓冲区的快照内建可净化污点）。

### 3.2 NLL 根冻结只读 `case` 模式匹配（`Binding.borrowed_view`）

针对 `case opt of Some(s) -> str_len(s); None -> 0 end` 或 `case xs of [h | t] -> ... end` 等只读解构场景：

1. **线性 $O(N)$ 预检防指数回溯**：仅当 `scrutinee` 自身类型为 `Owned` 且源于存活局部根路径 `root` 时，`scan_match` 先用 `local_is_strictly_readonly_in_scope` 线性预检所有分支绑定的 `Owned` 载荷变量；若任一分支消费或逃逸载荷（如 HTTP 二进制解析链在叶节点返回 `rest`），立即以单遍线性时间走消费型 `case`，从根源上消除嵌套 `case` 的 $O(2^K)$ 沙盒回溯。
2. **根冻结与逃逸阻断**：只读匹配分支中绑定的 `Owned` 变量（及只读 `__cel_list_pattern_*` 临时视图）标记 `borrowed_view = true, borrowed_from = root_closure(root)`。当其处于活跃期时：
   - 任何试图移动、重赋值或原地变异 `root`（或其字段）的操作均被 `live_borrow_of(root)` 拦截（报 `MoveWhileBorrowed` / `AssignWhileBorrowed`）；
   - 任何试图消费或返回视图变量本身的操作直接在 `Expr::Variable` / `Expr::Field` 消费路径报 `EscapingBorrow`。
   - 注意 `contains_borrow` 仅检查显式 `&T`（`Kind::Borrow`），不将只读使用 `borrowed_view` 产生 `Copy` 结果的尾部表达式误判为借用逃逸。
3. **非词法生命周期（NLL）精确续航过期**：`Scanner` 按词法深度 `scope_depth` 惰性维护待执行 AST 续航帧 `view_continuations`（覆盖后续语句、尾部表达式、复合子表达式右兄弟以及外层循环体）。一旦某个 `borrowed_view` 绑定在其声明深度 `>= decl_depth` 的所有未来执行路径上均不再出现，其对 `root` 的冻结立即原地解除——因此用户在 `case xs of [h | _] -> print(h); [] -> () end` 结束后下一行即可直接 `vec:push(xs, item)`，无需多余 `clone(xs)`。

## 4. 中端与 JIT 设计：统一句柄唯一性分析（`celc_mir::alias_safety`）

### 4.1 跨过程调用点精化（`refine_borrowed_params_interprocedural`）

为了同时满足语言规范（例如 `str_concat(a, b)` 在语言层不移动 `a`）与热路径极致性能（例如 `append(s, "!") -> str_concat(s, "!")` 在调用方 `s = append(s, "!")` 消费 `s` 时仍应享受 `moved = 1` 原地扩容）：

1. `nested::lower_profiles` 先将 `celc_ownership::infer_readonly_params` 的结果写入每个 `nested::Function.borrowed_params`（并随 `exec_wire.rs` 编入 `CEXE` 二进制镜像）作为安全上界 `ast_upper`。
2. 在 `inline::inline_small_helpers` 之后、`clone_elision::elide_redundant_clones` 之前，运行全程序单调不动点 `refine_borrowed_params_interprocedural`：
   - 闭合编译单元以格底 `borrowed_params = false` 起步（Rust 宿主入口每次调用均封送全新独立值，不存在父帧句柄共享）；
   - 遍历全程序所有 `Op::Call` / `Op::CallUnit` 调用点，对 `ast_upper[callee][k] == true` 的参数位，只要存在**任意一个**调用点满足以下任一共享条件，立即将 `callee.borrowed_params[k]` 单调翻转为 `true` 并继续向子调用传播：
     1. 实参寄存器 `arg` 在调用后仍存活（`live.contains(&arg)`）；
     2. 实参本身携带父帧只读借用血统（`facts.param_aliased[arg]`）；
     3. 实参与调用后仍存活的其他非 `Copy` 寄存器共享底层句柄（`facts.may_share_handle(arg, other)`）；
     4. 实参与同一次调用的另一参数位共享底层句柄（如 `f(x, x)` 或 `f(x, x.field)`）；
     5. 实参由 `Op::Index` / `Op::Clone` 读自某个在调用后仍存活或共享的容器（与 JIT `find_elided_clones` 严格对齐）。
   - 结果：当 `helper(s)` 被保留 `s` 的调用方调用时，`borrowed_params[0] = true`（彻底阻断写穿）；当 `s = append(s, "!")` 的所有调用方均在调用点消费 `s` 时，`borrowed_params[0] = false`（100% 保留 `moved = 1` 原地扩容）。

### 4.2 穷举式 `FunctionAliasFacts` 与双向 `may_share_handle`

`src/celc-mir/src/alias_safety.rs` 中的 `FunctionAliasFacts::analyze` 对全部 **44 种 `nested::Op`** 采用**无 `_ =>` 通配符穷举匹配**（未来新增任何 MIR 指令均由 `rustc` 强制显式分类，编译期 fail-closed）：

- **`param_aliased[r]`**：标记 `f.is_param_borrowed(idx)` 的非 `Copy` 入参寄存器，并沿 `Phi`、`Field`、`Extract`、`WithField`、`Record`、`Array`、`Make` 单调传播。
- **`alias_roots[r]` 与 `field_origin[r]`**：记录所有搬运槽位句柄的聚合祖先与直接字段投影路径；`Op::Phi` 仅继承入边的 `param_aliased` 与 `alias_roots`，绝不把前驱循环累加器自身当作聚合父根（保护循环累加器 $O(1)$ 原地更新）。
- **双向句柄共享关系 `may_share_handle(a, b)`**：同时捕获祖先-后代共享（`x` 与 `x.s`、`b` 与 `BoxBin { b }`）以及根已死亡后的同字段重复投影共享（`t1 = x.s; t2 = x.s`），同时通过 `field_path_from` 字段索引分叉证明无别名结构体的不同字段（`a = p.0` 与 `b = p.1`）物理互斥。

基于 `FunctionAliasFacts`，三条后端优化路径统一收口：

1. **`clone_elision.rs`（修复漏洞 #5、#6）**：将 `!live.contains(&source)` 升级为 `alias_facts.can_elide_clone(source, &live)`，并禁止同一函数内对满足 `may_share_handle(prev, source)` 的两个同源句柄重复消除克隆（保留 `clone(clone(a))` 链式消除）。
2. **`vector_liveness.rs`（修复漏洞 #1、#2，清理死代码）**：删除全仓零调用的 `for_native` / `retire`；`VectorPlan::build` 将 `pushes` 与 `updates` 统一升级为 `alias_facts.can_mutate_in_place(source, live, &pending_with_field)`。通过沿 `field_origin` + `pending_with_field` 追溯完整覆写链 `overwrite_chain`，**单层与任意深度嵌套结构体/Actor 状态更新（`vec:push(state.inner.items, x)`、`maps:put(app.env, k, v)`）在无侧向存活别名时 100% 保持 `moved = 1` 原地修改**。
3. **`cranelift_jit/lower.rs`（修复漏洞 #4、#7 及 `DirectSend` 提前回收边界）**：
   - `analyze_binary_slices` 的反向活跃度升级为追踪全部非 `Copy` 寄存器，入参仅在 `!func.is_param_borrowed(idx)` 时进入 `unique`，且 `plan.moved` 必须通过 `alias_facts.can_mutate_in_place`；
   - `DirectSend` 在 `move_mask != 0` 时清除任何 `param_aliased` 或含 `alias_roots` 参数的回收位，防止从 `ctx.maps` / `ctx.vecs` 提前弹出共享槽位。

## 5. 验证矩阵与结果

| 验证维度 | 覆盖范围与断言 | 结果 |
| :--- | :--- | :--- |
| **7 类静默写穿漏洞回归** | `src/cel-eval/tests/ownership_safety_and_perf_audit.rs`：覆盖漏洞 #1–#7，横跨 `MIR` / `Bytecode` / `CraneliftJit` 三引擎、`CEL_CLONE_ELISION=0/1` 及 `borrow_shadow` 审计 | 全部通过 |
| **只读不动点与 NLL `case`** | 多跳只读调用、递归只读扫描、`Option`/`Vec` 只读 `case` 后原地 `vec:push`、冻结期变异/逃逸负向拦截 | 全部通过 |
| **热路径 `moved = 1` 零回退** | `build_vec` 消费型入参循环、`append_bang` 调用点精化原地拼接、`push_state` 嵌套结构体 `st.inner.items` / `st.env` 原地更新均断言 `VectorPlan::moves_update_source == true` | 全部通过 |
| **全仓编译器、运行时与标准库套件** | `celc-ownership`、`celc-mir`、`celc-async-mir`、`celc-project`、`cel-nested-vm`、`cel-eval` 及 `./target/release/cel test tests/stdlib` | 0 失败 |
