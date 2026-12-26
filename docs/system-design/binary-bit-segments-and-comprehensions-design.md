# Cel 二进制动态位段与零分配广义推导式编译器架构设计

> **代码基线**：`next_perf` @ `a3be623a`  
> **学术与工业对照基线**：Gustafsson & Sagonas (Erlang'05, *Bit-level Binaries and Generalized Comprehensions in Erlang*) 及现代 Erlang/OTP BEAM `MatchContext` 单游标与可写缓冲直写编译管线  
> **核心目标**：在严守 `Binary` **严格 8-bit 字节对齐零拷贝直通不变量**与 **`320B ProcessSlot` / `<= 128B SlimActorHeap` 零内存膨胀**的前提下，补齐 `:Size` 动态算术表达式与类型化位段推导，彻底拔除分段推导式的两处隐式中间容器堆分配与三层类型试探分支树，并在二进制推导式内提供纯寄存器级亚字节（1..=64 bit）比特流累加能力。

## 1. 现状源码诊断、取舍原则与架构硬约束

### 1.1 现役编译器与运行时的五处具体断层（基于 `a3be623a` 源码核查）

1. **`:Size` 仅支持字面量或裸变量名，且整数段硬禁动态位宽**  
   在 `src/celc-parser/src/list_patterns/seg_spec.rs:226-243` 中，`parse_binary_seg_spec` 将 `:Size` 限制为 `SegSize::Const(usize) | SegSize::Var(String)`；一旦遇到 IPv4 可选头 `opts:((ihl - 5) * 4)/binary`、ZIP 记录 `name:(8 * name_sz)/binary` 等算术表达式即直接报语法错误，迫使用户拆分为多级 `case` 并产生多余中间切片。同时 `seg_spec.rs:373-375` 硬性拒绝非常量整数位宽（`"integer binary segment requires a constant size"`），无法表达 Huffman 变长码 `<<code:bits>>` 或位宽参数化协议打包。
2. **列表 / Map 推导嵌套分段 Binary 生成器时，前端先全量物化中间 `Vec<Tuple>` 且逐轮切分子串**  
   在 `src/celc-parser/src/list_patterns/bytes.rs:2051-2125`（`lower_ext_qualifiers_for_collection`）中，任何包含分段模式生成器 `<<seg1, seg2, ...>> <= bin` 的列表推导或 Map 推导，都会先创建一个隐藏的 `__cel_bgen_items_` `Vec<Tuple>`，跑第一遍 `while` 循环将整个二进制输入拆包并 `vec_push` 到该临时数组，随后再对该数组执行第二遍遍历与 `Filter` 过滤；且 `build_seg_binary_while_loop`（`bytes.rs:1959-2014`）每步迭代都对剩余字节执行 `clone(cur_bin)` 并构造新的 `next_bin` `binary_slice`，违背单趟零中间分配原则。
3. **分段 Binary 推导输出每轮迭代都新建临时 `Binary`，且推导累加器零容量预留**  
   在 `bytes.rs:2191-2225`（`lower_binary_comprehension`）中，只要输出头含任意位宽、端序或编码说明符（`has_segmented == true`，例如 `<<x:16/big || x <- xs>>` 或 `<<lo:4, hi:4 || <<hi:4, lo:4>> <= raw>>`），每次循环迭代都会调用 `lower_segmented_binary` 从 `binary_new()` 构造一个短命的 `chunk_expr` 再调用 `binary_extend(acc, chunk_expr)`（浮点段 `seg_spec.rs:799-823` 甚至额外经 `std::binary::encode_float` 再分配一次 `Binary`）。此外，`src/celc-mir/src/nested.rs:1009` 对 `ValueShape::Binary` 推导累加器仅发射无容量提示的 `Op::BinaryNew`，超出 23B `CowBinary::Inline` 后必定经历 `128 -> 256 -> 512 ...` 级联重分配。
4. **外层零值变量驱动动态二进制段时存在生成器死循环漏洞**  
   `bytes.rs:142-183` 的 `prepare_for_generator` 仅在静态层面拦截了空模式 `<<>>` 与无尺寸 `/binary` 尾段；当外层变量 `n == 0` 且 `len(bin) > 0` 时，`[chunk || <<chunk:n/binary>> <= bin]` 合法通过编译，但每轮迭代匹配成功且消费 0 字节，`next_bin` 长度永不减少，导致 `while !done` 陷入死循环。
5. **位段构造在类型检查前过早降级，既无法静态免写 `/binary` 又生成三层运行时类型试探树**  
   `lower_segmented_binary` 目前位于类型未知的 `celc-parser` 阶段：`seg_spec.rs:343` 无法识别类型为 `Binary` 或 `String` 的变量表达式（漏写 `/binary` 即被误判为 8-bit 整数）；且 `to_u64_bits_expr`（`seg_spec.rs:135-182`）因不知整数变量的具体位宽与符号，不得不为**每一个动态整数位段**生成三层嵌套 `case (x as? u64) ... case (x as? i64)` 分支 AST。

### 1.2 对 Erlang'05 论文的“四取二弃”工程边界

- **四取**：① 吸收 `:Size` 支持任意受检算术表达式与动态整数位宽；② 超越论文 §7 的 `list_to_binary` 临时列表过渡方案，直接对齐现代 BEAM 的单标量游标推进与单目标缓冲区直写；③ 利用 Cel 静态类型系统在构造端安全省略冗余 `/binary`、`/utf8` 并消除运行期类型试探；④ 在二进制推导式循环内部引入寄存器级亚字节位累加器，解锁 6-bit / Huffman 比特流表达力。
- **二弃**：① **绝不将通用 `Binary` 泛化为非 8 倍数位宽的 `Bitstring`**（避免破坏 `Vec<u8>` 静态类型同质性，保住 `tcp / tls / http1..3 / ets / FFI` 的 `(*const u8, byte_len)` 100% 字节对齐零拷贝直通能力）；② **不采用论文 §5“生成器尾帧不足即抛异常崩溃”的初版语义**，维持现代 Erlang/OTP 与 Cel 现役的“尾帧不足或失配时安全结束迭代”契约。

### 1.3 六大架构硬约束（Invariants）

| 编号 | 架构约束 | 量化与语义死线 |
| :--- | :--- | :--- |
| **INV-1** | **`Binary` 全局字节对齐不变量** | 所有一等 `Binary` 值（含字面量、切片、跨进程消息与推导最终产物）总位数恒为 8 的整数倍，底层指针与字节长度零位偏移直通全部 I/O 与共享表路径。 |
| **INV-2** | **分段推导零中间容器分配** | `Vec`、`Map`、`Binary` 三类推导配合任意 `<<pat>> <= bin` 生成器均为单趟标量字节游标循环：**0 个中间 `Vec<Tuple>`、0 次循环尾游标 `binary_slice`、0 个每步临时 `chunk_expr` `Binary`**。 |
| **INV-3** | **生成器严格单调有界终止** | 任何 `<<pat>> <= bin` 单步迭代必须满足 `next_pos > pos`；一旦某步消费字节数为 `0` 或剩余字节不足，立即终止当前生成器循环，从根源杜绝零步进死循环。 |
| **INV-4** | **类型化零分支位段构造** | 整数与浮点位段在已知静态类型上直接降为 Cranelift 寄存器扩展、移位、`bitcast` 与 `bswap` 指令，彻底清零 `to_u64_bits_expr` 的三层 `as?` 分支与 `encode_float` 临时堆分配。 |
| **INV-5** | **双 Cranelift 后端对等与零回退** | 新增位段与推导式快路径在同步 `cranelift_jit/lower.rs` 与 C1M 无栈 `proc_stackless.rs`（经 `shared_fast_ops.rs`）100% 对等内联，绝不触发整函数回退解释器或 `ColdParkedVm`。 |
| **INV-6** | **常驻进程零内存膨胀** | 游标与亚字节位累加器仅占用函数局部标量寄存器/帧槽；`320B ProcessSlot`、`<= 128B SlimActorHeap` 与 `CowBinary` 24B 槽位体积 **+0 B**。 |

## 2. 语言语法与静态类型语义规范

### 2.1 受检动态长度表达式 `:(expr)` 与动态整数位宽

将二进制段语法扩展为 `Value[:SizeSpec][/TypeSpecifierList]`，其中 `SizeSpec` 支持三种形态：
- 正整数字面量：`:16`、`:0x20`（编译期常量 `SegSize::Const(usize)`）；
- 单个标识符：`:len`（局部变量引用 `SegSize::Var(String)`）；
- **括号算术表达式**：`:(expr)`（`SegSize::Expr(Box<Expr>)`），允许任意无挂起副作用的整数算术、位运算、字段访问或纯函数调用表达式：

```cer
// 1. 单次模式匹配直接解出 IPv4 可选头与载荷（无需二次拆包）
parse_ipv4_options(pkt: Binary): Option<{Binary, Binary}> ->
    case pkt of
        <<4:4, ihl:4, _tos_to_dst:152, opts:((ihl - 5) * 4)/binary, payload/binary>> when ihl >= 5 ->
            Some({opts, payload});
        _ ->
            None
    end.

// 2. 动态位宽整数构造（如 Huffman / 紧凑变长编码）
pack_code(acc: Binary, code: u64, width: u64): Binary ->
    <<acc/binary, code:(width), 0:((8 - (width % 8)) % 8)>>.
```

**求值与安全边界规则**：
1. **括号强制消歧**：凡含运算符或函数调用的长度表达式必须写为 `:(expr)`，从而与类型分隔符 `/`、段分隔符 `,` 及推导分隔符 `||` 保持 LL(1) 无歧义解析。
2. **模式匹配端**：`:(expr)` 可引用**同一模式左侧已绑定**的无符号整数位段变量及外层作用域只读变量；若 `expr` 类型为有符号整数且运行期求值 `< 0`，或 `ihl - 5` 在无符号运算下发生下溢，或 `size * unit` 超出剩余位数 `(len - pos) * 8`，当前模式分支**安全判定为不匹配**并转入下一分支（绝不在模式测试阶段崩溃整个进程）。
3. **二进制构造端**：整数段动态位宽 `bits = size * unit` 允许运行期落在 `0..=64`（`0` 位写入 0 比特，方便表达对齐补零 `0:((8 - rem) % 8)`）；若运行期 `size < 0`、`bits > 64`，或包含动态位宽整数段的连续位域组在非整数段前 / `>>` 结束处累计总位数不是 8 的倍数，触发确定性运行期值错误（`FAULT_INVALID_VALUE`，在 `try ... catch` 下映射为 `'error':'badarg'`）。

### 2.2 静态类型驱动的构造段默认说明符推导

在类型推导完成后的构造端（`<<seg1, seg2, ...>>` 及二进制推导输出头），当某一段**既未显式书写 `/TypeSpecifier`、也未显式书写 `:Size`** 时，按段值表达式的静态类型 `T` 唯一确定默认说明符：

| 构造段值静态类型 `T` | 无说明符时的静态默认展开 | 显式写出 `:Size` 但无 `/Type` 时的规则 |
| :--- | :--- | :--- |
| `u8..u64`, `i8..i64`, `u128`, `i128` | `:8/integer-unsigned-big-unit:1`（未注 `:Size` 时校验 `0..=255`） | `:Size/integer-unsigned-big-unit:1`（二补数截断低 `Size` 位） |
| `Binary` | `/binary`（整段零拷贝或尾追加拼接） | 必须显式写 `/binary` 或 `/bytes`（防止将字节截断误写为整数位宽） |
| `String` | `/utf8`（直接向目标缓冲写入 UTF-8 字节，免中间 `Binary`） | 编译期报错（UTF 段不支持 `:Size`，需先切片或转 `Binary`） |
| `f32` | `:32/float-big-unit:1` | `:Size/float-big-unit:1`（校验有效总位宽为 32 或 64） |
| `f64` | `:64/float-big-unit:1` | `:Size/float-big-unit:1`（校验有效总位宽为 32 或 64） |
| 其他类型（`Vec`, `Map`, `Struct` 等） | 编译期类型错误，提示使用 `term_to_binary` 或显式转换字段 | 编译期类型错误 |

**模式匹配端保持显式原则**：在模式 `case bin of <<a, b>>` 中，`a` 与 `b` 的类型正是由模式说明符决定的，因此模式端未标类型的标识符继续严格默认为 `8-bit u64` 整数字节绑定，子串匹配继续显式书写 `rest/binary` 或 `body:n/binary`，保证局部阅读零歧义。

### 2.3 二进制推导式内的寄存器级亚字节位流累加器

为优雅覆盖论文 §5 的 UU-decode（6-bit）、Base32（5-bit）、Huffman 码表与紧凑遥测位流打包，同时坚守 **INV-1（`Binary` 恒为 8-bit 整字节序列）**，将对齐检查规则精细化为：
- **单次独立构造 `<<...>>`**：维持现行 `Scheme A`——每个非整数段前及末尾 `>>` 处累计位数须为 8 的倍数；
- **二进制推导式 `<< out_seg1, ... || qualifiers >>`**：允许单步迭代产出的总位数 `step_bits` **不是 8 的倍数**（包括静态亚字节位宽如 `:6`、`:3` 或动态位宽 `:(bits)`），由推导式循环在 CPU 寄存器中跨迭代流式拼接比特，并在循环结束时按尾对齐策略刷出末字节：

```cer
// UU-decode：每步过滤有效 ASCII 并直接向寄存器位累加器推入 6 bit
uudecode(src: Binary): Binary ->
    <<(b - 32):6 || <<b>> <= src, b >= 32 andalso b <= 95>>.

// Huffman 编码：动态位宽逐符号流式打包进同一 Binary
huffman_encode(syms: Vec<{u64, u64}>): Binary ->
    <<code:(bits) || {bits, code} <- syms>>.
```

**尾字节收尾契约**：当推导循环结束且寄存器位累加器尚余 `rem = bit_cnt % 8`（`1..=7`）个未刷出比特时，默认按高位优先（MSB-first）向末字节低位补 `8 - rem` 个 `0` 比特凑齐整字节（若业务协议需要精确知道有效总比特数，由外层帧头显式携带 `total_bits`；若需有状态跨函数逐位读取任意非对齐比特流，由标准库 `std/bitstream.cer` 提供零堆分配的 24B 值类型 `BitReader { data: Binary, bit_pos: u64, bit_len: u64 }`，绝不向 `Binary` 核心类型注入亚字节尾碎片）。

### 2.4 二进制生成器 `<=` 尾帧终止与零步进防死循环契约

1. **静态零进展拦截**：编译期计算分段生成器模式 `<<pat>> <= bin` 的最大可能消费字节数；若所有段均为 0 宽（如 `<<>>` 或 `<<_:0>>`），编译期直接拒绝并报错 `"binary generator pattern must consume at least 1 byte"`。
2. **运行期严格单调门禁**：对含动态长度段（如 `<<chunk:n/binary>>` 或 `<<chunk:(expr)/binary>>`）的生成器，编译生成的单步测试条件强制附加 `andalso next_pos > pos`——一旦运行期 `n == 0` 导致本步未推进游标，立即按终止分支跳出生成器循环，保证任意输入在至多 `len(bin)` 步内必然停机。

## 3. 编译器降级与 Cranelift JIT 零分配实现架构

### 3.1 架构分层迁移：从 `celc-parser` 语法糖脱糖迁入类型化 MIR 管线

当前二进制位段与分段推导之所以产生临时容器和三层类型试探，根源在于过早在无类型信息的 `celc-parser` 中拼凑源码级 AST。新管线将职责清晰切分为三层：

1. **前端 AST 层（`celc-parser`）**：解析并保留结构化的 `Expr::BinaryConstruct(Vec<AstBinSeg>)`、`BinaryPattern`（含 `SegSize::Expr`）与统一的 `Qualifier::BinaryPatternGenerate { pat: BinaryPattern, iterable: Expr }`，在前端仅做语法合法性与静态常量位宽对齐预检，**不再在 Parser 中生成 `to_u64_bits_expr` 或 `__cel_bgen_items_` 临时 `Vec` AST**。
2. **单态化与类型检查层（`celc-mir/src/monomorphize.rs` & `local_infer.rs`）**：利用已知具体类型完成 §2.2 的构造段默认说明符推导（`Binary -> /binary`、`String -> /utf8`、`f32/f64 -> /float`），校验 `:(expr)` 为整数类型，并推导生成器模式绑定的精确类型。
3. **Typed MIR 与 Cranelift 后端层（`celc-mir/src/nested.rs` & `cranelift_jit`）**：直接将推导式和位段构造编译为单遍标量游标循环、目标缓冲直写指令与寄存器位累加器。

### 3.2 单遍标量游标推进（彻底拔除 `__cel_bgen_items_` 与逐轮 `binary_slice`）

对任意输出容器（`Vec`、`Map`、`Binary`）与任意多层生成器/过滤器组合，所有 `<<pat>> <= iterable_expr` 限定符统一按从外到内嵌套直接展开为标量游标循环，彻底废弃 `lower_ext_qualifiers_for_collection` 的两遍物化方案：

```text
// 任意 [out_expr || <<pat>> <= bin_expr, filter_expr, y <- ys] 的 MIR 等价控制流骨架：
let acc = alloc_output_container(precomputed_capacity_hint);
let subj: Binary = borrow_or_eval(bin_expr);   // 若 bin_expr 与 acc 无别名则只读借用，零 clone
let len: u64 = binary_len(subj);
let mut pos: u64 = 0;

while pos < len {
    // 1. 直接在 (subj, pos, len) 上内联测试前缀长度、常量字节、UTF 合法性与动态段边界
    let (matched, next_pos) = inline_test_pattern(subj, pos, len);
    if !matched || next_pos <= pos {
        break; // 尾帧不足、常量失配或 0 字节步进：安全结束本层生成器
    }
    // 2. 仅提取后续表达式实际读取的绑定（_ 忽略段零提取，子 Binary 段仅在被引用时做 O(1) slice）
    let bindings = inline_capture_used_bindings(subj, pos);
    pos = next_pos; // 纯 u64 寄存器加法，0 次尾剩余切片构造！

    // 3. 原地内联后续过滤器与内层生成器，直接写入外层唯一 acc
    if filter_expr(bindings) {
        for y in ys {
            sink_into_accumulator(acc, out_expr(bindings, y));
        }
    }
}
```

**注意区分 Erlang 推导过滤语义与生成器终止语义**：
- 当生成器模式含有**字面量前缀过滤**（如论文 Program 2 在 ZIP 流中连续扫描同构记录 `<<0x04034b50:32/little, ...>> <= zip_bin`，直到遇到 Central Directory 魔数 `0x02014b50` 停止）：模式失配标志着该同构帧序列结束，执行 `break` 正常终止生成器（与现代 Erlang/OTP `<<Pat>> <= Bin` 行为 100% 一致）；
- 而位于逗号后的显式布尔过滤器 `, csz > 1024` 为 `false` 时，只跳过本轮 `sink_into_accumulator` 并继续推进下一帧（`continue`）。

### 3.3 目标缓冲直写（Direct Accumulator Sink）与静态比例容量预留

1. **统一目标累加器下沉**：在 MIR 中为分段二进制构造引入 `lower_binary_segments_into(acc_reg: Reg, segments)`：
   - 独立构造表达式 `<<seg1, seg2, ...>>` 等价于先初始化 `acc_reg`（复用现有首段 `<<acc/binary, ...>>` 原地尾追加优化与 `<= 8B` `PendingBinary` 寄存器打包），再向 `acc_reg` 写入剩余段；
   - 二进制推导式 `<<seg1, seg2, ... || qualifiers>>` 在循环外只创建**唯一一个** `acc_reg`，循环体每次迭代直接调用 `lower_binary_segments_into(acc_reg, segments)` 向 `acc_reg` 原地追加字节或切片，**每轮迭代新建临时 `Binary` 的次数从 1 降为 0**。
2. **静态比例容量预留（`Op::BinaryNewWithCap { dest, capacity }`）**：升级 `nested.rs:1009`，在进入推导循环前静态分析首层生成器与单步输出字节宽度：
   - 若首层为 `x <- src_vec`（或 `<<b>> <= src_bin`）且无过滤器、单步输出固定为 `K` 字节：预计算 `cap = len(src) * K`；
   - 若首层为定长帧二进制生成器 `<<pat (固定 M 字节)>> <= src_bin` 且单步输出固定为 `K` 字节：预计算 `cap = (len(src_bin) / M) * K`；
   - 若含过滤器 `Filter`：保守取折半提示 `(estimated / 2)`（且单次预留上限夹紧至 `min(estimated, 16 MiB, remaining_heap_quota)` 防恶意长度包预分配攻击）；
   - 当运行期计算出的 `cap <= 23`（`INLINE_BIN_CAP`）时，直接初始化为栈上/槽内 `CowBinary::Inline`（**0 堆分配**）；当 `cap > 23` 时一次性 `try_alloc_vec(ctx, cap)` 到位，循环内命中 `len + step <= binary_caps[idx]` 内联指针直写快路径，彻底消除 `128 -> 256 -> 512 ...` 扩容拷贝。

### 3.4 类型化位段与寄存器级亚字节位累加器的 Cranelift 指令生成

1. **零分支标量位段直写**：
   - 源类型为 `u8 / u16 / u32 / u64` 或 `i8 / i16 / i32 / i64`：在 Cranelift IR 中已是单个 `i64` 寄存器值（窄类型最多 1 条掩码/扩展指令），直接按端序执行 `bswap` + 非对齐 `store` 写入 `binary_headers[idx].ptr + len`，彻底删除 `to_u64_bits_expr` 的三层 `Option` 拆包分支。
   - 源类型为 `f32 / f64`：直接用 Cranelift `bitcast` 转为 `i32 / i64` 整数寄存器（`f64 -> f32` 先执行 1 条 `fdemote`），按大/小端 `bswap` 后直接写入目标 `Binary` 缓冲区，**0 次 `std::binary::encode_float` 外部函数调用、0 次临时堆分配**。
   - 源类型为 `String` 且说明符为 `/utf8`：直接读取 `TextHeader (ptr, len)` 调用 `memcpy` 追加至目标 `Binary` 尾部，省去构造中间 UTF-8 `Binary` 句柄。
2. **亚字节位流累加器（Bit-Stream Loop Registers）**：
   当二进制推导式输出头包含亚字节动态或非 8 倍数步长位段时，循环携带两个纯寄存器变量 `bit_buf: i64`（64 位移位缓冲）与 `bit_cnt: i32`（当前已缓存位数 `0..=63`）：
   - 追加 `w` 位（`1 <= w <= 64`）整数 `val`：
     - 若 `bit_cnt + w <= 64`：`masked = val & ((1 << w) - 1)`（`w == 64` 时免掩码），`bit_buf = (bit_buf << w) | masked`，`bit_cnt += w`；当 `bit_cnt >= 32` 时，一次性提取高 32 位执行 `bswap.i32` 写入目标缓冲 4 字节并 `bit_cnt -= 32`（比逐字节刷出再吞吐翻 4 倍！）；
     - 若 `bit_cnt + w > 64`（跨 64 位边界）：先将高 `64 - bit_cnt` 位拼满 `bit_buf`，单条 `bswap.i64` 刷出 8 字节，再将剩余低位存入新 `bit_buf`；
   - 循环退出收尾：先按 `bit_cnt >= 8` 刷出完整字节，若最终 `rem = bit_cnt & 7 > 0`，执行 `last_byte = (bit_buf << (8 - rem)) & 0xFF` 追加末字节。整个 UU-decode 或 Huffman 编码循环体全部在 CPU 通用寄存器内完成。

## 4. 边界条件、实施分期与跨方案串行衔接契约

### 4.1 八大边界与安全防护矩阵

| 场景 | 潜在陷阱 | 强制防护机制 |
| :--- | :--- | :--- |
| **1. 自引用覆写 `bin = <<b + 1 \|\| <<b>> <= bin>>`** | 若输入 `subj` 与输出 `acc` 共用缓冲，原地追加或改写会污染尚未读取的输入后缀 | 输出累加器 `acc` 始终由新建句柄 `Op::BinaryNewWithCap` 承载；旧 `bin` 句柄在循环期间保持不可变视图，循环结束后才重绑定局部变量 `bin`，天然读写隔离。 |
| **2. `:(expr)` 算术溢出或有符号负数** | `ihl = 2` 时 `(ihl - 5) * 4` 下溢成巨大正数或负数越界读内存 | 模式端使用受检算术：任何有符号负值、无符号加减乘溢出或 `byte_len > len - pos` 均短路置 `matched = false` 安全落入下一模式分支，绝不越界访存。 |
| **3. 动态零宽段 `<<x:n/binary>> <= bin`（`n == 0`）** | 每次消费 0 字节导致无限循环卡死 Worker（除非靠 4000 Reductions 抢占但永不结束） | 单步游标更新硬编码守卫 `next_pos > pos`，0 进展当场 `break` 结束该层生成器。 |
| **4. 多层生成器嵌套 `[ {a, b} \|\| <<a:16>> <= b1, <<b:16>> <= b2 ]`** | 内层生成器游标在外层进入第 2 轮时未归零导致漏数据 | 每层生成器拥有各自词法块内的独立 `pos_k = 0` 初始化语句；若 `b2` 是循环不变只读变量，内层仅重置 `pos_2 = 0`，零重复求值与克隆。 |
| **5. 推导体或过滤器内触发异步挂起（`receive` / I/O）** | 挂起切出时若只存了裸指针 `*const u8`，唤醒或紧缩 GC 后悬垂 | 跨挂起点的生成器只持久化 `(subj_handle: u64, pos: u64)` 加上位累加器 `(bit_buf: u64, bit_cnt: u64)`，恢复后从 `binary_headers[subj_handle]` 重新取基址指针，100% 免疫紧缩重定位。 |
| **6. 推导中途触发运行期异常被外层 `try ... catch` 捕获** | 半成品累加器 `acc` 残留在竞技场导致内存泄漏或脏状态逃逸 | `acc` 是推导式内部隐藏局部变量，异常跳入外层 `catch / after` 时对外不可见，并在下一次安全点由 `compact_ctx_from_frame_roots` 自动按不可达孤儿槽回收。 |
| **7. 小端动态位宽整数 `val:(w)/little`（`w` 非 8 倍数）** | 字节序与残余高位比特拼接顺序同 Erlang 不一致 | 严格对齐 `seg_spec.rs:75-91` 既有契约：先按低字节优先写出 `w / 8` 个完整 8-bit 字节，若 `r = w % 8 > 0`，再将最高 `r` 位（位 `8*(w/8) .. w`）按 MSB-first 写入尾比特。 |
| **8. 恶意输入触发超大预分配请求** | 虽有输入长度推导，但多层笛卡尔积 `len1 * len2 * K` 乘法溢出或超配额 | 预估容量全程使用 `saturating_mul` 并硬上限夹紧至 `min(16 MiB, ctx.remaining_heap_budget())`，超出部分走按需渐进扩容并受 `FAULT_MEMORY` 严格保护。 |

### 4.2 四阶段实施路径与上线验收门禁

| 阶段 | 涉及核心模块 | 交付内容与验收指标 |
| :--- | :--- | :--- |
| **Stage 1：`:Size` 算术表达式与零步进防护** | `celc-parser/src/list_patterns/{seg_spec.rs, bytes.rs}` | 支持 `:(expr)` 长度表达式（模式匹配与构造双端）及生成器 `next_pos > pos` 单调门禁；通过 IPv4 可选头、ZIP 记录头及 `n == 0` 退化单测。 |
| **Stage 2：类型化位段降级与免写 `/binary`** | `celc-parser`、`celc-mir/src/{monomorphize.rs, nested.rs}`、`shared_fast_ops.rs` | 将 `BinaryConstruct` 下移至类型化阶段：`Binary`/`String`/`f32`/`f64` 自动推导默认说明符，彻底移除 `to_u64_bits_expr` 与 `encode_float` 临时分配；同步 `lower.rs` 与 `proc_stackless.rs` 内联快路径。 |
| **Stage 3：单遍标量游标与目标缓冲直写 + 容量预留** | `celc-parser/src/list_patterns/bytes.rs`、`celc-mir/src/nested.rs`、`cranelift_jit/binary.rs` | 废除 `__cel_bgen_items_` 两遍物化与每轮 `chunk_expr` 临时 `Binary`；接入 `Op::BinaryNewWithCap`；基准测试断言 10,000 帧二进制解析/转码推导在循环期内 **堆分配次数 == 1**。 |
| **Stage 4：寄存器亚字节位累加器与 `std/bitstream.cer`** | `celc-mir/src/nested.rs`、`cranelift_jit`、`stdlib/std/bitstream.cer` | 实现推导式 `(bit_buf, bit_cnt)` 32/64 位批量刷出指令生成与动态整数位宽 `0..=64`，补齐标准库零堆分配 `BitReader` 与 API 文档 `docs/api/bitstream.md`。 |

### 4.3 与《容器与数据布局重构总方案》及《`try / catch / after` 设计》的串行衔接契约

为避免与正在推进的 [container_and_data_layout_audit.md](../performance/container_and_data_layout_audit.md)（Batch 1–6）在 `celc_parser::Expr`、`celc-mir/src/nested.rs`、`clone_elision.rs` 以及双 Cranelift 后端位串代码中产生冲突，本方案严格遵循以下串行顺序与五条技术衔接不变量：

1. **串行落地次序**：等待 `container_and_data_layout_audit.md`（Batch 1–6）全部合入并稳定 $\rightarrow$ 落地 `try-catch-after-and-defer-design.md`（或与本方案按模块无交集顺序串行合入），在此之前**不修改任何 `.rs` / `.cer` 源码**。
2. **复用 `shared_fast_ops.rs` 双后端统一位串内联（衔接容器重构 #30）**：容器重构 Batch 5–6 将把 `lower.rs` 独有的 49 处位串 `BinaryPush / BinaryConcat` 内联快路径抽入 `shared_fast_ops.rs` 供 `proc_stackless.rs` 共用；本方案新增的 `BinaryNewWithCap`、4/8 字节批量整数/浮点位段直写与位累加器刷出逻辑**只写在 `shared_fast_ops.rs` 一处**，天然保证同步 JIT 与 C1M 无栈进程 100% 机器码对等，同时拔除 #28 中“推入浮点/`i128` 导致整函数踢出 Cranelift JIT”的回退断崖。
3. **衔接 `TextArena` 零拷贝视图与 `CowBinary` 钉住契约（衔接容器重构 #12、P0-8、P0-10）**：构造端 `String` 默认 `/utf8` 直写直接读取新 `CowText`（含 23B `Inline` SSO 与子切片视图）的 `(ptr, len)` 头部；跨进程发送推导产出的 `Binary` 继续遵守 `FlatEnvelope` 的 `mark_pinned(Release)` 与源 `binary_caps` 清零不变量。
4. **衔接支配树 `BitSet` 只读借用消除（衔接容器重构 #26）**：单遍标量游标循环对输入 `subj: Binary` 仅执行只读长度与字节偏移读取，在升级后的跨分支/跨循环 `clone_elision.rs` 下自动省去 `bytes.rs:1999, 2260` 原本强制插入的入口 `clone(iterable)` 调用。
5. **衔接 `CheckpointRootLayout` 与 `BasicBlock.fault_target`（衔接 `try/catch/after` Stage 2 & Stage 4）**：若推导式位于 `try` 保护块内，`:(expr)` 算术溢出、构造端动态位宽越界（`FAULT_INVALID_VALUE`）或配额耗尽（`FAULT_MEMORY`）直接沿所在基本块的 `fault_target` 零栈展开跳转至 `catch / after`；跨挂起帧仅将 `subj_handle` 与 `acc_handle` 登记入 `CheckpointRootLayout` 句柄根位图，标量游标 `pos`、`bit_buf`、`bit_cnt` 走普通非根标量槽，保持 `SlimActorHeap <= 128B` 与 `ProcessSlot == 320B` 零字节增长。
