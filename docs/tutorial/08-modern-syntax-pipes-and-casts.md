# 第 08 章 · 现代人体工学语法：插值、双管道、受检转型与模式流水线

> **本章源码**：`docs/tutorial/examples/ch08_modern_syntax_and_pipes.cer`  
> **对标与超越《Erlang 趣学指南》**：第 3、6、7 章高阶控制流收束 + Cel 现代语法糖全景  
> **核心定位**：把日常工程最提效的 7 组现代人体工学语法一次讲透，彻底告别嵌套括号地狱、静默数值截断与手写格式化胶水

## 1. 故事引入：为什么表达力强的安全代码不该长得像洋葱？

学完前七章，你已经能写出类型严密、所有权清晰、错误零遗漏的 Cel 代码。但一旦进入真实的网关配置与指标清洗业务，你很快会遇到四件烦心事：

1. 想把一串列表先过滤再映射再求和，传统函数嵌套从里往外写成了 `lists:sum(lists:map(lists:filter(xs, ...), ...))`，阅读顺序与数据流向完全拧巴；
2. 每次给 `lists:map` 传一个无需捕获外部环境的小函数，都要完整敲一遍 `fn(x: i64): i64 -> x * 2 end`；
3. 从配置里读出一个 `i64` 端口号或配额，想缩窄成网络报文头里的 `u8` / `u16`，在 C 或 Rust 里随手写个 `as u8` 会把 `300` 静默截断成 `44`，埋下极难排查的线上事故；
4. 一段校验流程同时混杂了返回 `Option<T>` 的字典查询与返回 `Result<T, E>` 的范围检查，单靠 `?` 无法直接串在同一条表达式里。

这一章我们把 Cel 编译器原生支持的**全部现代人体工学语法糖**一次摊开——它们在编译期 100% 展开为零额外开销的静态类型 IR，既保留强类型安全，又让代码读起来像散文一样顺滑。

## 2. 核心机制循序推导

### 2.1 字符串插值 `"${expr}"`、`char` 字面量与非移动借用

在 Cel 中，任何双引号字符串都可以直接内嵌 `${...}` 插值表达式，配合 Unicode 标量字符字面量 `c'λ'`（`char` 类型）与通用 `to_string(x)` 原语：

```cer
host: String = "sched",
port: i64 = 9090,
glyph: char = c'λ',
badge = "${host}:${port}|${glyph}",
still_alive = host.len()   // 合法！插值对 String 只做只读借用，不消耗所有权
```

这里有两条至关重要的编译器保障：
- **全标量原生格式化**：`${...}` 直接支持 `i64`、`u64`（及各整数位宽）、`f64`、`bool`、`atom`、`char` 与 `String`，无需像 Erlang `io_lib:format("~s:~B", ...)` 那样手对格式化占位符（更不会在运行时因占位符写错类型而崩掉进程）；
- **零意外 Move**：当 `${host}` 引用一个 `String` 变量时，编译器自动按**只读借用**读取其字节内容，插值结束后 `host` 依然留在原作用域可继续使用。注意插值花括号内部不要嵌套带转义双引号的字符串字面量（如遇到 `opt ?? "none"`，先在外层绑定 `val = opt ?? "none"` 再写入 `"${val}"` 更清爽）。

### 2.2 首参管道 `|>` 与尾参管道 `|>>`（以及与 `?` 的流水线组合）

为什么很多函数式语言只有一个管道符 `|>` 总觉得别扭？因为标准库里天然存在两派参数约定：
- **容器主语在前（Data-First）**：例如 `sub_args(a, b)`、`option:unwrap_or(opt, fallback)`；
- **变换规则在前、数据集合在后（Data-Last / Erlang 传统）**：例如先固定谓词或缩放因子 `scale_checked(factor, sample)`、`filter_last(pred, xs)`。

Cel 直接提供**正交双管道**，并与后缀 `?` 错误传播无缝咬合：

| 管道写法 | 编译器等价展开 | 典型适用场景 |
| :--- | :--- | :--- |
| **`x \|> f(a, b)`** | `f(x, a, b)`（注入为**第一个**参数） | 主语优先函数、`option:unwrap_or`、算术左操作数 |
| **`x \|>> f(a, b)`** | `f(a, b, x)`（注入为**最后一个**参数） | Erlang 数据置后风格高阶变换、`option:map` / `result:map` |
| **`x \|>> step(k)? \|> next(m)`** | `next(step(k, x)?, m)` | 左到右严格求值 + 遇 `Err` / `None` 立即短路返回 |

对比一下 `5 |> sub_args(2) |>> sub_args(10)` 的推演轨迹：
1. `5 |> sub_args(2)` 把 `5` 塞进首参，算出 `sub_args(5, 2) == 3`；
2. `3 |>> sub_args(10)` 把 `3` 塞进尾参，算出 `sub_args(10, 3) == 7`！

### 2.3 轻量无捕获短闭包 `|x| ...` vs 显式捕获闭包 `fn[...] ... end`

在第 06 章，我们学过带显式捕获清单的完整闭包 `fn[bias: i64 = offset](n: i64): i64 -> n + bias end`。而在 80% 无需捕获外部局部变量的 `map` / `filter` / `fold` 场景中，你可以使用极简短闭包语法：

- **单参类型自动推断**：`|x| x > 0`
- **显式参数类型标注**：`|x: i64| x + 1`
- **多参数短闭包**：`|acc, x| acc + x`
- **多语句块体短闭包**：`|x| { y = x * 10, return y + 1 }`

选型口诀只有一句话：**不捕获外部变量时一律用轻巧的 `|x| ...`；需要把外部变量快照封进闭包环境时，用显式列清资产的 `fn[k: T = v](...) -> ... end`**。另外放心：`||` 在列表推导式 `[x * 2 || x <- &xs]` 中由词法上下文精确区分，与短闭包零冲突。

### 2.4 可选链 `?.`、空值合并 `??` 与全位宽受检数值转型 `as?`

处理嵌套可选配置与跨位宽数值转换时，Cel 提供三件零崩溃利器：

1. **可选链 `?.` 与空值合并 `??`**：当 `profile` 类型为 `Option<NodeProfile>` 时，`profile?.gateway.port` 自动在 `Some(p)` 时取出 `Some(p.gateway.port)`、在 `None` 时短路为 `None`；紧接 `?? 8080` 即可在 `None` 时平滑落回默认值 `8080`。
2. **全数值位宽矩阵与受检转型 `as?`**：Cel 拥有完整的精确位宽标量家族——有符号整数 `i8`、`i16`、`i32`、`i64`、`i128`，无符号整数 `u8`、`u16`、`u32`、`u64`、`u128`，以及浮点数 `f32`、`f64`。不同位宽之间禁止隐式混算，而 **`expr as? TargetType` 永远返回 `Option<TargetType>`**：
   - `200 as? u8` $\rightarrow$ `Some(200)`（在 `0..=255` 范围内）；
   - `300 as? u8` $\rightarrow$ `None`（上溢被精准拦截，绝不静默截断成 `44`！）；
   - `-5 as? u16` $\rightarrow$ `None`（负数转无符号被精准拦截，绝不回绕成 `65531`！）。

### 2.5 默认参数、具名参数调用、多参数量重载与返回类型继承

Cel 在函数声明与调用侧提供了三项极大减少样板代码的工程特性：

- **默认参数与 `=>` 具名乱序调用**：声明 `configure_endpoint(host: String, port: i64 = 8080, retries: i64 = 3): String` 后，调用方既可以只传必填项 `configure_endpoint("sched")`，也可以按任意顺序指名道姓传参 `configure_endpoint(retries => 5, port => 9090, host => "sched")`（注意具名传参用胖箭头 `=>`，不用冒号 `:`）。
- **同名不同参重载（Arity Overloading）**：与 Erlang `connect/1`、`connect/2`、`connect/3` 一脉相承，同一模块内允许定义同名但参数个数不同的函数。
- **多子句返回类型继承**：多子句函数只需在**第一个子句**写出 `: RetType`，后续分号衔接的子句可省略返回类型标注并自动继承首句契约：

```cer
tier_bonus(0: i64): i64 -> 0;
tier_bonus(1: i64) -> 10;
tier_bonus(_: i64) -> 25.
```

### 2.6 带标签嵌套循环与 `maybe ... ?= ... else ... end` 模式流水线

最后补齐两块复杂控制流拼图：

1. **带标签的 `break` / `continue`**：在多层嵌套 `for` 或 `while` 循环头部写上 `for outer: row in 1..=3 { ... }`（或 `while top: cond { ... }`），内层即可通过 `break outer` 直接跳出整座多层循环，或用 `continue outer` 直接推进外层下一轮迭代，无需设置丑陋的布尔标志位 `found = true`。
2. **`maybe ... ?= ... else ... end` 异构短路流水线**（借鉴并静态类型化自 OTP 25 `maybe` 表达式）：当一段逻辑既要查 `Option`、又要调返回 `Result` 的校验函数、还要做 `as? u8` 窄化时，`Pattern ?= Expr` 会在匹配成功时解绑变量继续往下走，一旦任一步失配则立即跳入 `else` 块按失配原值（如 `None` vs `Err(reason)`）集中分流处理！而且 `maybe` 在普通变量位置不是保留死关键字（甚至局部变量取名 `maybe` 也不会冲突）。

## 3. 保持冷静（Keep It Cool）：何时用 `?`，何时用 `maybe`，何时绝不用默认值掩盖错误？

语法糖越甜，越要守住清晰的工程边界：
- **同构错误传播优先用 `?`**：如果整条调用链统一返回 `Result<T, String>`，直接写 `step1()?`、`step2()?` 最短促直观；只有当同一段小逻辑里**混杂了 `Option`、`Result` 或特定枚举变体解构**，且你想在一个 `else` 出口把它们归并成统一业务码时，`maybe ... ?= ... else ... end` 才是最佳拍档。
- **`as?` + `??` 不要滥用成“吞错黑洞”**：对协议报文里的非法负长度写 `(len_i64 as? u16) ?? 0` 会把攻击载荷伪装成合法的 0 字节空包！网络与持久层边界上，`as?` 失配应当转化为明确的 `Err("field out of range")` 拒绝入站。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **编译期零成本双管道**：Erlang 因缺乏原生管道符，社区常靠宏拼凑；Cel 从语法层同时提供首参 `|>` 与适配 Erlang `lists`/`maps` 思维的尾参 `|>>`，且左到右副作用顺序严格固定。
- **静态穷尽校验的 `maybe`**：OTP 25 引入了动态 `maybe ... else ... end`，若 `else` 漏写了某种失败返回值会在运行时抛 `{else_clause, Val}`；Cel 编译器静态推导所有 `?= ` 右侧可能失配的余集类型，在编译期确保 `else` 分支严丝合缝。

## 5. 完整可运行示例与 CLI 实验

`ch08_modern_syntax_and_pipes.cer` 将本章全部 7 组现代语法糖浓缩进一份零外部依赖的可运行示例中：

```cer
struct Gateway {
    port: i64,
}

struct NodeProfile {
    gateway: Gateway,
}

tier_bonus(0: i64): i64 -> 0;
tier_bonus(1: i64) -> 10;
tier_bonus(_: i64) -> 25.

sub_args(a: i64, b: i64): i64 -> a - b.

scale_checked(factor: i64, sample: i64): Result<i64, String> ->
    if sample >= 0 -> Ok(sample * factor); _ -> Err("negative sample") end.

filter_last(pred: Fn<i64, bool>, xs: Vec<i64>): Vec<i64> -> lists:filter(xs, pred).
map_last(f: Fn<i64, i64>, xs: Vec<i64>): Vec<i64> -> lists:map(xs, f).

lookup_raw_quota(tier: i64): Option<i64> ->
    if tier >= 1 -> Some(tier * 40); _ -> None end.

quota_to_u8(tier: i64): i64 ->
    maybe
        Some(raw) ?= lookup_raw_quota(tier),
        Ok(scaled) ?= scale_checked(2, raw),
        Some(byte_val) ?= (scaled as? u8),
        ((byte_val as? i64) ?? -1) + tier_bonus(tier)
    else
        None -> -1;
        Err(_) -> -2
    end.

configure_endpoint(host: String, port: i64 = 8080, retries: i64 = 3): String ->
    glyph: char = c'λ',
    badge = "${host}:${port}#${retries}|${glyph}",
    if host.len() > 0 -> badge; _ -> "invalid" end.

first_overload_slot(limit: i64): i64 ->
    visited: i64 = 0,
    for outer: row in 1..=3 {
        for col in 1..=3 {
            visited += 1,
            if row * 10 + col >= limit -> break outer end
        }
    },
    visited.

main(): Result<String, String> ->
    live: Option<NodeProfile> = Some(NodeProfile { gateway: Gateway { port: 9090 } }),
    offline: Option<NodeProfile> = None,
    p_live = live?.gateway.port ?? 8080,
    p_fallback = offline?.gateway.port ?? 8080,
    io:println("${p_live}/${p_fallback}"),

    mixed_pipe = 5 |> sub_args(2) |>> sub_args(10),
    piped_try = 4 |>> scale_checked(5)? |> sub_args(3),
    batch = [1, -2, 3, 4]
        |>> filter_last(|x| x > 0)
        |>> map_last(|x| { y = x * 10, return y + 1 }),
    io:println("${mixed_pipe}/${piped_try}/${lists:sum(batch)}"),

    q_ok = quota_to_u8(2),
    q_overflow = quota_to_u8(4),
    q_missing = quota_to_u8(0),
    io:println("${q_ok}/${q_overflow}/${q_missing}"),

    io:println_i64(first_overload_slot(22)),
    Ok(configure_endpoint(retries => 5, port => p_live, host => "sched")).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch08_modern_syntax_and_pipes.cer --json
cel run docs/tutorial/examples/ch08_modern_syntax_and_pipes.cer --no-io --json
```

逐行核对输出结果：
- 第一行 `9090/8080`：`live` 经可选链取出 `9090`，`offline` 短路落回 `8080`；
- 第二行 `7/17/83`：混排双管道算出 `10 - (5 - 2) = 7`；带 `?` 管道算出 `4 * 5 - 3 = 17`；短闭包过滤正数 `[1, 3, 4]` 并映射为 `[11, 31, 41]` 求和得 `83`；
- 第三行 `185/-1/-1`：`tier = 2` 时 `raw = 80 -> scaled = 160` 顺利通过 `as? u8` 并加上继承返回类型的 `tier_bonus(2) = 25` 得 `185`；而 `tier = 4` 时 `scaled = 320` 超出 `u8` 上限 `255`，在 `Some(byte_val) ?= (scaled as? u8)` 处产出 `None` 跳入 `else` 返回 `-1`！
- 第四行 `5`：二维网格第 1 行扫完 3 格（`11, 12, 13`），第 2 行扫到第 2 格 `22 >= 22` 时触发 `break outer` 一步跳出双层循环，累计访问 `5` 格；
- 返回值 `Ok("sched:9090#5|λ")`：乱序具名传参 + 默认参数 + `String` 非移动插值与 `char` 字面量完美合流。

## 6. 动手推演挑战：首尾管道互换与 `maybe` 错误分支分流

1. 如果把 `5 |> sub_args(2) |>> sub_args(10)` 里的第二个管道符从尾参 `|>>` 改成首参 `|>`（即 `5 |> sub_args(2) |> sub_args(10)`），输出会从 `7` 变成多少？
2. 在 `quota_to_u8` 中，什么输入会让它走入 `else` 的 `Err(_) -> -2` 分支而不是 `None -> -1` 分支？试着把 `lookup_raw_quota` 的条件改成 `if tier != 0 -> Some(tier * 40); _ -> None end` 并传入 `quota_to_u8(-1)` 验证！

<details>
<summary>核对推导</summary>

1. 变成 `-7`！因为 `5 |> sub_args(2)` 得出 `3` 后，`3 |> sub_args(10)` 会把 `3` 塞进**第一个参数**变成 `sub_args(3, 10) = 3 - 10 = -7`，而尾参管道 `3 |>> sub_args(10)` 才是 `sub_args(10, 3) = 7`。
2. 当 `lookup_raw_quota(-1)` 返回 `Some(-40)` 时，第二步 `scale_checked(2, -40)` 会返回 `Err("negative sample")`，在 `Ok(scaled) ?=` 处失配并精准落入 `else` 的 `Err(_) -> -2` 分支！

</details>
