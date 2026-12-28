# 第 07 章 · 与错误共舞：`Result`、`?`、`try / catch / after`、`defer` 与故障边界

> **本章源码**：`docs/tutorial/examples/ch07_errors_and_defer.cer`  
> **对标《Erlang 趣学指南》**：第 7 章（7.1–7.4 错误与异常：`error` / `exit` / `throw` 与四段式 `try ... of ... catch ... after ... end`）  
> **吸收现役课程**：原第 06 课 `task_outcome.cer` + 原官网第 16 课 `parse_quantity.cer`  
> **主线演进**：为定时任务引入带退避等待的失败重试判定器（`Complete` / `Retry(50)` / `Failed`），并拉通演练 `Result` + `?`、Erlang 四段式 `try ... of ... catch ... after ... end`、`exception` 模块与 `defer` 统一逆序清理。

## 1. 故事引入：巨蟒剧团的黑武士与三轨容错分工

《Erlang 趣学指南》第 7 章用《巨蟒与圣杯》里那位被砍掉胳膊还嘴硬喊着“只是擦破点皮（'Tis but a scratch!）”的黑武士，讲透了可靠系统设计最核心的哲学分野：**并不是所有“不顺利”都叫同一种错误。**

在生产系统里，不同性质的异常情况应当走各自最擅长的轨道，混为一谈必然写出既慢又脆弱的代码：

1. **第一轨：可预期的业务与输入分支（`Result<T, E>` / `Option<T>` + `?`）**  
   用户填了 `"3kg"` 而不是正整数、快照版本号不匹配、下游接口偶发第一次超时需要 50 毫秒后重试一次。这些根本不是程序 bug，而是业务逻辑的正当组成部分！用显式返回类型搭配 `?` 后缀传播，调用方一眼就能从签名看清契约，且全程零栈回溯开销。
2. **第二轨：进程内局部故障隔离、非局部跳出与抗崩溃资源收尾（`try / catch / after`、`exception` 与 `defer`）**  
   深层递归解析命中剪枝条件想调用 `exception:throw('negative_slots')` 一步跳回外层、常驻游戏玩家进程需要隔离某一条畸形指令引发的除零 `'error':'badarith'` 或下标越界 `'error':'bounds'`，或者打开共享表/锁之后无论正常返回、`?` 早退还是中途崩掉都必须 100% 释放句柄——这时就轮到 **100% 对齐 Erlang 语义的四段式 `try ... of ... catch ... after ... end` 与同源折叠的 `defer`** 登场了。
3. **第三轨：跨进程崩溃隔离与外部终极处决（`link` / `monitor` / `supervisor` + `'kill'`）**  
   当某个工作进程的内部不变量已经彻底损坏、或者陷入死循环失控时，逞强在原地用空 `catch _ ->` 糊弄过去只会带着脏状态继续污染全局——正确做法是让它干净退出（或由第 15、20 章的监督者发 `process:exit(pid, 'kill')` 微秒级处决），换一个全新初始状态的替补进程上场。

## 2. 核心机制循序推导

### 2.1 第一轨：`Result<T, E>` 与 `?` 传播算子（零栈展开成本）

任何可能因业务或输入原因失败的函数，都在返回类型上诚实地写明 `Result<OkType, ErrType>`：

```cer
quantity(text: String): Result<i64, String> ->
    {amount, rest} = string:to_integer(text)?,
    if
        rest != "" -> Err("unexpected suffix");
        amount <= 0 -> Err("quantity must be positive");
        _ -> Ok(amount)
    end.
```

注意第一行末尾的问号 `?`：
- 当 `string:to_integer(text)` 返回 `Ok({3, ""})` 时，`?` 自动拆出内部二元组赋给 `{amount, rest}`，代码继续向下走；
- 当输入为 `"x"` 导致返回 `Err("missing decimal digits")` 时，`?` **立刻将这个 `Err` 原封不动作为当前函数的返回值提前退回给上层调用者**！

没有隐藏的控制流，每一处可能提前退出的点都在代码里由 `?` 清晰标出。当你需要同时串接 `Option<T>` 与 `Result<T, E>` 多步短路校验时，还可以使用下一章展开的 `maybe Some(v) ?= step1(), Ok(r) ?= step2(v), r else ... end` 管道统一归拢失败分支。

### 2.2 `defer`：无论正常返回、提前 `return`、`?` 还是局部异常都绝不漏掉的清理卫士

打开一张 ETS 表、持有一把锁或启动一个临时辅助进程后，最怕的就是函数中间有四五个 `?` 提前返回分支，或者某一步意外触发除零/越界——只要在某一条路径上忘了写关闭代码，外部共享资源就永久泄漏了。

Cel 提供了三种写法的词法收尾语句（`defer expr`、`defer { stmt1, stmt2 }`、`defer begin stmt1, stmt2 end`），在编译期从右向左唯一折叠为嵌套 `try ... after ... end`：

```cer
order_cost_with_audit(audit: u64, text: String, unit_price: i64): Result<i64, String> ->
    defer { _ = std::atomic::store_u64(audit, 1) },
    defer { _ = std::atomic::store_u64(audit, 2) },
    amount = quantity(text)?,
    Ok(amount * unit_price).
```

`defer` 的三条铁律经过编译器与标准库契约测试（`defer_contract_test.cer` 与 `try_catch_after_test.cer`）双重锁定：
1. **严格后进先出（LIFO 栈序）**：上面先注册写 `1`、后注册写 `2`；当函数退出时，先执行写 `2`，再执行写 `1`，因此最终 `audit` 原子计数器的值必然停在 `1`；
2. **覆盖全部结构化退出与可捕获故障路径**：无论是走到最后一行 `Ok(...)`、中途 `return`、循环每轮 `break`/`continue`（当场跑完本轮 `defer`，绝不跨轮次积压）、`quantity(text)?` 收到 `"3kg"` 短路返回 `Err`，还是中途触发除零/越界/`throw` 退栈，**已注册的 `defer` 100% 按逆序执行**；
3. **返回值先求值且严禁逃逸**：正常返回表达式的值先计算锁死，随后再跑 `defer` 清理动作；编译器在静态检查阶段**严禁** `defer` 与 `after` 体内书写逃逸到外层函数的 `return`、`?` 或跳出外层循环的 `break`/`continue`，从根源上杜绝了类似 Java `finally { return ... }` 静默吃掉在途崩溃的隐患！

### 2.3 第二轨：Erlang 四段式 `try ... of ... catch ... after ... end` 与 `exception` 模块全解

回到《Erlang 趣学指南》第 7.3 节最经典的四段式 `try` 表达式！在 Cel 中，正常进入和退出 `try` **需要 0 条登记机器指令**（完全不拖慢百万进程热路径），同时 100% 还原了 Erlang 精妙的故障域隔离：

```cer
safe_unit_share(total: i64, slots: i64, after_ticks: u64): {atom, i64} ->
    try
        if
            slots < 0 -> exception:throw('negative_slots');
            total > 10000 -> exception:raise('error', 'quota_exceeded');
            _ -> total / slots
        end
    of
        share when share > 100 -> {'capped', 100};
        share -> {'ok', share}
    catch
        'error':'badarith' -> {'badarith', 0};
        'throw':tag -> {tag, -1};
        'error':reason:stack ->
            if string:length(stack) > 0 -> {reason, -2}; _ -> {reason, -3} end
    after
        _ = std::atomic::fetch_add_u64(after_ticks, 1)
    end.
```

为什么 Erlang 和 Cel 要在 `try` 和 `catch` 之间专门设计一个 `of` 段，而不是直接用 `case (try ... catch ... end) of`？这正是《Erlang 趣学指南》反复强调的**尾安全隔离精髓**：
- **`try` 主体受同级 `catch` 保护，而 `of` 分支不受同级 `catch` 保护！** 一旦 `total / slots` 安全算出了商进入 `of` 分支，`of` 后续业务逻辑里如果意外写出了新的 bug（或者 `of` 模式失配触发 `'error':'try_clause'`），它会**跳过同级 `catch`**，直接跑完 `after` 向外层冒泡，绝不会被底下原本只打算兜住 `total / slots` 的 `catch` 误吞掉！
- **消除 Erlang 裸 `catch` 历史大坑**：在 Erlang 里，如果你不小心漏写异常类别写成 `catch 'badarith' ->`，编译器会默默把它当成 `catch 'throw':'badarith' ->`，结果真正的运行时除零 `'error':'badarith'` 根本抓不住！Cel 从语法层彻底封死了这个坑：**每条 `catch` 子句必须显式写出 `ClassPat:ReasonPat[:StackVar]`**（类别取 `'error' | 'exit' | 'throw'`），唯一允许的简写是全通配 `catch _ -> ...`；裸写 `catch 'badarith' ->` 会在编译期直接报 `E_PARSE` 提醒你补全类别。
- **按需零浪费堆栈 `:stack`**：第三段 `:stack` 是可选的 `String` 绑定。只有当活跃调用链上确实有 `catch` 绑定了非 `_` 的 `:stack` 变量时，退栈过程才会格式化调用栈文本；普通 `catch 'error':'badarith' ->` 全程 **0 次堆分配**！

#### 异常语法、`exception` 模块与故障分类速查表

| 语法或标准库接口 | 类别与签名 | 核心行为与边界契约 |
| --- | --- | --- |
| `try Exprs [of ...] [catch ...] [after ...] end` | 四段式表达式 | `catch` 与 `after` 至少出现其一；`try` 主体新建变量不外泄，外层可变变量与 CoW 容器保留故障点精确快照、零半截写穿 |
| `catch Class:Reason[:Stack] [when G] -> H` | 异常匹配子句 | `Class` 匹配 `'error'`、`'exit'`、`'throw'`，`Reason` 为 `atom`，可选 `:Stack` 绑定 `String` 堆栈；全通配可简写为 `catch _ -> H` |
| `exception:throw(reason)` / `throw(reason)` | `(atom): void` | 抛出 `'throw':reason` 非局部返回；若一路未捕获到达进程或程序顶层，自动归一为 `'error':'nocatch'` |
| `exception:raise(class, reason)` / `raise(c, r)` | `(atom, atom): void` | 按 `'error' \| 'exit' \| 'throw'` 显式抛出或重抛；字面量非法类别编译期报 `InvalidExceptionClass`，动态非法原子触发 `'error':'badarg'` |
| `exception:stacktrace()` | `(): String` | 主动获取当前调用链（含异步 `await` 链与同步调用帧行号）的格式化堆栈文本 |
| `process:exit_self(reason)` | `(atom): void` | 单参本地自退：抛出**可被同进程 `catch 'exit':reason` 拦截并必跑 `after`/`defer`** 的本地退出异常（`'normal'` 未捕获时算正常退出） |
| `'error'` 内建运行时故障原因 | `atom` 原因码 | 除零/溢出 `'badarith'`、越界 `'bounds'`、解构失配 `'badmatch'`、分支失配 `'try_clause'` / `'case_clause'`、断言 `'assert'`、参数 `'badarg'`、退栈 1 层后的深度超限 `'system_limit'` |
| `process:exit(pid, 'kill')` 与沙箱硬配额 | 系统级强制终止 | 外部强杀（含双参 `exit(self(), 'kill')`）与 `--memory-bytes` / `--timeout-ms` / `--output-bytes` **不可被任何 `.cer` `catch`/`after`/`defer` 拦截**，直通退栈并由内核自动关闭受管句柄 |

### 2.4 主线任务调度进化：从单次失败映射为带退避时长的 `Outcome`

回到我们的定时任务调度器主线。真实生产任务不会只有“成功”和“彻底完蛋”两种结局：网络抖动往往第一次失败、等 50 毫秒重试第二次就成功了；但如果连续两次都失败，就必须果断停止重试并记录失败原因。

我们用代数枚举 `Outcome` 把这三种决策建模得滴水不漏：

```cer
enum Outcome { Complete, Retry(i64), Failed(String) }

decide(id: u64, attempt: u64): Outcome ->
    case perform(id, attempt) of
        Ok(_) -> Outcome::Complete;
        Err(reason) -> if attempt < 2 -> Outcome::Retry(50); _ -> Outcome::Failed(reason) end
    end.
```

## 3. 保持冷静（Keep It Cool）：别拿 `catch _ ->` 糊弄脏状态，也别把“重试决定”当成“已经重试”

这里有两条极易踩坑的工程铁律必须刻在脑子里：

1. **防御性编程（Defensive Programming）不是到处包一层 `try ... catch _ -> 'ok' end`**：《Erlang 趣学指南》一针见血地指出，只应该对你**确切知道如何干净恢复**的边界故障（例如隔离单条畸形外部请求、或捕获自己内部约定好的 `throw` 剪枝标签）写精确的 `catch` 模式；对于未知的代码逻辑缺陷，让 `defer` / `after` 释放掉外部锁或表句柄后直接让进程崩溃退出，交给第 15 章的 `monitor` 与第 20 章的 `supervisor` 重建干净状态，远比带着半残状态苟活安全得多！同时牢记：外部强杀 `process:exit(pid, 'kill')` 永远不可被 `catch` 或 `after` 拦截，确保失控死循环进程随时可在微秒级被监督者一击终结。
2. **`Outcome::Retry(50)` 只是一个纯数据决定，不是魔法动作**：纯函数 `decide(2, 1)` 返回 `Retry(50)` 并不会自己去拨动时钟重跑任务。外层有状态的调度器必须把 `attempts` 加一、把下次截止时刻设为 `now_ms + 50`，等时间到了再发起第二次执行。把“纯规则决策”和“有状态副作用派发”分开，是后续第 25 章能在一毫秒内跑完所有重试边界单元测试的秘诀！

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **常态错误用 `?` 告别三层 `{ok, Val}` 手工 `case` 嵌套，局部异常保留原汁原味的四段式 `try`**：两者各司其职；并且 Cel 额外提供贴近资源创建点的 `defer`（编译期自动折叠为嵌套 `try ... after`），再也不用把打开文件和关闭文件隔着五十行代码写在头尾两端。
- **编译期根除裸 `catch Reason ->` 漏捕事故**：迁移 Erlang 旧代码时，把省略类别的 `catch Tag ->` 明确写成 `catch 'throw':Tag ->`（或全通配 `catch _ ->`），可读性与安全性一步到位。

## 5. 完整可运行示例与 CLI 实验

`ch07_errors_and_defer.cer` 一次性验证了四条核心链路：① 正常订单 `"3"` 解析计价返回 `21`；② 非法带后缀订单 `"3kg"` 触发 `?` 提前返回错误时，两层 `defer` 依然严格按 `2 -> 1` 的 LIFO 顺序落盘清理标记 `1`；③ `safe_unit_share` 四段式 `try` 完整走通正常商 `'ok'`、超限封顶 `of` 守卫 `'capped'`、除零 `'error':'badarith'`、`exception:throw('negative_slots')`、`exception:raise('error', 'quota_exceeded')` 携带非空 `:stack` 堆栈捕获，以及 5 次雷打不动必跑的 `after` 原子计数；④ 任务 1、任务 2（首次失败、二次成功）与任务 3（连续失败封顶）的四步重试状态机推演：

```cer
enum Outcome { Complete, Retry(i64), Failed(String) }

quantity(text: String): Result<i64, String> ->
    {amount, rest} = string:to_integer(text)?,
    if
        rest != "" -> Err("unexpected suffix");
        amount <= 0 -> Err("quantity must be positive");
        _ -> Ok(amount)
    end.

order_cost_with_audit(audit: u64, text: String, unit_price: i64): Result<i64, String> ->
    defer { _ = std::atomic::store_u64(audit, 1) },
    defer { _ = std::atomic::store_u64(audit, 2) },
    amount = quantity(text)?,
    Ok(amount * unit_price).

safe_unit_share(total: i64, slots: i64, after_ticks: u64): {atom, i64} ->
    try
        if
            slots < 0 -> exception:throw('negative_slots');
            total > 10000 -> exception:raise('error', 'quota_exceeded');
            _ -> total / slots
        end
    of
        share when share > 100 -> {'capped', 100};
        share -> {'ok', share}
    catch
        'error':'badarith' -> {'badarith', 0};
        'throw':tag -> {tag, -1};
        'error':reason:stack ->
            if string:length(stack) > 0 -> {reason, -2}; _ -> {reason, -3} end
    after
        _ = std::atomic::fetch_add_u64(after_ticks, 1)
    end.

perform(id: u64, attempt: u64): Result<u64, String> ->
    if
        id == 2 andalso attempt == 1 -> Err("temporary failure");
        id == 3 -> Err("task failed");
        _ -> Ok(id)
    end.

decide(id: u64, attempt: u64): Outcome ->
    case perform(id, attempt) of
        Ok(_) -> Outcome::Complete;
        Err(reason) -> if attempt < 2 -> Outcome::Retry(50); _ -> Outcome::Failed(reason) end
    end.

describe(outcome: Outcome): String ->
    case outcome of
        Outcome::Complete -> "done";
        Outcome::Retry(_) -> "retry";
        Outcome::Failed(reason) -> reason
    end.

main(): Result<Vec<String>, String> ->
    audit = std::atomic::new_u64(0)?,
    ok_cost = order_cost_with_audit(audit, "3", 7)?,
    bad_cost = order_cost_with_audit(audit, "3kg", 7),
    cleanup_flag = std::atomic::load_u64(audit)?,
    io:println_i64(ok_cost),
    io:println_u64(cleanup_flag),
    assert(result:is_err(bad_cost)),
    after_ticks = std::atomic::new_u64(0)?,
    {'ok', 25} = safe_unit_share(100, 4, after_ticks),
    {'capped', 100} = safe_unit_share(500, 2, after_ticks),
    {'badarith', 0} = safe_unit_share(100, 0, after_ticks),
    {'negative_slots', -1} = safe_unit_share(100, -2, after_ticks),
    {'quota_exceeded', -2} = safe_unit_share(20000, 2, after_ticks),
    assert(std::atomic::load_u64(after_ticks)? == 5),
    outcomes: Vec<String> = vec:new(),
    vec:push(outcomes, describe(decide(1, 1))),
    vec:push(outcomes, describe(decide(2, 1))),
    vec:push(outcomes, describe(decide(2, 2))),
    vec:push(outcomes, describe(decide(3, 2))),
    Ok(outcomes).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch07_errors_and_defer.cer --json
cel run docs/tutorial/examples/ch07_errors_and_defer.cer --no-io --json
```

实测结果：打印订单总价 `21`、逆序清理终值 `1`，通过四段式 `try` 的五路分支与 `after_ticks == 5` 断言，并返回四次任务推演结果 `Ok(["done", "retry", "done", "task failed"])`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<Vec<String>,String>",
    "value": { "variant": "Ok", "value": ["done", "retry", "done", "task failed"] }
  },
  "stdout": "21\n1\n"
}
```

## 6. 动手推演挑战：交换 `defer` 顺序、验证 `of` 尾安全隔离与重试上限

1. 交换 `order_cost_with_audit` 开头两行 `defer` 的先后顺序（先写 `2`，再写 `1`），第二行打印的 `cleanup_flag` 会变成几？
2. 如果在 `safe_unit_share` 的 `of` 分支 `share when share > 100 ->` 里故意改成 `{'capped', 100 / 0}`，这个除零错误会被底下紧挨着的 `catch 'error':'badarith' ->` 抓住吗？`after_ticks` 还会不会加 `1`？
3. 把最后一项 `decide(3, 2)` 改成 `decide(3, 1)`；再试试连续写两次 `describe(decide(2, 1))`——第二次调用会自动变成 `"done"` 吗？为什么？

<details>
<summary>核对推导</summary>

1. 交换注册顺序后，后注册的 `store_u64(audit, 1)` 先执行，最早注册的 `store_u64(audit, 2)` 最后覆盖写入，因此 `cleanup_flag` 打印 `2`。
2. **不会被同级 `catch` 抓住，但 `after_ticks` 依然会加 `1`！** 这正是四段式 `try ... of ... catch ... after ... end` 的尾安全隔离设计：`of` 分支里的故障不属于 `try` 主体保护区，因此直接跳过同级 `catch`，先执行完同级 `after`（使 `after_ticks` 递增），再向外层冒泡触发未捕获 `'badarith'`。
3. `decide(3, 1)` 因为 `attempt < 2` 会给出第一次重试机会 `"retry"`；而连续调用两次 `decide(2, 1)` 传入的尝试次数始终是 `1`，由于引用透明性，纯函数两次都会返回 `"retry"`——只有外层调度器真正推进状态把 `attempt` 递增到 `2`，才会得到 `"done"`。

</details>
