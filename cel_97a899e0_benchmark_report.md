# Cel 全量 15 套件性能测试报告（`next_perf @ 97a899e0` vs `batch2 @ 26211936`）

* **测试时间（UTC+8）**：`2026-12-20 22:46:48` – `2026-12-21 01:21:11`（UTC：`2026-12-20T14:46:48Z` – `2026-12-20T17:21:11Z`）

* **对比提交**：

  * **基线（`batch2`）**：`next_perf @ 26211936`（数据来源：`cel_batch2_benchmark_report.md`）

  * **本次实测**：`next_perf @ 97a899e0`（`perf(vm,table,mir): fix P0 concurrency/arena bugs and add JIT inline I/O, SendU64 batching, and branchless optimizations`）

* **运行环境**：Linux x86_64，2 vCPU，7.8 GiB RAM，`--workers 2`，Release (`opt-level=3, lto=thin`)

* **测试覆盖**：`run.cjs` 全部 **15 / 15** 个性能套件（`language`、`actors`、`network`、`distributed`、`containers`、`tables`、`timers`、`handlers`、`shell`、`patterns`、`extended`、`scale`、`tcp-steady`、`cel-self`、`soak`）

## 一、核心结论与关键变化总览

`97a899e0` 在 **持久化存储（`cel-store`）、多协议栈（UDP/WS/HTTP2/DNS/HTTP Client）、Actor 内部消息突发（`SendU64` 批处理）、HTTP/TLS 长稳（`soak`）以及长连接 TCP 吞吐** 上取得了数量级或倍增级提升，同时在 `actor_scale_bench` 上保持零回退。

### 1.1 最大收益项（`97a899e0` vs `batch2`）

| 领域 / 指标 | `batch2` 基线 | `97a899e0` 实测 | 提升倍数 / 变化 | 
| ----- | ----- | ----- | ----- | 
| **`cel-store` `dets_get_seq`** | 69,042 ops/s (3.5% Native) | **1,064,785 ops/s** (73.5% Native) | **15.4x** | 
| **`cel-store` `dets_get_conc_4w`** | 81,379 ops/s (11.1% Native) | **1,436,970 ops/s** (150.1% Native) | **17.7x（反超 Native `redb` 1.50x）** | 
| **`cel-store` `disk_log_read_seq`** | 80,411 ops/s (4.0% Native) | **1,067,157 ops/s** (69.2% Native) | **13.3x** | 
| **`cel-store` `disk_log_append_seq`** | 10,156 ops/s (18.4% Native) | **12,803 ops/s** (30.5% Native) | **+26.1%** | 
| **`DNS resolve_ip`** | 119.4K ops/s | **727.4K ops/s** | **6.09x** | 
| **`DNS resolve_localhost`** | 11.1K ops/s | **20.8K ops/s** | **1.87x** | 
| **`UDP pingpong_64b_x2000`** | 18,267 QPS | **70,176 QPS** | **3.84x** | 
| **`UDP pingpong_8kb_x2000`** | 270.3 MB/s | **772.0 MB/s** | **2.86x** | 
| **`WebSocket echo_64b_x1000`** | 11,793 QPS | **30,085 QPS** | **2.55x** | 
| **`HTTP Client keepalive_127`** | 29,614 QPS | **84,539 QPS** | **2.85x** | 
| **`HTTP/2 get_1conn_500req`** | 7,720 QPS | **11,762 QPS** | **1.52x** | 
| **`http_keepalive_1conn`（外部桥接）** | 17,758 QPS (p99 114.0 us) | **34,218 QPS** (p99 **72.96 us**) | **1.93x** | 
| **`p0_internal_send_burst`（160K msgs）** | 26.39M msg/s | **47.75M msg/s** | **1.81x** | 
| **`room-bulk` / `room-ping`（Cel）** | \~13.49M msg/s | **17.78M / 18.33M msg/s** | **+31.8% \~ +35.9%** | 
| **`tcp-steady` 64 并发** | 211.6K req/s | **222.4K req/s** | **+5.1%（快于 Rust/Go/Erlang）** | 
| **`http-tls-soak`** | 失败（0 ok） | **66,752 ok / 0 errors**（4,450.1 ops/s） | **彻底修复，verified=true** | 

### 1.2 实测发现的 1 个回归 Bug 与 3 个待优化项

1. **【P0 Bug】`handlers` 套件中的 `handler-jit` 启动 panic**：

   * 报错：`thread 'main' panicked at tests/performance/handler-jit/server.rs:49:35: reported Actor request timestamps`

   * 根因：在 `--features actor-profile` 模式下，新的 Actor 快路径未上报 request timestamps，导致 `handler-jit` 服务端启动自检直接 panic（同套件的 `vm-control` 与 `feature-opt` 正常通过）。

2. **【待复核】`tables` (`ets-row-bench`) 写吞吐偏低**：

   * 本次测得 `EtsSet insert` `3.86M/s`（基线 `6.87M/s`）、`4T SAME-KEY 2R+2W` `8.24M/s`（Native `10.28M/s`）。需核查 `cel-table/src/lib.rs` 与 `snapshots.rs` 新增的同步开销（或单次环境抖动）。

3. **【短板仍存】`retained-map`（`retained=true` 共享快照 CoW）**：

   * `size=1024, retained=true` 为 `1,168.8 ns`（相对 OTP `380.8 ns` 为 **3.06x**，较基线 `3.37x` 小幅收敛，但仍需结构共享优化）。

4. **【短板仍存】`actor_mesh_32`（多对多全互联）**：

   * Cel `118.91 ms` vs Erlang `110.73 ms` (`1.07x`) vs Go `23.67 ms` (`5.02x`)；但单向环 `actor_ring_1000` 已做到 **`70.41 ms`**，反超 Erlang (`86.35 ms`, **0.82x**)。

### 1.3 各套件测试执行时间（按执行顺序，精确到时分秒）

| 套件 | 开始时间 (UTC+8) | 结束时间 (UTC+8) | UTC 时间窗口 | 耗时 | 状态 | 
| ----- | ----- | ----- | ----- | ----- | ----- | 
| `tables` | `2026-12-20 22:46:48` | `2026-12-20 22:46:49` | `14:46:48Z – 14:46:49Z` | 1.8 s | 通过 | 
| `containers` | `2026-12-20 22:46:50` | `2026-12-20 22:49:38` | `14:46:50Z – 14:49:38Z` | 168.4 s | 通过 | 
| `soak` | `2026-12-20 22:49:48` | `2026-12-20 22:50:09` | `14:49:48Z – 14:50:09Z` | 20.6 s | 通过 | 
| `timers` | `2026-12-20 22:50:09` | `2026-12-20 22:54:08` | `14:50:09Z – 14:54:08Z` | 239.3 s | 通过 | 
| `tcp-steady` | `2026-12-20 22:54:08` | `2026-12-20 22:57:51` | `14:54:08Z – 14:57:51Z` | 222.7 s | 通过 | 
| `actors` | `2026-12-20 23:19:05` | `2026-12-20 23:27:57` | `15:19:05Z – 15:27:57Z` | 532.5 s | 通过 | 
| `network` | `2026-12-20 23:28:08` | `2026-12-20 23:31:27` | `15:28:08Z – 15:31:27Z` | 199.7 s | 通过 | 
| `distributed` | `2026-12-20 23:31:27` | `2026-12-20 23:32:38` | `15:31:27Z – 15:32:38Z` | 70.6 s | 通过 | 
| `patterns` | `2026-12-20 23:32:49` | `2026-12-20 23:35:48` | `15:32:49Z – 15:35:48Z` | 179.3 s | 通过 | 
| `extended` | `2026-12-20 23:35:48` | `2026-12-20 23:35:54` | `15:35:48Z – 15:35:54Z` | 5.2 s | 通过 | 
| `scale` | `2026-12-20 23:35:54` | `2026-12-20 23:39:02` | `15:35:54Z – 15:39:02Z` | 187.7 s | 通过 | 
| `shell` | `2026-12-20 23:39:02` | `2026-12-20 23:49:23` | `15:39:02Z – 15:49:23Z` | 621.7 s | 通过 | 
| `language` | `2026-12-20 23:53:15` | `2026-12-20 23:56:13` | `15:53:15Z – 15:56:13Z` | 178.9 s | 通过 | 
| `handlers` | `2026-12-20 23:56:27` | `2026-12-21 00:13:00` | `15:56:27Z – 16:13:00Z` | 993.6 s | 失败 (1) | 
| `cel-self` | `2026-12-21 01:18:10` | `2026-12-21 01:21:11` | `17:18:10Z – 17:21:11Z` | 180.7 s | 通过 | 

## 二、逐套件详细实测数据（全部 15 套件）

### Suite 1：`language`（五语言核心微基准 + VM 引擎对比）

#### 1.1 五语言最大规模对比（单位：us，越低越好）

| 基准项 | N | Cel | Rust | C++ | Go | Erlang | Cel / Rust | Cel / Erlang | 
| ----- | ----- | ----- | ----- | ----- | ----- | ----- | ----- | ----- | 
| `alloc_churn` | 65,536 | 588.78 | 466.14 | 465.28 | 888.12 | 2,050.79 | 1.26x | 0.29x | 
| `binary_append_byte` | 2,048 | 10.61 | 9.22 | 8.80 | 15.91 | 54.06 | 1.15x | 0.20x | 
| `binary_append_chunk` | 2,048 | 44.93 | 31.46 | 47.23 | 63.53 | 166.06 | 1.43x | 0.27x | 
| `binary_construct` | 2,048 | 42.78 | 42.24 | 35.39 | 39.38 | 350.85 | 1.01x | 0.12x | 
| `binary_match` | 2,048 | 10.68 | 3.23 | 2.75 | 2.38 | 58.27 | 3.31x | 0.18x | 
| `binary_roundtrip` | 2,048 | 11.24 | 9.69 | 10.07 | 14.32 | 69.89 | 1.16x | 0.16x | 
| `binary_search` | 4,096 | **135.89** | 304.76 | 309.55 | 398.99 | 736.37 | **0.45x** | 0.18x | 
| `bitmix` | 32,768 | 419.71 | 317.71 | 360.97 | 452.57 | 2,641.87 | 1.32x | 0.16x | 
| `branch_case_guard` | 32,768 | **30.99** | 44.79 | 37.96 | 34.94 | 132.70 | **0.69x** | 0.23x | 
| `branch_case_literal` | 32,768 | **62.07** | 253.05 | 211.72 | 213.56 | 356.36 | **0.25x** | 0.17x | 
| `branch_if_chain` | 32,768 | **123.13** | 232.25 | 204.38 | 193.88 | 365.43 | **0.53x** | 0.34x | 
| `branch_multi_clause` | 32,768 | **71.44** | 254.13 | 220.95 | 210.26 | 431.04 | **0.28x** | 0.17x | 
| `branch_if_predictable` | 32,768 | 44.62 | 35.50 | 37.66 | 37.80 | 111.09 | 1.26x | 0.40x | 
| `branch_match_option` | 32,768 | 70.31 | 38.60 | 39.60 | 38.11 | 124.97 | 1.82x | 0.56x | 
| `error_path` | 65,536 | 377.66 | 267.16 | 260.11 | 387.31 | 3,064.78 | 1.41x | 0.12x | 
| `ok_path` | 65,536 | 340.71 | 254.51 | 258.71 | 387.63 | 2,196.58 | 1.34x | 0.16x | 
| `filter_map` | 4,096 | 18.45 | 14.00 | 15.83 | 30.60 | 162.74 | 1.32x | 0.11x | 
| `float_accumulate` | 8,192 | **20.47** | 25.60 | 25.05 | 14.56 | 100.19 | **0.80x** | 0.20x | 
| `indexed_update` | 4,096 | 45.93 | 31.49 | 29.78 | 64.16 | 965.24 | 1.46x | 0.05x | 
| `insertion_sort` | 512 | 59.38 | 44.68 | 37.60 | 49.83 | 941.33 | 1.33x | 0.06x | 
| `integer_branch` | 8,192 | 103.54 | 95.77 | 76.91 | 88.03 | 154.16 | 1.08x | 0.67x | 
| `list_recursion` | 2,048 | 43.84 | 34.15 | 52.89 | 71.59 | 68.90 | 1.28x | 0.64x | 
| `map_updates` | 2,048 | **104.26** | 129.26 | 90.80 | 261.54 | 1,061.17 | **0.81x** | 0.10x | 
| `owned_recursion` | 2,048 | **45.83** | 73.37 | 55.23 | 67.55 | 72.67 | **0.62x** | 0.63x | 
| `records_result` | 2,048 | 22.32 | 13.79 | 13.62 | 32.89 | 149.83 | 1.62x | 0.15x | 
| `recursion` | 262,144 | **52.59** | 1,013.54 | 931.21 | 1,408.68 | 3,486.99 | **0.05x** | 0.015x | 
| `text_search` | 2,048 | 5.52 | 3.34 | 3.87 | 12.80 | 39.58 | 1.65x | 0.14x | 
| `startup` | 1 | 8,203.02 | 2,121.53 | 3,515.97 | 2,495.70 | 181,455.85 | 3.87x | 0.045x | 

#### 1.2 `vm-engines`（解释器/字节码引擎内部对比，单位：us）

| Case | N | MIR | Bytecode | Bytecode-Stack | Erlang | Stack vs MIR 加速 | 
| ----- | ----- | ----- | ----- | ----- | ----- | ----- | 
| `integer_branch` | 8,192 | 1,018.42 | 684.33 | 666.45 | 153.07 | 1.53x | 
| `float_accumulate` | 8,192 | 776.52 | 493.69 | 519.33 | 93.82 | 1.50x | 
| `recursion` | 262,144 | 241,329.83 | 56,180.08 | 45,487.48 | 3,543.49 | 5.31x | 
| `alloc_churn` | 65,536 | 125,901.08 | 19,474.74 | 19,120.90 | 2,044.36 | 6.58x | 

### Suite 2：`actors`（Actor 调度、百万规模、抢占与消息吞吐，3 轮中位值）

#### 2.1 `p0_p2_bench` 与 `p1_bench`（Cel VM，`workers=2`）

| 基准项 | `97a899e0` 实测 | 关键延迟 / 说明 | 
| ----- | ----- | ----- | 
| `p0_internal_send_burst` (160K msgs, 8 pairs) | **47.75M msg/s** | 对比 batch2 (`26.39M`) 提升 **+80.9%** | 
| `p0_deep_ref_selective` (depth=5000, 2000 q) | **4.87M ops/s** | p99 = **0.093 us** | 
| `p2_table_crash_storm` (200 owners retired) | **16,645 player_ops** | player_p99 = **0.531 us** | 
| `p0_million_actors` (1,000,000 actors) | **925,474 spawns/s** | 100 万 Actor \~1.08 s | 
| `p1_preemption_p99` | **38,691 long_ops/s** | short p50 = **1.674 us**，p99 = **6.397 us** | 
| `p1_large_payload_64k` (4 pairs) | **814,600 ops/s** (`50.9 GB/s`) | single RTT p50 = 22.54 us，p99 = 44.77 us | 
| `p1_large_payload_256k` (4 pairs) | **862,735 ops/s** (`215.7 GB/s`) | single RTT p50 = 22.55 us，p99 = 43.80 us | 

#### 2.2 `actor_scale_bench`（Cel VM，`workers=2`，3 轮中位值）

| 基准项 | `97a899e0` 吞吐 | p99 延迟 | 
| ----- | ----- | ----- | 
| `spawn_100k` | **1,038,160 spawns/s** | — | 
| `scalar_u64` (16 actors, 48K ops) | **3.36M ops/s** | 0.593 us | 
| `binary_4k` (16 actors, 32K ops) | **2.05M ops/s** | 1.022 us | 
| `struct_vec64` (16 actors, 24K ops) | **1.49M ops/s** | 1.649 us | 
| `map_16` (16 actors, 24K ops) | **1.27M ops/s** | 1.825 us | 
| `table_leaderboard` (9 actors, 16K ops) | **983.8K ops/s** | 1.538 us | 

#### 2.3 `actor-msg-burst`（4 workers, 8 pairs, 160K msgs）

| 消息负载类型 | 吞吐 (`msgs/s`) | 耗时 (`wall_ms`) | 
| ----- | ----- | ----- | 
| `tuple_3_scalar` | **7.80M msg/s** | 20.50 ms | 
| `struct_3_scalar` | **8.27M msg/s** | 19.35 ms | 
| `struct_mixed_string` | **9.42M msg/s** | 16.99 ms | 
| `struct_mixed_read_str` | **8.61M msg/s** | 18.57 ms | 
| `map_term` | **6.96M msg/s** | 23.00 ms | 
| `list_term` | **7.04M msg/s** | 22.74 ms | 

#### 2.4 `room` 广播压测（Cel vs Erlang OTP 29）

| 场景 | Cel (`msgs/s`) | OTP `off_heap` | OTP `on_heap` | Cel 优势 | 
| ----- | ----- | ----- | ----- | ----- | 
| `room-bulk` | **17.78M** | 6.32M | 3.10M | **2.81x** vs off_heap / **5.74x** vs on_heap | 
| `room-ping` | **18.33M** (ping p99 **18.27 ms**) | 7.09M (p99 21.49 ms) | 3.13M (p99 70.28 ms) | **2.59x** 吞吐 + 更低尾延迟 | 
| `room-paced` | **2.01M** (ping p99 **0.198 ms**) | 2.01M (p99 2.665 ms) | 2.01M (p99 4.289 ms) | **ping p99 领先 13.5x \~ 21.7x** | 

#### 2.5 `counter` 单窗口串行 RPC 对比（3 轮中位值）

| 实现 | 吞吐 (`rpc/s`) | p50 (`us`) | p99 (`us`) | 
| ----- | ----- | ----- | ----- | 
| Cel `local-resident`（全栈编解码） | 26,469 | 36.95 | 50.23 | 
| Rust `local-std-channel` | 92,588 | 10.48 | 15.92 | 
| Rust `remote-std-tcp` / `+hmac` | 59,496 / 51,742 | 17.16 / 19.29 | 26.42 / 31.08 | 
| Erlang `local-process` | 713,474 | 1.02 | 1.71 | 
| Erlang `local-gen-server` | 525,999 | 1.53 | 2.51 | 

### Suite 3 & Suite 4：`network` 与 `distributed`

#### 3.1 `rpc-cel`（跨节点 RPC Echo，3 轮中位值）

| 场景 | 吞吐 (`rpc/s`) | 有效带宽 (`MiB/s`) | p50 (`us`) | p99 (`us`) | 
| ----- | ----- | ----- | ----- | ----- | 
| `64b-serial` | 30,631 | 3.74 | 33.28 | 51.62 | 
| `64b-pipeline-b1` | 34,804 | 4.25 | 457.72 | 627.67 | 
| `64b-pipeline-b8` | **126,425** | 15.43 | 116.18 | 206.95 | 
| `1k-pipeline-b8` | **115,943** | 226.45 | 127.39 | 220.99 | 
| `64k-serial` | 8,167 | 1,020.83 | 118.92 | 177.63 | 
| `64k-pipeline-b8` | **17,011** | **2,126.39** | 400.24 | 766.62 | 
| `256k-pipeline-b8` | 4,798 | **2,398.83** | 1,462.33 | 2,776.97 | 
| `1k-4peers` | **128,328** | 250.64 | 223.25 | 589.51 | 
| `1k-16peers` | **164,606** | 321.50 | 739.12 | 1,404.13 | 

#### 3.2 `cel-dist-rpc`（分布式 RPC 引擎）

| 场景 | QPS | p50 (`us`) | p99 (`us`) | 
| ----- | ----- | ----- | ----- | 
| `dist_rpc_sync_64b` | **32,705** | 29.38 | 50.26 | 
| `dist_rpc_pipe32_64b` | **146,801** | 203.94 | 351.36 | 
| `dist_rpc_pipe32_4k` | **130,782** | 227.56 | 382.71 | 
| `dist_rpc_pipe4_1mb` | **1,026.1** (\~1.0 GB/s) | 3,645.66 | 6,100.20 | 

#### 3.3 `shared-tcp` 跨语言基线（1KB, batch=8, 3 轮中位值）

| 对端数 | Rust 无 HMAC (`rpc/s`) | Erlang 无 HMAC (`rpc/s`) | Rust HMAC (`rpc/s`) | Erlang HMAC (`rpc/s`) | 
| ----- | ----- | ----- | ----- | ----- | 
| 1 peer | 436,275 | 573,202 | 279,313 | 128,727 | 
| 4 peers | 1,029,484 | 491,821 | 330,414 | 154,137 | 
| 16 peers | 992,721 | 529,533 | 322,555 | 150,443 | 

### Suite 5：`containers`（`retained-map` 持久化 Map CoW）

| Map 大小 | `retained` | Cel MIR (`ns`) | OTP 29 (`ns`) | 配对中位比（Cel / OTP） | 
| ----- | ----- | ----- | ----- | ----- | 
| 64 | `false`（独占） | **77.22** | 149.34 | **0.53x（Cel 快 1.88x）** | 
| 64 | `true`（保留快照） | 768.43 | 152.42 | 4.96x | 
| 256 | `false`（独占） | **99.68** | 329.18 | **0.29x（Cel 快 3.39x）** | 
| 256 | `true`（保留快照） | 1,089.12 | 324.10 | 3.37x | 
| 1024 | `false`（独占） | **118.41** | 421.87 | **0.30x（Cel 快 3.38x）** | 
| 1024 | `true`（保留快照） | 1,168.83 | 380.82 | 3.06x（基线 3.37x） | 

### Suite 6：`tables`（并发 ETS 表引擎）

| 套件 | 场景 | `97a899e0` 吞吐 | 对比参考 | 
| ----- | ----- | ----- | ----- | 
| `ets-row-bench` | `EtsSet insert` (100K InlineFixed) | 3.86M/s (25.89 ms) | 基线 6.87M/s（待单独复测核查） | 
| `ets-row-bench` | `EtsSet lookup_element` (100K scalar) | **28.00M/s** (3.57 ms) | — | 
| `ets-row-bench` | `4T SAME-KEY 2R+2W mixed` | 8.24M/s (48.53 ms) | Native RwLock: 10.28M/s | 

### Suite 7：`timers`（百万级分片时间轮）

| 场景（1,000,000 Timers, 2 workers） | Cel | Erlang OTP 29 | Cel 优势 | 
| ----- | ----- | ----- | ----- | 
| `long_1h` 注册耗时 | **77.79 ms** | 590.92 ms | **7.60x 更快** | 
| `long_1h` 单定时器内存 | **64.4 B/timer** (61.4 MB) | 160.1 B/timer (152.6 MB) | **节省 60% 内存** | 
| `zero_0ms` 触发吞吐 | **1.42M timers/s** (RSS 2.1 MB) | 904.6K timers/s (RSS 210.1 MB) | **1.57x 更快，内存 1/100** | 
| `spread_1s_10s` CPU 占用 | **350 ms CPU (avg 3.5%)** | 3,240 ms CPU (avg 31.3%) | **CPU 省 9.26x** | 
| `timer-per-worker` 8 线程吞吐 | **47.12M ops/s** (分片 vs 全局 10.34M) | — | **分片加速 4.56x** | 
| `timer-per-worker` 2ms 到期 p99 | **82.5 us** (max 118.6 us) | — | 优于全局轮 98.1 us | 

### Suite 8：`handlers`（控制面、`feature-opt` 与 `handler-jit`）

* **`vm-control`**：取消响应延迟 `p50 = 32.96 us`、`p99 = 68.37 us`、`max = 71.57 us`（`did_not_enter_loop = 0`）；`cancel_flag` / `deadline` 监控开销 < 1%。

* **`feature-opt`**：`p0_map_const_key_lookup` 达 **43.97 Mops/s**（`22.74 ns/op`，相对动态拼接键 **2.33x** 加速）；分片 WaitRegistry 单核 **1.58 Mops/s**。

* **`handler-jit`（失败 / 待修）**：

  * 在 `tests/performance/handler-jit/server.rs:49:35` 触发 panic：`reported Actor request timestamps`。

  * 需检查 `--features actor-profile` 下新快路径（`actor_scalar_leaf.rs` / `scheduled_actor.rs`）是否遗漏写入请求时间戳。

### Suite 9：`shell`（交互加载、ETS 有序并发、过载与热升级）

| 类别 | 关键指标 | `97a899e0` 实测 | 
| ----- | ----- | ----- | 
| **ETS 有序遍历** | `ordered_next_sequential` / `ordered_concurrent_split_traverse` | **23.35M ops/s** (p50 49 ns) / **16.20M ops/s** (p50 62 ns) | 
| **热升级与 Observer** | `observer_off` / `observer_on` 吞吐 | **1.91M ops/s** (p99 0.64 us) / **1.90M ops/s** (p99 **0.49 us**) | 
| **流量下热升级** | `live_upgrade_under_traffic` | p50 = **0.47 us**，p99 = **0.86 us** | 
| **过载保护** | `rate=25,000` / `rate=50,000` | `drain_ms=0` (p99 76.7 us) / `drain_ms=38.3 ms` (timer jitter p99 167 us) | 
| **Shell 交互延迟** | `hot_submit_m65` / `tab_complete_m65` | p50 = **1.38 ms** / p50 = **2.39 us** | 

### Suite 10：`patterns`（模式匹配 Cranelift JIT vs BEAM OTP 29）

| 模式匹配场景 | Cel JIT (`ns`) | OTP 29 (`ns`) | JIT 领先倍数 | 
| ----- | ----- | ----- | ----- | 
| `dense_4_hit` / `dense_64_hit` / `dense_512_hit` | **2.78 / 3.21 / 3.22** | 12.81 / 16.42 / 17.35 | **4.6x \~ 5.4x** | 
| `sparse_512_hit` / `sparse_512_mixed` | **3.48 / 10.64** | 30.56 / 24.28 | **8.8x / 2.3x** | 
| `guarded_case_hit` / `guarded_case_mixed` | **2.29 / 5.27** | 12.49 / 15.71 | **5.4x / 3.0x** | 
| `string_hit` / `string_mixed` | **5.65 / 6.48** | 13.38 / 13.96 | **2.4x / 2.2x** | 
| `list_prefix` / `nested_destructure` | **6.31 / 8.42** | 13.81 / 13.74 | **2.2x / 1.6x** | 

### Suite 11：`extended`（跨语言综合工作负载，单位：ms，越低越好）

| Kernel | N | Rust | Erlang | Go | Cel | Cel/Rust | Cel/Erlang | Cel/Go | 
| ----- | ----- | ----- | ----- | ----- | ----- | ----- | ----- | ----- | 
| `fp_matmul_hash` | 48 | 0.088 | 2.183 | 0.102 | **0.098** | 1.12x | **0.05x** | **0.96x** | 
| `resp_parser` | 10,000 | 0.569 | 4.314 | 0.774 | **0.643** | 1.13x | **0.15x** | **0.83x** | 
| `large_map_cow_iter` | 8,192 | 0.659 | 5.724 | 1.715 | **0.517** | **0.78x** | **0.09x** | **0.30x** | 
| `large_binary_chunk_concat` | 32,768 | 0.602 | 4.949 | 0.705 | **0.645** | 1.07x | **0.13x** | **0.91x** | 
| `codecs_zlib_roundtrip` | 200 | — | 2.217 | 31.734 | **0.714** | — | **0.32x** | **0.02x** | 
| `codecs_crypto_sha256` | 2,000 | — | 4.352 | 3.102 | **1.989** | — | **0.46x** | **0.64x** | 
| `codecs_re_match` | 2,000 | — | 10.450 | 4.281 | **1.935** | — | **0.19x** | **0.45x** | 
| `codecs_json_parse` | 2,000 | — | 2.223 | 7.014 | **1.275** | — | **0.57x** | **0.18x** | 
| `actor_ring_1000` | 200,000 | — | 86.348 | 40.025 | **70.414** | — | **0.82x** | 1.76x | 
| `actor_mesh_32` | 512,000 | — | 110.726 | 23.673 | 118.909 | — | 1.07x | 5.02x | 

### Suite 12：`scale`（规模退化门禁审计）

| 审计场景 | 吞吐 (`Mops/s`) | p50 (`ns`) | p99 (`ns`) | 斜率 / 备注 | 
| ----- | ----- | ----- | ----- | ----- | 
| `actor_directory_cumulative_spawn` | 0.800 | 1,241 | 1,399 | `slope_ratio = 0.643`（无超线性退化） | 
| `actor_mass_exit_reap_no_pg` / `with_pg` | 1.167 / 0.957 | 690 / 796 | 3,011 / 4,360 | 线性清理 | 
| `container_ordered_map_cow_slope` | 0.033 | 137 | 5,003 | `slope_ratio = 1.028` | 
| `table_ordered_set_4slot_walk` | **16.446** | **35** | **42** | 极低尾延迟 | 
| `table_duplicate_bag_hot_delete` | **3.088** | 221 | 302 | O(1) 删除稳定 | 
| `table_cache_byte_eviction` | **1.959** | 3,862 | 25,479 | — | 
| `timer_wheel_long_horizon_and_shrink` | **23.099** | **47** | 475 | 无长周期退化 | 
| `regex_sharded_lru_concurrency` | 0.190 | 7,946 | 34,393 | — | 

### Suite 13：`tcp-steady`（稳态跨语言 TCP Echo）

| Workload | Reqs | Rust | Go | Erlang | Cel | Cel 吞吐 (`req/s`) | 
| ----- | ----- | ----- | ----- | ----- | ----- | ----- | 
| `tcp_rtt_1conn` | 20,000 | 522.58 ms (38.3K/s) | 123.93 ms (161.4K/s) | 694.85 ms (28.8K/s) | **158.39 ms** | **126,272 req/s** | 
| `tcp_conc_64conn` | 64,000 | 329.85 ms (194.0K/s) | 520.62 ms (122.9K/s) | 1,682.88 ms (38.0K/s) | **287.80 ms** | **222,379 req/s（全场第一）** | 

### Suite 14：`cel-self`（全栈自测：编译器、HTTP、多协议、存储、编解码与 Wire）

#### 14.1 HTTP Server QPS（`cel_http_qps_bench`）

| 场景 | Cel QPS | Cel 延迟 | Rust Native QPS | 对比 | 
| ----- | ----- | ----- | ----- | ----- | 
| `http_keepalive_1conn`（外部桥接） | **34,218** | p50 25.99 us / p99 72.96 us | 135,210 | 较 batch2 (17.8K) **+92.7%** | 
| `http_keepalive_32conn`（外部桥接） | **32,392** | p50 802.97 us / p99 2,818.54 us | 116,110 | — | 
| `http_short_conn`（外部桥接） | **8,204** | p50 113.78 us / p99 256.97 us | 33,385 | 较 batch2 (6.6K) **+25.0%** | 
| `http_keepalive_1conn_invm` | **119,114** | avg 8.40 us | 135,210 | **88.1% Native** | 
| `http_keepalive_32conn_invm` | **114,864** | avg 8.71 us | 116,110 | **98.9% Native** | 
| `http_short_conn_invm` | **11,430** | avg 87.49 us | 33,385 | 34.2% Native | 

#### 14.2 多协议栈（TCP / TLS / WS / HTTP2 / HTTP3 / UDP / DNS / HTTP Client）

| 协议与场景 | Cel (`97a899e0`) | Rust Native | 占比 (Cel / Native) | 相比 `batch2` 变化 | 
| ----- | ----- | ----- | ----- | ----- | 
| TCP Plain `1mb_x64` | **3,602.3 MB/s** | 3,731.2 MB/s | **96.5%** | 持平 | 
| TLS Direct `16conn_1600req` | **35,084.0 QPS** | — | — | — | 
| TLS Direct `1mb_x32` | **984.4 MB/s** | 1,649.4 MB/s | 59.7% | — | 
| WebSocket `echo_64b_x1000` | **30,085.3 QPS** | 58,277.5 QPS | **51.6%** | **2.55x**（原 11.8K） | 
| WebSocket `send_1mb_x32` | 881.5 MB/s | 2,101.2 MB/s | 42.0% | — | 
| HTTP/2 `get_1conn_500req` | **11,762.2 QPS** | 49,867.3 QPS | 23.6% | **1.52x**（原 7.7K） | 
| HTTP/2 `post_1mb_x32` | **1,195.9 MB/s** | 3,102.2 MB/s | 38.6% | **+17.0%** | 
| HTTP/3 (QUIC) `get_1conn_300req` | **6,695.4 QPS** | 29,753.2 QPS | 22.5% | 持平 | 
| HTTP/3 (QUIC) `post_1mb_x16` | 210.4 MB/s | 537.8 MB/s | 39.1% | 持平 | 
| UDP `pingpong_64b_x2000` | **70,175.9 QPS** | 191,804.9 QPS | 36.6% | **3.84x**（原 18.3K） | 
| UDP `pingpong_8kb_x2000` | **772.0 MB/s** | 2,545.5 MB/s | 30.3% | **2.86x**（原 270 MB/s） | 
| DNS `resolve_ip` | **727,369 ops/s** | 33.38M ops/s | 2.2% | **6.09x**（原 119K） | 
| DNS `resolve_localhost` | **20,774 ops/s** | 41,073 ops/s | **50.6%** | **1.87x**（原 11.1K） | 
| HTTP Client `short_127` | **8,111.2 QPS** | 8,503.6 QPS | **95.4%** | **+23.3%** | 
| HTTP Client `keepalive_127` | **84,538.8 QPS** | 137,752.5 QPS | **61.4%** | **2.85x**（原 29.6K） | 

#### 14.3 持久化存储（`cel-store` vs Native `redb`）

| 场景 | `cel-store` (`97a899e0`) | `redb_native` | 占比 | 相比 `batch2` 提升 | 
| ----- | ----- | ----- | ----- | ----- | 
| `dets_put_seq` | 7,693 ops/s | 47,423 ops/s | 16.2% | +3.3% | 
| `dets_get_seq` | **1,064,785 ops/s** | 1,447,815 ops/s | **73.5%** | **15.4x**（原 69K） | 
| `dets_get_conc_4w` | **1,436,970 ops/s** | 957,292 ops/s | **150.1%** | **17.7x（反超 Native）** | 
| `disk_log_append_seq` | **12,803 ops/s** | 41,912 ops/s | 30.5% | **+26.1%** | 
| `disk_log_read_seq` | **1,067,157 ops/s** | 1,541,829 ops/s | **69.2%** | **13.3x**（原 80K） | 

#### 14.4 编解码、密码学、OrderedMap、Wire、编译前端与文件 IO

* **JSON**：`parse_canonical_220b` **1.95M ops/s**（**189.2% Native**）、`parse_dom_220b` 915K ops/s（89.0% Native）、`parse_canonical_32k` **393.4 MB/s**（**265.2% Native**）、`parse_dom_32k` 139.7 MB/s（94.2% Native）。

* **Crypto / Base64 / Zlib**：`sha256_64k` **1,373.4 MB/s**（98.4% Native）、`aes256gcm_enc/dec` **5,718 / 5,870 MB/s**（97.5% / 99.7% Native）、`base64_enc/dec` **1,475 / 770 MB/s**（**100.5% / 101.4% Native**）、`zlib compress/uncompress` **1,687 / 2,107 MB/s**。

* **OrderedMap**：`insert_10k` 2.14M ops/s（30.8% Native）、`lookup_10k` **20.87M ops/s**（48.1% Native）、`cow_fork_update` **7.23M ops/s**（138.2 ns/op）。

* **Wire / Schema**：`schema_encode_mixed` **3.93M ops/s**（254.3 ns）、`wire_encode_v2` **2.33M ops/s**（428.8 ns）、`wire_adapt_4t_same_v2` **2.67M ops/s**（375.3 ns）。

* **编译前端**：small(11L) total p50 **2.87 ms**、medium(177L) total p50 **25.59 ms**、large(655L) total p50 **108.80 ms**。

* **文件 IO**：`fs_seq_64k` 792 ops/s（99.0 MB/s vs Native 395.2 MB/s）、`fs_conc_8workers_4k` 8,243 ops/s（vs Native 18,929 ops/s）。

### Suite 15：`soak`（HTTP/TLS 15s 长稳压测）

| 场景 | 时长 / 并发 | 成功数 / 错误数 | QPS | p50 / p99 | RSS 变化 | 句柄变化 | 状态 | 
| ----- | ----- | ----- | ----- | ----- | ----- | ----- | ----- | 
| `http_keepalive_observer_off` | 15s / 8 conn | **66,752 / 0** | **4,450.1** | 1.69 ms / 3.76 ms | 36.8 → 38.9 MiB | 13 → 20 | **`verified: true`** | 

## 三、下一步建议优先级

1. **P0（立刻修复）**：修复 `--features actor-profile` 下新快路径漏报 Actor request timestamps 导致的 `handler-jit` 启动 panic（`tests/performance/handler-jit/server.rs:49`）。

2. **P1（核查回归）**：单独复测并排查 `cel-table` 的 `EtsSet insert`（`6.87M → 3.86M/s`）与 `4T SAME-KEY 2R+2W`（`13.95M → 8.24M/s`），确认是 `SeqCst` / 快照改动引入的开销还是瞬时波动。

3. **P2（架构演进）**：推进 `retained-map` 共享快照结构共享优化（消除 `3.06x` 差距）与 `DirectTcp` 原生 `active: once/count(N)` 百万长连接轨道。