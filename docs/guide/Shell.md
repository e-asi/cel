# Shell 语法与命令

在交互式终端直接运行无参数 `cel`（Windows 下双击或运行 `cel.exe`）或执行 `cel shell` 即可进入交互会话，首屏打印 Erlang/OTP `erl` 风格的双行版本与运行时能力横幅（`Cel <vsn> [cel-vm] [64-bit] [<target>] [smp:<workers>:<cpus>] [jit:cranelift]` 与 `Cshell V<vsn>`）。Shell 使用 [.cer 语言语法](../language/语言参考.md)，在会话中保留变量、函数、类型、宏和已加载的模块。

- [提示符与提交](#提示符与提交)
- [变量、表达式和定义](#变量表达式和定义)
- [字符串](#字符串)
- [类型别名](#类型别名)
- [固有方法](#固有方法)
- [接收本地 Actor 回复](#接收本地-actor-回复)
- [宏](#宏)
- [会话命令](#会话命令)
- [加载和重载模块](#加载和重载模块)
- [节点与 cookie](#节点与-cookie)
- [脚本、检查与限制](#脚本检查与限制)
- [语言语义契约与求值规则](../language/语义契约.md)

## 提示符与提交

交互式终端从 `1>` 开始，命名会话显示为 `(shell@localhost)1>`。提交后序号递增。下文用 `...` 标记同一次输入的续行。

```text
1> flag = true.
2> if
...     flag -> 42;
...     _ -> 0
... end.
42
3> value: Option<i64> = Some(21).
4> case value of Some(n) -> n * 2; None -> 0 end.
42
```

输入句末 `.` 后按回车提交。一个输入行可以包含多条请求，例如 `x = 40. x + 2.`。每条请求单独求值，出错后仍会处理下一条。小数、范围、字段、模块路径、字符串和注释中的点沿用 Cel 的词法规则。

在句末之前按回车可换行。用 ↑ 和 ↓ 在草稿的各行之间移动，← 和 → 调整列。新提示符下按 ↑ 可调回上一条完整输入，改好后重新提交。Ctrl+C 丢弃当前草稿。

编辑时按 Ctrl+G 可打开作业控制菜单。输入 `c` 返回草稿，`i` 丢弃草稿，`q` 退出 Shell。在 Unix 终端执行前台请求时，也可按 Ctrl+G 或 Ctrl+C 打开菜单，用 `j` 查看作业或用 `i` 中断执行。

按 Tab 可以补全名字。只有一个匹配时会补齐，有多个匹配时会显示候选。例如输入 `ets:new_` 后按 Tab 可查看建表函数。也可以补全自己定义的函数、已绑定的变量。在 `load("ma` 后按 Tab 查看 `math`、`maps` 等模块名。

逗号可把多个表达式连成一次提交。要把多条声明作为一组提交，可以在首行输入 `begin`，在末行输入 `end.`。根层赋值创建或更新的绑定在成功后可供以后使用。

```text
1> count = 20,
... count += 1,
... count * 2.
42
2> count.
21
```

在待提交的代码续行时，单独输入 `abort()` 可以丢弃该组。输入文件在续行途中结束会报未完成提交。使用管道或 JSON 输出时，输入输出中不带终端提示符。

## 变量、表达式和定义

| 输入 | 行为 |
| --- | --- |
| `n = 21.`、`n: i64 = 21.` | 首次为后续提交建立绑定，已有 `n` 时按原类型更新 |
| `const LIMIT: u8 = 42;` | 保存编译期常量，作为独立声明提交 |
| `{n, ok} = {42, true}.` | 解构元组并保存成员绑定 |
| `Some({n, ok}) = Some({42, true}).` | 匹配变体与元组，成功后保存新名字并更新已有名字 |
| `tag: atom = 'ready'.` | 保存类型为 `atom` 的原子 |
| `n += 1.` | 更新现有绑定 |
| `n %= 5.`、`p.x %= 5.`、`xs[0] %= 5.` | 计算余数并写回现有变量、字段或下标 |
| `Some(42) ?? fallback().`、`None ?? 42.` | 都得到 `42`，只有左侧为 `None` 才求值右侧 |
| `n * 2.` | 显示尾部表达式的结果 |
| `0b1010 band 0b0110.` | 显示 `2`。也可以使用 `bor`、`bxor`、`bsl`、`bsr` |
| `mask: u8 = 0, bnot mask.` | 显示 `255`，结果仍是 `u8` |
| `not false andalso (true orelse false).` | 显示 `true` |
| `if … -> …; _ -> … end.`、`case … of … end.` | 执行所选分支并显示值，可用 `=` 保存 |
| `add(n: i64): i64 -> n + 1.` | 保存可在以后调用的函数 |
| `struct`、`enum`、`trait`、`impl`、`actor` | 单独提交声明，成功后在会话中使用 |

```text
1> add(n: i64): i64 ->
... n + 1.
2> add(41).
42
3> 41 |>
... add().
42
```

定义与表达式分开提交。普通函数体可以使用 `return`，直接输入的表达式片段以尾值作为结果。当前会话的作用域、绑定和类型可用 `bindings()`、`definitions()` 查看。

具名函数省略返回类型等同于写 `: void`。匿名函数 `fn (x) -> x * 2 end` 可用 `Fn<i64, i64>` 等上下文推断类型。无返回值的提交在 `shell --check` 中显示 `checked: void`。执行时的 JSON 报告包含 `"resultType":"void"` 和 `"result":{"type":"void","value":null}`。

```text
1> const ANSWER: u8 = 40 + 2;
2> {n, ready} = {ANSWER, true}.
3> {n, ready}.
{42, true}
```

`bindings()` 显示 `n: u8` 和 `ready: bool`，`definitions()` 列出 `const ANSWER`。常量不能重新赋值或再次声明，`reset()` 会清空它。JSON 模式用按顺序排列的数组表示元组，类型仍显示为 `{u8, bool}`。

```text
1> ready = 42.
2> {tag, value} = {'ready', ready}.
3> {tag, value}.
{'ready', 42}
4> case tag of 'ready' -> value; _ -> 0 end.
42
```

Shell 会用单引号显示原子。JSON 模式用 `{"atom":"ready"}` 表示原子，放进元组时也用同样的格式。[原子语法与 Actor 示例](../language/语言参考.md#atom)

```text
1> 3.14.
3.14
2> x: f32 = 1.25.
3> {x * 2.0, x < 2.0}.
{2.5, true}
```

`bindings()` 将 `x` 显示为 `f32`。JSON 对有限浮点数使用 JSON 数字，非有限结果用字符串 `"inf"`、`"-inf"` 或 `"NaN"` 表示，类型仍显示为 `f32` 或 `f64`。[浮点字面量与运算](../language/语言参考.md#浮点数)

```text
1> c'λ'.
c'λ'
2> value: u128 = 18446744073709551616.
3> value * 2.
36893488147419103232
4> map_get(#{'ready' => 42}, 'ready').
{"variant":"Some","value":"42"}
```

JSON 用字符串记录 `i128`、`u128` 的十进制值，字符用单标量字符串表示。原子键仍按 `{"atom":"ready"}` 编码。[整数位宽](../language/语言参考.md#整数位宽) · [字符](../language/语言参考.md#字符)

随包标准库可以直接用 `load("decimal")` 加载，然后输入 `decimal:parse("0.10")`。集合模块也可以用 `load("queue")` 加载。源码中的 `import queue;` 在单文件 `run` 和多文件 `run-project` 中解析到同一随包模块。[模块与 API](../../stdlib/README.md)

数组、Vec、Slice 和 List 用同样的方括号模式。以下会话先从数组取出首元素和 Slice 尾部，再用 `case` 匹配 Vec。

```text
1> xs: [i64; 2] = [20, 22].
2> [head | rest] = xs.
3> [last] = rest.
4> case vec_from(xs) of [] -> 0; [a, b] -> a + b; [a | _] -> a end.
42
5> {head, last}.
{20, 22}
```

数组和 Slice 的尾部为 `Slice<T>`，Vec 和 List 的尾部保留各自类型。用 `clone(vector)` 或 `clone(list)` 匹配以保留会话中的拥有型绑定。[方括号序列模式](../language/语言参考.md#方括号序列模式)

Shell 的 `case` 也可以写 `when`。下面首个模式匹配成功，但守卫为 `false`，于是第二个分支返回 `42`。

```cer
case [-1, 42] of
    [head | rest] when head > 0 -> head;
    [head | rest] when head < 0 andalso len(rest) == 1 -> rest[0];
    _ -> 0
end.
```

[when 守卫](../language/语言参考.md#when-守卫)

用 `load("list")` 加载链表模块。每条赋值各提交一次，最后一个 `case` 结果为 `1`。

```cer
empty: List<i64> = [].
tail: List<i64> = [2, 3].
items = [1 | clone(tail)].

case clone(items) of
    [] -> 0;
    [head | _] -> head
end.
```

直接输入 `[1, 2, 3]` 会得到数组，`List<T>` 注解可选择链表。多行 `case` 输入到 `end.` 时执行。`clone` 保留会话中的拥有型绑定。[链表字面量与模式](../language/语言参考.md#链表字面量与模式)

Shell 文本输出用方括号显示链表。空链表显示为 `[]`，非空链表显示为 `[1, 2, 3]`，嵌套链表逐层显示。

```text
1> nested: List<List<i64>> = [[1, 2], [], [3]].
2> nested.
[[1, 2], [], [3]]
```

`[a, b]` 在 `case` 中匹配恰好两个元素，`[a, b | tail]` 匹配至少两个元素并绑定剩余链表。加载 `list` 后可直接输入以下表达式，结果为 `{1, 2, [3, 4]}`。

```cer
case [1, 2, 3, 4] of
    [a, b] -> {a, b, [0 | []]};
    [a, b | tail] -> {a, b, tail};
    _ -> {0, 0, [0 | []]}
end.
```

元素也可以按具体值匹配。下面首分支的首元素不匹配，第二分支返回尾部 `['ready']`。

```cer
case ['waiting', 'ready'] of
    ['ready' | tail] -> tail;
    ['waiting' | tail] -> tail;
    _ -> ['missing']
end.
```

嵌套模式按每层的长度和元素值匹配。以下输入在第二个分支命中并显示 `42`。

```cer
case [[2, 42], [5]] of
    [[1, b] | _] -> b;
    [[2, b] | _] -> b;
    _ -> 0
end.
```

`|` 后面也可以写 `[]`、固定长度模式或带 `|` 的链表模式。下面第一个分支要求尾部恰好有两个元素，第二个分支绑定第二个元素之后的余下链表，Shell 显示 `[3, 4]`。

```cer
case [1, 2, 3, 4] of
    [_ | [_, _]] -> [];
    [_ | [_ | rest]] -> rest;
    _ -> []
end.
```

链表、元组、struct 和 Map 可以在一个 `case` 中组合。重复名称要求值相等，`_` 每次独立匹配。下面两个 `case` 都显示 `42`。

```cer
case [[20, 3], [22, 3]] of
    [[a | rest], [b | rest]] -> a + b;
    _ -> 0
end.

struct Reading { value: i64, source: atom }.
case {Reading {value: 42, source: 'sensor'}, #{'sample' => 42}} of
    {Reading {value: n}, #{'missing' := n}} -> 0;
    {Reading {value: n}, #{'sample' := n}} -> n;
    _ -> 0
end.
```

使用链表前先执行 `load("list")`。[组合模式与重复绑定](../language/语言参考.md#组合模式与重复绑定)

变体的载荷可以继续匹配，`=` 与 `case` 使用相同的模式语法。这个会话先解构一个 `Option`，然后更新已有的 `n` 并绑定新的 `m`。

```text
1> case Some({20, 22}) of Some({a, b}) -> a + b; None -> 0 end.
42
2> Some({n, _}) = Some({20, 22}).
3> Some({n, m}) = Some({42, 0}).
4> {n, m}.
{42, 0}
```

模式赋值失败时报运行时错误，Shell 保留提交之前的绑定和值。[模式绑定与赋值](../language/语言参考.md#模式绑定与赋值)

```text
1> case "你好" of "你好" -> 42; _ -> 0 end.
42
2> c'λ' = c'λ'.
3> <<head, rest/binary>> = <<42, 0, 255>>.
4> {head, rest[1], len(rest)}.
{42, 255, 2}
```

`<<head, rest/binary>>` 将第一个字节保存为 `u64`，将余下的字节保存为 Binary。也可以在 `case` 中解构 Binary，并先用字节字面量检查前缀。[字符串、字符和 Binary 模式](../language/语言参考.md#字符串字符和-binary-模式)

变量、类型和函数值可跨提交保存。向会移动实参的参数传值后还想保留原绑定时，用 `clone(value)`。调用定时器与可挂起的函数时，Shell 等该次提交完成，再接收下一次。提交失败后，下一条请求仍使用上一次成功提交的绑定和定义。已经执行的 Actor 消息和共享表写入按各自的运行时语义生效。

## 字符串

Shell 与 `.cer` 共用字符串语法。`"\x41\u{1F600}"` 得到 `A😀`，`r"C:\new\tmp"` 保留反斜杠。三引号字符串跨行时，在闭合引号后写句点即可提交，期间的空行、缩进和 `abort()`、`quit()` 等文本都属于字符串内容。

```text
1> message = """first line
...   second line""".
2> str_eq(message, "first line\n  second line").
true
```

转义范围和多行换行规则见 [字符串字面量](../language/语言参考.md#字符串字面量)。

## 类型别名

类型别名声明以 `;` 结束，再输入 Shell 的句点提交。后续提交可以在类型标注里引用它。泛型别名使用时给出类型实参。

```text
1> type Id = u64;.
2> type Items<T> = Vec<T>;.
3> ids: Items<Id> = vec_new().
4> vec_push(ids, 42).
5> ids[0].
42
```

`definitions()` 可查看已保存的别名。常量标注可以引用先前在 Shell 中声明的别名。[语言参考](../language/语言参考.md#类型别名)

## 固有方法

先提交类型声明，再提交 `impl`。方法可在之后的提交中调用，也可以另起一个 `impl` 块给同一个类型添加方法。在之后的提交中重新定义同名方法，会替换该方法。

```text
1> struct Point { x: u64 }.
2> impl Point { get(self): u64 -> self.x. }.
3> point = Point { x: 42 }.
4> point.get().
42
```

接收者、泛型和所有权沿用 `.cer` 的[固有方法规则](../language/语言参考.md#固有方法)。

使用 `load()` 加载项目时，也可以调用以类型别名为目标定义的固有方法。以 [验证项目](../../tests/integration/projects/inherent-alias/audit/main.cer) 为例，用 `cel shell --module-root tests/integration/projects/inherent-alias` 启动，依次输入 `load("audit.main")` 和 `audit.main.main()`。

## 接收本地 Actor 回复

启动 `cel shell`，直接输入多行 `actor` 声明。输入结束的 `}.` 后，分别提交 `spawn`、`request` 和 `receive`。

```cer
actor Worker {
    Reply(value: i64): Option<i64> -> Some(value).
}.
worker = spawn(Worker).
reference = request(worker, Worker::Reply(42)).
receive reference of
    Some(n) when n < 0 -> 0;
    Some(n) when n > 0 -> n;
    _ -> -1;
    Err(reason) -> -2
after 1000 -> -3 end.
```

最后一条提交显示 `42`。用 `definitions()` 查看会话中的 `actor Worker`。也可以从仓库根目录启动 `cel shell --module-root examples/receive-ref`，用 `load("guards")` 加载文件中的 Actor。Shell 保留 Actor 实例及其状态、`ActorRef` 和请求 `Ref`。直接保存来自 `request` 的 Ref，或从它复制出别名后，Shell 仍能推导 `receive` 的回复类型。来源无法推导时，用 `receive reference, Worker::Reply of … after … end` 指定类型。`after 0` 可以先检查邮箱，超时后可以在后续提交用原 Ref 接收迟到回复。

### 等待最先完成的任务

分别提交函数定义后，可以直接输入 `select`。Shell 显示先完成的分支的结果，并取消其余分支。各分支须返回相同类型。

```text
1> ready(): u64 -> 42.
2> later(): u64 -> std::time::sleep_ms(1000), 0.
3> select(ready(), later()).
42
```

等待已经发出的请求时，用 `select(clone(refs), 1000)` 取得就绪的下标，再用对应的 Ref 接收。这个写法会保留原来的 `refs` 绑定。

### 更新运行中的 Actor

重新提交兼容的同名 `actor` 声明后，现有实例从下一次 Handler 执行开始使用新代码。原 `ActorRef`、当前状态、邮箱和请求 `Ref` 继续有效。已开始的 Handler 用原代码执行完毕，排队中尚未开始的消息按原顺序交给新代码。状态初始值的改动用于之后 `spawn` 的实例。

只更新代码时，状态字段的名称、编号和类型保持一致。`reload()` 更新模块中的 Actor 时也使用同样的规则。

### 迁移 Actor 状态

状态布局变更时，在同名声明上提高版本，例如 `actor Counter version 2`。初始版本默认为 `1`。新增字段可以使用声明中的默认值。已有同名同类型字段可以保留当前值，字段和 Handler 的内部编号由编译器根据已加载的契约维护。字段改名、改类型或删除时，由新版 Actor 的 `code_change(旧版本号, old)` 显式转换。

例如，`Counter` 版本 `1` 有字段 `total: i64 = 0` 和 Handler `Read(): i64`。下例把 `total` 改名为 `balance` 并改为 `Option<i64>`，同时新增 `bonus`。

```cer
actor Counter version 2 {
    state {
        balance: Option<i64> = None(),
        bonus: i64 = 2
    }
    Read(): i64 ->
        case state.balance of Some(n) -> n + state.bonus; None -> state.bonus end.
    code_change(1, old) ->
        if
            old.total < 0 -> Err("negative total");
            _ -> Ok(State { balance: Some(old.total), bonus: 2 })
        end.
}.
```

`old` 是当前实例的只读旧状态。回调返回 `Result<State, String>`，其中 `State` 是新版的完整状态，`Err` 说明拒绝原因。按实际旧版本选用对应回调，迁移代码同步执行纯计算。新增字段且其余字段兼容时，可以省略回调。也可以把声明保存在 `.cer` 模块里，通过 `load()` 和 `reload()` 更新运行中的实例。

布局迁移在 Handler 边界进行。提交会等待受影响实例当前执行或挂起的 Handler 完成。每个实例到达边界后暂停处理下一条消息，当前 Handler 等待的异步操作和其他 Actor 可以继续运行。所有实例的候选状态通过校验后，定义、代码和状态一起切换，再按原顺序处理排队消息。原 `ActorRef`、邮箱和待收回复继续有效。

等待和迁移共用 Shell 的单次提交期限，由 `--timeout-ms` 设置，默认 30 秒。达到期限或任何实例迁移失败时，整次更新撤回，已暂停的实例恢复原代码继续处理邮箱。已完成的 Handler 结果照常保留。

用 `stop(worker, Worker)` 停止 Actor，用 `cancel_request(reference)` 取消请求。`drop("worker")` 只移除变量绑定。`reset()` 和退出会清理 Actor 定义、实例和回复邮箱。 [回复模式与守卫](../language/语言参考.md#回复模式与守卫) · [示例模块](../../examples/receive-ref/guards.cer)

## 宏

```text
1> -define(a, 10).
2> -define(a(value), {value}).
3> -define(show(value), {??value, value}).
4> {?a, ?a(42), ?show(20 + 22)}.
{10, {42}, {"20 + 22", 42}}
5> {?LINE, ?MODULE, ?FILE}.
{1, 'shell', "<shell>"}
```

宏声明以句点结束，提交成功后可在后续提交中使用。`definitions()` 将上述定义列为 `macro a`、`macro a/1` 和 `macro show/1`，`reset()` 清空它们。载入模块里的宏由该模块编译时使用。

`?LINE` 是当前提交内的源码行号。Shell 中定义具名函数时，`?FUNC_NAME` 和 `?FUNC_ARITY` 取该函数的名称和参数个数。[宏与系统宏规则](../language/语言参考.md#宏)

### 条件编译

Shell 在顶层接受整块 `-ifdef(NAME).` 或 `-ifndef(NAME).`，可用 `-else.` 提供另一支。输入对应的 `-endif.` 后，Shell 提交整块，期间可用 `abort()` 丢弃。

```text
1> -define(DEBUG, true).
2> -ifdef(DEBUG).
... -define(MODE, 'debug').
... -else.
... -define(MODE, 'release').
... -endif.
3> ?MODE.
'debug'
```

条件使用当前会话中的宏和本次提交内此前生效的宏。选中分支可提交声明或表达式，按普通 Shell 规则处理。提交失败时保留原先的会话状态。[.cer 条件编译规则](../language/语言参考.md#条件编译)

## 会话命令

命令以独立调用为一条提交，通常用点结束。`load`、`drop`、`setcookie` 的参数使用字符串字面量。会话中有同名定义时，可用 `user_default::help().` 访问会话命令。

| 命令 | 用途 |
| --- | --- |
| `help()` | 查看会话操作 |
| `bindings()` | 查看会话中的绑定名及类型 |
| `definitions()` | 查看已保存的函数、类型和其他声明 |
| `drop("name")` | 删除一个已保存的绑定 |
| `reset()` | 清空绑定、定义、模块快照、本地 Actor、回复邮箱和会话资源 |
| `load("app.math")` | 从模块根载入指定模块，并检查依赖 |
| `modules()` | 查看显式加载的模块及全部已加载依赖 |
| `reload()` | 重新读取并检查已加载模块和依赖，检查成功后整体替换 |
| `abort()` | 丢弃尚未提交的多行输入 |
| `quit()` | 关闭会话 |
| `node()` | 显示本地节点名 |
| `nodes()` | 返回实际连接的可见节点列表 |
| `setcookie("…")` | 为命名会话设置节点握手共享密钥 |
| `:eval EXPR` | 通过驻留代码服务求值片段。 |
| `:exports MODULE` | 查询动态模块导出。 |
| `:purge MODULE` | 请求软清除可释放的旧代码。 |

兼容形式有 `:help`、`:bindings`、`:definitions`、`:modules`、`:reset`、`:quit`、`:reload`、`:load MODULE`、`:drop NAME`、`:abort`，以及由 `:begin` / `:end` 分隔的交互块。命令识别见[会话入口](../../src/cel-eval/src/shell_cli.rs)。

## 加载和重载模块

从仓库根目录启动下列会话，`app.math` 对应 `examples/shell/modules/app/math.cer`。

```powershell
cel shell --module-root examples/shell/modules
```

```text
load("app.math").
app.math.twice(21).
modules().
reload().
quit().
```

模块根默认是当前目录。`load` 根据模块声明和依赖关系加载快照，`reload()` 只有在重新检查通过后才替换快照。可用 `modules()` 确认直接加载项和间接依赖。模块中改变类型时，仍在使用旧类型的绑定可能阻止重载，可先用 `drop("name")` 清理相应绑定。模块调用也可写进会话函数。[完整模块会话](../../examples/shell/README.md)

## 节点与 cookie

```powershell
cel shell --node shell@localhost
```

匿名会话的 `node()` 返回 `"nonode@nohost"`。命名会话的 `node()` 返回设置的名称，即使暂时还没有连接。`nodes()` 返回已连接的可见对端，空列表表示没有可见连接。发现服务的登记信息使用 `cel node names IP:PORT` 查询。

连接由 `cel-noded` 提供端口发现。启动发现服务后，可在命名会话上用 `--connect PEER` 或 `--accept PEER` 指定对端，用 `--discovery IP:PORT` 选择发现服务。启动时可以用 `--cookie-env VAR` 读取共享密钥。进入命名会话后也可以用 `setcookie("…")` 设置 16 至 512 个 UTF-8 字节的密钥，作为启动节点或后续握手的凭据。

## 脚本、检查与限制

```powershell
Get-Content -Raw examples/shell/session.txt | cel shell
Get-Content -Raw examples/shell/session.txt | cel shell --json
Get-Content -Raw examples/shell/session.txt | cel shell --check --json
```

- 普通模式输出结果和诊断。`--json` 使用逐行 JSON，包含会话事件及带请求 ID 的提交响应。一次执行的 `print` 输出在响应的 `stdout` 中。
- `--check` 执行语法、类型和编译检查，维护后续检查所需的符号状态。其检查结果无法验证运行时效果。
- `--timeout-ms N` 指定单次提交的期限，默认 30 秒。输入行、当前多行提交及累计会话源码按实际的源码预算检查。入口共用的源码字节上限见[词法器](../../src/celc-lexer/src/lib.rs)。
- 文件与网络 I/O 默认启用，可用 `--io-root DIR` 限定文件根目录，或用 `--no-io` 关闭 I/O。两种模式都可以用 `load("fs").`、`load("tcp").` 加载模块并使用其中的类型，例如 `tcp::Packet::Line`。查询分布式节点需要节点运行环境。

[会话脚本和嵌入示例](../../examples/shell/README.md)
