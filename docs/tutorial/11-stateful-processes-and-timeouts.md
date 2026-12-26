# 第 11 章 · 有状态进程、超时与选择性接收的真相

> **本章源码**：`docs/tutorial/examples/ch11_fridge_and_timeouts.cer`  
> **对标《Erlang 趣学指南》**：第 11 章（11.1–11.4 多进程进阶与选择性接收）  
> **吸收现役课程**：原第 04 课核心状态隔离思想 + 原官网第 21 课 `correlated_replies.cer`

## 1. 故事引入：海豚只会耍嘴皮子，怎么造一台记住里面有什么菜的冰箱？

上一章的海豚进程虽然能常驻接信，但它没有记忆——不管你跟它聊过十句还是二十句，它每次醒来脑子里都是空白的。可在真实系统里，无论是存食材的冰箱、管账户余额的账本，还是我们主线里的**定时任务调度器**，都必须在一封又一封消息之间安全地保存并更新状态。

既然没有全局变量，状态该放在哪儿？答案简单得令人拍案叫绝：**直接放在尾递归循环函数的参数里！**

## 2. 核心机制循序推导

### 2.1 冰箱进程 `fridge_loop(food)` 与协议隐藏原则

看一台支持“存食物 `store`”和“取食物 `take`”的冰箱进程核心循环：

```cer
enum FridgeReply {
    Stored,
    Found(String),
    NotFound
}

fridge_loop(food: Vec<String>): void ->
    receive
        {from, req_ref, 'store', item} ->
            vec:push(food, item),
            from ! {as_ref(req_ref), FridgeReply::Stored},
            fridge_loop(food);
        {from, req_ref, 'take', target} ->
            if lists:member(clone(food), clone(target)) ->
                rest = lists:delete(food, clone(target)),
                from ! {as_ref(req_ref), FridgeReply::Found(target)},
                fridge_loop(rest)
            ; _ ->
                from ! {as_ref(req_ref), FridgeReply::NotFound},
                fridge_loop(food)
            end;
        'terminate' ->
            true
    end.
```

每次存进一块豆腐 `tofu`，我们更新 `food` 向量并把新向量传给下一轮 `fridge_loop(food)`；每次取走一块豆腐，就把删掉该项后的 `rest` 传给 `fridge_loop(rest)`。没有任何外部进程能把手伸进这台冰箱偷改列表——**每个进程实例都独立拥有自己的私有状态**（如果你派生两台冰箱 `f1` 和 `f2`，往 `f1` 存的豆腐绝不会出现在 `f2` 里）。

紧接着是《Erlang 趣学指南》第 11.1 节最重要的工程规矩：**永远不要让外部调用者手写原始底层消息元组！** 你应当导出干净的辅助函数 `send_store(fridge, "tofu")` 和 `send_take(fridge, "tofu")`，把 `{self(), req_ref, 'store', item}` 这种信封细节严密封装在模块内部。

### 2.2 三档 `after` 超时契约：拒绝永久死等

如果你不小心向一个假的或早已退出的 `Pid` 发了请求，然后写了一个不带 `after` 的裸 `receive` 等待回复，你的调用进程就会在信箱旁望眼欲穿地挂起到天荒地老！

Cel 的 C1M 调度器为 `receive ... after` 提供了精确优化的三档超时语义：

| 写法 | 底层运行时行为 | 典型工程用途 |
| :--- | :--- | :--- |
| **`after 'infinity'`**（或省略 `after`） | **零定时器开销**，编译期消去超时分支 | 常驻服务端主事件循环（没活干时安静休眠） |
| **`after 0`** | **零时间轮挂载**，非阻塞扫一眼信箱立即返回 | 排空残留杂音（Mailbox Flush）、非阻塞状态轮询 |
| **`after 1000`**（有限毫秒 `u64`） | 挂载至分层时间轮，命中消息后旧槽立即 $O(1)$ 回收 | 所有客户端 RPC 请求等待（超时必须兜底！） |

### 2.3 选择性接收的真相与 `Ref` 书签乱序收信

想象一个并发流水线场景：你向冰箱连续发出了两个异步请求——第一笔 `first_req` 取 `"tofu"`，第二笔 `second_req` 取 `"milk"`——但你的主逻辑想**先等待并检查第二笔 `"milk"` 的结果，回过头再领取第一笔 `"tofu"` 的结果**。

如果回信不带身份证，只写 `{'ok', item}`，先抵达的 `"tofu"` 就会张冠李戴地被当成 `"milk"` 领走！

为此，我们使用 `process:make_ref()` 生成全节点绝不重复的唯一请求引用 **`Ref`**，并在 `receive` 中用第 03 章学到的钉住模式 **`{^req_ref, ...}`** 精确点名领取：

```cer
first_req = send_take(fridge, "tofu"),
second_req = send_take(fridge, "milk"),
io:println(await_take(second_req)), // 先精准摘走 second_req ("missing")，first_req 安稳留在信箱里！
found = await_take(first_req),      // 再回头领走 first_req ("tofu")！
```

## 3. 保持冷静（Keep It Cool）：警惕 366 条垃圾消息撑爆选择性接收

《Erlang 趣学指南》第 11.4 节揭示过并发编程最隐蔽的性能断崖：**选择性接收的信箱积压陷阱**。

每次 `receive` 从信箱头部开始找匹配消息时，如果信箱最前面躺着 366 条你从来不去匹配清理的无用杂音消息（比如忘记退订的旧通知），那么一个没有优化的朴素接收循环每收一条新消息，都得把前面那 366 条垃圾重扫一遍，时间复杂度瞬间从 $O(1)$ 恶化为 $O(N^2)$，而且垃圾消息永远占着内存！

应对这套陷阱必须双管齐下：
1. **善用 `process:make_ref()` 书签快路径**：当你在发信前刚调用 `req_ref = process:make_ref()`、紧接着 `receive {^req_ref, ...}` 时，编译器与 C1M 运行时的 `recv_marks` 书签知道“这张 `Ref` 刚刚才诞生，在它诞生之前就已经躺在信箱里的陈年旧消息绝对不可能包含它”，从而直接**$O(1)$ 跳过所有历史积压消息**，只检查新抵达的信件！
2. **服务端常驻循环务必保留未知消息兜底分支**：对于长期运行的业务服务循环，务必配置 `_ ->` 兜底丢弃（或打一条警告日志），绝不让无人认领的野生消息在信箱头部筑墙。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **强类型回复枚举 `FridgeReply` + `^req_ref` 钉住匹配**：在 Erlang 中，如果不小心重用了已经绑定的变量名 `Ref = make_ref()`，编译器不会提醒你其实在做相等匹配；Cel 强制要求创建新引用写 `req_ref = process:make_ref()`、在接收端匹配该引用写 `{^req_ref, ...}`，配合代数枚举 `FridgeReply`，串包与漏分支同时绝迹。

## 5. 完整可运行示例与 CLI 实验

`ch11_fridge_and_timeouts.cer` 先故意往自己的信箱里塞入两条历史陈年噪声 `{'stale_noise', 1}` 和 `{'stale_noise', 2}`，随后启动冰箱存入 `"tofu"`，并发连发两笔取物请求并**故意倒序先领第二笔、再领第一笔**，最后用 `after 0` 把两条历史噪声打扫干净：

```cer
enum FridgeReply {
    Stored,
    Found(String),
    NotFound
}

as_ref(r: Ref): Ref -> r.

fridge_loop(food: Vec<String>): void ->
    receive
        {from, req_ref, 'store', item} ->
            vec:push(food, item),
            from ! {as_ref(req_ref), FridgeReply::Stored},
            fridge_loop(food);
        {from, req_ref, 'take', target} ->
            if lists:member(clone(food), clone(target)) ->
                rest = lists:delete(food, clone(target)),
                from ! {as_ref(req_ref), FridgeReply::Found(target)},
                fridge_loop(rest)
            ; _ ->
                from ! {as_ref(req_ref), FridgeReply::NotFound},
                fridge_loop(food)
            end;
        'terminate' ->
            true
    end.

send_store(fridge: Pid, item: String): Ref ->
    req_ref = process:make_ref(),
    fridge ! {self(), req_ref, 'store', item},
    req_ref.

send_take(fridge: Pid, item: String): Ref ->
    req_ref = process:make_ref(),
    fridge ! {self(), req_ref, 'take', item},
    req_ref.

await_take(req_ref: Ref): String ->
    receive
        {^req_ref, FridgeReply::Found(item)} -> item;
        {^req_ref, FridgeReply::NotFound} -> "missing";
        {^req_ref, FridgeReply::Stored} -> "stored"
    after 1000 ->
        "timeout"
    end.

main(): String ->
    me = self(),
    me ! {'stale_noise', 1},
    me ! {'stale_noise', 2},
    foods: Vec<String> = vec:new(),
    vec:push(foods, "baking_soda"),
    fridge = spawn(fn[foods: Vec<String>]() -> fridge_loop(foods) end),
    r_store = send_store(fridge, "tofu"),
    _ = receive {^r_store, FridgeReply::Stored} -> true after 1000 -> false end,
    first_req = send_take(fridge, "tofu"),
    second_req = send_take(fridge, "milk"),
    io:println(await_take(second_req)),
    found = await_take(first_req),
    fridge ! 'terminate',
    _ = receive {'stale_noise', n} -> n + 0 > 0 after 0 -> false end,
    _ = receive {'stale_noise', n} -> n + 0 > 0 after 0 -> false end,
    found.
```

运行验证：

```bash
cel check docs/tutorial/examples/ch11_fridge_and_timeouts.cer --json
cel run docs/tutorial/examples/ch11_fridge_and_timeouts.cer --no-io --json
```

实测结果：先等待的第二笔 `"milk"` 准确打印 `"missing"`，后领取的第一笔 `"tofu"` 毫发无损地返回 `"tofu"`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "String", "value": "tofu" },
  "stdout": "missing\n"
}
```

## 6. 动手推演挑战：连拿两次同一块豆腐与派生两台冰箱

1. 把 `second_req = send_take(fridge, "milk")` 也改成取 `"tofu"`（冰箱里总共只存过一块 `"tofu"`）。保持先 `await_take(second_req)`、后 `await_take(first_req)` 的领取顺序不变，猜猜哪一个会拿到 `"tofu"`，哪一个会拿到 `"missing"`？
2. 如果再 `spawn` 第二台冰箱 `other_fridge`，往 `other_fridge` 发 `send_take(other_fridge, "baking_soda")`，第一台 `fridge` 里的 `"baking_soda"` 会消失吗？

<details>
<summary>核对推导</summary>

1. **打印 `"missing"`，返回 `"tofu"`！** 这一点极其关键：结果的归属取决于**请求送进冰箱信箱被处理的先后顺序**，而不是调用方在本地先 `receive` 哪个 `Ref`！`first_req` 先发进冰箱信箱，因此冰箱先把唯一的 `"tofu"` 配给了 `first_req` 的回信；紧接着冰箱处理 `second_req` 时豆腐已经没了，只能给 `second_req` 回 `NotFound`。即使你先拆 `second_req` 的信封，里面装的依然是 `"missing"`。
2. 绝不会消失。每次 `spawn` 都拥有完全隔离的状态副本，只有持有对应 `Pid` 并发出消息才能改变那台实例的状态。

</details>
