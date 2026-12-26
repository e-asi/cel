# 第 06 章 · 递归、尾调用优化与高阶闭包

> **本章源码**：`docs/tutorial/examples/ch06_recursion_and_closures.cer`  
> **对标《Erlang 趣学指南》**：第 5 章（5.1–5.4 递归）+ 第 6 章（6.1–6.3 高阶函数）  
> **吸收现役课程**：原官网第 18 课 `calibrate_readings.cer`

## 1. 故事引入：为什么常驻三年的服务进程从不爆栈？

到了第二卷，你将看到海豚进程、冰箱进程和调度器进程的核心全都长成一个模样：**函数在收到一条消息、算完新状态后，在最后一行再次调用它自己**。

来自 C、Java 或 Python 的读者第一次看到这种写法总会倒吸一口凉气：“一个每秒收一万条消息的服务不断递归调用自己，难道不会在三秒钟内把调用栈撑爆（`StackOverflowError`）吗？”

答案是**一字节栈空间都不会多占**——前提是你写的是真正的**尾递归（Tail Recursion）**。这一章我们把尾调用优化（TCO）的物理真相，以及把“一等函数与闭包”装进参数传递的高阶抽象彻底打通。

## 2. 核心机制循序推导

### 2.1 普通递归 vs 尾递归累加器：栈帧去哪儿了？

对比求序列总和的两种递归思路：

```cer
// ❌ 非尾递归：每次递归调用回来后，还得等着做 "val + ..." 加法！
naive_sum(xs: Vec<i64>, index: u64): i64 ->
    if index >= len(xs) -> 0; _ -> xs[index] + naive_sum(xs, index + 1) end.

// ✅ 尾递归累加器：最后一步动作就是纯粹调用 tail_sum_acc 本身，回来后无需再做任何运算！
tail_sum_acc(xs: Vec<i64>, index: u64, acc: i64): i64 ->
    if index >= len(xs) -> acc; _ ->
        val = xs[index],
        tail_sum_acc(xs, index + 1, acc + val)
    end.
```

两者的内存命运天差地别：
- 在 `naive_sum` 中，因为外层还要等内层返回后加上 `xs[index]`，运行时被迫在调用栈上压入 $N$ 层未完成的栈帧，$O(N)$ 栈空间随数据规模线性膨胀；
- 在 `tail_sum_acc` 中，当前函数已经把部分和算进累加器参数 `acc + val` 里了，它自己再无任何遗留工作。**Cel 编译器直接将这次尾调用编译为原地覆盖参数寄存器并跳转回函数入口的机器指令（TCO）**——无论递归十次还是十亿次，栈深度永远是常数 $O(1)$！

### 2.2 一等函数类型 `Fn<...>` 与显式捕获闭包 `fn[...]`

当你在多个函数里反复手写“遍历整个列表，对每项做个变换”或者“遍历整个列表，挑出满足条件的项”时，就该像《Erlang 趣学指南》第 6 章说的那样：**把不变的骨架留给 `lists:map` / `lists:filter` / `lists:foldl`，把变化的动作打包成函数传进去**。

在 Cel 中，函数本身是一等公民，类型记作 `Fn<Arg1, ..., Ret>`。更精妙的是 Cel 的**显式环境捕获清单 `fn[bias: i64 = offset](...)`**：

```cer
offset: i64 = 2,
calibrate: Fn<i64, i64> = fn[bias: i64 = offset](n: i64): i64 ->
    n + bias
end,
// 即使后面把外部 offset 重新绑定成 99，闭包内部早已锁死创建瞬间的快照值 2！
offset = 99,
```

为什么要设计显式捕获清单 `[bias: i64 = offset]`，而不是像脚本语言那样隐式顺手牵羊捕获整个外部作用域？
1. **所有权透明**：一眼就能看清闭包到底拿走了外部哪个变量的副本或所有权，绝不会不小心把整张 100 MB 的大表隐式拖进长生命周期闭包里导致内存泄漏；
2. **零变量遮蔽陷阱**：在 Erlang 原书第 6.3 节中，作者专门吐槽过匿名函数参数名撞上外部已绑定变量时的微妙遮蔽 bug；而在 Cel 中，只有列在 `[...]` 里的名字才会进入闭包环境，边界一清二楚。

## 3. 保持冷静（Keep It Cool）：教科书两趟快排很美，但生产排序请调标准库

几乎每本函数式编程书（包括《Erlang 趣学指南》第 5.3 节）都会津津乐道地展示用两行列表推导式写出的“声明式快速排序”：扫一趟挑出 `<= pivot`，再扫一趟挑出 `> pivot`，最后拼接两边。

**保持冷静**：这段代码用来理解递归分治是一流的艺术品，但放到生产热路径上却是性能毒药——它每次递归都要对同一段数据做两遍完整扫描、分配两个临时子数组，且固定取首元素作基准在已排序输入下会退化到 $O(N^2)$。在真实工程里，对向量排序请直接调用 `lists:sort(xs)` 或传入自定义比较器 `lists:sort(xs, fn(a, b) -> ... end)`，把聪明才智留给业务架构。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **无需 `fun Mod:Name/Arity` 与 `F(X)` 特殊调用句法**：在 Cel 中，具名函数与闭包都遵循统一的 `Fn<..., Ret>` 静态类型签名，像普通函数一样直接 `calibrate(n)` 调用，类型不匹配在编译期立即暴露。
- **结构共享树与紧凑向量各司其职**：对于频繁头尾顺序扫描与批量映射，连续内存布局的 `Vec<T>` 对 CPU 缓存远比指针链表友好；而需要多版本历史快照共享的有序键值索引，标准库 `gb_trees` 同样提供平衡树实现。

## 5. 完整可运行示例与 CLI 实验

`ch06_recursion_and_closures.cer` 先创建捕获了初始校准偏移量 `2` 的闭包 `calibrate`，接着故意把外部 `offset` 改写为 `99` 验证闭包快照隔离性，再用 `lists:map`、`lists:filter` 与两个尾递归累加器统计偶数读数个数与校准后总和：

```cer
tail_len_acc(xs: Vec<i64>, index: u64, acc: u64): u64 ->
    if index >= len(xs) -> acc; _ -> tail_len_acc(xs, index + 1, acc + 1) end.

tail_sum_acc(xs: Vec<i64>, index: u64, acc: i64): i64 ->
    if index >= len(xs) -> acc; _ ->
        val = xs[index],
        tail_sum_acc(xs, index + 1, acc + val)
    end.

main(): i64 ->
    offset: i64 = 2,
    calibrate: Fn<i64, i64> = fn[bias: i64 = offset](n: i64): i64 ->
        n + bias
    end,
    offset = 99,
    _ = offset,
    raw = lists:seq(3, 5),
    corrected = lists:map(raw, calibrate),
    even_only = lists:filter(clone(corrected), fn(x: i64): bool -> x % 2 == 0 end),
    io:println_u64(tail_len_acc(even_only, 0, 0)),
    tail_sum_acc(corrected, 0, 0).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch06_recursion_and_closures.cer --json
cel run docs/tutorial/examples/ch06_recursion_and_closures.cer --no-io --json
```

原始读数 `[3, 4, 5]` 经 `+ 2` 校准后得到 `[5, 6, 7]`：其中只有 `6` 是偶数（打印 `1`），三项尾递归累加总和返回 `"18"`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "i64", "value": "18" },
  "stdout": "1\n"
}
```

## 6. 动手推演挑战：捕获时机与累加器初值

1. 把 `offset = 99` 那一行移到 `calibrate` 闭包定义**之前**（替换掉最初的 `offset: i64 = 2`），校准后的三项读数、偶数个数打印值和总和返回值分别会变成多少？
2. 如果把最后一行 `tail_sum_acc(corrected, 0, 0)` 的第三个累加器初值 `0` 改成 `100`，等价于标准库 `lists:foldl` 的哪个参数发生了变化？

<details>
<summary>核对推导</summary>

1. 初始绑定为 `99` 时，闭包在创建瞬间捕获 `bias = 99`，`[3, 4, 5]` 经映射变为 `[102, 103, 104]`。其中 `102` 和 `104` 两项均为偶数，打印值从 `1` 变为 `2`；三项总和返回 `309`。
2. 尾递归累加器的第三个参数 `acc` 正对应 `lists:foldl(corrected, 100, fn(acc, x) -> acc + x end)` 中的**初始种子值 `initial`**，最终返回值会在 `18` 的基础上加上初值得到 `118`。

</details>
