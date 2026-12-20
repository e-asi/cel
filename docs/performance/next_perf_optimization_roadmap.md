# Cel `next_perf` 性能优化与百万连接演进路线图

本文档记录 `next_perf` 分支本轮深度审计后**尚未实施的中大型架构优化项与工程建议**（重点面向 **100 万并发长连接**、跨边界同步原语与持久化写路径），以及本轮已落地改动的 Linux 实机验证清单。

---

## 一、本轮已完成并合入的核心修复与优化（基线）

本轮提交已完成以下 24 个文件的正确性、安全性与性能修复（Windows 全量单测 722/722 通过，`cargo check --workspace` 零错误）：

1. **P0 正确性与并发安全**
   - `cel-table`: `StripedRwLock` 修复 Dekker 丢唤醒（`SeqCst` 屏障）并按 `NEXT_STRIPE` 活跃水位扫描读者槽位；`SnapshotTable` 切换为 `StripedRwLock`。
   - `cranelift_jit`: `TextArena` / `JitVec` 将 `!Send` 的 `Rc` 替换为 `Arc`，闭合 `NativeFiberSession` work-stealing `Send` 安全契约；修复 `DirectTcpRead` `reuse_slot` 对 `__cel_owned_*` / `__cel_heap_*` 的逃逸漏判。
   - `scheduled_actor`: 修复 `PendingHandoff` 破坏 FIFO 与跨 Actor 因果顺序的问题；为 `DirectRefBox` 增加 `65_536` 条目上限。
   - 长循环内存控制：新增 `TextArena` 回滚、函数退出 `text_rewind`、自然循环回边 `jit_loop_arena_rewind`（含 1,000 次循环 64 KiB 内存上限回归测试）；修复 `scratch_vec_handle` 在 `jit_binary_rewind` 中被误清空的问题；Native Fiber 全局栈池收紧至 `128` 并在 Linux 下对冷页执行 `madvise(MADV_DONTNEED)`。
2. **P1/P2 吞吐与代码生成**
   - `actor_mesh_32`: 发送端启用 32 桶多目标 `StagedDirectBatch` + turn 级 `GateTicket` 复用；接收端为 `Leaf` / `DirectSendLeaf` 新增 `SendU64` 256 条寄存器级批量消费。
   - 零 `SegmentExit::Await` JIT 内联宿主调用：将 `DNS_RESOLVE`、`STORE_GET` / `STORE_READ`、`UDP_SEND` / `UDP_RECV`、`WS_SEND` / `WS_RECV`、`HTTP2` / `HTTP3`（`request` / `accept_request` / `respond`）全部接入 `PACKET4_POINTS` 与 Cranelift JIT 内联宿主调用。
   - 存储 / 活动模式 / 宿主桥接 / 容器：`redb` 增加 `CachedReadTxn`（`ArcSwapOption` + `write_gen`）与 `next_log_seq`；`active.rs` 非 scoped socket 绕过 `Call`/`mpsc::channel` 和 256 上限直投 `try_send_direct`；放开有界空闲 Actor `try_call` 内联快路径；`OrderedMap` `Overlay` 墓碑列表 `Arc` 化且 `PosBranch` 改为 4 槽内联优先存储。
   - JIT 局部优化：`can_rewind_binaries` 感知 `BinarySlicePlan::ephemeral` 消除 `binary_match` 的 3 次无用 `extern "C"` 调用；`select_diamond` 支持动态 fuel 表达式扣减，放开 `op_logic_and/or/not` 与交替条件分支的无分支 `select`/`band`/`bor` 折叠。
   - 压测配置：`http-tls-soak` `service.workers` 上限从 8 放宽至 256。

---

## 二、后续待实施优化项（按优先级排列）

### 1. 【P0 架构级】100 万并发长连接底盘重构（百万连接零栈高效率模型）

**目标**：单机稳定承接 **1,000,000（100 万）并发长连接**，空闲单连接内存控制在 **2–4 KiB**（总 RSS 2–4 GiB），且**每一条连接唤醒时均以 Cranelift 原生机器码运行**，不出现前 2,048 条快、后 99.8 万条慢的断层。

#### 当前瓶颈
1. **被动模式栈驻留与名额耗尽**：`DirectTcpIo` 在 `AwaitDirectTcp` 挂起时仍持有 `PooledStack`（16–64 KiB 物理页）与全局 `MAX_IO_FIBERS = 2048` 许可。100 万连接下无法为每连接保留 Fiber 栈，且最早连入的 2,048 条空闲连接会占满全部原生 JIT Fiber 名额。
2. **`active` 模式仍挂在旧 Mio `Reactor`**：虽然 `active.rs` 已去掉 `Call`/`mpsc::channel` 与 256 批量上限，但开启 `active` 仍会迫使 socket 退出 `DirectTcp` 物化进旧 Mio `Reactor`，且 `check_all_scopes` 存在对全量连接的 $O(N)$ 线性扫描（100 万连接下会严重拖慢调度）。
3. **连接表大 `HashMap` 锁与 rehash 抖动**：100 万条连接使用 `RwLock<HashMap<u64, ...>>` 会在高并发建连/断连和扩容 rehash 时引发几十毫秒级 STW 抖动。

#### 推荐实施方案（需在 Linux `epoll` 环境下实现并实机压测）

- **Step A：100 万 FD 的分片 Slab 直接寻址**
  - 将 `DirectSockets` / `ProtocolTable` 从大 `RwLock<HashMap<u64, Arc<...>>>` 升级为按 `(shard_id: u16, slot_idx: u32, generation: u16)` 编码 handle 的**分片固定块 Slab 数组**（例如 64 分片，每分片分块增长，查询零哈希、无 rehash 抖动）。
  - 所有连接与 Actor 绑定关系通过 `owner_index` 反向链表/分片表在 Actor 退出时 $O(k)$ 精确清理，彻底删除任何 $O(N)$ 全连接扫描（如 `check_all_scopes`）。

- **Step B：`DirectPoller` 原生 `active: once / count(N)`（推荐作为百万连接主模型）**
  - 在 `DirectTcp` 上直接挂载 `ActiveBinding { actor: Weak<ScheduledActor>, handler_id: u32, credit: AtomicU32 }`，socket 始终留在分片 `DirectPoller`（`EPOLLET | EPOLLONESHOT`）上，**永不物化进旧 Mio `Reactor`**。
  - **零预分配读缓冲**：不为每条连接预分配接收缓冲区；`epoll_wait` 触发可读且 `credit > 0` 时，在 poller/worker 线程使用线程本地（TLS）64 KiB 共享缓冲区执行一次非阻塞 `read()`，仅按实际读到的 `n` 字节切出池化 `SharedBytes`，直接调用 `actor.try_send_direct(...)` 推入 `direct_inbox` 并递减 `credit`。
  - **天然背压与全量 JIT**：`credit == 0` 或目标邮箱满时停止重注册 `EPOLLONESHOT`（内核接收窗口自动反压）；Actor 唤醒后其 `on TcpData(bytes)` 100% 跑在 Cranelift JIT 上，回包走 `DirectTcp::try_write`，处理完毕立即回到 ~755 B 闲置态（**0 Fiber 栈**）。

- **Step C：被动 `while { await tcp_read(...) }` 的零栈挂起与 Stackless Cranelift**
  - 当系统活跃连接数超过 `IoFiberPermit` 水位（或连接空闲超时）时，不在网络等待期间长期占用 `NativeFiberSession` 栈；
  - 将多段 `SegmentExit::Await` 的纯计算段也编译为 **Stackless Cranelift Segment**（挂起时仅在堆帧上保存几百字节活跃寄存器 carry，**0 Fiber 栈**，唤醒后直接进入下一段 Cranelift 原生码），使被动写法的第 1,000,000 条连接同样具备原生执行速度与 ~1 KiB 空闲内存。

---

### 2. 【P1 低风险】外部宿主阻塞 `try_call` 替换 `std::sync::mpsc::channel`

- **位置**：`src/cel-nested-vm/src/scheduled_actor.rs`（外部 Rust 宿主阻塞等待回包路径）
- **现状**：空闲有界 Actor 现已走内联快路径；但当目标 Actor 繁忙、外部线程必须阻塞等待结果时，每次 `try_call` 仍分配一对 `std::sync::mpsc::channel`（含堆上通道节点与双重锁/原子开销）。
- **方案**：实现一个轻量一次性 `CompletionSlot<T>`（单 `Arc` 内联 `state: AtomicU8` + `UnsafeCell<Option<T>>` + `waiter: Mutex<Option<Thread>>` 或 `Condvar`），调用方 `park_timeout` 等待、Actor 完成时写入结果并 `unpark()`。
- **语义影响**：零（对外 API 与超时/取消语义 100% 一致），预计可进一步降低跨边界阻塞 RPC 延迟 10–20 µs。

---

### 3. 【P1 需语义确认】`std::store` 写路径并发同步组提交（Synchronous Group Commit）

- **位置**：`src/cel-nested-vm/src/std_io/store.rs`
- **现状**：`STORE_GET` / `STORE_READ` 已有 `CachedReadTxn` + JIT 内联，`STORE_APPEND` 已有内存原子序号 `next_log_seq`；但 `STORE_PUT` / `STORE_REMOVE` / `STORE_APPEND` 仍为每次调用独立 `begin_write() + commit()`，并发写时受限于单次 `fsync` 串行吞吐。
- **推荐方案（不破坏强一致语义）**：
  - **不要**引入“后台异步延时刷盘窗口”（会破坏 `STORE_PUT` 返回即持久化的强一致契约）。
  - 采用 **并发同步组提交（Concurrent Synchronous Group Commit）**：
    1. 每个 `Store` 维护一个 `write_queue: Mutex<Vec<PendingWrite>>` 与 `commit_lock: Mutex<()>`。
    2. 单 Actor 串行写入时，拿到 `commit_lock` 后立即 `begin_write() + commit()` 返回（延迟与语义 100% 不变）。
    3. 多个 Actor 并发写入撞在 `commit_lock` 上时，将写请求挂入 `write_queue` 并等待各自的 `CompletionSlot`；下一位拿到 `commit_lock` 的领跑线程一次性 `drain` 队列中所有已到达的写请求，合并进**同一笔 `redb` 写事务**批量写入后单次 `commit()`，落盘成功后再统一唤醒所有等待者。
  - 若业务侧有显式大批量导入场景，可额外提供 `std::store::put_batch(handle, pairs)` / `append_batch(handle, items)` API。

---

## 三、Linux 实机验证清单

将本分支拉取到 Linux 测试机后，建议优先执行以下检查与基准对比：

1. **Linux 专属代码路径编译与单测**：
   - `cargo test --offline --locked --workspace`（重点覆盖 `#[cfg(target_os = "linux")]` 下的 `DirectTcp`、`DirectUdp`、`DirectWs`、`DirectPoller`、`madvise(MADV_DONTNEED)` 路径）。
2. **重点复测的基准套件（对照 `cel_batch2_benchmark_report.md`）**：
   - `actor_mesh_32`：验证发送端 32 桶 `StagedDirectBatch` + 接收端 `SendU64` 256 条批量消费的提速幅度。
   - Suite 14 协议与存储：`dns_resolve_ip`、`dets_get_seq` / `dets_read`、`udp_echo`、`ws_echo`、`http2`、`http3`（验证消除 ~8.3 µs `SegmentExit::Await` 税后的吞吐跃升）。
   - 计算微基准：`binary_match`（消除 3 次 `mark/rewind` C-ABI 调用）、`op_logic_and/or/not` 与 `branch_if_alternating`（`select_diamond` 无分支折叠）。
   - 共享表与容器：`table_leaderboard` / `EtsSet`（`StripedRwLock` 活跃水位扫描 + `SnapshotTable` 切换）、`retained-map`（`Overlay` 墓碑 `Arc` + `PosBranch` 内联存储）。
   - 稳定性压测：`http-tls-soak`（验证 15/15 全绿及长连接 RSS 平稳不增长）。
