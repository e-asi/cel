# 第 12 章 · 组合子、自动编解码 `codec` 与高精度/动态值容器 API

> **本章源码**：`docs/tutorial/examples/ch12_combinators_codecs_and_values.cer`  
> **对标与超越《Erlang 趣学指南》**：第 7 章组合错误处理 + 第 9 章序列化延伸 + 第 26 章安全电线解码预备  
> **第一卷收官之章**：补齐 `option` / `result` 链式组合子、一行 `codec` 编译期自动 JSON/Term 序列化（含协议演进兼容）、动态 `json` 与安全白名单 `term`、以及金融级 `decimal` 与任意精度 `bigint`

## 1. 故事引入：推开并发大门前，打通边界序列化与精确算术的最后一公里

恭喜你走到第一卷的收官一章！在真正把进程派发出去收发网络请求、持久化快照、结算订单金额之前，任何严肃的生产级语言还必须回答四个非常现实的工程问题：

1. 除了写 `case ... of` 和 `?`，能不能像函数式流水线一样对 `Option<T>` 和 `Result<T, E>` 做优雅的链式映射与错误改写？
2. 每次定义一个业务结构体或枚举，难道都要手写几百行脆弱的 `to_json` / `from_json` 解析胶水？线上老版本快照缺了新字段或者多了废弃字段怎么办？
3. 遇到第三方开放 Webhook 发来的动态无固定 Schema JSON，或者需要跨节点传输通用二进制 `Term` 时，怎么防止外部恶意报文注入未知原子撑爆第 01 章讲过的 `1,048,576` 全局原子表？
4. 算钱和算超大加密计数器时，二进制浮点数 `f64` 的 `0.1 + 0.2 != 0.3` 精度误差以及 `i64` 的 19 位上限该用什么标准容器兜底？

这一章把 `option`、`result`、`codec`、`json`、`term`、`decimal`、`bigint` 七把瑞士军刀一次配齐。

## 2. 核心机制与基础 API 全景

### 2.1 `option` 与 `result` 函数式组合子模块

结合我们在第 08 章学到的尾参管道 `|>>` 与短闭包 `|x| ...`，`option` 和 `result` 模块可以把层层缩进的嵌套匹配拉平成清爽的单向管道（注意两模块的 `map` / `and_then` 均采用“变换函数在前、容器值在后”的数据置后签名，天生适配 `|>>`！）：

| 模块 | 核心组合子与判定 API | 行为与典型用法 |
| :--- | :--- | :--- |
| **`option`** | `is_some(opt)`、`is_none(opt)`、`unwrap_or(opt, def)`、`or_else(primary, fallback)`、`map(fn, opt)`、`and_then(fn, opt)` | `opt \|>> option:map(\|p\| p + 8000) \|>> option:and_then(check_port) \|> option:unwrap_or(8080)` |
| **`result`** | `is_ok(res)`、`is_err(res)`、`unwrap_or(res, def)`、`ok(res)` $\rightarrow$ `Option<T>`、`err(res)` $\rightarrow$ `Option<E>`、`map(fn, res)`、`map_err(fn, res)`、`and_then(fn, res)` | `map_err` 专用于跨越模块边界时给底层错误附加上下文前缀（如 `\|e\| "snapshot:${e}"`） |

### 2.2 编译期自动编解码 `struct / enum ... codec`（含协议平滑演进！）

只要在纯数据 `struct` 或 `enum`（支持无参单元变体与带载荷代数变体，以及嵌套 `Vec`、`Map`、`Option`、子 `codec` 类型）名称后面加上关键字 **`codec`**，编译器就会自动为你合成四套零反射开销的强类型序列化方法：

```cer
enum Priority codec {
    Normal,
    Urgent(u64),
}

struct Invoice codec {
    id: u64,
    priority: Priority,
    tags: Vec<String>,
    memo: Option<String>,
}
```

自动获得的四个方法：
1. **`val.to_json(): String`** 与 **`Type::from_json(text: String): Result<Type, String>`**；
2. **`val.to_term(): term::Term`** 与 **`Type::from_term(t: term::Term): Result<Type, String>`**。

更贴心的是，生成的反序列化器原生具备**在线协议平滑演进（Schema Evolution）能力**：
- **向后兼容老数据（新增可选字段）**：当读取历史快照 JSON 时，若报文里没有后来新增的 `memo: Option<String>` 字段，`Invoice::from_json` 会自动将其安全填充为 `None` 而不会报错崩溃；
- **向前容忍冗余字段（废弃旧字段）**：若历史或上游报文里多出了当前结构体已移除的 `"deprecated_col": 999`，解码器会自动跳过未知字段，只校验并提取当前所需契约字段！

### 2.3 动态 `json` DOM 模块与防原子耗尽的 `term` 电线容器

当数据模式无法在编译期固定时，标准库提供了两套安全的动态值容器：

#### （1）`json` 模块基础 API 全表

- **解析与序列化**：`json:parse(text)` $\rightarrow$ `Result<Json, String>`、`json:stringify(val)` $\rightarrow$ `String`；
- **节点构造器**：`json:null()`、`json:bool(b)`、`json:int(i)`、`json:uint(u)`、`json:float64(f)?`、`json:str(s)`、`json:array(vec_of_json)`、`json:object(map_of_json)`；
- **安全导航与类型窄化提取**（类型不符或键缺失一律返回 `None`，绝不抛异常）：`json:get(obj, key)`、`json:at(arr, idx)`、`json:keys(obj)`、`json:size(val)`、`json:is_null(val)`、`json:as_str(val)`、`json:as_i64(val)`、`json:as_u64(val)`、`json:as_f64(val)`、`json:as_bool(val)`。

#### （2）`term::Term` 动态值与 UCT v1 安全白名单反序列化

`term::Term` 是 Cel 对应 Erlang 通用动态项与外部二进制格式（External Term Format）的标准代数容器，支持全位宽整数/浮点、字符、原子、字符串、二进制及嵌套 `List` / `Tuple` / `Map`（`term:nil()`、`int(n)`、`uint(u)`、`str(s)`、`bin(b)`、`atom(a)`、`empty_list()`、`empty_tuple()`、`empty_map()`、`push`、`tuple_push`、`put`、`get`、`at`、`tag`、`as_int` / `as_str` / `as_atom` 等）。

**最关键的安全设计在于二进制反序列化双入口**：
- `term:term_to_binary(t)?` 将 `Term` 编码为紧凑并受深度/节点预算保护的二进制帧；
- **`term:binary_to_term(bytes)?` 默认只放行 6 个系统基础原子**（`'nil'`、`'true'`、`'false'`、`'ok'`、`'error'`、`'undefined'`），凡是字节流里夹带任何自定义原子都会被直接拦截返回 `Err`！
- 当你需要解码业务自定义原子标签或键名（例如 `'invoice_total'`）时，显式调用 **`term:binary_to_term_with_atoms(bytes, allowed_vec)?`**（最多额外放行 256 个编译期已知原子），或者用 `term:binary_to_existing_atom(bin)?` 仅查找已存在原子——从根源上免疫了困扰 Erlang 社区多年的 `binary_to_term` 原子表耗尽 DoS 攻击！

### 2.4 金融十进制 `decimal::Decimal` 与任意精度整数 `bigint::BigInt`

遇到金额、税率、账单分摊或超过 `u64::MAX`（约 $1.84 \times 10^{19}$）的大整数运算时，请把 `f64` 和 `i64` 留在门外：

| 模块 | 核心基础 API 签名 | 工程要点 |
| :--- | :--- | :--- |
| **`decimal`** | `parse(str)?`、`format(d)?`、`add(a, b)`、`subtract(a, b)`、`multiply(a, b)?`、`divide(a, b, scale)?`、`round(d, scale)?`、`compare(a, b)` | 十进制精确小数表示，`19.99 * 3 + 1.655` 经 `round(..., 2)` 稳定产出 `"61.62"`，零二进制浮点舍入漂移 |
| **`bigint`** | `from_u64(u)`、`parse(str)?`、`format(b)?`、`add(a, b)`、`subtract(a, b)`、`multiply(a, b)`、`divmod(num, den)?`、`shift_decimal(b, places)`、`compare(a, b)` | 任意长度十进制/大整数精确算术，`divmod` 同时返回商与余数并安全拦截除零错误 |

## 3. 保持冷静（Keep It Cool）：静态 `codec` 优先，动态 `Json` / `Term` 守门

不要因为有了 `json:get` 和 `term::Term`，就在核心业务模块之间到处传无模式动态字典——那等于自废第 04 章穿上的静态类型铠甲！**最佳实践是“外松内严”**：只把 `json` / `term` 用在最外层网关探针或未知版本嗅探（例如第 22 章先用 `json:get(root, "version")` 检查快照大版本号），一旦确认协议版本，立刻交给编译期生成的 `Type::from_json` 或白名单受限的 `binary_to_term_with_atoms` 转成强类型 `struct` / `enum` 再送入业务内核。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **告别手写 `maps` <-> `#record` 转换地狱**：一行 `codec` 同时打通 JSON 与二进制 `Term` 双向转换。
- **默认安全的 `binary_to_term`**：在 Erlang 中必须时刻提醒全团队写 `binary_to_term(Bin, [safe])`（漏写一次就是高危漏洞）；Cel 把默认无参的 `term:binary_to_term(bin)` 设为最严格的 6 原子只读沙箱，必须显式提供 `allowed` 白名单才放行自定义业务原子。

## 5. 完整可运行示例与 CLI 实验

`ch12_combinators_codecs_and_values.cer` 一次性闭环验证了：① `option` 与 `result` 管道组合子；② 带载荷枚举 + 结构体 `codec` 的 JSON 与 `Term` 双重往返，以及老版本 JSON 缺字段/多废弃字段的自动兼容演进；③ `json` DOM 读取；④ `decimal` 精确含税金额四舍五入与 `bigint` 超大整数乘法；⑤ `term:binary_to_term` 默认拦截陌生业务原子 `'invoice_total'` 与 `binary_to_term_with_atoms` 白名单放行：

```cer
enum Priority codec {
    Normal,
    Urgent(u64),
}

struct Invoice codec {
    id: u64,
    priority: Priority,
    tags: Vec<String>,
    memo: Option<String>,
}

parse_positive(raw: String): Result<i64, String> ->
    case string:to_integer(raw) of
        Ok({n, ""}) when n > 0 -> Ok(n);
        _ -> Err("invalid positive int")
    end.

main(): Result<String, String> ->
    opt_port: Option<i64> = Some(90),
    resolved_port = opt_port
        |>> option:map(|p| p + 8000)
        |>> option:and_then(|p| if p < 65535 -> Some(p); _ -> None end)
        |> option:unwrap_or(8080),

    qty_res = parse_positive("12")
        |>> result:map(|n| n * 3)
        |>> result:map_err(|e| "err:${e}"),
    qty = result:unwrap_or(qty_res, 0),
    io:println("port=${resolved_port},qty=${qty}"),

    inv = Invoice {
        id: 101,
        priority: Priority::Urgent(1),
        tags: vec:from(["vip", "annual"]),
        memo: Some("prepaid")
    },
    inv_json = inv.to_json(),
    inv_roundtrip = Invoice::from_json(clone(inv_json))?,
    inv_term_ok = Invoice::from_term(inv_roundtrip.to_term())?,

    legacy_json = "{\"id\":102,\"priority\":\"Normal\",\"tags\":[\"legacy\"],\"deprecated_col\":999}",
    evolved = Invoice::from_json(legacy_json)?,
    evolved_memo = option:unwrap_or(evolved.memo, "no_memo"),

    dom = json:parse(inv_json)?,
    dom_id = json:get(dom, "id")
        |>> option:and_then(|v| json:as_u64(v))
        |> option:unwrap_or(0),
    io:println("codec_id=${inv_term_ok.id},dom_id=${dom_id},evolved=${evolved.id}:${evolved_memo}"),

    unit_price = decimal:parse("19.99")?,
    tax = decimal:parse("1.655")?,
    three = decimal:parse("3")?,
    subtotal = decimal:multiply(unit_price, three)?,
    gross = decimal:round(decimal:add(subtotal, tax), 2)?,
    gross_str = decimal:format(gross)?,

    big_a = bigint:parse("100000000000000000000")?,
    big_b = bigint:from_u64(42),
    big_str = bigint:format(bigint:multiply(big_a, big_b))?,

    t_map = term:put(term:empty_map(), 'invoice_total', term:int(77))?,
    wire = term:term_to_binary(t_map)?,
    blocked_default = result:is_err(term:binary_to_term(clone(wire))),
    decoded_ok = term:binary_to_term_with_atoms(wire, vec:from(['invoice_total']))?,
    ok_val = case term:get(decoded_ok, 'invoice_total')? of
        Some(v) -> option:unwrap_or(term:as_int(v), -1);
        None -> -1
    end,
    Ok("total=${gross_str},big=${big_str},term=${ok_val},whitelist_blocked=${blocked_default}").
```

运行验证：

```bash
cel check docs/tutorial/examples/ch12_combinators_codecs_and_values.cer --json
cel run docs/tutorial/examples/ch12_combinators_codecs_and_values.cer --no-io --json
```

核对输出与返回值：
- `port=8090,qty=36`：`Some(90)` 映射并校验范围后得 `8090`；`"12"` 解析乘 3 得 `36`；
- `codec_id=101,dom_id=101,evolved=102:no_memo`：`Invoice` 经 JSON 与 `Term` 双重往返完好无损，而缺少 `memo` 且多出 `deprecated_col` 的旧版报文平滑演进解码为 `102` 与 `None`（`"no_memo"`）；
- 返回 `Ok("total=61.62,big=4200000000000000000000,term=77,whitelist_blocked=true")`：`19.99 * 3 + 1.655 = 61.625` 精确保留两位小数得 `"61.62"`，22 位超大整数毫无溢出，且未加白名单的 `binary_to_term` 被成功拦截（`whitelist_blocked=true`）！

至此，第一卷十二章的**全套基础语法、现代语法糖、所有权与全部单进程数据结构基础 API** 已悉数收入你的武器库。下一章起，我们正式开启第二卷 C1M 百万级轻量并发之旅！

## 6. 动手推演挑战：端口上限越界回退与原子白名单替换

1. 把开头 `opt_port: Option<i64> = Some(90)` 改成 `Some(60000)`，第一行打印的 `port=` 会变成多少？
2. 把 `term:put(term:empty_map(), 'invoice_total', ...)` 里的自定义原子 `'invoice_total'` 换成 6 个内置默认白名单原子之一的 `'ok'`，返回值末尾的 `whitelist_blocked=` 会从 `true` 变成什么？

<details>
<summary>核对推导</summary>

1. 变成默认兜底值 `8080`！因为 `60000 + 8000 = 68000 >= 65535`，在 `option:and_then` 端口合法性守卫处被过滤为 `None`，随后由 `option:unwrap_or(8080)` 接管回退。
2. 变成 `false`！因为 `'ok'` 属于 `term:binary_to_term` 默认内置放行的 6 个基础原子（`'nil'`、`'true'`、`'false'`、`'ok'`、`'error'`、`'undefined'`）之一，无需额外白名单即可直接安全解码。

</details>
