"use strict";
(() => {
    const text = (zh, en) => ({ zh, en });
    const source = (key, zh, en) => ({ key, label: text(zh, en) });
    window.CelReading = [
        {
            id: "why-cel",
            group: "design",
            title: text("为什么还要从头设计 Cel 语言，它能帮团队省下哪些研发与物理服务器成本？", "Why build Cel from scratch, and how does it cut both engineering and physical server costs?"),
            summary: text("对照 Erlang、Go 与 Rust 的工程取舍，解析 Cel 如何兼顾敏捷语法与长期易维护扩展性、毫秒级编译与极低磁盘占用，并凭借原生级 CPU 吞吐与无 GC 高密度内存布局显著降低研发成本与物理服务器租用账单。", "Compare the engineering trade-offs of Erlang, Go, and Rust, and examine how Cel combines maintainable syntax, millisecond builds, and tiny artifacts with native CPU throughput and GC-free memory density to lower both engineering and physical server rental bills."),
            sources: [
                source("why-cel", "为什么设计 Cel：打破高并发服务端开发的“不可能三角”", "Why Cel: Breaking the Stateful Backend Trilemma")
            ]
        },
        {
            id: "language-overview",
            group: "design",
            title: text("Cel 语言的核心语法、类型所有权与 C1M 并发模型是如何协同工作的？", "How do Cel’s syntax, ownership model, and C1M actor concurrency fit together?"),
            summary: text("用十分钟建立对 Cel 的完整心智模型：从扁平模块直调、O(1) 常量表模式匹配与寄存器级二进制位域，到免生命周期标注的确定性所有权、四段式 try/catch/after、C1M 轻量进程及签名热升级。", "Build a ten-minute mental model of Cel: flat module calls, O(1) lookup-table pattern matching, register-level bitfields, lifetime-free deterministic ownership, four-part try/catch/after, C1M lightweight concurrency, and signed live upgrades."),
            sources: [
                source("language-overview", "认识 Cel 语言：核心特性与编程模型导览", "What Is Cel: Language Tour and Programming Model")
            ]
        },
        {
            id: "ecosystem-overview",
            group: "guides",
            title: text("开发网关、游戏服或有状态服务时，Cel 有哪些标准库与官方生态组件可直接组合？", "Which built-in libraries and official ecosystem packages can I combine for gateways, game servers, and stateful backends?"),
            summary: text("按三层架构梳理 90 个内置标准库模块（含跨平台内核剪枝文件监听 fs_watch）、stdlib 下六大零回退高吞吐生产库（eWSrv、eWCli、eNet、eLog、gTimer、eSync），以及 e-asi 组织下 10 大纯 .cer 官方工程组件（五语言协议编译器、九目标配表编译器、MySQL/PostgreSQL 异步驱动、ACID 回写缓存与寻路/排行榜引擎）。", "Navigate Cel’s three-tier stack: 90 built-in standard library modules (including kernel-pruned fs_watch), six zero-fallback Tier-2 production frameworks (eWSrv, eWCli, eNet, eLog, gTimer, eSync), and 10 official pure-.cer e-asi packages covering protocol/config compilers, MySQL/PostgreSQL drivers, ACID write-back caching, and gameplay engines."),
            sources: [
                source("ecosystem-overview", "Cel 标准库与官方生态全景：三层服务端组件矩阵", "Cel Standard Library and Ecosystem: The Three-Tier Backend Stack")
            ]
        },
        {
            id: "first-project",
            group: "guides",
            title: text("怎样从 Shell 里的一行代码走到第一个项目？", "How do I turn a shell experiment into a project?"),
            summary: text("在 cel shell 中给变量赋值，改一个输入就能重做同一次计算。把规则写进文件后，用 cel new 创建项目，跟着示例找到 cel.config 声明的入口，再用 check 和 run-project 核对类型与返回值。", "Bind a value in cel shell and change an input to repeat the calculation in the same session. To keep the rule in a file, create a project with cel new, find its entry module in cel.config, then use check and run-project to verify its types and result."),
            sources: [
                source("project-guide", "创建项目与配置入口", "Create a project and set its entry point"),
                source("project-test-drive", "实作：为请求预算写边界测试", "Write boundary tests for a request budget"),
                source("language-reference", ".cer 语法与语言参考", ".cer syntax and language reference"),
                source("cli", "Cel 命令与参数", "Cel commands and options"),
                source("shell", "Shell 会话与模块加载", "Shell sessions and module loading")
            ]
        },
        {
            id: "requests-supervision",
            group: "guides",
            title: text("多个 Actor 都在处理请求，应该等谁的回复？", "Which reply should I wait for?"),
            summary: text("调用方可以用 call 等一个结果，也可以先用 request 发出多个请求，再按 Ref 等待指定回复。一次等待超时后，回复仍有可能到达。若 Worker 异常退出，由监督者启动替代实例，调用方需要重新取得它的引用。", "Use call for a single reply, or issue several requests and keep each Ref to select the reply you need. A reply can still arrive after a wait times out. If supervision replaces a failed worker, obtain a fresh reference to the new instance."),
            sources: [
                source("actor-guide", "Actor 消息、监督与停机", "Actor messages, supervision and shutdown"),
                source("selective-receive", "Ref、超时与选择性接收", "Refs, timeouts and selective receive")
            ]
        },
        {
            id: "network-observer",
            group: "guides",
            title: text("TCP 服务在等数据，还是请求正在邮箱里排队？", "Is the service waiting for bytes or for a turn in the mailbox?"),
            summary: text("TCP 连接传输连续字节，行协议需要收到完整一行，处理器才读得到这条请求。在本机运行服务后，可打开 Observer 对照连接、邮箱和调度状态，判断请求停在哪一步。监控页按需采样，翻页时服务仍在运行。", "TCP delivers a stream of bytes. With a line protocol, the reader waits for a complete line before dispatching the request. Open Observer on your local service to compare connections, mailboxes and scheduler activity, bearing in mind that each page samples a running system."),
            sources: [
                source("network-guide", "网络服务、连接与节点", "Network services, connections and nodes"),
                source("observer", "启动 Observer 与读取指标", "Start Observer and inspect its metrics"),
                source("observer-incident", "实作：区分邮箱积压与 Worker 重启", "Distinguish a mailbox backlog from a worker restart")
            ]
        },
        {
            id: "connections-and-draining",
            group: "guides",
            title: text("谁持有连接，停机时谁负责收尾？", "Who owns a connection, and who closes it during shutdown?"),
            summary: text("入站服务把已接受的连接交给 Worker，关闭监听后仍让已开始的完整请求写回。出站连接池发放带 token 的租约，分别限制读写等待，在归还租约后关闭连接。两份示例都附有可在本机运行的 TCP 检查。", "The inbound service hands accepted sockets to workers and lets complete requests finish writing after the listener closes. The outbound pool issues leases with tokens, sets separate read and write deadlines, and drains as leases return. Both examples include a local TCP smoke test."),
            sources: [
                source("service-lifecycle", "入站连接移交与优雅停机", "Hand off inbound sockets and drain requests"),
                source("supervised-pool", "构建有界的受监督连接池", "Build a bounded, supervised connection pool")
            ]
        },
        {
            id: "build-release",
            group: "guides",
            title: text("服务要首次交付，还是要给运行中的 Actor 换版本？", "Am I shipping an application or updating a live actor?"),
            summary: text("本地验证过的项目可以打成 .cps，用目标机上的 Cel 启动。同步程序也可以为特定平台构建独立可执行文件。给运行中的 Actor 换版本时，按签名发布流程核对入口、状态迁移与发布计数器，再观察新旧请求的完成情况。", "Package a tested project as a .cps script to run with Cel on another machine, or build a standalone executable for a supported synchronous program and target. To update a live actor, follow the signed release procedure, check its entry point, state migration and release counter, then verify requests that span the switch."),
            sources: [
                source("deploy-guide", "运行方式与交付制品", "Execution modes and deployment artifacts"),
                source("hot-update", "签名发布、迁移与热更新", "Signed releases, migration and live updates"),
                source("toolchain-distribution", "构建并校验 Windows 与 Linux 工具链发行包", "Build and verify Windows and Linux toolchain distributions")
            ]
        },
        {
            id: "stdlib-results",
            group: "guides",
            title: text("一次读取返回空值，是收到了空包，还是对端已经关闭？", "Did the peer send an empty packet or close the connection?"),
            summary: text("读行或读帧得到的 Result<Option<Binary>, String> 能分别表达收到数据、正常 EOF 和读取失败，空包仍然是 Some。查阅模块时，还要核对超时参数的单位、最大字节数，以及关闭后句柄是否仍可使用。", "A framed read returns Result<Option<Binary>, String>. Some can carry an empty packet, None denotes a clean end of stream, and Err reports a failed read. Check the module contract for timeout units, the byte limit and what happens to the handle on close."),
            sources: [source("stdlib-conventions", "标准库的结果、单位与资源约定", "Standard library results, units and resource lifetimes")]
        },
        {
            id: "host-integration",
            group: "guides",
            title: text("由 Rust 调用 Cel，还是让 Cel 调用已有的原生库？", "Should Rust host Cel, or should Cel call my native library?"),
            summary: text("Rust 应用要执行 Cel 源码时，可用 cel-eval 指定入口模式、运行预算和宿主能力。Cel 服务要调用本机库时，可用 NIF 接入受信任的扩展。NIF 与宿主共享进程，部署时需匹配平台和 ABI，并按接口约定释放返回的缓冲区。", "A Rust application can use cel-eval to run Cel source with a chosen entry mode, execution limits and host capabilities. A Cel service can call trusted native code through a NIF. That extension shares the host process, so match the platform and ABI and follow the contract for releasing returned buffers."),
            sources: [source("embedding", "Rust 宿主、原生扩展与 C ABI", "Rust hosts, native extensions and the C ABI")]
        },
        {
            id: "ownership",
            group: "design",
            title: text("把一段数据发给 Actor 后，还能继续使用它吗？", "Can I keep using a value after passing it to an actor?"),
            summary: text("把拥有型值交给需要所有权的参数后，继续使用旧绑定会触发所有权诊断。要保留独立的逻辑值，可以显式调用 clone。读类型规则能判断一次调用会移动还是借用数据，读 Actor 所有权说明则能分清消息中传递的值、实例私有状态和只在所属运行域有效的资源句柄。", "Passing an owned value to a consuming parameter moves it. Use clone when the sender needs an independent logical value. The type rules explain moves and borrows, while the actor ownership guide traces message values, instance-private state and resource handles tied to a runtime domain."),
            sources: [
                source("semantics", "类型、求值与所有权规则", "Types, evaluation and ownership rules"),
                source("ownership", "跨 Actor 传值与资源回收", "Passing values between actors and reclaiming resources")
            ]
        },
        {
            id: "compiler-backends",
            group: "design",
            title: text("同一份源码如何在受管运行时和独立程序中执行？", "How does one source program reach different execution targets?"),
            summary: text("编译器链接模块，检查类型、所有权和挂起位置，再生成带类型的中间表示。cel run 默认使用内嵌 Cranelift，Actor 等待期间由运行时保存和恢复计算。独立 LLVM AOT 用于支持的同步程序，部署时还需要为目标平台链接。", "The compiler links modules, checks types, ownership and suspension points, then lowers the program into typed intermediate code. The managed cel run path uses Cranelift and lets the runtime resume an actor after a wait. Standalone LLVM AOT supports synchronous programs within its target profile and requires a platform linker."),
            sources: [
                source("compiler", "从源码、模块链接到编译制品", "From source and module linking to artifacts"),
                source("backends", "执行路径与后端支持范围", "Execution paths and backend support")
            ]
        },
        {
            id: "scheduling",
            group: "design",
            title: text("一个 Actor 等 I/O 时，其他 Actor 为什么还能工作？", "How do other actors keep running during an I/O wait?"),
            summary: text("一个处理回合挂起时，运行时保留继续位置、局部值和待提交的状态，让 Worker 去执行其他已就绪的 Actor。I/O 完成后，原实例重新进入就绪队列。时间片让出依赖安全点，同步的宿主调用仍可能占用当前线程。", "When a handler suspends, the runtime saves its resume point, local values and pending state, freeing the worker to run another ready actor. I/O completion makes the original instance runnable again. Time slicing relies on safe points, and a synchronous host call can still occupy its thread."),
            sources: [source("scheduler", "邮箱、时间片与 Actor 公平调度", "Mailboxes, time slices and fair actor scheduling")]
        },
        {
            id: "shared-data",
            group: "design",
            title: text("多个 Actor 同时修改同一条记录，怎样避免丢失更新？", "How do concurrent actors avoid overwriting each other’s updates?"),
            summary: text("共享表把不同键分到不同分片，读取可以得到独立的记录快照。按同一键更新时，可以检查版本或条件，发现其他写入者已经先一步提交。涉及多个键的业务约束需要应用协调，批量写入的返回值也要检查已提交的前缀。", "A shared table distributes keys across shards and can return an independent snapshot of a record. A conditional or version-checked write lets a caller detect a competing update to the same key. Multi-key invariants need application-level coordination, and batch writers must inspect how much of the input was committed."),
            sources: [source("data-services", "分片共享表、条件写入与资源归属", "Sharded tables, conditional writes and resource ownership")]
        },
        {
            id: "term-wire-format",
            group: "design",
            title: text("把 Term 写入文件后，怎样恢复相同的数据类型？", "How do I preserve a Term’s data types on disk?"),
            summary: text("UCT v1 用各自的标签区分整数宽度、列表与元组、Atom 与字符串。可以逐字节对照示例，确认文件头、长度与字段顺序，也可以按数据模式给解码器提供允许的 atom 名称。", "UCT v1 uses distinct tags for integer widths, lists and tuples, and atoms and strings. Compare the byte examples to check the header, lengths and field order, then choose which atom names the decoder should accept for your data."),
            sources: [source("term-wire", "UCT v1 编码、解码与兼容性", "UCT v1 encoding, decoding and compatibility")]
        },
        {
            id: "upgrade-recovery",
            group: "design",
            title: text("版本切换时进程中断，怎样知道哪些工作已经提交？", "How can recovery tell what committed during an interrupted update?"),
            summary: text("在线切换先校验签名和状态兼容性，在允许的回合边界迁移，再等待旧请求释放代码映像。协调者超时后，需要用发布日志确认各参与方的提交状态。普通 .cer Actor 状态默认仅存于内存，语言本身不提供内置 Actor 持久化；需要跨进程保存状态时由应用显式读写快照，或由嵌入式 Rust 宿主另行接入日志组件。", "A live update checks the signature and state compatibility, migrates at an allowed turn boundary, and retains old code while requests still use it. After a coordinator timeout, the release log establishes which participants committed. Ordinary .cer actors are in-memory only and do not provide built-in actor persistence; cross-process state recovery requires explicit application snapshots or separate Rust host integration."),
            sources: [source("durability", "协调发布、热更新与故障恢复边界", "Coordinated releases, live upgrades and failure boundaries")]
        },
        {
            id: "internals-data-structures",
            group: "design",
            title: text("Map、Tuple、Struct、Vec 和 Binary 底层是如何实现的？", "How are Map, Tuple, Struct, Vec, and Binary implemented under the hood?"),
            summary: text("了解标量、Tuple、Struct、Enum 与 Atom/Heap 句柄在 VM、Cranelift JIT 和 LLVM 之间的三层布局；拆解持久化有序 Map 的 8 路基数树写时复制与 Fenwick 树索引，以及 Vec 越界消除、String 带标签句柄和 CowBinary 五态视图。", "Inspect how scalars, tuples, structs, enums, atoms, and Heap handles map across the VM, Cranelift JIT, and LLVM; dive into the persistent insertion-ordered Map (8-way radix tree CoW + Fenwick index), Vec bounds elimination, tagged String handles, and five-state CowBinary."),
            sources: [
                source("sd-values-and-aggregates", "值表示与聚合类型实现（Scalar / Tuple / Struct / Enum / Atom / Heap）", "Value representation and aggregate internals"),
                source("sd-ordered-map", "Map（持久化有序 Map）底层实现", "Persistent insertion-ordered Map internals"),
                source("sd-sequences-and-bytes", "序列与字节容器实现（List / Vec / String / Binary）", "Sequence and byte container internals")
            ]
        },
        {
            id: "internals-compiler",
            group: "design",
            title: text("模式匹配、所有权、泛型单态化与尾调用是如何编译的？", "How are pattern matching, ownership, generics, and tail calls compiled?"),
            summary: text("跟踪模式匹配从前端降级、多子句守卫到 O(1) 常量表提取和 receive 选择器推导的完整链路；查看 AST/MIR 分层所有权与自动 Clone 消除，以及封闭世界泛型单态化、零虚表 Trait 分发和 Kosaraju SCC 互尾递归分组。", "Trace pattern matching from frontend lowering and guards to O(1) constant lookup tables and receive selector inference; examine layered ownership checks, last-use clone elision, closed-world monomorphization, zero-vtable trait dispatch, and Kosaraju SCC tail-call grouping."),
            sources: [
                source("sd-pattern-matching", "模式匹配与多子句函数实现原理", "Pattern matching and multi-clause function internals"),
                source("sd-ownership-and-borrowing", "所有权、借用检查与 Clone 消除原理", "Ownership, borrow checking and clone elision internals"),
                source("sd-generics-traits-and-tail-calls", "泛型单态化、Trait 分发与尾调用优化", "Generic monomorphization, trait dispatch and tail-call optimization")
            ]
        },
        {
            id: "internals-actor-runtime",
            group: "design",
            title: text("Actor 消息收发、可恢复 JIT 与分层时间轮如何协同工作？", "How do Actor messaging, resumable JIT, and timing wheels work together?"),
            summary: text("深入 64 分片自适应分页 Actor 目录、无锁 MPSC 邮箱与无 ABA 节点回收、O(1) 选择性接收 RefMailbox；以及 Work-Stealing 分片注入器、Cranelift Funded 标量循环寄存器保活、256 分片等待登记表和 4 级位图时间轮。", "Dive into the 64-shard paged Actor directory, lock-free MPSC inbox with ABA-free node recycling, O(1) selective RefMailbox, work-stealing sharded injectors, Cranelift funded scalar loops, 256-shard wait registry, and 4-level bitmap timing wheels."),
            sources: [
                source("sd-actor-messaging", "Actor 消息收发、邮箱与寻址全链路", "Actor messaging, mailboxes and addressing pipeline"),
                source("sd-scheduler-and-resumable-jit", "调度器、可恢复执行与时间片抢占", "Scheduler, resumable execution and time slicing"),
                source("sd-wait-registry-and-timers", "等待登记表、取消竞争与分层时间轮定时器", "Wait registry, cancellation races and timing wheels")
            ]
        },
        {
            id: "internals-storage-network",
            group: "design",
            title: text("共享表、内存管理、代码卸载与分布式 Wire 底层怎么设计？", "How are shared tables, memory management, code unloading, and distributed wire built?"),
            summary: text("解析 64K 代次资源槽目录、24 字节 SmallBytes、分区 OrderedSet、采样 LRU CacheTable、56 字节父链 Treap ZSet；以及 512 KiB MiMalloc/System 混合分配、CodeImage 热更新安全卸载、CELACT06 零新分配编解码和双向累积信用流控。", "Explore the 64K generational SlotDirectory, 24-byte SmallBytes, range-partitioned OrderedSet, sampled LRU CacheTable, 56-byte Treap ZSet, 512 KiB hybrid allocation, ABA-safe CodeImage unloading, zero-alloc CELACT06 framing, and cumulative credit flow control."),
            sources: [
                source("sd-shared-tables-and-slot-dir", "共享表与资源槽目录底层实现", "Shared tables and resource slot directory internals"),
                source("sd-memory-and-code-lifetime", "内存分配、逻辑内存计量与代码映像生命周期", "Memory allocation, logical metering and code image lifetime"),
                source("sd-distributed-wire-and-flow-control", "分布式 Wire 协议、Reactor 向量写与信用流控", "Distributed wire protocol, reactor writes and credit flow control")
            ]
        },
        ...window.CelPerformanceReading
    ];
})();
