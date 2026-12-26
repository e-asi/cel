# 第 03 章 · 函数的艺术：多子句模式匹配、卫语句与分支哲学

> **本章源码**：`docs/tutorial/examples/ch03_pattern_matching.cer`  
> **对标《Erlang 趣学指南》**：第 3 章（3.1–3.5）+ 附录 A.2–A.3  
> **吸收现役课程**：原官网第 12 课 `latency_band.cer`

## 1. 故事引入：告别缩进地狱里的“俄罗斯套娃 `if-else`”

打开任何一套陈年业务代码，你几乎都会撞见向右缩进了七八层的 `if ... else if ... else` 金字塔：先判空，再拆字段，接着校验标签是否等于预期名称，再判断数值是否落在合法区间。读到第五层时，没人记得第一层排除掉了什么条件。

Erlang 给函数式工业界留下的最美遗产之一，就是**把条件分派直接抬升到函数签名上**——不是“进入函数后再写十行代码去审问参数长什么样”，而是“直接画出每种输入长什么样，谁对上号谁接单”。

## 2. 核心机制循序推导

### 2.1 多子句函数头与附录 A 的标点三字口诀

先看监控面板给网络探针延迟（毫秒）分档的 `latency/1` 函数：

```cer
latency(0: i64): String -> "no sample";
latency(ms: i64): String when ms < 0 -> "invalid";
latency(ms: i64): String when ms < 100 -> "fast";
latency(_: i64): String -> "slow".
```

四个子句自上而下依次尝试匹配：
1. 字面量 `0` 最先拦截“尚未采样”；
2. `when ms < 0` 卫语句（Guard）筛出异常负值；
3. `when ms < 100` 接住低于 100 毫秒的快速响应（注意此时已隐含 `ms > 0`，因为 `0` 和负数已被前两个子句截获！）；
4. 通配符 `_` 兜底接住所有 `>= 100` 的慢响应。

很多初学者在写多子句或 `case` 分支时容易搞混逗号、分号与句点。《Erlang 趣学指南》附录 A 给出了最经典的**英文连词记忆口诀**：

- **`,`（逗号）读作 AND（而且/紧接着）**：同一个分支内部按顺序依次执行的步骤；
- **`;`（分号）读作 OR（否则试试下一条）**：并列的函数子句、卫模式分支或 `case` 分支之间的分隔符；
- **`.`（句点）读作 DONE（整个定义到此结束）**：只在最后一个子句末尾敲下句点。

只要在心里默念“步步相连用逗号，并列分支用分号，定义收尾敲句点”，标点错误当场归零。

### 2.2 钉住操作符 `^var`：是提取新变量，还是核对旧变量？

假设我们收到一条带协议标签的二元组消息 `packet: {atom, i64}`，想验证它的第一个元素**必须等于调用方传入的 `expected_tag`**，第二个元素则绑定到新变量 `ms`。

如果你直接写 `{expected_tag, ms}`，在现代静态语言里很容易引发“不小心遮蔽（Shadow）了外部同名变量，导致任何乱七八糟的标签都匹配成功”的灾难性静默 bug！为此，Cel 引入了显式的 **Pin（钉住）模式 `^expected_tag`**：

```cer
verify_tagged(expected_tag: atom, packet: {atom, i64}): String ->
    case packet of
        {^expected_tag, ms} -> latency(ms);
        {_, _} -> "foreign tag"
    end.
```

`^expected_tag` 向编译器和代码审阅者发出毫不含糊的声明：**不要创建新绑定，直接拿外部已经绑定的 `expected_tag` 做相等性比对！** 到了第二卷我们用唯一请求引用 `{^req_ref, reply}` 从进程邮箱里精准捞取并发回复时，这个小尖角 `^` 将成为你最忠实的防串包卫士。

### 2.3 为什么 `if` 在这里叫“卫模式”？显式完备分支的工程智慧

在 Cel 中，多分支 `if ... end` 同样是一个**必须产出确定类型值的表达式**：

```cer
temperature_advice(celsius: i64): String ->
    if
        celsius < 0 -> "freezing";
        celsius <= 26 -> "comfortable";
        _ -> "overheating"
    end.
```

计算机科学先驱 Richard O'Keefe 曾反复告诫工程师：在需要产出一个值的地方，漏写 `else` / `_` 兜底分支是无数线上隐蔽故障的温床。在 Cel 中：
- 如果 `if` 用作产值表达式（例如作为函数返回值或赋给变量），**编译器强制要求分支完备（通常以 `_ -> ...` 收尾）**，绝不允许出现“万一所有条件都不满足时返回未定义垃圾值”的漏洞；
- 只有在确实不需要返回值的语句上下文（例如循环体内满足条件才 `vec:push`），单分支 `if cond -> action end` 才合法。

## 3. 保持冷静（Keep It Cool）：卫语句为什么禁止调用任意自定义函数？

你可能会问：“既然 `when ms < 100` 这么好用，为什么不让我写 `when query_database(ms) == true`？”

原因非常纯粹：**模式匹配与卫语句必须是无副作用、确定能在常数步内终止的纯判定**。想象一下，到了并发章节，进程需要在邮箱里扫描匹配消息；如果每试探一个未命中的卫语句都会顺手改一下数据库、发两条网络请求或者陷入死循环，整个消息选择机制就会彻底崩溃。因此，卫语句只接受算术、比较、布尔短路与编译器认证的内建纯类型/长度检查；任何复杂计算或带副作用的逻辑，都应当先算出结果，再送入 `case expr of ... end` 解构。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **告别 `if` 漏配时的运行时 `if_clause` 崩溃**：Erlang 的 `if` 一旦所有守卫为 `false`，会在线上直接炸出 `error:if_clause`（因此老 Erlang 程序员不得不写丑陋的 `true -> ...` 兜底）；Cel 用更直观的 `_ -> ...` 作为兜底分支，并在**编译期**对 `case` 和产值 `if` 执行穷尽性检查（Exhaustiveness Check），漏掉任何一种情况连编译都过不了。
- **告别隐式重复绑定遮蔽困惑**：Erlang 靠“变量首次出现是绑定、二次出现自动变相等比较”的隐式规则运作，重构代码在上方多加一行同名变量就会悄无声息地改变下方匹配语义；Cel 用显式 `^var` 彻底消除了这一重构陷阱。

## 5. 完整可运行示例与 CLI 实验

`ch03_pattern_matching.cer` 串联了多子句函数头、`when` 卫语句、`^expected_tag` 钉住元组匹配以及多分支 `if` 表达式：

```cer
latency(0: i64): String -> "no sample";
latency(ms: i64): String when ms < 0 -> "invalid";
latency(ms: i64): String when ms < 100 -> "fast";
latency(_: i64): String -> "slow".

verify_tagged(expected_tag: atom, packet: {atom, i64}): String ->
    case packet of
        {^expected_tag, ms} -> latency(ms);
        {_, _} -> "foreign tag"
    end.

temperature_advice(celsius: i64): String ->
    if
        celsius < 0 -> "freezing";
        celsius <= 26 -> "comfortable";
        _ -> "overheating"
    end.

main(): String ->
    io:println(latency(0)),
    io:println(verify_tagged('probe', {'probe', 99})),
    io:println(temperature_advice(22)),
    latency(100).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch03_pattern_matching.cer --json
cel run docs/tutorial/examples/ch03_pattern_matching.cer --no-io --json
```

实测输出如下：前三行依次打印 `"no sample"`、`"fast"`、`"comfortable"`，最后 `latency(100)` 因不满足 `< 100` 落入通配子句返回 `"slow"`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "String", "value": "slow" },
  "stdout": "no sample\nfast\ncomfortable\n"
}
```

## 6. 动手推演挑战：子句顺序颠倒与边界闭合

先不动手运行，推演以下两项改动的结果：

1. 把 `latency` 第三个子句的 `when ms < 100` 放宽为 `when ms <= 100`，并将 `verify_tagged('probe', {'probe', 99})` 改为传入 `{'metric', 99}`；
2. 如果粗心把最后一个兜底子句 `latency(_: i64)` 移到第一个子句 `latency(0: i64)` 之前，编译器会放行还是直接报错？

<details>
<summary>核对推导</summary>

1. 放宽为 `ms <= 100` 后，末尾的 `latency(100)` 被第三子句命中，返回值从 `"slow"` 变为 `"fast"`；而 `{'metric', 99}` 因首元素不等于钉住的 `'probe'`，直接走兜底分支打印 `"foreign tag"`。
2. 若把无条件兜底子句 `latency(_: i64)` 移到前面，Cel 编译器不会像某些脚本语言那样静默吞掉死代码，而是会在解析检查阶段直接报错 `unreachable clause after unconditional catch-all`，当场帮你揪出被永久遮蔽的分支。

</details>
