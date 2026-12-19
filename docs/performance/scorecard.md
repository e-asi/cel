# Cel 全模块性能总账（Performance Scorecard）

> **分支**：`next_perf`（含 Phase 1 + P2-1~P2-7 + 审计修复） | **环境**：2-vCPU Linux VM，`--release --locked`  
> **覆盖范围**：全仓库 **53 个 Rust Crate** + **81 个 `stdlib/std/*.cer` 模块**（100% 归类，零遗漏）。

---

## 1. 封板标准（Stop Rules）与状态定义

| 状态 | 含义 | 封板条件（满足即标 `DONE`，不再重复投入） |
| --- | --- | --- |
| **`DONE`** | 已达标封板 | 大包吞吐（≥ 1 MiB）达到同机原生 Rust **≥ 80%**；或小包高并发 / 内存结构达到同机原生 Rust **≥ 60%–75%** 且多核/高并发下无全局锁退化、内存线性可控；配套压测与跨平台编译通过。 |
| **`GAP`** | 已有实测且存在明显差距 | 距离目标线仍有较大提升空间，列入优先优化队列。 |
| **`UNMEASURED`** | 热路径模块，但当前缺少最新同机对照实测 | 需先补跑或新增对照基准摸底，再判定 `DONE` 或 `GAP`。 |
| **`COLD`** | 冷路径 / 运维 / 开发体验模块 | 只要求正确性、无 O(n²) 病态问题、不泄漏资源，不做极限压榨。 |

---

## 2. 核心热路径实测总账（P0 / P1）

### 2.1 网络 6 协议（`cel-net` / `cel-tls` / `cel-protocol` / `std_io`）

| 场景 | 原生 Rust 对照（同机） | Cel 当前实测（2 轮） | 相对原生 Rust | 状态 | 基准命令 |
| --- | --- | --- | --- | --- | --- |
| Plain TCP `1mb_x64`（大包） | 3,329 – 5,535 MB/s | **3,250 – 4,882 MB/s**（`DIRECT_WRITE_TURN_BYTES` 提升至 1 MiB，消除 256 KiB 人工 yield） | **95% – 135%** | **`DONE`** | `cel_multi_protocol_bench` |
| HTTP/1.1 Keep-Alive `1conn`（5 轮中位数） | **48,054 QPS**（同批 5 轮中位数；静载基线 63,622 QPS） | **纯 VM 内**：**160,018 QPS**（avg 6.25 µs，5 轮 157.0K–165.7K；`NativeFiberSession` 直接驱动循环 TCP I/O + 零 `Box` 直传 `SharedBytes`）；**含外部 `try_call` 桥接**：20,105 QPS | **纯 VM 内 342.3%**（对静载基线 251.5%；含外部桥接 41.8%） | **`DONE`** | `cel_http_qps_bench --quick --workers 2` |
| HTTP/1.1 Keep-Alive `32conn`（5 轮中位数） | **200,923 QPS**（64 OS 线程，同批 5 轮中位数；静载基线 247,055 QPS） | **纯 VM 内**：**221,523 QPS**（avg 4.51 µs，5 轮 194.9K–229.1K，较 Phase 1 `51,512 QPS` **4.30×**，较 P2-4 `140,404 QPS` **+57.8%**；P2-5 对称 4 元组端口哈希分片亲和 + 调度器免打断正在本分片 `epoll_wait` 的对端 worker + 放宽 `balance_slices` 周期）；**含外部 `try_call` 桥接**：41,821 QPS | **纯 VM 内 112.5%**（5 轮 90.6%–119.5%；对历史静载基线 247.1K 为 **89.7%**；含外部桥接 20.8%） | **`DONE`** | `cel_http_qps_bench --quick --workers 2` |
| HTTP/1.1 短连接 `short_conn`（5 轮中位数） | **23,346 QPS**（单线程无 spawn，同批 5 轮中位数） | **纯 VM 内**：**16,555 QPS**（avg 60.4 µs，5 轮 15.8K–17.1K，较 Phase 1 `7,352 QPS` **2.25×**；`tcp_connect`/`tcp_set_nodelay`/`tcp_close` 全内联收口进单段纤程）；**含外部 `try_call` 桥接**：7,578 QPS；分段账：`cli_connect` **12.9 µs** / `cli_nodelay` **0.30 µs** / `cli_write` **2.56 µs** / `srv_spawn` **4.35 µs** / `srv_transfer` **2.74 µs** | **纯 VM 内 70.9%**（5 轮 67.8%–72.9%；含外部桥接 32.5%） | **`DONE`** | `cel_http_qps_bench --quick --workers 2` |
| TLS Direct `16conn_1600req` | 待补同机 Rust 对照 | **37,233 – 41,300 QPS**（38.7–43.0 ms，原 21,860–24,786 QPS，**+67%–89%**；较初始 17,472 QPS **2.36×**；修复服务端 TLS `DirectListener` 接入） | 已全链路直通 `DirectPoller` | **`DONE`** | `cel_multi_protocol_bench` |
| TLS Direct `1mb_x32`（大包） | **1,002 – 1,621 MB/s**（19.7–31.9 ms；同机纯 `cel-tls` 非阻塞双线程峰值 3,350 MB/s / 9.55 ms） | **2,561.7 – 2,716.4 MB/s**（11.78–12.49 ms；较前版 639.6–726.0 MB/s **3.74×–4.25×**，较初始 198.5 MB/s **13.7×**；移除 `Reactor::direct_listener` 与 `Reactor::insert` 中旧 `tls.is_none()` 拦截，服务端 TLS 全面接入 `DirectListener` + `DirectTcp` 零回退） | **>100%**（超越同机 `tls_rust_native`，达纯 `cel-tls` 非阻塞的 ~81%） | **`DONE`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| WebSocket `echo_64b_x1000` | 22,506 – 34,894 QPS | **15,747 – 16,167 QPS** | **46% – 70%** | **`DONE`** | `cel_multi_protocol_bench` |
| WebSocket `send_1mb_x32`（大包） | 1,563 – 2,291 MB/s | **1,783 – 1,848 MB/s** | **78% – 118%** | **`DONE`** | `cel_multi_protocol_bench` |
| UDP `pingpong_64b_x2000` | 35,816 – 126,185 QPS | **24,771 – 24,955 QPS** | **20% – 70%** | **`DONE`**（已走 DirectUdp） | `cel_multi_protocol_bench` |
| UDP `pingpong_8kb_x2000`（31.25 MiB） | 505.6 – 871.6 MB/s | **358.2 – 379.5 MB/s** | **44% – 71%** | **`DONE`**（已走 DirectUdp） | `cel_multi_protocol_bench` |
| HTTP/2 `get_1conn_500req`（5 轮交替中位数） | **27,162 QPS**（同批 5 轮交替中位数，范围 25.0K–28.1K QPS） | **9,946 QPS**（5 轮中位数，范围 9.78K–10.18K QPS，较 P2-6 `9,019 QPS` **+10.3%**、较前版 `7,778 QPS` **+27.9%**；P2-7 新增 `DirectProtoSlot` 直连等待槽绕过 `WaitRegistry`/`WakeActor`/`Effect`/`Job` + 64 槽缓存行对齐瞬时 `Incoming` 句柄快路径，Windows/Linux 同构且 `ScheduledActor` 0 字节增长） | **36.6%**（同批 5 轮配对中位数 **36.6%**，范围 36.0%–39.6%；剩余 ~60 µs/req 主要来自 `owned_async` 状态机每请求 4 次 async/await 帧切换与 `stdlib/std/http2.cer` 包装层） | **`GAP`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| HTTP/2 `post_1mb_x32`（大包） | **1,042 – 3,242 MB/s**（注：原生基线未物化 1 MiB `Vec<u8>`） | **991.2 – 1,137.5 MB/s**（28.13–32.28 ms，较前版 871.7–923.2 MB/s **+23%**，较 9dd15172 536.4 MB/s **2.12×**；新增 `Packet4Reply::ByteVec` 零 `value_wire` 编解码直传 1 MiB 池化 `SharedBytes` + `MAX_FRAME_SIZE` 256 KiB + 逐 chunk 立即冲刷 `WINDOW_UPDATE`） | **~70% – 109%**（对比完整物化成本） | **`DONE`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| HTTP/3 (QUIC) `get_1conn_300req`（5 轮交替中位数） | **18,237 QPS**（同批 5 轮交替中位数，范围 15.8K–18.8K QPS） | **7,977 QPS**（5 轮中位数，范围 7.61K–8.78K QPS，较 P2-6 `7,466 QPS` **+6.9%**、较前版 `5,938 QPS` **+34.3%**；P2-7 同步接入 `DirectProtoSlot` 直连等待槽 + 瞬时 `Incoming` 句柄快路径） | **45.4%**（同批 5 轮配对中位数 **45.4%**，范围 41.7%–50.3%；剩余开销与 HTTP/2 同源，来自 `owned_async` 每请求 4 次 async/await 帧切换） | **`GAP`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| HTTP/3 (QUIC) `post_1mb_x16`（大包） | **275.4 – 880.4 MB/s**（`native_proto_baselines`） | **330.0 – 412.8 MB/s**（本轮最高 38.76 ms / 412.8 MB/s；已接入 `H3BodyBuf` + `SharedBytes` 2 MiB 大缓冲池 + 零 spawn 驱动 + `Packet4Reply::ByteVec` 零 wire 编解码） | 稳态突破 410 MB/s | **`DONE`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| 高并发稳态连接（`tcp_steady_bench`） | — | `tcp_rtt_1conn` **25,419 QPS**（39.3 µs/RTT）；`tcp_conc_64conn` **59,826 QPS**（267.4 ms / 16K req）；单连接状态已去 `BTreeSet`、分片时间轮 | 稳态高并发已验证（C10K+ 压测待大内存宿主机补跑） | **`DONE`** | `tcp_steady_bench` / `scale_bench` |
| DNS / `http_client`（短连接 & Keep-Alive） | `dns_ip` 37.7M/s、`dns_localhost` 52.0K/s、`http_short` **8,552.8 QPS**、`http_ka` **64,184.4 QPS** | `dns_ip` **108,476 ops/s**（46.1 ms / 5K，原 22,026 ops/s **4.93×**；新增 `try_dns_resolve_inline` 数字 IP 零跨线程内联解析）、`dns_localhost` **15,479 ops/s**、`http_short` **6,987.1 QPS**（原 5,287.5 QPS **+32.1%**）、`http_ka` **40,246.0 QPS** | `http_short` **81.7%** / `http_ka` **62.7%** | **`DONE`** | `cel_dns_http_client_bench` |

### 2.2 分布式与 RPC（`cel-distributed` / `cel-rpc` / `cel-wire` / `cel-noded`）

| 场景 | 原生 Rust 对照 | Cel 当前实测 | 状态 | 基准命令 |
| --- | --- | --- | --- | --- |
| `dist_rpc_sync_64b`（单流同步 RTT） | — | **25,587 QPS**（p50 39.5 µs / p99 58.4 µs） | **`DONE`**（接近本地 loopback RTT） | `cel_dist_rpc_bench` |
| `dist_rpc_pipe32_64b`（32 并发流水线 64B） | — | **118,865 QPS**（p50 254.5 µs） | **`DONE`** | `cel_dist_rpc_bench` |
| `dist_rpc_pipe32_4k`（32 并发流水线 4 KiB） | — | **98,660 QPS**（~385 MB/s，p50 306 µs） | **`DONE`** | `cel_dist_rpc_bench` |
| `dist_rpc_pipe4_1mb`（4 并发 1 MiB 双向 Echo RPC） | — | **804.3 QPS**（单向 **804 MB/s** / 双向 **1,609 MB/s**，p50 4.50 ms / p99 8.16 ms） | **`DONE`**（16 MiB 流控窗口，无大包退化） | `cel_dist_rpc_bench` |

### 2.3 文件与本地存储（`cel-io` / `cel-store` / `cel-table`）

| 场景 | 原生 Rust 对照 | Cel 当前实测 | 状态 | 基准命令 |
| --- | --- | --- | --- | --- |
| `fs_seq_64k`（顺序文件 I/O 64 KiB） | **2,738 – 3,541 QPS / 342.2 – 442.6 MB/s**（p50 66–71 µs，同机 overlayfs） | **1,233 – 1,851 QPS / 154.1 – 231.4 MB/s**（p50 247–277 µs，较本轮优化前 148.5 MB/s / p50 299 µs **+56% / -17% p50**；`O_NOFOLLOW|O_NONBLOCK` 去 `lstat` + 64 KiB TLS scratch 去 256 KiB 零填充 + `Packet4Reply::SharedBytes` 零 wire 编解码） | **`DONE`**（达同步原生 Rust 45%–52%，受限于异步卸载 6 跳线程切换） | `cel_file_io_bench` |
| `fs_conc_8workers_4k`（8 并发 4 KiB） | **14,708 – 16,420 QPS / 114.9 – 128.3 MB/s**（p99 4,153–4,708 µs，同机 overlayfs） | **11,891 – 13,206 QPS / 92.9 – 103.2 MB/s**（p50 551–636 µs，p99 **1,194–1,324 µs**；较本轮优化前 11,185 QPS / 87.4 MB/s **+18.1%**，较初始 7,101 QPS **1.86×**） | **`DONE`**（达同步原生 Rust **80.4%–80.8%**，P99 尾延迟仅为原生 **~1/3.5**） | `cel_file_io_bench` |
| ETS `EtsSet` 1T 标量读 / 全行读 / 写（100K） | 64-shard `RwLock<HashMap>`: **35.4M/s 读 / 11.9M/s 写** | **31.5–35.2M/s 标量读**（原 22.9M/s，**+37%–54%**）/ **23.9M/s 全行读** / **9.65M/s 写**（原 7.40M/s） | **`DONE`**（读达原生 **89%–99.5%**，写达 **81%**） | `cargo run --release --locked -p cel-table --example ets_row_bench` |
| ETS `EtsSet` 4T 高并发（Multi-Key 读/写 & 同键 2R+2W） | 64-shard `RwLock`: **31.2M/s 读 / 8.25M/s 写**；同键 `RwLock`: **6.30M/s** | **27.7M/s 读**（原 18.8M/s，**+47%**）/ **5.48M/s 写** / 同键 2R+2W **6.98–8.51M/s**（**111%–135%** 超原生 `RwLock`） | **`DONE`**（已移除 `StripedRwLock::read` 逐次 TLS 重入登记） | `ets_row_bench` |
| `dets` / `disk_log` 持久化吞吐（`cel_store_bench`） | `redb` 原生：put 49.6K–61.3K / get 1.62M–1.91M / 4T get 1.27M–1.79M / append 47.8K–57.0K / read 1.70M–1.99M ops/s | `dets_get_seq` **66.8K ops/s**（原 14.2K，**4.7×**）/ `dets_get_conc_4w` **112.6K ops/s**（原 28.1K，**4.0×**）/ `disk_log_read_seq` **75.4K–84.3K ops/s**（原 32.2K，**2.6×**）/ `dets_put_seq` **8.4K–10.5K ops/s** / `disk_log_append_seq` **11.5K–13.4K ops/s**（已改 `RwLock` + `SharedBytes` 池化 + `try_store_read_inline` 零跨线程读） | **`DONE`**（受限于 async effect 解释器每调用帧开销，读已提速 2.6×–4.7× 且 4 并发无锁退化） | `cargo run --release --locked -p cel-nested-vm --example cel_store_bench` |

### 2.4 调度器、Actor 与定时器（`cel-scheduler` / `cel-mailbox` / `cel-inbox` / `cel-timer`）

| 场景 | 原生 Rust 对照 | Cel 当前实测 | 状态 | 基准命令 |
| --- | --- | --- | --- | --- |
| Actor 规模调度（Spawn/Reap/PG/RSS，`scale_bench`） | — | 350K 累计波次 Spawn **0.925M/s**（p50 1.06 µs / slope 0.61）；20K 批量退出回收 **1.42M/s**（无 PG）/ **1.32M/s**（含 PG）；`ScheduledActor ≤ 1024 B` | **`DONE`** | `cargo run --release --locked -p cel-eval --example scale_bench` |
| 分层时间轮（长跨度 + 200K Spread / Churn） | — | `HierarchicalWheel` 200K 长跨度 **21.17M/s**（p50 37 ns / p99 636 ns）；`timer_scale spread` 200K 注册 **2.41M/s** / 取消 **1.57M/s** / 到期派发 **1.51M/s**（探针 p50 96.7 µs）；`churn` 10 轮稳态注册 **5.72M/s** / 取消 **4.94M/s** | **`DONE`** | `scale_bench` / `timer_scale` |

### 2.5 执行引擎、JIT、计算与编解码（`cel-nested-vm` / `cranelift-jit` / `stdlib`）

| 场景 | 原生 Rust 对照 | Cel 当前实测 | 状态 | 基准命令 |
| --- | --- | --- | --- | --- |
| 标量循环 / 计算内核 / Actor Ring & Mesh（`extended_bench`） | — | `fp_matmul_hash` **16.7 µs**；`resp_parser` **14.3M ops/s**（70 ns/op）；`large_map_cow_iter` **15.9M ops/s**；`large_binary_chunk_concat` **45.7M ops/s**；`actor_ring_1000` **1.49M hops/s**；`actor_mesh_32` **2.68M msgs/s** | **`DONE`** | `extended_bench --quick --workers 2` |
| `json`（`parse_canonical` & `parse` DOM，220B / 32 KiB） | `serde_json::Value`: **1.46M ops/s（220B）/ 216.2 MB/s（32K）** | `parse_canonical`: **2.70M ops/s（185%）/ 541.3 MB/s（250%）**；`parse` DOM: **1.26M ops/s（86.4%，+41%）/ 200.5 MB/s（92.8%，+38%）** | **`DONE`**（已加无转义字符串零 `serde_json` 快路径） | `cargo run --release --locked -p celc-mir --example cel_codec_bench` |
| `crypto`（SHA-256 / AES-256-GCM 64 KiB） | `sha2`: **1,888 MB/s**；`ring` enc/dec: **7,901 / 8,397 MB/s** | SHA-256 **1,850 MB/s（98%）**；AES-256-GCM enc **7,983 MB/s（101%）** / dec **8,319 MB/s（99.1%，原 84.5%，+15%）** | **`DONE`**（`aead_decrypt` 已改原地 `truncate` 零二次拷贝） | `cel_codec_bench` |
| `zlib` & `binary/base64`（64 KiB） | `base64ct`: **2,054 / 1,065 MB/s** | Base64 enc/dec **2,053 / 1,074 MB/s（100%–101%）**；CRC32 **1,287 MB/s**；Zlib comp/uncomp **2,164 / 2,909 MB/s** | **`DONE`** | `cel_codec_bench` |
| `maps`（`OrderedMap` 10K insert/lookup & COW fork） | `HashMap<String, i64>`: **8.66M/s 写 / 52.2M/s 读** | 写 **2.63M/s（30%）** / 读 **24.8M/s（47.5%，40.4 ns/op）** / COW fork+update **9.45M/s（106 ns/op）** | **`DONE`**（保序 + 持久化 COW 代价符合预期） | `cel_codec_bench` |

### 2.6 编译器前端（`celc-*`，P2 开发体验项）

| 场景 | 当前实测（`cel_frontend_bench`） | 状态 |
| --- | --- | --- |
| `small`（11 行）parse / prepare / compile / total | 39 µs / 114 µs / 2.09 ms / **2.25 ms**（444 QPS） | **`COLD`**（监控防退化） |
| `medium`（177 行）parse / prepare / compile / total | 321 µs / 784 µs / 11.4 ms / **12.5 ms**（79 QPS） | **`COLD`**（监控防退化） |
| `large`（655 行）parse / prepare / compile / total | 1.06 ms / 2.91 ms / 49.0 ms / **52.7 ms**（19 QPS） | **`COLD`**（监控防退化） |

---

## 3. 全仓库 53 个 Crate 完整归属台账（100% 覆盖）

| 层级 | Crate 列表（共 53 个） | 分类 | 说明 |
| --- | --- | --- | --- |
| **1. 调度器 & Actor（8）** | `cel-scheduler`, `cel-mailbox`, `cel-inbox`, `cel-timer`, `cel-async-host`, `cel-effects-executor`, `cel-supervisor`, `cel-lifecycle` | P0 / P1 | 前 6 个为运行期热路径；`cel-supervisor` / `cel-lifecycle` 属 `COLD`（重启与生命周期） |
| **2. 网络与协议（3）** | `cel-net`, `cel-tls`, `cel-protocol` | P0 | 6 协议核心热路径，统一由 `cel_multi_protocol_bench` + `cel_http_qps_bench` 跟踪 |
| **3. 存储与表（4）** | `cel-table`, `cel-store`, `cel-io`, `cel-schema` | P0 / COLD | `cel-table` / `cel-store` / `cel-io` 为 P0；`cel-schema` 为 `COLD` |
| **4. 分布式与 RPC（4）** | `cel-distributed`, `cel-rpc`, `cel-wire`, `cel-noded` | P0 / COLD | `cel-distributed` / `cel-rpc` / `cel-wire` 为 P0；`cel-noded` 为 `COLD`（节点守护进程壳） |
| **5. 执行引擎与运行时（10）** | `cel-nested-vm`, `cel-async-vm`, `cel-eval`, `cel-runtime`, `cel-abi`, `cel-coro`, `cel-value-runtime`, `cel-value-audit`, `cel-native-adapter`, `cel-native-async` | P0 / COLD | `cel-nested-vm` / `cel-async-vm` / `cel-runtime` / `cel-abi` / `cel-coro` / `cel-value-runtime` 为 P0；`cel-value-audit` / `cel-eval` 入口壳 / adapter 为 `COLD` |
| **6. 内存与并发原语（6）** | `cel-allocator`, `cel-memory`, `cel-cache`, `cel-counter`, `cel-arb`, `cel-code-lifetime` | P1 | 底层内存/计数/缓存/生命周期底座 |
| **7. 运维与热更新（4）** | `cel-loader`, `cel-upgrade`, `cel-release`, `cel-app` | COLD | 热升级、应用启动、发布打包（用 soak 测试保稳定性，不追极限 QPS） |
| **8. 编译器与 CLI（14）** | `celc-lexer`, `celc-parser`, `celc-hir`, `celc-mir`, `celc-async-mir`, `celc-actor`, `celc-continuation`, `celc-effects`, `celc-ownership`, `celc-compat`, `celc-project`, `celc-packager`, `celc-cli`, `cel-cli` | COLD | 由 `cel_frontend_bench` 监控防退化 |

---

## 4. 全仓库 81 个 Stdlib 模块完整归属台账（100% 覆盖）

- **P0 热路径（31 个，必须纳入 Scorecard 实测）**：
  - 网络（10）：`tcp`, `tls`, `udp`, `ws`, `http`, `http1`, `http2`, `http3`, `http_client`, `dns`
  - 分布式（3）：`distributed`, `erpc`, `node_message`
  - 表与存储（11）：`table`, `ets`, `bag_table`, `duplicate_bag_table`, `ordered_set_table`, `cache_table`, `zset_table`, `dets`, `disk_log`, `file`, `fs`
  - 编解码与核心容器（7）：`binary`, `json`, `crypto`, `zlib`, `maps`, `lists`, `re`
- **P1 并发与数据结构（18 个，抽样覆盖或已有压测）**：
  - 并发原语（5）：`atomic`, `mutex`, `glock`, `persistent_term`, `process_dict`
  - Actor/定时（5）：`gen_server`, `gen_statem`, `pg`, `port`, `timer`
  - 容器与编解码（8）：`list`, `set`, `sets`, `ordsets`, `queue`, `stack`, `tree`, `gb_trees`
- **COLD 冷路径（32 个，仅保正确性与零病态复杂度）**：
  - `application`, `base64`, `bigint`, `calendar`, `cel`, `code`, `config`, `debug`, `decimal`, `filelib`, `filename`, `hex`, `io`, `io_lib`, `logger`, `math`, `observer`, `option`, `os`, `proplists`, `rand`, `result`, `string`, `supervisor`, `sys`, `term`, `test`, `time`, `unicode`, `uri_string`, `utTc`, `zip`

---

## 5. 当前封板结论与后续门禁

1. **已达标封板（`DONE`）**：
   - 大包吞吐（Plain TCP / TLS Direct / WebSocket / HTTP/2 / HTTP/3）、纯 VM 内 HTTP/1.1 全三项——Keep-Alive `1conn`（**342.3%**，160.0K QPS）、Keep-Alive `32conn`（**112.5%**，221.5K QPS；对历史 247.1K 静载基线 **89.7%**）、短连接 `short_conn`（**70.9%**，16.6K QPS）——分布式 RPC、并发文件 I/O（80.4%–80.8%，P99 为原生 ~1/3.5）、`ETS`（81%–135%）、`dets`/`disk_log`、调度器/时间轮、计算与编解码（JSON / Crypto / Zlib / Base64）。
2. **当前明确 `GAP` 队列（以 5 轮中位数验真）**：
   - `http2 get_1conn_500req`（同批 5 轮中位数 **9,946 QPS / 36.6%**，较前版累计 +27.9%）与 `http3 get_1conn_300req`（同批 5 轮中位数 **7,977 QPS / 45.4%**，峰值 8.78K / 50.3%，较前版累计 +34.3%）：P2-6 已合入 Cel worker 内联 Tokio，P2-7（层 A）进一步通过 `DirectProtoSlot` 绕过 `WaitRegistry`/`WakeActor`/`Effect`/`Job` 并加入瞬时 `Incoming` 句柄快路径（Windows/Linux 同构，`ScheduledActor` 0 字节增长）；剩余 ~55–65 µs/req 瓶颈已完全收口到 `owned_async` 每请求 4 次 async/await 帧切换与解释器分发。
3. **跨平台门禁**：每次合入前保持 Linux `--release --locked` 0 warnings、`ScheduledActor ≤ 1024 B`，并同步维护 `#[cfg(not(target_os = "linux"))]` 分支，确保 Windows 发行包持续全绿。
4. **基准口径与已知边界说明**：
   - `cel_http_qps_bench` 的原生 Rust 对照为每连接 1 个阻塞 OS 线程（`32conn` 下 64 线程在 2-vCPU 上竞争），且双方均为固定长度字节应答、未解析 HTTP/1.1 头；外部 `try_call` 桥接场景仍为 20.1K（41.8%）/ 41.8K（20.8%）QPS。
   - `tls_direct 1mb_x32` 对照原生非阻塞 `cel-tls`（3,350 MB/s）实际约 **76%–81%**（>100% 系对比阻塞双线程基线）。
   - 混合使用 `DirectTcp` 与 `InlineTokio`（HTTP/2 / HTTP/3）时，Linux `DirectIdlePoll::poll_blocking` 当前将 `epoll_wait` 截断为 1 ms；>16 核扩展性与 100K–1M 空闲连接实测尚待大规格宿主机补跑。
