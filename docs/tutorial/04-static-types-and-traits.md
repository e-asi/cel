# 第 04 章 · 编译期铠甲：静态类型、代数类型与泛型 `Trait`

> **本章源码**：`docs/tutorial/examples/ch04_types_and_traits.cer`  
> **对标《Erlang 趣学指南》**：第 4 章 + 第 30 章（Dialyzer 与类型规范全章提前！）  
> **吸收现役课程**：原第 03 课 `task_list.cer` + 原官网第 17 课 `area_trait.cer`

## 1. 故事引入：别等半夜三点喂小熊猫吃抹香鲸时才想起类型检查

在《Erlang 趣学指南》原书里，作者在第 4 章无奈地摊手承认 Erlang 是动态类型语言，直到全书最后一章（第 30 章，第 470 页）才搬出静态分析工具 Dialyzer，并用一个令人印象深刻的**“动物园喂食器 `zoo`”**案例展示了动态类型补救工具的局限：

假设动物园有两只动物：小熊猫（`RedPanda`）爱吃竹子或浆果，巨型乌贼（`Squid`）爱吃抹香鲸（`SpermWhale`）。由于 Erlang 的 Dialyzer 采用“成功类型化（Success Typing）”——只要函数存在**哪怕一条**不崩溃的执行路径，它就乐观地放行——当你不小心把买给乌贼的整头抹香鲸塞进小熊猫的食盆函数时，如果外层碰巧有联合类型拓宽，Dialyzer 依然可能沉默不语，直到线上运行时小熊猫当场炸裂（`function_clause`）。

**这就是 Cel 把原书第 30 章直接搬到第 04 章作为核心地基的原因。** “任其崩溃（Let It Crash）”是用来兜底网卡断连、磁盘损坏、第三方接口超时这些运行时不可抗力的，**绝不是用来纵容拼错字段名、漏写枚举分支这类本该在按下保存键 0.05 秒内就被编译器消灭的低级笔误的**。

## 2. 核心机制循序推导

### 2.1 代数数据类型（`enum` + `struct`）：终结脆弱的 Tagged Tuple

在动态语言里，人们习惯用裸元组 `{'task', 1, 1250}` 或 `{'retry', 50}` 凑合表示业务数据。一旦团队有人给元组多塞了一个字段变成四元组，所有忘记同步修改的模式匹配都会在生产环境静默失配。

Cel 用编译期零布局猜测的 **`struct`（积类型）** 与 **`enum`（和类型 / 代数枚举）** 彻底取代了脆弱的裸标签元组：

```cer
enum Animal { RedPanda, Squid }
enum Food { Bamboo, Berries, SpermWhale }

struct Task {
    id: u64,
    due_ms: u64
}
```

看看这层静态铠甲带来了什么：
1. **字段访问零歧义**：`task.due_ms` 在编译期直接解析为固定内存偏移量，写错成 `task.deadline` 立即报编译错误；
2. **`case` 分支穷尽性强制校验**：在 `food_calories(food: Food)` 中，只要你漏写了 `Food::Berries` 分支（且没有 `_` 兜底），编译器立刻拒绝生成代码；日后给 `Food` 新增一种食物 `Kelp`，编译器会自动帮你定位全工程每一处需要补充处理的 `case`！
3. **告别 `null` 的 `Option<T>`**：值可能不存在时，标准库统一使用 `enum Option<T> { Some(T), None }`，强迫调用方显式处理 `None`，从根源上消灭空指针异常。

### 2.2 集合遍历：从 `Vec<Task>` 中筛出到期任务

有了 `struct Task`，我们就能把前两章的单条到期规则升级为批量任务筛选器 `ready_ids`：

```cer
ready_ids(tasks: Vec<Task>, now_ms: u64): Vec<u64> ->
    ids: Vec<u64> = vec:new(),
    for task in tasks {
        if now_ms >= task.due_ms ->
            vec:push(ids, task.id)
        end
    },
    ids.
```

注意返回顺序的语义细节：`Vec<Task>` 忠实保留任务的登记先后顺序；`for task in tasks` 按序扫描，截止时刻 `due_ms` 决定“能不能进结果集”，而向量中的原始位置决定“排在结果集第几位”。

### 2.3 泛型与 `Trait`：一套算法复用所有几何形状，且运行时零虚表开销

假如现在要估算刷漆用量：无论是长方形地块 `Plot { width, height }` 还是正方形瓷砖 `Tile { side }`，涂刷公式都是“面积 × 涂层遍数”。难道要写 `paint_plot` 和 `paint_tile` 两个重复函数吗？

Cel 提供了编译期单态化（Monomorphization）的 **`trait` 契约**：

```cer
trait Area {
    area(value: Self): i64.
}

impl Area for Plot {
    area(value: Self): i64 -> value.width * value.height.
}

impl Area for Tile {
    area(value: Self): i64 -> value.side * value.side.
}

paint<T: Area>(surface: T, coats: i64): i64 ->
    Area::area(surface) * coats.
```

当你调用 `paint(Plot { width: 2, height: 3 }, 2)` 和 `paint(Tile { side: 4 }, 2)` 时，编译器会在后台专门生成两份针对具体类型的原生机器码，既拥有一套泛型算法的高复用度，又**没有任何动态类型拆箱或面向对象虚函数表（vtable）的间接跳转开销**。

## 3. 保持冷静（Keep It Cool）：别患上“过度泛型症”

刚尝到 `Trait` 和泛型的甜头时，最容易犯的毛病就是为了仅仅一个具体业务结构体先设计三层抽象 `Trait`。记住一条朴素的工程准则：**只有当至少两个真实存在的数据类型确实共享同一套非平凡算法逻辑时，才提炼 `Trait`；当候选形态是封闭且固定的一组变体（比如任务的三种执行结果：完成、重试、失败）时，直接用 `enum` 比用 `Trait` 清晰十倍。**

## 4. 写给 Erlang/OTP 背景读者的升级对照

| 场景 | Erlang + Dialyzer 做法 | Cel 原生静态做法 |
| :--- | :--- | :--- |
| **类型声明与实现一致性** | `-spec` 注释与代码分离，漏写或过于宽泛时 Dialyzer 可能漏报 | 函数签名与结构体定义即是唯一真相源，100% 强制校验 |
| **不透明封装（Opaque Type）** | `-opaque` 仅靠 Dialyzer 静态警告，运行时仍可当普通元组强拆 | 模块未导出构造细节的私有字段在语法层直接不可越界访问 |
| **多态复用** | 靠运行时 `Mod:area(Val)` 动态模块分发 | 编译期 `<T: Area>` 静态单态化，零运行时查找成本 |

## 5. 完整可运行示例与 CLI 实验

`ch04_types_and_traits.cer` 同时演示了动物园强类型喂食器、几何涂层泛型 `Trait` 以及主线定时任务的列表到期筛选：

```cer
enum Animal { RedPanda, Squid }
enum Food { Bamboo, Berries, SpermWhale }

struct Task {
    id: u64,
    due_ms: u64
}

struct Plot { width: i64, height: i64 }
struct Tile { side: i64 }

trait Area {
    area(value: Self): i64.
}

impl Area for Plot {
    area(value: Self): i64 -> value.width * value.height.
}

impl Area for Tile {
    area(value: Self): i64 -> value.side * value.side.
}

paint<T: Area>(surface: T, coats: i64): i64 ->
    Area::area(surface) * coats.

feed(animal: Animal): Food ->
    case animal of
        Animal::RedPanda -> Food::Bamboo;
        Animal::Squid -> Food::SpermWhale
    end.

food_calories(food: Food): i64 ->
    case food of
        Food::Bamboo -> 120;
        Food::Berries -> 80;
        Food::SpermWhale -> 5000
    end.

ready_ids(tasks: Vec<Task>, now_ms: u64): Vec<u64> ->
    ids: Vec<u64> = vec:new(),
    for task in tasks {
        if now_ms >= task.due_ms ->
            vec:push(ids, task.id)
        end
    },
    ids.

main(): Vec<u64> ->
    io:println_i64(food_calories(feed(Animal::RedPanda))),
    io:println_i64(paint(Plot { width: 2, height: 3 }, 2) + paint(Tile { side: 4 }, 2)),
    tasks: Vec<Task> = vec:new(),
    vec:push(tasks, Task { id: 1, due_ms: 1250 }),
    vec:push(tasks, Task { id: 2, due_ms: 1500 }),
    vec:push(tasks, Task { id: 3, due_ms: 1250 }),
    ready_ids(tasks, 1250).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch04_types_and_traits.cer --json
cel run docs/tutorial/examples/ch04_types_and_traits.cer --no-io --json
```

程序依次打印竹子热量 `120`、两块材料涂层总用量 `12 + 32 = 44`，并返回第 `1250` 毫秒已到期的任务编号列表 `["1", "3"]`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "Vec<u64>", "value": ["1", "3"] },
  "stdout": "120\n44\n"
}
```

## 6. 动手推演挑战：顺序重排与新增枚举变体

1. 把 `main()` 里压入任务 `3` 的整行代码移到任务 `1` 之前，保持查询时刻 `1250` 不变，返回值会是 `[1, 3]` 还是 `[3, 1]`？
2. 给 `enum Food` 增加第四个变体 `Krill`（磷虾），但**不修改** `food_calories`，运行 `cel check` 观察编译器如何保护你。

<details>
<summary>核对推导</summary>

1. 返回值变为 `["3", "1"]`。`ready_ids` 只按 `now_ms >= task.due_ms` 过滤是否到期，并不对任务编号或截止时刻自动排序；谁先登记进 `Vec<Task>`，谁就先出现在返回列表中。
2. `cel check` 会立即拦截非穷尽的 `case food of`，指出 `Food::Krill` 未被处理——你永远不可能带着一处被遗忘的业务枚举分支上线。

</details>
