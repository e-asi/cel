# 专题 04：P1 `actor_mesh_32` 密集多对多调度与 `cel-store` 持久化写路径加速方案

* **对应原路线图条目**：`P1 — actor_mesh_32 密集多对多调度与 cel-store 加速`（附跨节点/本地串行 RPC 协同优化）

---

## 一、`actor_mesh_32`（512K 消息多对多全互联）深度剖析与优化方案

### 1.1 实测现状对比
* **`actor_ring_1000`（单向环 200K 跳）**：Cel **`70.41 ms`** vs Erlang `86.35 ms`（**已反超 Erlang 1.23x**）vs Go `40.03 ms`。
* **`actor_mesh_32`（32×32 全互联 512K 消息）**：Cel `132.53 ms (batch2)` → **`118.91 ms (97a899e0)`**（仅快 10.3%），对比 Erlang `110.73 ms`（`1.07x`）、Go `23.67 ms`（**`5.02x` 差距**）。
* **反差线索**：同版本的 `p0_internal_send_burst`（8 pairs, 160K `SendU64`）已高达 **`47.75M msg/s`**（折合 512K 消息仅需 **10.7 ms**），而 `actor_mesh_32` 跑 512K 条同样的 `Msg(u64)` 却耗时 **118.91 ms**（仅 **4.31M msg/s**，单消息开销放大了 **11 倍**）。

### 1.2 源码级根因定位（`tests/performance/extended/cel_worker.rs:134-183` & `scheduled_actor.rs`）

检查 `MeshSender::Blast` 源码（`cel_worker.rs:136-147`）：
```cel
while r <= rounds {          // rounds = 500
    i: u64 = 0;
    while i < k {            // k = 32 (轮询向 32 个不同 MeshNode 发送 1 条消息)
        send(targets[i], MeshNode::Msg(r));
        i += 1;
    }
    r += 1;
}
```
1. **核心根因 A：单量子抢占击穿了 `StagedDirectBatch` 的攒批窗口（导致 32 倍唤醒风暴）**
   * `97a899e0` 新增了 32 桶 `StagedDirectBatch` 和接收端 `SendU64` 256 条寄存器级批量消费；
   * **但是** `MeshSender::Blast` 是按 `targets[0..32]` 交错轮询发送的！在一个调度 slice quantum（如默认预算扣减后仅发出几十条消息）耗尽并触发 `Poll::Yielded` 时，`ScheduledActor` 在切出 turn 时会**强制 flush 全部 32 个暂存桶**；
   * 此时每个目标 `MeshNode` 的桶里**只有 1~2 条消息**！Flush 操作对全部 32 个 `MeshNode` 逐一执行 `direct_inbox.push` + `scheduled_atomic.compare_exchange` + `scheduler.enqueue`；
   * 紧接着 Worker 调度执行这 32 个 `MeshNode`，每个 `MeshNode` 醒来发现邮箱里只有 1~2 条消息（`run_u64_batch` 的 256 批量循环只跑了 `processed = 1~2` 就排空退出！），随后释放锁并重新睡眠，下一轮又被再次 `compare_exchange` + `enqueue` 唤醒！512K 消息退化成了 **数十万次单条入队/唤醒/抢锁乒乓**。
2. **核心根因 B：计时窗口包含拓扑创建/销毁 + `1 ms` 睡眠轮询尾延迟**
   * `MeshRunner::Run`（`cel_worker.rs:152-182`）在每次计时内执行 65 次 `spawn` + 32 次同步 `call(Init)` + **`while call(latch, Count()) < 32 { std::time::sleep_ms(1); }`** + 65 次 `stop`。`sleep_ms(1)` 轮询不仅引入 ~0.5–1.5 ms 固定采样延迟，还在双核 VM 上反复挂起/唤醒定时器。
3. **核心根因 C：跨 Worker 全局/共享队列锁争用**
   * 32 个 `MeshSender` 与 32 个 `MeshNode` 在 2 个 Worker 间频繁互相唤醒，缺少 Go 调度器式的每 Worker `runnext` 单槽 LIFO 快路径与批量本地出队。

### 1.3 具体修改方案
1. **`StagedDirectBatch` 跨 Yield 保活与桶水位触发刷出（`scheduled_actor.rs`）**：
   * 当 `Actor` 因纯计算/发送循环耗尽 slice fuel 返回 `Poll::Yielded`（**注意：非 `Poll::Awaiting` 阻塞等待，也非 turn 结束 `Poll::Finished`**）时，**不要在每次量子切片边界清空未满水位的 `StagedDirectBatch`**，或将每个目标桶的刷出阈值设为 `BUCKET_FLUSH_WATERMARK = 32`（满 32 条或发送方 turn `Finished` / `Awaiting` 时才整批推入目标 `direct_inbox` 并执行 **1 次** `schedule` 唤醒）！
   * **因果顺序安全性校验**：由于 `MeshSender` 在 `Yielded` 期间不接收外部同步依赖，仅在执行 `call`/`request`/`Await` 或 turn 结束前强制 `flush_all()`，100% 保持跨 Actor 因果与 FIFO 语义不变，同时让接收端 `MeshNode` 每次唤醒都能稳定吃满 **32–256 条 `SendU64` 寄存器批处理**，唤醒与调度队列进出次数直接降低 **16x–32x**！
2. **`DirectTcp` / 内部 `DirectSend` 批量入队接口 `direct_inbox.push_batch`**：
   * 为无锁 MPSC `direct_inbox` 增加链式/切片批量推入接口 `push_u64_batch(handler, &[u64])`：32 条同目标 `SendU64` 仅需 **1 次** 原子 `swap` 挂链（代替 32 次独立原子 RMW），接收端直接按块切片消费。
3. **调度器每 Worker 本地批量运行与 `runnext` 亲和槽（`cel-scheduler`）**：
   * 当发送方唤醒原本空闲的目标 Actor 且当前 Worker 本地队列未过载时，优先放入当前 Worker 本地双端队列（减少跨核 cacheline 弹跳），并在单次调度循环中对就绪 Actor 连续排空 `direct_inbox` 新到达的批次后再释放 `scheduled_atomic`。

---

## 二、`cel-store` 持久化存储写路径加速方案

### 2.1 `97a899e0` 现状核对：读路径已达标，写路径仍差 3x–6x
| 基准项 (`cel-store` vs `redb_native`) | `batch2` | `97a899e0` 实测 | Native `redb` | 当前占比 | 状态 |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `dets_get_seq` | 69.0K/s | **1,064.8K/s** | 1,447.8K/s | **73.5%** | 已达标（15.4x） |
| `dets_get_conc_4w` | 81.4K/s | **1,437.0K/s** | 957.3K/s | **150.1%** | 已反超 Native 1.5x |
| `disk_log_read_seq` | 80.4K/s | **1,067.2K/s** | 1,541.8K/s | **69.2%** | 已达标（13.3x） |
| **`dets_put_seq`** | 7,447/s | **7,693/s** | 47,423/s | **16.2%** | **核心待优化写短板** |
| **`disk_log_append_seq`** | 10,156/s | **12,803/s** | 41,912/s | **30.5%** | **核心待优化写短板** |

### 2.2 写路径源码级根因定位（`src/cel-nested-vm/src/std_io/store.rs:267-299`）
1. **`STORE_PUT` / `STORE_REMOVE` / `STORE_APPEND` 尚未接入 JIT 内联宿主调用**：
   * `97a899e0` 仅把 `STORE_GET` 与 `STORE_READ` 加入了 `host_call.rs:493-494` 的 `Target::DirectStoreGet / DirectStoreRead`；
   * 每次 `dets_put_seq` 和 `disk_log_append_seq` 依然触发完整的 **`SegmentExit::Await` -> 挂起帧 -> IO 线程池派发 -> 唤醒恢复**（单次固定调度往返开销 ~35–55 µs，仅这一项就把单线程上限锁死在 ~18K ops/s，而 `redb_native` 在内存盘/tmpfs 上单事务 commit 仅 ~20 µs）！
2. **单次写入前后冗余双重 `invalidate_read_cache()` + 每次重开 `Table`**：
   * `store.rs:270` 和 `store.rs:296` 在 `txn.commit()` 前后调用了两次 `store.invalidate_read_cache()`（两次原子 `fetch_add` + 两次 `ArcSwapOption::store(None)`）。
3. **多 Actor 并发写缺少组提交（Group Commit），且缺少批量写入原语**：
   * 每个并发写请求各自串行抢 `redb` 内部写锁并独立 `commit()`，无法合并落盘事务。

### 2.3 具体修改方案（100% 保持“返回即持久化”强一致语义）
1. **将 `STORE_PUT` / `STORE_APPEND` / `STORE_REMOVE` 接入 Cranelift JIT 内联宿主调用（`Target::DirectStorePut / DirectStoreAppend`）**：
   * 在 `host_call.rs` 与 `owned_async.rs` 中新增 `DirectStorePut` / `DirectStoreAppend`，直接在当前线程（或同步组提交领跑线程）执行写事务并扣减适当 slice fuel，彻底砍掉每次写入 ~40 µs 的异步帧切出与 IO 线程池往返延迟（预计仅此一项即可将 `dets_put_seq` 与 `disk_log_append_seq` 提升 **2.2x–3x**，逼近 `redb_native` 的 65%–80%）。
2. **并发同步组提交（Concurrent Synchronous Group Commit，`store.rs`）**：
   * 在 `Store` 结构内维护 `write_batch_queue: Mutex<Vec<PendingStoreWrite>>` 与 `commit_lock: Mutex<()>`：
     * **单线程串行写**：`try_lock(&commit_lock)` 立即成功，直接执行 `begin_write() -> insert -> commit()` 返回，零排队额外开销；
     * **多 Actor 并发写**：未抢到 `commit_lock` 的写请求将 `(op, key, val, waiter_slot)` 推入 `write_batch_queue` 并等待；持锁线程释放前（或下一任领跑线程拿到锁后）一次性 `drain(..)` 队列中所有积压写操作，在**同一个 `redb::WriteTransaction` 和同一个打开的 `Table` 句柄**中批量执行全部 `insert/remove`，随后执行 **1 次 `txn.commit()`**，落盘成功后统一唤醒所有本批调用方！
   * **强一致保证**：任何一个 `store::put` / `store::append` 只有在包含它自身修改的那笔 `redb` 事务 `commit()` 成功返回后才向调用方返回 `Ok`，崩溃恢复契约 100% 不变。
3. **精简 `CachedReadTxn` 失效逻辑 + 新增显式批量 API**：
   * 若 `cached_read.load().is_none()`（纯写阶段常态），跳过 `ArcSwapOption::store(None)` 指针交换，仅在 `commit()` 成功后递增一次 `write_gen`；
   * 在 `std::store` 标准库新增 `put_batch(handle, Vec<(Binary, Binary)>) -> Result<u64, String>` 与 `append_batch(handle, Vec<Binary>) -> Result<u64, String>`，供大批量导入场景达到 100% 原生 `redb` 批量事务吞吐。

---

## 三、本地 `counter` 与跨节点分布式 RPC 协同加速

* **现状**：Suite 2.5 `counter` 本地全栈 RPC `26.5K rpc/s`；Suite 3.1 `rpc-cel` `1k-4peers` `128.3K rpc/s`（对比 `shared-tcp` 原生 Rust `1.03M rpc/s`、Erlang `491.8K rpc/s`）。
* **改进措施**：
  1. 本地 `counter` (`local-resident`) 直接复用 [专题 03](./03_p1_small_packet_protocols_and_http_bridge.md) 的 TLS 池化 `CompletionSlot` + `try_call_scalar_reply` 快路径；
  2. 跨节点 `cel-net` (`wire_client.rs` / `write_reactor.rs`) 在 pipeline 模式下对同一 peer 队列中待发送的多帧使用线程本地 `IoSlice` 数组合并执行单次 `writev`（Vectored Write），将每 RPC 系统调用数进一步压低至 `< 0.15 write/rpc`。

---

## 四、验证清单与验收门禁

1. `extended` 套件 `actor_mesh_32`（512K 消息）中位耗时从 `118.91 ms` 压降至 **`≤ 40 ms`**（大幅反超 Erlang `110.7 ms`，缩小与 Go 差距至 1.5x 以内），且 `actor_ring_1000` 保持 `≤ 70 ms`。
2. `cel-self` 存储基准：
   * `dets_put_seq` 从 `7.7K/s (16.2%)` 提升至 **`≥ 30K/s`（≥ 65% Native `redb`）**；
   * `disk_log_append_seq` 从 `12.8K/s (30.5%)` 提升至 **`≥ 28K/s`（≥ 68% Native `redb`）**；
   * 4 Worker 并发 `dets_put_conc_4w`（新增组提交基准）超越单线程串行 `redb_native` **2x 以上**。
