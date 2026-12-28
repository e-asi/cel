# 第 07 章 · 与错误共舞：`Result`、`?`、`try / catch / after`、`defer` 与故障边界

> **本章源码**：`docs/tutorial/examples/ch07_errors_and_defer.cer`  
> **对标《Erlang 趣学指南》**：第 7 章（7.1–7.4 错误与异常）  
> **吸收现役课程**：原第 06 课 `task_outcome.cer` + 原官网第 16 课 `parse_quantity.cer`  
> **主线演进**：为定时任务引入带退避等待的失败重试判定器（`Complete` / `Retry(50)` / `Failed`），同时验证 Erlang 四段式 `try ... of ... catch ... after ... end` 与 `defer` 统一逆序清理。

## 1. 故事引入：巨蟒剧团的黑武士与“该处理的错误 vs 该隔离的异常”

《Erlang 趣学指南》第 7 章用《巨蟒与圣杯》里那位被砍掉胳膊还嘴硬喊着“只是擦破点皮（'Tis but a scratch!）”的黑武士，讲透了可靠系统设计最核心的哲学分野：**并不是所有“不顺利”都叫同一种错误。**

在工程实践中，异常情况严格分为两类，混为一谈必然写出脆弱的代码：

1. **可预期的业务与输入分支（Expected Domain Outcomes）**：用户填了 `"3kg"` 而不是正整数、快照版本号不匹配、下游接口偶发第一次超时需要 50 毫秒后重试一次。这些根本不是程序 bug，而是业务逻辑的正当组成部分！用抛异常去跳栈会让调用方从签名上看不出函数可能失败。
2. **运行时故障与非局部控制边界（Runtime Faults & Local Fault Boundaries）**：代码里触发了除零 `100 / 0`（`'error':'badarith'`）、下标越界（`'error':'bounds'`）、深层解析用 `exception:throw('negative_slots')` 短路跳出，或者常驻玩家进程需要隔离某一条畸形消息的局部崩溃并确保清理句柄。至于彻底失控的进程，则交给外部监督者发 `process:exit(pid, 'kill')` 一击终结重建。

Cel 在语言层面为这两条轨道配备了各司其职且零额外热路径开销的利器：**`Result<T, E>` + `?` 零开销传播 + Erlang 四段式 `try ... of ... catch ... after ... end` 与 `defer` 同源逆序清理 + 进程级监督隔离**。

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

没有隐藏的控制流，没有昂贵的异常调用栈回溯（Stack Unwinding），每一处可能提前退出的点都在代码里由 `?` 清晰标出。当你需要同时串接 `Option<T>` 与 `Result<T, E>` 多步短路校验时，还可以使用 `maybe Some(v) ?= step1(), Ok(r) ?= step2(v), r else ... end` 管道统一归拢失败分支。

### 2.2 `defer`：无论正常返回、提前 `return`、`?` 还是局部异常都绝不漏掉的清理卫士

打开一张 ETS 表、持有一把锁或启动一个临时辅助进程后，最怕的就是函数中间有四五个 `?` 提前返回分支或某一步触发运行时故障——只要在某一条路径上漏了关闭代码，外部共享资源就泄漏了。

Cel 提供了严格遵循 **LIFO（后进先出，栈序）** 契约的 `defer` 语句（编译期唯一折叠为嵌套 `try ... after ... end`）：

```cer
order_cost_with_audit(audit: u64, text: String, unit_price: i64): Result<i64, String> ->
    defer { _ = std::atomic::store_u64(audit, 1) },
    defer { _ = std::atomic::store_u64(audit, 2) },
    amount = quantity(text)?,
    Ok(amount * unit_price).
```

`defer` 的铁律经过编译器与标准库契约测试（`defer_contract_test.cer` 与 `try_catch_after_test.cer`）双重锁定：
1. **后注册的先执行（LIFO）**：上面先注册写 `1`、后注册写 `2`；当函数退出时，先执行写 `2`，再执行写 `1`，因此最终 `audit` 原子计数器的值必然停在 `1`；
2. **覆盖所有结构化退出与可捕获故障路径**：无论是走到最后一行 `Ok(...)`、中途遇到 `return`、循环内 `break`/`continue`、在 `quantity(text)?` 处收到 `"3kg"` 提前返回 `Err("unexpected suffix")`，还是中途触发算术除零/越界/`throw` 退栈，**已注册的 `defer` 100% 按逆序执行**；
3. **返回值先求值且禁止逃逸**：正常返回表达式的值先计算锁死，随后再跑 `defer` 清理动作；`defer` 与 `after` 体内禁止向外 `return`、`?` 或跳出外层循环，彻底杜绝静默吞掉在途异常。

### 2.3 第二轨：Erlang 四段式 `try ... of ... catch ... after ... end` 与 `exception` 模块

当需要在进程内隔离局部运行时故障或执行非局部跳出时，Cel 完整提供对齐 Erlang 语义的四段式 `try` 表达式与标准库 `exception` 模块（`exception:throw/1`、`exception:raise/2`、`exception:stacktrace/0`）：

```cer
safe_unit_share(total: i64, slots: i64, after_ticks: u64): {atom, i64} ->
    try
        if slots < 0 -> exception:throw('negative_slots'); _ -> total / slots end
    of
        share when share > 100 -> {'capped', 100};
        share -> {'ok', share}
    catch
        'error':'badarith' -> {'badarith', 0};
        'throw':tag -> {tag, -1}
    after
        _ = std::atomic::fetch_add_u64(after_ticks, 1)
    end.
```

注意两条比传统 Erlang 更安全的防呆设计：
- **显式异常类别防漏捕**：Erlang 中裸写 `catch 'badarith' ->` 默认只匹配 `'throw':'badarith'` 而静默漏掉运行时 `'error':'badarith'`！Cel 强制要求写出 `Class:Reason[:Stack]`（类别取 `'error' | 'exit' | 'throw'`），唯一允许的简写是全通配 `catch _ -> ...`，裸写 `catch 'badarith' ->` 会在编译期直接报 `E_PARSE`。
- **`of` 尾安全隔离**：一旦 `total / slots` 无错算出商进入 `of` 段，`of` 分支体内的任何后续故障都**不会**被同一个 `try` 的 `catch` 误捕，而是直接跑完 `after` 向外层传播。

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

## 3. 保持冷静（Keep It Cool）：可捕获异常 vs 外部强杀边界，以及别把“重试决定”当成“已经重试”

这里有两条极易踩坑的边界必须刻在脑子里：

1. **`defer` / `try ... after` 覆盖局部异常清理，而外部 `'kill'` 强杀与跨进程恢复归监督器与 `monitor`**：`defer` 在编译期等价于 `try ... after ... end`——不仅在正常返回、`return`、`?` 与 `break`/`continue` 时按 LIFO 执行，当局部代码触发除零（`'error':'badarith'`）、越界（`'error':'bounds'`）、`exception:throw/1` 或单参 `process:exit_self(Reason)` 时，同进程边界内的 `try ... catch Class:Reason[:Stack]` 与 `after` / `defer` 也会安全运行（且 CoW 容器保证零半截写穿）。唯独外部强杀 `process:exit(pid, 'kill')` 与沙箱内存/超时硬配额不可被 `catch` 或 `after` 拦截，确保失控死循环进程随时可在微秒级被第 15 章的 `monitor` 与第 20 章的 `supervisor` 干净终结！
2. **`Outcome::Retry(50)` 只是一个纯数据决定，不是魔法动作**：纯函数 `decide(2, 1)` 返回 `Retry(50)` 并不会自己去拨动时钟重跑任务。外层有状态的调度器必须把 `attempts` 加一、把下次截止时刻设为 `now_ms + 50`，等时间到了再发起第二次执行。把“纯规则决策”和“有状态副作用派发”分开，是后续第 25 章能在一毫秒内跑完所有重试边界单元测试的秘诀！

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **告别满屏 `{ok, Val}` / `{error, Reason}` 手工 `case` 嵌套，同时完整保留四段式 `try ... of ... catch ... after ... end`**：常态错误用零开销 `?` 后缀传播与 `maybe ... ?= ... else ... end` 多路管道；局部故障保护既可用原汁原味的 Erlang 四段式 `try`，也可用更贴近资源创建点的 `defer` 自动折叠为嵌套 `try ... after`。

## 5. 完整可运行示例与 CLI 实验

`ch07_errors_and_defer.cer` 同时验证了四条核心链路：① 正常订单 `"3"` 解析计价返回 `21`；② 非法带后缀订单 `"3kg"` 触发 `?` 提前返回错误时，两层 `defer` 依然严格按 `2 -> 1` 的 LIFO 顺序落盘清理标记 `1`；③ `safe_unit_share` 四段式 `try` 分别覆盖正常 `of` 分支、除零 `'error':'badarith'` 捕获、`exception:throw('negative_slots')` 捕获及 3 次必跑的 `after` 计数；④ 任务 1、任务 2（首次失败、二次成功）与任务 3（连续失败封顶）的四步重试状态机推演：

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
        if slots < 0 -> exception:throw('negative_slots'); _ -> total / slots end
    of
        share when share > 100 -> {'capped', 100};
        share -> {'ok', share}
    catch
        'error':'badarith' -> {'badarith', 0};
        'throw':tag -> {tag, -1}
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
    {'badarith', 0} = safe_unit_share(100, 0, after_ticks),
    {'negative_slots', -1} = safe_unit_share(100, -2, after_ticks),
    assert(std::atomic::load_u64(after_ticks)? == 3),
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

实测结果：打印订单总价 `21`、逆序清理终值 `1`，通过四段式 `try` 的三路断言，并返回四次任务推演结果 `Ok(["done", "retry", "done", "task failed"])`：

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

## 6. 动手推演挑战：交换 `defer` 顺序与调整重试上限

1. 交换 `order_cost_with_audit` 开头两行 `defer` 的先后顺序（先写 `2`，再写 `1`），第二行打印的 `cleanup_flag` 会变成几？
2. 把最后一项 `decide(3, 2)` 改成 `decide(3, 1)`；再试试连续写两次 `describe(decide(2, 1))`——第二次调用会自动变成 `"done"` 吗？为什么？

<details>
<summary>核对推导</summary>

1. 交换注册顺序后，后注册的 `store_u64(audit, 1)` 先执行，最早注册的 `store_u64(audit, 2)` 最后覆盖写入，因此 `cleanup_flag` 打印 `2`。
2. `decide(3, 1)` 因为 `attempt < 2` 会给出第一次重试机会 `"retry"`；而连续调用两次 `decide(2, 1)` 传入的尝试次数始终是 `1`，由于引用透明性，纯函数两次都会返回 `"retry"`——只有外层调度器真正推进状态把 `attempt` 递增到 `2`，才会得到 `"done"`。

</details>
