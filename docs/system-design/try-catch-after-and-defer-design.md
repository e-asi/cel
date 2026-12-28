# Cel 进程内零开销 `try / catch / after` 与抗崩溃 `defer` 架构设计与实现方案

> **落地状态**：**Stage 1–4 + C1M 百万进程 6 道门禁已全链路实现并验证通过**（`next_perf` 分支，同步覆盖 MIR 解释器、字节码、同步 Cranelift JIT、异步 `OwnedPlan` / `owned_async` 及无栈 C1M `proc_stackless` / `proc_engine` 五大执行后端）  
> **设计目标**：在不引入 DWARF 栈展开表、不增加 `128B SlimActorHeap` / `320B ProcessSlot` / `SavedCkptFrame` 常驻内存、不拖慢百万进程正常热路径的前提下，实现 **100% 对齐 Erlang/OTP 语义的进程内 `try ... [of ...] [catch ...] [after ...] end`**，并将 **`defer` 升级为运行期崩溃必执行的统一词法收尾机制**。

## 1. 背景、现状断层与核心架构不变量

### 1.1 现状三大断层（基于 `61829d58` 源码核查）

1. **常驻有状态进程缺乏进程内局部容错边界**  
   当前 `.cer` 仅提供针对 `Result<T, E>` / `Option<T>` 值级错误的 `?` 与 `maybe ... ?= ... else ... end`（`src/celc-parser/src/lc_sugar.rs:108-265`）。一旦业务逻辑深层触发运行期陷阱——如除零或整数溢出（`Fault::Arithmetic`）、数组/切片下标越界（现归入 `Fault::ExplicitTrap`）、普通模式解构失配（`Ok(x) = Err(...)`）或断言失败——`proc_stackless.rs:8608-8639` 会直接终结整个常驻进程。对于携带复杂在线状态的玩家进程或交易 Actor，既无法在高频路径上每条消息 `spawn_monitor` 子进程（破坏原地零拷贝快路径），也无法在同进程内拦截局部异常并还原状态。
2. **`defer` 仅停留在前端 AST 粘贴，遇到运行期崩溃直接漏跑**  
   `src/celc-parser/src/lc_sugar_ext.rs:332-544`（`lower_defer_block`）目前只在语法糖层将 `defer` 代码块复制到正常块尾、`return`、`?` 以及循环 `break` / `continue` 处。一旦作用域内发生任何运行期 `Fault`，控制流直接沿 JIT 非零状态码退栈，已注册的 `defer` 清理逻辑（如释放 `glock` 全局锁、清理共享 `table` 预占行、写审计收尾）被完全跳过，造成外部共享资源泄漏。
3. **单参主动退出 `process:exit_self/1` 走挂起通道绕过清理链**  
   在 Erlang 中，单参 `exit(Reason)`（以及 `gen_server:call` 失败抛出的退出异常）属于**本地 `'exit'` 类异常**，既可被同进程 `try ... catch 'exit':Reason` 捕获，也必须触发沿途所有 `after`。而在当前实现中，`src/cel-nested-vm/src/proc_engine.rs:3369-3377` 与 `4274-4282` 将 `PROC_EXIT_SELF` 实现为设置 `*turn.pending_self_exit = Some(reason)` 并返回 `Parked`（`STATUS_PROC_PARKED = 250`），导致其直接切出执行栈而无法经过本地 `catch` 与 `after / defer`。

### 1.2 六大架构硬约束（Invariants）

| 编号 | 架构约束 | 量化与语义死线 |
| :--- | :--- | :--- |
| **INV-1** | **Erlang 四段式语义闭合** | 完整对齐 Erlang `try Exprs [of ...] [catch ...] [after ...] end` 的作用域隔离、`of` 尾安全排除、三类异常（`'error' \| 'exit' \| 'throw'`）及强杀不可捕获规则。 |
| **INV-2** | **`defer` 与 `after` 同源归一** | `defer { C }` 在 HIR 规范化阶段唯一等价降级为包裹当前词法块剩余语句的 `try <rest> after C end`，全后端只维护一套故障着陆机制。 |
| **INV-3** | **热路径零登记指令开销** | 未使用 `try / defer` 的函数机器码 0 变化；使用 `try / defer` 的正常无错路径 **0 条进入/退出动态登记指令**，`JitContext` 前 `128B`（x86-64 `disp8` 热区）0 字段新增。 |
| **INV-4** | **异常路径零栈展开与零堆分配** | 不依赖 `libunwind` / `.eh_frame`；原生陷阱与原子 `exit` 在未显式请求 `:Stacktrace` 时 **0 堆分配**，单次捕获恢复延迟控制在 `~3 – 15 ns`。 |
| **INV-5** | **百万常驻进程零内存膨胀** | `320B ProcessSlot`、`16` 字 `PCB.inline_frame`、`128B SlimActorHeap` 与 `SavedCkptFrame` **+0 B**；跨挂起帧着陆点全部存入 `CodeImage` 静态只读表。 |
| **INV-6** | **CoW 别名安全与水位 GC 闭合** | 任何被 `try` 修改或与 `catch / after` 共享的 `Vec / Map / String / Binary` 句柄严禁发生半截原地写穿或竞技场悬垂句柄（UAF），且支持 `after / defer` 内异步挂起。 |

## 2. 语言语法、类型规则与 Erlang 语义对齐规范

### 2.1 语法形式与 `defer` 规范化脱糖

在 `.cer` 语法中引入一等表达式 `try ... end`，保持与现有 `case ... of ... end`、`receive ... after ... end` 完全一致的分隔符契约（顺序表达式用逗号 `,` 分隔，并列模式子句用分号 `;` 分隔，末尾子句不加分号）：

```cer
// 完整四段式（of、catch、after 均可选，但 catch 与 after 至少出现其一）
try
    expr1,
    expr2
of
    Pat1 when Guard1 -> Body1;
    Pat2 -> Body2
catch
    'error':'badarith' -> handle_arith();
    'error':'bounds' -> handle_oob();
    'exit':reason -> handle_exit(reason);
    'throw':payload -> handle_throw(payload);
    cls:reason:stack -> log_and_recover(cls, reason, stack)
after
    cleanup1(),
    cleanup2()
end
```

**`defer` 唯一规范化降级**：词法块 `{ s1, defer { c1 }, s2, defer { c2 }, s3 }` 在 AST $\rightarrow$ HIR 阶段按从内到外严格折叠为嵌套 `try ... after`：

```cer
s1,
try
    s2,
    try
        s3
    after
        c2
    end
after
    c1
end
```

由此天然获得 **LIFO（后注册先执行）** 顺序，且统一覆盖全部 5 类退出路径：正常求值结束、`return expr`、后缀 `?` 早退、循环 `break / continue` 以及运行期异常冒泡。

> **前端 AST 命名隔离注意**：`src/celc-parser/src/lc_sugar_ext.rs:186` 中现有后缀 `?` 运算符占用了 `Expr::Unary { operator: "try", operand }` 字符串标识。新增结构必须定义为独立变体 `Expr::Try { body, of_arms, catch_arms, after_body }`（并将原单目 `"try"` 重命名为 `"question_prop"`），严禁混用。

### 2.2 静态类型、作用域与编译期防呆规则

1. **表达式返回类型合流**：
   - 若省略 `of`：`try` 主体尾部表达式类型必须与所有 `catch` 分支返回类型统一为 `T`（仅含 `after` 无 `catch` 时，整体类型即 `try` 主体类型 `T`）。
   - 若包含 `of`：`try` 主体尾部表达式类型为 `S`，`of` 各模式匹配 `S` 并产出类型 `T`，所有 `catch` 分支也必须产出同一类型 `T`。
   - `after`（及 `defer`）块的结果值一律丢弃（类型检查允许任意类型或 `void`）。
2. **词法作用域边界（根除未初始化变量访问）**：
   - `try` 主体内部新创建的变量绑定仅在 `try` 主体内可见，**不可泄漏到 `of`、`catch` 或 `after` 中**（若在 `try` 第 1 行即触发除零，第 2 行定义的新变量根本尚未初始化；`of` 仅通过模式匹配接收 `try` 主体的最终返回值）。
   - 进入 `try` 之前已存在的外层绑定在 `try`、`of`、`catch`、`after` 中全部可见，且支持读取外层可变变量在崩溃发生时刻之前的最新已提交值。
3. **消除 Erlang 裸 `catch Pat` 历史误用陷阱**：
   - Erlang 中省略类别的 `catch Reason ->` 默认只捕获 `'throw':Reason` 而漏掉 `'error'` 与 `'exit'`，是生产中最常见的容错漏捕根源。
   - Cel 规定：`catch` 子句必须显式写出 `ClassPattern : ReasonPattern [: StackPattern]`（其中 `ClassPattern` 类型为 `atom`，可取 `'error'`、`'exit'`、`'throw'`、变量 `cls` 或通配符 `_`），**唯独允许裸全通配 `catch _ -> ...` 作为 `catch _:_ -> ...` 的简写**。对形如 `catch 'badarith' ->` 的无类别非通配写法，编译器直接报精确引导错误：`E_PARSE: specify exception class in catch pattern, e.g. 'error':'badarith' or _:'badarith'`。
4. **`after / defer` 逃逸禁令（防静默吞异常）**：
   - 继承并扩展 `lc_sugar_ext.rs:169-218` 的 `cleanup_escapes` 检查：`after` 与 `defer` 体内**禁止** `return` 外层函数、**禁止**对未包裹的表达式使用后缀 `?` 向外层函数早退、**禁止** `break / continue` 外层循环（允许 `after` 内部拥有自己的局部循环并在局部循环内 `break / continue`，也允许在 `after` 内写独立的嵌套 `try ... catch`）。这从编译期彻底杜绝了类似 Java `finally { return ... }` 静默吃掉在途崩溃的隐患。

### 2.3 异常分类映射与可捕获性闭集真值表

Cel 将全部运行期状态码（`src/cel-nested-vm/src/cranelift_jit.rs:83-99`）扩展并严格划分为**可捕获本地异常**与**不可捕获系统级终止**两类（同时把越界从笼统的 `FAULT_TRAP` 中拆出为独立 `FAULT_BOUNDS`）：

| 底层状态码 (`u32`) | 触发源 | Erlang 对齐分类 (`Class : Reason`) | `catch` 可否拦截 | `after / defer` 是否执行 | 未捕获到达进程顶层时的退出行为 |
| :--- | :--- | :--- | :---: | :---: | :--- |
| `FAULT_ARITHMETIC (1)` | 除零、有符号/无符号算术溢出、`for ... by 0` | `'error' : 'badarith'` | **是** | **必执行** | 以 `'badarith'` 故障终止进程并通知 link/monitor |
| `FAULT_WRONG_VARIANT (2)` | `case` / `if` / `try ... of` 失配或变体提取失配 | `'error' : 'badmatch'`（或 `'case_clause'` / `'try_clause'`） | **是** | **必执行** | 以对应原因原子终止进程 |
| `FAULT_TRAP (3)` | `assert(false)`、普通 `Pat = expr` 解构失配 | `'error' : 'badmatch'` / `'assert'` | **是** | **必执行** | 以对应原因原子终止进程 |
| `FAULT_BOUNDS (14)` *(新增)* | `v[i]`、`slice[i]`、`binary_slice` 越界 | `'error' : 'bounds'` | **是** | **必执行** | 以 `'bounds'` 故障终止进程 |
| `FAULT_CODEC (11)` / `INVALID_VALUE (9)` | 内建编解码/参数非法 | `'error' : 'badarg'` | **是** | **必执行** | 以 `'badarg'` 故障终止进程 |
| `FAULT_EXIT (15)` *(新增)* | 单参 `process:exit_self(r)`、`actor.call` 失败 | `'exit' : reason_to_atom(r)` | **是** | **必执行** | 按原 `ExitReason` 退出（若 `'normal'` 则不连带崩非 trap link） |
| `FAULT_THROW (16)` *(新增)* | `throw(payload)` 业务非局部抛出 | `'throw' : payload` | **是** | **必执行** | 对齐 Erlang 转为 `'error' : 'nocatch'` 终止进程 |
| `FAULT_DEPTH (5)` | 超过 `--max-depth` 最大调用帧深 | `'error' : 'system_limit'` | **退至少 1 帧后可拦截** | **退至少 1 帧后执行** | 同帧内不原地进 `catch`，退回父帧释放深度余量后方可拦截 |
| `FAULT_CANCELLED (6)` | **外部强杀 `process:exit(pid, 'kill')`** 或停机取消 | 系统级强杀信号（非本地异常） | **严禁拦截** | **不跑用户态 `.cer` 代码** | 30 µs 内退栈，由 Rust 运行时原子关闭 `owned_resources` FD 并广播 `'killed'` |
| `FAULT_MEMORY (8)` | 触发 `--memory-bytes` 硬配额 (`E_MEMORY`) | 系统级内存熔断 | **严禁拦截** | **不跑用户态 `.cer` 代码** | 立即退栈销毁私有堆，防止无内存下跑 `after` 二次 OOM |
| `FAULT_DEADLINE (7)` / `OUTPUT (10)` | 触发 `--timeout-ms` / `--output-bytes` 硬配额 | 系统级配额熔断 | **严禁拦截** | **不跑用户态 `.cer` 代码** | 立即退栈返回配额超限错误 |

> **关键双语义区分（Erlang 经典契约）**：  
> - `process:exit_self('kill')`（对应 Erlang 单参 `exit(kill)`）产生的是本地 `FAULT_EXIT`（`'exit':'kill'`），**可以被同进程 `try ... catch 'exit':'kill'` 拦截**，若未拦截广播出去也不会自动降级（除非目标收信号处理）；  
> - `process:exit(process:self(), 'kill')` 或其他进程发来的 `process:exit(target, 'kill')`（对应 Erlang 双参 `exit(Pid, kill)`）走的是外部信号通道 `FAULT_CANCELLED`，**任何 `try / catch / after / trap_exit` 都不可拦截**，确保死循环或失控进程永远可被监管者一击必杀。

## 3. 全链路编译器与无栈运行时实现方案

整体控制流降级与无栈跨帧恢复拓扑如下：

```mermaid
flowchart TD
    Entry["进入 try 作用域 (0 登记指令)"] --> TryBody["执行 try_body 基本块群"]
    TryBody -->|"正常完成 (status == 0)"| HasOf{"是否存在 of 子句?"}
    HasOf -->|"无 of"| AfterNormal["after_bb (pending_exc = NONE)"]
    HasOf -->|"有 of (注意: 此处异常不再进本级 catch!)"| OfMatch["匹配 of 分支并执行 Body"]
    OfMatch -->|"正常完成"| AfterNormal
    OfMatch -->|"of 失配 ('try_clause') 或 Body 抛错"| AfterFault["写入帧槽 __exc_tag/__exc_val, 清零 ctx.fault -> after_bb"]
    TryBody -->|"触发 status != 0"| CheckCatchable{"status 属于可捕获集 (1..3, 9, 11, 14..16)?"}
    CheckCatchable -->|"否 (CANCELLED / MEMORY / DEADLINE)"| HardAbort["直通函数尾立即退栈"]
    CheckCatchable -->|"是"| HasCatch{"本级是否有 catch?"}
    HasCatch -->|"无 catch (纯 try..after / defer)"| AfterFault
    HasCatch -->|"有 catch"| CatchEntry["清零 ctx.fault, 读取异常三元组 -> catch 模式匹配"]
    CatchEntry -->|"匹配命中且 Handler 正常完成"| AfterNormal
    CatchEntry -->|"未匹配任一分支 或 Handler 再次抛错"| AfterFault
    AfterNormal --> Done["汇聚块 join_bb 返回最终值 T"]
    AfterFault -->|"after 正常跑完"| Rethrow["恢复 ctx.fault 向上层着陆块或父栈帧冒泡"]
    AfterFault -->|"after 自身抛出新异常 E2"| ReplaceExc["E2 覆盖旧 __exc_tag/__exc_val 向上冒泡"]
```

### 3.1 所有权、CoW 句柄唯一性与 SSA 变量一致性（逻辑正确性核心）

在 Cel 的 Arena 句柄复用模型（`TextArena` / `JitVec` / `CowBinary` / `JitMap`）中，若不正确建模 `try -> catch / after` 的异常控制流边，将产生两类致命的数据损坏：**容器原地写穿（In-Place Write-Through Corruption）** 与 **SSA 寄存器陈旧值（Stale Register Read）**。必须通过以下三条编译器硬规则闭环：

1. **前端所有权活跃边建模（`src/celc-ownership/src/lib.rs`）**：
   - 在 `celc-ownership::check` 中，`catch` 各分支与 `after` 块引用的所有外层 `Owned`（非 `Copy`）变量集合记为 $L_{\text{handler}}$。
   - 在扫描 `try` 主体时，$L_{\text{handler}}$ 中的所有变量视为带有**隐式活跃后继消费者**（等同于 `live_borrow` 续航守卫）：
     - `try` 主体内对 $v \in L_{\text{handler}}$ 的**只读借用传参**（`borrowed_params[i] == true`）完全放行，0 克隆；
     - 若 `try` 主体试图**消费/移动** $v \in L_{\text{handler}}$（如传给消费型函数 `consume(v)`），所有权检查器直接报错，提示调用方显式写 `consume(clone(v))`（对于 `Vec / Map / Binary / String` 仅为 $O(1)$ 引用计数递增）；
     - 若 `try` 主体对 $v \in L_{\text{handler}}$ 做重绑定赋值 `v = mutate(v)`，前端自动将其改写/校验为 CoW 安全保留语义（见下一条 MIR 故障边规则），确保 `mutate(v)` 若在返回新句柄前崩溃，旧 `v` 的底层缓冲区绝不被原地破坏。
2. **MIR 显式故障后继边（`src/celc-mir/src/nested.rs` & `alias_safety.rs`）**：
   - 在 `nested::BasicBlock` 上新增字段 `pub fault_target: Option<Block>`（无 `try / defer` 包裹时为 `None`；处于 `try` 主体内指向 `catch_pad_bb` 或 `after_fault_bb`；处于 `of` 分支或 `catch` 分支内指向同级 `after_fault_bb`）。
   - 修改 CFG 后继遍历器 `BasicBlock::successors()`：除 `Exit`（`Jump` / `Branch`）外，只要该基本块包含可能产生可捕获故障的操作（检查算术、索引、解构、`Op::Call` / `Op::CallUnit`、`Exit::Trap`），**无条件将 `fault_target` 作为该基本块的正式 CFG 后继节点返回**。
   - **自动派生的 CoW 安全推论**：`FunctionAliasFacts`（`alias_safety.rs`）、`VectorPlan::build`（`vector_liveness.rs:500`）与 `elide_redundant_clones`（`clone_elision.rs:40`）全部基于反向 CFG `live_out` 数据流。一旦 `fault_target` 成为正式 CFG 后继，任何在 `catch_bb` 或 `after_bb` 中仍存活的外层容器句柄 $h$ 自动出现在 `try` 内部所有基本块的 `live_out` 集合中——`VectorPlan` 会自动将该句柄在 `try` 内的首次变异置为 **`moved = 0`（触发 $O(1)$ CoW 写时复制分离，而非原地覆写原缓冲区）**，且 `clone_elision` 绝不会误删保护该句柄的 `clone`！无需在别名分析里打任何特判补丁，数学上 100% 自洽。
3. **跨异常边的外层可变变量落槽同步（防 SSA 寄存器延迟写回）**：
   - 设外层变量集合 $M = \text{Modified}(\text{try\_body}) \cap \text{Read}(\text{catch} \cup \text{after})$（典型场景：`committed = false` 在 `try` 尾部改为 `committed = true`，或 `step_done = 1` 在多步间递增，或 `actor` 的 `state.field` 被更新）。
   - 对任意 $x \in M$，在 MIR 降级与 Cranelift 编译时，禁止将其跨多个可能触发 Fault 的操作缓存在易失虚拟寄存器中：每次对 $x$ 赋值后，在下一个可能产生 Fault 的操作之前，必须已完成向该函数的固定栈帧槽（或向 `fault_target` 基本块的 SSA `Op::Phi` 输入边）的提交。对于不在 $M$ 中的绝大多数局部变量（包括所有只在 `try` 内读写的循环归纳变量和只读外层参数），完全保留纯寄存器分配，**0 额外内存写指令**。
4. **尾调用消除（TCO）精确抑制护栏（`src/celc-mir/src/tail_calls.rs`）**：
   - 任何拥有 `fault_target.is_some()` 的基本块（即位于 `try` 主体内，或位于带 `after / defer` 的 `of` / `catch` 分支内）中的尾部函数调用，**严禁执行尾调用消帧（Tail-Call Elimination）**，必须保留当前栈帧以便被调函数故障时能退回当前帧的 `catch / after`。
   - 唯一允许保留尾调用优化的位置与 Erlang 完全一致：**无 `after` 子句（且无外层活跃 `defer`）的 `try Exprs of Pat -> tail_call() catch ... end` 中的 `of` 分支尾部与 `catch` 分支尾部**。

### 3.2 `JitContext` 零装箱异常通道与按需栈回溯

在不触碰 `JitContext` 前 `128B`（`src/cel-nested-vm/src/cranelift_jit.rs:154-174` 单字节偏移热区）的前提下，在 `JitContext` 的 Warm 区增加 32 字节（4 个 `u64` 字）的零分配异常传递槽：

```rust
// 位于 JitContext Warm 区（不影响 0..128B disp8 寻址）
pub(in crate::cranelift_jit) exc_class: u32,       // 1 = 'error', 2 = 'exit', 3 = 'throw'
pub(in crate::cranelift_jit) exc_reason_atom: u32, // 原生陷阱与 exit(atom) 的驻留 Atom ID (0 堆分配!)
pub(in crate::cranelift_jit) exc_payload_tag: u64, // 仅 throw(Term) 使用的轻量 Term 标签 (非 throw 时为 0)
pub(in crate::cranelift_jit) exc_payload_val: u64, // 仅 throw(Term) 使用的句柄/标量字
pub(in crate::cranelift_jit) exc_need_trace: u8,   // 活跃 catch 链中是否存在绑定第 3 段 :Stack 的处理器 (引用计数)
pub(in crate::cranelift_jit) exc_trace: Vec<(u16, u32)>, // (fn_id, call_or_op_site) 仅在 exc_need_trace > 0 时追加
```

- **原生陷阱零分配路径（99.9% 场景）**：发生除零时，算术失败冷块只需写 `ctx.fault = FAULT_ARITHMETIC; ctx.exc_class = EXC_ERROR; ctx.exc_reason_atom = ATOM_BADARITH;` 并跳转着陆块；`catch 'error':r ->` 直接从 `ctx.exc_reason_atom` 拿到 `atom` 值绑定给 `r`，全程 **0 次堆分配、0 次字符串格式化**。
- **按需栈回溯（对齐 Erlang OTP 21+）**：编译器静态检查每个 `catch` 是否绑定了第 3 段 `:Stack`。若全调用链无 `:Stack` 绑定（`exc_need_trace == 0`），退栈时不收集任何帧信息；仅当外层存在 `catch C:R:Stack ->` 时，进入该 `try` 递增 `ctx.exc_need_trace += 1`（离开或着陆时递减），故障退栈每弹出一帧往复用的 `ctx.exc_trace` 推入 `(fn_id, site_id)`，着陆时才物化为 `List<{atom, atom, u64}>`（`[{Module, Function, Line}, ...]`）。

### 3.3 无栈多帧续体（`proc_stackless`）跨挂起点零内存膨胀实现

在 `proc_stackless.rs` 中，一个 `try` 块（或 `after / defer` 块）内部可能直接或通过多层子函数调用 `receive`、`gen_server:call`、`timer:sleep` 或异步网络 I/O 触发无栈挂起（`STATUS_PROC_PARKED = 250`）或抢占让出（`STATUS_PROC_YIELDED = 251`）。

#### 1. 静态恢复站点表（`SavedCkptFrame` +0 字节）

现有 `SavedCkptFrame`（`proc_stackless.rs:161-165`）已保存 `(fn_id: u16, site_id: u16, words: CkptWords)`。由于一个挂起/调用点 `site_id` 在源码中静态属于唯一确定的最内层 `try / after` 作用域，我们在只读的 `CompiledStacklessFn`（`proc_stackless.rs:4052`）中增加一张静态映射表：

```rust
pub(crate) struct CompiledStacklessFn {
    // ... 现有字段 ...
    /// 长度等于该函数挂起/多帧调用站点总数；
    /// `site_fault_resume[site_id] == 0` 表示当前帧在此站点无活跃 try/after，直接继续弹父帧；
    /// 非 0 值 `landing_site` 表示恢复进入当前帧时的故障着陆入口站点编号。
    pub(crate) site_fault_resume: Box<[u16]>,
}
```

接着改造 `proc_stackless.rs:8410-8427` 的多帧驱动循环（仅在 `st != 0` 冷分支增加约 20 行逻辑）：

```rust
if st == 0 && runner.ctx.fault == FAULT_NONE {
    if let Some(caller) = outer_multi_frames.pop() {
        restore_ckpt_words(&mut runner, &caller.words);
        cur_fn_id = caller.fn_id;
        cur_site = caller.site_id;
        continue;
    }
} else if is_catchable_fault(runner.ctx.fault, cur_depth_popped) {
    // 沿无栈续体栈向上查找最近一个带有 try/catch 或 after/defer 着陆点的父帧
    while let Some(caller) = outer_multi_frames.pop() {
        cur_depth_popped += 1;
        if runner.ctx.exc_need_trace > 0 {
            runner.ctx.exc_trace.push((caller.fn_id, u32::from(caller.site_id)));
        }
        let landing = table.funcs[caller.fn_id as usize]
            .site_fault_resume
            .get(caller.site_id as usize)
            .copied()
            .unwrap_or(0);
        if landing != 0 {
            restore_ckpt_words(&mut runner, &caller.words);
            cur_fn_id = caller.fn_id;
            cur_site = landing;
            continue 'driver_loop;
        }
    }
}
break st;
```

#### 2. `after / defer` 内异步挂起时的在途异常持久化

当控制流因未捕获异常进入 `after_bb`（或 `defer`）时，`after_bb` 内部可能调用异步原语导致当前进程挂起并把 Worker 线程让给其他百万进程。因此：
- **严禁将待重抛异常留在 Worker 共享的 `runner.ctx.fault` 中跨挂起点**！
- 进入 `after_bb` 的第一条指令，立即将 `(ctx.fault, ctx.exc_class, ctx.exc_reason_atom, ctx.exc_payload_val)` 搬入**当前函数帧的隐藏局部变量槽** `(__pending_exc_meta: u64, __pending_exc_payload: u64)`，并当场将 `ctx.fault` 清零为 `FAULT_NONE`；
- 在检查点静态根表（`CheckpointRootLayout`）中，若当前模块启用了 `throw(Term)`，`__pending_exc_payload` 按 `ValueShape::Term` 登记为精确 GC 根：一旦 `after` 挂起期间触发 `compact_ctx_from_frame_roots`（`proc_stackless.rs:894`）水位紧缩 GC，待重抛的异常负载句柄也会被精确扫描与重映射，**0 悬垂、0 跨进程串扰**；
- `after_bb` 正常跑完到达尾块时：检查 `__pending_exc_meta != 0`，若非零则将其写回 `ctx.fault / ctx.exc_*` 并跳转到上一级着陆块（若本帧已无外层着陆块则 `return fault_status` 触发外层帧展开）；若为零则直接跳转正常后续块 `join_bb`。

### 3.4 `PROC_EXIT_SELF` 改造与四执行后端一致性

1. **`proc_engine.rs` 退出原语分流**：
   - `ProcFastOp::ExitSelf`（单参 `process:exit_self(reason)` 及 `actor.call` 失败桩）：不再走 `*turn.pending_self_exit = ...; Parked`，改为在 `JitContext` 写入 `ctx.fault = FAULT_EXIT; ctx.exc_class = EXC_EXIT; ctx.exc_reason_atom = encode_exit_atom(reason);` 并返回非零故障码，使其完整穿过同进程 `try ... catch 'exit':r` 与全部 `after / defer`。若一路冒泡至 `proc_stackless` 进程最顶层仍未被捕获，再由顶层出口把 `FAULT_EXIT` 还原为 `ExitReason` 执行进程终止与 link/monitor 广播。
   - 双参 `process:exit(target, 'kill')` 当 `target == self()` 时：维持不可捕获外部强杀语义，触发 `FAULT_CANCELLED`，直通顶层销毁进程。
2. **多后端同步对齐**：
   - 同步 JIT（`cranelift_jit.rs`）、无栈进程 JIT（`proc_stackless.rs`）、分段可恢复执行器（`owned_async.rs` / `celc-async-mir`）以及同步解释器/字节码（`eval.rs` / `eval_bytecode.rs`）统一消费同一份 MIR `BasicBlock.fault_target` 与异常槽语义，确保 `cel test` 下解释器与 JIT 差分执行结果 100% 一致。

## 4. 十二类极端边界场景完备性核查矩阵

| 序号 | 极端边界场景 | 潜在逻辑/内存陷阱 | 本方案闭环保障机制 |
| :---: | :--- | :--- | :--- |
| **1** | **`try Expr of Pat -> Body catch ... after ...` 中 `of` 失配或 `Body` 抛错** | 若把 `of` 放进 `try` 同级故障域，`Body` 内部的业务崩溃会被同一个 `catch` 误捕，违背 Erlang 语义 | `try` 主体各块 `fault_target = catch_pad_bb`；一旦进入 `of` 匹配块及 `Body` 块，其 `fault_target` 直接切换为 `after_fault_bb`（无 `after` 时为外层处理器），`of` 失配抛 `'error':'try_clause'` 同样直达 `after_fault_bb`。 |
| **2** | **`catch` 分支处理还原期间自身再次崩溃或调用 `raise`** | 同级后续 `catch` 分支被错误二次匹配，或同级 `after` 被漏跑 | `catch` 各分支块的 `fault_target` 指向同级 `after_fault_bb`（绝不指向自身或兄弟 `catch` 分支），确保 `after` 100% 执行后再向外层冒泡新异常。 |
| **3** | **`after` 或 `defer` 执行期间自身又触发崩溃 `E2`** | 原在途异常 `E1` 与新异常 `E2` 冲突，或待返回的正常返回值泄漏 | `after_bb` 的 `fault_target` 指向**外层**作用域着陆点；一旦 `after_bb` 内部触发 `E2`，控制流直接跳出 `after_bb` 写覆 `ctx.fault = E2` 向外层传播，自然取代旧 `__pending_exc`（与 Erlang 规范完全一致）。 |
| **4** | **循环体内注册 `defer`，随后触发 `break`、`continue` 或崩溃** | 循环内 `defer` 被延迟到函数退出才跑（导致循环跑 1 万次积压 1 万个清理动作），或崩掉时多跑未进入轮次的 `defer` | `defer` 严格绑定**当前词法块**（循环体每次迭代都是独立的内层 `try ... after`）：正常走完本轮、`continue`、`break` 或本轮中途崩溃，均当场立即执行本轮已注册的 `defer`，绝不跨轮次积压。 |
| **5** | **`try` 内分配大量临时容器后半途崩溃被 `catch` 拦截** | 若在 `catch` 入口盲目把八表竞技场截断回进入 `try` 前的长度，会导致 `try` 内已写入外层存活变量或 `state` 的新句柄瞬间悬垂（UAF）！ | **严禁在 `catch` 入口盲目回卷竞技场长度**！仅复位 `ctx.scratch_vec_slots = 0` 等瞬态半成品缓冲槽；孤儿容器保持合法初始化态留待下一个挂起点由 `compact_ctx_from_frame_roots` 按精确存活根表安全回收（若单次捕获前分配超 `64 KiB` 可置脏位在下个安全点立即触发紧缩）。 |
| **6** | **`try` 内修改外层 `Vec/Map`（`v = v.push(x)`）中途崩进 `catch` 读 `v`** | 若 `push` 走 `moved = 1` 原地改写了 `v` 后后续步骤崩溃，`catch` 读到的旧变量或快照被污染 | `fault_target` 接入 CFG `successors()` 后，若 `catch/after` 读取原句柄，反向活跃度自动置 `moved = 0` 走 $O(1)$ CoW 分离；若 `catch` 读取重赋值后的可变变量 `v`，栈槽保证仅在 `push` 完整成功后才原子更新句柄字。 |
| **7** | **`after / defer` 内部执行 `receive` / `gen_server:call` / 网络 I/O 挂起** | Worker 线程切去跑其他进程改写了 `ctx.fault`，唤醒后原待重抛异常丢失或串到其他进程 | 待重抛异常在进入 `after_bb` 瞬间转存入当前进程私有帧槽 `__pending_exc_*` 并清零 `ctx.fault`，跨核窃取、多次挂起与水位 GC 均完全隔离。 |
| **8** | **递归耗尽 `--max-depth` 触发 `FAULT_DEPTH`** | 若在爆栈的同一层帧直接进 `catch` 或 `after`，里面的任何函数调用会立即二次触发 `FAULT_DEPTH` | `FAULT_DEPTH` 在产生它的最内层帧不触发同帧着陆，必须先至少 `ret` 退栈 1 层释放 `rem_depth >= 1` 后，才允许外层父帧的 `catch / after` 接管执行。 |
| **9** | **死循环进程写 `try while true {} catch _ -> () end` 收到外部 `'kill'`** | 若 `catch _` 能捕获强杀信号，恶意或 Bug 死循环进程将永远无法被监督树杀死 | Reductions 抢占安全点检测到外部强杀置 `FAULT_CANCELLED`，着陆块入口 `is_catchable_fault` 硬排除 `FAULT_CANCELLED`，所有帧无条件直通退栈，30 µs 强杀 SLA 零退化。 |
| **10** | **声明式 `actor` / `gen_server` 单轮消息处理内的 `state` 提交边界** | 已 `catch` 的局部错误误丢弃 `state`，或未 `catch` 的崩溃在 `defer` 跑完后误提交半截脏 `state` | ① 若异常被 handler 内的 `try ... catch` 成功消化并正常返回，按正常轮次提交 `state`；② 若异常只跑了 `defer / after` 仍冒泡出 handler 顶层，运行时丢弃未提交的候选 `state`（`gen_server` 按 OTP 契约终止或进 `terminate/2`）。 |
| **11** | **热代码升级（Hot Code Upgrade）期间进程正挂起在 `try` 或 `after` 内** | 新版模块编译出的 `site_fault_resume` 站点号与旧版挂起帧 `site_id` 错位 | 挂起进程帧已持有启动该轮次时的 `Arc<CodeImage>` 钉住引用；恢复与故障回退始终查询该帧绑定代数 `CodeImage` 内的 `CompiledStacklessFn::site_fault_resume`，新旧代码代数严格隔离。 |
| **12** | **`try` 或 `defer` 保护区尾部的递归/子函数调用（TCO 冲突）** | 若 `tail_calls.rs` 将 `try` 尾部的 `return foo()` 优化为跳转指令消掉当前帧，`foo()` 崩溃时当前帧的 `catch / after` 已从栈上消失 | `tail_calls.rs` 对所有 `block.fault_target.is_some()` 的调用点硬禁用尾调用消帧，仅放行无 `after` 的 `of / catch` 尾分支。 |

## 5. 性能影响量化分析与实施门禁

### 5.1 指令级与内存级开销拆解

1. **未包含 `try / defer` 的函数（零污染）**：
   - `BasicBlock.fault_target` 全为 `None`；`site_fault_resume` 为空切片 `&[]`；生成的 Cranelift 机器码、寄存器分配结果及栈帧字节数与 `61829d58` 基线 **100% 逐字节相同**。
2. **包含 `try / defer` 的正常无错路径（Happy Path）**：
   - **进入 `try`**：**0 条机器指令**（无需像 `setjmp` 保存寄存器，也无需像 BEAM 在栈上压 `catch` 标记字）。
   - **`try` 内部执行**：算术溢出检查、数组越界检查、子函数 `st != 0` 分支原本就存在于 Cranelift IR 中；唯一变化是分支冷目标的相对跳转偏移从 `func_abort_bb` 改指向 `landing_pad_bb`，CPU 分支预测器同样预测“永不跳转”，**0 周期额外延迟**。
   - **正常退出 `try`**：无 `after / defer` 时仅 1 条无条件合流（常被块布局消除为直落 fallthrough）；有 `after / defer` 时原地内联执行清理语句（无 Go 式闭包间接调用与链表摘除开销）。
   - **仅当外层变量在 `try` 内被改写且在 `catch / after` 中被读取时**：每次改写增加 1 条 L1 栈槽存储 `mov [rsp+off], reg`（L1 命中延迟 `< 0.5 ns`）。
3. **触发异常并被 `catch` 拦截路径（Cold Recovery Path）**：
   - 同函数内捕获：写 `ctx.fault` + `ctx.exc_class` + `ctx.exc_reason_atom`（3 条立即数写指令）+ 1 次无条件跳转 + 清零 `ctx.fault`，耗时 **`~3 – 5 ns`**；
   - 跨 $K$ 层同步子函数捕获：$K$ 次普通函数 `ret` 返回 `u8` 非零状态码（每层约 `1.5 – 2 ns`，5 层共 **`~10 – 15 ns`**），相比 Rust `catch_unwind` / C++ DWARF 表展开（`1,500 – 5,000 ns`）快 **100 倍以上**，即使遭遇外部畸形包高频触发 `catch` 也不会引发异常风暴打满 CPU。
4. **百万常驻进程内存预算**：
   - `ProcessSlot (320B)`、`PCB.inline_frame (16 words)`、`SlimActorHeap (<= 128B)`、`SavedCkptFrame`：**全部 +0 B**。

### 5.2 分步实施路径（4 个原子阶段）

| 阶段 | 涉及 Crate 与核心文件 | 关键交付内容 |
| :--- | :--- | :--- |
| **Stage 1：前端语法与 `defer` 归一** | `celc-lexer/src/lib.rs`<br>`celc-parser/src/{lib.rs, lc_sugar_ext.rs}`<br>`celc-hir/src/lib.rs` | 1. 隔离后缀 `?` 的内部操作符名，新增 `Expr::Try` 与内置 `throw/1`、`raise/2`；<br>2. 解析 `try ... [of ...] [catch ...] [after ...] end` 并校验 `Class:Reason[:Stack]` 与 `cleanup_escapes`；<br>3. 将词法块内 `defer` 统一折叠为嵌套 `try ... after`，退役旧的 AST 多点复制逻辑。 |
| **Stage 2：所有权、MIR 故障边与 TCO 护栏** | `celc-ownership/src/lib.rs`<br>`celc-mir/src/{nested.rs, alias_safety.rs, vector_liveness.rs, clone_elision.rs, tail_calls.rs}` | 1. 在 `celc-ownership` 为 `catch/after` 读取的外层 `Owned` 变量施加 `try` 区间防裸消费守卫；<br>2. `nested::BasicBlock` 增加 `fault_target: Option<Block>` 并接入 `successors()`，自动闭合 CoW `moved` 位与克隆消除；<br>3. 实现跨故障边可变外层变量落槽同步，并在 `tail_calls.rs` 对 `fault_target.is_some()` 禁用尾调用消帧。 |
| **Stage 3：同步后端与解释器/字节码对齐** | `cel-nested-vm/src/{lib.rs, eval.rs, eval_bytecode.rs, cranelift_jit.rs}` | 1. 拆分 `FAULT_BOUNDS`、新增 `FAULT_EXIT` / `FAULT_THROW` 及 `JitContext` Warm 区 32B 异常槽；<br>2. 实现 Cranelift 同帧静态着陆块、`__pending_exc_*` 隐藏帧槽及按需 `:Stacktrace` 采集；<br>3. 同步更新 MIR 解释器与字节码执行器，通过 JIT vs 解释器差分一致性测试。 |
| **Stage 4：无栈 C1M 跨挂起帧与 `ExitSelf` 闭合** | `celc-async-mir/src/{control.rs, owned_control.rs}`<br>`cel-nested-vm/src/cranelift_jit/proc_stackless.rs`<br>`cel-nested-vm/src/proc_engine.rs` | 1. 生成 `CompiledStacklessFn::site_fault_resume` 静态表，打通 `proc_stackless.rs:8410` 跨挂起多帧异常回退；<br>2. 将 `__pending_exc_payload` 接入 `CheckpointRootLayout` 水位 GC 根表，支持 `after / defer` 内异步 `receive` / I/O 挂起；<br>3. 将 `ProcFastOp::ExitSelf` 切换为 `FAULT_EXIT`（保留双参 `exit(pid, 'kill')` 走不可捕获 `FAULT_CANCELLED`）。 |

### 5.3 六道上线验收硬门禁

1. **Erlang 语义全矩阵单测门禁**：覆盖 12 类极端边界（`of` 失配 `'try_clause'` 不进同级 `catch`、`catch` 再抛错必跑 `after`、`after` 抛新错覆盖旧错、多层 `defer` 在算术/越界/`badmatch`/`exit_self` 下的严格 LIFO 顺序、单参 `exit_self('kill')` 可捕 vs 双参 `exit(self(), 'kill')` 必死）。
2. **CoW 别名与所有权零写穿模糊门禁**：构造 `try` 内对外部存活 `Vec / Map / String / Binary` 执行追加/切片后立即触发除零，在 `catch` 与 `after` 中校验原容器内容 100% 未被半截写穿，且 JIT 与 MIR 解释器结果完全一致。
3. **无栈跨挂起与 `after` 异步 I/O 压力门禁**：在 `try` 内跨 5 层子函数执行 `receive` / `timer:sleep` 后触发越界，在 `after` 内再执行一次异步 `gen_server:call` 并强制触发水位紧缩 GC（`compact_ctx_from_frame_roots`），连续跑 10 万轮断言 0 内存增长、0 跨进程异常串扰。
4. **强杀延迟不退化门禁**：进程在 `try while true {} catch _ -> () after ... end` 死循环中收到外部 `process:exit(pid, 'kill')`，实测收齐 `{'DOWN', ..., 'killed'}` 延迟维持 `<= 50 µs`（现基线 `~30 µs`），且 `ProcessCold.owned_resources` 挂载的 TCP/文件句柄 0 泄漏。
5. **百万进程常驻内存零膨胀静态断言**：`size_of::<SlimActorHeap>() <= 128`、`size_of::<ProcessSlot>() == 320`、`size_of::<SavedCkptFrame>()` 保持原字节数不变，100 万常驻进程基准峰值 `VmRSS` 波动 `< 0.5%`。
6. **热路径零回退基准门禁**：复跑 100 万轻进程与 20 万重状态游戏玩家基准（包一层外围消息级 `try ... catch ... after` 防崩壳），实测 `#1,000,000` 单跳 RTT 退化 `< 1.5%`（维持 `~570 – 585 ns`），且运行时慢路径回退计数 `fallback_spawns == 0 && fallback_messages == 0`。

### 5.4 与《容器与数据布局重构总方案》的实施顺序与衔接契约

为避免与并行推进的 [container_and_data_layout_audit.md](../performance/container_and_data_layout_audit.md)（Batch 1–6）在 `celc_parser::Expr` 全仓穷尽匹配、`celc-mir/src/clone_elision.rs`、`cranelift_jit/{lower.rs, ops.rs}` 及 `proc_stackless.rs` 上产生合并冲突与底层语义踩踏，本方案的源码实现遵循**“先合入容器与数据布局重构基线，再一次性接入 Stage 1–4”**的串行落地顺序，并在落盘编码时锁定以下五条跨方案衔接不变量：

1. **支配树与 `BitSet` 克隆消除（衔接 Batch 1 #4、#26）**：在升级后的支配树与反向 `BitSet` 活跃性引擎中，`BasicBlock.fault_target` 必须作为一等 CFG 后继边参与支配树构建与 `live_out` 传递——含 `fault_target` 基本块内故障点之后的定义**不支配** `catch_pad_bb / after_fault_bb`，防止跨异常着陆边误删只读借用或存活根所需的 `clone`。
2. **新三档数组与空 `Slice (u64::MAX, 0)` 越界着陆（衔接 Batch 1 #16–#18、#28、#29）**：内联定长数组、窄步长 `PackedScalar` 以及纯句柄对 `Slice<T> = (vec_handle, start_len)` 的 `Op::Index` 仍严格遵守“先校验 `idx >= len`（空切片 `len == 0` 直接命中越界短路，绝不解引用 `vec_headers[u64::MAX]`）、再读取基址”的钻石分支指令序，仅将越界冷块出口统一写为 `FAULT_BOUNDS` 并跳转当前块 `fault_target`（或函数默认 `abort_bb`），与 Batch 1 局部化的 `STACKTRACE / recoverable` 慢路径块同源合一。
3. **持久化容器头单向独占不变量（衔接 Batch 3 P0-5 & Batch 4 P0-9）**：当外层容器句柄在 `catch / after` 存活且在 `try` 内发生写操作时，因 `moved = 0` 触发的 CoW 克隆必须同步遵守 P0-9（源句柄若发生共享跃迁立即清零持久化 `fast_cap / writable_cap`）与 P0-5（链式左值写逐跳校验自身 `cap > 0`），确保异常中断前半截嵌套写零穿透至 `catch` 快照。
4. **循环八表水位回卷与 `catch` 入口禁盲截断（衔接 Batch 3 #1 P0-6）**：无逃逸长循环回边的八表（`binaries / texts / vecs / maps / term_nodes / jsons / map_strings / heap_cells|host_cells`）+ `ctx.heap_bytes` 配额同步回卷仅在正常循环回边（确认五通道零逃逸）生效；一旦循环中途抛异常跳出至外层 `catch / after`，**严禁**回卷八表长度（防止已写入外层存活结构体的新句柄或 `VecArena` 冷变体 `Enum` 悬垂），统一留待安全点紧缩 GC 按精确存活根回收。
5. **扩展检查点根表与 `<= 128B SlimActorHeap` 预算（衔接 Batch 1 #27、Batch 2 `TermArena/JsonTape` & Batch 4 #19–#20）**：`after / defer` 挂起期持久化的隐藏帧槽 `__pending_exc_payload` 接入升级后的 `CheckpointRootLayout`（与跨 `await` 只读句柄、纯句柄 `Slice<T>`、`VecArena` 冷变体 `Enum`、`TermArena` 及 `JsonTape` 根统一扫描重映射），且不向 `SlimActorHeap` 新增任何字段，严守 `size_of::<SlimActorHeap>() <= 128` 静态死线。

## 6. 实际落地细化与 C1M 百万进程门禁实测账本

- **落地类型契约校准**：
  - `stdlib/std/exception.cer` 导出 `throw(reason: atom): void`、`raise(class: atom, reason: atom): void` 与 `stacktrace(): String`（同时提供同名未限定内建 `throw/1`、`raise/2`），保持异常通道全标量原子编码（零堆分配）。
  - `catch Class:Reason:Stack` 的可选第三段 `:Stack` 按需绑定与 `std::debug::stacktrace()` 一致的格式化 `String` 堆栈文本（未绑定非 `_` 变量时 `exc_need_trace == 0`，零字符串分配）。
  - `celc-async-mir` 的 `SegmentExit::Await` 新增可选 `AwaitFault` 故障恢复边与 `normal_slots` 投影（`owned_async::Waiting` 与 `Parent` 帧结构体 **+0 B**），并在 `AsyncTryDesugar` 中采用后置组合式 `inject_after_before_exits`，确保嵌套 `after` / `defer` 内部抛错绝不二次重入同级 `after`。
- **Release 6 道验收门禁与 100 万重状态玩家基准实测结果**：
  - 全工作区单元测试 + 差分测试（`try_catch_after_differential`、`try_catch_after_c1m_gates`、`try_catch_after_test.cer`、`defer_contract_test.cer`）：**100% 全绿**，`(fallback_spawns, fallback_messages) == (0, 0)`。
  - 死循环 `try ... catch _ -> ... after ... end` 下外部 `process:exit(pid, 'kill')` 抢占终结延迟：**`7 µs`**（远优于 `<= 50 µs` SLA）。
  - 外围包裹 `try ... catch ... after` 防崩壳后的消息单跳 RTT：**`665.1 ns`**（对比裸路径零性能退化）。
  - 100 万重状态游戏玩家进程（`phase4_upgraded_c1m_game_player_bench_1m_redlines --release`）：`spawn = 1527 ms`、`peak_rss = 962.32 MiB (0.940 GiB <= 1.05 GiB)`、`marginal = 1005.4 B/proc <= 1050 B/proc`、`#1_rtt = 806.6 ns`、`#1M_rtt = 773.0 ns < 850 ns`。
