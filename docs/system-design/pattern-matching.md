# 模式匹配与多子句函数实现原理

## 1. 概述

Cel 语言将 Erlang 风格的模式匹配（`case ... of`、多子句函数、`pat = expr [else ...]` 绑定、二进制段匹配、`receive ... of` 选择性接收）构建在一条分层降级（lowering）管线上：

1. **前端语法与结构降级（`celc-parser`）**：将列表、元组、结构体记录、Map、枚举变体、整数范围、二进制段、重复绑定变量、`when` 守卫以及多子句函数统一解析为内部模式 IR（`CasePattern` / `ListElement` / `FunctionRow`），在前端完成可达性与静态穷尽性检查后，降级为仅包含基础 `Pattern`（字面量、浅层 `Variant`、`Wildcard`）的 `Expr::Case` / `Statement::Match` 与内置协议调用（`__cel_list_pattern_*`）。
2. **选择器推导与记录定型（`celc-parser`）**：在模块链接和泛型特化之前，通过 `receive_selectors` 静态推导 `receive ref of ...` 省略的回复选择器，并通过 `record_lowering` 完成结构体默认字段补全与记录更新展开。
3. **类型化序列特化与常量表提取（`celc-mir`）**：在类型化降级阶段，`sequence_patterns` 根据具体容器类型（`List<T>` / `Array` / `Vec` / `Slice`）将序列协议重写为直接 `Cons`/`Empty` 拆解或索引操作；在 MIR 构建阶段（`nested.rs` / `const_table.rs`），对大规模纯常量 `case` 或单列多子句函数执行 **Tier A 常量查找表（O(1)）** 与 **Tier B 整数二分查找树（O(log N)）** 优化。
4. **跨挂起点匹配与常量表执行（`celc-async-mir` / `cel-nested-vm`）**：当 `match` 位于 `async` 状态机边界时，`control_match` 将各分支的活跃输入打包为受检的 tagged packet；运行时与 Cranelift JIT 直接消费只读 `ConstTable` 实现 O(1) 查找。

---

## 2. 核心数据结构与编译管线

### 2.1 编译管线全景

```mermaid
flowchart TD
    A["源码: case / 多子句函数 / pat = expr / receive"] --> B["celc-parser: 解析为 CasePattern / ListElement / FunctionRow"]
    B --> C{"模式形态分流"}
    C -->|"枚举变体含深层负载或守卫"| D1["lower_variant_case & variant_dispatch"]
    C -->|"记录 / 元组 / Map / 二进制 / 范围 / 字符串"| D2["lower_member_case"]
    C -->|"列表与序列前缀 [h1, h2 | tail]"| D3["lower_list_prefixes"]
    C -->|"多参数多子句函数"| D4["lower_function_rows / 单列直通 Match"]
    C -->|"receive ref of ... after ... end"| D5["receive_expression -> receive_selectors::resolve"]
    D1 --> E["基础 AST: Expr::Case / Statement::Match + __cel_list_pattern_*"]
    D2 --> E
    D3 --> E
    D4 --> E
    D5 --> E
    E --> F["celc-parser: record_lowering::finalize_records"]
    F --> G["celc-mir: sequence_patterns 序列特化与直连 uncons"]
    G --> H["celc-mir: nested.rs 构建 MIR"]
    H --> I{"大规模纯常量匹配?"}
    I -->|"是 (Tier A: >=8 项且结果可移植)"| J1["ConstTable: Dense 数组 / SparseInt / Atoms 哈希表"]
    I -->|"否, 但整数臂 >=8 (Tier B)"| J2["emit_int_bst: 平衡整数二分查找树"]
    I -->|"其他"| J3["常规 CFG 分支链"]
    J1 --> K["cel-nested-vm: Cranelift JIT / VM 直接查只读 ConstTable"]
    H --> L["celc-async-mir: control_match 生成跨挂起点 tagged packet"]
```

### 2.2 前端模式表示（`celc-parser`）

| 结构/类型 | 所在文件 | 职责说明 |
| :--- | :--- | :--- |
| `CasePattern` | `list_patterns.rs` | 顶层分支模式：`Ordinary(Pattern)`（基础字面量/通配符）、`List(ListPattern)`（方括号序列模式）、`Aggregate(ListElement)`（复合结构）。 |
| `ListElement` | `list_patterns.rs` | 递归模式节点，覆盖 `Binding`、`Literal`、`IntegerRange{start,end,inclusive,id}`、`String`、`Char`、`Binary(BinaryPattern)`、`Nested(ListPattern)`、`Record(RecordPattern)`、`Map(MapPattern)`、`Variant(VariantPattern)`。 |
| `FunctionRow` | `list_patterns.rs` | 多参数多子句函数的展开行，持有 `patterns: Vec<ListElement>`、`aliases: Vec<Option<String>>`、`guard: Option<Expr>`、`body: Vec<Statement>`。 |
| `LengthCoverage` | `list_patterns.rs` | 记录序列模式已覆盖的精确长度集合 `exact: HashSet<usize>` 与变长后缀起点 `tail_from: Option<usize>`，用于静态判定覆盖完备性或向 MIR 传递 `__cel_list_pattern_coverage`。 |
| `BinaryPattern` & `BinaryCoverage` | `list_patterns/bytes.rs` | 表示 `<<...>>` 模式；简单字节流使用 `prefix: Vec<BytePattern>` + `tail`，含位宽/端序/变长/UTF-8 说明符时使用 `segments: Option<Vec<MatchSegment>>`。 |
| `SegSpec` | `list_patterns/seg_spec.rs` | Erlang 风格字节对齐段说明符：`kind`（`Integer` / `Float` / `Binary` / `Utf8`）、`size`（`Const` / `Var`）、`signed`、`little`、`unit`。 |

### 2.3 MIR 常量表与异步匹配包

- **`ConstTable`（`celc-mir/src/const_table.rs`）**：
  - `storage: Storage`：`Dense { min: i128, entries: Vec<Option<Value>> }`、`SparseInt(HashMap<i128, Value, FastBuildHasher>)`、`Atoms(HashMap<AtomId, Value, FastBuildHasher>)`。
  - 通过全局弱引用注册表 `REGISTRY: OnceLock<RwLock<HashMap<u64, Weak<ConstTable>>>>` 以 `__cel_const_table_<id>` 命名索引；`Weak` 设计确保旧代码版本卸载时不会泄漏内存，`Drop` 自动反注册。
  - `jit_encoding: OnceLock<Option<Arc<dyn Any + Send + Sync>>>` 允许后端按需缓存与表同生命周期的机器字编码。
- **`control_match`（`celc-async-mir/src/control_match.rs`）**：
  - 为跨越 `async` 挂起点的 `match` 生成合成枚举 `packet<index>`，每个分支对应一个变体 `Arm<ordinal>` 及其负载结构体 `packet<index>_arm<ordinal>`，仅携带该分支实际活跃的变量槽位 `slot0..slotN`（无活跃变量时使用 `unit: bool` 占位）。

---

## 3. 关键算法与规则

### 3.1 前端模式降级协议（`celc-parser/src/list_patterns.rs`）

前端为避免在 MIR 之前过早依赖完整类型信息，通过一组内部协议占位调用将复杂模式解糖为基础控制流，再由 `celc-mir` 结合具体类型消解：

| 内部协议名 | 语义与后续消解方式 |
| :--- | :--- |
| `__cel_list_pattern_subject` / `_bind` / `_case_bind` | 标记匹配主题与模式绑定点，保留类型检查与移动/克隆语义上下文。 |
| `__cel_list_pattern_shape` | 在记录/元组/Map/Binary 模式测试前断言并窄化主题形状（如结构体字段集合、`"Map"`、`"Binary"`）。`record_lowering` 会跳过其第二个模板参数，只递归处理主题本身。 |
| `__cel_list_pattern_unwrap` | 在匹配条件成立后安全提取 `Option::Some`（Map 查找结果）或指定枚举变体负载。 |
| `__cel_list_pattern_equal` | 用于同一模式内**重复绑定变量**（如 `[a, a]`、`Point { x: a, y: a }`）的相等性校验。 |
| `__cel_list_pattern_scan` / `_length` / `_item` / `_rest` / `_coverage` | 序列抽象协议：前缀扫描、长度探测、元素提取、尾部切片与定长数组覆盖证明。 |
| `__cel_list_pattern_variant_probe` | 标记带回退通配符的非完备变体探测，指导后端区分部分变体检查与全量穷尽检查。 |

#### 各类复合模式的降级细节

1. **元组与结构体记录（`RecordPattern`）**：
   - 元组 `{a, b}` 在解析期即被归一化为名义类型 `TUPLE_TYPE`，字段名按 arity 编码（`tuple_field(count, index)`）。
   - 在 `pat = expr` 赋值语句中，若无重复绑定且属于纯元组解构（`is_plain_tuple_member()`），直接走零克隆字段移动路径（`capture.tuple_fields`），绕过通用 `clone` 大小限制。
   - 若带 `else` 失败块（`pat = expr else ... end`），要求模式必须可反驳（refutable），且 `pattern_failure_exits` 静态校验失败块的所有控制路径必然通过 `return` / `break` / `continue` 退出；整个条件在发布任何新绑定前求值，失败时保持外层环境不变。
   - 结构体记录更新 `Point { x: 1, ..p }` 与默认字段由 `record_lowering.rs` 在模块链接后统一处理：泛型更新生成复用适配器函数 `__cel_record_update_<id>`，非泛型更新展开为局部 `let` 块；默认字段物化为私有函数 `<Owner>__cel_default_field_<index>`（简单字面量直接内联），并通过拓扑排序（`validate_cycles`）拒绝循环默认依赖。

2. **Map 模式（`MapPattern`）**：
   - 仅允许字面量、编译期常量或已绑定变量作为键（`is_allowed_map_pattern_key`），拒绝重复键。
   - 对非纯键表达式执行 `hoist_dynamic_map_keys` 提前求值，避免在测试阶段和捕获阶段重复求值。
   - 当整个 `case` 仅包含 Map 模式和最终无守卫 `_` 且启用直接分发（`allow_direct`）时，统计跨分支出现次数 ≥ 2 的常量键（最多 8 个），提前执行一次 `map_get` 缓存在局部 `Option` 变量中（`map_cache`），避免多分支重复哈希查找。

3. **整数范围（`IntegerRange`）**：
   - 解析期用 `i128` 校验区间非空、未反转，且拒绝下界 `< 0` 同时上界 `> i64::MAX` 的跨符号无公共类型区间；降级为单次求值主题后的 `v >= start && v <= end`（或 `<`）。

4. **二进制与任意位域模式（`list_patterns/bytes.rs` & `seg_spec.rs`，Scheme A）**：
   - **纯字节快路径**：不含任何 `:Size`/`/Spec` 时，直接按 `len(bin) == N`（或 `>= N`）加平衡二分树组织的字节相等判断（`literal_tests`）降级，避免深层右倾 `&&` 链。
   - **分段与 `1..=64` 位任意位域模式（Segmented & Bitfields）**：在不改变 `SharedBytes` 布局与 44 条 MIR `Op` 的前提下，支持整字节边界内的 `1..=64` 位任意整数位域（`bit_slices_in_group` 自动按 Erlang 大端/小端/本机位序切分跨字节掩码与移位，覆盖亚字节字段与 `24/40/48/56` 位整数）、`1..=63` 位有符号字段 2 指令无分支算术移位符号扩展（`(raw_i bsl (64 - bits)) bsr (64 - bits)` -> Cranelift `ishl_imm` + `sshr_imm`）、`float`（32/64 位）、`binary`/`bytes`（定长、任意前置无符号位域/UTF 绑定驱动的 `:Var/binary` 变长切片、或末尾无界尾段）以及纯内联 `Op::BinaryGet` 解码的 `/utf8`（完整 RFC 3629 校验）、`/utf16`（BMP + 代理对）与 `/utf32`（零 `clone(subject)`、零 C-ABI 调用）。
   - **构造端头部寄存器融合**：`lower_segmented_binary` 将编译期常量位域组直接折叠为字节序列，并将动态段的前置求值提升至 `binary_new()` 之前，使前导 `<= 8` 字节协议头在同一基本块内由 Cranelift `PendingBinary` 打包进单个 64 位寄存器并与后续 `payload/binary` 通过 `call_binary_from_u64_concat` 单次分配融合。
   - **静态前缀折叠与动态段防溢出检查**：扫描到首个动态段（`:Var/binary` 或 `/utf8`/`/utf16`/`/utf32`）之前，将所有定宽字节与位域组折叠为单次长度检查 `len >= static_prefix_bytes` 与常量偏移位域解码；对变长 `binary` 段采用 `var <= (len - pos) / factor` 防溢出比较，并通过 `PatternSizes` 在测试阶段缓存前置无符号位域/UTF 长度槽位；分段二进制推导式 `<<... || <<pat>> <= bin>>` 自动复用相同的前端测试与捕获游标推进管线。

5. **序列/列表模式（`lower_list_prefixes` 与 `sequence_patterns.rs`）**：
   - 计算所有分支的最大截断深度 `cutoff = max(heads.len() + usize::from(tail.is_none()))`。长度 `>= cutoff` 的输入对所有长度测试等价。
   - **前端三种分发形态**：
     - `unique_len_dispatch`：无守卫/无元素约束且穷尽，且每个长度桶 `0..=cutoff` 唯一映射到不同分支 → 直接按 `SEQUENCE_LEN(scanned, cutoff)` 分发。
     - `bucket_len_dispatch`：穷尽、无重复绑定、`cutoff <= 4` 且 `arms.len() <= 16` → 按长度分桶后在桶内展开短路 `Bool` 判定树。
     - 通用路径：通过 `select_constrained_arm` 顺序设置 `choice` 变量，若未静态穷尽则包裹 `SEQUENCE_COVERAGE(choice, subject, tail_from, exact...)`，留待 `celc-mir` 对定长 `Array<T, N>` 做最终穷尽证明。
   - **MIR 阶段 `List<T>` 直连拆解（`sequence_patterns.rs`）**：
     - 当目标类型为 `std.list.List<T>` 且 `cutoff <= DIRECT_LIST_LIMIT`（常量 `4`）且存在 `LINKED_IS_CONS` 模板时，`SCAN` 不调用 `scan_pattern_prefix` 构造临时 `Vec`，而是保持原链表；
     - `try_direct_list_uncons_case` / `try_direct_list_uncons_stmt` 将 `match SEQUENCE_LEN(scanned, cutoff)` 直接重写为深度最多 4 层的嵌套 `List::Empty` / `List::Cons` 匹配，并把分支内的 `SEQUENCE_ITEM` / `SEQUENCE_TAIL` 原地替换为已解包链节点的 `.head` 与 `read_pattern_tail(.tail)`，彻底消除辅助 `Vec` 分配。
     - 当 `cutoff > 4` 时回退到 `LINKED_SCAN`（生成 `(List<T>, Vec<T>)` 元组）+ `LINKED_SKIP`；对 `Array`/`Vec`/`Slice` 则直接映射为 `len`、`MATCH_INDEXED_ITEM` 与 `MATCH_INDEXED_TAIL`。

### 3.2 多子句函数、`when` 守卫与穷尽性/可达性检查

#### 求值顺序与守卫绑定裁剪

1. **多子句函数分流（`celc-parser/src/lib.rs`）**：
   - 若所有子句均无守卫且仅在**单一参数列**上进行区分（例如单参多子句或 `damage('physical', atk, def)`），绕过复杂行降级，直接发射单一 `Statement::Match`，从而完整保留后端的 O(1) 常量表与 BST 优化路径。
   - 含复杂模式、多列区分、别名或 `when` 守卫时，先展开 Or-pattern 的笛卡尔积（通过 `charge_pattern_expansion` 计入 AST 预算防爆炸）：单参走 `lower_list_case`，多参走 `lower_function_rows`（不构造合成元组，避免受元组布局上限限制）。
   - 在 `lower_function_rows` 中，若行数 `>= 7`、末行为无约束无守卫兜底行，且存在某一参数列在前 `N-1` 行全部为同域字面量（整数/无符号整数/Atom）且去重键数 `>= 6`，则选择键数最多的列作为主分发列（`dispatch`）生成外层 `Match` 按键分组，组内再测试其余列。
   - 多列合取条件通过平衡二叉树 `conjunction` 构造，严格保持**从左到右短路求值**，同时避免宽函数头产生过深 AST。

2. **单分支严格求值顺序**：
   ```
   前置分支均未命中 (choice == unmatched)
     → 结构/字面量/长度/二进制段测试 (test_member)
     → 重复绑定变量相等性测试 (with_repeated -> __cel_list_pattern_equal)
     → 守卫所需绑定求值 + when 守卫求值 (with_guard)
     → 命中后执行分支体绑定与语句
   ```
   - **守卫绑定裁剪（`prune_guard_bindings`）**：在 `with_guard` 中，反向追踪 `guard` 表达式引用的变量集合 `needed`，剔除所有未被守卫引用且纯计算（`is_pure_guard_binding`）的绑定语句，避免在守卫求值前不必要地解构或克隆未用字段。

#### 可达性与穷尽性检查

| 场景 | 检查机制 |
| :--- | :--- |
| 普通/单列多子句 | 任何无守卫全通配符子句之后若还有子句，直接报错 `unreachable clause after unconditional catch-all`。 |
| 变体模式（`variant_dispatch`） | 按变体名分组；对组内负载追踪 `bool`（`true`/`false` 齐备）、字符串/字符去重、`BinaryCoverage`、`LengthCoverage`，并支持递归嵌套变体穷尽证明；若某组负载未覆盖完备且无最终 `_`，且不是定长数组可延迟证明的场景，则报 `refutable payload patterns ... require a covering branch or a final _`。 |
| 序列/列表模式 | 在 `0..=cutoff` 的长度桶上模拟填充 `selections`；带约束或守卫的分支不标记桶为已覆盖，但通过 `(list.test_key(), repetitions)` 检测完全相同的无守卫重复分支；若某分支在任何长度桶都不可达则报错。 |
| 二进制与位域模式（`BinaryCoverage`） | 追踪无约束定宽字节/位域组前缀的精确字节长度集合 `exact` 与无约束尾段覆盖起点 `from`，连续收缩 `from`；当 `from == Some(0)` 时判定穷尽（例如 `<<>>` 与 `<<hi:4, lo:4, rest/binary>>` 组合）。 |
| MIR 兜底检查（`nested.rs`） | 对最终基础 `Match` 校验 `Bool`（真假全覆盖）与 `Enum`（全变体覆盖）；非穷尽且无 `_` 报 `nonexhaustive nested match requires final wildcard`，已穷尽又带 `_` 报 `unreachable nested wildcard after exhaustive match`。 |

### 3.3 常量表提取优化与分级回退（`celc-mir/src/nested.rs` & `const_table.rs`）

当 MIR 降低 `Match` 时，按三级策略决定分发实现：

```mermaid
flowchart LR
    M["MIR Match 降低"] --> T1{"Tier A: ConstTable 条件满足?"}
    T1 -->|"是"| C1{"键类型与密度"}
    C1 -->|"整数且 span<=4M 且 span<=2*N"| D["Storage::Dense: 直接偏移数组 table[key - min]"]
    C1 -->|"其他整数"| SI["Storage::SparseInt: FxHash 哈希表"]
    C1 -->|"Atom"| AT["Storage::Atoms: AtomId 哈希表"]
    T1 -->|"否"| T2{"Tier B: 整数臂 >= 8 且仅含整数+可选通配符?"}
    T2 -->|"是"| BST["emit_int_bst: 平衡二分查找树 O(log N)"]
    T2 -->|"否"| BR["Tier C: 常规线性/枚举分支树"]
```

1. **Tier A：只读 O(1) 常量查找表（`ConstTable`）**
   - **触发条件（全部满足）**：
     1. 存在目标结果类型 `const_target_shape`，且 `const_table::portable_result(shape)` 为真（即不包含堆指针，或者是 `ValueShape::HeapText` / `ValueShape::Atom`）。
     2. 匹配主题为 `I64` / `U64` / `Narrow(_)` 且整数常量臂 `>= 8`（所有臂均为整数常量加最多一个 `_`）；**或**主题为 `Atom` 且 Atom 常量臂 `>= 8`（所有臂均为 Atom 加最多一个 `_`）。
     3. 每个分支体都能通过 `try_eval_const_arm` 静态求值为编译期常量 `Value`，且所有分支要么全部是 `return` 语句，要么全部不是 `return`（`all_return || !any_return`）。
   - **存储选型（`ConstTable::from_int_entries`）**：
     - 计算整数键极差 `span = max - min + 1`（饱和算术）。
     - 若 `span > 0 && span <= 4_000_000 && span <= 2 * entries.len()`（即**密度 ≥ 50% 且跨度不超过 400 万**），采用 `Storage::Dense { min, entries }`，查表退化为单次无符号偏移检查与数组索引。
     - 否则采用 `Storage::SparseInt`，使用非加密 `FastHasher`（FxHash 乘法常数为 `0x517c_c1b7_2722_0a95`）。
     - Atom 键在编译期通过 `AtomId::try_intern` 驻留后存入 `Storage::Atoms`；运行时按文本查表时 `AtomId::existing` 不会为未命中键分配新 Atom。
   - **MIR 形态**：整个 `match` 被折叠为**单个基本块 + 单条 `Op::Call { name: "__cel_const_table_<id>", args: [source] }`**，彻底消除数十万分支带来的 CFG/Phi 节点爆炸。

2. **Tier A 的运行时与 JIT 物化（历史 LLVM AOT 后端已移除）**
   - 不依赖运行时进程注册表，将表直接编译为 LLVM IR 私有只读常量数组与 `define private i64 @.<name>.lookup(...)`：
     - **Dense 表**：生成 `@.<name>.rows` 数组，`lookup` 计算 `%idx = sub i64 %key, min`，无符号比较 `icmp ult %idx, len` 后直接 load 行号（`0` 代表默认行）。
     - **SparseInt / Atoms 表**：离线构建开放寻址线性探测哈希表（初始容量为 `next_power_of_two(max(2, 2 * len))`，单键最大探测步数 `64`，冲突超限则容量翻倍，上限 `8_388_608` 槽）。整数使用 64 位 SplitMix 风格混合 `HASH_MULT = 0xff51afd7ed558ccd`；Atom 先在 IR 循环中计算 FNV-1a 64 位哈希（`FNV_OFFSET = 14695981039346656037`, `FNV_PRIME = 10995981039346656037` -> 源码实际 `FNV_PRIME = 1099511628211`），命中哈希槽后再校验字节长度并调用 `@memcmp` 确认字节完全一致。
     - **值区物化**：`HeapText`/`Atom` 结果使用 `.offsets` + `.lengths` + 紧凑 `.values` 字节池；其余标量/内联聚合按固定步长 `size(&result_shape)` 编码进 `.values`。总字节数受 `MAX_BYTES = 128 MiB` 硬上限保护。

3. **Tier B 与 Tier C 回退边界**
   - 当分支体包含非常量计算（如函数调用、变量运算）或返回类型为不可移植的堆聚合（如 `Vec`/`Map`/含堆结构体）时，Tier A 回退。
   - 若主题仍为整数且整数臂 `>= 8`，进入 **Tier B（`emit_int_bst`）**：将所有整数键排序后生成平衡二分查找 CFG，将比较次数从 O(N) 降至 O(log N)。
   - 若臂数 `< 8`、或为 `Atom` 非常量分支、或为枚举/布尔/混合分支，则回退至 **Tier C** 常规分支树。

### 3.4 `receive ... of` 选择性接收与选择器推导

#### 语法降级（`celc-parser/src/lib.rs`）

`receive ref [, Actor::Handler] of <reply_arms> [Err(e) -> ...] after timeout -> <timeout_body> end` 在解析期降级为嵌套的 `Option` / `Result` 匹配：

1. **回复调用构造**：
   - 显式给出选择器时，生成 `receive(ref, selector, timeout)`；
   - 省略选择器时，设置 `self.inferred_receives = true` 并生成占位调用 `__cel_receive_inferred_<pos>(ref, timeout)`。
2. **回复分支与错误分支区分**：
   - `receive_reply_pattern` 允许以普通标识符 `n` 作为全匹配别名绑定（`CasePattern::Ordinary(Wildcard)` + `Some(alias)`）。
   - 若前一个分支是无守卫全捕获（`arm.is_catch_all()`）且紧跟 `Err(...)`，则将其识别为**请求级错误分支**（`on_error`，要求浅层单绑定变体模式）；否则 `Err(...)` 属于回复负载本身的 `Result` 模式。
3. **三层解包结构**：
   - 若存在 `on_error`：外层 `case call of Ok(opt) -> match_reply(opt); Err(e) -> ... end`。
   - 若无 `on_error`：通过 `try call` 向上传播请求错误，直接 `match_reply(try call)`。
   - `match_reply` 匹配 `Option`：`Some(reply)` 进入由 `lower_list_case` 降级的回复模式匹配（单全捕获分支直接内联），`None` 进入 `after` 超时分支。

#### 选择器静态推导（`celc-parser/src/receive_selectors.rs`）

在模块链接与泛型特化之前执行两遍作用域分析（`Resolver::resolve`）：

1. **第一遍（`collecting = true`）**：扫描函数/Handler/Upgrade 体，收集所有被重新赋值（`=`、`+=` 等）或取址（`&`）的根变量集合 `mutable`。
2. **第二遍（`collecting = false`）**：维护 `Scope = HashMap<String, Option<Expr>>`：
   - 遇到不可变 `let r = expr` 时，通过 `origin(expr, scope)` 追溯 `Ref` 来源：
     - `request(actor, Actor::Handler(...))` / `remote_request(actor, Actor::Handler(...))` → 提取 `Actor::Handler` 选择器；
     - `try try_request(actor, Actor::Handler(...))` → 同上；
     - `clone(r2)` 或变量 `r2` → 沿作用域链递归追溯；
     - 若变量出现在 `mutable` 集合中（如条件分支内重赋值），其来源置为 `None`，防止误推导出错误 Handler。
   - 遇到 `__cel_receive_inferred_<pos>(ref, timeout)` 时，若 `origin(ref, scope)` 成功，则插入选择器并改写为 `receive(ref, selector, timeout)`；否则发射诊断 `cannot infer reply selector from this Ref; use receive ref, Actor::Handler of ...`。
   - `expand_gen_server_call` 也复用 `message_selector` 将 `gen_server:call(actor, Actor::Handler(...)[, timeout])` 展开为 `try_request` + `receive` + `std_gen_server.finish_call`。

### 3.5 异步状态机边界的匹配打包（`celc-async-mir/src/control_match.rs`）

当 `async` 函数中的 `match` 跨越挂起点时，各分支的延续块可能需要不同的活跃变量集合。`control_match::packet` 将 `match` 重写为一个返回合成枚举 `packet<index>` 的纯同步决策块：
- 每个分支仅将其目标延续块所需的 `arm.parameters` 封装进对应的 `packet<index>_arm<ordinal>` 结构体并返回 `packet<index>::Arm<ordinal>(...)`；
- `control_match::verify` 在后续验证阶段严格核对合成枚举的变体数与目标块数一致，且每个变体负载结构体的字段类型序列与目标延续块的入参签名逐项相等。

---

## 4. 优化触发条件与回退边界

| 优化项 | 触发条件 | 回退行为与硬边界 |
| :--- | :--- | :--- |
| 纯元组零克隆解构 | `pat = expr` 且无重复绑定、`is_plain_tuple_member()` 为真 | 退回通用 `MATCH_SUBJECT` + `test_element` + `Capture` 路径。 |
| 列表前端直接分发 | `unique_len_dispatch`（无测试且长度唯一映射）或 `bucket_len_dispatch`（穷尽、无重复绑定、`cutoff <= 4`、`arms <= 16`） | 退回 `choice` 状态变量顺序判定路径。 |
| `List<T>` 直连 `uncons` | `cutoff <= 4`（`DIRECT_LIST_LIMIT`）且存在 `LINKED_IS_CONS` 模板 | 退回 `LINKED_SCAN` 构造 `(List<T>, Vec<T>)` 与 `LINKED_SKIP`。 |
| Map 公共键查表缓存 | 纯 Map + 无守卫 `_`、`allow_direct`（`2..=32` 臂）、常量键出现 `>= 2` 次 | 最多提升 8 个公共键；其余键按分支实时调用 `map_get` / `map_has`。 |
| 多子句单列直通 | 无 `when` 守卫且仅 1 列含非通配符模式 | 退回 `lower_function_rows`；若行数 `>= 7` 且某列有 `>= 6` 个同域字面量，仍启用主列分组分发。 |
| Tier A 常量表（Dense） | 整数键臂 `>= 8`、全纯常量体、结果可移植、`span <= 4_000_000` 且 `span <= 2 * N` | 跨度过大或密度 `< 50%` 时切换至 `Storage::SparseInt`。 |
| Tier A 常量表（Sparse/Atom） | 整数或 Atom 臂 `>= 8`、全纯常量体、结果可移植 | LLVM AOT 哈希槽上限 `8_388_608`、单键最大探测 `64`、值/键字节上限 `128 MiB`，超限报代码生成错误；非常量体或不可移植结果回退至 Tier B / Tier C。 |
| Tier B 整数 BST | Tier A 不满足，但整数键臂 `>= 8` 且无混合模式 | 臂数 `< 8` 或非整数键回退至常规分支链。 |

---

## 5. 源码索引表

| 模块 | 文件路径 | 核心内容 |
| :--- | :--- | :--- |
| 前端模式解析与降级 | [list_patterns.rs](../../src/celc-parser/src/list_patterns.rs) | `CasePattern` / `ListElement` / `FunctionRow`、`lower_list_case`、`lower_variant_case`、`lower_member_case`、`lower_list_prefixes`、`lower_function_rows`、`prune_guard_bindings`、`Capture` |
| 二进制模式与覆盖检查 | [bytes.rs](../../src/celc-parser/src/list_patterns/bytes.rs) | `BinaryPattern`、定宽前缀折叠、防溢出变长段检查、`BinaryCoverage` |
| 二进制段说明符 | [seg_spec.rs](../../src/celc-parser/src/list_patterns/seg_spec.rs) | `SegSpec` 解析、端序/位宽校验、`lower_segmented_binary` |
| 结构体记录与默认值降级 | [record_lowering.rs](../../src/celc-parser/src/record_lowering.rs) | 默认字段 helper 物化、记录更新展开、循环默认值拓扑检测 |
| `receive` 选择器推导 | [receive_selectors.rs](../../src/celc-parser/src/receive_selectors.rs) | 两遍可变性分析、`origin` 来源追溯、`expand_gen_server_call` |
| 多子句与 `receive` 入口 | [lib.rs](../../src/celc-parser/src/lib.rs) | 多子句单列直通分流（`L895-L955`）、`receive_expression` 降级（`L1480-L1544`） |
| 序列模式 MIR 特化 | [sequence_patterns.rs](../../src/celc-mir/src/sequence_patterns.rs) | `DIRECT_LIST_LIMIT`、`try_direct_list_uncons_case/stmt`、`sequence_coverage` |
| 常量表数据结构与注册表 | [const_table.rs](../../src/celc-mir/src/const_table.rs) | `ConstTable`、`Storage::{Dense, SparseInt, Atoms}`、`FastHasher`、弱引用全局表 |
| MIR 分支与常量表提取 | [nested.rs](../../src/celc-mir/src/nested.rs) | Tier A `ConstTable` 提取与 Tier B `emit_int_bst`（`L2080-L2170`） |
| 异步状态机匹配打包 | [control_match.rs](../../src/celc-async-mir/src/control_match.rs) | 跨挂起点 `packet` 枚举构造与 `verify` 签名校验 |
