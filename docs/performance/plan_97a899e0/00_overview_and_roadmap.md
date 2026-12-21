# Cel `next_perf @ 97a899e0` 性能测试复盘与下一阶段完整优化总览

* **基线对比**：`next_perf @ 97a899e0`（最新全量 15 套件实测：`cel_97a899e0_benchmark_report.md`） vs `batch2 @ 26211936`（`cel_batch2_benchmark_report.md`）
* **测试环境**：Linux x86_64，2 vCPU，7.8 GiB RAM，`--workers 2`，Release (`opt-level=3, lto=thin`)

---

## 一、`97a899e0` 实测成效与既有路线图完成度核对

本轮提交 `97a899e0` 落地了 **零 `SegmentExit::Await` JIT 内联宿主调用、`SendU64` 批量收发、`cel-store` `CachedReadTxn` 只读事务缓存、`StripedRwLock` 并发修复以及无分支 `select` 折叠**，在多个核心指标上实现了数量级跃升，但对照原定《第 5 节：下一阶段优化路线图》仍有若干核心架构项未彻底完成，且新引入了 **1 个 P0 启动 Panic** 与 **若干局部性能回退**。

### 1.1 原路线图完成状态与剩余差距矩阵

| 原路线图条目 | `97a899e0` 已落地改动 | 最新实测表现 (`97a899e0`) | 剩余问题 / 未完成部分 | 对应独立方案文档 |
| :--- | :--- | :--- | :--- | :--- |
| **新暴露 P0 Bug & 局部回退** | — | `handler-jit` panic；`EtsSet insert` `6.87M → 3.86M/s`；编译 `large` `61.8 → 108.8 ms`；`WS 1MB` `1823 → 881 MB/s` | `--features actor-profile` 下有界邮箱内联快路径漏填 `timing` 且硬编码 `4096` fuel；`StripedRwLock` 双 `SeqCst` `XCHG`；`analyze_binary_slices` 二次方扫描 | [01_p0_bug_and_regressions.md](./01_p0_bug_and_regressions.md) |
| **1. P0 — 高并发连接模型改造（解除 2048 长连接瓶颈 + `http-service`）** | `active.rs` 绕过 `Call`/`mpsc` 直投 `try_send_direct`；`http-service` 固定阻塞 worker 上限从 `8` 调至 `256` | `http-tls-soak`（8 并发）`66,752 ok / 0 err`；`tcp-steady` 64 并发 `222.4K req/s`（全场第一） | **核心未改**：`MAX_IO_FIBERS = 2048` 仍在；`active` 仍退回旧 Mio `Reactor` + `check_all_scopes` $O(N)$ 扫描；连接表仍为大 `RwLock<HashMap>`；`main.cer` 仍是固定 N 阻塞 worker 模型 | [02_p0_million_connections_architecture.md](./02_p0_million_connections_architecture.md) |
| **2. P1 — 小包多协议栈与外部 HTTP 桥接瘦身（目标 70%+ Native）** | `UDP/WS/HTTP2/HTTP3/DNS` 接入 `PACKET4_POINTS` 与 Cranelift JIT 内联宿主调用 | `UDP 64B` **3.84x** (36.6% Native)；`WS 64B` **2.55x** (51.6% Native)；`HTTP/2` **1.52x** (23.6% Native)；`HTTP/3` 22.5% Native；外部 1conn **1.93x** (34.2K) | 距 **70%+ Native** 仍有差距：HTTP/2 & HTTP/3 每次请求跨 Tokio shard 唤醒 + Header 分配；UDP 每包 IP 字符串格式化/解析；外部 32 并发桥接 `32.4K QPS` (p99 `2.82 ms`) 存在 `mpsc` + futex 风暴 | [03_p1_small_packet_protocols_and_http_bridge.md](./03_p1_small_packet_protocols_and_http_bridge.md) |
| **3. P1 — `actor_mesh_32` 调度与 `cel-store` 加速** | `StagedDirectBatch` 32 桶缓存 + `SendU64` 256 条批量消费；`cel-store` 引入 `CachedReadTxn` + 读内联 | **`cel-store` 读已彻底解决**（15.4x–17.7x，达 **73.5%–150.1% Native**）；`actor_mesh_32` `132.5 → 118.9 ms` | **`actor_mesh_32` 仍慢于 Go 5.02x**：长循环单量子抢占导致每桶仅 1–2 条就刷出唤醒 32 个节点；**`cel-store` 写路径未改**：`dets_put_seq` 仅 16.2% Native，`disk_log_append_seq` 30.5% Native | [04_p1_actor_mesh_and_cel_store.md](./04_p1_actor_mesh_and_cel_store.md) |
| **4. P2 — 局部微架构补齐（`binary_match` & `retained-map`）** | `binary_match` 消除 3 次 `mark/rewind` C 调用；`OrderedMap` `PosBranch` 4 槽内联 + 墓碑 `Arc` 化 | `binary_match` 仍为 `10.68 us`（Rust `3.23 us` 的 **3.31x**）；`retained=true` @ 1024 从 `3.37x` 微降至 **`3.06x`** (`1,168.8 ns`) | `decode_packet` 未内联且逐字节多次边界检查；`OrderedMap` 在 `retained=true` 下永久滞留 `Overlay`，每次 CoW 拷贝 ~768B `PosBranch` 节点且双重探测；`table_leaderboard` 慢于 OTP 3.26x | [05_p2_jit_binary_match_and_retained_map.md](./05_p2_jit_binary_match_and_retained_map.md) |

---

## 二、专题文档目录与职责划分

本优化方案按模块解耦为 5 份独立技术规格文档，每份文档均可独立交付开发、单测与基准回归：

1. **[01_p0_bug_and_regressions.md](./01_p0_bug_and_regressions.md) — P0 回归 Bug 修复与 `97a899e0` 性能回退治理**
   * 修复 `--features actor-profile` 下 `handler-jit` 启动 panic 与 `try_call` 调度量子越界；
   * 优化 `cel-table` `StripedRwLock` 单原子状态字合并（恢复 `EtsSet insert` 6.8M+/s 与混合读写吞吐）；
   * 修复 Cranelift `analyze_binary_slices` 编译耗时回退、`DirectWsSend` 1MB 大包零拷贝与 `filesystem.rs` 根句柄缓存。
2. **[02_p0_million_connections_architecture.md](./02_p0_million_connections_architecture.md) — P0 百万长连接底盘重构与 `http-service` 事件驱动改造**
   * 64 分片固定块 Slab 连接表 + `owner_index` $O(k)$ 回收（删除 `check_all_scopes` $O(N)$ 扫描）；
   * `DirectPoller` 原生 `ActiveBinding`（`active: once / count(N)`，零预分配读缓冲、0 Fiber 栈、全量 Cranelift JIT）；
   * 被动 `tcp_read` 栈卸载 / Stackless Cranelift Segment，以及 `examples/http-service/main.cer` 无阻塞槽位化重构。
3. **[03_p1_small_packet_protocols_and_http_bridge.md](./03_p1_small_packet_protocols_and_http_bridge.md) — P1 小包多协议栈与外部 HTTP 宿主桥接瘦身**
   * HTTP/2、HTTP/3 同核 Tokio Shard 直驱与 Header 零分配快路径；
   * UDP 单槽 Peer 地址缓存、WS 帧池化、DNS 字面量栈上直解；
   * 外部宿主 `CompletionSlot<T>`（替代 `mpsc::channel`）、`try_call_typed` 与短连接内联化。
4. **[04_p1_actor_mesh_and_cel_store.md](./04_p1_actor_mesh_and_cel_store.md) — P1 `actor_mesh_32` 多对多调度与 `cel-store` 持久化写路径加速**
   * `StagedDirectBatch` 跨量子桶水位聚合刷出、调度器本地 LIFO 槽与批量偷取；
   * 分布式 RPC 批量 `writev` 合并；
   * `cel-store` 强一致并发同步组提交（Concurrent Synchronous Group Commit）与 `put_batch` / `append_batch`。
5. **[05_p2_jit_binary_match_and_retained_map.md](./05_p2_jit_binary_match_and_retained_map.md) — P2 JIT `binary_match` 代码生成与 `retained-map` 结构共享优化**
   * MIR 纯小叶函数内联、二进制前缀长度合并检查与非对齐 `i16/i32/i64` 直读；
   * `OrderedMap` 已有键共享覆盖直走 `EntryTree` $O(\log_8 N)$ 路径复制（零哈希索引拷贝、绕过 `Overlay`）、`PosChild` 瘦身与快速整数哈希；
   * `table_leaderboard` 只读表句柄跨 Actor 直读。

---

## 三、建议实施顺序与阶段验收门禁

| 阶段 | 包含文档 | 预计工期 / 风险 | 阶段量化验收门禁 |
| :---: | :--- | :---: | :--- |
| **Phase 1（止血与清障）** | `01_p0_bug_and_regressions.md` | 低风险（1–2 天） | **15 / 15 套件 100% 全绿**（`handler-jit` 零 panic）；`EtsSet insert` ≥ `6.8M/s`；`large` 编译 p50 ≤ `65 ms`；`WS 1MB` ≥ `1,700 MB/s` |
| **Phase 2（吞吐攻坚）** | `04_p1_actor_mesh_and_cel_store.md`<br>`03_p1_small_packet_protocols_and_http_bridge.md` | 中风险（3–5 天） | `actor_mesh_32` ≤ `40 ms`（快于 Erlang 2.7x）；`cel-store` 并发写 ≥ `60% Native`；`UDP/WS/HTTP2/HTTP3` 小包 ≥ `65%–75% Native`；外部 32 并发 HTTP QPS ≥ `80K` |
| **Phase 3（百万连接底盘）** | `02_p0_million_connections_architecture.md` | 架构级（5–7 天） | 单机 **100K–1M 长连接** 不触碰 `MAX_IO_FIBERS=2048`，单连接空闲内存 ≤ `3.5 KiB`；`tcp-steady` 64 并发保持 ≥ `220K req/s`；`http-tls-soak` 256+ 并发 0 错误 |
| **Phase 4（微架构收官）** | `05_p2_jit_binary_match_and_retained_map.md` | 中低风险（2–4 天） | `binary_match/2048` ≤ `4.5 us`（贴近 Rust `3.2 us`）；`retained-map` (`retained=true`, 1024) ≤ `350 ns`（追平 OTP 29）；`table_leaderboard` ≥ `2.5M ops/s` |
