# 《Cel 趣学指南》全书重构与官网双语交互同步升级规划（五卷 28 章完备版）

> **代码与文档基线**：`next_perf` @ `4d993cb1`  
> **对标经典蓝本**：Fred Hébert 著《Erlang 趣学指南》（*Learn You Some Erlang for Great Good!*，全书引言、第 1–30 章及附录 A，共 494 页）  
> **覆盖双端载体**：  
> 1. `docs/tutorial/`（书级深度图文长文教程 + `docs/tutorial/examples/` 可编译运行的完整 `.cer` 源码与工程集）  
> 2. `examples/cel-website/frontend/{guide.ts, guide-data.ts, guide-workshop.ts}`（官网中英双语在线交互课程、右侧实时沙箱练习、“先猜后跑”推演工坊与本地项目包）  
> **核心目标**：继承《Erlang 趣学指南》“冷幽默直觉类比 + 先亲手踩坑再推导出抽象 + 保持冷静工程思辨”的经典教学弧线，同时补齐第一卷**现代人体工学语法糖、全部标准库数据结构的固有方法与基础 CRUD/组合子 API** 系统基石，彻底扭转早期教程“篇幅单薄、双端割裂、停留在旧版 `actor Name` 兼容层、缺失 C1M 轻量进程与完整 OTP/分布式体系”的现状，将“定时任务调度器”无缝升格为贯穿全书五卷 28 章的综合实战主线。

## 一、早期《Cel 趣学指南》深度诊断与重构原则

### 1.1 早期教程双端现状与核心短板

通过对初始 `docs/tutorial/` 与 `examples/cel-website/frontend/guide*.ts` 的全量核查，重构解决了以下结构性断层：

| 诊断维度 | 初始状态 | 对照《Erlang 趣学指南》与现代工程需求的核心升级 |
| :--- | :--- | :--- |
| **1. 双端目录割裂且体量过薄** | `docs/tutorial/` 仅有前 11 课残桩（总计 615 行）；官网虽有 21 课但双端编号与内容脱节 | 建立五卷 28 章双端 1:1 同源体系，每章标配故事引入、机制推导、API 速查表、保持冷静工程专栏、Erlang 对照与动手推演 |
| **2. 现代语法糖与全数据结构 API 缺位** | 仅零星点选了 `Vec`、`Map`、`String`、`Binary` 的个别函数，现代语法糖与十余种标准库容器未系统讲解 | 第一卷扩容至 12 章，系统讲透插值、`|>`/`|>>` 双管道、`|x|` 短闭包、`?.`/`??`/`as?`、具名默认参数、带标签循环、`maybe`、`codec` 以及全部线性/关联/树形/队列/组合子/高精度与动态值容器的固有方法与基础 API |
| **3. 并发主线停留在旧兼容语法** | 旧版全部基于 `actor Name` 兼容层编写 | 全面覆盖 C1M 轻量进程原语（`process:spawn`、`spawn_link`、`spawn_monitor`、`!`、`receive ... after`、`trap_exit`、`'kill' -> 'killed'`）以及零开销单态化 `behaviour(gen_server).`、`gen_statem`、`supervisor` 与 `application` |
| **4. 高阶生产工程能力补齐** | 仅覆盖单连接逐行 TCP、5 条基础单测与 `.cps` 脚本打包 | 完整补齐洋葱理论与错误内核、`ppool` 有界进程池、签名热发布与 `code_change`、`{active, once}` 套接字流控、并发竞态压力测试、`ETS`/`DETS` 共享表家族及跨节点分布式集群与故障切换 |

### 1.2 四条教学设计铁律（继承 Fred Hébert 精髓并突出 Cel 特质）

1. **“先痛过，再抽象”的推导式叙事 + 完备 API 地图**：既用鲜活故事建立心智直觉，又在第一卷第 08、10、11、12 章及第五卷第 26 章给出标准库全部数据结构的真实固有方法与模块 CRUD API 速查表。
2. **每章标配“保持冷静（Keep It Cool）”工程思辨框**：坦诚交代适用边界（原子表 `1,048,576` 上限与白名单解码、`as?` 边界防吞错、TCP 粘包流边界、阿姆达尔定律串行瓶颈、CAP 定理与无跨表回滚事务的 ETS 边界）。
3. **零悬空旧资产——现役课程全量有机融入**：原语法案例按认知顺序织入第一、二卷；“定时任务调度器（Task Scheduler）”从第 01 章的到期算式起步，在第 16 章成为首个纯进程并发应用，在第 17/20/22/23/24/28 章一路演进为**受监督、带版本快照、支持 `{active, once}` 网络接入、可签名热升级、可跨节点主备接管的工业级分布式 OTP 服务**。
4. **双端 1:1 编号同源 + 100% 自动化编译运行门禁**：`docs/tutorial/` 的 28 章与官网 `examples/cel-website` 的 28 课严格共享同一套章节编号与核心示例代码，100% 通过 Cranelift JIT `--no-io --json` 自动化门禁。

## 二、全书五卷 28 章完整架构与《Erlang 趣学指南》逐章映射总表

### 第一卷：函数式基石、现代语法、所有权与全数据结构 API（第 01–12 章）

| 章节编号与标题 | 对标《Erlang 趣学指南》章节 | 吸收整合的课程与模块 | 本章核心讲解脉络、基础 API 覆盖与“保持冷静”思辨点 |
| :--- | :--- | :--- | :--- |
| **01 · 启程：在 Shell 里撬动不可变与位数据的世界** | 引言 + 第 1 章（1.1–1.3）+ 附录 A.1 | 原第 01 课 `clock.cer` | 引用透明性；`cel shell` 句点提交；整数进制、`u64`/`i64`/`f64`、短路 `andalso`/`orelse`、比较运算符；`'atom'`、元组 `{...}` 与初识 `<<r:8, g:8, b:8>>`。**保持冷静**：原子表 `1,048,576` 上限。 |
| **02 · 模块与第一个 `.cer` 程序：最小接口与编译闭环** | 第 2 章（2.1–2.5） | 原第 02 课 `deadline.cer` | `module`、`export [fn/arity]` 与显式模块前缀规范；箭头函数体与逗号顺序求值；`cel check` 与 `cel run --json` 中 `stdout` 和 `result` 的职责分离；禁环形依赖。 |
| **03 · 函数的艺术：多子句模式匹配、卫语句与分支哲学** | 第 3 章（3.1–3.5）+ 附录 A.2–A.3 | 原第 12 课 `latency_band.cer` | 多子句函数头解构；`^var` 钉住匹配；`when` 纯卫语句；穷尽 `if ... _ -> ... end` 与 `case ... of`；`,` / `;` / `.` 标点口诀。 |
| **04 · 编译期铠甲：静态类型、代数类型与泛型 `Trait`** | 第 4 章 + 第 30 章（Dialyzer 全章提前） | 原第 03 课 + 原第 17 课 | 复刻动物园 `zoo` 喂食器案例，对比静态代数类型与乐观成功类型化；详解 `struct`、`enum`、`Option<T>` 及 `<T: Area>` 泛型单态化 `Trait`。 |
| **05 · 零拷贝的秘密：所有权、借用 `&` 与范围迭代** | Cel 原创核心章 | 原第 13 课 + 原第 19 课 | 值唯一所有权、尾次使用自动移动、多次只读借用 `&readings`、显式 `clone()` 成本，以及 `0..=10 by 5` 步进区间与 `for`/`while` 循环。 |
| **06 · 递归、尾调用优化与高阶闭包** | 第 5 章 + 第 6 章 | 原第 18 课 `calibrate_readings.cer` | 调用栈增长 vs 尾递归累加器（TCO）；`Fn<...>` 函数类型、带显式环境捕获清单的闭包 `fn[bias: i64 = offset](n)` 及 `lists:map/filter/foldl`。 |
| **07 · 与错误共舞：`Result`、`?`、`try / catch / after`、`defer` 与故障边界** | 第 7 章（7.1–7.4） | 原第 06 课 + 原第 16 课 + `exception` | 三轨容错分工：`Result<T, E>` + `?` 零开销传播、Erlang 四段式 `try ... of ... catch Class:Reason[:Stack] -> ... after ... end`（含 `of` 尾安全隔离、显式类别防裸 `catch` 漏捕、`exception:throw/raise/stacktrace`）以及同源折叠为嵌套 `try ... after` 的抗崩溃 LIFO `defer`。 |
| **08 · 现代人体工学语法：插值、双管道、受检转型与模式流水线** | Cel 现代语法糖专章 | 覆盖 `syntax_p0/p1` & `pipe_last` | 字符串插值 `"${expr}"`（非移动借用）、`char` 字面量 `c'λ'` 与 `to_string`；首参管道 `|>` 与尾参管道 `|>>`（及 `?` 串联）；轻量短闭包 `|x| ...`；可选链 `?.`、空值合并 `??` 与全数值位宽受检转型 `as?`；默认参数与 `=>` 具名传参、多子句返回类型继承；带标签嵌套循环 `break outer` / `continue outer` 与 `maybe ... ?= ... else ... end` 异构模式流水线。 |
| **09 · 用函数式思维解题：逆波兰计算器与希思罗最优路径** | 第 8 章（8.1–8.2） | 双算法综合检阅课 | ① RPN 逆波兰计算器（栈折叠归约 + 非法表达式边界拦截）；② 希思罗机场到伦敦双轨动态规划最短路折叠求解。 |
| **10 · 线性数据结构与基础 API 全解：`Vec`、`List`、`String` 与 `Binary`** | 第 1.3 节 + 第 5–6、9 章序列深化 | `vec`、`lists`、`list`、`string`、`binary` | 定长数组 `Array<T;N>` vs `Vec<T>`（`.push/.pop/.insert/.remove/.reverse/.reserve/.capacity/.len/.clear` + `vec` 切片检索与 `lists` 排序分组 API）vs 持久化单链表 `list::List<T>`（`cons`/`uncons`）；`String` 固有方法、`string` 模块与字节/字素簇双尺度测量；`Binary` 固有方法、`binary` 模块（十六进制/Base64/检索切分）、有符号/字节序位段修饰符与 3×3 正交推导式。 |
| **11 · 关联与树形数据结构 API 全解：`Map`、集合、有序树、双端队列与栈** | 第 9 章（9.1–9.6 全容器巡礼） | `maps`、`proplists`、`sets`、`ordsets`、`gb_trees`、`tree`、`queue`、`stack` | `struct` 默认字段与 `..old` 展开更新；`Map<K, V>` 固有方法、零库存 `Some(0)` vs `None`、**纯值复合 Tuple/Struct 键**与 `maps` 全套 CRUD/合并/投影 API；`proplists` 重复键配置查询；`sets` 与 `ordsets` 交并差对称集合运算；`gb_trees` 平衡搜索树增删改查与升序 `iterator/next` 及 `tree` 二叉树折叠；`queue` 双栈 FIFO 与双端 `in_r/out_r/peek_r` 及 `stack` LIFO API。 |
| **12 · 组合子、自动编解码 `codec` 与高精度/动态值容器 API** | 第 7、9、26 章序列化与精确数值收束 | `option`、`result`、`codec`、`json`、`term`、`decimal`、`bigint` | `option` 与 `result` 链式组合子（`map/map_err/and_then/or_else/unwrap_or`）；一行 `struct/enum ... codec` 自动合成 `to_json/from_json/to_term/from_term` 及缺省/冗余字段协议平滑演进；动态 `json` DOM 模块；`term::Term` 构造与默认 6 原子沙箱 `binary_to_term` vs 白名单 `binary_to_term_with_atoms`；金融十进制 `decimal` 与任意精度大整数 `bigint` 基础 API。 |

### 第二卷：C1M 并发漫游与进程容错原语（第 13–16 章）

| 章节编号与标题 | 对标《Erlang 趣学指南》章节 | 核心脉络 |
| :--- | :--- | :--- |
| **13 · 并发编程漫游指南：海豚进程、邮箱与公平抢占** | 第 10 章（10.1–10.4） | 并发 vs 并行；C1M `320B ProcessSlot` 与 `4000 Reductions` 抢占；`process:spawn`、`!`、`receive` 与尾递归常驻海豚。 |
| **14 · 有状态进程、超时与选择性接收的真相** | 第 11 章（11.1–11.4） | 冰箱进程 `fridge`；`receive ... after` 超时、`after 0` 排空信箱与唯一 `Ref` 书签抗乱序串包。 |
| **15 · 链接、监控器与命名进程的竞态陷阱** | 第 12 章（12.1–12.3） | `link` / `spawn_link`、`trap_exit`、`'kill' -> 'killed'` 一步降级、`monitor` / `demonitor(..., true)` 与乐评人竞态根治。 |
| **16 · 手搓第一个并发应用：定时提醒与任务调度器初版** | 第 13 章（13.1–13.8） | 主线任务调度器 v1：融合 `evserv` 与运行时 `timer:send_after` / `timer:cancel` 单调分层时间轮及优雅停机。 |

### 第三卷：OTP 行为模式、监督树与应用架构（第 17–22 章）

| 章节编号与标题 | 对标《Erlang 趣学指南》章节 | 核心脉络 |
| :--- | :--- | :--- |
| **17 · 步入 OTP 殿堂：从手写 `my_server` 到零开销 `GenServer`** | 第 14 章（14.1–14.5） | 编译期单态化 `behaviour(gen_server).`、`init_continue`、异步 `From<R>` 转交回复与主线调度器 `GenServer` 重构。 |
| **18 · 驯服有限状态机：`gen_statem` 与双人交易异步协议** | 第 15 章（15.1–15.6） | 双人对等交易状态机 `trade_fsm`、`Pid` 全序主从仲裁、`postpone` 与超时世代防幽灵定时器。 |
| **19 · 事件解耦与广播：冰壶记分牌、`pg` 进程组与结构化 `logger`** | 第 16 章（16.1–16.3） | 冬奥冰壶播报总线：用 `pg` 多消费者独立信箱广播 + `persistent_term` 门控结构化 `logger` 取代串行阻塞的 `gen_event`。 |
| **20 · 谁来监督监督者：故障隔离策略与暴躁乐队排练** | 第 17 章（17.1–17.4） | 摇滚乐队 `band_supervisor`：`OneForOne` / `OneForAll` / `RestForOne`、`Permanent` / `Transient` / `Temporary` 与重启熔断预算。 |
| **21 · 洋葱理论、错误内核与有界进程池 `ppool`** | 第 18 章（18.1–18.6） | 错误内核分层、`init_continue` 破解父子监督同步死锁、`queue::Queue` + `From<R>` 有界排队进程池（附 `projects/ppool-project/`）。 |
| **22 · 组装完整 OTP 应用：`application` 控制器与持久化调度器** | 第 19 章 + 第 20 章 | `application` 拓扑依赖启动与失败逆序回滚、版本化 JSON 快照落盘校验与断点恢复（附 `projects/scheduler-otp-project/`）。 |

### 第四卷：打包发布、在线热升级、套接字流控与测试体系（第 23–25 章）

| 章节编号与标题 | 对标《Erlang 趣学指南》章节 | 核心脉络 |
| :--- | :--- | :--- |
| **23 · 打包交付与在线热升级：从便携包到不停机状态迁移** | 第 21 章 + 第 22 章 | `.ccm` / `.cps` / `.cpl` 确定性打包、Ed25519 签名发布校验与 `StateV1 -> StateV2` 在线状态迁移。 |
| **24 · 走出黑屋的套接字：向量写、UDP 与 TCP `{active, once}` 服务** | 第 23 章（23.1–23.5） | `write_vectored` 零拼接分段发送、长度头分帧以及兼具事件驱动与 TCP 窗口背压的 `{active, once}` 令牌流控。 |
| **25 · 从确定性单测到并发竞态猎杀：`test` 框架与系统测试套件** | 第 24 章 + 第 28 章 | 三点边界单测、随机属性缩减测试、`defer` 进程夹具清理与会议室三件套多进程并发竞态猎杀。 |

### 第五卷：并发共享存储与分布式高可用终章（第 26–28 章）

| 章节编号与标题 | 对标《Erlang 趣学指南》章节 | 核心脉络 |
| :--- | :--- | :--- |
| **26 · 突破单进程瓶颈：`ETS` 共享内存表家族与 `DETS` 持久化** | 第 25 章 + 第 29 章 | 完整覆盖 `ets`、`ordered_set_table`、`bag_table`、`duplicate_bag_table`、`cache_table`、`zset_table`、`persistent_term`、`dets` 与 `disk_log` 的基础 CRUD API 与“单写者护不变量 + 全并发开放读”架构。 |
| **27 · 黑暗森林里的分布式编程：八大谬误、CAP 与安全集群互联** | 第 26 章（26.1–26.11） | 僵尸营地故事拆解八大网络谬误、CAP 与 Quorum 仲裁，以及默认导出白名单 + 原子白名单的 `erpc` 安全集群调用。 |
| **28 · 高可用终章：分布式 OTP 应用、故障切换与接管实战** | 第 27 章 + 全书后记 | 神奇 8 号球与主线分布式任务调度器终极封板：`Normal` / `Failover` / `Takeover` 与单调纪元围栏幂等接管（附 `projects/cluster-8ball-project/`）。 |

## 三、`docs/tutorial/` 与官网 `examples/cel-website` 双端同源架构

```text
docs/tutorial/
  README.md                                      # 全书五卷 28 章总目录与主线项目演进地图
  01-starting-out.md .. 12-combinators-codecs-and-value-types.md   # 第一卷（第 01–12 章）
  13-concurrency-hitchhikers-guide.md .. 16-designing-concurrent-scheduler.md  # 第二卷（第 13–16 章）
  17-otp-and-gen-server.md .. 22-building-otp-applications.md      # 第三卷（第 17–22 章）
  23-packaging-and-hot-upgrades.md .. 25-unit-and-concurrency-testing.md       # 第四卷（第 23–25 章）
  26-ets-shared-tables-and-dets.md .. 28-distributed-failover-and-takeover.md  # 第五卷（第 26–28 章）
  examples/
    ch01_starting_out.cer .. ch28_failover_and_takeover.cer        # 28 个 100% --no-io 可运行的单文件沙箱源码
    projects/
      ppool-project/
      scheduler-otp-project/
      cluster-8ball-project/
```

官网 `examples/cel-website` 五卷阶段区间映射（`frontend/guide.ts`）：
- `stages = [[0, 12], [12, 16], [16, 22], [22, 25], [25, 28]]`
- `frontend/guide-data.ts`、`frontend/guide-workshop.ts` 与 `scripts/check-tutorial.mjs` 全量保持 **28/28** 中英双语正文、保持冷静提示框、推理工坊与磁盘 `.cer` 源码逐字节一致校验。
