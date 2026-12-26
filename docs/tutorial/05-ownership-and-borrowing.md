# 第 05 章 · 零拷贝的秘密：所有权、借用 `&` 与范围迭代

> **本章源码**：`docs/tutorial/examples/ch05_ownership_and_borrowing.cer`  
> **Cel 核心基石章**：衔接函数式纯度与百万进程零拷贝消息传递  
> **吸收现役课程**：原官网第 13 课 `sampling_range.cer` + 原官网第 19 课 `batch_ownership.cer`

## 1. 故事引入：既要进程绝对隔离，又不想每次发消息都深拷贝内存？

学过 Erlang/BEAM 的工程师都知道一个让人又爱又恨的底层事实：为了保证“小黑屋进程之间绝对不共享可变内存”，BEAM 虚拟机默认在每次跨进程发送消息（除大于 64 字节的堆外 Refc Binary 外）时，都会把整棵数据结构从发送方进程堆**深拷贝**一份到接收方进程堆。如果消息是一个包含上万个任务节点的列表或大字典，频繁收发就会带来显著的内存复制与 GC 压力。

反过来，如果像 Java 或 Go 那样直接把指针传过去呢？发送方发完消息后顺手改了一下原数组，接收方正在读的数据就当场发生数据竞争（Data Race）！

Cel 是怎么同时打破这两个魔咒的？答案极其优雅：**编译期唯一所有权（Ownership）+ 只读借用（`&`）**。只要编译器证明“发送方把数据塞进信箱的那一刻起，发送方自己就交出了所有权、再也碰不到那块内存”，运行时就可以**只传递一个 64 位指针（零字节深拷贝）**，同时享受与深拷贝完全等价的进程隔离安全性！

在进入第二卷跨进程发信之前，我们先在单函数内部花十分钟把所有权、借用 `&` 与步进循环摸透——这会让你在后面所有章节遇到 `clone` 或 `move` 时豁然开朗。

## 2. 核心机制循序推导

### 2.1 标量自动复制 vs 堆容器唯一所有权

在 Cel 中，所有值分为两大阵营：

| 值类别 | 代表类型 | 赋值或传参时的默认行为 |
| :--- | :--- | :--- |
| **轻量标量（`Copy`）** | `i64`、`u64`、`f64`、`bool`、`atom`、`Pid`、`Ref` | 仅占单个寄存器字宽，传参或复用时自动按值复制，无所有权转移负担 |
| **堆分配容器与聚合体** | `String`、`Binary`、`Vec<T>`、`Map<K, V>`、含堆字段的 `struct`/`enum` | 遵循**唯一所有者**规则：按值传走（Move）后原绑定立即失效，除非只读借用 `&` 或显式 `clone()` |

这意味着在 Cel 里，**任何可能引发堆内存分配的深拷贝永远不会在背后偷偷发生**——看到 `clone(x)` 你就知道这里复制了一份数据；没写 `clone`，就一定是零拷贝移动或只读借用。

### 2.2 先借用观察，最后一次消费移动（Borrow-then-Move）

设想一个高频遥测批处理场景：你拿到一批传感器读数 `readings = [3, 4, 5]`，需要先完成两趟只读统计（筛出所有 `>= 4` 的高阈值读数、打印原批次总条数），最后一趟再把整批读数累加求和并释放内存。

如果在第一趟推导式里直接把 `readings` 消费掉，后面两步就会报错 `use of moved value: readings`。正确的零冗余写法是**前几趟用 `&readings` 只读借用，最后一趟用 `move readings` 交出所有权**：

```cer
readings = lists:seq(3, 5),
// 第一趟：&readings 只读借用，原向量毫发无损！
high = [n || n <- &readings, n >= 4],
io:println_u64(len(high)),
io:println_u64(len(readings)),

// 最后一趟：后续不再需要 readings，直接 move 移交遍历消费
batch_sum: i64 = 0,
for n in move readings {
    batch_sum += n
}
```

同样地，在普通 `for` 循环中，你也可以写 `for job in &state.jobs { ... }` 来只读扫描结构体里的向量字段，完全不需要为了遍历一次就把整个 `Vec` 克隆一遍！

### 2.3 半开区间 `a..b`、闭区间 `a..=b` 与步长 `by step`

除了遍历集合，定时调度与采样计算经常需要按固定时间步长生成刻度点。Cel 原生提供零堆分配的范围迭代器（绝不会为了跑一次循环先在堆上分配一个十万元素的临时数组）：

```cer
total: i64 = 0,
for minute in 0..=10 by 5 {
    total += minute
}
```

请牢记半开区间与闭区间的边界差异：
- `0..10`（半开区间）：包含起点 `0`，**不包含**终点 `10`（按 `by 5` 步进只产出 `0, 5`）；
- `0..=10`（闭区间）：**同时包含**起点 `0` 与终点 `10`（按 `by 5` 步进产出 `0, 5, 10`）。

## 3. 保持冷静（Keep It Cool）：看见编译报错别无脑狂加 `clone()`

初学者刚接触所有权检查器时，一旦看到 `use of moved value` 报错，最容易养成的坏习惯就是条件反射式地到处套上 `clone(...)`。

遇到所有权报错时，请按以下**三步优先级口诀**审视代码：
1. **这只是最后一次使用吗？** 如果是，调整语句顺序，把只读检查（如 `len(xs)`）提到消费调用之前，零成本解决；
2. **中间调用只是读数据而不必占有它吗？** 如果是遍历或推导，优先改用只读借用 `for x in &xs` 或 `[f(x) || x <- &xs]`；
3. **两处真的需要各自独立修改或长期持有两份副本吗？** 只有回答“是”时，才坦然写下 `clone(xs)`——比如 Actor 把自己内部状态向量的一份快照克隆后作为消息发给外部调用者，以保护自身状态不被掏空。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **列表推导式（List Comprehension）全面升级为 3×3 广义借用推导**：Erlang 的 `[N || N <- Readings, N >= 4]` 只支持链表；Cel 的推导式不仅完全保留了熟悉的 `||` 与 `<-` 语法，还支持 `Vec`、`Map`、`Binary` 互转以及 `<- &readings` 零拷贝借用生成器。
- **零栈帧 `for` / `while` 循环与不可变函数式并存**：在局部函数体内做紧凑数值累加或扫描时，Cel 允许你使用编译为原生寄存器跳转的 `for` / `while` 循环（搭配 `+=` 局部绑定重绑），无需像纯 Erlang 那样连一个 3 行计数器都必须拆出一个辅助递归函数；而在跨状态流转与递归树算法上（下一章），Cel 同样具备完整的尾调用消除（TCO）。

## 5. 完整可运行示例与 CLI 实验

`ch05_ownership_and_borrowing.cer` 结合了步进闭区间采样求和、推导式只读借用过滤以及尾次 `move` 消费求和：

```cer
sampled_schedule_sum(limit: i64, step: i64): i64 ->
    total: i64 = 0,
    for minute in 0..=limit by step {
        total += minute
    },
    total.

main(): i64 ->
    schedule_total = sampled_schedule_sum(10, 5),
    io:println_i64(schedule_total),
    readings = lists:seq(3, 5),
    high = [n || n <- &readings, n >= 4],
    io:println_u64(len(high)),
    io:println_u64(len(readings)),
    batch_sum: i64 = 0,
    for n in move readings {
        batch_sum += n
    },
    batch_sum.
```

运行验证：

```bash
cel check docs/tutorial/examples/ch05_ownership_and_borrowing.cer --json
cel run docs/tutorial/examples/ch05_ownership_and_borrowing.cer --no-io --json
```

实测输出：闭区间 `0..=10 by 5` 求和打印 `15`；高阈值借用过滤后 `len(high)` 打印 `2`、原批次 `len(readings)` 仍完整保留为 `3`；最终消费累加返回 `"12"`（即 `3 + 4 + 5`）：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "i64", "value": "12" },
  "stdout": "15\n2\n3\n"
}
```

## 6. 动手推演挑战：区间开闭切换与挪走 `&` 的后果

1. 把 `sampled_schedule_sum` 里的 `0..=limit` 改成半开区间 `0..limit`，再把 `high` 的过滤条件从 `n >= 4` 改成 `n >= 5`。预测三行打印和最终返回值中哪几个数字会变、哪几个保持不变？
2. 如果把推导式里的 `n <- &readings` 改成 `n <- move readings`，哪一行代码会第一个向你抗议？

<details>
<summary>核对推导</summary>

1. 半开区间 `0..10 by 5` 不包含终点 `10`，只采样 `0` 和 `5`，第一行打印变为 `5`；过滤条件改为 `n >= 5` 后只有 `5` 命中，第二行 `len(high)` 打印变为 `1`；但因为第一趟只是只读借用，原向量长度（第三行打印 `3`）和最终三项总和（返回值 `12`）完全不变！
2. 改成 `n <- move readings` 后，紧随其后的 `io:println_u64(len(readings))` 会立刻在 `cel check` 阶段被所有权检查器拦截（`use of moved value: readings`），证明编译器精确守护着每一次内存生命周期。

</details>
