# 《Cel 趣学指南》：从不可变算式到分布式高可用系统

欢迎来到全新升级的 **《Cel 趣学指南》（Learn You Some Cel for Great Good!）**。

本指南致敬 Fred Hébert 的经典著作《Erlang 趣学指南》，遵循**“直觉故事引入 $\rightarrow$ 先亲手踩坑再推导出抽象 $\rightarrow$ 保持冷静工程思辨 $\rightarrow$ 100% 可编译运行实战”**的五卷 25 章叙事体系。你将从一条最简单的毫秒到期加法写起，亲手掌握 Cel 的**编译期静态代数类型、零拷贝所有权借用、C1M 百万级轻量进程、零开销单态化 OTP 行为模式（`GenServer` / `gen_statem` / `supervisor` / `application`）、在线签名热升级、`{active, once}` 套接字流控、并发竞态猎杀、`ETS` 共享内存表家族**，直至在终章搭建起支持**跨节点自动故障切换（Failover）与优雅接管（Takeover）**的分布式任务调度系统。

本书全部 25 章与官网在线双语交互课程（`examples/cel-website`）严格 1:1 编号同源，每章配套的 `docs/tutorial/examples/ch01..ch25_*.cer` 均可在无 I/O 沙箱下一键编译运行。

## 全书五卷 25 章导读目录

### 第一卷 · 函数式基石、静态铠甲与零拷贝所有权（第 01–09 章）

1. [第 01 章 · 启程：在 Shell 里撬动不可变与位数据的世界](01-starting-out.md)（`examples/ch01_starting_out.cer`）
2. [第 02 章 · 模块与第一个 `.cer` 程序：最小接口与编译闭环](02-modules-and-programs.md)（`examples/ch02_modules_and_programs.cer`）
3. [第 03 章 · 函数的艺术：多子句模式匹配、卫语句与分支哲学](03-functions-and-pattern-matching.md)（`examples/ch03_pattern_matching.cer`）
4. [第 04 章 · 编译期铠甲：静态类型、代数类型与泛型 `Trait`](04-static-types-and-traits.md)（`examples/ch04_types_and_traits.cer`）
5. [第 05 章 · 零拷贝的秘密：所有权、借用 `&` 与范围迭代](05-ownership-and-borrowing.md)（`examples/ch05_ownership_and_borrowing.cer`）
6. [第 06 章 · 递归、尾调用优化与高阶闭包](06-recursion-and-higher-order.md)（`examples/ch06_recursion_and_closures.cer`）
7. [第 07 章 · 与错误共舞：`Result`、`?`、`defer` 与故障边界](07-errors-exceptions-and-defer.md)（`examples/ch07_errors_and_defer.cer`）
8. [第 08 章 · 用函数式思维解题：逆波兰计算器与希思罗最优路径](08-solving-problems-functionally.md)（`examples/ch08_functional_algorithms.cer`）
9. [第 09 章 · 数据容器百宝箱与二进制协议帧拆包](09-data-structures-and-binaries.md)（`examples/ch09_containers_and_binaries.cer`）

### 第二卷 · C1M 并发漫游与进程容错原语（第 10–13 章）

10. [第 10 章 · 并发编程漫游指南：海豚进程、邮箱与公平抢占](10-concurrency-hitchhikers-guide.md)（`examples/ch10_concurrency_dolphins.cer`）
11. [第 11 章 · 有状态进程、超时与选择性接收的真相](11-stateful-processes-and-timeouts.md)（`examples/ch11_fridge_and_timeouts.cer`）
12. [第 12 章 · 链接、监控器与命名进程的竞态陷阱](12-links-monitors-and-race-conditions.md)（`examples/ch12_links_monitors_and_critic.cer`）
13. [第 13 章 · 手搓第一个并发应用：定时提醒与任务调度器初版](13-designing-concurrent-scheduler.md)（`examples/ch13_concurrent_scheduler_v1.cer`）

### 第三卷 · OTP 行为模式、监督树与应用架构（第 14–19 章）

14. [第 14 章 · 步入 OTP 殿堂：从手写 `my_server` 到零开销 `GenServer`](14-otp-and-gen-server.md)（`examples/ch14_otp_gen_server.cer`）
15. [第 15 章 · 驯服有限状态机：`gen_statem` 与双人交易异步协议](15-finite-state-machines-and-trade.md)（`examples/ch15_statem_and_trade.cer`）
16. [第 16 章 · 事件解耦与广播：冰壶记分牌、`pg` 进程组与结构化 `logger`](16-event-broadcast-pg-and-logger.md)（`examples/ch16_event_pg_and_logger.cer`）
17. [第 17 章 · 谁来监督监督者：故障隔离策略与暴躁乐队排练](17-supervisors-and-band-rehearsal.md)（`examples/ch17_band_supervisors.cer`）
18. [第 18 章 · 洋葱理论、错误内核与有界进程池 `ppool`](18-onion-theory-and-process-pool.md)（`examples/ch18_onion_and_ppool.cer` + `examples/projects/ppool-project/`）
19. [第 19 章 · 组装完整 OTP 应用：`application` 控制器与持久化调度器](19-building-otp-applications.md)（`examples/ch19_otp_app_and_snapshots.cer` + `examples/projects/scheduler-otp-project/`）

### 第四卷 · 打包发布、在线热升级、套接字流控与测试体系（第 20–22 章）

20. [第 20 章 · 打包交付与在线热升级：从便携包到不停机状态迁移](20-packaging-and-hot-upgrades.md)（`examples/ch20_packaging_and_hot_upgrade.cer`）
21. [第 21 章 · 走出黑屋的套接字：向量写、UDP 与 TCP `{active, once}` 服务](21-sockets-udp-tcp-and-active-once.md)（`examples/ch21_sockets_and_active_once.cer`）
22. [第 22 章 · 从确定性单测到并发竞态猎杀：`test` 框架与系统测试套件](22-unit-and-concurrency-testing.md)（`examples/ch22_testing_and_race_hunting.cer`）

### 第五卷 · 并发共享存储与分布式高可用终章（第 23–25 章）

23. [第 23 章 · 突破单进程瓶颈：`ETS` 共享内存表家族与 `DETS` 持久化](23-ets-shared-tables-and-dets.md)（`examples/ch23_ets_shared_tables.cer`）
24. [第 24 章 · 黑暗森林里的分布式编程：八大谬误、CAP 与安全集群互联](24-distributed-fallacies-cap-and-rpc.md)（`examples/ch24_distributed_cap_and_erpc.cer`）
25. [第 25 章 · 高可用终章：分布式 OTP 应用、故障切换与接管实战](25-distributed-failover-and-takeover.md)（`examples/ch25_failover_and_takeover.cer` + `examples/projects/cluster-8ball-project/`）

## 主线实战项目“定时任务调度器”跨卷演进地图

| 演进里程碑 | 所在章节 | 核心架构突破 |
| :--- | :--- | :--- |
| **v0 · 纯函数规则核** | 第 01、02、04、07 章 | 到期时间下溢安全算式、`Vec<Task>` 筛选、`Outcome` 退避重试纯状态推演 |
| **v1 · 纯 C1M 进程调度器** | 第 13 章 | 客户端订阅、`timer:send_after` 单调时间轮挂载、`timer:cancel` 幂等取消与优雅停机 |
| **v2 · 受监督持久化 OTP 应用** | 第 14、17、19 章 | 单态化 `behaviour(gen_server).`、`OneForOne` 监督树自愈、版本化 JSON 快照校验恢复 |
| **v3 · 可打包热更的网络服务** | 第 20、21、22 章 | `.cps` 便携交付、`code_change` 状态迁移、`write_vectored` + `{active, once}` TCP 接入与三点边界/并发测试 |
| **v4 · 高可用分布式主备服务** | 第 23、24、25 章 | `ordered_set_table` 时间窗口索引、`erpc` 白名单仲裁、`Failover` / `Takeover` 纪元围栏幂等接管 |

## 一键运行与本地实验验证

```bash
# 运行任意单章沙箱示例（第 01–25 章全部支持 --no-io 直接运行）
cel run docs/tutorial/examples/ch08_functional_algorithms.cer --no-io --json
cel run docs/tutorial/examples/ch14_otp_gen_server.cer --no-io --json
cel run docs/tutorial/examples/ch25_failover_and_takeover.cer --no-io --json

# 运行三大综合多模块工程测试套件
cel test docs/tutorial/examples/projects/ppool-project --json
cel test docs/tutorial/examples/projects/scheduler-otp-project --json
cel test docs/tutorial/examples/projects/cluster-8ball-project --json
```
