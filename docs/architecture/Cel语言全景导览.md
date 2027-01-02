# 认识 Cel 语言：核心特性与编程模型导览

如果说[《为什么设计 Cel》](为什么设计Cel语言.md)回答的是工程经济学问题——**为什么高并发有状态服务需要一门同时省研发人力与省物理服务器账单的语言**，那么本文回答的就是工程师上手前最关心的技术问题：**Cel 语言究竟长什么样？它的类型、内存、并发与工具链是如何协同工作的？**

Cel 是一门**静态类型、无追踪式 GC、默认执行原生机器码的 Actor 编程语言**（源文件扩展名为 `.cer`）。它提取了 Erlang/OTP 历经三十年验证的并发容错精髓（轻量进程隔离、模式匹配、位语法、监督树与在线热升级），同时融合了现代系统语言的类型安全与确定性所有权内存管理，并通过内嵌 Tier-1 Cranelift JIT 在毫秒级编译时间内直接产出原生机器码。

## 一、一句话定位与四层架构基石

在深入语法细节前，可以用四层正交的架构基石建立对 Cel 的整体心智模型：

| 架构层次 | 核心机制 | 解决的工程痛点 |
| :--- | :--- | :--- |
| **语法与类型层** | 扁平模块直调 `mod:func()`、静态强类型、代数数据类型、泛型单态化、穷尽模式匹配与 `1..=64` bit 二进制位域 | 消除动态类型重构漏改分支的隐患，同时避免复杂头文件与样板代码 |
| **内存与异常层** | 无生命周期 `'a` 标注的确定性所有权、全程序只读借用推导（GFP）、写时复制（CoW）克隆消除、四段式 `try/catch/after` 与 `defer` | **零追踪式 GC 停顿与双倍空闲堆预留**，同时免去手动生命周期传染与异常写穿污染 |
| **并发与调度层** | 类型化 `actor` 与 C1M 无栈轻量进程（`~1 KB/进程`）、编译器织入 `<= 4,000` 步 Reductions 抢占、同核 `epoll` 直通 I/O 与 OTP 监督树 | 单进程故障绝对隔离，长计算不卡死短请求尾延迟，单机从容承载百万常驻有状态实体 |
| **工具链与演进层** | 单一 `cel` 可执行文件、毫秒级前端编译、KB 级字节码包（`.ccm/.cpl/.cps`）、Ed25519 签名热更新包（`.cpr`）、Rust NIF 与 Web Observer | 告别几十 GB 构建缓存与漫长链接等待，支持不停服带状态热升级与实时线上自省 |

## 二、模块、函数与现代函数式语法

### 1. 扁平模块与免导入跨模块调用

每个 `.cer` 文件对应一个扁平唯一的模块名（默认取文件名，也可显式声明 `module gateway.`），通过 `export [...]` 清晰列出对外公开的类型与 `函数名/参数个数`。跨模块调用无需在文件顶部堆砌冗长的导入列表，直接使用 `模块:函数(...)`、`模块::类型` 或 `?模块::宏` 即可：

```cer
module pricing.
export [Quote, final_price/2].

struct Quote {
    sku: String,
    cents: u64,
    vip: bool = false
}

discount_rate(true): u64 -> 85;
discount_rate(false): u64 -> 100.

final_price(q: Quote, tax_bps: u64): u64 ->
    discounted = (q.cents * discount_rate(q.vip)) / 100,
    discounted + (discounted * tax_bps) / 10000.
```

Cel 统一采用层次分明的 Erlang 风格标点：函数体以 `->` 引导，**顺序步骤用逗号 `,` 串联，并列模式子句用分号 `;` 分隔，顶层定义以句点 `.` 收尾**，最后一个表达式的值即为返回值。工具链同时内置 `cel fmt`，保证跨团队代码风格高度一致。

### 2. 多子句模式匹配、守卫与 O(1) 常量表分派

在 Cel 中，数据结构拆解可以直接写在函数头或 `case` 分支中，支持字面量、区间、`A | B` 或模式、`x @ Pat` 整值绑定以及 `when` 守卫表达式，并可配合 `|>`（首参数管道）与 `|>>`（末参数管道）写出清晰的数据变换流水线：

```cer
classify_code(200): atom -> 'ok';
classify_code(201 | 204): atom -> 'created_or_empty';
classify_code(code: u64) when code >= 400 andalso code < 500: atom -> 'client_error';
classify_code(code: u64) when code >= 500: atom -> 'server_error';
classify_code(_): atom -> 'other'.
```

这套写法不仅直观，而且在编译器底层经过了深度特化：

- **穷尽性与可达性静态证明**：枚举或结构化分支漏写任何一种可能，编译期直接给出缺失模式诊断；
- **零顺序扫描开销**：当多子句匹配大型路由表或配置常量时，MIR 编译器会自动将其提取为 **`O(1)` 只读常量查找表（`ConstTable`，单次查表仅 `~3 ns`）** 或 `O(log₂ N)` 二分决策树。

### 3. 寄存器级二进制位域与零拷贝协议解析

针对私有游戏协议、物联网报文与七层网关帧解析，Cel 原生支持整字节边界内 `1..=64` bit 任意位宽的有符号/无符号位域、大小端修饰符以及 `utf8` / `utf16` / `utf32` 码点匹配：

```cer
enum Frame {
    Packet({ opcode: u64, seq: u64, payload: Binary }),
    Incomplete
}

decode_frame(buf: Binary): {Frame, Binary} ->
    case buf of
        <<1:1, _rsv:3, opcode:4, body_len:24/big, seq:32/big, body:body_len/binary, rest/binary>> ->
            {Frame::Packet({ opcode: opcode, seq: seq, payload: body }), rest};
        _ ->
            {Frame::Incomplete, buf}
    end.
```

与动态虚拟机在运行时解释位匹配指令不同，Cel 将位域拆包直接降级为**纯寄存器移位与掩码机器指令**；`<= 23` 字节的短二进制串直接在栈槽内联（零堆分配），而 `body` 与 `rest` 则基于五态 `CowBinary` 共享同一块底层引用计数内存切片，拆包全程零字节深拷贝。

## 三、静态类型、确定性所有权与异常处理

### 1. 代数数据类型、泛型单态化与静态 Trait

Cel 拥有完整的代数数据类型体系：`struct` 支持字段默认值与 `Config { port: 9000, ..base }` 结构体更新语法；泛型 `enum`（如标准库内置的 `Option<T>` 与 `Result<T, E>`）彻底消除了空指针异常。

泛型函数、泛型容器与 `trait` 约束在编译期执行**封闭世界单态化（Monomorphization）与静态连贯分发**：运行期既没有装箱（Boxing）指针间接跳转，也没有虚函数表（vtable）开销。当业务需要跨节点动态反射或混合异构键值时，又可以显式使用受控的动态纯数据类型 `Term`（配套 UCT v1 二进制序列化格式）。

### 2. 免生命周期标注的所有权与写时复制消除

Cel 之所以能做到**无追踪式 GC 且百万进程内存不到 1 GB**，核心在于编译期分层所有权体系：

1. **逻辑值语义，零 `'a` 生命周期传染**：在 `.cer` 源码中没有任何 `&'a mut T` 生命周期参数；修改嵌套结构体或跨异步边界传值时，永远不会触发连环签名重写。
2. **全程序自动借用推导（GFP）与末次使用克隆消除**：编译器自动分析函数对参数是否仅作只读访问（自动降级为寄存器只读借用），并在值最后一次使用的位置自动消除冗余 `clone`，把物理对象原地移交或原地复用（如 `Vec` 越界消除与 `CowBinary` 尾部追加原地扩容）。
3. **异常边感知的 CoW 快照隔离**：当持久化有序 `Map`、`Vec` 或二进制切片跨越异常捕获边界时，JIT 控制流图（含 `fault_target` 异常边）严格保证旧快照不被半截原地写穿。

### 3. 错误传播、四段式 try/catch/after 与抗崩溃 defer

Cel 区分“可预期的业务分支错误”与“非局部故障/清理”：

- **轻量错误传播（`?` 与 `??`）**：对返回 `Result<T, E>` 或 `Option<T>` 的调用，后缀 `?` 在失败时自动提早返回错误，`opt ?? fallback` 提供零样板默认值解包；
- **Erlang 四段式 `try ... of ... catch ... after ... end` 与 `defer`**：支持 `'error'`、`'exit'`、`'throw'` 三元异常类别匹配、按需捕获 `:Stack` 异步/同步混合调用栈，以及严格按后进先出（LIFO）顺序执行的 `defer { ... }` 作用域清理守卫：

```cer
read_header_line(addr: String): Result<Binary, String> ->
    sock = tcp:connect_timeout(addr, 1000)?,
    defer { _ = tcp:close(sock) },
    try tcp:recv_packet_timeout(sock, tcp::Packet::Line, 4096, 1000) of
        Ok(Some(line)) -> Ok(line);
        Ok(None) -> Err("eof");
        Err(reason) -> Err(reason)
    catch
        'throw':tag -> Err("aborted:${cel:atom_to_string(tag)}");
        Class:Reason:_Stack -> Err("${cel:atom_to_string(Class)}:${cel:atom_to_string(Reason)}")
    end.
```

## 四、C1M 轻量并发、OTP 监督树与进程外共享表

### 1. 类型化 Actor 与 C1M 轻量进程双编程范式

Cel 同时提供两种无缝互通的并发抽象，既满足强类型微服务契约，又保留 Erlang 原汁原味的轻量进程弹性：

- **声明式强类型 `actor`**：将私有 `state` 与消息处理入口封装在一起，编译期校验每条 `call` / `send` / `request` 消息载荷与返回类型，配合 24 字节不透明 `Ref` 与双入侵链 `RefMailbox` 实现 **O(1) 选择性接收**（即使邮箱积压上万条无关通知，等待特定 RPC 回复也无需线性扫描邮箱）：

```cer
actor QuotaGuard {
    state { used: u64 = 0, limit: u64 = 1000 }

    Acquire(cost: u64): Result<u64, atom> ->
        if state.used + cost > state.limit ->
            Err('quota_exceeded');
        _ ->
            state.used += cost,
            Ok(state.limit - state.used)
        end.

    Reset() ->
        state.used = 0.
}
```

- **C1M 无栈轻量进程（`process` 模块）**：每个进程仅占独立的 `320 B` 缓存行隔离 `ProcessSlot` 与紧凑帧堆，支持 `process:spawn_link/1`、`spawn_monitor/1`、`trap_exit/1`、`hibernate/0` 与原子注册表 `register/2`。单节点实测驻留 **100 万个有状态进程峰值物理内存仅约 `0.94 GiB`（约 `1,005 B/进程`）**，第 100 万号进程消息往返延迟低至亚微秒级。

### 2. 微秒级 Reductions 抢占与无着色异步 I/O

在 Cel 中，**没有任何 `async` / `await` 关键字污染函数签名**。当函数内部调用 `tcp:recv`、`timer:sleep` 或等待消息时，编译器自动推导挂起点并生成无栈可恢复 JIT 状态机：挂起瞬间仅保存活跃寄存器槽并立即释放当前工作线程去调度其他就绪进程。

同时，JIT 在所有循环回边（含 `try/catch` 重试环）自动织入极低开销的 **Reductions 计数检查（每时间片 `<= 4,000` 步）**。哪怕某个进程陷入密集的寻路或序列化计算，也会在微秒级安全点公平让出核心，彻底杜绝协作式协程常见的“单请求卡死整核尾延迟”。

### 3. 声明式监督树与分片共享内存表

围绕“任其崩溃、分层自愈”的容错哲学，标准库原生提供 `supervisor`（`OneForOne`、`OneForAll`、`RestForOne` 重启策略与窗口限流）、`gen_server`、`gen_statem` 与 `application` DAG 生命周期编排。

对于需要跨成千上万个进程高频共读共写的热点状态，Cel 内置了自适应分片的**进程外共享内存表体系**，免去同机重复拷贝与外部缓存网络往返：

- **`ets` 与 `ordered_set_table`**：支持键范围动态分区 `BTreeMap`、版本化 CAS 条件更新与原子计数器；
- **`cache_table`**：内置毫秒级 TTL 过期与 O(1) 采样近似 LRU 淘汰的高并发进程内缓存；
- **`zset_table`**：基于 56 字节父链顺序统计树（Order-Statistic Treap）与哈希双索引的实时排行榜表；
- **`glock` 与 `persistent_term`**：`glock` 提供自动按槽排序的免死锁多键事务锁；`persistent_term` 提供全局配置与路由表的零拷贝、零引用计数极速热读。

## 五、单二进制工具链、在线热升级与宿主互操作

### 1. 从交互式 Shell 到四种交付制品

整个编译器前端、Cranelift JIT 运行时、测试框架、格式化器、LSP 语言服务、文档生成器与内置标准库全部打包在**单个 `cel` 可执行文件**中：

- **即编即跑与交互调试**：`cel run` 直接以机器码执行源码，`cel shell` 提供支持类型推导、模块热重载与在线连接节点的交互式工作台，`cel test` 多线程并行运行断言与属性测试；
- **四种极轻量构建制品**（通常仅数十至数百 KB）：
  1. `cbin/*.ccm`：增量预编译模块字节码（亦可在运行期通过内置 `compile` + `code:atomic_load` 在纯内存中批量拓扑编译并原子切换）；
  2. `dist/*.cpl`：跨平台单文件便携模块包；
  3. `dist/*.cps`：单文件可直接运行脚本包（`escriptize`）；
  4. `*.cpr`：带 Ed25519 数字签名与版本元数据的生产热发布包。

### 2. 带状态热代码升级、Rust NIF 与 Web Observer

- **带状态平滑热升级**：Actor 状态声明支持 `reserved` 槽位保留、默认值补齐与 `code_change` 状态迁移钩子；节点在验证 `.cpr` 签名与兼容性后，于安全的回合边界原子迁移在线实例状态，在途连接与会话不断线。
- **Rust 原生扩展与双向嵌入**：需要调用底层 C/Rust 专用硬件或算法库时，在 `cel.config` 声明 `{nifs, [...]}` 即可通过 `cel-nif` 编写原生扩展并在 `.cer` 中像普通模块一样调用；反之，Rust 宿主程序也可通过 `cel-eval` 嵌入受沙箱预算（内存、时间、I/O 根目录、Port 白名单）严格约束的 Cel 运行域。
- **内置 Web Observer**：无需额外部署监控代理，启动时加上 `--observer` 或在 Shell 中调用 `observer:start(0)`，即可在浏览器实时检视各调度核负载、进程邮箱深度、内存分配账本、共享表占用与监督树拓扑。

## 六、下一步阅读路径

- **看懂三层标准库与官方生态怎么选型**：阅读[《Cel 标准库与官方生态全景：三层服务端组件矩阵》](Cel标准库与生态全景.md)，了解 90 个内置模块、`eWSrv`/`eWCli`/`eNet`/`eLog`/`gTimer`/`eSync` 六大生产库与 `e-asi` 官方纯 `.cer` 组件矩阵；
- **动手创建第一个工程**：前往[《快速开始与工程工具》](../guide/README.md)与[《命令行参考》](../guide/cli.md)；
- **查阅完整语法与运行时契约**：查阅[《.cer 语言参考》](../language/语言参考.md)、[《语义契约》](../language/语义契约.md)与[《Actor、监督与请求》](../services/actor.md)。
