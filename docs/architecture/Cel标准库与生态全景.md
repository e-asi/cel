# Cel 标准库与官方生态全景：三层服务端组件矩阵

一门服务端语言能否真正落地大型生产工程，不仅取决于编译器与运行时内核，更取决于**开箱即用的基础库与领域生态是否完整、收敛且无短板**。如果开发者每搭一个网关、连接池、异步日志、协议编译器或数据库驱动都要在几十个第三方零散依赖之间拼凑排雷，开发体验与线上稳定性就会大打折扣。

围绕[《认识 Cel 语言》](Cel语言全景导览.md)所介绍的静态强类型与 C1M 无栈 Actor 底座，Cel 构建了一套职责边界清晰、统一纯 `.cer` 原生机器码执行的**三层官方组件体系**。

## 一、三层库体系总览与设计原则

Cel 的库生态严格遵循**“内核保安全与极限原语，二层供零回退通用网关与运维底座，三层供按需引入的纯 `.cer` 专项工程引擎”**的分层架构：

| 层级 | 代码位置与分发形态 | 覆盖规模 | 核心定位与适用边界 |
| :--- | :--- | :--- | :--- |
| **Tier-1 内置核心标准库** | `stdlib/std/`（预编译内嵌于单个 `cel` 可执行文件） | **90 个公开模块**（1,381 项导出接口） | 零配置免安装，直接在任何 `.cer` 文件或 `cel shell` 中以 `mod:func()` 调用，覆盖容器、OTP、分片共享表、跨平台内核剪枝文件监听、原生协议原语与多格式编解码 |
| **Tier-2 高吞吐零回退生产库** | `stdlib/{eWSrv,eWCli,eNet,eLog,gTimer,eSync}` | **6 大生产级子库**（34 个核心模块） | 全程通过 C1M 无栈协程 JIT `(0, 0)` 零回退门禁，提供七层全协议网关、安全域连接池、四层长连接/UDP 接入、防爆轮转日志、百万级业务定时器与免外部子进程的实时热更/集群热同步引擎 |
| **Tier-3 `e-asi` 官方生态矩阵** | `github.com/e-asi/*`（通过 `cel.config` `{deps, [...]}` 引入） | **10 大纯 `.cer` 专项仓库** | 零外部重型 C 依赖的官方工程武器库：五语言二进制协议编译器、九目标配表编译器、MySQL/PostgreSQL 异步驱动、多键 ACID 缓存、拓扑增量构建、并发任务池与游戏核心算法库（`eSync` 已晋升内置至 Tier-2 `stdlib/eSync`） |

## 二、Tier-1 内置核心标准库（90 个模块按域分层）

内置标准库将常用基础设施按职责划分为四大核心象限（全部公开函数签名与在线可运行示例均可在官网**标准库**栏目按名检索）：

### 1. 基础值、序列与持久化函数式容器

- **核心转换与数值精度**：`cel`（原子、字符串、数值与调度核数基础转换，对标 Erlang `erlang` 模块）、`math`、`bigint`（任意精度十进制大整数）、`decimal`（金融级精确十进制运算与银行家舍入）、`rand`（确定性无全局锁 Xorshift64 伪随机）、`option`、`result`。
- **文本与高性能二进制处理**：`string`（UTF-8 切片、字素簇遍历、`byte_at` 零分配扫描）、`unicode`（NFC/NFD 规范化）、`binary`（零拷贝切片、位宽读取、预编译多模式自动机 `Cp`、64-bit WebSocket XOR 掩码 `xor_mask4` 与表驱动 HPACK Huffman 编解码）。
- **动态数组与持久化集合**：`vec`（连续内存扁平槽动态数组与 O(1) `VecStorage::Shared` 共享切片）、`lists`（完整高阶变换、稳定元组字段排序 `keysort` 与 O(N) `uniq_hash`）、`list`（函数式单链表）、`maps`（8 路基数树写时复制持久化有序映射）、`proplists`、`sets` / `ordsets` / `set`、`gb_trees`（16B 位打包 SoA 平衡树）、`tree`、`queue`（双端队列）、`stack`。

### 2. C1M 轻量进程、OTP 行为模式与动态代码服务

- **轻量进程与结构化异常**：`process`（`spawn` / `spawn_link` / `spawn_monitor`、`trap_exit`、全局 O(1) `AtomPidTable` 注册表、`make_ref` 书签选择性接收与 `320 B` 深度 `hibernate`）、`exception`（`'error' | 'exit' | 'throw'` 显式抛出与跨挂起帧堆栈提取）。
- **OTP 容错与集群通信**：`gen_server`（带类型化 `From<R>`、超时、延续与休眠协议）、`gen_statem`（支持事件推迟 `postpone` 与代次定时器防串台的有限状态机）、`supervisor`（声明式监督树与工作池构建）、`application`（拓扑依赖启动与优雅停机钩子）、`pg`（本地与跨节点命名进程组及变更订阅）、`distributed`、`erpc`（白名单远程过程调用与并行 `multicall`）、`node_message`（聚批帧与 UCT 传输）。
- **进程内编译、原子热更与实时诊断**：`compile`（进程内将源码或文件批量拓扑编译为内存/磁盘 `.ccm` 字节码）、`code`（模块路径管理、`load_binary` 及多模块全有或全无原子热切换 `atomic_load`）、`sys`、`debug`、`observer`（一键拉起内置 Web Observer 实时监控面板）。

### 3. 分片共享内存表、同步原语与本地持久化

- **六类自适应分片共享内存表**：`ets`（支持 `set` / `ordered_set` / `bag`、列类型 Schema、4 槽 `u64` 内联快路径与游标分页查询）、`ordered_set_table`、`cache_table`（毫秒 TTL + 采样近似 LRU）、`zset_table`（56 字节父链顺序统计树实时积分排行榜）、`bag_table`、`duplicate_bag_table`（另保留兼容门面 `table`）。
- **高速状态与并发同步**：`persistent_term`（全局只读配置零拷贝读取）、`process_dict`（进程私有字典）、`atomic`（顺序一致标量与定长 `u64`/`i64` 原子数组）、`mutex`（带时限回合互斥锁）、`glock`（自动按槽排序的免死锁多键锁与共享表事务 `txn`）。
- **受沙箱保护的本地存储、跨平台监听与定时**：`dets`（落盘键值表）、`disk_log`（可恢复追加日志）、`fs` / `file` / `filelib` / `filename`（`cap_std` 严格 `--io-root` 相对路径沙箱）、`fs_watch`（原生 `inotify` / `FSEvents` / `ReadDirectoryChangesW` / `kqueue` 与容器 `PollWatcher` 回退的非阻塞文件监听，内置 `.git`/`.svn`/`.idea` 内核级目录剪枝过滤与滑动防抖合并）、`time`、`timer`（对接底层每核分层时间轮的 `send_after` / `cancel` / `read_timer`）。

### 4. 原生网络协议、密码学与多格式编解码

- **全栈网络会话原语**：`dns`、`tcp`（含 `Packet2` / `Packet4` / `Line` 硬件级分帧、256 段栈上 `writev` 向量写与 `active_n` 流量控制）、`udp`、`tls`（TLS 1.3、ALPN 协商与代理隧道原地升级）、`http`、`http1`、`http2`、`http3`（原生 QUIC 多路复用）、`ws`（RFC 6455 WebSocket）与轻量单次请求 `http_client`。
- **密码学与归档压缩**：`crypto`（SHA-256/384/512、HMAC、PBKDF2、AES-128/256-GCM、ChaCha20-Poly1305 AEAD 与操作系统强随机源）、`zlib`（zlib/gzip/raw deflate、CRC-32、Adler-32）、`zip`（纯内存归档与按名解包）、`base64`、`hex`。
- **多格式配置、模板与外部子进程**：`json`、`toml`、`yaml`、`xml`、`csv`（RFC 4180 零分配扫描）、`config`、`template`（Mustache 风格单趟零拷贝模板渲染）、`uri_string`（RFC 3986）、`re`（线性时间正则引擎）、`term`（UCT v1 二进制编码与原子白名单安全解码）、`port`（受 `--allow-port` 隔离的外部子进程 `line` / `packet4` 双向通信与超时回收）、`os`、`io` / `io_lib`、`logger`（含结构化 JSON 与 W3C `traceparent` 链路上下文）、`test`（含反例自动收缩的属性测试）、`utTc`（纳秒延迟分位数与内存增量基准仪）。

## 三、Tier-2 零回退高吞吐生产库（stdlib 六大主力组件）

在 Tier-1 原语之上，Cel 主仓 `stdlib/` 内置了六套面向高并发生产环境的纯 `.cer` 标准服务框架，全部编译为预编译 `.ccm` 并通过严苛的 C1M 无栈协程 `(0, 0)` 零回退与协议对抗门禁：

### 1. eWSrv：全协议服务端网关（H1 / H2 / H3 QUIC / WS / SSE）

业务层只需 `import eWSrv.` 并提供统一的 `Req -> Resp` 处理函数，无需直接接触底层套接字与多协议状态机：

- **单栈全协议覆盖**：统一承载 HTTP/1.1 Keep-Alive 管线、HTTPS（TLS 1.3）、HTTP/2（ALPN 与 H2C 明文直连、并发异步流派发、`> 64 KiB` 双向流控窗口队列）、**HTTP/3（QUIC）**、静态文件 `Range` 定常内存流式传输与自动 MIME 过滤 Gzip 压缩；
- **实时网关增强钩子**：支持 `start_gateway` **WebSocket 101 握手前鉴权拦截**、跨协程无锁异步推流 `ws_send`，以及 `StreamPumpStart` 实时增量 `sse_stream` / Chunked 推送（天然契合 LLM Token 流式输出与实时事件总线）；
- **全量 RFC 与 CVE 防洪加固**：内置 RFC 9112 `TE`/`CL` 防走私与全 C0/DEL 控制字符拦截、`//` 多斜杠路径逃逸拦截、HPACK 敏感头强制 `0001xxxx` Never-Indexed，以及针对 HTTP/2 Rapid Reset（CVE-2023-44487）、MadeYouReset、空 `DATA` 帧与 1 字节 `WINDOW_UPDATE` 洪泛的滑动时间窗速率预算及 WebSocket `64/s` Ping 限流。

### 2. eWCli：全协议连接池与流式客户端

与 `eWSrv` 对称设计的生产级出站客户端门面，专为高并发微服务调用与大模型流式网关打造：

- **安全域严格隔离的两级连接池**：L1 协程热缓存 + L2 常驻守护协程托管的全局分片 ETS 池，以及跨协程共享的 HTTP/2 与 HTTP/3 QUIC 全双工多路复用池；池键与熔断器按 `verify_none`、CA 指纹、代理与源站字节严格隔离，单调 `req_id` 彻底杜绝超时后迟到响应串包，跨域 `302` 重定向自动剥离敏感鉴权头；
- **`Alt-Svc: h3` 自动升级与瞬时故障转移**：支持根据响应头平滑探测升级至 QUIC，遇到 UDP 阻断时瞬时驱逐并无感回退 TCP/TLS；
- **真流式 SSE / NDJSON 与防重计费重试**：内置首包超时（`first_byte_timeout_ms`）与分块空闲超时（`chunk_idle_timeout_ms`）双看门狗；支持 `429`/`503` `Retry-After` 指数退避，且一旦流式响应已吐出首帧（`streamStarted`）立即锁定禁止重试，杜绝上游重复扣费。

### 3. eNet：四层长连接与 UDP 游戏接入底座

面向游戏服、私有二进制网关与物联网接入层的高并发四层网络框架：

- **四协议统一监听与原地晋升（In-Place Promotion）**：统一提供 `open_tcp`、`open_tls`、`open_ppt`（**HAProxy / AWS NLB PROXY Protocol v1 & v2 + TLV** 真实客户端源 IP 透传）与 `open_udp`（`DirectUdp` `{IP, Port}` 会话自动解复用与空闲超时回收）；默认按核心数动态拉起 `max(8, cel:schedulers() * 4)` 个无栈 Acceptor，接连瞬间派生替补并**原地晋升为业务会话协程**，零 `controlling_process` 移交延迟；
- **零分配分帧与四层防线**：原生支持游戏服标准 `Packet2`（2 字节大端长度帧）、`Packet4`（4 字节大端长度帧，单包最高支持大报文传输）、`Line`、`Raw` 与 `send_vectored` 聚集写；内置双栈 IPv4/IPv6 CIDR 黑白名单、无锁毫秒令牌桶限流与最大并发连接数原子保护。

### 4. eLog 与 gTimer：防爆异步日志与百万级业务定时器

- **`eLog`（生产级多 Sink 异步轮转防爆日志）**：
  - **禁用级 `~102 ns` 零分配快拒**：通过 8 级位掩码与 `persistent_term` 在调用者协程内一次位与短路（实测达 `9.75M calls/s`），零字符串拼接、零时钟调用、零邮箱分配；
  - **微批落盘、双维度轮转与四重过载保护**：常驻文件句柄自动将高并发日志聚批为 `64 KiB` 单次 `write` 系统调用（`error` 级强制 `fsync`）；支持文件大小 + BSD 日期（`$H/$D/$W/$M`）滚动备份与外部 `mv/rm` 句柄自愈；具备 UTF-8 边界安全截断、每秒 `hwm` 令牌限流、异步/同步滞回背压窗口与队列削峰防 OOM，并支持运行期按实体键值（如指定玩家 ID）动态劫持 `debug` 流向独立 `Trace` 文件。
- **`gTimer`（全局分片业务定时调度器）**：
  - 对接底层每核无锁 96B 时间轮（裸 `TimerRef` 创建+取消吞吐达 `3.34M wheel_ops/s`），同时提供**免 ETS 裸句柄模式**与**内建分片 ETS 按 `u64` 实体 ID / 按 `String` 具名托管模式**；
  - 同名或同 ID 重复设定时通过版本化 CAS 原子替换并立即 $O(1)$ 取消旧定时器，配合 **64-bit 单调 Token 防 ABA 竞态**（彻底消除边界时刻旧超时残留误触发）；支持 `ExecStrategy::Inline`（配合 `Bind`/`ByKey` 严格保证同实体回调串行 FIFO 执行）与 `ExecStrategy::Spawn`（隔离重度回调防队头阻塞）。

### 5. eSync：免子进程内核剪枝实时热更与集群热同步

随 `cel` 直接内置的纯 `.cer` 开发期与在线集群级实时热更新引擎，彻底告别早期外挂 Go `fsnotify` 子进程与 `--allow-port` 外部权限依赖：

- **内核级噪声目录剪枝与多策略下推**：将监控后缀（`.cer` / `.ccm` / `.config`）、版本控制与 IDE 噪声目录（`.git`、`.svn`、`.idea`、`node_modules` 等）、`del` 黑名单子树、`only` 白名单根目录及 `addOnly` 单层非递归挂载直接下推至 `std.fs_watch` 内核注册层，零冗余内核 watch 配额占用、零噪声唤醒；
- **反向依赖级联编译、配表热刷与两跳集群广播**：保存源码（含 `.tmp -> rename` 编辑器原子替换）后自动按 `import` / `?mod::MACRO` 反向依赖 DAG 执行进程内 `compile:files_batch` 拓扑重编与 `code:atomic_load` 全有或全无原子热切换；内置 `.config` 动态内存模块 `esCfgSync:getv/1` 热刷、队列溢出 `Rescan` 自愈、受限容器 `PollWatcher` 自动回退诊断以及 `swSyncNode` 分布式集群两跳 `.ccm` 广播同步。

## 四、Tier-3 e-asi 官方纯 .cer 生态工程矩阵（10 大外部仓库）

除已晋升内置至主仓 `stdlib/eSync` 的 [`e-asi/eSync`](https://github.com/e-asi/eSync) 外，[`github.com/e-asi`](https://github.com/e-asi) 组织下还维护了 10 个纯 `.cer` 编写、零第三方 C 动态库依赖的专项业务工程组件，可在项目的 `cel.config` 中按需声明引入：

### 1. 跨语言协议与配置表编译工具链（genProto / genCfgs）

- **[`e-asi/genProto`](https://github.com/e-asi/genProto)**：纯 `.cer` 实现的高性能多语言二进制线协议编译器。将简洁的 `.mpdf` 协议定义一键编译为 **Cel (`.cer`)、Erlang (`.hrl/.erl`)、TypeScript (`.ts`)、C# (`.cs`) 与 Lua (`.lua`)** 五端逐字节互通的序列化代码；支持任意深度嵌套泛型（`list[T]`、`map<K, V>`、`oneof`）、32 位大端长度前缀 `bytes` 大二进制字段、`proto/msgId.lock` 持久化协议号账本（兼容旧项目分段号迁移）、非传递 `import` 有向无环图（DAG）校验、分模块 `pb<Module>.*` 输出以及纯 `.cer` MD5 指纹比对免写（未变更文件保持时间戳不变，避免触发下游重编译）。
- **[`e-asi/genCfgs`](https://github.com/e-asi/genCfgs)**：纯 `.cer` 实现的 Excel（`.xlsx`）游戏与业务配置表编译器，支持 **9 种强类型数据结构**与校验约束，一键导出 **9 种目标格式**（Cel `.cer`、Erlang、Elixir、Lua、JSON、XML、Python 等），将策划配表在编译期直接固化为 `O(1)` 常量查找模块。

### 2. 原生异步数据库驱动与事务缓存（eMysql / ePgdb / eCas）

- **[`e-asi/eMysql`](https://github.com/e-asi/eMysql)**：纯 `.cer` 原生实现的 **MySQL Wire Protocol v10** 异步客户端，内置密码认证握手、连接级 Prepared Statement 预处理语句 LRU 缓存、二进制结果集零冗余解码与分片连接池。
- **[`e-asi/ePgdb`](https://github.com/e-asi/ePgdb)**：纯 `.cer` 原生实现的 **PostgreSQL v3 Wire Protocol** 异步客户端与连接池，完整支持 `SCRAM-SHA-256` 安全认证、Extended Query 扩展查询管线与强类型参数绑定。
- **[`e-asi/eCas`](https://github.com/e-asi/eCas)**：面向高并发有状态实体的**多层回写缓存（Write-Back Cache）与多键 ACID 事务引擎**，支持字段级脏位掩码（Dirty-Field Bitmask）增量合并落库与乐观/悲观并发控制，大幅削减底层关系型数据库的写入 IOPS 压力。

### 3. 增量构建与高并发任务编排（eMake / eFaw）

- **[`e-asi/eMake`](https://github.com/e-asi/eMake)**：多 Actor 拓扑增量构建与原子热加载引擎。自动解析 `.cer` 模块依赖图，按拓扑层级并发调用 `compile` 增量产出 `.ccm`，并在全量类型校验通过后利用 `code:atomic_load` 执行零半成品原子热替换（配合内置 Tier-2 `stdlib/eSync` 即可组成完整的增量构建 + 实时热同步闭环）。
- **[`e-asi/eFaw`](https://github.com/e-asi/eFaw)**：支持 **Worker（常驻工作协程）、Factory（按键动态实例工厂）与 Pool（有界弹性租约池）** 三种模式的通用高并发任务编排框架，内置过载背压与故障隔离。

### 4. 游戏与实时业务算法组件（ranks / pathfinder / eAcs）

- **[`e-asi/ranks`](https://github.com/e-asi/ranks)**：基于分片 Actor 与有序共享表构建的**高并发多维度实时排行榜引擎**，支持积分同分时间戳决胜、Top-N 区间分页、名次反查与跨周期快照重置。
- **[`e-asi/pathfinder`](https://github.com/e-asi/pathfinder)**：纯 `.cer` 高性能网格、六边形（Hex）与分层寻路算法套件，完整覆盖 **A\*、双向 BiA\*、BFS、流场（FlowField）、跳点搜索（JPS / 六边形 HJPS）以及动态分层寻路（DHPA\* / DHPA-JPS）**，在 Cranelift JIT 下直接跑出原生级大规模地图寻路吞吐。
- **[`e-asi/eAcs`](https://github.com/e-asi/eAcs)**：高性能 **Aho-Corasick（AC 自动机）敏感词匹配与抗干扰脱敏引擎**，支持跳过中间穿插符号/空白字符的噪声穿透匹配，并可将万级词库直接预编译为静态零堆分配的 `.cer` 自动机代码模块。

## 五、典型业务场景选型速查表

实际立项时，可按业务形态直接组合上述三层官方组件，无需引入外部杂乱依赖：

| 业务形态 | 接入与协议层 | 状态、存储与编排层 | 工程化、日志与运维层 |
| :--- | :--- | :--- | :--- |
| **高并发 API / AI 多智能体流式网关** | `eWSrv`（H1/H2/H3 + WS 鉴权 + 增量 SSE）+ `eWCli`（双层池 + 流式 LLM 调用） | `cache_table` + `supervisor` + `eFaw` + `port`（隔离工具子进程） | `eLog`（结构化 JSON / 动态 Trace）+ `observer` |
| **百万长连接实时游戏服** | `eNet`（`Packet2`/`Packet4` / `DirectUdp` / PROXY v2）+ `genProto`（五端协议） | `process` / `actor` + `eCas`（脏位回写事务）+ `eMysql` / `ePgdb` + `ranks` + `pathfinder` + `eAcs` | `genCfgs`（配表直编）+ `gTimer`（按实体 ID 防 ABA 定时）+ `eLog` + `.cpr` 签名热更 |
| **低延迟撮合、风控与计费引擎** | `eWSrv` 或 `eNet` + `node_message` / `erpc` 集群互联 | `decimal` / `bigint` + `ordered_set_table` / `zset_table` + `glock`（免死锁多键事务锁） | `disk_log` / `dets` 本地审计 + `eLog`（`error` 强制 `fsync`）+ `utTc` |
| **高频迭代集群研发与热演进** | `distributed` + `cel-noded` | `compile` + `code:atomic_load` + Actor `reserved` 状态槽兼容 | `eMake`（拓扑增量编译）+ `eSync`（实时监听跨节点热同步）+ `cel shell` |

在工程根目录的 `cel.config` 中，只需用标准配置即可声明官方生态库依赖并通过 `cel get-deps` 拉取锁定：

```erlang
{app, my_realtime_service}.
{entry, "main"}.
{src_dirs, ["src", "../../stdlib/eWSrv/src", "../../stdlib/eWCli/src", "../../stdlib/eNet/src", "../../stdlib/eLog/src", "../../stdlib/gTimer/src", "../../stdlib/eSync/src"]}.
{deps, [
    {genProto, {git, "https://github.com/e-asi/genProto.git", {branch, "main"}}},
    {ePgdb,    {git, "https://github.com/e-asi/ePgdb.git",    {branch, "main"}}},
    {eCas,     {git, "https://github.com/e-asi/eCas.git",     {branch, "main"}}}
]}.
```

如需查阅任意 Tier-1 内置模块的精确函数签名并在浏览器中直接修改运行，请打开顶栏**标准库**页面或阅读[《标准库使用约定》](../api/使用约定.md)。
