# Cel 系统设计与底层实现原理

本目录面向希望深入理解 Cel 编译器、运行时、基础数据结构与并发基础设施实现细节的开发者。除显式标注为 `[目标架构规范]` 的下一代演进设计外，每篇文档均严格对应仓库中的真实源码实现，并与偏宏观概览的 [架构与设计索引](../architecture/README.md) 互为补充。

## 一、基础数据结构与值表示

| 文档 | 核心主题 |
| --- | --- |
| [值表示与聚合类型实现](values-and-aggregates.md) | 标量、Tuple、Struct、Enum（Sum Type）内存布局、`Atom` 驻留表、`Heap<T>` 句柄与 VM/JIT 值桥 |
| [Map（持久化有序 Map）底层实现](ordered-map.md) | 三档自适应存储、8 路持久化基数树（CoW）、开放寻址 + Fenwick Tree 序索引、JIT Arena 扁平特化 |
| [序列与字节容器实现](sequences-and-bytes.md) | `List<T>` 推导、`Vec<T>` 扁平槽与越界消除、`String` 带标签句柄、`CowBinary` 五态视图与尾部追加 |

## 二、语言核心机制与编译器原理

| 文档 | 核心主题 |
| --- | --- |
| [模式匹配与多子句函数实现原理](pattern-matching.md) | 前端列表/记录/序列模式降级、多子句与守卫求值、常量表提取（直查数组/哈希表）、`receive ... of` 选择器编译 |
| [二进制动态位段与零分配广义推导式编译器架构设计 `[目标架构规范]`](binary-bit-segments-and-comprehensions-design.md) | `:(expr)` 受检动态长度表达式与动态整数位宽、静态类型驱动省略 `/binary`、单遍标量字节游标零分配推导、目标缓冲直写与寄存器级亚字节（1..=64b）位流累加器 |
| [所有权、借用检查与 Clone 消除原理](ownership-and-borrowing.md) | AST 部分移动检查、MIR `borrow_shadow` 审计、`Adopt`/`Retain` RC 计划、`UCOW` 边界冻结、逆向活跃性 Clone 消除 |
| [所有权内存安全加固与只读借用免 Clone 系统设计 `[目标架构规范]`](ownership-safety-and-clone-ergonomics-design.md) | 3 类 Arena 句柄静默串改漏洞根因修复、`VectorPlan` 投影根与入参别名唯一性守卫、移除 `READONLY_STD_PREFIXES` 的全程序单调不动点只读参数推导、根冻结只读 `case` 免 `clone` 机制 |
| [进程内零开销 `try / catch / after` 与抗崩溃 `defer` 系统设计与实现](try-catch-after-and-defer-design.md) | Erlang 四段式异常语义闭合、`defer` 至 `try ... after` 同源归一、`BasicBlock.fault_target` CoW 别名唯一性与活跃期保护、`CodeImage.site_fault_resume` 零内存膨胀跨挂起帧展开、Cranelift 零开销状态码着陆与惰性堆栈轨迹 |
| [泛型单态化、Trait 分发与尾调用优化](generics-traits-and-tail-calls.md) | 封闭世界单态化、128 位 FNV-1a 实例命名、Trait 静态选择与关联类型投影、Kosaraju SCC 互尾递归、MIR 小助手内联 |

## 三、Actor 运行时与并发执行原理

| 文档 | 核心主题 |
| --- | --- |
| [百万级 Erlang-on-Cel Actor 运行时与编译器系统设计 `[目标架构规范]`](erlang-actor-c1m-architecture.md) | `spawn` 与 `gen_server` 单态化展开、`'kill'` $\rightarrow$ `'killed'` 去中心化信号、28-bit 代次 `Pid` 分页表、320B 缓存行隔离 PCB（内嵌哨兵与 128B 帧）、双槽书签无锁邮箱、Per-Worker 双分层时间轮与 4000 Reductions 公平调度 |
| [Erlang/OTP 经典设计哲学吸收与 Cel 可靠性及分布式演进系统设计 `[目标架构规范]`](erlang-otp-architecture-lessons.md) | SASL 级结构化崩溃报告与 `sys`/`tcp` 打通 C1M `Pid`、单态化 `dynamic_supervisor` 与 `Shutdown::Infinity`、错误内核 `RejectSender` 非致命过载防线、编译器 `pure` 净/脏模块门禁与 `--opt-info` 零悬崖诊断、纪元感知 `NodeUp`/`NodeDown`、四阶段 `Probating` 可逆热升级与会话脱水休眠 |
| [Actor 消息收发、邮箱与寻址全链路](actor-messaging.md) | 无锁分段分页 `ActorDirectory`、无锁链式 MPSC 邮箱与无 ABA 节点回收、本地直达与标量叶子、`RefMailbox` O(1) 选择性接收 |
| [调度器、可恢复执行与时间片抢占](scheduler-and-resumable-jit.md) | Work-Stealing 分片注入器与 Dekker 位图唤醒、无栈异步 MIR、`owned_async` 帧、Cranelift 可恢复 JIT 与 Funded 标量循环 |
| [等待登记表、取消竞争与分层时间轮定时器](wait-registry-and-timers.md) | 256 分片 `WaitRegistry` 唯一赢家状态机、4 级 64 槽位图时间轮、多 Worker 分片 64 额度租约与 Windows 高分辨率 Parker |

## 四、共享存储、内存管理、网络传输与构建分发

| 文档 | 核心主题 |
| --- | --- |
| [打包、分发与构建产物系统设计 `[目标架构规范]`](packaging-and-distribution-architecture.md) | 单一 `cel` 主程序发行瘦身、两级官方库机制（`std/*.ccm` 内嵌 + 外置功能目录编译至 `lib/<feature>/cbin` 并按相对路径自动 `code:add_pathz`）、`CCM2` 分级调试二进制 IR、`CPL2`/`CPS2` 归档、`CELX1` 自克隆单文件可执行封装及 `.cpr` 统一签名契约 |
| [共享表与资源槽目录底层实现](shared-tables-and-slot-dir.md) | 64K 分页代次 `SlotDirectory`、24B `SmallBytes`、`OrderedSet` 动态分区、`CacheTable` 采样 LRU、`ZSet` 56B 父链 Treap、`Bag` 三态自晋升 |
| [内存分配、逻辑内存计量与代码映像生命周期](memory-and-code-lifetime.md) | 512 KiB MiMalloc/System 分流、`BufferPool`、原生段 `Meter` 与失败防泄漏、`CodeImage` 钉住与 `epoch` 防 ABA 热更新卸载 |
| [分布式 Wire 协议、Reactor 向量写与信用流控](distributed-wire-and-flow-control.md) | `CELVAL01/02` 逻辑值编码、`CELACT06` 零新分配编解码、`CELPHL03` 握手、`mio` Reactor 空闲直写、双向累积信用流控 |
| [内置跨平台文件监听（`std.fs_watch`）与 `stdlib/eSync` 标准库化设计与实现](fs-watch-and-esync-design.md) | C1M 零阻塞文件监听协议与 `ProcFsWatchBridge`、内核级 `.git`/`.svn`/`.idea` 噪声目录剪枝与多维文件过滤、不支持平台/受限容器启动诊断与 `PollWatcher` 内容比对回退、零 `--allow-port` 原生热更引擎 `stdlib/eSync` |

## 五、全栈自举旗舰应用与生态参考架构

| 文档 | 核心主题 |
| --- | --- |
| [Cel 官方社区论坛（`examples/cel-forum`）全栈自举系统架构设计 `[目标架构规范]`](cel-forum-architecture.md) | 对标 Erlang Forums 6 大核心版块与信任等级/Wiki/Solved 问答闭环、`ForumRootSup`（`RestForOne`）洋葱监督树、`disk_log` WAL + `dets` 零自定义原子落盘与 8 张大端序并发共享表（`ordered_set`/`bag`/`zset`/`cache`/`ets`）、PBKDF2+CSRF+滑动限流、REST+`std::ws`+`pg` 实时推送及复用 `CelCode`/`CelEditor` 帖内一键沙箱运行的零依赖 TS 前端 |
