# Cel `next_perf` 性能优化与百万连接演进路线图

本文档记录 `next_perf` 分支已落地的核心性能与百万连接底盘重构成果，以及后续面向超百万被动连接（Stackless Cranelift）的长期演进方向。

---

## 一、已完成并实测封板的核心优化（Phase 1 + P2-1 ~ P2-8）

1. **薄异步 Stdlib 包装内联与 H2/H3 `NativeFiberSession` 全链路直通**
   - `celc-async-mir` / `owned_async` / `cranelift_jit::host_call` / `scheduled_actor`：补齐 `http2` 与 `http3` 全部 10 个 `_timeout` 与 `read_request` 原语至 `PACKET4_POINTS`（24 → 34 项），并在 `inline.rs` 放行非 sleep `__cel_owned_async_*` 包装函数内联。
   - `protocols.rs` / `http3.rs`：`Context.owner` 去 `Arc` 零堆分配、`created_first` 单句柄内联免 `Vec`、空响应体免克隆、`fast_direct_protocol` 6 槽栈数组传参。
   - **实测收益（5 轮交替中位数）**：`http2 get_1conn_500req` **9,946 → 20,479 QPS（+105.9%，达原生 Rust 82.9%，封板 `DONE`）**；`http3_quic get_1conn_300req` **7,977 → 16,840 QPS（+111.1%，达同批原生 101.8% / 静载 92.3%，封板 `DONE`）**；`disk_log_read_seq` **226.2K → 395.1K ops/s（+74.7%）**；`dets_get_conc_4w` **140.8K → 209.7K ops/s（+49.0%）**。

2. **轻量一次性 `ReplySlot<T>` / `OneShotSlot<T>` 与无车队并发同步组提交**
   - 新增 `completion_slot.rs` 全面替换外部宿主与本地 Actor 调用链（`Invocation` / `Call` / `LocalCall` / `ReplyReceiver` / `VmActorReply` / `resident.rs`）上的 `std::sync::mpsc::channel`：内联完成路径（`ReplySlot::ready`）**零堆分配、零锁**；异步挂起路径仅单次 `Arc<OneShotSlot<T>>` 分配。
   - `std_io/store.rs`：保留返回即落盘的强一致契约，升级 `WriteQueue` 单 `has_next_leader` 选举 + `OneShotSlot` 并行唤醒，彻底消除多线程并发写入在 `commit_lock` 上的串行唤醒车队（`disk_log_append_seq` **12.0K → 17.5K ops/s，+46.0%**）。

3. **百万连接（C1000K）底盘重构**
   - **无碰撞句柄位域与分片代次 Slab**：`HandleAllocator` 与 `Reactor` 将 socket 代次掩码收紧为 38-bit（保证 `[63:62] = 0b00`，与 `ProtocolTable` `[63]=1` 及 `TRANSIENT_BIT = 1 << 62` 零碰撞）；`DirectSocketTable::listeners` 改为每分片惰性 1024 槽位无锁 `ListenerPage`（`ArcSwapOption`）；`ProtocolTable` 改为每分片惰性 256 槽位固定块代次 `ProtocolSlab`（零哈希、零扩容 rehash STW）。
   - **$O(k)$ Actor 退出资源清理**：`ShardHandle::scoped_direct` 升级为双索引 `ScopedDirectTable`（`take_actor_handles` $O(k)$ 精确回收），并在 Actor 退出时同步调用 `active.remove_direct(handle)`。
   - **`DirectPoller` 原生无损 `active` 模式**：移除 `NoopHook` 初始化竞态（`OnceLock<Weak<DirectActiveHook>>`），新增满邮箱 `pending_chunk` 背压暂存与切回被动模式时的 `DirectTcp::stash_unread` 零丢字节还原，以及硬 I/O 错误时的 `TcpEvent(socket, 3, err)` 投递。

4. **历史遗留回归清零**
   - 修复 `--features actor-profile` 下 `prepare_reported` 与标量叶子快路径丢失 `CallReport.timing` 的问题。
   - `cel-table` `EtsSet` 在持有独占 `&mut SetShard` 写锁时改用 `*next_version.get_mut()` 非原子递增，1T 写入恢复至 **9.39M/s**、1T 标量读达 **46.96M/s**。

---

## 二、后续长期演进项（超出 `MAX_IO_FIBERS` 的百万被动连接）

### 被动 `while { await tcp_read(...) }` 模式的 Stackless Cranelift 挂起
- **当前状态**：`DirectPoller` 原生 `active: once / count(N)` 模式已具备 **0 Fiber 栈驻留 + 100% Cranelift JIT 执行 + 内核窗口自动反压** 能力，可作为百万并发长连接的首选生产模型。
- **后续演进**：对于坚持使用被动 `while { await tcp_read(...) }` 写法且并发空闲连接数超过 `MAX_IO_FIBERS` 栈池上限的场景，可在网络挂起期间释放 `PooledStack`，将多段 `SegmentExit::Await` 编译为 **Stackless Cranelift Segment**（堆帧仅保留活跃寄存器 carry），实现被动模型在百万空闲连接下同样保持 ~1–2 KiB/conn 内存占用与原生机器码唤醒速度。
