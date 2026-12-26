# 第 09 章 · 数据容器百宝箱与二进制协议帧拆包

> **本章源码**：`docs/tutorial/examples/ch09_containers_and_binaries.cer`  
> **对标《Erlang 趣学指南》**：第 9 章（9.1–9.6 常用数据结构全景）+ 第 1.3 节位语法深化  
> **吸收现役课程**：原官网第 14 课 `stock_lookup.cer` + 第 15 课 `unicode_label.cer` + 第 20 课 `decode_frame.cer`

## 1. 故事引入：第一卷收官前，把趁手的兵器全部装进腰包

在推开并发世界的大门之前，我们还需要把日常业务开发最常打交道的五种数据容器一次理清：结构体增量更新、键值字典、先进先出队列、多语言 Unicode 文本测量，以及处理网络封包的杀手锏——**长度前缀二进制帧拆包与二进制推导式**。

很多工程事故就藏在这些看似不起眼的容器细节里：把“库存卖光变成 0”误判成“查无此商品”、按字符个数给包含中文和 Emoji 的消息预留网络缓冲区导致截断乱码、或者手写偏移量解析变长协议包时漏查边界引发越界崩溃。这一章我们用一套完整工具箱把这些隐患一扫而空。

## 2. 核心机制循序推导

### 2.1 默认字段与结构体展开更新语法 `..record`

在《Erlang 趣学指南》第 9.1 节中，Erlang 的记录（`#record{}`）本质上只是编译期语法糖——底层依然是个首元素为原子名的普通元组，一旦跨模块忘了重新编译头文件就会错位。

Cel 的 `struct` 是真正的一等静态类型，支持**字段默认值**与**不可变结构体展开更新（Struct Update Syntax `..old`）**：

```cer
struct TaskRecord {
    id: u64,
    status: String = "pending",
    attempts: u64 = 0
}

t0 = TaskRecord { id: 7 },
t1 = TaskRecord { status: "done", attempts: t0.attempts + 1, ..t0 }
```

`TaskRecord { id: 7 }` 自动填好默认的 `"pending"` 和 `0`；而 `..t0` 则声明“除我显式改写的 `status` 和 `attempts` 外，其余字段一律从 `t0` 搬过来”。当我们的主线任务结构体未来扩展到七八个字段时，状态流转代码依然只有清爽的一行。

### 2.2 容器选型地图：`Map`、`gb_trees`、`sets` 与双栈 `queue`

面对不同规模与访问模式的业务状态，标准库提供了清晰的容器分工：

| 标准库容器 | 核心内部结构与复杂度 | 最佳工程适用场景 |
| :--- | :--- | :--- |
| **`Map<K, V>`（`#{k => v}`）** | 紧凑哈希映射，均摊 $O(1)$ 点查与更新 | 绝大多数配置字典、任务索引表、库存与会话表 |
| **`gb_trees::Tree<K, V>`** | 平衡二叉搜索树，$O(\log N)$ 有序遍历 | 需要按键有序迭代或多历史版本结构共享的内存索引 |
| **`sets::Set<T>` / `ordsets`** | 哈希集合 vs 有序向量集合 | 去重成员检测、交并差集运算（小集合用 `ordsets`，大集合用 `sets`） |
| **`queue::Queue<T>`** | Okasaki 双栈队列（`incoming` + `outgoing`） | 均摊 $O(1)$ 严格先进先出（FIFO）等待队列（第 18 章进程池排队核心！） |

使用 `maps:get(stock, key)` 时，请养成用 `Option` 三分支精准语义匹配的习惯：**`Some(0)` 代表商品已上架但当前售罄（零库存），`Some(n)` 代表有现货，而 `None` 代表商品编码根本不存在**。绝不要用返回默认数字 `0` 去掩盖“键不存在”这一重要业务信号！

### 2.3 `String` 的两把尺子：线上字节预算 vs 屏幕显示字数

当一条标签写着 `"A猫"` 或 `"A🐱"` 时，它到底有多“长”？取决于你在问谁：
- **网卡与存储问的是 UTF-8 字节数**：调用 `string:length(label)`。英文字母 `'A'` 占 `1` 字节，汉字 `'猫'` 占 `3` 字节，猫咪表情 `'🐱'` 占 `4` 字节；
- **前端界面问的是人类肉眼看到的字符（字素簇 Grapheme Cluster）个数**：调用 `len(string:to_graphemes(label))`（或 `string:grapheme_length(label)`）。无论是 `"A猫"` 还是 `"A🐱"`，在人类眼里都是整整齐齐的 **`2` 个显示字符**！

把这两把尺子分开，网络分帧定长与 UI 截断就再也不会打架。

### 2.4 杀手锏：自描述二进制协议帧拆包与二进制推导式

看一眼网络通信最经典的长度前缀帧格式：`[1 字节版本号 = 1] [2 字节大端无符号载荷长度 size] [size 字节 UTF-8 载荷正文]`。

在 Cel 中，拆解并校验这帧报文只需短短 4 行，连一个下标计算都没有：

```cer
decode_frame(frame: Binary): Result<String, String> ->
    case frame of
        <<1, size:16/big, body:size/binary>> -> string:from_binary(body);
        _ -> Err("invalid frame")
    end.
```

细品 `<<1, size:16/big, body:size/binary>>` 在一行里自动为你干完的四件事：
1. 检查首字节版本必须等于 `1`；
2. 按网络字节序（大端 `/big`）读取 16 位长度绑定到 `size`；
3. 紧接着**动态使用刚刚读出的 `size`** 精确切出 `body:size/binary` 子二进制视图（基于 `CowBinary` 写时复制引用切片，零内存拷贝！）；
4. 因为模式到此结束，如果整帧实际字节数比 `1 + 2 + size` 多 1 字节或少 1 字节（半包截断），都会安全落入 `_ -> Err("invalid frame")`；只有帧边界分毫不差时，才把 `body` 交给 `string:from_binary` 校验 UTF-8 编码！

你甚至可以用**二进制推导式**原地转换字节流：`<<(b - 32) || <<b>> <= body>>` 从 `body` 中逐字节取出 `b`，把小写 ASCII 字母转为大写并直接流式组装成新 `Binary`！

## 3. 保持冷静（Keep It Cool）：恶意超大长度头与粘包流边界

在处理公网不可信字节流时，永远假设对端会发来畸形包：例如包头声明 `size = 65535`，但后面只跟了 3 个字节。得益于 Cel 二进制匹配器的受检游标算术（连 `u64::MAX` 溢出攻击都做了无溢出边界拦截），这类截断包绝不会引发内存越界，只会安静地走 `_` 兜底分支。

需要注意的区别是：
- 当你解析的是**已经按包切好的独立数据报**（如 UDP 包或 WebSocket 帧）时，用精确结束模式 `<<1, size:16/big, body:size/binary>>`；
- 当你解析的是**可能多包粘在一起的 TCP 字节流缓冲区**时，必须在末尾加上剩余流捕获段 `<<1, size:16/big, body:size/binary, rest/binary>>`，拆出一帧后把 `rest` 留给下一轮循环继续拆！

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **无需 `-record(task, {...})` 语法噪音**：直接 `task.status` 点号读写，配合 `..task` 展开更新，彻底告别 `#task.status` 序号技巧。
- **3×3 正交推导式**：Erlang 区分列表推导 `[X || X <- L]` 与二进制推导 `<< <<X>> || <<X>> <= B >>` 往往在混排时受限；Cel 支持从 `Vec`、`Map`、`Binary` 任意一种数据源推导生成任意一种目标容器。

## 5. 完整可运行示例与 CLI 实验

`ch09_containers_and_binaries.cer` 一气呵成地串联了结构体默认字段与 `..t0` 更新、`Map` 零库存辨析、`"A猫"` 字节数与字素簇对比、`queue` 双栈 FIFO 出队，以及二进制协议帧拆包、大写转换推导与重封装解码：

```cer
struct TaskRecord {
    id: u64,
    status: String = "pending",
    attempts: u64 = 0
}

describe_stock(key: atom, stock: Map<atom, i64>): String ->
    case maps:get(stock, key) of
        Some(0) -> "sold out";
        Some(_) -> "in stock";
        None -> "unknown item"
    end.

decode_frame(frame: Binary): Result<String, String> ->
    case frame of
        <<1, size:16/big, body:size/binary>> -> string:from_binary(body);
        _ -> Err("invalid frame")
    end.

main(): Result<String, String> ->
    t0 = TaskRecord { id: 7 },
    t1 = TaskRecord { status: "done", attempts: t0.attempts + 1, ..t0 },
    io:println(t1.status),
    stock: Map<atom, i64> = #{'tea' => 0, 'coffee' => 4},
    io:println(describe_stock('tea', clone(stock))),
    io:println(describe_stock('water', stock)),
    label = "A猫",
    io:println_u64(string:length(clone(label))),
    io:println_u64(len(string:to_graphemes(label))),
    q0: queue::Queue<u64> = queue:new(),
    q1 = queue:push(queue:push(q0, 10), 20),
    {_, first_out} = queue:pop(q1),
    io:println_u64(first_out ?? 0),
    raw = <<1, 2:16/big, "ok">>,
    upper_payload = case raw of
        <<ver, sz:16/big, body:sz/binary>> ->
            up = <<(b - 32) || <<b>> <= body>>,
            <<ver:8, sz:16/big, up/binary>>;
        _ -> <<>>
    end,
    decode_frame(upper_payload).
```

运行验证：

```bash
cel check docs/tutorial/examples/ch09_containers_and_binaries.cer --json
cel run docs/tutorial/examples/ch09_containers_and_binaries.cer --no-io --json
```

核对六行标准输出（`"done"`、`"sold out"`、`"unknown item"`、字节数 `4`、显示字符数 `2`、FIFO 队首元素 `10`）以及经二进制推导转大写后的帧解码返回值 `Ok("OK")`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<String,String>",
    "value": { "variant": "Ok", "value": "OK" }
  },
  "stdout": "done\nsold out\nunknown item\n4\n2\n10\n"
}
```

恭喜你完成第一卷的全部九章！从下一章起，我们将正式推开 C1M 轻量并发世界的大门。

## 6. 动手推演挑战：帧长度失配 vs 非法 UTF-8 载荷

直接修改 `main()` 最后一行传给 `decode_frame(...)` 的参数，分别传入下面两帧数据，**先预测哪一帧报结构错误、哪一帧报编码错误**：

1. `decode_frame(<<1, 3:16/big, "OK">>)`（头部声明 3 字节，实际只有 2 字节 `"OK"`）；
2. `decode_frame(<<1, 2:16/big, 255:8, 255:8>>)`（头部声明 2 字节，实际也是 2 字节，但内容是 `0xFF, 0xFF`）。

<details>
<summary>核对推导</summary>

1. 第一帧因实际剩余字节（2）不足头部声明的 `size`（3），在 `case frame of` 的位模式匹配层直接失配，落入兜底分支返回 `Err("invalid frame")`。
2. 第二帧版本号 `1` 和 2 字节长度完全吻合，成功拆出 `body = <<255, 255>>` 进入第一分支，随后在 `string:from_binary(body)` 校验 UTF-8 合法性时被拦截，返回 UTF-8 解码错误 `Err("invalid UTF-8 byte sequence")`——协议分帧故障与文本编码故障泾渭分明！

</details>
