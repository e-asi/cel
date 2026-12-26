# 第 11 章 · 关联与树形数据结构 API 全解：`Map`、集合、有序树、双端队列与栈

> **本章源码**：`docs/tutorial/examples/ch11_maps_sets_trees_and_queues.cer`  
> **对标《Erlang 趣学指南》**：第 9 章（9.1 记录、9.2 键值存储 `proplists`/`orddict`/`dict`/`gb_trees`、9.3 集合 `sets`/`ordsets`、9.6 队列 `queue`）  
> **吸收现役课程**：原第 14 课 `stock_lookup.cer`  
> **核心定位**：把 Cel 全部关联映射、去重集合、平衡搜索树、双端队列与栈的**选型法则、固有方法与基础 CRUD API** 一次梳理通透

## 1. 故事引入：没有银弹的键值与集合世界

在《Erlang 趣学指南》第 9 章里，Fred Hébert 曾带着读者在一堆历史包袱很重的容器模块（`proplists`、`orddict`、`dict`、`gb_trees`、`sets`、`ordsets`、`queue`）之间小心翼翼地画选型决策树。

到了 Cel 时代，得益于静态泛型单态化与现代紧凑内存布局，这套工具箱变得既清爽又强大：
- 日常结构体更新直接用**默认字段 + `..record` 展开语法**，彻底淘汰脆弱的元组下标记录 `#record{}`；
- 90% 的键值索引直接交给原生支持**点号固有方法**与**任意纯值复合键（Tuple / Struct Key）**的 **`Map<K, V>`**；
- 同时完整保留并静态类型化了适合特定算法特征的 **`proplists`**（允许重复键的有序配置表）、**`sets::Set<T>`** 与 **`ordsets`**（大/小规模交并差集合）、**`gb_trees::Tree<K, V>`** 与 **`tree::Tree<T>`**（持久化平衡搜索树与通用二叉树）、以及均摊 $O(1)$ 的 **`queue::Queue<T>`**（Okasaki 双端队列）与 **`stack::Stack<T>`**（LIFO 栈）。

## 2. 核心机制与基础 API 全景

### 2.1 一等 `struct` 展开更新与 `Map<K, V>`（含复合键）及 `proplists`

#### （1）`struct` 默认字段与不可变展开更新 `..old`

给结构体字段声明默认值后，构造时可只写关心的必填字段，状态演进时用 `..old` 自动拷贝其余未变字段——字段增删由编译器静态把关，绝无 Erlang `#record` 跨模块头文件未重编导致的元组错位事故：

```cer
struct TaskMeta {
    id: u64,
    status: String = "pending",
    retries: u64 = 0,
}

m0 = TaskMeta { id: 7 },
m1 = TaskMeta { status: "running", retries: m0.retries + 1, ..m0 }
```

#### （2）`Map<K, V>` 字面量、复合纯值键、固有方法与 `maps` 模块 API

除了标量与 `String` 键，Cel 的 `Map<K, V>` 原生支持**任意纯值元组或结构体作为复合键**（如 `Map<{String, i64}, i64>` 或 `Map<RouteKey, i64>`），底层按结构内容相等哈希与比较——再也不用为了查多维路由表而先把 `"GET"` 和 `"/tasks"` 手工拼成临时字符串 `"GET:/tasks"` 浪费堆分配！

记住第 04 章立下的 `Option` 铁律：**用 `m.get(key)`（或 `maps:get(m, key)`）做三分支语义区分——`Some(0)` 是商品已上架但当前售罄（零库存），`Some(n)` 是有现货，`None` 是查无此编码**，切勿用默认数字 `0` 抹平业务真相。

| 分类 | 核心固有方法 / `maps` 函数 | 行为说明 |
| :--- | :--- | :--- |
| **点号固有方法** | `m.len()`、`m.is_empty()`、`m.has(k)`、`m.get(k)` $\rightarrow$ `Option<V>`、`m.put(k, v)`、`m.remove(k)` $\rightarrow$ `Option<V>`、`m.clear()` | 原地增删查清，最简直观 |
| **单点读取与安全提取** | `maps:size(m)`、`maps:is_key(m, k)`、`maps:get(m, k)`、`maps:get_or(m, k, default)`、`maps:fetch(m, k)` $\rightarrow$ `Result<V, String>` | `fetch` 在键缺失时直接返回 `Err`，方便接 `?` 短路返回 |
| **局部更新与批量合并** | `maps:put(m, k, v)`、`maps:update(m, k, v)?`（要求键已存在）、`maps:update_with(m, k, fn, init)`、`maps:merge(a, b)`、`maps:merge_with(a, b, fn)` | `update_with(m, k, \|n\| n + 1, 0)` 一行搞定词频与路由命中计数 |
| **子集投影与高阶遍历** | `maps:with(m, keys)`、`maps:without(m, keys)`、`maps:keys(m)`、`maps:values(m)`、`maps:to_list(m)`、`maps:from_list(pairs)`、`maps:map`、`maps:filter`、`maps:fold`、`maps:iterator` / `next` | 亦可配合 Map 推导式 `#{k => v * 2 \|\| {k, v} <- &m}` |

#### （3）属性列表 `proplists`：保留声明顺序与重复键的配置表

当命令行开关或插件配置允许**同一个键出现多次**（如 `[{'tag', "core"}, {'mode', "fast"}, {'tag', "otp"}]`）时，`Map` 会覆盖同名键，而 `proplists`（基于 `Vec<{K, V}>`）则能完整保留多重值：
- 单值与多值读取：`proplists:get_value(pl, key)`（返回 `Option<V>`）、`proplists:get_value(pl, key, default)`、`proplists:get_all_values(pl, key)`（返回全部匹配值 `Vec<V>`）；
- 元组定位与转换：`proplists:lookup(pl, key)`、`proplists:lookup_all(pl, key)`、`proplists:is_defined(pl, key)`、`proplists:get_keys(pl)`、`proplists:delete(pl, key)`、`proplists:to_map(pl)`。

### 2.2 去重集合双雄：`sets::Set<T>` vs `ordsets`

两者拥有**完全对称的集合代数 API**，切换成本极低：
- **`sets::Set<T>`**（底层基于哈希映射）：单点增删查均摊 $O(1)$，适合上百乃至数万元素的权限白名单、已访问节点去重集；
- **`ordsets`**（底层为严格升序无重复 `Vec<T>`，二分查找 + 线性归并）：内存零额外桶开销，且元素天然保持升序，适合几十个元素以内的特性标签集或需要确定性有序输出的集合运算。

**共享核心 API 清单**：`new()`、`is_empty(s)`、`size(s)`、`from_list(xs)`、`to_list(s)`、`is_element(s, x)`、`add_element(s, x)`、`del_element(s, x)`、**`union(a, b)`（并集）**、**`intersection(a, b)`（交集）**、**`subtract(a, b)`（差集 $A \setminus B$）**、`is_subset(a, b)`、`is_disjoint(a, b)`、`filter(s, pred)`、`fold(s, init, fn)`。

### 2.3 平衡搜索树 `gb_trees::Tree<K, V>` 与通用二叉树 `tree::Tree<T>`

1. **`gb_trees::Tree<K, V>`**（Arne Andersson 通用平衡二叉搜索树）：当你需要**按键严格升序迭代**或维护有序优先级字典时使用：
   - **增删改查（$O(\log N)$）**：`gb_trees:empty()`、`is_empty(t)`、`size(t)`、`lookup(t, k)` $\rightarrow$ `Option<V>`、`enter(t, k, v)`（不存在则插入，已存在则覆盖）、`update(t, k, v)`（对已知存在键快速更新）、`delete(t, k)?`（键不存在报 `Err`） vs **`delete_any(t, k)`（幂等安全删除，键不存在原样返回）**；
   - **有序导出与流式游标**：`gb_trees:keys(t)`、`values(t)`、`to_list(t)`（均按键升序返回），以及无需一次性分配全量列表的游标迭代 `it = gb_trees:iterator(t)` + `gb_trees:next(it)` $\rightarrow$ `Option<{K, V, Iterator<K, V>}>`。
2. **`tree::Tree<T>`**（持久化代数二叉树）：适合教学递归结构、语法树与分治归约——`tree:new()`、`tree:node(val, left, right)?`、`tree:split(t)?`（拆解根节点与左右子树 `Option<{T, Tree<T>, Tree<T>}>`）、`tree:size(t)?`、`tree:fold(t, init, fn)?`、`tree:to_list(t)?`。

### 2.4 双端队列 `queue::Queue<T>` 与后进先出栈 `stack::Stack<T>`

为什么绝不能用 `Vec` 反复 `remove(0)` 当先进先出队列？因为每次弹出队首都要把后面所有元素往前搬移一格（$O(N)$），队列一长吞吐就会雪崩！

1. **`queue::Queue<T>`（Okasaki 双栈持久化队列，均摊 $O(1)$）**：内部维护入队栈与出队栈，仅在出队栈耗尽时翻转一次入队栈（这也是第 21 章有界进程池 `ppool` 排队的核心数据结构！）。它同时提供两套顺手的接口：
   - **现代极简 FIFO 接口**：`queue:new()`、`queue:push(q, val)`（队尾入）、`queue:pop(q)` $\rightarrow$ `{Queue<T>, Option<T>}`（队首出）、`queue:size(q)`、`queue:is_empty(q)`；
   - **完整双端（Deque）与批量接口**：`queue:in_back(q, x)`（队尾入） vs **`queue:in_r(q, x)`（VIP 急件插到队首！）**；`queue:out(q)` $\rightarrow$ `{Option<T>, Queue<T>}`（队首出） vs `queue:out_r(q)`（队尾出）；只看不取 `queue:peek(q)` / `peek_r(q)`；以及 `join(q1, q2)`、`split(q, n)?`、`reverse(q)`、`member(q, x)`、`from_list` / `to_list`、`fold`。
2. **`stack::Stack<T>`（后进先出 LIFO 栈）**：`stack:new()`、`stack:push(st, val)`、`stack:pop(st)` $\rightarrow$ `{Stack<T>, Option<T>}`、`stack:peek(st)` $\rightarrow$ `Option<T>`、`stack:size(st)`、`stack:is_empty(st)`、`stack:to_list(st)`。

## 3. 保持冷静（Keep It Cool）：容器选型的三条黄金分水岭

1. **小配置属性用 `proplists` / `ordsets`，生产索引一律上 `Map` / `sets`**：`proplists` 线性扫描在 10 个开关以内很惬意，一旦拿去存几千个用户会话就会退化成 $O(N^2)$ CPU 杀手；需要去重字典时果断调用 `proplists:to_map(pl)` 升级为 `Map`。
2. **注意 `queue:pop` 与 `queue:out` 的返回元组顺序差异**：现代风格 `queue:pop(q)`（以及 `stack:pop(st)`）返回 **`{新容器, Option<元素>}`**；而兼容 Erlang 传统的 `queue:out(q)` / `out_r(q)` 返回 **`{Option<元素>, 新队列}`**。由于 Cel 拥有强静态类型检查，即便记反顺序也会在 `cel check` 阶段被当场揪出，绝不会带病上线！
3. **跨进程高频并发共享请交棒给第 26 章 `ETS`**：本章所有容器都是**零锁纯值容器**（归单个进程私有或通过消息零拷贝移交），若需要全节点几十个进程并发读写同一张大表，请使用第 26 章的 `ets` / `ordered_set_table`。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **复合结构体键零序列化损耗**：Erlang `maps` 虽然支持任意 Term 作键，但记录仍是无静态校验的元组；Cel `Map<RouteKey, i64>` 在编译期锁死键结构并走内容内联等价查找。
- **零异常崩溃的 `Option` / `Result` 容器边界**：Erlang `gb_trees:delete` 或 `maps:get` 在键不存在时直接抛 `badkey` 炸掉进程；Cel 明确划分了幂等的 `delete_any` / `get -> Option` 与可接 `?` 的 `delete -> Result` / `fetch -> Result`。

## 5. 完整可运行示例与 CLI 实验

`ch11_maps_sets_trees_and_queues.cer` 在一个自包含程序中串联了本章全部 8 种关联与树形容器的核心 CRUD 操作：

```cer
struct TaskMeta {
    id: u64,
    status: String = "pending",
    retries: u64 = 0,
}

struct RouteKey {
    method: String,
    path: String,
}

describe_stock(item: atom, stock: Map<atom, i64>): String ->
    case stock.get(item) of
        Some(0) -> "sold_out";
        Some(n) -> "in_stock(${n})";
        None -> "unlisted"
    end.

collect_gb_keys(it0: gb_trees::Iterator<i64, String>): Vec<i64> ->
    acc: Vec<i64> = vec:new(),
    cur = it0,
    while true {
        case gb_trees:next(cur) of
            Some({k, _, next_it}) ->
                acc.push(k),
                cur = next_it;
            None ->
                break
        end
    },
    acc.

main(): Result<String, String> ->
    m0 = TaskMeta { id: 7 },
    m1 = TaskMeta { status: "running", retries: m0.retries + 1, ..m0 },

    stock: Map<atom, i64> = #{'tea' => 0, 'coffee' => 3},
    stock.put('cocoa', 5),
    s_tea = describe_stock('tea', clone(stock)),
    s_water = describe_stock('water', stock),

    routes: Map<RouteKey, i64> = maps:new(),
    routes.put(RouteKey { method: "GET", path: "/tasks" }, 10),
    routes = maps:update_with(routes, RouteKey { method: "GET", path: "/tasks" }, |n| n + 5, 0),
    hits = maps:get_or(routes, RouteKey { method: "GET", path: "/tasks" }, 0),
    io:println("${m1.status}:${s_tea}/${s_water}:hits=${hits}"),

    props: Vec<{atom, String}> = vec_from([{'tag', "core"}, {'mode', "fast"}, {'tag', "otp"}]),
    all_tags = proplists:get_all_values(clone(props), 'tag'),
    mode = proplists:get_value(props, 'mode', "safe"),

    s_a = sets:from_list(vec_from(["db", "cache", "rpc"])),
    s_b = sets:from_list(vec_from(["cache", "rpc", "metrics"])),
    common_set = sets:intersection(s_a, s_b),
    os_a = ordsets:from_list(vec_from([30, 10, 20])),
    os_b = ordsets:add_element(ordsets:from_list(vec_from([20, 40])), 10),
    os_diff = ordsets:subtract(os_a, os_b),
    io:println("tags=${all_tags.len()},mode=${mode},common=${sets:size(common_set)},diff_first=${os_diff[0]}"),

    t0: gb_trees::Tree<i64, String> = gb_trees:empty(),
    t1 = gb_trees:enter(gb_trees:enter(gb_trees:enter(t0, 30, "low"), 10, "urgent"), 20, "normal"),
    t2 = gb_trees:delete_any(t1, 99),
    ordered_keys = collect_gb_keys(gb_trees:iterator(clone(t2))),
    empty_t1: tree::Tree<i64> = tree:new(),
    empty_t2: tree::Tree<i64> = tree:new(),
    empty_t3: tree::Tree<i64> = tree:new(),
    b_leaf = tree:node(5, empty_t1, empty_t2)?,
    b_root = tree:node(10, b_leaf, empty_t3)?,
    b_sum = tree:fold(b_root, 0, |acc: i64, v: i64| acc + v)?,

    q0: queue::Queue<i64> = queue:new(),
    q1 = queue:in_r(queue:in_back(queue:in_back(q0, 20), 30), 10),
    {front_opt, q2} = queue:out(q1),
    front_val = front_opt ?? -1,
    rear_val = queue:peek_r(q2) ?? -1,

    st0: stack::Stack<String> = stack:new(),
    st1 = stack:push(stack:push(st0, "step1"), "step2"),
    {_, top_opt} = stack:pop(st1),
    top_val = top_opt ?? "none",
    Ok("gb_first=${ordered_keys[0]},tree_sum=${b_sum},q=${front_val}..${rear_val},top=${top_val}").
```

运行验证：

```bash
cel check docs/tutorial/examples/ch11_maps_sets_trees_and_queues.cer --json
cel run docs/tutorial/examples/ch11_maps_sets_trees_and_queues.cer --no-io --json
```

核对输出与返回值：
- 第一行 `running:sold_out/unlisted:hits=15`：`..m0` 保留 ID 更新状态为 `"running"`；`stock.get` 精准区分零库存 `'tea'`（`sold_out`）与未上架 `'water'`（`unlisted`）；新鲜构造的复合结构体键 `RouteKey { method: "GET", path: "/tasks" }` 按内容命中 `10 + 5 = 15`；
- 第二行 `tags=2,mode=fast,common=2,diff_first=30`：`proplists` 捞出全部 2 个 `'tag'`，`sets` 交集算出 `{"cache", "rpc"}` 共 `2` 项，`ordsets` 差集 `[10, 20, 30] \ [10, 20, 40]` 剩 `[30]`；
- 返回值 `Ok("gb_first=10,tree_sum=15,q=10..30,top=step2")`：尽管按 `30, 10, 20` 乱序插入 `gb_trees`，游标首键依然是最小的 `10`；双端队列经 `in_back(20)`、`in_back(30)` 再由 `in_r(10)` 插到队首，出队首项为 `10`、队尾窥视为 `30`；`stack` 后进先出弹出 `"step2"`。

## 6. 动手推演挑战：双端队列首尾反转与 `gb_trees:delete` 严格删除

1. 如果把 `q1` 里的 `queue:in_r(..., 10)` 改成普通的队尾入队 `queue:in_back(..., 10)`，返回值里的 `q=10..30` 会变成多少？
2. 如果把 `gb_trees:delete_any(t1, 99)` 换成严格删除 `gb_trees:delete(t1, 99)?`，`main()` 的返回结果会发生什么变化？

<details>
<summary>核对推导</summary>

1. 变成 `q=20..10`！因为三个数字依次从队尾进入：`20` 在最前、`30` 在中间、`10` 在队尾，`queue:out` 取出队首 `20` 后，剩余队列 `[30, 10]` 的队尾 `peek_r` 就是 `10`。
2. `gb_trees:delete(t1, 99)` 要求键 `99` 必须存在，缺失时返回 `Err("gb_trees: key not found")`，经后缀 `?` 立即提前终止 `main()` 并原样返回该 `Err`——帮助你在必须严格配对删除的状态机中第一时间暴露账本不一致！

</details>
