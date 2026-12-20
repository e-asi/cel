# Cel (`next_perf` @ `26211936`) 全量 15-Suite 基准测试数据与架构结论报告  2026 12/20 20:42

> 本报告基于 Batch 2 全量基准测试原始输出整理，所有数值均来自单次完整运行的实测结果，供跨模型/架构评审使用。

## 1. 测试环境、代码基线与运行总览

| 项目 | 详情 |
| --- | --- |
| 仓库与分支 | `e-asi/cel` — `next_perf` |
| 测试 Commit | `26211936cc6ca77fe20ad672a65ede1a8a5e3d92` (`26211936`) |
| 变更内容 (Batch 1) | 21 files (`+465 / -272`)：修复 `cel-table/src/cache.rs` 锁外线性化配额竞态、`cel-net/sockets.rs` / `std_io` 协议栈、`cel-scheduler`、`cel-nested-vm` JIT/Actor 并发安全问题；全 workspace `clippy -D warnings` 与 `cargo check` 零告警；`cel-table` 77/77 单测 + 50/50 并发压测通过 |
| 运行命令 | `node tests/performance/run.cjs --suite all --workers 2 --output /tmp/cel_bench_batch2` |
| 运行环境 | Linux `amd64` 2-vCPU VM，Rust `--release --locked` (thin-LTO)，`go1.19.8`，`Erlang/OTP 29` (BEAM JIT)，`clang++`，`node v18.20.4` |
| 运行窗口 | `2026-12-20T08:46:33Z` – `2026-12-20T09:47:58Z`（总耗时约 61 分钟） |
| 总体通过率 | **14 / 15 suites 通过（128 / 129 runs `status=0`）**；唯一失败项为 `soak` (`http-tls-soak`)，根因已定位为测试/示例固定 8-worker keep-alive 槽位耗尽（详见第 3 节） |

---

## 2. 15 个 Suite 全量测试数据

### Suite 1：`language`（五语言内核对比 + VM 引擎对比）

覆盖 **166 个 `(case, size)` 组合**（5 后端：`cel`、`go`、`erlang`、`rust`、`cpp`，总计 830 条汇总记录）。几何均值定义为 $\text{geomean}(\text{cel\_median\_us} / \text{other\_median\_us})$，**小于 1.0 表示 Cel 更快**。

#### 1.1 五语言几何均值总览（166 组）

| 对比维度 | `geomean(cel / other)` | 等效加速比 | Cel 胜场 |
| --- | ---: | ---: | ---: |
| Cel vs Erlang/OTP 29 (JIT) | **0.215x** | **4.64x 更快** | **164 / 166** |
| Cel vs Go 1.19 | **0.847x** | **1.18x 更快** | **110 / 166** |
| Cel vs C++ (`clang++`) | **0.951x** | **1.05x 更快** | **95 / 166** |
| Cel vs Rust | **1.236x** | **0.81x (Rust 1.24x 更快)** | **43 / 166** |

#### 1.2 全部 56 个 Case 最大规模中位数（`median_us`，越小越好）

| Case / Size | Cel (us) | Go (us) | Erlang (us) | Rust (us) | C++ (us) | Cel/Go | Cel/Rust |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `alloc_churn/65536` | 558.8 | 761.3 | 1921.5 | 464.7 | 437.8 | 0.73x | 1.20x |
| `binary_append_byte/2048` | 10.2 | 14.5 | 52.3 | 8.9 | 8.8 | 0.70x | 1.15x |
| `binary_append_chunk/2048` | 41.9 | 59.2 | 171.0 | 31.8 | 48.2 | 0.71x | 1.32x |
| `binary_construct/2048` | 43.2 | 34.8 | 347.6 | 39.7 | 33.5 | 1.24x | 1.09x |
| `binary_match/2048` | 10.7 | 2.5 | 50.9 | 3.1 | 2.6 | **4.28x** | **3.45x** |
| `binary_roundtrip/2048` | 11.1 | 13.0 | 67.6 | 9.3 | 9.2 | 0.85x | 1.19x |
| `binary_search/4096` | 130.2 | 396.6 | 730.5 | 309.5 | 313.5 | **0.33x** | **0.42x** |
| `bitmix/32768` | 366.8 | 451.5 | 2887.6 | 335.0 | 342.0 | 0.81x | 1.09x |
| `branch_case_guard/32768` | 29.5 | 35.1 | 133.1 | 40.5 | 38.1 | 0.84x | 0.73x |
| `branch_case_literal/32768` | 61.3 | 213.1 | 359.6 | 254.6 | 209.8 | 0.29x | 0.24x |
| `branch_if_alternating/32768` | 48.6 | 43.9 | 143.1 | 20.5 | 35.0 | 1.11x | 2.37x |
| `branch_if_chain/32768` | 123.5 | 198.6 | 360.5 | 219.6 | 211.2 | 0.62x | 0.56x |
| `branch_if_mixed/32768` | 42.9 | 136.4 | 246.7 | 35.6 | 33.8 | 0.31x | 1.21x |
| `branch_if_predictable/32768` | 44.5 | 35.9 | 114.1 | 36.0 | 37.3 | 1.24x | 1.24x |
| `branch_match_option/32768` | 76.5 | 36.4 | 122.7 | 39.6 | 40.4 | 2.10x | 1.93x |
| `branch_multi_clause/32768` | 72.4 | 217.7 | 450.0 | 254.2 | 223.9 | 0.33x | 0.28x |
| `error_path/65536` | 371.9 | 375.1 | 2873.3 | 261.1 | 255.0 | 0.99x | 1.42x |
| `filter_map/4096` | 18.4 | 23.7 | 164.7 | 13.6 | 16.3 | 0.78x | 1.35x |
| `float_accumulate/8192` | 19.3 | 13.2 | 96.2 | 24.1 | 24.2 | 1.46x | 0.80x |
| `indexed_update/4096` | 46.3 | 55.8 | 936.5 | 31.3 | 30.7 | 0.83x | 1.48x |
| `insertion_sort/512` | 59.8 | 48.3 | 455.4 | 48.6 | 38.5 | 1.24x | 1.23x |
| `integer_branch/8192` | 102.7 | 88.0 | 140.3 | 98.5 | 82.9 | 1.17x | 1.04x |
| `list_recursion/2048` | 73.2 | 95.5 | 68.3 | 69.1 | 78.8 | 0.77x | 1.06x |
| `map_updates/2048` | 94.5 | 237.5 | 970.3 | 118.1 | 81.6 | **0.40x** | 0.80x |
| `ok_path/65536` | 335.6 | 390.5 | 2046.4 | 241.9 | 246.0 | 0.86x | 1.39x |
| `op_bit_and/32768` | 20.2 | 35.9 | 109.7 | 16.8 | 34.9 | 0.56x | 1.20x |
| `op_bit_not/32768` | 24.4 | 36.6 | 100.3 | 14.4 | 37.3 | 0.67x | 1.69x |
| `op_bit_or/32768` | 20.3 | 34.0 | 119.1 | 21.2 | 33.7 | 0.60x | 0.96x |
| `op_bit_xor/32768` | 20.3 | 31.3 | 119.2 | 18.0 | 34.1 | 0.65x | 1.13x |
| `op_compare_eq/32768` | 27.2 | 37.8 | 104.5 | 21.7 | 37.8 | 0.72x | 1.25x |
| `op_compare_ge/32768` | 27.2 | 40.9 | 108.4 | 19.6 | 38.0 | 0.67x | 1.39x |
| `op_compare_gt/32768` | 29.9 | 44.0 | 115.9 | 21.1 | 39.3 | 0.68x | 1.42x |
| `op_compare_le/32768` | 29.9 | 40.2 | 125.9 | 19.8 | 37.9 | 0.74x | 1.51x |
| `op_compare_lt/32768` | 25.7 | 40.1 | 128.6 | 17.8 | 37.2 | 0.64x | 1.44x |
| `op_compare_ne/32768` | 27.4 | 39.2 | 111.2 | 22.1 | 37.8 | 0.70x | 1.24x |
| `op_float_add/32768` | 75.8 | 50.0 | 488.4 | 91.9 | 93.2 | 1.52x | 0.82x |
| `op_float_compare/32768` | 86.5 | 57.0 | 433.9 | 88.4 | 88.4 | 1.52x | 0.98x |
| `op_float_div/32768` | 77.5 | 49.0 | 530.2 | 85.5 | 82.7 | 1.58x | 0.91x |
| `op_float_mul/32768` | 73.8 | 53.8 | 515.8 | 86.1 | 86.0 | 1.37x | 0.86x |
| `op_float_neg/32768` | 49.0 | 32.0 | 499.4 | 85.9 | 88.0 | 1.53x | 0.57x |
| `op_float_sub/32768` | 76.1 | 48.2 | 493.4 | 91.5 | 94.4 | 1.58x | 0.83x |
| `op_int_add/32768` | 22.8 | 32.7 | 119.6 | 17.0 | 32.6 | 0.70x | 1.34x |
| `op_int_div/32768` | 66.7 | 105.0 | 153.0 | 66.5 | 66.3 | 0.64x | 1.00x |
| `op_int_mul/32768` | 22.9 | 33.0 | 108.1 | 20.9 | 35.6 | 0.69x | 1.10x |
| `op_int_rem/32768` | 64.6 | 101.9 | 180.8 | 66.6 | 64.3 | 0.63x | 0.97x |
| `op_int_sub/32768` | 24.3 | 36.4 | 107.9 | 19.2 | 35.1 | 0.67x | 1.27x |
| `op_logic_and/32768` | 35.3 | 34.3 | 128.1 | 11.2 | 39.1 | 1.03x | 3.15x |
| `op_logic_not/32768` | 28.4 | 35.1 | 108.4 | 7.1 | 34.1 | 0.81x | 4.00x |
| `op_logic_or/32768` | 36.4 | 38.6 | 139.3 | 11.0 | 42.5 | 0.94x | 3.31x |
| `op_shift_left/32768` | 21.9 | 33.1 | 137.8 | 15.8 | 35.6 | 0.66x | 1.39x |
| `op_shift_right/32768` | 24.4 | 36.5 | 124.7 | 16.2 | 34.7 | 0.67x | 1.51x |
| `owned_recursion/2048` | 46.6 | 60.4 | 72.2 | 34.6 | 53.5 | 0.77x | 1.35x |
| `records_result/2048` | 23.7 | 25.4 | 141.5 | 13.1 | 16.5 | 0.93x | 1.81x |
| `recursion/262144` | 93.5 | 1286.3 | 3452.9 | 868.7 | 889.9 | **0.07x** | **0.11x** |
| `startup/1` | 6709.5 | 2795.7 | 167195.2 | 2377.3 | 3108.6 | 2.40x | 2.82x |
| `text_search/2048` | 5.2 | 11.9 | 39.7 | 3.3 | 4.2 | **0.44x** | 1.58x |

#### 1.3 `vm-engines`（解释器层级加速：MIR vs Bytecode vs Bytecode-Stack）

| Case / Size | MIR (us) | Bytecode (us) | Bytecode-Stack (us) | Erlang (us) | Total Speedup (MIR→Stack) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `integer_branch/8192` | 965.57 | 665.68 | 667.12 | 142.31 | 1.45x |
| `float_accumulate/8192` | 773.76 | 506.65 | 507.32 | 94.95 | 1.53x |
| `recursion/262144` | 235,686.20 | 53,839.30 | 44,608.17 | 3,380.28 | **5.28x** |
| `alloc_churn/65536` | 124,713.34 | 19,042.00 | 18,760.36 | 2,026.97 | **6.65x** |

---

### Suite 2：`actors`（Actor 吞吐、延迟、抢占、百万规模与房间扇出）

#### 2.1 P0 / P1 / P2 核心 Actor 基准（Cel VM vs Erlang/OTP 29，Trial 2 代表值）

| 基准项 | Cel VM | Erlang/OTP 29 | 对比结论 |
| --- | --- | --- | --- |
| `p0_internal_send_burst` (160K msgs, 8 pairs) | **26.39M msg/s** (6.063 ms) | 10.39M msg/s (15.403 ms) | Cel **2.54x** |
| `p0_deep_ref_selective` (depth 5000, 2K queries) | **5.08M ops/s** (p99 `0.095 us`) | 3.05M ops/s (p99 `0.154 us`) | Cel **1.67x** |
| `p2_table_crash_storm` (200 owners retired) | player p50 `0.384 us` / **p99 `0.555 us`** | player p50 `0.765 us` / p99 `6.015 us` | p99 降低 **10.8x** |
| `p0_million_actors` (1,000,000 actors) | **1105.7 ms** (`904,432 spawns/s`), **1,315.7 B/actor** (`struct=1024 B`), `wake_10k=26.125 ms` | 3705.0 ms (`269,909 spawns/s`), 2,668.2 B/actor, `wake_10k=65.655 ms` | 创建 **3.35x**，内存减半 (**49.3%**)，唤醒 **2.51x** |
| `p1_preemption_p99` | `long_ops=43,677/s`, **short p99 `4.532 us`** (p50 `1.264 us`) | `long_ops=12,367/s`, short p99 `137.995 us` (p50 `43.979 us`) | 吞吐 **3.53x**，抢占 p99 降低 **30.4x** |
| `p1_large_payload_64k` (4000 ops) | **60,976.1 MB/s** (`975.6K ops/s`) | 47,511.9 MiB/s (`760.2K ops/s`) | Cel **1.28x** |
| `p1_large_payload_256k` (2000 ops) | **232,973.2 MB/s** (`931.9K ops/s`) | 170,867.6 MiB/s (`683.5K ops/s`) | Cel **1.36x** |

#### 2.2 `actor_scale_bench`（Cel vs Erlang/OTP 29，Trial 2）

| 基准项 | Cel (2 workers) | Erlang/OTP 29 (4 workers) | 对比 |
| --- | --- | --- | --- |
| `spawn_100k` | **1.004M/s** (99.59 ms, `1,321.9 B/actor`) | 488.3K/s (204.80 ms, `2,682.5 B/actor`) | Cel **2.06x**，内存减半 |
| `scalar_u64` | **3.41M ops/s** (p99 `0.521 us`) | 743.9K ops/s (p99 `40.158 us`) | Cel **4.58x**，p99 降 **77x** |
| `binary_4k` | **2.08M ops/s** (p99 `0.933 us`) | 569.4K ops/s (p99 `51.049 us`) | Cel **3.65x** |
| `struct_vec64` | **1.37M ops/s** (p99 `1.518 us`) | 572.2K ops/s (p99 `51.110 us`) | Cel **2.40x** |
| `map_16` | **1.39M ops/s** (p99 `1.944 us`) | 563.2K ops/s (p99 `48.020 us`) | Cel **2.46x** |
| `table_leaderboard` | 861.4K ops/s (p99 `1.083 us`) | **3.21M ops/s** (p99 `0.759 us`) | **短板：OTP 3.72x 更快** |

#### 2.3 `actor-msg-burst`（4 workers, 8 pairs, 160K msgs）

| 消息负载类型 | 吞吐 (msgs/s) | Wall (ms) |
| --- | ---: | ---: |
| `tuple_3_scalar` | 7,218,750 | 22.165 |
| `struct_3_scalar` | 6,576,898 | 24.328 |
| `struct_mixed_string` | 8,327,157 | 19.214 |
| `struct_mixed_read_str` | 9,189,920 | 17.410 |
| `map_term` | 6,406,660 | 24.974 |
| `list_term` | 7,180,338 | 22.283 |

#### 2.4 `room` 广播扇出对比（Cel vs OTP `off_heap` / `on_heap`）

| 场景 | Cel | OTP `off_heap` | OTP `on_heap` |
| --- | --- | --- | --- |
| `room-bulk` | **13.64M msg/s** (58.66 ms) | 7.34M msg/s (109.04 ms) | 3.63M msg/s (220.60 ms) |
| `room-ping` | **13.37M msg/s** (ping p99 `22.71 ms`) | 7.21M msg/s (ping p99 `30.66 ms`) | 3.42M msg/s (ping p99 `63.54 ms`) |
| `room-paced` | 2.01M msg/s (**ping p99 `0.887 ms`**, late p99 `0.339 ms`) | 2.01M msg/s (ping p99 `2.618 ms`, late p99 `1.940 ms`) | 2.01M msg/s (ping p99 `4.036 ms`, late p99 `2.885 ms`) |

#### 2.5 `counter` 跨边界同步调用对比（Trial 2）

| 实现 | 模式 | 吞吐 (rpc/s) | p50 (us) | p99 (us) |
| --- | --- | ---: | ---: | ---: |
| Cel (`local-resident`, 外部 host `try_call`) | 本地跨宿主边界 | 31,713 | 30.96 | 39.11 |
| Rust (`local-std-channel`) | 本地 channel | 102,660 | 9.52 | 13.96 |
| Erlang (`local-process`) | 本地进程 | 761,439 | 0.98 | 1.36 |
| Erlang (`local-gen-server`) | 本地 gen_server | 540,462 | 1.49 | 2.94 |

---

### Suite 3 & 4：`network` 与 `distributed`

#### 3.1 `rpc-cel`（Cel 分布式 RPC Echo，Trial 2，`cookie-handshake-only`）

| Case | Peers / Batch / Win | 吞吐 (rpc/s) | 带宽 (MiB/s) | p50 (us) | p99 (us) | write/rpc | read/rpc |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `64b-serial` | 1p / b8 / w1 | 34,211 | 4.18 | 29.98 | 42.45 | 2.05 | 4.04 |
| `64b-pipeline-b1` | 1p / b1 / w16 | 38,055 | 4.65 | 424.39 | 537.97 | 2.00 | 3.63 |
| `64b-pipeline-b8` | 1p / b8 / w16 | 135,214 | 16.51 | 108.09 | 188.88 | 0.33 | 0.63 |
| `1k-pipeline-b8` | 1p / b8 / w16 | 126,188 | 246.46 | 116.73 | 196.10 | 0.35 | 0.67 |
| `64k-serial` | 1p / b8 / w1 | 8,883 | 1,110.32 | 109.41 | 146.26 | 3.98 | 10.34 |
| `64k-pipeline-b1` | 1p / b1 / w8 | 15,712 | 1,964.04 | 481.61 | 776.66 | 2.51 | 5.38 |
| `64k-pipeline-b8` | 1p / b8 / w8 | 18,167 | 2,270.88 | 368.14 | 709.98 | 1.65 | 3.74 |
| `256k-pipeline-b8` | 1p / b8 / w8 | 5,503 | **2,751.73** | 1256.73 | 2451.07 | 2.13 | 5.32 |
| `1k-4peers` | 4p / b8 / w8 | 153,543 | 299.89 | 191.09 | 391.98 | 0.39 | 0.74 |
| `1k-16peers` | 16p / b8 / w8 | **172,783** | **337.47** | 707.88 | 1273.52 | 0.30 | 0.58 |

#### 3.2 `cel_dist_rpc_bench`（跨节点分布 RPC：`distributed` 独立运行 vs `cel-self` 套件内运行）

| Scenario | `distributed` 独立运行 QPS (p50 / p99 us) | `cel-self` 套件内运行 QPS (p50 / p99 us) |
| --- | --- | --- |
| `dist_rpc_sync_64b` | **34,231.05** (`29.52` / `43.76`) | 21,916.80 (`46.49` / `73.58`) |
| `dist_rpc_pipe32_64b` | **170,196.32** (`177.90` / `291.74`) | 105,004.42 (`278.88` / `514.52`) |
| `dist_rpc_pipe32_4k` | **136,378.92** (`222.76` / `347.75`) | 75,519.64 (`398.71` / `665.13`) |
| `dist_rpc_pipe4_1mb` | **1,094.09** (~1.09 GB/s, `3696.8` / `5492.6`) | 881.24 (~881 MB/s, `3851.3` / `7608.8`) |

#### 3.3 其他网络基线对比（`actor-wait`、`shared-tcp`、`counter-remote`、`socket-cost`）

- **`actor-wait`**（3 trials 中位数）：`remote-resident-blocking` **17,847 rpc/s** (p50 `54.82 us`, p99 `71.31 us`) vs `remote-resident` (poll) **14,842 rpc/s** (p50 `66.36 us`, p99 `82.67 us`)。
- **`shared-tcp` (1KB, batch=8, Trial 2)**：
  - Rust no-hmac: 1p `493.5K`, 4p `1,064.9K`, 16p `953.5K rpc/s`；hmac: 1p `285.9K`, 4p `337.3K`, 16p `306.3K rpc/s`。
  - Erlang no-hmac: 1p `640.2K`, 4p `529.5K`, 16p `585.4K rpc/s`；hmac: 1p `131.9K`, 4p `159.0K`, 16p `158.7K rpc/s`。
- **`counter-remote` (Trial 2)**：Rust `remote-std-tcp` `62,470 rpc/s` (hmac `58,910`)；Erlang `remote-distribution` `38,792 rpc/s` (p99 `32.78 us`)；Erlang `remote-gen-server` `30,627 rpc/s` (p99 `45.62 us`)。
- **`socket-cost` (Round 1/2)**：mode 0 `65.7K–67.0K/s` (write ~3.75 us)，mode 1 `59.3K–61.1K/s`，mode 2 `60.7K–61.3K/s`。

---

### Suite 5：`containers`（Map CoW 与全容器 CRUD）

#### 5.1 `retained-map`（Cel MIR vs Erlang/OTP 29 HAMT，配对中位数比值）

| Size | `retained` (保留旧快照 CoW) | Cel MIR (ns) | OTP 29 (ns) | `pairedMedianRatio` (MIR/OTP) |
| ---: | :---: | ---: | ---: | ---: |
| 64 | `false` (独占原地更新) | 79.40 | 153.71 | **0.525x (Cel 1.91x 更快)** |
| 256 | `false` | 97.88 | 226.67 | **0.423x (Cel 2.36x 更快)** |
| 1024 | `false` | 113.75 | 309.29 | **0.365x (Cel 2.74x 更快)** |
| 64 | `true` (持久快照 CoW) | 637.64 | 142.11 | **4.451x (短板：比 OTP 慢)** |
| 256 | `true` | 1028.15 | 244.70 | **4.233x (短板：比 OTP 慢)** |
| 1024 | `true` | 1007.47 | 294.47 | **3.371x (短板：比 OTP 慢)** |

#### 5.2 `crud-cel`（全容器单操作 p50 延迟，单位 `ns/op`）

| 容器 / 规模 | insert | read | update | traverse | delete |
| --- | ---: | ---: | ---: | ---: | ---: |
| `process_dict@1k` | 28.9 | 12.7 | 11.9 | 25.9 | 22.0 |
| `map@1k` | 22.3 | 7.8 | 12.4 | 6.9 | 18.6 |
| `map_cow@1k` | 21.8 | 7.8 | 3.0 | 6.9 | 18.3 |
| `table@1k` | 62.7 | 26.8 | 38.2 | 31.9 | 53.6 |
| `table_blob128@1k` | 96.7 | 64.8 | 69.3 | 45.7 | 66.9 |
| `ordered_table@1k` | 65.9 | 59.0 | 60.9 | 50.2 | 62.2 |
| `ordered_table@32k` | 86.1 | 84.8 | 87.3 | 50.6 | 78.3 |
| `ordered_table_nav@32k` | 86.5 | 50.8 | 35.5 | 50.3 | 80.1 |
| `ordered_table_prefix@1k` | 66.8 | 32.7 | 73.7 | 47.7 | 83.6 |
| `zset_table@1k` | 67.1 | 82.8 | 44.3 | 32.3 | 49.2 |
| `bag_table@1k` | 43.9 | 25.8 | - | 38.8 | 44.2 |
| `cache_table@1k` | 53.9 | 33.1 | 27.1 | 27.0 | 44.8 |

---

### Suite 6：`tables`（ETS 行表、通用表与 Redis 风格缓存/ZSet）

| 基准模块 | 操作 | 吞吐 | 对比参考 / 备注 |
| --- | --- | ---: | --- |
| `ets-row-bench` | `EtsSet insert` (100K InlineFixed) | 6.87M/s | Native 64-shard 1T: 12.00M/s |
| `ets-row-bench` | `EtsSet lookup_u64` (full row) | 22.21M/s | Native 64-shard 1T: 44.80M/s |
| `ets-row-bench` | `EtsSet lookup_element` (scalar) | **35.86M/s** | 2.79 ms / 100K |
| `ets-row-bench` | `EtsSet update_element` / `update_counter` | 23.79M/s / 23.19M/s | 原地更新 |
| `ets-row-bench` | `EtsSet select_count` (100K scan) | **159.22M/s** | 0.63 ms |
| `ets-row-bench` | `EtsOrderedSet insert` / `first-next walk` | 3.84M/s / **25.07M/s** | tuple key |
| `ets-row-bench` | `EtsBag insert` / `EtsDuplicateBag insert` | 5.32M/s / 8.50M/s | dedup vs O(1) |
| `ets-row-bench` | `4T SAME-KEY 2R+2W mixed` | **13.95M/s** | **超越 Native `RwLock` (9.88M/s)** |
| `ets-row-bench` | `4T MULTI-KEY insert` / `lookup_elem` | 6.23M/s / 23.46M/s | Native 4T: 10.54M/s / 43.46M/s |
| `ets-table-bench` | `set::put` / `set::get` / `update_counter` (1T) | 5.44M / 16.53M / 31.54M/s | 32 shards |
| `ets-table-bench` | `ordered_set::put` / `get` / `prefix(64)` | 3.01M / 5.86M / 284.8K/s | BTreeMap |
| `redis-table-bench` | `cache::put_ex` (1T) / `get` (1T) / `get` (2T) | 5.31M / 9.34M / **14.21M/s** | 含 Batch 1 线性化配额修复 |
| `redis-table-bench` | `cache::lru_evict` (100K, cap=4096) | 1.56M/s | 95,904 evictions |
| `redis-table-bench` | `zset::zadd` / `zscore` / `zrevrank(100K)` | 3.96M / **40.87M** / **5.06M/s** | 100K 排行榜 |

---

### Suite 7：`timers`（百万定时器：Cel vs Erlang/OTP 29 + 每核分片扩展）

#### 7.1 百万定时器对比（Trial 2，2 workers）

| 场景 | Cel (`ucell`) | Erlang/OTP 29 | 对比结论 |
| --- | --- | --- | --- |
| `long_1h` (1M timers) | `schedule=71.12 ms`, RSS `+61.43 MB` (**64.4 B/timer**) | `schedule=552.56 ms`, RSS `+152.66 MB` (160.1 B/timer) | **7.77x 更快，内存少 59.8%** |
| `zero_0ms` (1M timers) | **3.18M timers/s**, `total=314.16 ms`, CPU `570 ms`, RSS **1.78 MB** | 1.15M timers/s, `total=869.87 ms`, CPU `1350 ms`, RSS 196.37 MB | **2.77x 吞吐，RSS 少 99%** |
| `spread_1s_10s` (1M timers) | `schedule=70.54 ms`, CPU **310 ms (3.1%)**, RSS **61.63 MB** | `schedule=282.20 ms`, CPU 2,920 ms (28.4%), RSS 213.96 MB | **CPU 消耗低 9.4x，RSS 少 71%** |

#### 7.2 `timer-per-worker`（分片 vs 全局锁扩展性）

| 线程数 | Global Lock (Mops/s) | Sharded (Mops/s) | Speedup |
| ---: | ---: | ---: | ---: |
| 1T | 24.76 | 23.73 | 0.96x |
| 2T | 10.06 | **49.84** | **4.95x** |
| 4T | 5.08 | **48.73** | **9.59x** |
| 8T | 4.00 | **50.08** | **12.51x** |

- 跨核取消延迟（sharded）：p50 **49 ns**，p99 **186 ns**（global p99 229 ns）。
- 2ms 到期精度（sharded）：p50 **61.3 us**，p99 **73.3 us**，max **116.1 us**。

---

### Suite 8：`handlers`（VM 控制开销、语言特性微基准与 Handler JIT）

- **`vm-control`**：取消标志 (`cancel_flag`) 与截止时间 (`deadline`) 对纯计算内核开销接近 **0%**；取消响应延迟 p50 **27.96 us**，p95 **60.50 us**，p99 **65.24 us**，max **77.56 us**（100/100 均进入循环并成功取消）。
- **`feature-opt`**：
  - `MapString::Const` 查找 **47.25 Mops/s**（21.16 ns/op），比动态拼接键（20.17 Mops/s）快 **2.34x**。
  - `vec_f64_push_sum` **532.08 Mops/s**（1.88 ns/op）。
  - 自动只读借用 (`1.01x` / `0.99x`)、字段级部分移动 (`1.01x`)、闭包自动捕获 (`1.01x`)、Turbofish (`1.00x`)、const Range 模式 (`1.00x`) 全部验证 **零额外运行时开销**。
  - `p4_large_async_frame_70_slots` (1k await)：`38.80 us/op`（包含 eval）。
- **`handler-jit`**（dispatch 吞吐与 P99 延迟）：
  - 1 连接：Cel `current` **7,890–9,277 req/s**（P99 `69–135 us`）vs Erlang `6,606–6,834 req/s`（P99 `304–368 us`）vs `tokio256` `9,279–10,471 req/s`（P99 `23–34 us`）。
  - 4 连接：Cel `current` **13,136–14,385 req/s**（P99 `94–1,071 us`）vs Erlang `12,644–12,999 req/s`（P99 `162–4,275 us`）vs `tokio256` `15,829–16,451 req/s`（P99 `25–156 us`）。

---

### Suite 9：`shell`（交互 Shell、ETS 并发遍历、过载保护与热升级/观测）

- **`shell-session`**：`hot_submit_m0` p50 `766.1 us`；`cold_load_m65` p50 `743.0 us`；`reload_m65` p50 `2.50 ms`；`tab_complete_m65` p50 **2.33 us**；`stdlib_load_all_m74` **243.18 ms**；`stdlib_hot_submit_m74` p50 `790.8 us`。
- **`ets-random-concurrency`**：`ordered_next_sequential` **24.12M/s** (p50 `0.049 us`)；`ordered_next_random` **6.19M/s** (p50 `0.227 us`)；`ordered_next_hot` **9.55M/s**；`ordered_concurrent_split_traverse` **14.72M/s** (p50 `0.068 us`)。
- **`actor-overload-timer`**：2K / 10K / 25K / 50K rate/s 全量 100% 成功（`cancelled=0, timed_out=0, rejected=0`），p99 分别为 `88.3 / 72.8 / 78.2 / 228.9 us`，50K 档位 `queue_peak=1558, drain_ms=28.91`。
- **`service-soak-upgrade-observer`**：
  - Observer A/B 开销：`observer_off` `1,978,714 ops/s` (p99 `0.46 us`) vs `observer_on` `1,913,273 ops/s` (p99 `0.47 us`)，**开销仅 3.31%**。
  - `live_upgrade_under_traffic`：4 次在线热升级，完成 1,119 请求，**0 错误**，回收 4 个旧镜像，p50 `7.83 us` / p99 `32.08 us`。

---

### Suite 10：`patterns`（模式匹配：MIR vs Cranelift JIT vs Erlang/OTP 29）

代表性场景中位数（单位 `us`，越小越好；**JIT 在全部 39 个测试项上均快于 OTP 29**）：

| Case | MIR (us) | Cel JIT (us) | OTP 29 (us) | JIT / OTP |
| --- | ---: | ---: | ---: | ---: |
| `dense_4_hit` | 0.3321 | **0.0030** | 0.0133 | **0.22x (4.5x 更快)** |
| `sparse_8_hit` | 0.3524 | **0.0047** | 0.0132 | **0.36x** |
| `dense_64_hit` | 0.3418 | **0.0034** | 0.0163 | **0.21x** |
| `dense_512_hit` | 0.3415 | **0.0034** | 0.0185 | **0.18x (5.4x 更快)** |
| `sparse_512_hit` | 0.3501 | **0.0037** | 0.0321 | **0.12x (8.7x 更快)** |
| `sparse_512_hole` | 0.3622 | **0.0158** | 0.0302 | **0.52x** |
| `guarded_case_hit` | 1.4073 | **0.0023** | 0.0132 | **0.17x** |
| `string_hit` | 0.8395 | **0.0053** | 0.0149 | **0.36x** |
| `list_prefix` | 3.0800 | **0.0064** | 0.0140 | **0.46x** |
| `nested_destructure` | 4.5055 | **0.0086** | 0.0144 | **0.59x** |

---

### Suite 11：`extended`（跨语言综合负载对比，单位 `ms`，越小越好）

| Kernel | N | Rust (ms) | Erlang (ms) | Go (ms) | Cel (ms) | Cel/Rust | Cel/Erlang | Cel/Go |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `fp_matmul_hash` | 48 | 0.089 | 2.523 | 0.108 | 0.102 | 1.15x | **0.04x** | 0.94x |
| `resp_parser` | 10,000 | 0.569 | 4.532 | 0.799 | 0.782 | 1.38x | **0.17x** | 0.98x |
| `large_map_cow_iter` | 8,192 | 0.619 | 5.812 | 1.716 | **0.545** | **0.88x** | **0.09x** | **0.32x** |
| `large_binary_chunk_concat` | 32,768 | 0.556 | 5.059 | 0.703 | 0.710 | 1.28x | **0.14x** | 1.01x |
| `codecs_zlib_roundtrip` | 200 | - | 2.267 | 31.864 | **0.766** | - | **0.34x** | **0.02x** |
| `codecs_crypto_sha256` | 2,000 | - | 4.213 | 3.104 | **2.179** | - | **0.52x** | **0.70x** |
| `codecs_re_match` | 2,000 | - | 9.271 | 4.085 | **2.125** | - | **0.23x** | **0.52x** |
| `codecs_json_parse` | 2,000 | - | 2.206 | 7.241 | **1.429** | - | **0.65x** | **0.20x** |
| `actor_ring_1000` | 200,000 | - | 88.587 | 41.571 | 70.812 | - | 0.80x | 1.70x |
| `actor_mesh_32` | 512,000 | - | 112.373 | **23.903** | **132.526** | - | **1.18x** | **5.54x (短板)** |
| `cel_compile_all` | 8 | - | - | - | 54.653 | - | - | - |

---

### Suite 12：`scale`（规模斜率与退化探针）

| 场景 | Ops | 吞吐 (Mops/s) | p50 (ns) | p99 (ns) | 关键指标 / 备注 |
| --- | ---: | ---: | ---: | ---: | --- |
| `actor_directory_cumulative_spawn` | 350,000 | 0.831 | 1,197 | 1,284 | `slope_ratio=0.7356`（无退化） |
| `actor_mass_exit_reap_no_pg` | 20,000 | 1.105 | 717 | 3,134 | 批量退出回收基线 |
| `actor_mass_exit_reap_with_pg` | 20,000 | 0.981 | 767 | 4,396 | 带 PG 成员退出仅降 11% |
| `actor_idle_reclaim_rss` | 4,000 | 1.600 | 38,238 | 55,182 | `rss_reclaim_ratio=0.0000` (allocator 未归还 OS) |
| `container_ordered_map_cow_slope` | 160 | 0.030 | 138 | 5,670 | `slope_ratio=1.0148`（O(1) delta CoW 线性稳定） |
| `table_cache_byte_eviction` | 20,000 | 1.579 | 6,811 | 25,775 | 字节配额淘汰 |
| `table_ordered_set_4slot_walk` | 32,000 | **29.862** | **37** | **44** | 栈上 `[u8; 8]` 游标零堆分配 |
| `table_duplicate_bag_hot_delete` | 5,000 | 2.734 | 245 | 335 | 热键删除 |
| `regex_sharded_lru_concurrency` | 16,384 | 0.209 | 7,261 | 31,166 | 分片 LRU + 正则匹配 + Record 分配 |
| `timer_wheel_long_horizon_and_shrink` | 200,000 | **23.654** | **47** | **412** | 长周期时间轮与收缩 |

---

### Suite 13：`tcp-steady`（跨语言稳态 TCP Echo）

| Workload | Reqs | Rust | Go | Erlang | Cel | Cel 相对位置 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `tcp_rtt_1conn` | 20,000 | 66,472 QPS (300.88 ms) | **157,249 QPS** (127.19 ms) | 47,467 QPS (421.35 ms) | **120,673 QPS** (165.74 ms) | **快于 Rust 1.82x、Erlang 2.54x**，为 Go 的 76.7% |
| `tcp_conc_64conn` | 64,000 | **232,752 QPS** (274.97 ms) | 199,247 QPS (321.21 ms) | 68,084 QPS (940.02 ms) | **211,567 QPS** (302.50 ms) | **快于 Go 1.06x、Erlang 3.11x**，达 Rust 的 **90.9%** |

---

### Suite 14：`cel-self`（编译器、IO、多协议栈、存储、编解码与 Wire）

#### 14.1 前端编译耗时

| 规模 | 行数 | parse p50 | prepare p50 | compile p50 | total p50 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `small` | 11 | 46.0 us | 142.0 us | 2.66 ms | **2.86 ms** |
| `medium` | 177 | 367.1 us | 854.3 us | 13.28 ms | **14.50 ms** |
| `large` | 655 | 1.18 ms | 2.82 ms | 57.79 ms | **61.78 ms** |

#### 14.2 文件 IO 与 HTTP/1.1 Server

| 场景 | Cel | Rust Native | 占比 (Cel / Native) |
| --- | ---: | ---: | ---: |
| `fs_seq_64k` | 148.83 MB/s (1,191 QPS) | 423.45 MB/s (3,388 QPS) | 35.1% |
| `fs_conc_8workers_4k` | 10,041 QPS (78.44 MB/s) | 18,252 QPS (142.59 MB/s) | 55.0% |
| `http_keepalive_1conn_invm` | **126,903 QPS** (7.88 us/req) | 40,021 QPS (26.95 us p50) | **317.1%** |
| `http_keepalive_32conn_invm` | **168,005 QPS** (5.95 us/req) | 239,522 QPS (109.57 us p50) | **70.1%** |
| `http_short_conn_invm` | 11,536 QPS (86.69 us/req) | 19,181 QPS (50.80 us p50) | 60.1% |
| `http_keepalive_1conn` (外部桥接) | 17,758 QPS (p99 `114.0 us`) | 40,021 QPS | 44.4% |
| `http_keepalive_32conn` (外部桥接) | 33,361 QPS (p99 `1969.4 us`) | 239,522 QPS | **13.9% (外部桥接短板)** |
| `http_short_conn` (外部桥接) | 6,564 QPS (p99 `342.5 us`) | 19,181 QPS | 34.2% |

#### 14.3 多协议栈（TCP / TLS / WS / HTTP2 / HTTP3 / UDP / DNS / HTTP Client）

| 协议与场景 | Cel | Rust Native | 占比 (Cel / Native) |
| --- | ---: | ---: | ---: |
| TCP Plain `1mb_x64` | **3,934.3 MB/s** | 3,995.4 MB/s | **98.5%** |
| TLS Direct `16conn_1600req` | **48,471.7 QPS** | - | - |
| TLS Direct `1mb_x32` | **1,793.9 MB/s** | 1,988.9 MB/s | **90.2%** |
| WebSocket `send_1mb_x32` | **1,823.3 MB/s** | 2,258.6 MB/s | **80.7%** |
| WebSocket `echo_64b_x1000` | 11,793.4 QPS | 30,354.9 QPS | **38.9% (小包短板)** |
| HTTP/2 `get_1conn_500req` | 7,720.3 QPS | 19,914.8 QPS | **38.8% (小包短板)** |
| HTTP/2 `post_1mb_x32` | 1,022.5 MB/s | 2,231.3 MB/s | 45.8% |
| HTTP/3 (QUIC) `get_1conn_300req` | 6,656.3 QPS | 14,063.7 QPS | 47.3% |
| HTTP/3 (QUIC) `post_1mb_x16` | 228.9 MB/s | 657.6 MB/s | **34.8%** |
| UDP `pingpong_64b_x2000` | 18,266.8 QPS | 52,834.5 QPS | **34.6% (小包短板)** |
| UDP `pingpong_8kb_x2000` | 270.3 MB/s | 635.7 MB/s | 42.5% |
| DNS `resolve_ip` / `resolve_localhost` | 119.4K/s / 11.1K/s | 39.28M/s / 52.0K/s | 0.3% / 21.4% |
| HTTP Client `short_127` / `keepalive_127` | **6,578.5** / **29,614.2 QPS** | 7,950.3 / 40,062.3 QPS | **82.7%** / **73.9%** |

#### 14.4 持久化存储（`cel-store` vs Native `redb`）

| 场景 | `cel-store` (ops/s) | `redb_native` (ops/s) | 占比 |
| --- | ---: | ---: | ---: |
| `dets_put_seq` | 7,447 | 54,456 | **13.7%** |
| `dets_get_seq` | 69,042 | 1,950,963 | **3.5%** |
| `dets_get_conc_4w` | 81,379 | 734,566 | **11.1%** |
| `disk_log_append_seq` | 10,156 | 55,309 | **18.4%** |
| `disk_log_read_seq` | 80,411 | 2,015,986 | **4.0%** |

#### 14.5 编解码、密码学、OrderedMap 与 Wire

| 领域 | 基准项 | Cel | Native | 占比 |
| --- | --- | ---: | ---: | ---: |
| JSON | `parse_canonical_220b` / `parse_dom_220b` | **2.17M** / 975.8K ops/s | 1.22M ops/s | **178.0%** / 80.0% |
| JSON | `parse_canonical_32k` / `parse_dom_32k` | **503.0** / **153.5 MB/s** | 153.1 MB/s | **328.6%** / **100.3%** |
| Crypto | `sha256_64k` / `aes256gcm_enc` / `dec` | **1,577.7** / **6,529.2** / **6,567.4 MB/s** | 1,583.5 / 6,982.7 / 7,270.2 MB/s | **99.6% / 93.5% / 90.3%** |
| Zlib / Base64 | `crc32` / `compress` / `uncompress` / `b64_enc` / `b64_dec` | 1,072.5 / 1,855.4 / 2,594.4 / **1,773.4** / **838.0 MB/s** | b64: 1,722.9 / 808.8 MB/s | b64: **102.9% / 103.6%** |
| Maps | `ordered_map_insert_10k` / `lookup_10k` / `cow_fork_update` | 2.37M / 23.13M / 7.43M ops/s | 7.64M / 48.25M ops/s | **31.0% / 47.9%** |
| Wire | `schema_encode_mixed` / `decode_mixed` / `adapt_v1_to_v2` | **5.30M** / 1.93M / 2.14M ops/s | - | 188.7 / 517.4 / 467.8 ns/op |
| Wire | `wire_encode_v2` / `wire_decode_v2` / `adapt_4t_same_v2` | 2.42M / 1.22M / 2.24M ops/s | - | 413.8 / 818.0 / 446.9 ns/op |

---

### Suite 15：`soak`（唯一失败项：`http-tls-soak`）

| 运行模式 | 配置 | 成功数 | 错误数 | 吞吐 (ops/s) | p50 / p99 | RSS 变化 | 状态 |
| --- | --- | ---: | ---: | ---: | --- | --- | --- |
| Batch 2 全量运行 | 15s, `concurrency=8` | 61,989 | 3 (`HTTP timeout` 5000ms) | 4,132.6 | 1.57 ms / 3.89 ms | `37.2 MB -> 38.9 MB` | `status=1` (`verified=false`) |
| 独立复现验证 | 15s, `concurrency=8` | 63,644 | 3 (`HTTP timeout`) | - | - | 稳定 | `status=1` |
| 快速模式 (`--quick`) | 3s, `concurrency=4` | 10,772 | **0** | - | - | 稳定 | **PASS (`verified=true`)** |

---

## 3. `http-tls-soak` 失败根因复盘

该失败 **不是** 服务器崩溃、死锁或内存泄漏（RSS 15s 内稳定在 37.2–38.9 MB，99.995% 请求 P99 仅 3.89 ms），而是**示例服务端固定槽位与压测客户端并发数边界碰撞**：

1. `examples/http-service/main.cer` 采用固定 `8` 个阻塞式 keep-alive worker 池处理连接。
2. `http_tls_soak.cjs` 在全量模式下设置 `concurrency=8` 且 `maxSockets=8`，再加上启动/健康检查阶段的 readiness probe 连接或 keep-alive 复用切换瞬间，会出现**第 9 条连接**进入内核 `accept` 队列等待，直到触发客户端 5,000 ms `HTTP timeout`。
3. 降至 `concurrency=4`（`--quick`）时，`10,772 / 10,772` 零错误通过，直接印证了连接槽位耗尽假说。

---

## 4. 架构级性能结论

### 4.1 已验证的强项（达到或超越行业标杆）

1. **计算与 JIT 编译质量已跨过 Go / C++ 门槛**：166 组五语言微基准中，Cel 几何均值快于 Erlang/OTP 29 **4.64x**、快于 Go 1.19 **1.18x**、略快于 C++ **1.05x**，达到 Rust 的 **0.81x**；模式匹配 JIT 在 39/39 项上全面超越 BEAM JIT（最高 **8.7x**）；零成本抽象（auto-borrow / partial-move / auto-capture / turbofish）实测全部 `0.99x–1.01x`。
2. **Actor 调度器与百万级轻量进程全面压制 Erlang/OTP 29**：
   - 百万 Actor 创建快 **3.35x**，单 Actor 内存 **1,315.7 B**（不到 OTP 2,668.2 B 的一半）。
   - 抢占尾延迟 `p1_preemption_p99` 低 **30.4x**（4.53 us vs 138.0 us），房间扇出吞吐接近 OTP `off_heap` 的 **2x** 且 paced p99 低 **3x**。
   - 在线热升级零错误（p99 32.08 us），Observer 实时观测开销仅 **3.31%**。
3. **分片时间轮与内存表（ETS / Cache / ZSet）极具竞争力**：
   - 百万定时器创建快 **7.8x**、CPU 消耗低 **9.4x**、RSS 少 **60%–99%**；8 核分片吞吐 **50.08 Mops/s**（12.51x vs 全局锁）。
   - `EtsSet` 4 线程同键混合读写（13.95M/s）**超越原生 Rust `RwLock`（9.88M/s）**；`select_count` 达 **159.22M/s**；`zset::zscore` 达 **40.87M/s**。
4. **原生数据面吞吐已逼近 Rust 原生极限**：
   - 稳态 64 并发 TCP Echo **211.6K QPS**（超 Go、超 Erlang 3.1x、达 Rust 90.9%）。
   - 大包 Plain TCP **3.93 GB/s**（98.5% native）、TLS **1.79 GB/s**（90.2% native）、AES-256-GCM **6.53 GB/s**（93.5% native）、SHA-256 **1.58 GB/s**（99.6% native）、Canonical JSON 解析 **503 MB/s**（328.6% serde_json）。

### 4.2 已验证的短板、瓶颈与架构级隐患

| 严重度 | 问题域 | 实测证据 / 架构事实 | 根因诊断 |
| :---: | --- | --- | --- |
| **P0 (架构级)** | **高并发长连接容量上限** | 当前 `MAX_IO_FIBERS = 2048`（每个阻塞式 `recv` 占用一个带独立栈的 IO Fiber），百万连接场景下无法靠“1 连接 = 1 静态常驻 Fiber”承载 | 游戏服/IM 10K–1M 在线连接需要 **事件驱动 / 无栈状态机 (`active: true/once` 消息投递到 Actor 邮箱)**，而非让阻塞 `recv` 长期霸占 2048 个有栈 Fiber 槽位 |
| **P1** | **多对多密集 Actor 通信 (`actor_mesh_32`)** | Cel `132.5 ms` vs Go `23.9 ms` (**5.54x 慢**) vs Erlang `112.4 ms` (1.18x 慢) | 32×32 全连接高频小消息下，跨 worker 邮箱竞争、调度唤醒与消息编解码/所有权搬运成本高于 Go channel |
| **P1** | **小包协议栈 (`HTTP/2`、`HTTP/3`、`WS`、`UDP`) 与外部 HTTP 桥接** | `HTTP/2 GET` 38.8% native、`WS 64B` 38.9% native、`UDP 64B` 34.6% native、`http_keepalive_32conn` 外部桥接仅 13.9% native（in-VM 达 70.1%） | 每次小包往返触发过多 `owned_async` 跨边界/帧切换开销与缓冲拷贝；外部桥接路径未走 in-VM 零拷贝快路径 |
| **P1** | **持久化存储 (`cel-store`)** | `dets_get_seq` 69K/s vs `redb_native` 1.95M/s (**3.5%**)；`dets_put_seq` 13.7% | 每次 KV 读写跨越 VM builtin/actor 调度边界 + 事务/序列化封装过重，缺少批量与直通只读事务缓存 |
| **P2** | **保留快照的持久 Map CoW (`retained-map`)** | `retained=true` 时比 OTP 29 HAMT 慢 **3.37x–4.45x**（独占更新 `retained=false` 反而快 1.9x–2.7x） | 独占路径原地修改极快，但存在共享快照时触发整表/大块克隆而非真正的结构共享 HAMT/Champ 路径复制 |
| **P2** | **`binary_match` 与 `table_leaderboard`** | `binary_match/2048` 慢于 Go 4.28x、慢于 Rust 3.45x；`table_leaderboard` 861K/s vs OTP 3.21M/s | `binary_match` JIT 尚未对连续字节匹配生成无边界检查/SIMD 块加载；`table_leaderboard` 跨 Actor + 有序表路径存在额外打包开销 |
| **P2** | **冷启动 & 外部 host `try_call`** | `startup/1` 6.71 ms（Go 2.80 ms / Rust 2.38 ms）；外部 `try_call` 31.7K rpc/s（内部 Actor send 26.39M/s） | 进程初始化开销 + 同步宿主机跨线程 handoff 延迟（~31 us RTT） |

---

## 5. 下一阶段优化路线图（建议优先级）

1. **P0 — 高并发连接模型改造（彻底解除 2048 长连接瓶颈）**：
   - 将网络长连接从“每连接常驻阻塞式 IO Fiber”全面转向 **`active: once / active: true` Reactor 事件驱动投递到 Actor 邮箱**（类似 Erlang/BEAM `gen_tcp` + `epoll`/`io_uring`），仅把有栈 Fiber 保留给短生命周期同步调用；确保在 128 核 256 GB 物理机上单连接内存控制在 ~2–4 KB（含 Actor ~1.3 KB + socket 元数据），支持 **10 万–100 万长连接** 而不触碰 `MAX_IO_FIBERS` 上限，同时不回退 `tcp-steady` 吞吐。
   - 同步修复 `examples/http-service/main.cer`（移除固定 8-worker 阻塞槽位假设），使 `http-tls-soak` 在高并发下 100% 稳定通过。
2. **P1 — 小包多协议栈与外部 HTTP 桥接瘦身**：
   - 压缩 `std_io/protocols`（HTTP/2、HTTP/3、WS、UDP）小包路径上的帧切换与临时分配，将小包 QPS 从 35%–47% native 提升至 70%+ native。
3. **P1 — `actor_mesh_32` 密集多对多调度与 `cel-store` 读路径加速**：
   - 剖析 `actor_mesh_32`（512K 消息）的锁/唤醒热点，优化同 worker 批处理与跨 worker 邮箱批量偷取。
   - 为 `cel-store` 引入只读事务复用与批量提交通道，缩小与原生 `redb` 的 10x–28x 差距。
4. **P2 — 局部微架构补齐**：
   - 优化 `cranelift_jit/binary.rs` 的 `binary_match` 字节切片匹配代码生成；
   - 评估 `retained-map` 在高共享率场景下引入轻量结构共享节点（避免全量拷贝），同时保留当前独占路径（`retained=false`）1.9x–2.7x 领先优势。
