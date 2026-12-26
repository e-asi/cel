# 第 10 章 · 线性数据结构与基础 API 全解：`Vec`、`List`、`String` 与 `Binary`

> **本章源码**：`docs/tutorial/examples/ch10_sequences_strings_and_binaries.cer`  
> **对标《Erlang 趣学指南》**：第 1.3 节位语法 + 第 5–6 章列表操作 + 第 9 章序列与二进制深化  
> **吸收现役课程**：原第 15 课 `unicode_label.cer` + 原第 20 课 `decode_frame.cer`  
> **核心定位**：系统梳理 Cel 四大线性容器的内存模型、**全部点号固有方法（Inherent Methods）**与标准库基础 CRUD / 检索 / 编解码 API

## 1. 故事引入：选错线性容器或漏掉边界 API，性能与正确性会同时塌方

写业务代码时，我们每天都在摆弄“排成一排的数据”：一排任务 ID、一串历史撤销链表、一段混着中英文与 Emoji 的用户昵称、或者一帧从 TCP 套接字刚收上来的二进制字节包。

在传统 Erlang 里，默认序列 `[1, 2, 3]` 是**单向指针链表（Cons List）**——往头部塞元素很快，但每存一个整数都要额外花两个机器字存指针，缓存局部性较差，按索引随机访问更是 $O(N)$；反过来在许多系统语言里，只有连续动态数组却没有持久化单链表，想在多版本状态之间 $O(1)$ 共享尾部又束手无策。

Cel 把选择权明明白白交到你手里：提供缓存极度友好的连续动态数组 **`Vec<T>`**、真正支持 $O(1)$ 结构共享的持久化单链表 **`list::List<T>`**、严格校验 UTF-8 的 **`String`** 以及支持写时复制零拷贝切片与位语法匹配的 **`Binary`**，并且为高频容器全部配备了直观的**点号固有方法（如 `xs.push(v)`、`s.contains(sub)`、`b.slice(a, b)`）**与完备的标准库模块函数。

## 2. 核心机制与基础 API 全景

### 2.1 连续动态数组 `Vec<T>`：固有方法、`vec` 模块与 `lists` 模块

在 Cel 中，形如 `[10, 20, 30]` 的定长字面量在不带上下文时默认为定长数组 `Array<T; N>`；赋给带类型绑定 `xs: Vec<i64> = [10, 20, 30]` 或调用 `vec_from([10, 20, 30])` / `vec:new()` 即得到连续内存动态数组 `Vec<T>`。它既支持 `xs[i]` 零基随机读写，也支持 `case xs of [] -> ...; [h | t] -> ... end` 模式解构。

#### （1）`Vec<T>` 全部点号固有方法速查

| 固有方法调用 | 返回类型与复杂度 | 行为说明 |
| :--- | :--- | :--- |
| **`xs.len()` / `xs.is_empty()`** | `u64` / `bool`（$O(1)$） | 当前元素个数 / 是否为空（等价于 `len(xs)`） |
| **`xs.capacity()` / `xs.reserve(n)`** | `u64` / `void` | 查询已分配容量 / 预留至少 `n` 个槽位避免循环内频繁扩容重分配 |
| **`xs.push(val)` / `xs.pop()`** | `void` / `Option<T>`（均摊 $O(1)$） | 尾部原地追加元素 / 弹出尾部元素（空向量安全返回 `None`） |
| **`xs.insert(idx, val)`** | `void`（$O(N)$） | 在 `0..=len` 指定下标插入元素，后续元素右移 |
| **`xs.remove(idx)`** | `T`（$O(N)$） | 移除并返回 `idx` 处元素，后续元素左移紧凑 |
| **`xs.reverse()` / `xs.clear()`** | `void`（$O(N)$ / $O(1)$） | 原地首尾翻转序列 / 清空全部元素但保留底层已分配容量 |

#### （2）`vec` 模块（现代 0 基索引接口）与 `lists` 模块（Erlang 对标接口）基础 API

| 能力分组 | `vec` 模块核心函数（首参均为 `xs: Vec<T>`） | `lists` 模块互补核心函数 |
| :--- | :--- | :--- |
| **安全单点查询** | `vec:get(xs, idx)`、`vec:first(xs)`、`vec:last(xs)`（越界均返回 `None`）；`vec:contains(xs, target)`、`vec:index_of(xs, target)` | `lists:member(xs, elem)`、`lists:nth(xs, n)`、`lists:min(xs)`、`lists:max(xs)`、`lists:sum(xs)` |
| **切片与构造组合** | `vec:slice(xs, start, stop)`、`vec:take(xs, n)`、`vec:drop(xs, n)`、`vec:repeat(val, n)`、`vec:concat(a, b)`、`vec:flatten(xss)`、`vec:dedup(xs)`（相邻去重） | `lists:seq(from, to)`、`lists:seq_step(from, to, step)`、`lists:append(a, b)`、`lists:split(xs, n)`、`lists:sublist(xs, start, cnt)`、`lists:droplast(xs)` |
| **排序与全局去重** | 搭配 `lists` 排序后使用 `vec:dedup` | `lists:sort(xs)`、`lists:sort(xs, cmp_fn)`、`lists:usort(xs)`（排序并全局去重）、`lists:uniq(xs)`（保序全局去重） |
| **配对与高阶流水线** | `vec:zip(a, b)`、`vec:enumerate(xs)`、`vec:map`、`vec:filter`、`vec:fold`、`vec:find`、`vec:any`、`vec:all` | `lists:unzip(pairs)`、`lists:partition(xs, pred)`、`lists:flatmap`、`lists:filtermap`、`lists:takewhile`、`lists:dropwhile` |
| **二元组键值表** | 推荐升级使用第 11 章的 `Map` 或 `proplists` | `lists:keyfind(xs, k)`、`lists:keymember`、`lists:keyreplace`、`lists:keydelete`、`lists:keysort(xs, pos)` |

> **所有权小贴士**：`vec` 与 `lists` 中消费或原地变换输入向量的函数会接管传入的 `Vec<T>`；如果后续还要继续读取原快照，像第 05 章学过的那样显式传入 `clone(xs)`（只读遍历则优先用 `for x in &xs` 或推导式 `x <- &xs`）。

### 2.2 持久化单链表 `list::List<T>`：何时用它替代 `Vec<T>`？

当你在写递归回溯搜索、编译器符号表作用域栈或者需要**成百上千个历史版本共享同一段尾部而不做深拷贝**时，标准库 `list` 模块提供了真正的持久化不可变单链表 `list::List<T>`：

- **构造与头部拆解（$O(1)$）**：`list:new()` 创建空表；`list:cons(head, tail)?` 在头部挂载新节点并返回 `Result<List<T>, String>`；`list:uncons(xs)?` 返回 `Option<{T, List<T>}>`（非空拆出 `{head, tail}`，空表返回 `None`）；
- **与 `Vec<T>` 双向互转及高阶操作**：`list:from_vec(v)?`、`list:to_vec(xs)?`、`list:length(xs)?`、`list:map`、`list:filter`、`list:foldl`、`list:foldr` 以及 `list:keyfind` / `keyreplace` / `keydelete`。

**一句话选型准则**：95% 的顺序存储、遍历、排序与队列缓冲直接用连续内存的 **`Vec<T>`**；唯有需要频繁在头部增删且保留多个历史分支共享尾部时，才选用 **`list::List<T>`**。

### 2.3 UTF-8 文本容器 `String`：两把长度尺子、固有方法与 `string` 模块

任何包含多语言字符或 Emoji 的系统，都必须严防“字节长度”与“人类可见字符数”混淆。拿 `"A猫🐱"` 来说：
- **网络封包与磁盘配额看 UTF-8 字节数**：`s.len()` 或 `string:length(s)` 返回 **`8`**（`'A'` 占 1 字节 + `'猫'` 占 3 字节 + `'🐱'` 占 4 字节）；
- **前端字数限制与光标移动看 Unicode 字素簇（Grapheme Cluster）**：`string:grapheme_length(s)` 返回 **`3`**，`string:to_graphemes(s)` 拆成 `["A", "猫", "🐱"]`，`string:next_grapheme(s)` 则流式剥离首字素簇与剩余子串 `Option<{String, String}>`。

#### `String` 固有方法与 `string` 模块高频 API 总表

| 分类 | 核心方法 / 函数签名 | 关键行为与注意点 |
| :--- | :--- | :--- |
| **点号固有方法** | `s.len()`、`s.is_empty()`、`s.contains(sub)`、`s.starts_with(pre)`、`s.ends_with(suf)`、`s.find(sub)`（返回字节偏移 `Option<u64>`）、`s.slice(start, stop)`、`s.push(tail)` | `s.push("!")` 原地追加子串；`s.slice` 按合法 UTF-8 字节边界左闭右开切片 |
| **裁剪、切分与拼接** | `string:trim(s)`、`string:split(s, sep)`、`string:split(s, sep, 'all')`、`string:lexemes(s, seps)`、`string:join(parts, sep)`、`string:replace(s, pat, rep)`、`string:repeat(s, n)` | `lexemes` 支持按多个分隔符同时切词并自动跳过连续空段 |
| **大小写规范化** | `string:lower_ascii(s)` / `upper_ascii(s)`、`string:lowercase(s)` / `uppercase(s)` / `casefold(s)` | HTTP 头等纯 ASCII 协议名用 `*_ascii` 最快；多语种不区分大小写比较用 `casefold` |
| **数值解析与字节互转** | `string:to_integer(s)` $\rightarrow$ `Result<{i64, String}, String>`、`string:to_float(s)`、`string:to_binary(s)`、`string:from_binary(bin)` | `to_integer("42ms")` 返回 `Ok({42, "ms"})`，校验纯数字需匹配剩余串为空 `Ok({n, ""})`！ |

### 2.4 二进制字节流 `Binary`：固有方法、`binary` 模块与完整位段修饰符

`Binary` 是网络协议、文件 I/O、加密哈希与跨节点电线帧的基石，底层采用 `CowBinary` 写时复制视图，切片零内存拷贝。

#### （1）`Binary` 固有方法与 `binary` 模块全套基础 API

- **点号固有方法**：`b.len()`（字节数）、`b.push(byte)`（追加单字节 `0..=255`）、`b.slice(start, stop)`、`b.concat(other)`；
- **安全定位与切片**：`binary:at(b, idx)`、`binary:first(b)`、`binary:last(b)`（均返回 `Option<u64>`）、`binary:part(b, pos, len)`、`binary:slice(b, start, stop)`；
- **模式检索、切分与替换**：`binary:find(b, pat)`、`binary:match(b, pat)` / `matches(b, pat)`（返回 `{offset, len}`）、`binary:starts_with` / `ends_with`、`binary:longest_common_prefix(a, b)` / `longest_common_suffix(a, b)`、`binary:split` / `split_all`、`binary:replace` / `replace_all`、`binary:copy(b, n)`；
- **十六进制、Base64 与大端/小端整数编码**：`binary:to_hex(b)` / `from_hex(s)?`、`binary:base64_encode(b)` / `base64_decode(s)?`、`binary:base64url_encode(b)` / `base64url_decode(s)?`、`binary:encode_unsigned(u, 'big')?` / `decode_unsigned(b, 'big')?`、`binary:integer_to_binary(n, base)?` / `binary_to_integer(b, base)?`。

#### （2）位语法（Bit Syntax）完整段修饰符与流式帧拆包

每一个位段遵循 `Value:Size/Type-Sign-Endian` 声明（多重修饰符用连字符 `-` 串联，如 `temp:16/signed-big`）：

- **类型修饰符**：`integer`（默认，位宽 `1..=64`）、`float`（`32` 或 `64` 位 IEEE-754）、`binary`（按字节切子视图，常配合动态长度变量 `body:size/binary` 或捕获尾部剩余流 `rest/binary`）、`utf8`（自动编解码 UTF-8 码点）；
- **符号修饰符**（仅匹配端生效）：`unsigned`（默认） vs `signed`（二进制补码有符号数，例如解析零下温度 `-12` 必须标 `signed`！）；
- **字节序修饰符**：`big`（默认网络字节序，高位在前）、`little`（x86/硬件传感器常见小端序）、`native`（随宿主 CPU）。

再加上 **3×3 正交推导式**，你可以直接从 `Binary` 逐字节或逐定长帧提取、过滤并组装出新 `Binary`（`<<expr || <<b>> <= body>>`）、`Vec`（`[b || <<b>> <= body]`）甚至 `Map`！

## 3. 保持冷静（Keep It Cool）：TCP 粘包截断防御与 UTF-8 切刀陷阱

1. **独立数据报 vs 连续 TCP 字节流模式**：解析单个 UDP 包时用精确闭合的 `<<1:8, size:16/big, body:size/binary>>`；解析 TCP 缓冲区时必须在末尾加上 `rest/binary`（`<<1:8, size:16/big, body:size/binary, rest/binary>>`），否则两帧粘在一起到达时会因为多出后一帧字节而整包匹配失败！同时，受检游标算术保证哪怕攻击者发来 `size = 65535` 而后面只有 2 字节，也只会安静走兜底分支，绝无越界崩溃。
2. **切勿按固定字节偏移硬切多语言 `String`**：对 `"A猫"` 调用字节切片若落在 `'猫'` 的 3 个 UTF-8 字节中间会导致非法切片。按字符截断 UI 摘要时，请先用 `string:to_graphemes(s)` + `vec:take(..., max_chars)` + `string:join(..., "")`。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **无需纠结“字符串到底是整数列表还是 Binary”**：Erlang 里 `"abc"` 是 `[97, 98, 99]` 单链表（每个 ASCII 字符在 64 位机上耗费 16 字节！），导致工程里到处在 `list_to_binary` 和 `unicode:characters_to_binary` 之间来回折腾；Cel 的 `String` 原生就是紧凑连续的 UTF-8 缓冲区，内存省 8 倍以上且类型与 `Vec<i64>` 泾渭分明。
- **双轨序列兼得**：`Vec<T>` 给你超越 BEAM 链表的 CPU 缓存吞吐与 $O(1)$ 随机访问，`list::List<T>` 保留纯函数式持久化共享能力。

## 5. 完整可运行示例与 CLI 实验

`ch10_sequences_strings_and_binaries.cer` 一口气实测了四大线性容器的固有方法与标准库联动：① `Vec<i64>` 预分配、插入、翻转、删除与 `lists:usort` / `vec:take` / `vec:any`；② `list::List<i64>` 的 `cons` 与 `uncons`；③ `"  A猫🐱:ready,queued  "` 的空白裁剪、分隔切词、原地追加与字节/字素双尺度测量；④ 含负数温度（`-12` 有符号大端 16 位整数）、动态长度载荷、粘包尾巴 `TAIL` 与十六进制编解码的二进制帧完整流水线：

```cer
decode_packet(packet: Binary): Result<{i64, String, u64}, String> ->
    case packet of
        <<1:8, temp:16/signed-big, size:16/big, body:size/binary, rest/binary>> ->
            upper = <<(if b >= 97 andalso b <= 122 -> b - 32; _ -> b end) || <<b>> <= body>>,
            text = string:from_binary(upper)?,
            Ok({temp, text, rest.len()});
        _ ->
            Err("malformed packet")
    end.

main(): Result<String, String> ->
    xs: Vec<i64> = vec:new(),
    xs.reserve(8),
    xs.push(30),
    xs.push(10),
    xs.insert(1, 20),
    xs.push(20),
    xs.reverse(),
    _ = xs.remove(0),
    unique_sorted = lists:usort(clone(xs)),
    top_two = vec:take(clone(unique_sorted), 2),
    has_thirty = vec:any(clone(unique_sorted), |n| n == 30),
    io:println("vec=${unique_sorted.len()},top2=${lists:sum(top_two)},has30=${has_thirty}"),

    chain0: list::List<i64> = list:new(),
    chain1 = list:cons(20, list:cons(10, chain0)?)?,
    head_val = case list:uncons(chain1)? of
        Some({h, _}) -> h;
        None -> -1
    end,
    io:println_i64(head_val),

    raw_tag = "  A猫🐱:ready,queued  ",
    clean = string:trim(raw_tag),
    parts = string:split(clone(clean), ":"),
    label = vec:first(clone(parts)) ?? "",
    flags_csv = vec:last(parts) ?? "",
    flag_items = string:split(flags_csv, ","),
    rejoined = string:join(flag_items, "|"),
    rejoined.push("!"),
    has_ready = rejoined.starts_with("ready"),
    io:println("bytes=${string:length(clone(label))},chars=${string:grapheme_length(label)},flags=${rejoined},ok=${has_ready}"),

    payload = binary:from_hex("6f6b")?,
    trailer = <<"TAIL">>,
    header = <<1:8, (-12):16/signed-big, (payload.len()):16/big>>,
    wire = header.concat(payload).concat(trailer),
    {temp_c, msg, rest_bytes} = decode_packet(wire)?,
    hex_msg = binary:to_hex(string:to_binary(clone(msg))),
    Ok("${temp_c}:${msg}:${hex_msg}:rest=${rest_bytes}").
```

运行验证：

```bash
cel check docs/tutorial/examples/ch10_sequences_strings_and_binaries.cer --json
cel run docs/tutorial/examples/ch10_sequences_strings_and_binaries.cer --no-io --json
```

核对三行输出与返回值：
- `vec=3,top2=30,has30=true`：`[30, 20, 10, 20]` 翻转后移除首元素再经 `lists:usort` 去重升序得到 `[10, 20, 30]`，前两项之和为 `30`；
- `20`：持久化单链表后 `cons` 进去的 `20` 位于表头，`uncons` 一步取出 `20`；
- `bytes=8,chars=3,flags=ready|queued!,ok=true`：`"A猫🐱"` 占 `8` 个 UTF-8 字节但仅有 `3` 个显示字符；
- 返回 `Ok("-12:OK:4f4b:rest=4")`：十六进制 `"6f6b"`（`"ok"`）解码转大写为 `"OK"`（十六进制 `"4f4b"`），有符号温度准确还原为 `-12`，且末尾粘包 `"TAIL"` 的 `4` 个剩余字节被 `rest/binary` 分毫不差地捕获！

## 6. 动手推演挑战：如果漏写 `/signed` 修饰符，零下 12 度会变成多少度？

把 `decode_packet` 模式里的 `temp:16/signed-big` 改成默认无符号的 `temp:16/big`（保持封包端 `(-12):16/signed-big` 不变），预测返回值开头的 `-12` 会变成什么数字？如果再删掉模式末尾的 `, rest/binary`，`decode_packet(wire)` 会返回什么？

<details>
<summary>核对推导</summary>

1. `-12` 的 16 位二进制补码是 `0xFFF4`，按默认无符号大端 `temp:16/big` 解读会瞬间变成惊人的高温 **`65524`**（$65536 - 12$）！因此凡是协议字段允许负数，匹配端必须显式声明 `signed`。
2. 删掉 `, rest/binary` 后，由于 `wire` 末尾还粘着 4 字节 `"TAIL"`，整包长度（`5 + 2 + 4 = 11`）与精确帧模式期望长度（`7`）不相等，模式直接失配并返回 `Err("malformed packet")`。

</details>
