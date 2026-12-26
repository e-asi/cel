# 《Cel 趣学指南》全书重构与官网双语交互同步升级规划

> **代码与文档基线**：`next_perf` @ `0fa1582b`  
> **对标经典蓝本**：Fred Hébert 著《Erlang 趣学指南》（*Learn You Some Erlang for Great Good!*，全书引言、第 1–30 章及附录 A，共 494 页）  
> **覆盖双端载体**：  
> 1. `docs/tutorial/`（书级深度图文长文教程 + `docs/tutorial/examples/` 可编译运行的完整 `.cer` 源码与工程集）  
> 2. `examples/cel-website/frontend/{guide.ts, guide-data.ts, guide-workshop.ts}`（官网中英双语在线交互课程、右侧实时沙箱练习、“先猜后跑”推演工坊与本地项目包）  
> **核心目标**：继承《Erlang 趣学指南》“冷幽默直觉类比 + 先亲手踩坑再推导出抽象 + 保持冷静工程思辨”的经典教学弧线，彻底扭转现役教程“篇幅单薄、双端割裂、停留在旧版 `actor Name` 兼容层、缺失 C1M 轻量进程与完整 OTP/分布式体系”的现状，将现有 11 课“定时任务调度器”无缝升格为贯穿中后段的综合实战主线。

## 一、现役《Cel 趣学指南》深度诊断与重构原则

### 1.1 现役教程双端现状与四大核心短板

通过对 `docs/tutorial/`（12 份 Markdown + 16 份示例源码）与 `examples/cel-website/frontend/guide*.ts`（21 课双语交互数据）的全量核查，当前教程存在四处结构性断层：

| 诊断维度 | 现役状态（`0fa1582b`） | 对照《Erlang 趣学指南》的核心差距 |
| :--- | :--- | :--- |
| **1. 双端目录割裂且体量过薄** | `docs/tutorial/` 仅有前 11 课（总计 615 行，单课仅 35–107 行）；官网 `guide-data.ts` 虽有 21 课，但后 10 课未同步至 `docs/tutorial/`，且官网每课正文仅 1 段约 120 字 | 退化成了“微语法速查卡片”，缺少概念心智模型建立、错误示范对比、边界陷阱拆解与承上启下的章节叙事感 |
| **2. 并发主线停留在旧兼容语法** | 第 04、05、07、21 课全部基于旧版 `actor Name { state { ... } }` 与 `supervise(Worker, "transient", ...)` 兼容层编写 | 完全漏掉了 Cel 最核心的 C1M 轻量进程原语（`process:spawn`、`spawn_link`、`spawn_monitor`、`!`、`receive ... after`、`trap_exit`、`'kill' -> 'killed'`）以及零开销单态化 `behaviour(gen_server).`、`gen_statem`、声明式 `supervisor` 与 `application` |
| **3. 高阶工程能力大片空白** | 仅覆盖了单连接逐行 JSON TCP、5 条基础单测与 `.cps` 脚本打包 | 缺失尾递归累加器、函数式经典算法实战、`try/catch/after` 与 `defer`、洋葱理论与错误内核、有界进程池、签名热发布与 `code_change`、`{active, once}` 套接字流控、并发竞态压力测试、`ETS`/`DETS` 共享表家族及跨节点分布式集群与故障切换 |
| **4. 静态类型与所有权王牌出现太晚且孤立** | 泛型 `Trait`、闭包捕获、借用 `&` 与移动 `move` 被零散塞在官网第 16–19 课独立选学区，与主线脱节 | 原书受限于 Erlang 动态类型，直到第 30 章才用 Dialyzer 补救；Cel 应在第一卷就将“编译期静态类型 + 零拷贝所有权”立为核心心智锚点，直接消除后续并发与 OTP 章节中的 `clone`/移动困惑 |

### 1.2 四条教学设计铁律（继承 Fred Hébert 精髓并突出 Cel 特质）

1. **“先痛过，再抽象”的推导式叙事**：讲 `GenServer` 前先带读者手写海豚、冰箱和第一版定时提醒器，亲眼看到忘写超时、对端秒崩死等、命名进程重启窗口期串包这些真实 bug，再引出 `Ref`、`monitor` 与 `behaviour(gen_server).`，让每一条 OTP 规则都水到渠成。
2. **每章标配“保持冷静（Keep It Cool）”工程思辨框**：原书最受赞誉的特色就是从不神化语言。新指南每章固定设置“保持冷静”专栏，坦诚交代适用边界（例如：不要为射击游戏的每颗子弹开一个进程、阿姆达尔定律串行瓶颈、原子表上限与白名单解码、选择性接收的邮箱堆积代价、CAP 定理下不存在既强一致又分区高可用的银弹）。
3. **零悬空旧资产——21 节现役课程 100% 有机融入**：现役第 12–21 课的 10 个精巧语法案例全部按认知顺序织入第一、二卷；现役第 01–11 课的“定时任务调度器（Task Scheduler）”不再在语法未讲清时仓促硬上 Actor，而是从第 01 章的到期算式起步，在第 13 章成为首个纯进程并发应用，在第 14/17/19/20/21/25 章随所学进阶一路演进为**受监督、带版本快照、支持 `{active, once}` 网络接入、可签名热升级、可跨节点主备接管的工业级分布式 OTP 服务**。
4. **双端 1:1 编号同源 + 100% 自动化编译运行门禁**：`docs/tutorial/` 的 25 章与官网 `examples/cel-website` 的 25 课严格共享同一套章节编号与核心示例代码；官网在线沙箱（`--no-io`）采用“纯内存自包含可运行练习 + 本地多终端/多节点完整项目包（`projectArchive`）”双轨设计，确保每一课在浏览器里都能一键点亮运行。

## 二、全书五卷 25 章完整架构与《Erlang 趣学指南》逐章映射总表

全书按学习心智阶梯划分为 **五卷（5 Parts）、共 25 章**，完整覆盖《Erlang 趣学指南》引言、第 1–30 章及附录 A 的全部核心知识点，并补齐 Cel 独有的静态类型与零拷贝所有权章节：

### 第一卷：函数式基石、静态铠甲与零拷贝所有权（第 01–09 章）

| 新章节编号与标题 | 对标《Erlang 趣学指南》章节 | 吸收整合的现役课程 | 本章核心讲解脉络、特色案例与“保持冷静”思辨点 |
| :--- | :--- | :--- | :--- |
| **01 · 启程：在 Shell 里撬动不可变与位数据的世界** | 引言 + 第 1 章（1.1–1.3）+ 附录 A.1 | 第 01 课 `clock.cer` | 引用透明性与小黑屋送信直觉；`cel shell` 句点提交与会话重放；整数进制、浮点、布尔短路 `andalso`/`orelse`、比较运算符；单引号 `'atom'`、元组 `{...}`、列表与初识 `<<R:8, G:8, B:8>>` 像素位语法。**保持冷静**：原子表 `1,048,576` 上限与绝不把外部字符串转原子的安全铁律。 |
| **02 · 模块与第一个 `.cer` 程序：最小接口与编译闭环** | 第 2 章（2.1–2.5） | 第 02 课 `deadline.cer` | 从 Shell 走向源码文件；`module`、`export [fn/arity]` 最小暴露原则与 `import` 可读性权衡；箭头函数体与逗号顺序求值；`cel check` 静态检查与 `cel run --json` 中 `stdout` 和 `result` 的职责分离；`.ccm` 字节码模块与环形依赖警示。 |
| **03 · 函数的艺术：多子句模式匹配、卫语句与分支哲学** | 第 3 章（3.1–3.5）+ 附录 A.2–A.3 | 第 12 课 `latency_band.cer` | 用函数头解构替代层层嵌套 `if-else`；未绑定变量提取与已绑定变量相等校验；`when` 卫语句与监控延迟分档实战；为什么 `if` 是卫模式而非传统条件语句（Richard O'Keefe 显式完备分支思想）；`case ... of` 复杂解构；附录 A“`,` 读作与、`;` 读作或、`.` 读作完成”模板口诀。 |
| **04 · 编译期铠甲：静态类型、代数类型与泛型 `Trait`** | 第 4 章 + 第 30 章（Dialyzer 全章） | 第 03 课 `task_list.cer` + 第 17 课 `area_trait.cer` | **Cel 核心升级章**：把原书第 30 章提前至地基阶段！复刻原书 30.9 节“小熊猫与乌贼喂食器 `zoo`”案例，直观展示为什么 Dialyzer 的乐观成功类型化会漏报喂错抹香鲸，而 Cel 编译器在第 1 秒就能静态拦截；详解 `struct`、`enum`（彻底取代脆弱的 Tagged Tuple）、`Option<T>`、类型别名、模块私有不透明封装及 `<T: Area>` 泛型单态化 `Trait`。 |
| **05 · 零拷贝的秘密：所有权、借用 `&` 与范围迭代** | Cel 原创核心章（衔接并发无共享） | 第 13 课 `sampling_range.cer` + 第 19 课 `batch_ownership.cer` | 解答核心疑问：“既要进程间零共享内存，又不想像 BEAM 一样每次发消息都深拷贝，Cel 怎么做到的？”详解值唯一所有权、尾次使用自动移动、多次读取时的只读借用 `&readings`（推导式与函数传参）、显式 `clone()` 的精确成本，以及 `0..=10 by 5` 步进范围与 `for`/`while` 零栈循环。 |
| **06 · 递归、尾调用优化与高阶闭包** | 第 5 章（5.1–5.4）+ 第 6 章（6.1–6.3） | 第 18 课 `calibrate_readings.cer` | 阶乘、`duplicate`、`reverse`、`zip` 与快排；调用栈增长 vs 尾递归累加器（TCO/LCO 常数栈空间）与不可变二叉树路径拷贝（结构共享）；一等函数类型 `Fn<...>`、带显式环境捕获清单的闭包 `fn[bias: i64 = offset](n)`（消除隐式变量遮蔽陷阱）及 `lists:map/filter/fold` 抽象。**保持冷静**：声明式双遍历快排的教学价值 vs 直接调用标准库排序与原地向量的工程选择。 |
| **07 · 与错误共舞：`Result`、`?`、`try/catch/after` 与 `defer`** | 第 7 章（7.1–7.4） | 第 06 课 `task_outcome.cer` + 第 16 课 `parse_quantity.cer` | 编译期错误、逻辑错误与运行时故障三分法；**Cel 双轨错误模型**：① 可预期业务分支（库存不足、解析失败、任务重试判定）一律走 `Result<T, E>` 与 `?` 零开销传播；② 异常故障（`error`/`exit`/`throw`）、黑武士 `black_knight` 多异常分类捕获、二叉树深搜 `throw` 非局部跳出，以及 `after` / `defer` 抗崩溃资源清理。**保持冷静**：`try` 保护区内为何不能做无限尾递归循环（须放在 `of` 分支）。 |
| **08 · 用函数式思维解题：逆波兰计算器与希思罗最优路径** | 第 8 章（8.1–8.2） | 新增双算法综合课 | 两个完整可运行的小型算法工程：① **RPN 逆波兰计算器**（用 `Vec` 模拟操作数栈 + `fold` 归约表达式 + 首批边界断言）；② **从希思罗机场到伦敦的最优路径规划**（读取道路权重文本、三元组切分、双轨动态规划折叠求最短路，并用 `application:args()` 从命令行独立运行）。 |
| **09 · 数据容器百宝箱与二进制协议帧拆包** | 第 9 章（9.1–9.6）+ 第 1.3 节深化 | 第 14 课 `stock_lookup.cer` + 第 15 课 `unicode_label.cer` + 第 20 课 `decode_frame.cer` | 从 Erlang 拼凑的元组 `#record` 升级为 Cel 真结构体更新语法 `Task { status: "done", ..task }`；键值存储选型（`Map<K, V>` 区分零库存 `Some(0)` 与未上架 `None`、`proplists`、`gb_trees`）；集合 `sets`/`ordsets` 与双栈 `queue` FIFO 队列；`String` UTF-8 字节预算 vs 字素簇显示计数；长度前缀二进制协议帧 `<<1, size:16/big, body:size/binary>>` 模式拆包与 3×3 广义推导式。 |

### 第二卷：C1M 并发漫游与进程容错原语（第 10–13 章）

| 新章节编号与标题 | 对标《Erlang 趣学指南》章节 | 吸收整合的现役课程 | 本章核心讲解脉络、特色案例与“保持冷静”思辨点 |
| :--- | :--- | :--- | :--- |
| **10 · 并发编程漫游指南：海豚进程、邮箱与公平抢占** | 第 10 章（10.1–10.4） | 新增 C1M 并发入门课 | 并发（Concurrency）与并行（Parallelism）辨析；C1M `320B ProcessSlot` 轻量进程、多核工作窃取与 `4000 Reductions` 公平抢占为什么能抵抗过载抖动；三大并发原语实战：`process:spawn`、`target ! msg`、`receive ... end`，从一次性退出的 `dolphin1` 写到带 `From` 回信地址、尾递归常驻服务循环的 `dolphin3`。**保持冷静**：阿姆达尔定律（50% 串行度上限仅 2 倍加速）与进程环基准测试误区。 |
| **11 · 有状态进程、超时与选择性接收的真相** | 第 11 章（11.1–11.4） | 第 04 课核心思想 + 第 21 课 `correlated_replies.cer` | 冰箱进程 `fridge`：把状态保存在尾递归循环参数中，并用公开 API 函数隐藏底层消息格式；对假 `Pid` 发请求引发永久挂起死锁 $\rightarrow$ 引入 `receive ... after ms` 超时、`timer:sleep` 与 `after 0` 排空邮箱；剖析选择性接收导致 366 条无关消息反复扫描的退化原理，以及 Cel 基于唯一请求引用 `Ref` 的 $O(1)$ 定向收取与未知消息兜底清理。 |
| **12 · 链接、监控器与命名进程的竞态陷阱** | 第 12 章（12.1–12.3） | 新增核心容错原语课 | 把异常处理移出正常业务控制流：双向生死绑定 `link` 与原子创建 `spawn_link`；`process:trap_exit(true)` 将外部崩溃信号转化为普通邮箱消息；异常退出真值表与无法被捕获的终极强杀信号 `'kill' -> 'killed'`（防止强杀沿链接链无差别连锁殉葬）；单向可堆叠 `monitor` / `spawn_monitor` 与 `demonitor(mref, true)` flush 清理；**经典排障高潮**：乐评人 `critic` 命名进程（`register`/`whereis`）在崩溃重启间隙引发的跨进程竞态条件（Race Condition），以及 `Ref + monitor` 的无锁根治方案。 |
| **13 · 手搓第一个并发应用：定时提醒与任务调度器初版** | 第 13 章（13.1–13.8） | 第 04 课 `task_scheduler.cer` + 第 05 课 `alarm.cer` | **主线项目第一次集结**：融合原书 `evserv` 事件提醒器与现役“定时任务调度器”！先冻结客户端-调度器-定时子进程三方消息协议；接入运行时单调时间轮 `send_after` 与 `cancel_timer`（对比原书 50 天超时限制的分段技巧与 Cel 64-bit 毫秒时间轮优势）；实现客户端订阅监控、任务登记/取消、优雅 `shutdown`、简易 `restarter` 守护进程以及首次手工热代码切换实验——并复盘手写样板暴露的 6 处隐患，自然引出 OTP。 |

### 第三卷：OTP 行为模式、监督树与应用架构（第 14–19 章）

| 新章节编号与标题 | 对标《Erlang 趣学指南》章节 | 吸收整合的现役课程 | 本章核心讲解脉络、特色案例与“保持冷静”思辨点 |
| :--- | :--- | :--- | :--- |
| **14 · 步入 OTP 殿堂：从手写 `my_server` 到零开销 `GenServer`** | 第 14 章（14.1–14.5） | 重构升级第 04–05 课调度器 | 用猫咪租赁店 `kitty_server` 先手写提炼通用同步 `call`（内嵌临时 `monitor` 防服务端中途崩溃导致调用方永久卡死！）与异步 `cast` 容器 `my_server`；随后切换到 Cel 编译期零开销单态化的 `behaviour(gen_server).`（`struct State`、强类型请求响应枚举 `enum Call` / `Cast`、`Init::Continue` 快速返回不堵监督器、`From<R>` 异步转交回复、`Hibernate` 空闲瘦身与 `terminate` 清理），并将第 13 章手搓定时任务调度器重构为严谨的 `GenServer`。**保持冷静**：严禁在 `GenServer` 回调内对 `self()` 发起同步 `call` 自死锁。 |
| **15 · 驯服有限状态机：`gen_statem` 与双人交易异步协议** | 第 15 章（15.1–15.6） | 新增状态机与异步协议课 | 从汪星人三态机（坐着/狂吠/摇尾巴 + 状态超时）切入，深入原书最烧脑也最精彩的**双人对等玩家物品交易协议 `trade_fsm`**：为什么两个对等进程互相发同步调用必死锁？两边同时发起交易或一边点就绪一边撤回物品的竞态如何消解？如何用 `Pid` 全序比较选出两阶段提交主导方？全程用 `stdlib/std/gen_statem.cer`（`Machine<S, E>`、`postpone` 推迟事件换态重放、`timeout_generation` 拦截过时幽灵定时器）给出类型安全实现。 |
| **16 · 事件解耦与广播：冰壶记分牌、`pg` 进程组与结构化 `logger`** | 第 16 章（16.1–16.3） | 新增事件总线与日志课 | 复刻冬奥冰壶赛事实时播报系统（硬件记分牌、媒体新闻流动态订阅/退订、赛事比分累加器）；深入拆解原书“保持冷静”框指出的传统 `gen_event` 单进程串行阻塞与 `add_sup_handler` 耦合缺陷，实战演示 Cel 推荐的现代替代范式：**`pg` 进程组多消费者独立邮箱广播 + `logger` 分级结构化 JSON 日志（搭配 `persistent_term` 零锁全局日志阈值切换）**。 |
| **17 · 谁来监督监督者：故障隔离策略与暴躁乐队排练** | 第 17 章（17.1–17.4） | 升级第 07 课 `supervised_worker.cer` | 用著名的“RSYNC 摇滚乐队排练 `band_supervisor`”演绎三大重启策略与三种生命周期：宽容型领队 `OneForOne`、暴脾气连坐领队 `OneForAll`、链式依赖领队 `RestForOne`；不可或缺的主唱 `Permanent`、跑调才重招的鼓手 `Transient`、走了也不补的贝斯手 `Temporary`；详解熔断阈值 `SupFlags`（防无限重启风暴）、逆序优雅停机 `shutdown_ms` vs `brutal_kill`（以及子监督器为何必须无限等待排空）与动态子进程池化管理。 |
| **18 · 洋葱理论、错误内核与有界进程池 `ppool`** | 第 18 章（18.1–18.6） | 新增企业级监督架构实战课 | **架构分水岭章**：精讲 OTP 洋葱理论（Onion Theory）与错误内核（Error Kernel）——将状态划分为静态配置态、可重算动态态与绝不可丢的核心账本态，把高风险 I/O 推向监督树最外层叶子；从零搭建支持并发配额限制的 `ppool` 进程池监督树（`ppool_supersup -> ppool_sup -> ppool_serv + worker_sup`），亲手踩中并修复“`GenServer::init` 内同步调用父监督器 `start_child` 造成双向死锁”的经典陷阱（改用 `Init::Continue` 异步后置初始化），实现 `run`（满载立即拒绝）、`sync_queue`（延迟 `From` 回复排队）与 `async_queue`。 |
| **19 · 组装完整 OTP 应用：`application` 控制器、并发统计与持久化调度器** | 第 19 章 + 第 20 章 | 全面升级第 08 课 `scheduler-project` | 将零散监督树封装为标准 Cel 应用：详解 `cel.config`/`cel.toml` 工程规范、`stdlib/std/application.cer`（`AppSpec` 环境配置表、`Controller` 依赖图拓扑校验启动与中途失败逆序回滚、优雅停机信号 `wait_shutdown`）；实战两个多模块 OTP 应用：① 调用 `ppool` 并发扫描代码库统计正则的 `celcount`（含 CPS 延续流式目录遍历 + `Ref` 记账收齐）；② **主线任务调度器 v2**：接入版本化 JSON 快照落盘、启动前全量校验与跨进程断点恢复，并讲透外部副作用任务的幂等设计边界。 |

### 第四卷：打包发布、在线热升级、套接字流控与测试体系（第 20–22 章）

| 新章节编号与标题 | 对标《Erlang 趣学指南》章节 | 吸收整合的现役课程 | 本章核心讲解脉络、特色案例与“保持冷静”思辨点 |
| :--- | :--- | :--- | :--- |
| **20 · 打包交付与在线热升级：从便携包到不停机状态迁移** | 第 21 章 + 第 22 章（Process Quest 升级） | 全面升级第 11 课 `package_entry.cer` | 对比原书第 22.5 节令人抓狂的 25 步手工 `relup` 流程，展示 Cel 一体化现代交付链路：`cel compile --deterministic` 生成 `.ccm`、`cel escriptize` 生成单文件脚本包 `.cps`、`cel pack` 生成应用包 `.cpl`；进而深入不停机热更新本质（本地调用锁定当前版本 vs 模块限定调用切入新版、`sys:suspend -> code_change -> sys:resume` 冻结时刻协议），实战 Ed25519 签名包 `cel release --check` 与有状态服务在线字段扩充升级，并复现原书第 298 页“子进程无限阻塞在 `accept` 导致无法响应升级被 VM 强杀”的真实生产教训（引出带超时/`accept_or_shutdown` 的重要性）。 |
| **21 · 走出黑屋的套接字：向量写、UDP 与 TCP `{active, once}` 服务** | 第 23 章（23.1–23.5） | 全面升级第 09 课 `network-service` | 为什么循环字符串拼接会制造内存垃圾 $\rightarrow$ 用 `tcp:write_vectored`（Cel 强类型版 `iolist`）一次系统调用零拷贝发送多段缓冲；`udp.cer` 数据报收发；`tcp.cer` 监听、连接与包边界分帧（`Packet2` / `Packet4` / `Line`）；深刻对比三种收包模式：**被动 `recv`（阻塞事件循环） vs 全主动 `active`（外部洪峰直接灌爆进程邮箱 OOM） vs 单次主动 `active_once` / 定额主动 `active_n`（兼具消息驱动优雅性与内核 TCP 窗口自然背压）**；最后用预派生并发 Acceptor 池改造主线任务调度器的网络接入层。 |
| **22 · 从确定性单测到并发竞态猎杀：`test` 框架与系统测试套件** | 第 24 章（EUnit）+ 第 28 章（Common Test） | 全面升级第 10 课 `boundary_test.cer` | 建立从纯函数到多进程系统的三层测试金字塔：① **纯逻辑确定性边界测试**（把时钟作为参数注入，用 `1249 / 1250 / 1251` 三点锁死到期与重试边界，`cel test --filter` 秒级回归）；② **带状态服务的夹具（Fixture）测试**（用 `setup` + `defer`/`after` 确保每次测试独立启停进程与清理临时快照，使用唯一标识避免并行测试名字冲突，搭配 `sys:get_status` 白盒核验内部状态）；③ **并发竞态猎杀测试**（复刻原书第 28.5 节“会议室三方抢订投影仪/房间/座椅 `meeting`”案例，用多进程并行重复压测组主动揪出非原子多步消息交互中的竞态漏洞并完成修复）。 |

### 第五卷：并发共享存储与分布式高可用终章（第 23–25 章）

| 新章节编号与标题 | 对标《Erlang 趣学指南》章节 | 吸收整合的现役课程 | 本章核心讲解脉络、特色案例与“保持冷静”思辨点 |
| :--- | :--- | :--- | :--- |
| **23 · 突破单进程瓶颈：`ETS` 共享内存表家族与 `DETS` 持久化** | 第 25 章（ETS/DETS）+ 第 29 章（Mnesia 核心思想） | 新增高性能共享存储课 | 剖析为什么第 22 章中心化进程注册库在高并发查询下会沦为单点串行瓶颈 $\rightarrow$ 引入运行时脱离单进程堆的并发共享表家族：`ets.cer`（哈希键值表）、`ordered_set_table.cer`（有序键与范围游标 `first`/`next`/`prev`/`last`）、`bag_table.cer` 与 `duplicate_bag_table.cer`、`cache_table.cer`（采样 LRU 缓存）、`zset_table.cer`（有序分值榜）及零锁全局读常量 `persistent_term.cer`；遵循“无事务操作归拥有者进程串行写、单次原子读向全并发开放”的 `regis` 重构实战（吞吐暴涨且接口零改动），并延伸至 `dets.cer` / `disk_log.cer` 本地磁盘持久化与多表一致性事务边界。 |
| **24 · 黑暗森林里的分布式编程：八大谬误、CAP 与安全集群互联** | 第 26 章（26.1–26.11） | 新增分布式核心理论与实战课 | 用原书经典的“僵尸爆发幸存者营地对讲机”故事，逐条击碎**分布式计算八大谬误**（网络可靠、零延迟、无限带宽、大消息阻塞心跳致假死断连、明文 Cookie 当安全认证、拓扑不变、零序列化成本、网络同质）并推导 **CAP 定理与 Quorum 仲裁刻度盘**；实战本机拉起多节点 Cel 集群：`distributed.cer`（`self_node`、`connect`、`peers`、`watch`/`await_down` 节点级监控避免成千上万跨节点进程 link 风暴）与 `erpc.cer`（严格限定导出函数与 `allowed_atoms` 白名单的远程 `call` 及 `multicall` 并行扇出）。 |
| **25 · 高可用终章：分布式 OTP 应用、故障切换与接管实战** | 第 27 章（27.1–27.3）+ 全书后记 | 主线项目终极封板课 | 区分节点真宕机与网络分裂（Split-Brain）的本质难题；详解 `application.cer` 的 `StartType::Normal`、`StartType::Failover(old_node)`（主节点失联后备节点自动拉起接棒）与 `StartType::Takeover(standby_node)`（主节点满血回归后优雅收回服务）；先用轻巧有趣的三节点“分布式神奇 8 号球（Magic 8-Ball）”跑通完整故障切换闭环，最后将贯穿全书的**定时任务调度器**升级为“双节点增量状态同步 + 主备自动故障接管”的高可用分布式服务，并以原书第 22 章著名的“Erlang/Cel 修炼十级深渊图”收官全书。 |

## 三、`docs/tutorial/` 与官网 `examples/cel-website` 双端同源协同架构

为彻底根除双端内容漂移，同时兼顾深度阅读体验与浏览器零配置沙箱交互，采用**“单源示例库 + 分层文稿结构 + 自动化双端构建校验”**架构：

### 3.1 `docs/tutorial/` 仓库书级目录与单章标准六段式结构

将 `docs/tutorial/` 规范化为清晰的编号章节文件与共享可运行示例树（**注**：`docs/tutorial/*.md` 未绑定在 `sync-docs.mjs` 的 44 篇死锁清单中，可独立安全演进而不破坏现有文档中心）：

```text
docs/tutorial/
  README.md                                # 全书导读、五卷学习路线图与主线项目演进地图
  01-starting-out.md                       # 第一卷：第 01–09 章
  02-modules-and-programs.md
  03-functions-and-pattern-matching.md
  04-static-types-and-traits.md
  05-ownership-and-borrowing.md
  06-recursion-and-higher-order.md
  07-errors-exceptions-and-defer.md
  08-solving-problems-functionally.md
  09-data-structures-and-binaries.md
  10-concurrency-hitchhikers-guide.md      # 第二卷：第 10–13 章
  11-stateful-processes-and-timeouts.md
  12-links-monitors-and-race-conditions.md
  13-designing-concurrent-scheduler.md
  14-otp-and-gen-server.md                 # 第三卷：第 14–19 章
  15-finite-state-machines-and-trade.md
  16-event-broadcast-pg-and-logger.md
  17-supervisors-and-band-rehearsal.md
  18-onion-theory-and-process-pool.md
  19-building-otp-applications.md
  20-packaging-and-hot-upgrades.md         # 第四卷：第 20–22 章
  21-sockets-udp-tcp-and-active-once.md
  22-unit-and-concurrency-testing.md
  23-ets-shared-tables-and-dets.md         # 第五卷：第 23–25 章
  24-distributed-fallacies-cap-and-rpc.md
  25-distributed-failover-and-takeover.md
  examples/
    ch01_starting_out.cer                  # 每章 1:1 对应的单文件在线沙箱可运行源码
    ...
    ch25_failover_sim.cer
    projects/                              # 供第 18–25 章本地多文件/多终端/多节点实验的完整工程
      ppool-project/
      scheduler-otp-project/               # 原 scheduler-project 的全功能 OTP 升级版
      cluster-8ball-project/
```

**每篇 `docs/tutorial/<NN>-*.md` 统一采用高可读性六段式结构**（目标篇幅 220–380 行/章，彻底告别 40 行残桩）：
1. **故事引入与问题痛点**：用一个鲜活场景或上一章留下的真实缺陷开篇；
2. **核心机制循序推导**：展示从直觉写法 $\rightarrow$ 暴露缺陷/竞态 $\rightarrow$ 标准惯用写法的完整演进，配清晰的 ASCII/Markdown 时序表或状态迁移表；
3. **“保持冷静（Keep It Cool）”专栏**：点明该特性的性能边界、内存开销与反模式禁忌；
4. **与 Erlang/OTP 的关键异同提示（写给双语背景读者的小贴士）**：简明点出 Cel 因静态类型、所有权或 C1M 单态化带来的写法升级；
5. **完整可运行示例与本地 CLI 实验步骤**：附精确的 `cel check`、`cel run`、`cel test` 或双终端操作指令与预期 JSON 输出；
6. **动手推演挑战（先预测、再修改运行）**：与官网 `guide-workshop.ts` 完全同源的边界改写思考题。

### 3.2 官网 `examples/cel-website` 双语交互课程同步升级方案

1. **升级五卷阶段导航（`frontend/guide.ts`）**：
   - 将 `guide.ts:7, 16, 24` 的 `stages` 数组从原有的 `[[0, 3], [3, 7], [7, 11], [11, 16], [16, 21]]` 升级为与全书五卷严格对齐的 `[[0, 9], [9, 13], [13, 19], [19, 22], [22, 25]]`：
     - 中文阶段名：`["第一卷 · 函数式与静态基石", "第二卷 · C1M 并发与容错", "第三卷 · OTP 行为与监督树", "第四卷 · 发布、热更、网络与测试", "第五卷 · 共享存储与分布式高可用"]`
     - 英文阶段名：`["Part I · Functional & Static Foundations", "Part II · C1M Concurrency & Faults", "Part III · OTP Behaviours & Supervision", "Part IV · Releases, Sockets & Testing", "Part V · Shared Tables & Distribution"]`
2. **扩展 `CourseLesson` 渲染表现力（`frontend/guide-data.ts` & `guide.ts`）**：
   - 在完全向后兼容现有 `CourseLesson` 字段的基础上，允许 `body[lang]` 支持分段文本（`\n\n` 自动渲染为多个 `<p class="guide-prose">`）并新增可选字段 `coolNote?: LessonText`（渲染醒目的“保持冷静 / Keep It Cool”工程警示框）与 `docChapter?: string`（一键跳转阅读深度长文版）；
   - `guide-workshop.ts` 补齐全部 **25 课** 的中英双语“核对推导 / Check your reasoning”挑战卡（目前官网仅前 11 课有 `workshops` 条目，第 12–21 课缺失推演工坊，本次一并补齐至 25/25 全覆盖）。
3. **在线 `--no-io` 沙箱与本地真机实验的双轨衔接策略**：
   - 官网后台 `POST /api/run` 固定以 `--no-io` 模式在隔离预算内执行单文件 `source`（上限 32 KiB）：
     - **第 01–18 章、第 22 章、第 23 章（共 20 章）**：C1M 进程、定时器、`link`/`monitor`、`GenServer`、`gen_statem`、`pg`、`supervisor`、进程池、`test` 并发压测与内存 `ets` 共享表均无需文件或网络权限，**100% 在官网右侧在线编辑器中直接完整运行真实并发逻辑**；
     - **第 19、20、21、24、25 章（共 5 章涉及磁盘快照、签名热发布包、UDP/TCP 套接字与多节点进程）**：延续现役第 08–11 课 `projectArchive: true` 的成熟模式——右侧在线编辑器运行该章核心纯内存状态机/协议编解码/故障接管仲裁程序（`--no-io` 下 100% 绿灯可跑），页面下方 `Run locally` 提供一键下载打包好的多文件练习工程 `.zip` 与双终端 CLI 实验脚本。

## 四、分批实施计划与自动化质量门禁

鉴于全书 25 章深度教程 + 25 个双语官网交互课与推演工坊体量可观，为保证每一章都达到出版级质量且不与当前冻结中的容器底层重构冲突，建议分 **5 个独立可验收批次（按卷推进）** 落地：

| 实施批次 | 交付章节范围 | 同步交付产物 | 自动化验收门禁 |
| :--- | :--- | :--- | :--- |
| **Batch 1：第一卷（基石篇）** | 第 01–09 章 | `docs/tutorial/01..09-*.md` + `examples/ch01..09_*.cer`（完整融合原第 01–03、06、12–20 课精华并新增 RPN/希思罗算法章与 `zoo` 类型对比章） | 全部 9 个 `.cer` 示例 100% 通过 `cel check` 与 `cel run --no-io --json` 输出断言 |
| **Batch 2：第二卷（并发篇）** | 第 10–13 章 | `docs/tutorial/10..13-*.md` + `examples/ch10..13_*.cer`（海豚、冰箱、乐评人竞态修复、第一版纯进程定时任务调度器） | 全部并发示例在 `cel run --no-io --json` 下确定性收敛零挂起、零泄漏 |
| **Batch 3：第三卷（OTP 篇）** | 第 14–19 章 | `docs/tutorial/14..19-*.md` + `examples/ch14..19_*.cer` + `projects/{ppool-project, scheduler-otp-project}` | `GenServer`、`gen_statem` 交易协议、乐队监督树、`ppool` 进程池与 `scheduler-otp-project` 全部通过 `cel test` |
| **Batch 4：第四卷（工程篇）** | 第 20–22 章 | `docs/tutorial/20..22-*.md` + `examples/ch20..22_*.cer`（打包/签名热更、UDP/TCP `{active, once}`、会议室竞态压测） | 本地打包 `.cps`/`.cpl`、快照恢复与并发测试套件 100% 绿灯通过 |
| **Batch 5：第五卷（分布式篇）+ 官网总装** | 第 23–25 章 + `examples/cel-website` 同步 | `docs/tutorial/23..25-*.md` + `README.md` 总目录 + `guide.ts` / `guide-data.ts` / `guide-workshop.ts` 25 课双语全量同步与 `public/` 编译产物 | `npm run check && npm run build` 零类型错误；新增 `check-tutorial.mjs` 校验官网全部 25 课 `source` 在沙箱参数下 100% 运行通过且与预期结果精确吻合 |
