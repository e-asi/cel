# Erlang/OTP 经典设计哲学吸收与 Cel 可靠性及分布式演进系统设计

> **代码基线**：`next_perf` @ `a3be623a`  
> **对照文献基线**：  
> 1. Joe Armstrong (2003), *Making Reliable Distributed Systems in the Presence of Software Errors*（《面对软件错误构建可靠的分布式系统》，含 AXD301 113.6 万行代码实证审计、Bluetail Mail Robustifier 四阶段升级与附录 B 1996 爱立信编码规范）  
> 2. Hans Svensson & Lars-Åke Fredlund (Erlang'07), *Programming Distributed Erlang Applications: Pitfalls and Recipes*（《编写分布式的 Erlang 程序：陷阱和对策》）  
> 3. Ericsson OTP Team, *OTP Design Principles*（《Erlang/OTP 设计原理》，含标准行为模式、`sys`/`proc_lib`、`supervisor`、`application` 与 `appup`/`relup` 热发布规范）  
> 4. Martin Logan, Eric Merritt & Richard Carlsson, *Erlang and OTP in Action*（《Erlang/OTP 并发编程实战》，含 SASL 崩溃报告、`{active, once}` 接力流控、`cprof`/`fprof`/`+bin_opt_info` 与 Port/NIF 隔离边界）  
> **核心目标**：在保留 Cel **静态所有权零拷贝隔离、编译期单态化行为契约与 64-bit 节点纪元围栏**三大先天优势的前提下，系统吸收 Erlang/OTP 经大规模电信生产验证的容错可观测性、动态监督、错误内核过载防护、净/脏模块静态门禁、分布式纪元事件、四阶段可逆热升级与脱水休眠架构，同时明确剔除动态语言时代的历史包袱。

## 1. 架构对标基线与六大工程硬约束

### 1.1 Cel 现役基线已经超越 Erlang/BEAM 的四项底层能力（保留不动区）

对照四部文献记录的 BEAM 历史顽疾与运行时妥协，Cel 在 `next_perf`（`a3be623a`）基线上已从架构根源解决了以下四类问题，后续演进必须严守，不得回退为动态语言方案：

| 历史痛点与文献出处 | Erlang / BEAM 的受限做法 | Cel 现役基线（`a3be623a`）的结构性优势 |
| :--- | :--- | :--- |
| **跨调用资源状态协议与进程隔离税**（Armstrong 博士论文第 9 章 pp. 176–182） | 普通函数类型无法拦截 `file:open(H) -> file:close(H) -> file:read_line(H)`，需挂运行时 UBF 契约检查进程；跨进程发消息默认深拷贝堆对象 | `celc-ownership` 与 `src/celc-mir/src/alias_safety.rs` 在编译期以线性所有权消费静态封死 use-after-close，并保障跨进程消息零别名（Zero-Aliasing）零拷贝移交 |
| **节点重启 `Pid` 复用与闪断静默丢包**（Svensson & Fredlund §4.1–4.2） | BEAM 早期节点 `creation` 仅有 `1, 2, 3` 三个值，重启 3 次即复用旧 `Pid` 串投消息；网线闪断重连后静默丢失中间消息并继续投递后续帧 | `src/cel-distributed/src/{lib.rs, node.rs, node_reconnect.rs}` 采用 `128-bit NodeId` + OS 熵源 `64-bit incarnation` 与 `RemoteActor { slot, generation, owner, owner_epoch }` 四元围栏，重连绝不静默续传半截请求流 |
| **外部输入动态造 `Atom` 撑爆全局表致整机崩溃**（Armstrong 博士论文 §10.2 pp. 183–185） | `binary_to_term` 默认动态注册新原子，直至后来补齐 `safe` 选项前长期构成内核级 DoS 漏洞 | `src/celc-mir/src/atom.rs` 设定 `DEFAULT_MAX_ATOMS = 1_048_576` 硬上限，`term_wire.rs` 与 `stdlib/std/erpc.cer` 强制要求 `binary_to_term_with_atoms(bytes, allowed_atoms)` 白名单解码 |
| **通用行为容器的动态回调分发开销**（Armstrong 第 4 章 & 《OTP 设计原理》第 1–2 章） | 每次消息处理均经 `Mod:handle_call` 动态模块查找与 Tagged Tuple 拆装箱 | `stdlib/std/gen_server.cer` 与 `cel-proc` 将 `behaviour(gen_server).` 编译期单态化为 `1-Byte EnvelopeKind` 静态跳转循环、16B `Copy` 强类型 `From<R>` 凭据与 PCB Cache Line 0 直通回复槽 |

### 1.2 演进遵循的六大架构硬约束（Invariants）

| 编号 | 架构硬约束 | 量化指标与语义死线 |
| :--- | :--- | :--- |
| **INV-1** | **常驻热路径零内存膨胀** | `320B ProcessSlot` 与 `<= 128B SlimActorHeap` 体积严格保持 **+0 B**；崩溃溯源元数据（`initial_call`、`parent`）一律冷热分离存放于按需分配的 `ProcessCold` 或符号表索引。 |
| **INV-2** | **商业级零隐藏性能悬崖** | 严禁面向特定微基准测试造特判路径；`dynamic_supervisor` 槽位增删、邮箱准入判定、节点纪元校验均为严格 $O(1)$，所有执行分层退化必须可由 `--opt-info` 在编译期显式报告。 |
| **INV-3** | **错误内核（Error Kernel）不可杀** | 严格区分“可随时崩溃重置的外围 Worker”与“承载核心状态的 Error Kernel”；过载防线必须提供非致命发送端准入拒绝（`RejectSender`），严禁突发流量借 `MailboxOverflow` 杀穿核心服务。 |
| **INV-4** | **静态单态化优先于运行时反射** | 行为回调完整性、模块净/脏效应边界、热升级模块拓扑序与 `State` 兼容性一律在 `celc-hir` / `celc-mir` 编译期静态验证，零手写 `.appup` 脚本、零运行期字符串反射。 |
| **INV-5** | **分布式会话纪元严格单调** | 任何跨节点消息、监控通知与故障转移接管必须绑定 `(NodeId, incarnation: u64)`；旧纪元延迟包或分区愈合后的“假死复活”节点消息一律在传输围栏层拒绝。 |
| **INV-6** | **活跃重构串行隔离** | 在《容器与数据布局重构总方案》（Batch 1–6）合入前，不触碰底层容器内存布局源码，按本文第 4 章分期正交落地。 |

## 2. 八大核心吸收机制与源码落地架构

### 2.1 容错可观测性闭环：SASL 级结构化崩溃报告与 `sys` / `tcp` 打通 C1M `Pid`

#### 文献依据与现役源码断层
- **文献依据**：Armstrong 博士论文 §5.3.1“良态函数（Well-Behaved Functions）”规则 2 与规则 3 规定：**遇到规格未定义状态立即崩溃，绝不防御性猜错，但崩溃异常必须携带足以事后复现故障的完整上下文**。《OTP 设计原理》第 6 章（`proc_lib` 与 `sys`）及《并发编程实战》第 7 章（第 171–174 页）证明，OTP 线上可维护性的核心支柱是运行时自动生成的 SASL `CRASH REPORT`（含 `initial_call`、`$ancestors` 监督祖先链、触发崩溃的 `last_message`、脱敏后的 `State`、关联邻居 `neighbours`、`reductions` 与栈回溯）以及免阻塞响应系统探针的 `{system, From, Request}` 协议。
- **现役断层**：
  1. `stdlib/std/sys.cer`（第 14–33 行）全部函数（`get_status`、`suspend`、`resume`、`trace`、`get_state`）仍绑定旧 `ActorDirectory` 的 `id: u64`（`std::table::self_id()`），无法操作 C1M 64-bit `Pid`，且缺少状态脱敏钩子 `format_status`。
  2. `stdlib/std/tcp.cer:209` 的 `controlling_process/2` 当前硬编码返回 `Err("tcp:controlling_process/2 requires C1M process runtime")`，`active_once` 仅向旧 Actor 的 `TcpEvent` 投递，尚未接入 C1M `gen_server` 的 `Info` 循环。
  3. `src/cel-proc/` 在进程异常终止时精确完成了 `link`/`monitor` 信号广播，但尚未向 `stdlib/std/logger.cer` 发射结构化 `CRASH REPORT` 与 `SUPERVISOR REPORT`。

#### 目标设计规范
1. **`ProcessCold` 零热开销溯源字段与 SASL 崩溃事件流**：
   - 在按需分配的 `ProcessCold` 中记录 `parent: Pid`（8B）与 `initial_call_sym: u32`（4B，`CodeImage` 函数符号索引）；`$ancestors` 不在每次 `spawn` 时复制向量，仅在崩溃或 `sys:get_status(pid)` 时沿父链向上最多回溯 16 层动态拼装。
   - 当受监督进程或开启崩溃日志的进程以非 `ExitReason::Normal` / 非 `ExitReason::Shutdown` 退出时，运行时自动组装结构化日志事件推入 `logger`（级别 `ERROR = 50`，`tag = "proc.crash"`）：
     - 必选字段：`pid`、`registered_name`、`initial_call`、`ancestors`、`exit_reason`、`last_envelope_kind`（及可选载荷摘要）、`state_summary`、`mailbox_len`、`memory_bytes`、`reductions`、`linked_pids`、`stacktrace`。
   - `behaviour(gen_server).` 与 `gen_statem` 支持可选回调 `format_status(state: &State): String`：未定义时输出编译器自动派生的有界字段摘要（单字段上限 256B，防巨型 `Map`/`Binary` 刷爆磁盘日志）；定义后用于隐藏密钥、Token 或大表内部结构。
2. **`sys.cer` 全面迁移至 C1M `Pid` 系统控制通道**：
   - 复用 `src/cel-proc/src/envelope.rs:38` 已实现的豁免 `max_mailbox_len` 系统控制信封（`SysControl`），在 `sys.cer` 提供面向 `Pid` 的完整诊断接口：

```cer
module sys.

struct ProcStatus {
    pid: Pid,
    registered_name: Option<atom>,
    lifecycle: atom,          // 'running' | 'runnable' | 'waiting' | 'suspended' | 'exiting'
    parent: Option<Pid>,
    initial_call: String,
    mailbox_len: u64,
    reductions: u64,
    memory_bytes: u64,
    trapping_exit: bool,
    tracing: bool,
    state_summary: String
}

get_status(target: Pid): Result<ProcStatus, SysError>.
get_state(target: Pid): Result<String, SysError>.
suspend(target: Pid, timeout_ms: u64 = 5000): Result<bool, SysError>.
resume(target: Pid, timeout_ms: u64 = 5000): Result<bool, SysError>.
trace(target: Pid, enabled: bool): Result<bool, SysError>.
```

3. **在 C1M `ProcIoBridge` 闭合 `tcp:controlling_process` 与 `{active, once}` 接力模型**：
   - 在 `stdlib/std/gen_server.cer` 的 `enum Info` 中增补原生网络事件变体：`TcpData({u64, Binary})`、`TcpClosed(u64)`、`TcpError({u64, String})`、`TcpPassive(u64)`（对应 `active_n` 额度耗尽通知）。
   - 打通 `tcp:controlling_process(socket: u64, new_owner: Pid)`：原子冻结分片 Netpoller 中该 Socket 的当前主动投递、将邮箱中尚未消费的残留 `Tcp*` 事件迁移或标记刷齐至 `new_owner`，并在 `new_owner` 终止时由 `ProcessCold` 资源析构钩子自动关闭 Socket（兑现 AXD301“进程死则句柄必净”铁律）。

### 2.2 监督树体系补完：单态化 `dynamic_supervisor`、`Shutdown::Infinity` 与扁平树规范

#### 文献依据与现役源码断层
- **文献依据**：
  - **AXD301 扁平监督树定律**（Armstrong 博士论文 §8.3.1 pp. 159–160）：Ulf Wiger 在 113.6 万行电信交换机中证实，深层级联重启极少奏效；最可靠的架构是**浅层扁平监督树 + 单 Worker 立即重置回已知干净初态**。
  - **子监督器 `infinity` 停机死线与动态同质工厂**（《OTP 设计原理》第 5 章 pp. 28–33 & 《并发编程实战》第 6、11 章）：子进程本身是监督器时，停机超时必须为 `infinity`（否则父监督器到点强杀正在优雅排空的子监督器会导致孙进程孤儿化）；每连接/每会话的临时 Worker 必须由 `simple_one_for_one` 动态工厂按需派生，而非塞入静态启动表。
- **现役断层**：`stdlib/std/supervisor.cer` 目前仅支持静态列表启动，且 `ChildSpec.shutdown_ms: u64` 仅有整数毫秒值（`0` 表示 `brutal_kill`，默认 `5000`），无法表达 `Infinity` 子树停机契约。

#### 目标设计规范
1. **代数化停机策略 `enum Shutdown`**：
   - 在 `stdlib/std/supervisor.cer` 引入 `enum Shutdown { BrutalKill, TimeoutMs(u64), Infinity }`（保留 `with_shutdown_ms` 兼容封装），并对挂载为子监督器的节点在编译期默认赋予 `Shutdown::Infinity`（若显式设为有限毫秒则输出编译期告警）。
2. **新增 `stdlib/std/dynamic_supervisor.cer`（类型安全 O(1) 动态进程工厂）**：
   - 绑定单一 `ChildServer` 行为模块及其强类型启动参数 `InitArg`，底层采用分片无序槽位表（避免静态监督器的创建序链表扫描），支持百万级连接/会话的 $O(1)$ 动态拉起、按 `Pid` 优雅关停、并发度硬上限（`max_children`）与滑动窗口重启熔断：

```cer
module dynamic_supervisor.
import supervisor.

struct DynSupFlags {
    restart: supervisor::Restart,     // 默认 Temporary 或 Transient
    shutdown: supervisor::Shutdown,   // 默认 TimeoutMs(5000)
    max_restarts: u64,
    max_seconds: u64,
    max_children: u64                 // 0 表示受全局 --max-actors 约束，>0 施加局部配额
}

enum StartChildError {
    MaxChildrenReached,
    IntensityExceeded,
    InitIgnored,
    InitStopped(ExitReason)
}

start_link<ChildModule>(flags: DynSupFlags): Result<Pid, ExitReason>.
start_child<ChildModule, A>(sup: Pid, arg: A): Result<Pid, StartChildError>.
terminate_child(sup: Pid, child: Pid): Result<bool, String>.
count_children(sup: Pid): {u64, u64}. // {active, restarting}
```

### 2.3 错误内核双模过载防线：向 `.cer` 暴露邮箱配额与非致命准入拒绝

#### 文献依据与现役源码断层
- **文献依据**：Armstrong 博士论文 §4.2、附录 B §4.2 与 §10.2 提出两项互补原则：① **错误内核（Error Kernel）最小化**——把绝不能丢失的核心状态压缩到极少数简单进程中，其余复杂逻辑下放给可崩溃 Worker；② **内核级邮箱洪水防护**——必须阻止快发送者塞爆慢接收者邮箱拖垮整节点。
- **现役断层**：`src/cel-proc/src/runtime.rs:803-825` 已实现按队列深度扣减发送方最多 `64` reductions 的背压，并在 `qlen > max_mailbox_len` 时触发 `ExitReason::MailboxOverflow` 强杀接收方；但 ① `stdlib/std/process.cer` 未向 `.cer` 暴露 `max_mailbox_len` 配置入口；② **若核心 Error Kernel 服务配置了 `max_mailbox_len`，外部流量洪峰将直接把 Error Kernel 杀掉，造成故障放大**（旧 Actor 运行时在 `docs/deployment/overload-contract.md` 中具备 `try_request` 非致命拒绝能力，C1M `cel-proc` 亟待对齐）。

#### 目标设计规范
- 在 C1M `ProcessSlot` 现有的 `max_mailbox_len: AtomicU32`（`src/cel-proc/src/pcb.rs:655`，无需新增字节，利用高位 `bit 31` 编码溢出策略，`bits 0..30` 编码最大长度上限 `up to 2^31 - 1`）中原生支持两种溢出契约：
  1. `OverflowPolicy::KillReceiver`（适用于可丢弃会话 Worker）：超限立即以 `ExitReason::MailboxOverflow` 终止慢消费者并释放积压内存；
  2. `OverflowPolicy::RejectSender`（适用于 Error Kernel 核心服务与网关汇聚点）：超限时**绝不杀死接收方**，普通 `!` 异步投递按丢弃计数并扣减发送方 `64` reductions，而新增的显式背压入口立即向调用方返回 `Err`：

```cer
// process.cer 增补
enum OverflowPolicy { KillReceiver, RejectSender }
struct SpawnOpts {
    link: bool,
    monitor: bool,
    max_mailbox_len: u32,
    overflow_policy: OverflowPolicy
}

spawn_opt(entry: Fn<void>, opts: SpawnOpts): {Pid, Option<MonitorRef>}.
set_mailbox_limit(max_len: u32, policy: OverflowPolicy): void.
try_send<M>(target: Pid, msg: M): Result<void, SendError>. // MailboxFull | NoProc

// gen_server.cer 增补（CallError 增加 Overloaded 变体）
try_call<Req, Resp>(server: Pid, req: Req, timeout_ms: u64): Result<Resp, CallError>.
try_cast<Msg>(server: Pid, msg: Msg): Result<void, SendError>.
```

### 2.4 编译器强制“净/脏模块（Effect Boundary）”门禁：兑现 AXD301 百万行实证设想

#### 文献依据与现役源码基础
- **文献依据**：Armstrong 博士论文第 8 章（§8.2–8.3，pp. 155–160、174–175）对爱立信 AXD301 的 `2,248` 个模块（`57,412` 个函数、`1,136,150` 行代码）做了全量净/脏审计：尽管 92.9% 的函数是无副作用净函数、95% 的副作用集中在 1% 的核心并发模块，**却有 356 个本应纯净的业务模块因混入 1～2 个 `send`、`put`、`receive` 或 `spawn` 而被污染**（200 个模块仅含 1 个脏函数，156 个模块仅含 2 个）。Armstrong 明确提出：**应在编译器与工程工具中强制声明哪些模块允许包含副作用**。
- **现役基础**：`src/celc-mir/src/effect_summary.rs` **已经实现了全调用图单调收敛的 `Effects(u16)` 效应摘要**，其中 `Effects::deterministic_local()` 精确判定函数是否不含 `IO`、`OBSERVE_RUNTIME`（含进程原语、`persistent_term`/`ets`、进程字典、时钟与 `code:apply`）、`UNKNOWN_CALL` 与 `MAY_SUSPEND`。

#### 目标设计规范
1. **模块级 `pure` 契约声明与 `cel.toml` 目录级强约束**：
   - 支持模块头显式声明 `module pricing pure.`，或在 `cel.toml` 配置纯净领域包路径（例如 `pure_globs = ["src/domain/**/*.cer", "src/protocol/**/*.cer"]`）。
   - 编译期在 `celc-mir` 跑完 `effect_summary` 后执行零运行时开销门禁校验：凡标记为 `pure` 的模块内存在 `!effects.deterministic_local()` 的函数，直接报编译错误 `E_IMPURE_CALL_IN_PURE_MODULE`，并打印从当前函数到最底层脏原语（如 `process:send`、`io:format`、`process_dict:put`）的最短效应传播链。
2. **审计报表命令 `cel check --purity-report`**：
   - 输出全工程净/脏模块占比与“轻度污染模块告警（模块内脏函数数 `<= 2`）”，在架构评审阶段自动揪出意外越界的副作用泄漏。

### 2.5 分布式故障语义显式化：纪元感知 `NodeUp`/`NodeDown` 订阅与静态死锁 Lint

#### 文献依据与现役源码断层
- **文献依据**：Svensson & Fredlund (Erlang'07) 论证了单机与分布式的根本语义裂痕：
  - **无超时死锁不可观测（§2）**：即使在单节点内，`link` 与 `monitor` 也只能检测进程崩溃，**永远无法检测因等待永不到达的消息或互相同步 `call` 造成的活锁/死锁**（《并发编程实战》第 3 章 p. 120 亦专门警示 `gen_server` 内部调用自身 `call` 必死锁）。
  - **三节点三角乱序（§4.3 陷阱 3）与分区愈合假死（§4.4 陷阱 4）**：跨 3 个节点转发没有因果屏障；网络分区触发 `noconnection` 时远端进程往往仍存活，分区恢复后必须依赖携带节点纪元的双向 `nodeup`/`nodedown` 事件流与会话监管器做显式围栏（§5.2）。
- **现役断层**：`src/cel-distributed/src/node.rs` 底层已完整维护 `NodeIdentity { name, id: NodeId, incarnation: u64 }`，但 `stdlib/std/distributed.cer` 目前仅暴露字符串节点名 `peers(): Vec<String>` 与一次性阻塞调用 `watch(target) -> await_down(mon, timeout_ms)`，`.cer` 层的 `gen_server` / `application` 控制器既拿不到对端 `incarnation` 纪元，也无法异步订阅节点上下线事件流。

#### 目标设计规范
1. **在 `distributed.cer` 暴露纪元身份与异步事件订阅**：

```cer
struct PeerIdentity {
    name: String,
    node_id: Binary,      // 16B UUID / NodeId
    incarnation: u64      // OS 熵源非零 64-bit 纪元，每次节点重启必变
}

enum NodeEvent {
    NodeUp(PeerIdentity),
    NodeDown({PeerIdentity, atom}) // 'disconnect' | 'net_tick_timeout' | 'shutdown'
}

peer_identities(): Vec<PeerIdentity>.
peer_identity(name: String): Option<PeerIdentity>.
subscribe_node_events(enable: bool): bool. // 向当前进程 Info 通道异步投递 Info::Node(NodeEvent)
```

   - 应用层分布式状态机（如 `application.cer` 的 `Takeover` / `Failover` 协调器与 `pg.cer` 进程组同步）在建立跨节点会话时保存对端 `incarnation: u64`；一旦收到 `NodeDown` 或新 `incarnation` 的 `NodeUp`，立即一次性作废旧纪元所有挂起会话句柄，彻底消除陷阱 4 的脑裂残留状态。
2. **编译器分布式与并发活性静态 Lint**：
   - `W_UNBOUNDED_RECEIVE`：对未写 `after` 分支且不处于顶层主服务循环的裸 `receive` 给出告警；
   - `E_SELF_SYNC_CALL`：静态拦截 `gen_server` 回调内直接对 `process:self()` 发起同步 `gen_server:call` 的自死锁调用；
   - 在分布式文档中明确标注三节点消息无传递因果序契约，跨节点因果依赖必须通过显式请求-确认（RPC / Token）闭合。

### 2.6 四阶段可逆热发布与编译期 Schema 拓扑校验：升级 `ReleaseCoordinator`

#### 文献依据与现役源码断层
- **文献依据**：Armstrong 博士论文 §8.4.1 & §8.4.3（Bluetail Mail Robustifier 与爱立信 X2000 分布式软件升级，pp. 169–172）以及《OTP 设计原理》第 11–12 章（Release Handling & Appup Cookbook）确立了高可靠热更新的黄金标准——**四阶段可逆事务**：
  1. 分发签名发布包至全体参与节点；
  2. 全集群协同排空并切换至新版本（任一节点切换失败则全集群中止并退回旧版）；
  3. **线上观察期（Probation / Soak Phase）**：新代码真实承接生产流量，但旧代码映像仍被保留且事务未固化——**观察期内若发生崩溃率越界、健康探针失败或超过看门狗期限仍未收到运维 `make_permanent` 确认，协调器自动触发全集群反向 `code_change(Down)` 回滚至旧版**；
  4. 显式 `make_permanent` 固化提交（释放旧映像），并对升级窗口内短暂失联、事后重连的节点自动执行版本追赶或隔离。
- **现役断层**：`src/cel-distributed/src/release_coordinator.rs:1` 明确标注 `Commit is irreversible`（状态机为 `Draining -> Preparing -> Committing -> Releasing -> Released`），一旦跨越 `Committing` 即无观察期自动回退机制；业务回退必须手工重新打包更高单调计数器的发布包（`docs/deployment/hot-update.md:27`）。

#### 目标设计规范
1. **`ReleaseCoordinator` 引入可配置 `Probating` 观察期与双向 `code_change`**：
   - 将协调状态机扩展为：`Draining -> Preparing -> Switching -> Probating { soak_deadline, max_crash_count } -> Permanent | RollingBack -> RolledBack`。
   - 在 `Probating` 期间，`cel-code-lifetime` 钉住上一稳定版 `CodeImage` 暂不 `soft_purge`；若任一参与节点汇报新版本入口崩溃达阈值、主动发起 `cel publish rollback` 或 `soak_deadline` 到期未收到 `cel publish commit`（`make_permanent`），协调器自动驱动全节点执行反向状态迁移 `code_change(UpgradeDir::Down, old_vsn, new_state) -> Result<OldState, String>` 并原子切回旧版入口。
   - 节点握手机制校验集群 `active_release_digest`：升级期间离线的节点重连时若版本落后，先进入 `CatchUpRequired` 围栏态，完成同版本包同步后再接入业务流量。
2. **编译器静态生成升级拓扑与 Schema 兼容性证明（替代手写 `.appup`）**：
   - `cel release DIR --from OLD --check` 直接对比新旧包 `CCM2` 模块的静态调用图与 `GenServer::State` / `Call` / `Cast` 类型指纹：
     - **自动推导模块切换拓扑序**：遵循《OTP 设计原理》第 11 章规则，正向升级按依赖拓扑逆序（先加载被调方 Callee，再切换调用方 Caller），反向回滚严格取反序，无需人工编写 `.appup` 的 `DepMods`。
     - **强制迁移完整性门禁**：若某 `GenServer` 的 `State` 布局发生非等价变更而模块未实现覆盖该旧版本号的双向 `code_change` 分支，编译期直接拒绝签发 `.cpr` 热更新包。

### 2.7 海量长生命周期会话“脱水休眠（Call-Record Dehydration）”容器契约

#### 文献依据与现役源码基础
- **文献依据**：Armstrong 博士论文 §8.3.5（pp. 165–168）披露了 AXD301 支撑 `50,000` 条并发活跃通话（`120 calls/sec` 建拆连）的关键架构取舍：建连信令协商阶段每通电话拉起 6～8 个进程极其自然，但通话接通后进入长达数小时至数年的静息保持态——若继续驻留数十万个空闲进程，不仅浪费内存，**更棘手的是无法高效把整棵活进程树实时镜像同步到容灾备机**。因此 AXD301 在建连完成瞬间将进程状态**脱水（Dehydrate）为约 `1 KB` 的纯值 Call Record 异步复制至备机并销毁进程**，待拆连或改配事件到达时再按会话键**重水化（Rehydrate）**拉起进程。
- **现役基础**：`src/cel-proc/src/pcb.rs:1869` 的 `hibernate_shrink()` 已可将空闲 C1M 进程压缩至零溢出帧（仅占 `320B ProcessSlot`），单机百万空闲进程毫无压力；但在**跨节点主备热备（HA Failover）或千万级超长尾静息会话**场景下，纯数据记录的复制与持久化仍显著优于活进程槽位。

#### 目标设计规范
- 在 `gen_server` / `gen_statem` 之上提供标准化的**键值路由可脱水会话容器（`session_pool` / `NextAction::Dehydrate`）**：
  1. 活跃信令交互期：每个 `SessionKey` 对应一个真实的 C1M `Pid`（享有一切多步定时器、异步 RPC 等待与直观状态机写法）；
  2. 静息脱水期：当回调返回 `NextAction::Dehydrate`（或空闲超时触发）且邮箱已排空时，容器自动调用编译期单态化的二进制编解码器将 `State` 写入分片 `ets`（并触发可选的跨节点增量复制钩子 `on_replicate(key, bytes)`），随后正常回收该 `ProcessSlot`；
  3. 按需重水化：当路由器收到发往 `SessionKey` 的新请求且本地无活跃 `Pid` 时，原子从分片表取出脱水记录、调用 `rehydrate(key, saved_state)` 在微秒级恢复 C1M 进程并立即投递该消息；若主节点宕机，备节点直接基于已复制的纯值分片表接管（`Takeover`/`Failover`）并按需重水化，实现零中断高可用。

### 2.8 编译期 `--opt-info` 零悬崖诊断、Dirty NIF 隔离池与显意 API / 并行扇出规范

#### 文献依据与现役源码断层
- **文献依据**：
  - **优化可见性**（《并发编程实战》第 14 章 pp. 335–349）：`erlc +bin_opt_info` 直接在编译期指出哪一处二进制匹配或追加未能命中零拷贝优化、哪一组多子句因变量守卫破坏了跳转表分发；`fprof` 单独核算进程的 `suspend` 与 `garbage_collect` 耗时。
  - **原生代码调度隔离**（《并发编程实战》第 12 章 pp. 274–278、309）：Port 具备 OS 进程崩溃隔离，而 NIF 与 VM 共享地址空间且直接在调度线程运行，长耗时 NIF 会饿死同核成千上万个轻量进程。
  - **显意编程与并行扇出 `!!`**（Armstrong 博士论文 §4.5、§10.3 及附录 B 1996 编码规范）：用 `fetch` vs `get` 区分“必存在”与“可缺失”意图；提供 `[A1, A2, A3] !! Req` 并行请求收集原语；库内部绝不私自调用 `io:format` 打印日志。
- **现役断层**：`src/cel-nested-vm/src/nif.rs` 目前直接在当前 Worker 线程同步调用 `cel_nif_<func>`，无 Dirty 线程池分流与耗时告警；编译器缺少类似 `+bin_opt_info` 的性能退化提示开关；部分标准库（如 `tcp.cer`、`code.cer`、`sys.cer`）仍大量返回非结构化 `Result<_, String>`。

#### 目标设计规范
1. **`cel check / build --opt-info` 编译期零悬崖诊断开关**：
   - 对用户指定模块输出三大类精准优化诊断（可配 `--deny-perf-cliff` 作为核心库 CI 门禁）：
     - `[opt-bin]`：报告二进制模式匹配是否命中零拷贝游标推进、二进制推导式是否命中静态比例预分配与寄存器位累加器（与《二进制动态位段与零分配广义推导式设计》联动）；
     - `[opt-own]`：报告 `celc-ownership` 在何处因后续活跃引用插入了隐式 `clone()` 深拷贝、何处命中尾次使用零拷贝移动或只读借用视图；
     - `[opt-c1m]`：报告每个 `spawn` / `behaviour(gen_server)` 入口在 C1M 执行引擎中命中的分层（零栈标量快路径 vs 协程栈层 vs 装箱挂起回退层）及其具体触发变量或调用点，彻底消灭隐式退化悬崖。
2. **NIF Dirty 调度分流与慢调用看门狗（`src/cel-nested-vm/src/nif.rs`）**：
   - 在 NIF ABI v2 符号元数据或 `cel.toml` `{nifs, ...}` 声明中支持标记 `schedule = "normal" | "dirty_cpu" | "dirty_io"`：
     - `"normal"`（默认，要求 `< 100us`）：仍在当前 Worker 零切换直调，但挂载单调时钟采样——若单次执行超过 `1ms`，自动累加 `observer` 慢 NIF 指标并按采样率输出 `WARN` 级调度饥饿日志；
     - `"dirty_cpu"` / `"dirty_io"`：自动挂起当前 C1M 进程（释放 Worker 线程继续调度其他轻量进程），将原生调用派发至独立受限阻塞池，完成后经唤醒队列恢复该进程。
   - 凡涉及不可信第三方 C 库或高崩溃风险的外部工具，官方文档与 Lint 明确引导优先使用 `stdlib/std/port.cer`（OS 子进程级隔离 + 包分帧）。
3. **强类型并行扇出 `gen_server:call_many` 与全标准库“显意 API + 强类型错误枚举”规范**：
   - 在 `stdlib/std/gen_server.cer` 增加强类型并行扇出原语 `call_many<Req, Resp>(targets: Vec<Pid>, req: Req, timeout_ms: u64): Vec<Result<Resp, CallError>>`（单次共享截止期并行投递、按输入顺序收集强类型回复，作为类型安全版 `!!`，与跨节点动态 `Term` 层的 `erpc:multicall` 互补）。
   - 在标准库整理批次统一贯彻爱立信编码规范的静态类型升级版：
     - 键值与容器查找统一显意化：`get(k) -> Option<V>`、`fetch(k) -> Result<V, KeyError>`、`has(k) -> bool`；
     - 库模块内部**零 `io:format` / `print` 副作用**；逐步将 `tcp.cer`、`sys.cer`、`code.cer` 中的宽泛 `Result<T, String>` 收敛为封闭可穷尽匹配的强类型错误枚举（如 `TcpError`、`SysError`、`CodeError`）并配套 `format_error(err): String`。

## 3. 明确剔除的动态语言历史包袱（四不照搬清单）

吸收 Erlang 设计哲学必须区分“分布式容错本质规律”与“上世纪 80/90 年代动态类型解释器的受限妥协”，以下四项机制明确**不引入** Cel：

| Erlang 传统机制 | 不照搬的根本原因 | Cel 采用的现代替代架构 |
| :--- | :--- | :--- |
| **`gen_event` 单进程串行事件管理器** | 所有事件处理器挤在单个进程内串行回调，任一慢 Handler 立即阻塞整条事件总线并在洪峰下爆箱（OTP 21 亦因此废弃 `error_logger` 重写 `logger`） | 采用 **`persistent_term` 零锁读路由配置 + `pg` 进程组多消费者独立有界邮箱**，慢订阅者按各自 `OverflowPolicy` 独立限流或熔断，绝不互相拖累 |
| **动态 Tagged-Tuple 返回值与裸字符串错误** | `{ok, V} \| {error, Reason}` 依赖人工遵守且无穷尽性保证；裸字符串错误迫使调用方做脆弱的子串匹配 | 全面使用零开销单态化 `Result<T, E>`、`Option<T>` 与 `?` 运算符，并以封闭 `enum` 表达领域错误码 |
| **人工手写 `.appup` / `relup` 低级指令脚本** | 人工维护 `{update, Mod, {advanced, Extra}, DepMods}` 极易漏写依赖或颠倒模块加载顺序，引发线上升级期瞬态崩溃 | 由 `cel release --from OLD --check` 基于静态调用图与 `State` HIR/MIR 类型指纹**全自动推导拓扑加载序与状态迁移完备性证明** |
| **全局非字节对齐 `Bitstring` 与运行时 UBF 状态包装器** | 非 8 倍数 `Bitstring` 污染所有 `Binary` 的字节对齐零拷贝 I/O 契约；运行时 UBF 协议检查器增加额外进程跳转开销 | 一等 `Binary` 严守 8N 字节对齐（亚字节拼装限定在二进制推导寄存器累加器内完成）；资源生命周期状态协议由 `celc-ownership` 在编译期零成本静态证明 |

## 4. 四阶段实施路径、验收门禁与跨方案衔接

为严守活跃容器重构（Batch 1–6）的代码冻结边界，并与《全仓文档体系整理与融合规划》《`try / catch / after` 系统设计》《二进制动态位段与零分配广义推导式设计》无缝咬合，分四个正交阶段推进：

### Phase A：C1M 运行时可观测性、`sys`/`tcp` 归一与动态监督闭环（P0，生产排障与高并发网络基石）
- **交付范围**：
  1. `ProcessCold` 补齐 `parent` 与 `initial_call_sym`，接入异常退出自动发射结构化 SASL `CrashReport` / `SupervisorReport` 至 `logger`（支持 `format_status` 状态脱敏裁剪）；
  2. `stdlib/std/sys.cer` 全面支持 C1M `Pid`；`stdlib/std/tcp.cer` 在 `ProcIoBridge` 打通 `controlling_process(socket, pid)` 与 `gen_server` `Info::Tcp*` `{active, once}` / `active_n` 投递；
  3. `supervisor.cer` 引入 `Shutdown::Infinity`，新增单态化 `dynamic_supervisor.cer` 与 `gen_server:call_many`。
- **量化验收门禁**：`ProcessSlot` 维持严格 `320B`；正常请求热路径零额外分配；百万动态连接下 `dynamic_supervisor:start_child` / `terminate_child` 延迟恒定 $O(1)$；Socket 控制进程被 `'kill'` 强杀后底层 FD 100% 自动闭合零泄漏。

### Phase B：编译器 `pure` 效应边界门禁、`--opt-info` 零悬崖诊断与并发死锁 Lint（P0/P1，零运行时风险）
- **交付范围**：
  1. 基于 `src/celc-mir/src/effect_summary.rs` 落地 `module ... pure.`、`cel.toml` `pure_globs` 与 `cel check --purity-report`；
  2. 落地 `cel build --opt-info`（覆盖 `[opt-bin]`、`[opt-own]`、`[opt-c1m]` 三类退化诊断）以及 `E_SELF_SYNC_CALL` / `W_UNBOUNDED_RECEIVE` 静态检查。
- **量化验收门禁**：编译耗时增幅 `< 2%`；核心纯算法模块 100% 通过 `pure` 门禁校验；所有 C1M 分层跌落与隐式 `clone` 均可由 `--opt-info` 精确定位到行列号。

### Phase C：错误内核双模过载防线、Dirty NIF 隔离池与会话脱水容器（P1，极端负载与容灾韧性）
- **交付范围**：
  1. 向 `.cer` 暴露 `SpawnOpts`、`OverflowPolicy::RejectSender`、`process:try_send` 与 `gen_server:try_call`；
  2. `src/cel-nested-vm/src/nif.rs` 支持 `dirty_cpu` / `dirty_io` 线程池卸载与 `> 1ms` 同步 NIF 饥饿告警；
  3. 提供基于分片 `ets` + 增量复制钩子的 `NextAction::Dehydrate` 会话脱水与按需重水化标准组件。
- **量化验收门禁**：10 倍突发洪峰压测下配置 `RejectSender` 的 Error Kernel 服务零崩溃重启、P99 准入拒绝响应 `< 50us`；`10ms` 阻塞型 Dirty NIF 调用期间同核 C1M 消息 ping-pong P99 抖动 `< 0.5ms`。

### Phase D：分布式纪元事件流与四阶段可逆热发布观察期（P1/P2，集群高可用封板）
- **交付范围**：
  1. `stdlib/std/distributed.cer` 暴露 `PeerIdentity { name, node_id, incarnation }` 与异步 `NodeUp`/`NodeDown` 订阅流，并在 `application.cer` / `pg.cer` 完成纪元围栏集成；
  2. `ReleaseCoordinator` 增设 `Probating` 观察期、`make_permanent` 确认、故障自动反向 `code_change` 回滚与离线重连节点追赶围栏，同时在 `cel release --check` 落地编译期调用图拓扑序推导与 `State` 迁移完备性静态证明。
- **量化验收门禁**：网络分区闪断与重连故障注入下零跨纪元僵尸消息串投；热升级 `Probating` 阶段注入崩溃或超时未确认时，多节点集群 100% 自动回滚至旧版且业务状态零损坏。
