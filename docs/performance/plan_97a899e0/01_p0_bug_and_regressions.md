# 专题 01：P0 回归 Bug 修复与 `97a899e0` 局部性能回退治理方案

本文档针对 `cel_97a899e0_benchmark_report.md` 实测中暴露的 **1 个 P0 崩溃 Bug** 以及与 `batch2 @ 26211936` 对比发现的 **4 处局部性能回退**，给出精确到文件与行号的根因分析和修复方案。

---

## 一、【P0 Bug】`handlers` 套件 `handler-jit` 启动 Panic 修复

### 1.1 故障现象
* **失败套件**：Suite 8 `handlers` → `handler-jit`（全量 15 套件中唯一失败项）
* **报错堆栈**：
  ```text
  thread 'main' panicked at tests/performance/handler-jit/server.rs:49:35:
  reported Actor request timestamps
  ```

### 1.2 源码级根因定位
1. **`handler-jit` 调用路径**：
   * `tests/performance/handler-jit/build.mjs:57` 使用 `--features actor-profile` 编译服务端；
   * `tests/performance/handler-jit/server.rs:89` 启动时调用 `cel_nested_vm::perf::request::enable()` 开启逐请求时间戳采集，并在 `server.rs:113-117` 创建容量为 **`4096`（有界邮箱，`mailbox_quota.is_some()`）** 的 `Worker` Actor；
   * `server.rs:34` 调用 `g.try_call(1, vec![Value::U64(n), Value::U64(s)])`，随后在 `server.rs:49` 断言 `call.report().timing.expect("reported Actor request timestamps")`。
2. **`97a899e0` 引入的两处缺陷**：
   * **缺陷 A（漏填 `timing` 导致直接 Panic）**：`97a899e0` 在 `src/cel-nested-vm/src/scheduled_actor.rs:1276-1318` 为有界空闲 Actor 放开了 `ScheduledActor::try_call` 的调用线程内联快路径，直接调用 `Actor::try_inline_scalar_wire_reply`（`src/cel-nested-vm/src/async_actor.rs:1026-1039`）与 `Actor::try_inline_local_sync_wire_reply`（`async_actor.rs:1046-1084`）。这两个函数在构造 `CallReport` 以及 `SyncLocalOutcome::Yielded` 分支构造 `Active` 时，全部硬编码了 `#[cfg(feature="actor-profile")] timing: None`！
   * **缺陷 B（违反 `try_call` 调度量子与测量契约，连带拖累 `p1_preemption_p99`）**：
     * `ScheduledActor` 明确区分了异步入队 API `try_call` 与调用方线程有界内联 API `try_call_inline`（见 `scheduled_actor.rs:1327-1333` 注释与 `tests/performance/managed-table/measure.rs:72-76` 的排队 vs 内联 A/B 对照测试）。
     * `try_call` 内联快路径在 `scheduled_actor.rs:1293, 1396, 1416` 硬编码传入 `budget = 4096`，无视了 `Vm::new(w, q)` 配置的抢占时间片 `q`（例如 `q = 64` 或 `256`）。这不仅会使 `handler-jit` 的 `short(8)` 请求直接在 TCP 读线程上绕过调度器执行（破坏后台 `bg` Actor 抢占延迟测量口径），还导致 Suite 2 中 `p1_preemption_p99` 的抢占尾延迟从 `batch2` 的 **`4.532 us`（`43,677 long_ops/s`）** 退化至 **`6.397 us`（`38,691 long_ops/s`）**。

### 1.3 具体修改方案
1. **在 `src/cel-nested-vm/src/perf.rs` 暴露轻量开关查询**：
   ```rust
   #[cfg(feature = "actor-profile")]
   pub(crate) fn is_enabled() -> bool {
       ENABLED.load(Ordering::Relaxed)
   }
   ```
2. **补全 `async_actor.rs` 内联快路径的 `actor-profile` 时间戳上报**：
   * 在 `try_inline_scalar_wire_reply`（`async_actor.rs:1026`）与 `try_inline_local_sync_wire_reply`（`async_actor.rs:1046`）入口采集 `timing`：
     ```rust
     #[cfg(feature = "actor-profile")]
     let mut timing = crate::perf::request::enqueued().map(|mut t| {
         t.dequeued = Some(t.enqueued);
         t.dequeued_on_caller = true;
         t
     });
     ```
   * 执行体使用 `crate::perf::request::poll(timing.as_deref_mut(), || ...)` 包裹以统计 `TableTime`；
   * 同步完成时写入 `handler_done = Some(now)` 与 `reply_ready = Some(now)` 并填入 `CallReport { ..., timing }`；
   * `SyncLocalOutcome::Yielded` 分支（`async_actor.rs:1077`）将 `timing` 移交至 `Active { ..., timing }`，使后续 worker 线程执行 `finish()`（`async_actor.rs:1652, 1719`）时完整写入 `handler_done` 与 `reply_ready`。
3. **收敛 `try_call` 内联预算与 `actor-profile` 排队语义（`scheduled_actor.rs:1271, 1385`）**：
   * 当 `#[cfg(feature = "actor-profile")]` 且 `crate::perf::request::is_enabled()` 为 `true` 时，`try_call`（`inline == 0`）**不走调用线程内联快路径**，严格走标准入队调度，保证 `handler-jit` 与 `managed-table` 排队基准语义 100% 准确（仅显式调用 `try_call_inline` 时才在调用线程执行首片）；
   * 将 `try_inline_local_sync_wire_reply` 的硬编码 `4096` 预算改为 `self.env.inline_budget()`（取 `vm_slice_budget.min(1024)`，当 VM 配置小量子如 `q = 64` 时严格遵守 `q`），消除重负载下大预算内联对抢占尾延迟 `p1_preemption_p99` 的干扰。

---

## 二、【P1 回归核查】`cel-table` (`ets-row-bench`) 写吞吐与混合争用优化

### 2.1 实测波动数据
| 场景 (`ets-row-bench`) | `batch2 @ 26211936` | `97a899e0` 实测 | 变化 |
| :--- | :---: | :---: | :---: |
| `EtsSet insert` (100K InlineFixed, 1T) | `6.87M/s` (14.55 ms) | `3.86M/s` (25.89 ms) | **-43.8%** |
| `EtsSet lookup_element` (100K scalar, 1T) | `35.86M/s` (2.79 ms) | `28.00M/s` (3.57 ms) | **-21.9%** |
| `4T SAME-KEY 2R+2W mixed` (2 vCPU VM) | `13.95M/s` | `8.24M/s` (Native `10.28M/s`) | **-40.9%** |

### 2.2 源码级根因定位（`src/cel-table/src/lib.rs`）
对比 `git diff 26211936..97a899e0 -- src/cel-table/src/lib.rs`：
1. **写锁释放多了第二次 `SeqCst` 总线锁指令（`XCHG`）**：
   * `97a899e0` 为修复 Dekker 唤醒竞态，将 `StripedWriteGuard::drop`（`lib.rs:172`）从 `self.lock.writer.store(false, Ordering::Release)`（x86_64 下编译为普通 `MOV`，0 锁周期）改为了 `Ordering::SeqCst`（x86_64 下编译为隐式带 `LOCK` 前缀的 `XCHG`，刷新 Store Buffer 耗费 ~20–40 周期）。
   * 加上 `write()` 入口的 `write_mutex.lock()`、`writer.store(true, SeqCst)`（第 1 次 `XCHG`）、全局静态 `NEXT_STRIPE.load(SeqCst)`，以及退出时的第 2 次 `XCHG` + `write_mutex` 释放，单次 `EtsSet::insert` 的同步指令成本接近翻倍。
2. **读锁快路径双重加载 `writer` + 2-vCPU 超订自旋放大**：
   * `StripedRwLock::read()`（`lib.rs:214, 225`）在无竞争快路径上连续两次读取 `self.writer`（先 `load(Acquire)`，再 `fetch_add(1, SeqCst)`，再 `load(SeqCst)`）；
   * 在 2 vCPU 测试机上跑 4 线程 `4T SAME-KEY` 时，持锁线程若被 OS 抢占，其余线程执行 64 次 `spin_loop()` + 16 次 `yield_now()` 会浪费宝贵的 vCPU 时间片。

### 2.3 具体优化方案
1. **将 `writer: AtomicBool` 与 `waiters: AtomicUsize` 合并为单一状态字 `state: AtomicUsize`**（`WRITER_BIT = 1`，`WAITER_UNIT = 2`）：
   * **加写锁 `write()`**：执行 `self.state.fetch_or(WRITER_BIT, Ordering::SeqCst)`（1 条原子 RMW）；
   * **释写锁 `StripedWriteGuard::drop()`**：执行**单条** `let prev = self.state.fetch_and(!WRITER_BIT, Ordering::AcqRel);`，直接用返回值检查 `if (prev & !WRITER_BIT) != 0 { notify_all(); }`！
   * **收益**：通过同一原子变量的 RMW 全序性天然闭合 Dekker 竞态，**无需 `SeqCst` Store + 二次 Load**，直接砍掉每次 `insert` 释放锁时的额外 `XCHG` 与二次状态读取。
2. **精简 `read()` 无竞争快路径与 `NEXT_STRIPE` 读取**：
   * `read()` 入口直接对当前线程槽位执行 `fetch_add(1, Ordering::SeqCst)` 后做**单次** `(self.state.load(Ordering::SeqCst) & WRITER_BIT) == 0` 判断；仅当存在写者时才回退计数并进入 `#[cold]` 等待慢路径（省去每次读锁入口的冗余 `load(Acquire)` 与分支）。
   * `NEXT_STRIPE` 仅在线程首次初始化 TLS 时递增，写锁扫描水位使用 `NEXT_STRIPE.load(Ordering::Acquire)`（无需 `SeqCst`），且当检测到硬件并发核数 `available_parallelism <= 2` 时将写等待自旋上限从 `64` 降至 `8`，避免双核虚机超订自旋。

---

## 三、`97a899e0` 其余 3 处次级性能回退治理

### 3.1 编译前端与冷启动耗时回退（`large` `61.78 ms → 108.80 ms`，`startup` `6.71 ms → 8.20 ms`）
* **根因定位**：
  1. `src/cel-nested-vm/src/cranelift_jit/lower.rs:13116-13145` 中的 `analyze_binary_slices` 在遍历每个基本块每条 `Op::Slice` 的内层循环里，重复执行了全函数扫描 `func.blocks.iter().all(|b| b.operations.iter().all(...))`，在多切片大函数上退化为 $O(B^2 \cdot I^2)$；
  2. `lower.rs` 在每个小模块/函数编译时预先声明过多未使用的 Runtime Helper 符号。
* **修复方案**：
  1. 将 `pool_stable` 布尔值提到 `for (b_idx, block)` 循环外**每个函数仅预计算 1 次**（严格 $O(B \cdot I)$）；
  2. 对 `text_mark` / `text_rewind` / `loop_arena_rewind` 等辅助符号全部采用惰性按需声明（`get_or_declare_helper`），仅在函数确实分配了临时字符串或存在回边 arena 清理时才注册到 Cranelift `Module`。

### 3.2 `WebSocket send_1mb_x32` 与 `TLS Direct 1mb_x32` 大包带宽回退（`1,823 → 881.5 MB/s`）
* **根因定位**：`97a899e0` 将 `WS_SEND` 接入 JIT 内联宿主调用（`Target::DirectWsSend`）后，大包（1 MiB `CowBinary`）在跨入协议层发送队列时调用了深拷贝（`to_vec()`）或触发了每帧新缓冲分配，而未复用 `SharedBytes` 零拷贝引用计数切片。
* **修复方案**：
  * 在 `DirectWsSend` 与 TLS 大包写路径中，当 `bin.len() >= 4096` 且底层为 `CowBinary::Shared` / `External` / `ArcSlice` 时，直接通过零拷贝引用包装为 `Bytes::from_owner(...)` 递交给 `tungstenite` / `rustls` 写缓冲，消除每帧 1 MiB 内存复制。

### 3.3 文件 IO 顺序吞吐偏低（`fs_seq_64k` `148.8 → 99.0 MB/s`，仅 `25.1% Native`）
* **根因定位**：`src/cel-nested-vm/src/std_io/filesystem.rs` 在每次 `fs_read` / `fs_write` 操作时重复执行 `Dir::open_ambient_dir(root, ...)` 打开根目录句柄，并通过异步 IO 线程池切换搬运 64 KiB 缓冲。
* **修复方案**：
  * 在 `Shared` 初始化时缓存已打开的 `Arc<cap_std::fs::Dir>` 根目录描述符，省去每次文件读写的目录 `open` 系统调用；
  * 对 `FILE_READ` / `FILE_WRITE` 已打开的句柄提供池化 `SharedBytes::from_slice_pooled`（≤ 64 KiB）与 JIT 内联同步 `read/write` 快路径。

---

## 四、验证清单与验收标准

1. `cargo test --workspace --features actor-profile` 与 `node tests/performance/run.cjs --suite handlers` **100% 通过**（`handler-jit` 0 panic）。
2. `cargo run --release --bin ets_row_bench`（或对应 bench target）单测复核：`EtsSet insert` 恢复至 **`≥ 6.8M/s`**，`lookup_element` **`≥ 34M/s`**，`4T SAME-KEY 2R+2W` 超越同机 Native `RwLock`。
3. `cel-self` 编译前端 `large(655L)` total p50 回落至 **`≤ 65 ms`**，`WS send_1mb_x32` 恢复至 **`≥ 1,700 MB/s`（80%+ Native）**，`fs_seq_64k` 提升至 **`≥ 250 MB/s`（60%+ Native）**。
