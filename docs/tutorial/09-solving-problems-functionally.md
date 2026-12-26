# 第 09 章 · 用函数式思维解题：逆波兰计算器与希思罗最优路径

> **本章源码**：`docs/tutorial/examples/ch09_functional_algorithms.cer`  
> **对标《Erlang 趣学指南》**：第 8 章（8.1 逆波兰表示法计算器 + 8.2 希思罗机场到伦敦的最优路径）

## 1. 故事引入：学完了语法积木，真刀真枪解两道经典算法题！

学任何一门新语言，最憋屈的时刻莫过于“每条语法规则我都看懂了，可真让我从空白文件写一个稍微带点状态的算法，脑子里还是只会传统语言的全局变量加三重下标循环”。

在《Erlang 趣学指南》第 8 章（也是全书进入并发世界前的中场检阅），Fred Hébert 精心挑选了两道在函数式世界里如鱼得水的经典实战题：
1. **逆波兰表达式（RPN）求值器**：完全不需要括号和运算符优先级表，仅靠“遇到数字入栈、遇到算符弹栈合并”的单趟折叠就能算出任意算术表达式；
2. **从希思罗机场到伦敦市区的最短路径规划**：两条平行主干道 `A` 和 `B` 被若干条横向联络线 `X` 切分成一段段街区，怎么只从左到右扫一遍路网就找出全局耗时最短的行车路线？

你会惊讶地发现：这两道看似迥异的问题，在 Cel 里竟然都是同一个函数式母题——**状态折叠（Fold / State Reduction）**！

## 2. 核心机制循序推导

### 2.1 实战一：带类型安全栈保护的逆波兰（RPN）计算器

在我们习惯的中缀表达式 `(4 + 3) * 2` 里，括号决定了谁先算；而在逆波兰（后缀）表示法里，算符紧跟在它的操作数后面：`10 4 3 + 2 * -`。

我们拿一张表推演操作数栈 `stack: Vec<i64>` 随每个词元（Token）的变化：

| 读入词元 | 动作说明 | 执行后的栈内容（右端为栈顶） |
| :--- | :--- | :--- |
| `"10"` | 解析整数入栈 | `[10]` |
| `"4"` | 解析整数入栈 | `[10, 4]` |
| `"3"` | 解析整数入栈 | `[10, 4, 3]` |
| `"+"` | 弹出栈顶两项 `lhs=4, rhs=3`，压入 `4 + 3 = 7` | `[10, 7]` |
| `"2"` | 解析整数入栈 | `[10, 7, 2]` |
| `"*"` | 弹出栈顶两项 `lhs=7, rhs=2`，压入 `7 * 2 = 14` | `[10, 14]` |
| `"-"` | 弹出栈顶两项 `lhs=10, rhs=14`，压入 `10 - 14 = -4` | `[-4]` |

注意原书 Erlang 版直接对空栈做列表模式匹配 `[N2, N1 | S]`，一旦用户输入了残缺表达式 `"10 +"` 就会直接抛出运行时 `function_clause` 崩溃；而在我们的 Cel 实现 `rpn_step` 中：
1. 每次遇到 `"+"`、`"-"`、`"*"` 前先检查 `if n < 2 -> Err("stack underflow")`，明确区分左右操作数顺序（注意减法 `lhs - rhs` 是次栈顶减去栈顶，写反就会把 `10 - 14` 算成 `4`！）；
2. 全部词元扫完后，必须检查**最终栈长度恰好等于 `1`**（`if len(stack) == 1 -> Ok(stack[0]); _ -> Err("unbalanced expression") end`），否则像 `"10 4 3 +"` 这样多填了数字漏写算符的错式就会蒙混过关！

### 2.2 实战二：从希思罗机场到伦敦的双轨动态规划（`lists:foldl`）

现在看第二道题。从希思罗机场往东开往伦敦，有北线主干道 `A` 和南线主干道 `B`，每隔一段就有一条南北联络道 `X`。整张路网可以按三元组切分为一系列街区 `struct Section { a: i64, b: i64, x: i64 }`：

```text
希思罗 ──(A=50)──┬──(A=5)───┬──(A=40)──┬──(A=10)── 伦敦北口
                 │          │          │
               (X=30)     (X=20)     (X=25)      (X=0)
                 │          │          │
希思罗 ──(B=10)──┴──(B=90)──┴──(B=2)───┴──(B=8)─── 伦敦南口
```

如果暴力穷举每一个路口选直行还是拐弯，$N$ 个街区就有 $2^N$ 条路径！但用动态规划的眼光看，**只要知道抵达当前街区西口时 `A` 线的历史最优耗时 `cost_a` 和 `B` 线的历史最优耗时 `cost_b`，抵达本街区东口的新最优解只有两种可能**：

- **抵达东口 `A` 点的新最优解**：要么从西口 `A` 直接开过来（`cost_a + sec.a`，追加 `"A"`），要么从西口 `B` 开过南线再经 `X` 拐上来（`cost_b + sec.b + sec.x`，追加 `"BX"`），两者取较小者；
- **抵达东口 `B` 点的新最优解**：要么从西口 `B` 直接开过来（`cost_b + sec.b`，追加 `"B"`），要么从西口 `A` 开过北线再经 `X` 拐下去（`cost_a + sec.a + sec.x`，追加 `"AX"`），两者取较小者。

把四元组 `{cost_a, path_a, cost_b, path_b}` 作为折叠累加器喂给 `lists:foldl(road, {0, "", 0, ""}, step_fn)`，一次 $O(N)$ 线性扫描就能锁定全局最短耗时 `75` 与最佳路线 `"BXAXBB"`（`10 + 30 + 5 + 20 + 2 + 8 = 75`）！

## 3. 保持冷静（Keep It Cool）：字符串高频拼接与累加器复杂度

在上面的 4 街区教学示例里，我们在每一步折叠中直接用 `string:join([path_b, "BX"], "")` 追加路线字符串，直观易读。但如果路网有十万个节点呢？每次在循环里新建一个越来越长的字符串会产生 $O(N^2)$ 的累计内存复制！

**工程扩展法则**：当折叠步数达到万级以上时，累加器里应当只往 `Vec<atom>`（或 `Binary` 缓冲区）尾部 `push` 单步标签（均摊 $O(1)$），等整趟 `foldl` 彻底结束、选出唯一胜出路线后，在出口处一次性格式化成字符串。到第 24 章讲网络套接字向量写 `write_vectored` 时，我们会再次用到这条黄金准则。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **告别翻转列表的隐晦惯用法**：Erlang 只有单向链表，在头部插入 `[ 'x', 'b' | PathB ]` 会导致整条路线是倒着存的，最后还得别扭地 `lists:reverse` 翻回来，且把平坦输入切分成三元组还得手写递归拆表；Cel 用强类型 `Vec<Section>` 表达街区序列，字段名 `sec.a`、`sec.b`、`sec.x` 自带文档说明，再也不会搞混元组第 2 项和第 3 项谁是谁。

## 5. 完整可运行示例与 CLI 实验

`ch09_functional_algorithms.cer` 将 RPN 求值器与希思罗机场最短路径求解器封装在同一份可独立运行的源码中：

```cer
struct Section { a: i64, b: i64, x: i64 }

pop_two(stack: Vec<i64>): {Vec<i64>, i64, i64} ->
    n = len(stack),
    rhs = stack[n - 1],
    lhs = stack[n - 2],
    rest = lists:droplast(lists:droplast(stack)),
    {rest, lhs, rhs}.

rpn_step(stack: Vec<i64>, token: String): Result<Vec<i64>, String> ->
    n = len(stack),
    case token of
        "+" ->
            if n < 2 -> Err("stack underflow")
            ; _ ->
                {next, lhs, rhs} = pop_two(stack),
                vec:push(next, lhs + rhs),
                Ok(next)
            end;
        "-" ->
            if n < 2 -> Err("stack underflow")
            ; _ ->
                {next, lhs, rhs} = pop_two(stack),
                vec:push(next, lhs - rhs),
                Ok(next)
            end;
        "*" ->
            if n < 2 -> Err("stack underflow")
            ; _ ->
                {next, lhs, rhs} = pop_two(stack),
                vec:push(next, lhs * rhs),
                Ok(next)
            end;
        _ ->
            {val, rest} = string:to_integer(token)?,
            if rest != "" -> Err("bad token")
            ; _ ->
                vec:push(stack, val),
                Ok(stack)
            end
    end.

rpn(expr: String): Result<i64, String> ->
    tokens = string:lexemes(expr, [" "]),
    stack: Vec<i64> = vec:new(),
    for tok in tokens {
        stack = rpn_step(stack, tok)?
    },
    if len(stack) == 1 -> Ok(stack[0]); _ -> Err("unbalanced expression") end.

shortest_step(state: {i64, String, i64, String}, sec: Section): {i64, String, i64, String} ->
    {cost_a, path_a, cost_b, path_b} = state,
    direct_a = cost_a + sec.a,
    cross_a = cost_b + sec.b + sec.x,
    {next_ca, next_pa} = if direct_a <= cross_a ->
        {direct_a, string:join([clone(path_a), "A"], "")}
    ; _ ->
        {cross_a, string:join([clone(path_b), "BX"], "")}
    end,
    direct_b = cost_b + sec.b,
    cross_b = cost_a + sec.a + sec.x,
    {next_cb, next_pb} = if direct_b <= cross_b ->
        {direct_b, string:join([path_b, "B"], "")}
    ; _ ->
        {cross_b, string:join([path_a, "AX"], "")}
    end,
    {next_ca, next_pa, next_cb, next_pb}.

heathrow_to_london(road: Vec<Section>): {i64, String} ->
    init_state: {i64, String, i64, String} = {0, "", 0, ""},
    step_fn: Fn<{i64, String, i64, String}, Section, {i64, String, i64, String}> =
        fn(st: {i64, String, i64, String}, s: Section): {i64, String, i64, String} ->
            shortest_step(st, s)
        end,
    {ca, pa, cb, pb} = lists:foldl(road, init_state, step_fn),
    if ca < cb -> {ca, pa}; _ -> {cb, pb} end.

main(): Result<{i64, String}, String> ->
    calc = rpn("10 4 3 + 2 * -")?,
    io:println_i64(calc),
    road = [
        Section { a: 50, b: 10, x: 30 },
        Section { a: 5,  b: 90, x: 20 },
        Section { a: 40, b: 2,  x: 25 },
        Section { a: 10, b: 8,  x: 0  }
    ],
    Ok(heathrow_to_london(road)).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch09_functional_algorithms.cer --json
cel run docs/tutorial/examples/ch09_functional_algorithms.cer --no-io --json
```

实测结果：RPN 表达式 `10 - ((4 + 3) * 2)` 精确打印 `-4`，希思罗最短路径返回总耗时 `"75"` 与行驶决策串 `"BXAXBB"`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<{i64, String},String>",
    "value": { "variant": "Ok", "value": ["75", "BXAXBB"] }
  },
  "stdout": "-4\n"
}
```

## 6. 动手推演挑战：修路封道与残缺后缀式

1. 假设第一段联络线 `Section { a: 50, b: 10, x: 30 }` 因施工拥堵，横向联络耗时从 `x: 30` 暴涨到 `x: 60`。不动后三段路况，重新手算一遍最优总耗时和路线串会变成什么？
2. 把 `rpn("10 4 3 + 2 * -")` 分别改成 `"10 +"` 和 `"10 4 3 +"`，它们分别会在哪一步触发哪条 `Err`？

<details>
<summary>核对推导</summary>

1. 当第一段 `x` 涨到 `60` 时，走 `B(10) -> X(60)` 抵达第一街区北口要花 `70`，反而比直接走北线 `A(50)` 更慢！于是第一段北口最优解翻转为 `"A"`（耗时 `50`），第二段继续走 `"A"`（`50 + 5 = 55`），并在第二段联络线 `X(20)` 拐向南线（`55 + 20 = 75`，路线 `"AAX"`），再接后两段南线 `B(2)` 与 `B(8)`，最终返回总耗时 `85`、新路线 `"AAXBB"`！
2. `"10 +"` 在处理 `"+"` 时栈中仅有 1 个元素，立即由 `rpn_step` 的 `n < 2` 保护返回 `Err("stack underflow")`；而 `"10 4 3 +"` 走完循环后栈内剩余 `[10, 7]` 两项未合并，由 `rpn` 出口的 `len(stack) == 1` 守卫拦截并返回 `Err("unbalanced expression")`。

</details>
