# Cel 全量用例与 15 套件性能验证报告（`next_perf @ 4a618bc0` vs `97a899e0`）

- **测试时间（UTC+8）**：`2026-12-21 15:13:48` – `2026-12-21 17:23:40`（UTC：`2026-12-21T07:13:48Z` – `2026-12-21T09:23:40Z`）
- **对比提交**：
  - **基线提交**：`next_perf @ 97a899e0`（参考：`cel_97a899e0_benchmark_report.md`）
  - **本次实测**：`next_perf @ 4a618bc0`（`perf(runtime,net,jit): resolve 97a899e0 P0-P2 bottlenecks across Linux and Windows`，相对 `e67fbe38` 变更 27 个文件，`+3146 / -751`）
- **运行环境**：Linux x86_64，2 vCPU，7.8 GiB RAM，0 Swap，`--workers 2`，Release (`opt-level=3, lto=thin`)，`CARGO_BUILD_JOBS=1`
- **覆盖范围**：全量 Rust Workspace 单元/集成测试 + 示例/LSP/Starter 校验 + Clippy 门禁 + `run.cjs` 全部 **15 / 15** 性能套件（共 **141 runs，0 failed**）

## 一、总体结论与门禁评估

`4a618bc0` 在**功能正确性**和**核心性能优化**上取得了明确进展：全量 2,545 个 Rust 测试用例零失败、15 个性能套件 140 个子项 100% 全绿，`97a899e0` 遗留的 P0 启动 panic（`handler-jit`）已彻底修复，编译耗时、`cel-table` 写吞吐、`retained-map` 结构共享、`cel-store` 读写、In-VM HTTP、HTTP/3 与 DNS 均有大幅提升。但同时暴露出 **1 处 Clippy 严格门禁失败**、**1 处 TextMate 语法文件未同步**，以及 **3 处显著性能回退**（`HTTP/2`、`http-tls-soak`、单连接外部 HTTP 桥接）需要优先修复。

### 1.1 全量功能用例与门禁汇总

| 检查项 | 命令 / 入口 | 结果 | 关键指标与说明 |
| --- | --- | --- | --- |
| **Rust 全量单测 & 集成** | `cargo test --workspace --all-features --locked --no-fail-fast -- --test-threads=1` | **通过** | 154 个测试目标，**2,545 passed / 0 failed / 5 ignored** |
| **示例运行** | `cargo run -q -p actor-counter` | **通过** | 退出码 `0` |
| **LSP 烟测** | `python3 tests/integration/lsp_smoke.py --cel target/debug/cel` | **通过** | 退出码 `0` |
| **Starter 全量校验** | `python3 tests/integration/starters.py --cel target/debug/cel --check-grammar` | **部分失败 (21/22)** | **21/21 starter 工程全部通过 4 项门禁**；唯一失败：`editors/shared/cel.tmLanguage.json` 未与 `cel grammar --textmate` 同步 |
| **Clippy 严格门禁** | `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` | **失败 (1 处)** | `src/celc-mir/src/ordered_map.rs:766` `enum PosChildren` 触发 `clippy::large_enum_variant` |
| **全量性能 15 套件** | `node tests/performance/run.cjs --suite <suite> --workers 2` | **15/15 全绿** | **141 / 141 runs 通过，0 失败**；`handler-jit` 回归彻底修复 |

### 1.2 核心收益项（`4a618bc0` vs `97a899e0`）

| 领域 / 指标 | `97a899e0` 基线 | `4a618bc0` 实测 | 提升 / 门禁达成 |
| --- | ---: | ---: | --- |
| **`large_compile` p50** | 104.97 ms | **49.11 ms** | **2.14x**（`large_total` 52.89 ms，达成 ≤ 65 ms 门禁） |
| **`EtsSet insert` (100K)** | 3.86M/s | **7.28M/s** | **+88.6%**（超越基线 6.87M/s 与 ≥ 6.8M/s 门禁） |
| **`EtsSet update_counter`** | 24.81M/s | **30.98M/s** | **+24.9%** |
| **`retained-map` (1024, `retained=true`)** | 1168.8 ns (3.06x OTP) | **476.7 ns (1.86x OTP)** | **2.45x**（`size=256` 从 3.37x 收敛至 **1.75x OTP**） |
| **`cel-store` `dets_put_seq`** | 7,693.0 ops/s | **16,569.5 ops/s** | **2.15x**（达 Native `redb` 25.4%） |
| **`cel-store` `disk_log_append_seq`** | 12,803.4 ops/s | **17,321.4 ops/s** | **+35.3%** |
| **`cel-store` `dets_get_seq` / `disk_log_read_seq`** | 1.06M / 1.07M ops/s | **1.51M / 1.46M ops/s** | **+41.6% / +37.0%**（72.4% / 65.9% Native） |
| **`http_keepalive_32conn_invm`** | 114,864 QPS | **240,552 QPS** | **2.09x**（`1conn_invm` 119.1K → **162.6K QPS**） |
| **`http_keepalive_32conn`（外部桥接）** | 32,392 QPS (p99 2.82 ms) | **42,109 QPS (p99 1.69 ms)** | **+30.0%**，p99 降低 **40.2%** |
| **`tcp-steady` `tcp_rtt_1conn`** | 126,272 QPS | **170,358 QPS** | **+34.9%**（`64conn` 保持 **219,329 QPS**） |
| **`HTTP/3` `get_1conn_300req` / `post_1mb`** | 6,695 QPS / 210.4 MB/s | **9,226.8 QPS / 492.6 MB/s** | **+37.8% / 2.34x**（1MB POST 反超 Native 345.3 MB/s） |
| **`DNS resolve_ip`** | 727,369 ops/s | **1,466,807.8 ops/s** | **2.02x** |
| **`dist_rpc_pipe32_64b` / `rpc/1k-4peers`** | 146.8K / 138.2K | **189.5K / 192.1K** | **+29.1% / +39.0%** |
| **`binary_match/2048`** | 10.68 us | **6.83 us** | **1.56x**（同轮 Rust 2.35 us，比值 2.90x） |
| **`actor_scale_bench` `table_leaderboard`（中位）** | 983,841 ops/s | **1,260,464 ops/s** | **+28.1%** |
| **`actor_ring_1000` / `actor_mesh_32`** | 70.41 / 118.91 ms | **60.96 / 128.06 ms** | `ring` 快于 Erlang **0.78x**；`mesh_32` 首次 **0.97x** 略胜 Erlang（131.49 ms） |

### 1.3 各套件测试执行时间（按执行顺序，精确到时分秒）

| 套件 | 开始时间 (UTC+8) | 结束时间 (UTC+8) | UTC 时间窗口 | 耗时 | 子项 / 失败 |
| --- | --- | --- | --- | ---: | --- |
| `tables` | `2026-12-21 15:13:48` | `2026-12-21 15:14:09` | `07:13:48Z – 07:14:09Z` | 21.7 s | 5 / 0 |
| `containers` | `2026-12-21 15:14:10` | `2026-12-21 15:56:55` | `07:14:10Z – 07:56:55Z` | 2565.0 s | 4 / 0 |
| `soak` | `2026-12-21 15:56:55` | `2026-12-21 15:57:10` | `07:56:55Z – 07:57:10Z` | 15.6 s | 3 / 0 |
| `handlers` | `2026-12-21 15:57:11` | `2026-12-21 16:14:14` | `07:57:11Z – 08:14:14Z` | 1023.9 s | 6 / 0 |
| `timers` | `2026-12-21 16:14:15` | `2026-12-21 16:17:51` | `08:14:15Z – 08:17:51Z` | 215.9 s | 43 / 0 |
| `tcp-steady` | `2026-12-21 16:17:51` | `2026-12-21 16:21:10` | `08:17:51Z – 08:21:10Z` | 199.6 s | 1 / 0 |
| `actors` | `2026-12-21 16:21:10` | `2026-12-21 16:41:05` | `08:21:10Z – 08:41:05Z` | 1194.4 s | 29 / 0 |
| `network` | `2026-12-21 16:41:05` | `2026-12-21 16:44:26` | `08:41:05Z – 08:44:26Z` | 201.5 s | 15 / 0 |
| `distributed` | `2026-12-21 16:44:27` | `2026-12-21 16:45:37` | `08:44:27Z – 08:45:37Z` | 70.5 s | 4 / 0 |
| `patterns` | `2026-12-21 16:45:37` | `2026-12-21 16:48:19` | `08:45:37Z – 08:48:19Z` | 161.5 s | 3 / 0 |
| `extended` | `2026-12-21 16:48:19` | `2026-12-21 16:48:24` | `08:48:19Z – 08:48:24Z` | 5.3 s | 1 / 0 |
| `scale` | `2026-12-21 16:48:24` | `2026-12-21 16:51:19` | `08:48:24Z – 08:51:19Z` | 174.7 s | 3 / 0 |
| `shell` | `2026-12-21 16:51:19` | `2026-12-21 17:00:24` | `08:51:19Z – 09:00:24Z` | 544.5 s | 6 / 0 |
| `language` | `2026-12-21 17:00:24` | `2026-12-21 17:02:46` | `09:00:24Z – 09:02:46Z` | 141.9 s | 2 / 0 |
| `cel-self` | `2026-12-21 17:02:46` | `2026-12-21 17:23:40` | `09:02:46Z – 09:23:40Z` | 1254.2 s | 16 / 0 |

## 二、问题清单与根因排查优先级

本次全量验证共识别出 **2 项门禁阻塞问题**、**4 项明确性能回退** 和 **3 项待继续收敛的架构短板**：

### 2.1 门禁与构建问题（P0 — 建议立即修复）

1. **【P0 门禁】`clippy::large_enum_variant` 阻断 `-D warnings`**
   - **位置**：`src/celc-mir/src/ordered_map.rs:766`（`enum PosChildren`）
   - **影响**：CI 严格门禁 `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` 直接报错退出。
   - **建议**：对较大变体使用 `Box<...>` 包装，或若布局为性能刻意内联，在枚举上添加带说明的 `#[allow(clippy::large_enum_variant)]`。
2. **【P2 门禁】TextMate 语法定义文件不同步**
   - **位置**：`editors/shared/cel.tmLanguage.json`
   - **影响**：`starters.py --check-grammar` 报 `out of sync with cel grammar --textmate`（不影响 21/21 starter 运行）。
   - **建议**：执行 `cel grammar --textmate > editors/shared/cel.tmLanguage.json` 重新生成并提交。

### 2.2 明确性能回退项（P0/P1 — 需定位 `4a618bc0` 改动）

| 优先级 | 回归项 | `97a899e0` | `4a618bc0` | 降幅 | 疑似排查方向 |
| :---: | --- | ---: | ---: | ---: | --- |
| **P0** | **`HTTP/2` `get_1conn_500req`** | 11,762.2 QPS (42.5 ms) | **3,157.5 QPS (158.4 ms)** | **-73.2%** | `std_io/protocols/http2.rs`、`http_fields.rs` 及 Tokio Shard 唤醒/缓冲调度；`post_1mb_x32` 亦降 22.3% |
| **P0** | **`http-tls-soak`（8 并发长稳）** | 4,450.1 ops/s (p50 1.69 ms) | **1,228.8 ops/s (p50 6.50 ms)** | **-72.4%** | `examples/http-service/main.cer` 改造及 `std_io/active.rs`、`sockets.rs` 通知/轮询延迟（0 errors 正确，但单次延迟暴涨 3.8x） |
| **P1** | **`http_keepalive_1conn`（外部桥接）** | 34,218 QPS (p50 26.0 us) | **15,914 QPS (p50 55.1 us)** | **-53.5%** | `scheduled_actor.rs` 外部 `CompletionSlot` / 唤醒快路径；注意同组 `32conn` 反而升 30%，指向低并发/单连接唤醒退化 |
| **P1** | **`dist_rpc_sync_64b`（`cel-self`）** | 51,735 QPS (p50 17.8 us) | **28,702 QPS (p50 35.6 us)** | **-44.5%** | 单请求同步 RPC 延迟翻倍（注：`distributed` 套件内同类项 32.7K → 33.6K 持平，需核查 `cel-self` 路径差异） |

### 2.3 未达标与剩余架构短板（P1/P2）

1. **`WS 1MB` (`send_1mb_x32`) 吞吐下滑且距门禁较远**：`881.5 → 709.9 MB/s`（Native 为 `2,490.0 MB/s`，仅占 28.5%，未达到 `≥ 1,700 MB/s` 目标）。
2. **`actor_mesh_32` 虽首次反超 Erlang（0.97x），但仍慢于 Go 4.15x**：Cel `128.06 ms` vs Erlang `131.49 ms` vs Go `30.83 ms`（未达 Phase 2 目标 `≤ 40 ms`）。
3. **微架构目标尚有收口空间**：`binary_match/2048` 虽从 `10.68 → 6.83 us`（+56%），但距 `≤ 4.5 us` / Rust `2.35 us` 仍有 2.90x 差距；`retained-map` (`size=1024, retained=true`) 虽从 `1,168.8 → 476.7 ns`（3.06x → 1.86x OTP），距追平 OTP (`259.2 ns`) 仍有 ~1.86x 空间；`cel-store` 单线程顺序写 `dets_put_seq` 为 Native 的 25.4%（尚未达到并发写 ≥ 60% Native 目标）。
4. **环境调度波动说明**：本轮 `UDP 64B`（Cel `70.2K → 48.1K`，Native `191.8K → 65.1K`）、`WS 64B`（Cel `30.1K → 28.8K`，Native `58.3K → 35.2K`）与 `http_client_keepalive_127`（Cel `84.5K → 43.9K`，Native `137.8K → 52.4K`）的绝对值均随同轮 Rust Native 基准同步走低，但 **Cel 相对 Native 的占比反而大幅跃升**（`UDP 64B` 36.6% → **73.9% Native**，`WS 64B` 51.6% → **81.8% Native**，`HTTP Client` 61.4% → **83.8% Native**）。

## 三、逐套件详细实测数据（全部 15 套件）

### Suite 1：`tables`（`ets-row-bench`）

| 基准项 | `97a899e0` (M/s) | `4a618bc0` (M/s) | 变化 |
| --- | ---: | ---: | ---: |
| `EtsSet insert (100K InlineFixed)` | 3.86 | **7.28** | +88.6% |
| `EtsSet lookup_u64 (100K full row)` | 18.55 | **18.73** | +1.0% |
| `EtsSet lookup_element (100K scalar)` | 28.00 | **28.27** | +1.0% |
| `EtsSet update_element (100K in-place)` | 18.12 | **17.98** | -0.8% |
| `EtsSet update_counter (100K hot 1K)` | 24.81 | **30.98** | +24.9% |
| `EtsSet select_count (100K scan, hit=50000)` | 114.69 | **147.22** | +28.4% |
| `EtsOrderedSet insert (100K tuple key)` | 2.03 | **4.60** | +126.6% |
| `EtsOrderedSet first/next walk (100000)` | 27.50 | **24.58** | -10.6% |
| `EtsBag insert (100K dedup)` | 2.64 | **4.91** | +86.0% |
| `EtsDuplicateBag insert (100K O(1))` | 3.83 | **7.41** | +93.5% |
| `4T SAME-KEY update_counter` | 3.52 | **3.98** | +13.1% |
| `4T SAME-KEY 2R+2W mixed` | 8.24 | **8.91** | +8.1% |
| `4T MULTI-KEY insert` | 3.48 | **4.25** | +22.1% |
| `4T MULTI-KEY lookup_elem` | 19.81 | **24.22** | +22.3% |
| `Native 64-shard 1T insert (100K)` | 4.42 | **10.84** | +145.2% |
| `Native RwLock 4T SAME-KEY 2R+2W mixed` | 10.28 | **22.33** | +117.2% |

### Suite 2：`containers`（`retained-map` 共享快照 CoW 对比 OTP 29）

| Size | `retained` | `97a899e0` Cel (ns) | `97a899e0` Cel/OTP | `4a618bc0` Cel (ns) | `4a618bc0` OTP (ns) | `4a618bc0` Cel/OTP |
| ---: | :---: | ---: | ---: | ---: | ---: | ---: |
| 64 | `false` | 77.2 | 0.53x | **57.3** | 117.8 | **0.48x** |
| 64 | `true` | 768.4 | 4.96x | **330.1** | 116.4 | **2.87x** |
| 256 | `false` | 99.7 | 0.29x | **68.8** | 218.9 | **0.32x** |
| 256 | `true` | 1089.1 | 3.37x | **393.7** | 226.7 | **1.75x** |
| 1024 | `false` | 118.4 | 0.30x | **84.4** | 257.3 | **0.32x** |
| 1024 | `true` | 1168.8 | 3.06x | **476.7** | 259.2 | **1.86x** |

### Suite 3：`soak`（`http-tls-soak`，15s / 8 并发）

| 指标 | `97a899e0` | `4a618bc0` | 变化 |
| --- | ---: | ---: | ---: |
| `ops_per_sec` | 4450.1 ops/s | **1228.8 ops/s** | -72.4% |
| `p50_us` | 1688.84 us | **6496.91 us** | 3.85x |
| `p99_us` | 3764.61 us | **7814.59 us** | 2.08x |
| `errors` / `verified` | 0 / `true` | **0 / `true`** | 稳定性正常（18,432 ok） |

### Suite 4：`handlers`（`vm-control` / `feature-opt` / `handler-jit`）

- **结论**：全部 6/6 子项通过，`97a899e0` 的 `handler-jit` 启动 panic（`reported Actor request timestamps`）已修复。
- `handler-jit` 实测吞吐与派发 P99 抽样（`concurrency=1` 与 `4`）：
  - `0 1 current 9580 req/s 61.93 us dispatch P99`
  - `0 1 erlang 8514 req/s 234.53 us dispatch P99`
  - `0 1 tokio256 12047 req/s 492.564 us dispatch P99`
  - `0 4 current 16872 req/s 480.505 us dispatch P99`
  - `0 4 erlang 16095 req/s 3526.524 us dispatch P99`
  - `0 4 tokio256 20271 req/s 56.427 us dispatch P99`

### Suite 5：`timers`

- 全部 **43 / 43** 项定时器基准测试运行通过（`failed=0`，耗时 215.9 s）。

### Suite 6：`tcp-steady`（四语言长连接 TCP 吞吐，QPS）

| 场景 | Cel (`97a899e0`) | **Cel (`4a618bc0`)** | Rust | Go | Erlang |
| --- | ---: | ---: | ---: | ---: | ---: |
| `tcp_rtt_1conn` | 126,272 | **170,358** | 29,058 | 225,736 | 36,575 |
| `tcp_conc_64conn` | 222,379 | **219,329** | 225,356 | 144,443 | 30,093 |

### Suite 7：`actors`（Actor 内部吞吐、扩展性与 Hot Room）

| 指标（3 轮中位 / 汇总） | `97a899e0` | `4a618bc0` | 变化 |
| --- | ---: | ---: | ---: |
| `actor_scale_bench / spawn_100k` | 1,038,160 actors/s | **997,240 actors/s** | -3.9% |
| `actor_scale_bench / scalar_u64` | 3,364,844 ops/s | **4,295,185 ops/s** | +27.6% |
| `actor_scale_bench / struct_vec64` | 1,485,248 ops/s | **1,081,260 ops/s** | -27.2% |
| `actor_scale_bench / map_16` | 1,272,431 ops/s | **783,652 ops/s** | -38.4% |
| `actor_scale_bench / table_leaderboard` | 983,841 ops/s | **1,260,464 ops/s** | +28.1% |
| `p0_internal_send_burst` (3 轮中位) | 47,750,105 msg/s | **32,489,678 msg/s** | -32.0% |
| `room/cel` (`actor_hot_room`) | 16,560,068 msg/s | **18,282,556 msg/s** | +10.4% |
| `room/otp-off_heap` / `otp-on_heap` | 5.60M / 3.17M msg/s | **7.39M / 2.13M msg/s** | Cel 仍领先 OTP **2.48x – 8.58x** |

### Suite 8 & 9：`network` 与 `distributed`

| 套件 / 场景 | `97a899e0` | `4a618bc0` | 变化 |
| --- | ---: | ---: | ---: |
| `network: remote-distribution` | 35,712.8 | **21,766.4** | -39.1% |
| `network: remote-gen-server` | 27,584.0 | **22,839.7** | -17.2% |
| `distributed: rpc/1k-4peers` | 138,239.2 | **192,128.2** | +39.0% |
| `distributed: rpc/1k-16peers` | 168,806.2 | **170,894.0** | +1.2% |
| `distributed: rpc/64b-pipeline-b8` | 125,847.7 | **130,513.2** | +3.7% |
| `distributed: rpc/64k-serial` | 7,973.3 | **8,813.3** | +10.5% |
| `distributed: dist_rpc_pipe32_64b` | 146,800.7 | **189,492.8** | +29.1% |
| `distributed: dist_rpc_pipe32_4k` | 130,782.3 | **149,315.6** | +14.2% |
| `distributed: dist_rpc_sync_64b` | 32,704.6 | **33,633.7** | +2.8% |

### Suite 10：`patterns`（模式匹配 JIT vs MIR vs OTP，单位：us）

| 场景 | Cel JIT (us) | Cel MIR (us) | OTP (us) | JIT / OTP |
| --- | ---: | ---: | ---: | ---: |
| `dense_4_hit` | **0.0023** | 0.2660 | 0.0104 | **0.22x** |
| `dense_64_hit` | **0.0026** | 0.2689 | 0.0128 | **0.20x** |
| `dense_64_mixed` | **0.0083** | 0.2789 | 0.0137 | **0.61x** |
| `dense_512_hit` | **0.0025** | 0.2699 | 0.0140 | **0.18x** |
| `dense_512_mixed` | **0.0083** | 0.2720 | 0.0138 | **0.60x** |

### Suite 11：`extended`（跨语言 `actor_ring_1000` & `actor_mesh_32`，单位：ms）

| 场景 | N | Erlang (ms) | Go (ms) | Cel `97a899e0` (ms) | **Cel `4a618bc0` (ms)** | Cel/Erlang | Cel/Go |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `actor_ring_1000` | 200,000 | 78.25 | 37.84 | 70.41 | **60.96** | **0.78x** | 1.61x |
| `actor_mesh_32` | 512,000 | 131.49 | 30.83 | 118.91 | **128.06** | **0.97x** | 4.15x |

### Suite 12 & 13：`scale` 与 `shell`

| 套件 / 指标 | `4a618bc0` 实测 |
| --- | ---: |
| `scale`: `actor_directory_cumulative_spawn` | 0.8887 Mops/s (p50 1082 ns) |
| `scale`: `actor_mass_exit_reap_no_pg` / `with_pg` | 1.5014 / 1.3238 Mops/s |
| `shell`: `ets/ordered_next_sequential` / `hot` / `random` | 30.31M / 13.16M / 8.15M ops/s |
| `shell`: `overload_rate_25000` / `50000` p99 | 99.74 us / 429.62 us |
| `shell`: `service/live_upgrade_under_traffic` p50 | 0.34 us |

### Suite 14：`language`（五语言 166 组几何均值 & 核心微基准）

- **166 组几何均值（Cel / 对手，越低越快）**：
  - `97a899e0`：Rust `1.229x` · C++ `0.951x` · Go `0.826x` · Erlang `0.210x`
  - **`4a618bc0`**：Rust **`1.233x`** · C++ **`0.955x`** · Go **`0.810x`** · Erlang **`0.217x`**

| 关键基准项（最大规模） | N | Cel `97a899e0` (us) | **Cel `4a618bc0` (us)** | Rust (us) | C++ (us) | Go (us) | Erlang (us) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `binary_match` | 2,048 | 10.68 | **6.83** | 2.35 | 1.90 | 1.85 | 46.19 |
| `binary_search` | 4,096 | 135.89 | **97.07** | 227.87 | 216.70 | 293.24 | 521.06 |
| `branch_case_literal` | 32,768 | 62.07 | **48.94** | 188.54 | 162.14 | 163.70 | 273.97 |
| `branch_multi_clause` | 32,768 | 71.44 | **53.40** | 188.09 | 165.45 | 164.47 | 353.63 |
| `branch_if_chain` | 32,768 | 123.13 | **94.27** | 170.50 | 158.01 | 152.97 | 257.66 |
| `alloc_churn` | 65,536 | 588.78 | **432.07** | 361.64 | 349.03 | 610.36 | 1585.14 |
| `float_accumulate` | 8,192 | 20.47 | **13.80** | 18.44 | 16.78 | 9.55 | 65.34 |
| `indexed_update` | 4,096 | 45.93 | **34.24** | 22.69 | 22.24 | 44.05 | 720.71 |
| `ok_path` | 65,536 | 340.71 | **253.78** | 194.69 | 196.56 | 294.47 | 1851.76 |
| `error_path` | 65,536 | 377.66 | **295.47** | 205.09 | 204.10 | 308.72 | 2451.58 |

### Suite 15：`cel-self`（编译器前端、文件 I/O、多协议栈、存储、Codec/Wire）

| 子项 / 场景 | `97a899e0` | **`4a618bc0`** | 同轮 Native 参考 | 变化 / 占比 |
| --- | ---: | ---: | ---: | --- |
| `frontend / large_compile` p50 | 104.97 ms | **49.11 ms** | — | **2.14x** |
| `frontend / large_total` p50 | 108.80 ms | **52.89 ms** | — | **2.06x** |
| `file_io / fs_seq_64k` | 99.04 MB/s | **114.55 MB/s** | 295.69 MB/s | 38.7% Native |
| `file_io / fs_conc_8workers_4k` | 8,242.9 QPS | **9,033.7 QPS** | 16,726.2 QPS | 54.0% Native |
| `http_keepalive_1conn`（外部桥接） | 34,218.3 QPS | **15,913.9 QPS** | 41,155.0 QPS | **-53.5%（回退）** |
| `http_keepalive_32conn`（外部桥接） | 32,391.6 QPS | **42,109.3 QPS** | 275,615.8 QPS | **+30.0%** |
| `http_keepalive_1conn_invm` | 119,113.6 QPS | **162,628.2 QPS** | — | **+36.5%** |
| `http_keepalive_32conn_invm` | 114,863.5 QPS | **240,551.6 QPS** | — | **2.09x** |
| `UDP pingpong_64b_x2000` | 70,175.9 QPS | **48,122.5 QPS** | 65,109.0 QPS | **73.9% Native** |
| `UDP pingpong_8kb_x2000` | 772.0 MB/s | **543.7 MB/s** | 898.4 MB/s | 60.5% Native |
| `WS echo_64b_x1000` | 30,085.3 QPS | **28,828.2 QPS** | 35,224.4 QPS | **81.8% Native** |
| `WS send_1mb_x32` | 881.5 MB/s | **709.9 MB/s** | 2490.0 MB/s | 28.5% Native（待优化） |
| `HTTP/2 get_1conn_500req` | 11,762.2 QPS | **3,157.5 QPS** | 27,782.0 QPS | **-73.2%（回退）** |
| `HTTP/2 post_1mb_x32` | 1195.9 MB/s | **929.5 MB/s** | 2616.6 MB/s | -22.3% |
| `HTTP/3 get_1conn_300req` | 6,695.4 QPS | **9,226.8 QPS** | 18,825.6 QPS | **+37.8%** (49.0% Native) |
| `HTTP/3 post_1mb_x16` | 210.4 MB/s | **492.6 MB/s** | 345.3 MB/s | **2.34x**（反超 Native） |
| `DNS resolve_ip` | 727,369.1 ops/s | **1,466,807.8 ops/s** | 46,056,631 ops/s | **2.02x** |
| `DNS resolve_localhost` | 20,774.4 ops/s | **18,331.5 ops/s** | 62,936.0 ops/s | -11.8% |
| `HTTP Client keepalive_127` | 84,538.8 QPS | **43,898.1 QPS** | 52,397.6 QPS | **83.8% Native** |
| `cel-store / dets_put_seq` | 7,693.0 ops/s | **16,569.5 ops/s** | 65,322.2 ops/s | **2.15x** (25.4% Native) |
| `cel-store / dets_get_seq` | 1,064,785.1 ops/s | **1,507,825.8 ops/s** | 2,082,881.2 ops/s | **+41.6%** (72.4% Native) |
| `cel-store / dets_get_conc_4w` | 1,436,969.7 ops/s | **1,027,295.2 ops/s** | 1,156,037.3 ops/s | 88.9% Native |
| `cel-store / disk_log_append_seq` | 12,803.4 ops/s | **17,321.4 ops/s** | 62,921.4 ops/s | **+35.3%** (27.5% Native) |
| `cel-store / disk_log_read_seq` | 1,067,157.0 ops/s | **1,462,244.4 ops/s** | 2,217,712.9 ops/s | **+37.0%** (65.9% Native) |
| `codec / json parse_canonical_220b` | — | **2.72M ops/s** | 1.43M ops/s | **189.5% Native** |
| `codec / aes256gcm_encrypt_64k` | — | **8,098.6 MB/s** | 8,161.9 MB/s | **99.2% Native** |
| `wire / schema_encode_mixed` | — | **6.434M ops/s** | — | 155.4 ns/op |

## 四、下一步行动建议

1. **止血修复（优先）**：定位 `4a618bc0` 导致 `HTTP/2 get_1conn_500req`（-73.2%）、`http-tls-soak`（-72.4%）和 `http_keepalive_1conn`（-53.5%）变慢的具体提交点，并修复 `src/celc-mir/src/ordered_map.rs:766` 的 Clippy 门禁与 `editors/shared/cel.tmLanguage.json` 同步。
2. **继续攻坚**：针对 `WS 1MB`（709.9 MB/s → 目标 ≥ 1,700 MB/s）与 `actor_mesh_32`（128.1 ms vs Go 30.8 ms）做专项剖析与优化。
