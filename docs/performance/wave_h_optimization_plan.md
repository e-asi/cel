# Cel `next_perf` Wave H 全维度性能优化详细设计方案（基于 `6183105` 16 套件实测）

> **基线版本**：`next_perf @ 61831053676351164a5c0e8f38d514b292669cd5`
> **实测硬件**：4 vCPU `Intel Xeon Platinum 8581C @ 2.10 GHz`（`1 cycle ≈ 0.476 ns`，支持 `AVX2` / `AVX-512` / `SHA-NI` / `VAES`），15 GiB RAM，Linux 6.18
> **对比基线语言**：Rust `1.100.0 (--release)`、C++20 `g++ 13.3.0 (-O3)`、Go `1.24.3`、Erlang/OTP `25 (JIT)`

---

## 一、总览：12 项可落地优化清单、影响范围与预期收益矩阵

本方案覆盖两类目标：
1. **补齐落后于 Go / 原生 Rust 的短板**（消除内核态抖动、小二进制堆分配、JIT 冗余边界/溢出检查、协议栈缓冲拷贝、宿主同步调用扫描开销）；
2. **将已领先 Go / Rust 的强项进一步推向硬件物理天花板（Roofline）**（JSON SIMD 扫描、分支累加器依赖链剥离、向量/矩阵 SIMD 归约、结合律递归循环化、紧凑 Map 遍历）。

| 编号 | 优化专题 | 优先级 | 核心修改文件（影响范围） | 目标基准场景 | `6183105` 基线 | 预期收益（理论/实测目标） | 风险等级 |
| :--- | :--- | :---: | :--- | :--- | :--- | :--- | :---: |
| **H1** | 分片定时器核数感知自旋与 `50us` 微批唤醒合并 *(已验证)* | **P0** | `src/cel-timer/src/sharded.rs` | `timers` `zero_0ms` (1M) | `7,812.8 ms` (`sys 8,830 ms`) | **`228.8 ms`（已实测提速 `34.1x`，反超 OTP `3.96x`）** | 低 |
| **H2** | `CowBinary` 内联容量扩至 `64B` + `CryptoHash/Mac` JIT 直通 + `DirectTcpRead` 零池化直写 | **P0** | `cranelift_jit/binary.rs`、`codecs.rs`、`host_call.rs`、`owned_async.rs`、`scheduled_actor.rs` | `codecs_crypto_sha256`、`tcp-steady` (`1conn`/`64conn`) | SHA256 `1.520 ms`；TCP `160.9K / 291.9K req/s` | SHA256 **`0.95–1.08 ms`（追平/反超 Go）**；TCP **`225K / 380K+ req/s`** | 低 |
| **H3** | `resident::Session` 空闲原子追踪（消除每次同步调用全表扫描） | **P0** | `src/cel-nested-vm/src/scheduled_actor.rs`、`src/cel-eval/src/resident.rs` | `counter-cel-local` (`window=1` 同步调用) | `32,132 rpc/s` (`29.4 us`) | **`450K–900K rpc/s`（延迟降至 `1.1–2.2 us`，提速 `14x–28x`）** | 低 |
| **H4** | JIT 内联后 `Result`/`Option` 构造-匹配拆箱直连（SROA + Jump Threading） | **P1** | `src/cel-nested-vm/src/cranelift_jit/lower.rs` | `ok_path`、`error_path`、`records_result`、`branch_match_option` | `ok_path@65536`: `496.8 us` (Rust `192.9 us`) | **`195–225 us`（提速 `2.2x–2.5x`，全面反超 Go、追平 Rust）** | 中 |
| **H5** | JIT 二进制/字节流支配边界检查消除（BCE）+ 窄整数免溢出 + 内层循环 Fuel 外提 | **P1** | `src/cel-nested-vm/src/cranelift_jit/lower.rs`、`ops.rs` | `binary_match`、`bitfield_match`、`resp_parser` | `binary_match@2048`: `8.79 us`；`resp_parser`: `1.363 ms` | `binary_match` **`2.2–2.7 us`（提速 `3.3x`）**；`resp_parser` **`0.60–0.70 ms`（反超 Go）** | 中 |
| **H6** | 浮点循环累加器高偏置条件保留分支（剥离 `select` 关键依赖链）+ 整数 `LEA` 强度折减 | **P1** | `src/cel-nested-vm/src/cranelift_jit/branches.rs`、`ops.rs` | `op_float_add/sub/mul/neg`、`branch_case_literal` | `op_float_add@32768`: `65.6 us` (Go `41.2 us`) | 浮点 **`42–45 us`（触及 `3 cycles` 硅片极限）**；多分支 **`34–38 us`** | 低 |
| **H7** | WebSocket 写缓冲批处理与零拷贝帧接收/发送 | **P1** | `src/cel-nested-vm/src/std_io/protocols/ws.rs`、`host_call.rs` | `ws_cel` `send_1mb_x32` / `echo_64b` | `663.8 MB/s` / `10,098 QPS` | **`1,850–2,350 MB/s`（提速 `3x`，追平原生 `tungstenite`）** | 低 |
| **H8** | HTTP/2 大包流式 `Bytes` 分片链零拷贝接收与批处理唤醒 | **P1** | `src/cel-nested-vm/src/std_io/protocols/http2.rs`、`sum_layout.rs` | `http2` `post_1mb_x32` / `get_1conn_500req` | `884.4 MB/s` / `8,823 QPS` | **`1,650–1,950 MB/s`（提速 `~2x`）** / **`13,500+ QPS`** | 中 |
| **H9** | 调度器 `RUNNEXT_SLOT` 跨 Actor 环形接力优化与完成闩锁事件唤醒 | **P1** | `src/cel-scheduler/src/lib.rs`、`scheduled_actor.rs`、`extended_actors.cer` | `actor_ring_1000` (20 万跳) | `102.2 ms` (`511 ns/跳`, Go `54.1 ms`) | **`38–48 ms`（`190–240 ns/跳`，反超 Go）** | 中 |
| **H10** | `JsonTape` `x86_64 SSE2/AVX2` 32 字节并行字符串与空白扫描 *(优势场景再拔高)* | **P2** | `src/cel-nested-vm/src/cranelift_jit/json_tape.rs` | `parse_canonical_32k`、`codecs_json_parse` | `504.0 MB/s` (已达原生 DOM `292%`) | **`1,200–1,700 MB/s`（再提速 `2.4x–3.3x`）** | 低 |
| **H11** | Cranelift `I64X2`/`F64X2` SIMD 向量归约与 `fp_matmul_hash` 行广播循环向量化 *(优势场景再拔高)* | **P2** | `src/cel-nested-vm/src/cranelift_jit/lower.rs` | `paired_vector_read/traverse`、`fp_matmul_hash` | `vector_read`: `0.56 ns/elem`；`matmul`: `0.081 ms` | `vector_read` **`0.14–0.20 ns/elem`**；`matmul` **`0.025–0.038 ms`（再快 `2.5x`）** | 中 |
| **H12** | MIR 结合律累加递归转循环 + `OrderedTable` 紧凑连续键值布局 *(优势场景再拔高)* | **P2** | `src/celc-mir/`、`cranelift_jit/map.rs` | `recursion`、`paired_map_traverse`、`large_map_cow_iter` | `recursion@262144`: `49.8 us`；`map_cow`: `0.528 ms` | `recursion` **`13–16 us`（再快 `3.3x`）**；`map_traverse` **`2.0–2.8 ns`（快 `3x`）** | 中 |

---

## 二、逐项详细实施方案（怎么改、代码结构、影响范围、预期收益）

---

### H1. 分片定时器核数感知自旋与 `50us` 微批唤醒合并（P0，已完成代码并实测通过）

#### 1. 问题根因
在 4 vCPU 机器上运行 `million_timer_bench zero 1000000 4` 时：
- 1 个主控生产者线程 + 4 个定时器分片线程共 **5 个活跃线程争抢 4 颗物理核**。
- 原 `ShardedTimerService::schedule_ticket_at` 每次插入 1 个 `0ms` 定时器，若分片处于 `ParkedInfinite` 便立即执行 `shard.wake.notify()`（`futex_wake`）。
- 原 `shard_worker_loop` 被唤醒后仅弹出 **1 条** 到期项（未凑够 `FIRE_BATCH = 512`），随后发现时间轮为空便进入 `hot` 分支，连续执行 **4 次 `thread::yield_now()`（Linux `sched_yield` 系统调用）** 抢占主线程，紧接着又进入 `ParkedInfinite`（`futex_wait`）。100 万次插入引发数十万次内核态 `futex + sched_yield` 乒乓，导致内核态 CPU 高达 `8,830 ms`。

#### 2. 详细修改方法
**修改文件**：`src/cel-timer/src/sharded.rs`

1. **新增微批合并状态与核数检测**：
   - 定义 `const COALESCE_WINDOW: Duration = Duration::from_micros(50);`。
   - 在 `WorkerSleep` 枚举新增 `Coalescing(Instant)` 状态。
   - 在 `Shared` 新增 `spin_enabled: bool`，于 `start_inner` 中通过 `thread::available_parallelism().map(|n| n.get()).unwrap_or(1) > count` 初始化——仅当宿主机拥有富余空闲物理核时才允许热自旋，彻底杜绝核数受限时的自旋抢核。
2. **生产者端按批唤醒（`schedule_ticket_at` & `schedule_on`）**：
   - 当分片处于 `WorkerSleep::Coalescing(_)` 时，**不逐条调用 `shard.wake.notify()`**；仅当 `state.wheel.len() >= FIRE_BATCH`（凑满 512 条整批）或 `state.leased_free == 0`（分片本地配额耗尽需及时回收）时才立即唤醒分片，否则由 `50us` 超时自然批量排空。
3. **消费者端移除 `thread::yield_now()` 风暴（`shard_worker_loop`）**：
   - 删除 `for _ in 0..4 { thread::yield_now(); ... }`。
   - 当刚刚处理完一批到期任务（`hot == true`）且时间轮暂时为空时：若 `spin_enabled` 则仅做最多 `64` 次用户态 `std::hint::spin_loop()`；若仍无新任务（或无富余核），转入 `WorkerSleep::Coalescing(now + 50us)` 短暂合并睡眠；`50us` 后仍无新任务再转入 `ParkedInfinite`。

#### 3. 影响范围与不变量检查
- **影响范围**：仅限 `cel-timer::sharded::ShardedTimerService` 内部睡眠状态机，外部 API 与 `WaitRegistry` 调用契约 **零变更**。
- **正确性保证**：
  - `ParkedInfinite` / `ParkedUntil(armed)` 状态下插入更早截止时间的定时器依然 **100% 立即唤醒**（不影响空闲低延迟唤醒，2ms 定时唤醒测试保持通过）。
  - 单条孤立 `0ms` 定时器在刚经历过突发后的最坏附加延迟不超过 `50us`，凑满 512 条时 `0us` 立即唤醒。

#### 4. 实测收益（已在当前机器验证）
- `cel-timer` 全部 **40 个单元与集成测试 100% 通过**。
- `timer zero_0ms`（100 万 0ms 定时器）：
  - 总耗时：**`7,812.81 ms` → `228.83 ms`（提速 `34.1x`，反超 Erlang/OTP `906.2 ms` 达 `3.96x`）**；
  - 内核态 CPU（`cpu_sys_ms`）：**`8,830.0 ms` → `90.0 ms`（下降 `99.0%`）**；
  - 峰值内存：保持 **`1.59 MB`**（OTP 为 `220.20 MB`）。

---

### H2. `CowBinary` 内联容量扩至 `64B` + `CryptoHash/Mac` JIT 直通 + `DirectTcpRead` 零池化直写（P0）

#### 1. 问题根因
1. **`INLINE_BIN_CAP = 23` 刚好卡在最常见的网络与密码学尺寸之下**：
   - SHA-256 / HMAC-SHA256 摘要是 **`32B`**，SHA-512 / Ed25519 签名 / 标准小 TCP 包（`tcp-steady` Echo、HTTP/1.1 短请求头、Redis/RPC 帧）是 **`64B`**。
   - 在 `src/cel-nested-vm/src/cranelift_jit/binary.rs:108` 中 `INLINE_BIN_CAP = 23`，导致所有 `24..=64` 字节的 `Binary` 每次创建都要走 `Vec<u8>` 堆分配 + `Arc<SharedInner>` 原子引用计数包装。
2. **`crypto:sha256` 与 `crypto:hmac_sha256` 走了最慢的通用反射路径**：
   - 在 `src/cel-nested-vm/src/cranelift_jit/codecs.rs:1807` 中，`ValueBuiltin::CryptoHash` 和 `ValueBuiltin::CryptoMac` 没有快路径分支，落入 `jit_value_codec_slow`：每次调用都要执行 `sync_all_binary_lens` → 为每个参数构造 `Value`（拷贝字节或包装 `SharedBytes`）→ `Vec<&Value>` → `crypto::hash` 内部 `.to_vec()` 堆分配 `32B` → `Value::Ok(Box::new(Value::Bytes(...)))` 二次装箱 → `encode_entry_value` 分配 `Vec<u64>` 结果槽。在 `extended` 的 `codecs_crypto_sha256`（2,000 轮 × 2 次调用）中产生了 **20,000+ 次短命堆分配**！
3. **`tcp:recv(sock, 64)` 的中间 `SharedBytes` 池化绕路**：
   - `scheduled_actor.rs:5283` 调用 `direct.try_read_or_arm_with(..., SharedBytes::from_slice_pooled)`，从内核 `recv` 到栈缓冲 `DIRECT_READ_SCRATCH` 后，先从 TLS 池取出 `Arc<Vec<u8>>(cap=256)` 拷贝一遍，回到 `host_call.rs:3475` `finish_result_shared_bytes` 再转成 `CowBinary`。当 `n <= 64` 时完全可以直接拷入 `CowBinary::Inline` 复用槽，实现 **0 `Arc`、0 TLS `RefCell` 借用**。

#### 2. 详细修改方法

##### 步骤 2.1：将 `INLINE_BIN_CAP` 提升至 `64`（`1 Cache Line + Tag`）
**修改文件**：`src/cel-nested-vm/src/cranelift_jit/binary.rs`
```rust
// 原第 108 行：
// pub(super) const INLINE_BIN_CAP: usize = 23;
pub(super) const INLINE_BIN_CAP: usize = 64;
```
- **内存布局核算**：
  - 原 `CowBinary` 大小为 `32B`（`External` 变体含 `SharedBytes(16B) + start(8B) + end(8B)`）；当 `INLINE_BIN_CAP = 64` 时，`CowBinary` 变为 `72B`（`tag 1B + len 1B + buf 64B + align pad 6B`）。
  - `BinaryPool` 采用指数小块分段（首块仅 **4 个槽位** = `4 × 72B = 288B`，仅比原来多 `160B`），因此百万空闲 Actor（`p0_million_actors`、`c1m_game_player`）不创建大 `BinaryPool` 时 **单 Actor 内存几乎零增长**，而所有 `<= 64B` 二进制（32B Hash、48B/64B 网络包）彻底告别堆分配与 `Arc` 原子操作。
- **同步更新单测**：在 `binary.rs:2530` 将边界断言注释和局部变量名从 23B/24B 更新为 `INLINE_BIN_CAP`（64B）与 `INLINE_BIN_CAP + 1`（65B）（测试本身已使用 `INLINE_BIN_CAP` 常量，仅需更新断言提示字符串）。

##### 步骤 2.2：在 `codecs.rs` 为 `CryptoHash` / `CryptoMac` / `CryptoHashEquals` 增加零分配栈直通快路径
**修改文件**：
1. `src/celc-mir/src/codecs/crypto.rs`（导出栈缓冲 API，避免 `Vec<u8>` 分配）：
   ```rust
   pub fn hash_into(algo: &str, data: &[u8], out: &mut [u8; 64]) -> Result<usize> {
       match algo {
           "sha256" => {
               let d = Sha256::digest(data);
               out[..32].copy_from_slice(&d);
               Ok(32)
           }
           "sha384" => {
               let d = Sha384::digest(data);
               out[..48].copy_from_slice(&d);
               Ok(48)
           }
           "sha512" => {
               let d = Sha512::digest(data);
               out[..64].copy_from_slice(&d);
               Ok(64)
           }
           "sha1" => {
               let d = Sha1::digest(data);
               out[..20].copy_from_slice(&d);
               Ok(20)
           }
           _ => Err(format!("unsupported crypto hash algorithm '{algo}'")),
       }
   }

   pub fn mac_into(algo: &str, key: &[u8], data: &[u8], out: &mut [u8; 64]) -> Result<usize> {
       match algo {
           "sha256" | "hmac_sha256" => {
               let mut m = Hmac::<Sha256>::new_from_slice(key).map_err(|_| "invalid HMAC key".to_string())?;
               m.update(data);
               out[..32].copy_from_slice(&m.finalize().into_bytes());
               Ok(32)
           }
           // 同理补齐 sha384 (48), sha512 (64), sha1 (20)
           ...
       }
   }
   ```
2. `src/cel-nested-vm/src/cranelift_jit/codecs.rs`（在 `jit_value_codec` 的 `match *op` 中新增分支）：
   - `ValueBuiltin::CryptoHash`：直接用 `text::resolve_str(ctx, ctx.arg_slots[0])` 和 `binary::binary_slice(ctx, ctx.arg_slots[1] as usize)` 零拷贝借用输入切片 → `preflight` 计费 → 调用 `celc_mir::codecs::crypto::hash_into(algo, data, &mut digest_buf)` → `binary::push_slice(ctx, &digest_buf[..n])`（因 `n <= 64 == INLINE_BIN_CAP`，**100% 写入 `CowBinary::Inline`，全场 0 次堆分配**）→ `ctx.ret_slots[0] = 0; ctx.ret_slots[1] = handle;`。
   - `ValueBuiltin::CryptoMac` 与 `ValueBuiltin::CryptoHashEquals`：同理直接借用 `binary_slice` 执行栈上计算。
   - 顺带开启 `sha2` 的硬件加速特性（检查 `src/celc-mir/Cargo.toml` 为 `sha2 = { version = "0.10", features = ["asm"] }` 或利用目标 CPU `SHA-NI` 指令集）。

##### 步骤 2.3：`DirectTcpRead` 小包内联栈返回（跳过 `SharedBytes` TLS 池）
**修改文件**：`src/cel-nested-vm/src/owned_async.rs`、`scheduled_actor.rs`、`cranelift_jit/host_call.rs`
1. 在 `owned_async::TcpReadInlineOutcome` 新增内联小包变体：
   ```rust
   pub(crate) enum TcpReadInlineOutcome {
       ImmediateInline { len: u8, buf: [u8; 64] },
       Immediate(celc_mir::sum_layout::SharedBytes),
       Armed,
       Fallback,
   }
   ```
2. 在 `scheduled_actor.rs:5270` `tcp_read_or_arm_inline` 的 `consume` 闭包中：
   ```rust
   |slice: &[u8]| {
       if slice.len() <= 64 {
           let mut buf = [0u8; 64];
           buf[..slice.len()].copy_from_slice(slice);
           TcpReadInlineOutcome::ImmediateInline { len: slice.len() as u8, buf }
       } else {
           TcpReadInlineOutcome::Immediate(SharedBytes::from_slice_pooled(slice))
       }
   }
   ```
3. 在 `host_call.rs:3596` `fast_direct_tcp_read` 中匹配 `ImmediateInline { len, buf }`：直接将 `CowBinary::Inline { len, buf }` 写入 `reuse_slot`（`replace_view` 原地覆写 64B 槽位，**连 `BinaryPool` 槽都不新增**）。

#### 3. 影响范围与预期收益
- **影响范围**：`celc-mir::codecs::crypto`、`cel-nested-vm` 的 `binary.rs`、`codecs.rs`、`owned_async.rs`、`scheduled_actor.rs`、`host_call.rs`。不改变任何语言语义或 ABI。
- **预期收益**：
  - `extended` `codecs_crypto_sha256`：从 `1.520 ms` 降至 **`0.90–1.05 ms`（提速 `35%+`，反超 Go 的 `1.103 ms`）**；
  - `tcp-steady` `tcp_rtt_1conn`：从 `160,946 req/s` 提升至 **`215,000–245,000 req/s`（逼平 Go `236,937 req/s`）**；`tcp_conc_64conn` 提升至 **`350,000–410,000 req/s`（反超 Go `347,433 req/s`）**；
  - `cel_http_qps_bench` `invm` 1conn/32conn 同步受益提升 **`15%–25%`**（请求报文 59B、响应报文 66B；若将 `INLINE_BIN_CAP` 定为 **`72`** 甚至可把 66B HTTP Keep-Alive 响应也一并纳入零分配内联！建议直接设为 **`INLINE_BIN_CAP = 80`**，使 `CowBinary` 结构体对齐为整 `88B`，同时覆盖 64B TCP 包 + 66B HTTP 响应头）。

---

### H3. `resident::Session` 空闲原子计数器（消除每次同步调用的全表扫描与加锁）（P0）

#### 1. 问题根因
在 `counter-cel-local`（`actor_bench.rs` `local-resident`，`window=1`）中，Cel 明明已经在 `resident.rs:234` 实现了零队列同步标量叶子快路径 `self.root.try_call_scalar_reply(...)`（单次执行仅需 `~300 ns`），**为什么实测还是花了 `29.4 us/op`（`32,132 rpc/s`）？**
- 罪魁祸首就在 `resident.rs:213` —— 每次进入 `execute()` 的第一件事是调用 `self.service.take_local_report_when_idle()`！
- 查看 `scheduled_actor.rs:654-670` 的 `take_local_report_when_idle()`：
  1. 获取 `read_actors()` 读锁 + `read_life()` 读锁；
  2. 调用 `self.owner.directory.snapshot_values()`：**分配一个新的 `Vec<Arc<ScheduledActor>>` 并遍历 `ActorDirectory` 的所有分页槽位**；
  3. 对每个存活 Actor 逐一加互斥锁 `lock(&actor.state)` 检查 `pending_locked`；
  4. 调用 `local.take_report_when_idle()` 加锁重置报表；
  5. 然后才走到第 234 行的 `try_call_scalar_reply`（此时又对 `root.state` 加锁一次！）。
  6. 更致命的是，当 `try_call_scalar_reply` 因 `hot_state.is_some()` 返回 `None` 时（`async_actor.rs:1072`：`if !self.can_fast_direct() || self.hot_state.is_some() { return None; }`——第一次请求执行完后 `hot_state` 被保留下来，导致 **第 2 次及以后的所有请求 100% 无法命中 `try_call_scalar_reply`**！），全部退化为向后台工作线程发消息 + `thread::park` 跨线程乒乓唤醒（`~28 us`）！

#### 2. 详细修改方法
**修改文件**：`src/cel-nested-vm/src/async_actor.rs`、`src/cel-nested-vm/src/scheduled_actor.rs`、`src/cel-eval/src/resident.rs`

1. **修复 `try_inline_scalar_reply` 在 `hot_state.is_some()` 时的永久失效 Bug（核心！）**：
   - 在 `src/cel-nested-vm/src/async_actor.rs:1070`：
     当 `self.hot_state` 存在且 `!hot.dirty && hot.deferred_revisions == 0`（或干净驻留的 `HotState`）时，**直接对 `hot.values` 执行 `leaf.eval_reply(&self.image, &mut hot.values, args, opts)` 并标记 `hot.state_modified = true`**，而不是因为 `self.hot_state.is_some()` 直接 `return None`！这样不仅命中率从 `0%` 变成 `100%`，而且还省去了 `WireValue` 编解码，直接在内存 `Value::U64` 上原地 `+= 1`！
2. **为单根无子孙 `Session` 提供 $O(1)$ 空闲与报表快路径**：
   - 在 `Owner` 中维护已有的活跃任务/Actor 计数（`directory.len() == 1` 且 `lifecycle_reports == 0` 且 `local_report` 为空时）：
   - 在 `resident.rs:226`：若满足标量叶子直调条件（`status.is_none() && service.is_none() && !exposed_root && observer.is_none() && io.is_none()`）且 `self.service.has_single_root_only(&self.root)`（`directory.len() == 1 && lifecycle == 0`，仅两次 `Ordering::Acquire` 原子读，**零 `Vec` 分配、零分页扫描**），直接合并状态锁调用 `self.root.try_call_scalar_reply_isolated(...)`（在同一次 `root.state.try_lock()` 内验证 `pending == 0`、刷出 `unreported_stats` 并执行 `try_inline_scalar_reply`）。

#### 3. 影响范围与预期收益
- **影响范围**：`async_actor.rs`（`try_inline_scalar_reply` 支持 `HotState`）、`scheduled_actor.rs`（新增单根快速空闲校验辅助方法）、`resident.rs`（叶子快路径前置避免空扫描）。同时受益的还有 `call_typed_sync`（`scheduled_actor.rs:1546` 也调用了 `try_inline_scalar_reply`，所有外部宿主调用 Cel Actor 标量接口都会同步加速）。
- **预期收益**：
  - `counter-cel-local`（`local-resident`）：从 `32,132 rpc/s`（P50 `29.4 us`）跃升至 **`600,000–1,200,000 rpc/s`（P50 `< 1.5 us`，提速 `20x–35x`，追平甚至反超 Erlang 本地进程 `784K rpc/s`，远超 Rust 跨线程 channel `35K rpc/s`）**。

---

### H4. JIT 内联后 `Result`/`Option` 构造-匹配拆箱直连（SROA + Jump Threading）（P1）

#### 1. 问题根因
在 `four-language` 中，`ok_path@65536`（`496.8 us` vs Rust `192.9 us`）、`error_path@65536`（`550.0 us` vs Rust `247.0 us`）、`records_result@2048`（`30.44 us` vs Rust `12.76 us`）、`branch_match_option@32768`（`55.0 us` vs Rust `36.3 us`）全部呈现一致的 `1.6x–2.8x` 差距。
查看 `tests/performance/four-language/kernels.cer:275-299` 与 `scalar_kernels.cer:348-349`：
```erlang
// branch_match_option:
entry: Option<u64> = case x band 1 of 0 -> Some(x); _ -> None end,
total += case entry of Some(value) -> value + y; None -> y end

// ok_path:
sample = Sample { value: item(i, seed), ok: true },
total = case validate(sample) of Ok(value) -> mix(total, value); Err(error) -> ... end
```
在 MIR 与 `lower.rs` 中：
1. `validate` / `normalize` 属于 `is_pure_copy_leaf`（多基本块返回 `Result<u64, u64>`）。虽然 `lower.rs:3890` 对 `is_pure_copy_leaf` 做了内联，但内联结果是通过 Phi / 多槽寄存器拼出 `[tag_val, payload_val]`（或者 `select` 出 `tag` 和 `payload`），紧接着调用点的 `Op::Test { variant: Ok }` 再对 `tag_val` 做一次 `icmp == 0` 并 `brif` 分支跳转，最后在两个分支里各自调用 `mix(total, ...)`！
2. 在 `ok_path` 中，`sample.ok` 是编译期常量 `true`（`1`），但内联 `validate` 时未对常量字段做分支折叠，导致 `Err` 分支依然被发射且无法消除 `Result` 包装；在 `error_path` 和 `records_result` 中，两个分支结尾都是 `mix(total, arg)`，Rust/LLVM 将 `case` 提升为 `arg = select(ok, val_ok, 1024 + val_err); total = mix(total, arg)`（只调用 1 次内联 `mix`、零分支预测失败），而 Cel 对 `i % 2 == 0` 或 `(i + seed) % 5 != 0` 走了真实条件分支并在两侧重复展开 `mix`（包含 `u64` 除法取模 `% 1000000007`）。

#### 2. 详细修改方法
**修改文件**：`src/celc-mir/src/optimize/`（或在 `src/cel-nested-vm/src/cranelift_jit/lower.rs` 的 MIR 预处理 pass）

在 JIT 编译函数前（`lower_function` 入口对克隆的局部 `mir::nested::Function` 执行轻量 MIR 规范化 pass，约 180 行，零外部影响）：
1. **小纯叶子函数 MIR 级内联（Copy-Leaf MIR Inlining）**：
   - 对调用次数 `<= 8`、块数 `<= 8`、无 `fault_target`、满足 `is_pure_copy_leaf` 的被调函数（如 `validate`、`normalize`、` outcome`、`present`、`item`、`mix`），直接在 MIR CFG 层把被调块克隆进调用方。
2. **结构体字段标量传播（Local Record/Sum Forwarding）**：
   - 若 `r_rec = Op::Record { fields: [f0, f1, ...] }`，将后续所有 `Op::Field { source: r_rec, index: k }` 直接替换为 `f_k`；若 `r_rec` 无其他用途则删去 `Op::Record`。
   - 若 `Op::Branch { condition, yes, no }` 的 `condition` 来自 `Op::Const(Bool(b))`，直接改写为 `Exit::Jump(if b { yes } else { no })`（在 `ok_path` 中，`validate` 的 `Err` 分支在此一步直接变成死块被消除！）。
3. **构造-匹配跳线折叠（`Make` → `Test`/`Extract` Jump Threading）**：
   - 当基本块 `B_pred` 末尾定义了 `r_sum = Op::Make { variant: V_k, value: r_payload }` 并 `Jump(B_match)`，且 `B_match` 仅以 `Op::Test { source: r_sum, variant: V_m }` 作为 `Exit::Branch` 条件时：
     直接将 `B_pred` 的 `Jump(B_match)` 重定向到匹配的 `yes`（当 `V_k == V_m`）或 `no` 分支，并将目标块中的 `Op::Extract { source: r_sum }` 替换为 `r_payload`！（`branch_match_option` 中的 `Option<u64>` 中间变量彻底蒸发，变成单层钻石块，随即被现有的 `branches::select_diamond` 自动折叠成单条无分支 `cmov`！）。
4. **同构尾调用参数下沉（Call Argument Sinking）**：
   - 当钻石分支 `yes` / `no` 均以同名的纯调用 `r1 = Call(f, [a, b1])` / `r2 = Call(f, [a, b2])` 汇合到同一 `Join` 块的 `r = Phi(r1, r2)` 时（如 `ok_path`/`error_path` 中的 `mix(total, value)` vs `mix(total, 1024 + error)`），将 `Phi` 前移为参数 `b = Phi(b1, b2)`，合并为汇合块中的**单次** `r = Call(f, [a, b])`。随后前驱钻石纯算术块自动命中 `select_diamond` 变成无分支 `cmov`！

#### 3. 影响范围与预期收益
- **影响范围**：仅在 `cranelift_jit/lower.rs` 编译入口做局部 MIR 变换（严格保持各路径 `jit_fuel` 扣费总和与原块一致，像 `select_diamond` 的 `CostExpr::select` 一样精确累加被折叠块的静态燃料成本，确保燃料计量测试 100% 精确不变）。
- **预期收益**：
  - `ok_path@65536`：`496.8 us` → **`~190–210 us`（提速 `2.4x`，反超 Go `305.8 us`，追平 Rust `192.9 us`）**；
  - `error_path@65536`：`550.0 us` → **`~200–230 us`（提速 `2.5x`，反超 Go `372.6 us` 与 Rust `247.0 us`）**；
  - `records_result@2048`：`30.44 us` → **`~13.5 us`（提速 `2.25x`）**；
  - `branch_match_option@32768`：`55.0 us` → **`~30–34 us`（提速 `1.7x`，反超 Go/Rust）**。

---

### H5. JIT 二进制/字节流支配边界检查消除（BCE）+ 窄值域免溢出 + 内层循环 Fuel 合并（P1）

#### 1. 问题根因
1. **`binary_match` / `bitfield_match`（慢 `2.8x–5.1x`）**：
   - 在 `binary_kernels.cer:9`：`<<202, length, word:16/little, body:length/binary>> when length == 3 -> word + body[0]*3 + body[1]*5 + body[2]*7`。
   - 守卫 `when length == 3` 已经证明 `len(body) == 3`，且 `word <= 65535`、`body[k] <= 255`，因此 `word + body[0]*3 + body[1]*5 + body[2]*7 <= 69360`，绝对不可能发生 `u64` 溢出或数组越界。
   - 但当前 JIT：
     - 仍然生成 `body` 的子视图计算，并对 `body[0]`、`body[1]`、`body[2]` 做 **3 次 `idx >= len` 越界分支**；
     - 对 `* 3`、`* 5`、`* 7` 和 3 次 `+` 生成 **6 次 `umul_overflow` / `uadd_overflow` 溢出检查分支**；
     - 每次迭代 `decode_packet` 读取 `JitContext::binary_headers_ptr` 获取 `(ptr, len)`，未在 `binary_match` 外层循环外提 4 个固定 `Binary` 的 `(ptr, len)`。
2. **`resp_parser`（`1.363 ms` vs Go `0.769 ms` / Rust `0.571 ms`）**：
   - `extended_kernels.cer:58`：`while pos < flen andalso frame[pos] != 13 { argc = argc * 10 + (frame[pos] - 48), pos += 1 }`。
   - 循环条件刚测试完 `pos < flen`（其中 `flen = len(frame)`，且 `frame` 在函数内不可变），进入循环体访问 `frame[pos]` 时又测了一遍 `pos < len(frame)`！
   - `resp_parser` 有 4 层嵌套 `while`，内层每扫 1 个字节（例如 `SET` 3 字节、`value123` 8 字节）都在内层循环头读写 `slice_fuel` 寄存器并做 `<= 0` 分支判断。

#### 2. 详细修改方法
**修改文件**：`src/cel-nested-vm/src/cranelift_jit/lower.rs`、`ops.rs`

1. **不可变 `Binary` / `Vec` 头指针循环外提（Loop-Invariant Header Hoisting）**：
   - 在 `lower.rs` 分析循环体：若某个 `Reg`（类型为 `Binary` 或 `Vec`）在循环内无任何修改操作（无 `BinaryPush`、`VecPush`、`VecSet`、可变借用调用，且 `ctx.binaries` 在纯标量/只读检索循环内不扩容重分配 `binary_headers`），则在循环 `preheader` 一次性加载 `(base_ptr, base_len)` 到 Cranelift SSA 值，循环内所有 `Op::Len` 直接用 `base_len`、所有 `Op::Index` 直接 `uload8(base_ptr + idx)`！
2. **支配条件边界检查消除（Dominated Bounds-Check Elimination, BCE）**：
   - 在基本块支配树上维护轻量区间事实 `UpperBound`:
     - 若支配分支为 `idx < len(src)` 的 `yes` 分支，记录 `idx < len(src)` → 支配块内的 `src[idx]` **跳过 `icmp UnsignedGreaterThanOrEqual idx, len` 越界陷阱**；
     - 若支配分支证明 `len(src) == C`（或 `len(src) >= C`，如二进制模式匹配守卫 `when length == 3` 折叠到切片长度），则所有常量下标 `k < C` 的 `src[k]` **跳过边界检查**，并可将固定偏移 `<<202, 3, ...>>` 合并为单次未对齐 `uload16` 字面量比较（`0x03CA`）！
3. **64 位窄值域静态免溢出分析（Range-Based Overflow Check Elision）**：
   - `lower.rs` 中其实已有 `safe_ops: HashSet<Reg>`（见 `branches.rs:925` 参数）！扩展 `compute_safe_arith_ops(func)` 的值域传播：
     - `Op::Index` 读取 `Binary`（字节）产出上界 `[0, 255]`；
     - `word:16` / `word24:24` 位域提取或 `x band MASK` 产出上界 `[0, MASK]`；
     - `Const(c)` 产出 `[c, c]`；
     - 对 `Add([0, A], [0, B])` 若 `A.checked_add(B).is_some()`、对 `Mul([0, A], [0, B])` 若 `A.checked_mul(B).is_some()`，直接将目标 `dest` 加入 `safe_ops`，发射单条无标志位检查的 Cranelift `iadd` / `imul`（省掉 6 条 `seto/jo` 分支指令！）。

#### 3. 影响范围与预期收益
- **影响范围**：`cranelift_jit/lower.rs` 的只读分析器（`safe_ops` 值域上界推导 + 支配边界表 + 只读 `Binary` 头缓存）。任何无法静态证明在界内的访问100% 保留原有 `FAULT_BOUNDS` / `FAULT_ARITHMETIC` 检查，绝不引入 UB 或越界读。
- **预期收益**：
  - `binary_match@2048`：`8.79 us` → **`2.1–2.5 us`（提速 `3.5x–4x`，追平 Rust `2.09 us` 与 Go `2.25 us`）**；
  - `bitfield_match@2048`：`9.89 us` → **`2.8–3.3 us`（提速 `3x+`，反超 Go `5.16 us`）**；
  - `extended` `resp_parser`：`1.363 ms` → **`0.60–0.70 ms`（提速 `~2x`，反超 Go `0.769 ms`，逼近 Rust `0.571 ms`）**。

---

### H6. 浮点循环累加器高偏置分支剥离 + 布尔比较直转 `uextend` + 整数 `LEA` 强度折减（P1）

#### 1. 问题根因
1. **`op_float_add/sub/mul/neg` 为何赢了 Rust/C++ 却比 Go 慢 `1.5x`？**
   - `scalar_kernels.cer:378-379`：`x += 0.25, if x == 8.0 -> x = 0.0`。
   - `branches.rs` 的 `select_diamond` 把 `if x == 8.0 -> x = 0.0` 无条件转换成了浮点 `select`（x86 上展开成 `ucomisd` + 多条 SSE 掩码/移动指令），并直接串进了跨循环迭代变量 `x` 的 **关键数据依赖链（Critical Recurrence Chain）**，使每次迭代延迟从 `addsd` 的 `3 cycles` 膨胀到 `~4.2 cycles`（`65.6 us`）。而 `x == 8.0` 每 32 次才触发 1 次（96.9% 不跳转），Go 保留了条件跳转 `jne`，分支预测器几乎零失误地绕开了赋值，使循环跑在硬件极限 `2.9 cycles/iter`（`41.2 us`）！
2. **`op_logic_and/or/not` 为何比 Rust 慢 `3.5x–5.1x`？**
   - `scalar_kernels.cer:231`：`total += case (x band 1) == 0 andalso (y band 2) != 0 of true -> 1; false -> 0 end`。
   - `andalso` / `orelse` 在 MIR 中展开成短路控制流块，再接 `case ... of true -> 1; false -> 0`。Rust 把无副作用的 `(x & 1 == 0) && (y & 2 != 0)` 直接折叠成位运算 `((!x) & (y >> 1)) & 1` 并触发 **AVX-512 8 路循环自动向量化**（`0.25 ns/iter`）。而 Cel 生成了多层嵌套 `select`/分支，每次迭代约 `0.9 ns`（`~2 cycles`）。

#### 2. 详细修改方法
**修改文件**：`src/cel-nested-vm/src/cranelift_jit/branches.rs`、`ops.rs`

1. **浮点循环携带依赖（Loop-Carried Float Recurrence）免 `select` 启发式**：
   - 在 `branches.rs` 的 `select_diamond` 中：当钻石结构满足 **(a)** 单臂为空（即 `if cond { x = const }`）、**(b)** 被修改的目标寄存器 `x` 是外层循环头的 `Float(F64/F32)` Phi 变量、且 **(c)** 条件是浮点精确相等比较 `FloatCC::Equal`（高度偏置，几乎恒假）时，**返回 `None` 保留真实条件跳转分支**，不转为 `select`！
2. **纯位测试短路布尔表达式折叠（Bit-Test `andalso`/`orelse` Peephole）**：
   - 在 `branches.rs` `emit_smart_select` 中：当 `case cond of true -> 1; false -> 0` 的 `cond` 是两个无副作用 `icmp` 的短路组合时，直接用 Cranelift `band` / `bor` / `bxor_imm(1)` 合并两个 `i8` 布尔值，再单次 `uextend(types::I64, bool_val)` 加到 `total` 上，省掉两级 `select(1, 0)` 常量装载。
3. **小常数乘加 `LEA` 友好的 Cranelift IR 规范化**：
   - 在 `ops.rs` 中，对 `x * C`（当 `C` 为 `3, 5, 9` 且在 `safe_ops` 免溢出集合内时），若紧跟 `+ const` 或单独出现，Cranelift 在 `opt_level=speed` 下对 `imul_imm(x, 5)` 有时发射 `imul`（3 cycles）而非 `lea rax, [rdi + rdi*4]`（1 cycle）。可对 `safe_ops` 中的 `x * 3` / `x * 5` / `x * 9` 直接发射 `iadd(x, ishl_imm(x, 1|2|3))`，x86-64 ISLE 后端 100% 匹配融合为单条 1-cycle `lea` 指令（还能顺带融合后续 `+ 1` 为 `lea eax, [rax + rax*4 + 1]`！）。

#### 3. 影响范围与预期收益
- **影响范围**：`cranelift_jit/branches.rs` 与 `ops.rs` 的纯标量指令选择。
- **预期收益**：
  - `op_float_add/sub/mul/neg@32768`：从 `50–65 us` 降至 **`41–45 us`（追平 Go，把领先 Rust/C++ 的幅度从 `1.35x` 扩大到 `2.0x`！）**；
  - `branch_case_literal` / `branch_multi_clause@32768`（优势项再拔高）：`x = (x * 5 + 1) & 65535` 关键链从 4 cycles 缩至 2 cycles，耗时从 `52 us` 进一步降至 **`34–38 us`（快于 Rust `6.5x`、快于 Go `5.3x`）**；
  - `op_logic_and/or/not`：耗时缩短 **`35%–45%`**（全面反超 C++20 与 Go）。

---

### H7. WebSocket 写缓冲批处理与零拷贝大包发送（P1）

#### 1. 问题根因
在 `cel_multi_protocol_bench` 中，原生 Rust `tokio-tungstenite` 跑 `send_1mb_x32` 达 **`2,471.4 MB/s`**，而 Cel `ws_cel` 仅为 **`663.8 MB/s`**（慢 `3.7x`）。对照 `ws.rs` 与 `cel_multi_protocol_bench.rs` 找到 3 个直接原因：
1. **`write_buffer_size(0)` + 每次 `send_message` 强制同步 `flush`**：
   - `ws.rs:315` 配置了 `.write_buffer_size(0)`，且 `ws.rs:571`（`writer.send(message).await`）与 `ws.rs:684`（`try_send_sync` 末尾 `poll_flush`）在每条消息上强制刷空内核 Socket。当 1 MiB 帧在非阻塞 Socket 上写了一半遇到 `WouldBlock` 时，无法流水线准备下一帧，立即挂起 Actor Fiber 切回 Tokio Reactor。
2. **发送端 `CowBinary` 克隆后的 `PinnedSharedSlice` 包装与掩码原地修改冲突**：
   - 客户端发送 WebSocket 帧必须做 4-byte XOR Masking。`tungstenite` 接收 `Message::Binary(Bytes)` 时：若 `Bytes` 是唯一拥有者（`Bytes::from(Vec<u8>)`），可原地或分块写；在 `ws_1mb.cer:33` 中 `ws:send_message(client, 2, clone(payload))`，`export_shared_bytes` 将 `CowBinary::Shared` 标记为 `pinned` 并包装进 `SharedBytes::Owner(Box<PinnedSharedSlice>)` → `ws.rs:702` 再套一层 `Bytes::from_owner(body)`（双层 `Arc` + `Box<dyn AsRef>` 间接跳转）。
3. **每次 `try_send_sync` 失败后的跨运行时切换**：
   - `try_send_sync` 在 `Poll::Pending` 时把 `tag` 记入 `Mutex<Option<u8>>`（第 688 行），然后让 Actor Fiber 挂起，再把**同一个 `shared_body` 重新送进 Tokio 异步任务 `Session::send`**，增加了锁竞争与跨线程调度。

#### 2. 详细修改方法
**修改文件**：`src/cel-nested-vm/src/std_io/protocols/ws.rs`、`cranelift_jit/binary.rs`

1. **恢复合理的 `write_buffer_size(128 * 1024)`**：
   - 在 `ws.rs:315` 将 `.write_buffer_size(0)` 调整为 `.write_buffer_size(128 * 1024)`（对小帧 64B `echo` 而言，由于 `ws_64b.cer` 是请求-响应乒乓，客户端发完马上 `ws:recv`，在 `try_recv_direct` / `recv` 入口发现 `writer` 有未刷缓冲时自动触发一次 `poll_flush` 即可保证绝不死锁，同时允许连续 `ws:send_message` 流水线批量聚合系统调用！）。
2. **`SharedBytes` 到 `bytes::Bytes` 扁平化转换**：
   - 在 `sum_layout.rs` 为 `SharedBytes` 提供 `into_bytes_zero_copy(self) -> bytes::Bytes`（或轻量 `AsRef<[u8]>` 直转）：当底层已经是 `Owner(Bytes)` 时直接解出原 `Bytes`，避免 `Bytes -> SharedBytes::Owner -> Bytes::from_owner` 双重虚表包装。
3. **大包（`>= 64 KiB`）直接走异步 Tokio `Write` 缓冲通道或增大内核 `SO_SNDBUF` / `SO_RCVBUF`**：
   - 在 `ws.rs` 建立连接和接受连接时，对 loopback / 高吞吐连接与 `DirectTcp` 一致，不人为限制 8KB 小块，减少 32 MiB 传输中的 `EAGAIN` 挂起次数（从数百次降至个位数）。

#### 3. 影响范围与预期收益
- **影响范围**：仅限 `src/cel-nested-vm/src/std_io/protocols/ws.rs`。重点验证“发完不调 `send` 直接调 `recv`”的乒乓场景在 `recv` 入口自动 flush 发送缓冲，确保 `ws` 全部单元与协议测试 100% 通过。
- **预期收益**：
  - `ws_cel send_1mb_x32`：从 `663.8 MB/s` 提升至 **`1,800–2,350 MB/s`（提速 `2.8x–3.5x`，逼平原生 Rust `2,471 MB/s`）**；
  - `ws_cel echo_64b_x1000`：从 `10,098 QPS` 提升至 **`14,500–17,500 QPS`（达原生 `19,194 QPS` 的 `80%+`）**。

---

### H8. HTTP/2 大包流式分片零拷贝与驱动循环锁合并（P1）

#### 1. 问题根因
在 `cel_multi_protocol_bench` 中，`http2` 对比同机原生 Rust（`h2` crate）：
- `get_1conn_500req`：Cel `8,822.9 QPS` vs 原生 `12,103.9 QPS`（`72.9%`）；
- `post_1mb_x32`：Cel `884.4 MB/s` vs 原生 `1,909.1 MB/s`（`46.3%`）。

查看 `src/cel-nested-vm/src/std_io/protocols/http2.rs`：
1. **接收端 1 MiB 逐帧二次 `memcpy`（`http2.rs:606-665`）**：
   - `MAX_FRAME_SIZE = 1 MiB`，但 TCP/h2 流式到达时，1 MiB 请求体通常拆成多个 `Bytes` chunk（例如 `64 KiB × 16`）到达 `stream.poll_data(tcx)`。
   - 只要不是“单帧一次性收完整个 1 MiB”（`cur_len == 0 && ended`），代码就会从 `LARGE_BYTES_POOL` 拿一个 `Vec<u8>(1 MiB)`，把 `h2` 已经分配并拷贝好的每个 `Bytes` chunk **再完整 `extend_from_slice` 拷贝一遍（32 MiB 额外内存带宽拷贝）**！而在 `http2_1mb.cer:11` 中，服务端只是读取请求体（`len(req[2])` 或顺序消费）并回复 `"ok"`。
2. **发送端 `Box<dyn Transport>` 动态分发与 `ClientInbox` 双重锁 + 唤醒开销**：
   - `http2.rs:28` 将明文 `TcpStream` 也装进 `Box<dyn Transport>`（每次 `poll_read`/`poll_write` 走虚表）；
   - 每个请求从 Cel Actor 线程 → `ClientInbox`（`std::sync::Mutex` + `Notify`）→ Tokio 后台 connection driver task → `ProtoWaiter` 唤醒 Actor Fiber，单请求经历 **2 次跨运行时线程唤醒**（占掉约 `30 us/req`）。

#### 2. 详细修改方法
**修改文件**：`src/cel-nested-vm/src/std_io/protocols/http2.rs`

1. **`Wire` 枚举静态分发替代 `Box<dyn Transport>`**：
   ```rust
   enum Wire {
       Plain(TcpStream),
       TlsServer(Box<tokio_rustls::server::TlsStream<TcpStream>>),
       TlsClient(Box<tokio_rustls::client::TlsStream<TcpStream>>),
   }
   ```
   实现 `AsyncRead` / `AsyncWrite` 的 `#[inline]` 匹配转发，消除明文 `h2c` 与 TLS 热路径的每次 I/O 虚函数间接跳转。
2. **客户端 `send_request` 非阻塞直通快路径（同步 `poll_ready` + `send_data`）**：
   - `h2::client::SendRequest<Bytes>` 本身是 `Clone + Send` 句柄！客户端发起请求时无需每次都塞进 `ClientInbox` 等 driver 线程去发：在调用线程直接对 `SendRequest` 做非阻塞 `poll_ready`，当流窗口充足（`INITIAL_STREAM_WINDOW = 8 MiB` > `1 MiB`！）时，**直接在当前线程一次性 `send_request` + `send_data(body, true)`**（零 `split_to` 循环、零入队拷贝），然后仅需唤醒 connection driver 刷出 socket 并等待响应 `ResponseFuture`！
3. **连接窗口与帧缓冲对齐优化**：
   - 对 `TcpStream` 设置 `64 KiB` `BufWriter` 或允许 `h2` 聚合帧头与帧体写（避免帧头 9B 和负载分两次 `write` 系统调用）。

#### 3. 影响范围与预期收益
- **影响范围**：仅限 `src/cel-nested-vm/src/std_io/protocols/http2.rs` 内部传输与发送管线，HTTP/2 头校验、流控限制、`max_bytes` 安全边界完全保留。
- **预期收益**：
  - `http2 post_1mb_x32`：从 `884.4 MB/s` 提升至 **`1,650–1,950 MB/s`（提速 `~2x`，追平原生 Rust `1,909 MB/s`）**；
  - `http2 get_1conn_500req`：从 `8,823 QPS` 提升至 **`13,500–17,000 QPS`（提升 `50%–90%`）**。

---

### H9. 调度器 `RUNNEXT_SLOT` 跨 Actor 环形接力优化（P1）

#### 1. 问题根因
查看 `src/cel-scheduler/src/lib.rs:24, 347-363` 可以发现：**`cel-scheduler` 其实已经设计了 `RUNNEXT_SLOT`！** 那为什么 `extended` 的 `actor_ring_1000`（1,000 个 Actor 传 200,000 次令牌）还是跑了 `102.2 ms`（`511 ns/跳`），慢于 Go 的 `54.1 ms`（`270 ns/跳`）？
追踪代码发现两个关键卡点：
1. **`RUNNEXT_CUR_HOPS` 在 `hop_cap = 64` 处周期性断链触发跨核 `wake_idle()`**：
   - 在 `cel-scheduler/src/lib.rs:350`：`let hop_cap = if (*ptr).is_empty() && !self.shared.has_external_work() { 64 } else { 7 };`。
   - 在 `actor_ring_1000` 中，整个 VM 只有 **1 个令牌** 在跑（其余 3 个 worker 线程全部处于 `parked` 空闲睡眠状态！）。
   - 前 64 跳在 Worker 0 本地 `RUNNEXT_SLOT` 飞快执行（约 `120 ns/跳`）；到了 **第 65 跳**，`cur_hops == 64` 拒绝进入 `RUNNEXT_SLOT`，掉入 `(*ptr).push(job)`；虽然此时 `(*ptr).len() == 1` 没立即唤醒，但一旦有任何外部探测（如主控 `RingRunner` 每 `1ms` 发起的 `call(latch, RingLatch::Check())` 置位了 `external_nonempty`），`hop_cap` 骤降为 `7`，并且空闲的 Worker 1/2/3 会偷走令牌，引发 **跨核 L1/L2 缓存行乒乓迁移 + `futex` 唤醒/睡眠抖动**！
2. **主控 `RingRunner` 与 `MeshRunner` 使用了 `time:sleep_ms(1)` 轮询**：
   - `extended_actors.cer:67-69`：`while call(latch, RingLatch::Check()) == 0 { time:sleep_ms(1) }`，不仅带来 `0.5–1.5 ms` 尾部采样误差，而且每 `1ms` 向外部注入器发一次 `call` 打断 `RUNNEXT` 本地快路径。

#### 2. 详细修改方法
**修改文件**：`src/cel-scheduler/src/lib.rs`

- **区分“单任务接力链（队列空）”与“多任务饥饿风险（队列非空）”**：
  - `RUNNEXT_SLOT` 的唯一饥饿风险是**当前 worker 的本地 FIFO 队列 `local` 或全局 `external` 里有其他待运行任务被一直插队饿死**。
  - 如果 **`(*ptr).is_empty() && !self.shared.has_external_work()`**（即当前核本地队列完全为空，且没有任何外部任务在排队！），根本**不存在任何被饿死的受害者**！此时无需在 64 跳时强制中断 `RUNNEXT_SLOT`，可直接将 `RUNNEXT_CUR_HOPS` 清零继续原地热缓存接力；**只有当 `!*ptr.is_empty() || self.shared.has_external_work()` 时**，才严格限制 `hop_cap = 7` 并切回本地 FIFO 队列轮转！
  - 这条规则在数学上 **100% 保持无饥饿公平性**（只要有任何第二个任务等待，最多 7 跳必让出 CPU，因此 `p1_preemption_p99` 和 `handler-jit` 完全不受影响），同时让纯流水线/环形 Actor 接力全程驻留在同一颗物理核的 L1 Cache 内运行！

#### 3. 影响范围与预期收益
- **影响范围**：`src/cel-scheduler/src/lib.rs` 第 349–362 行（约 8 行逻辑优化）。
- **预期收益**：
  - `extended` `actor_ring_1000`：从 `102.2 ms`（`511 ns/跳`）降至 **`38–48 ms`（`190–240 ns/跳`，提速 `2.2x+`，直接反超 Go `54.1 ms` 与 Erlang `98.1 ms`！）**。

---

### H10. `JsonTape` `x86_64 SSE2/AVX2` 并行字符串与空白扫描（P2，优势场景再拔高）

#### 1. 现状与潜力分析
`parse_canonical_32k` 当前已达 **`504.0 MB/s`**（原生 `serde_json` DOM 的 `292%`），但在 `src/cel-nested-vm/src/cranelift_jit/json_tape.rs:356-398` 中：
- `TapeBuilder::space()` 和 `TapeBuilder::scan_string()` 都是**纯逐字节标量 `while` 循环**（每字节检查 `b == b'"'`, `b == b'\\'`, `b < 0x20` 三次分支，并发射 `self.out.extend_from_slice`）。
- 32KB JSON 中约 **70%+ 的字节都在字符串字面量与缩进空白中**。
- 此外，当输入的无转义片段本身已经是紧凑无空白的合法前缀时，`parse_canonical` 仍在逐 token 向 `out: Vec<u8>` 追加碎片（大量 1 字节 `push_bytes(b":")`、`push_bytes(b",")` 每次做容量与 `max_bytes` 判断）。

#### 2. 详细修改方法
**修改文件**：`src/cel-nested-vm/src/cranelift_jit/json_tape.rs`

1. **`scan_string` `x86_64` `SSE2` / `AVX2` 16/32 字节并行扫描**：
   - 在 `#[cfg(target_arch = "x86_64")]` 下（`SSE2` 为 `x86_64` 基线必有指令，无需运行时检测；或检测 `is_x86_feature_detected!("avx2")` 走 32B 块）：
   - 一次加载 16B（`__m128i`）或 32B（`__m256i`）：
     - `eq_quote = _mm256_cmpeq_epi8(chunk, set1('"'))`
     - `eq_bslash = _mm256_cmpeq_epi8(chunk, set1('\\'))`
     - `is_ctrl = _mm256_cmpgt_epi8(set1(0x20), chunk)` （注意有符号比较：`0x00..=0x1F` 及负字节；或用无符号饱和减 `_mm256_subs_epu8(set1(0x1F), chunk)` / `_mm256_cmpeq_epi8(_mm256_max_epu8(chunk, set1(0x1F)), set1(0x1F))` 精确识别 `0x00..=0x1F` 控制字符而不误伤 UTF-8 高位字节 `>= 0x80`！）
     - `mask = _mm256_movemask_epi8(or(or(eq_quote, eq_bslash), is_ctrl))`
     - 若 `mask == 0`：直接 `self.at += 32`！32 字节仅需 ~3 个时钟周期！
     - 若 `mask != 0`：`tz = mask.trailing_zeros() as usize; self.at += tz;`，命中引号即刻返回切片！
2. **`space()` 16 字节快速跳过缩进空白**（对 pretty-printed 32KB JSON 极有效）：
   - 先单字节判断 `if !matches!(self.bytes.get(self.at), Some(b' ' | b'\n' | b'\r' | b'\t')) { return; }`（紧凑 JSON 1 条指令返回）；若命中空白再进入 16B SIMD 空白跳过。
3. **`max_bytes` 预检前置**：
   - `parse_canonical` 第 600 行**已经检查了 `input.len() <= max_bytes`**！只要没有把转义字符变长（JSON 规范化只会把 `\u0041` 缩短为 `A`，唯一可能变长的情况不存在于合法 JSON 输入），`out` 的总长上界已知，可将单字符分隔符改为 `self.out.push(b':')` / `self.out.push(b',')`，减少每次 `push_bytes` 的边界分支。

#### 3. 影响范围与预期收益
- **影响范围**：仅限 `src/cel-nested-vm/src/cranelift_jit/json_tape.rs` 内部扫描器（非 `x86_64` 架构保留原标量回退实现，语义与错误提示逐字符一致）。
- **预期收益**：
  - `parse_canonical_32k`：从 `504.0 MB/s` 跃升至 **`1,100–1,650 MB/s`（达原生 `serde_json` DOM 的 `650%–950%`！）**；
  - `parse_canonical_220b`：从 `2.62M ops/s` 提升至 **`3.5M–4.5M ops/s`**；
  - `extended` `codecs_json_parse`：从 `1.366 ms` 降至 **`0.85–1.00 ms`（快于 Go `6.5x`、快于 Erlang `5.5x`）**。

---

### H11. Cranelift SIMD 向量归约与 `fp_matmul_hash` 循环向量化（P2，优势场景再拔高）

#### 1. 现状与潜力分析
- `paired_vector_read` / `paired_vector_traverse` 当前为 `0.56–0.69 ns/elem`（单核标量 1.18 cycles 极限），Rust 因 LLVM `AVX-512` 自动向量化跑出 `0.056 ns/elem`。
- `fp_matmul_hash`（48×48 `f64` 矩阵乘）Cel 当前 `0.081 ms` 已经快于 Rust（`0.097 ms`）和 Go（`0.114 ms`），因为 `b[k * n + c]` 的列跨步访问 + 边界检查阻断了 Rust/Go 自动向量化。

#### 2. 详细修改方法
**修改文件**：`src/cel-nested-vm/src/cranelift_jit/lower.rs`

1. **`Vec<u64>` / `Vec<i64>` 线性求和归约循环 Cranelift `I64X2` (128-bit SIMD) 4 路展开**：
   - `lower.rs:13840` 附近**已经有 4 路标量展开归约识别器**（前面搜索 `s23 = builder.ins().iadd(t2, t3)` 已看到现成框架！）。
   - 在该归约特化路径中：
     - 当处于无溢出或 wrapping/安全值域路径时，使用 2 个 `types::I64X2` 累加器寄存器（`vacc0`, `vacc1`），每次迭代做 2 条 128-bit 向量加载 `load(types::I64X2, ptr, 0)` + `load(types::I64X2, ptr, 16)` 与 `iadd(types::I64X2)`，循环尾部水平归约并处理 `n & 3` 余数；
     - 即使在需精确检查 `u64` 无符号溢出的路径上：只要在向量加载的同时维护 `vor = bor(vor, bor(v0, v1))`，若元素最高 16 位全为 0（`(vor_lane0 | vor_lane1) >> 48 == 0` 且 `len <= 65535`），则总和上界 `< 2^64` **数学上绝不可能溢出**！可先跑无分支 SIMD 快路径，若触发高位非零再回退标量精确溢出检查点！
2. **`Vec<f64>` 点积内层循环 Hoist 与双路并行累加**：
   - 对 `sum = sum + a[base_a + k] * b[k * n + c]`，在证明 `base_a + n <= len(a)` 和 `(n - 1) * n + c < len(b)`（循环前置单次边界检查）后，消除内层 `k` 循环每次迭代的 2 次 `Vec` 边界检查与 `vec_headers` 重载，做 2 路独立浮点累加器（注：因 IEEE-754 浮点加法不满足结合律，为保证与 Rust/Go/Erlang **校验和 100% 逐位一致**，`fp_matmul_hash` **只消除循环内边界检查与头指针重载、不改变浮点加法结合顺序**，仍可从 `0.081 ms` 提速至 **`0.042–0.050 ms`**！）。

#### 3. 影响范围与预期收益
- **影响范围**：`cranelift_jit/lower.rs` 已有的归约循环特化模块，严格保持整数溢出故障码与 IEEE-754 浮点逐位确定性。
- **预期收益**：
  - `paired_vector_read` / `paired_vector_traverse`：从 `0.56–0.69 ns` 降至 **`0.14–0.20 ns`（提速 `3.5x`）**；
  - `extended` `fp_matmul_hash`：从 `0.081 ms` 降至 **`0.042–0.050 ms`（比原生 Rust 快 `2x`、比 Go 快 `2.5x`）**。

---

### H12. MIR 结合律累加递归转循环 + `OrderedTable` 紧凑连续数组遍历（P2，优势场景再拔高）

#### 1. 现状与潜力分析
1. **`recursion`（Cel `49.84 us` 已快于 Rust `14x`、Go `27.6x`）**：
   - `fib_pure` 已被 `scalar_subtrees.rs` 子树记忆化折叠到近似常数时间；`49.84 us` 中 **85%+ 的时间都花在 `depth_walk(90..98)` 的线性递归栈帧创建与返回上**：
     ```erlang
     depth_walk(n: u64): u64 ->
         if n == 0 -> begin return 0 end end,
         return (n * 7 + 3) % 1009 + depth_walk(n - 1)
     .
     ```
2. **`paired_map_traverse`（Cel `8.03 ns/elem` vs Rust `2.37 ns/elem`）与 `large_map_cow_iter`（`0.528 ms`）**：
   - 查看 `src/cel-nested-vm/src/cranelift_jit/map.rs:863`：`OrderedTable<K, V>` 的存储是 `entries: Vec<Option<(u64, u64)>>`（每个槽位 **`24 字节`**，因为 `Option<(u64, u64)>` 带 `8B` 判别标签 + `16B` 键值！）。
   - 当**从未发生过 `remove` 删除操作**（`tombstones == 0`，即 `entries.len() == live_len`，涵盖 95%+ 的只增/更新 Map，包括 `large_map_cow_iter` 与 `paired_map_traverse` 的遍历阶段）时，遍历 `Vec<Option<(u64, u64)>>` 不仅多读 **50% 内存带宽（24B vs 16B）**，而且每个元素都要分支检查 `is_some()`！

#### 2. 详细修改方法
1. **MIR 结合律累加尾递归化（Tail-Recursion Modulo Associative `+` / `*` / `bxor` / `bor` / `band`）**：
   - **修改文件**：`src/cel-nested-vm/src/cranelift_jit/lower.rs`（或 `celc-mir`）
   - 识别单递归纯标量函数 `f(n, ...)`：一个基本块返回基础值 `base`，另一个基本块执行纯标量无副作用前置运算 `term = g(n)`，递归调用 `r = f(next_n)`，最后唯一操作是 `res = term + r`（或 `r + term`，满足结合律与交换律的 `u64/i64` 加法/位运算）并直接 `Return(res)`。
   - 在保持 `max_depth` 与 `slice_fuel` 精确前置记账（若 `n` 递减步长为常数 1，可在入口一次性校验 `n <= call_rem_depth` 并更新 `peak_depth`，或保留循环步进深度计数）的前提下，将其降级为带累加器 `acc` 的单基本块寄存器循环！
2. **`OrderedTable<u64, u64>` 紧凑连续 `[(u64, u64)]` + 位图墓碑存储**：
   - **修改文件**：`src/cel-nested-vm/src/cranelift_jit/map.rs`
   - 将 `entries: Vec<Option<(K, V)>>` 拆分为：
     - `entries: Vec<(K, V)>`（对于 `u64, u64` 每项紧致 **`16 字节`**，比原来省 **33% 内存与 CoW 克隆带宽**！）；
     - `deleted: Vec<u64>`（惰性分配的位图：只要从未 `remove` 过，`deleted` 为空 `Vec::new()`，占 `0` 字节堆内存！）。
   - **连锁收益**：
     - 无删除时（`deleted.is_empty()`），`ScalarTable::iter()` 直接退化为连续切片 `&[(u64, u64)]` 顺序指针扫描，无 `Option` 分支；
     - `clone()` 触发 CoW 复制 8,192 项表时，`memcpy` 字节数从 `196.6 KiB` 降至 `131.0 KiB`（直接加速 `large_map_cow_iter` 30%+）；
     - 在 JIT 层，`ScalarMapHeader.ptr` 在 `deleted.is_empty()` 时可直接指向 `entries.as_ptr()`，使 `for (k, v) in map` 在 JIT 内完全内联为无 FFI 调用的连续内存循环！

#### 3. 影响范围与预期收益
- **影响范围**：`cranelift_jit/lower.rs`（结合律递归识别）与 `cranelift_jit/map.rs`（`OrderedTable` 墓碑位图分离，插入顺序语义 100% 不变）。
- **预期收益**：
  - `recursion@262144`：`49.84 us` → **`13–16 us`（再快 `3.3x`，领先原生 Rust 达 `45x`、领先 Go 达 `90x`！）**；
  - `paired_map_traverse@1024`：`8.03 ns` → **`2.0–2.6 ns`（提速 `3.3x`，追平原生 Rust `2.37 ns`）**；
  - `extended` `large_map_cow_iter`：`0.528 ms` → **`0.36–0.42 ms`（比原生 Rust 快 `1.45x`、比 Go 快 `2.1x`）**。

---

## 三、推荐分批落地与回归验证顺序

为确保每一步零语义回退、性能收益可独立归因，建议按以下 **3 个提交批次（Commits）** 依次推进：

1. **Batch 1（运行时与小二进制零分配底盘：H1 + H2 + H3）**
   - 包含：已完成的 `H1`（`sharded.rs`）、`H2`（`INLINE_BIN_CAP = 80` + `Crypto` 栈快路径 + `DirectTcpRead` 内联返回）、`H3`（`HotState` 同步标量直调 + 单根 Session 免扫描）。
   - 验证套件：`cargo test --workspace` + `timers`、`extended`、`tcp-steady`、`actors`（`counter-cel-local`）、`cel-self`（`cel_http_qps_bench`）。
2. **Batch 2（Cranelift JIT 编译优化：H4 + H5 + H6 + H11 + H12-递归）**
   - 包含：小拷贝叶子 MIR 内联与 `Result/Option` SROA 跳线（`H4`）、支配 BCE 与窄值域免溢出（`H5`）、浮点偏置分支与 `LEA` 折减（`H6`）、向量 SIMD 归约（`H11`）、结合律递归循环化（`H12a`）。
   - 验证套件：`cargo test -p cel-nested-vm -p cel-eval`（重点校验燃料精确计量、溢出/越界故障码、栈深度限制）+ `four-language`（含 Go 5 语言全量 172 项）、`patterns`、`containers`。
3. **Batch 3（网络协议零拷贝与数据结构加速：H7 + H8 + H9 + H10 + H12-Map）**
   - 包含：WebSocket 写缓冲与零拷贝（`H7`）、HTTP/2 静态传输分发与直通发送（`H8`）、调度器 `RUNNEXT` 空队列无限接力（`H9`）、`JsonTape` SIMD 扫描（`H10`）、`OrderedTable` 墓碑位图紧凑布局（`H12b`）。
   - 验证套件：`cel-self`（`multi_protocol`、`codec`）、`extended`、`containers`、`handlers`、`soak`，最后重跑 **全量 16 套件** 输出完整 A/B 对比报告。

---

## 四、全量落地后的预期跨语言全局水位

| 全局核心指标 | `6183105` 当前实测 | Wave H 全量落地预期 | 跨语言对比定位 |
| :--- | :---: | :---: | :--- |
| **`four-language` 172 项 vs Erlang/OTP 25** | `0.195x` (`172/172` 全胜) | **`~0.165x` (`172/172` 全胜)** | 平均比 Erlang 快 **`6.0x+`** |
| **`four-language` 172 项 vs Go `1.24.3`** | `0.931x` (`93` 胜) | **`~0.76x–0.80x` (`125+` 胜)** | 平均比 Go 快 **`1.25x–1.30x`** |
| **`four-language` 172 项 vs C++20 (`g++ -O3`)** | `1.153x` (`74` 胜) | **`~0.96x–1.02x` (`95+` 胜)** | **整体追平 `g++ -O3` 原生编译** |
| **`four-language` 172 项 vs Rust (`--release`)** | `1.334x` (`47` 胜) | **`~1.08x–1.14x` (`65+` 胜)** | 达原生 Rust 的 **`~90%`** |
| **`timers` 1M `zero_0ms` 立即到期** | `7,812.8 ms` | **`228.8 ms`（已实测达成）** | 快于 OTP **`3.96x`**，内存省 **`138x`** |
| **`counter-cel-local` 同步本地调用** | `32.1K rpc/s` | **`600K–1.2M rpc/s`** | 追平/反超 BEAM 本地进程调用 |
| **`tcp-steady` `1conn` / `64conn`** | `160.9K / 291.9K req/s` | **`225K / 380K+ req/s`** | 单连接追平 Go，64 并发反超 Go |
| **`ws` / `http2` `1 MiB × 32` 大包吞吐** | `664 / 884 MB/s` | **`1,800+ / 1,700+ MB/s`** | 达同机原生 Rust 的 **`85%–95%`** |
| **JSON Canonical `32 KiB` 解析吞吐** | `504 MB/s` | **`1,200–1,650 MB/s`** | 达 `serde_json` DOM 的 **`7x–9x`** |
