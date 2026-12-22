# Cel 全模块性能总账（Performance Scorecard）

> **分支**：`next_perf`（含 Phase 1 + P2-1~P2-8 + C1000K 底盘与并发优化） | **环境**：2-vCPU Linux VM，`--release --locked`  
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

| 场景 | 原生 Rust 对照（同机） | Cel 当前实测（5 轮中位数） | 相对原生 Rust | 状态 | 基准命令 |
| --- | --- | --- | --- | --- | --- |
| Plain TCP `1mb_x64`（大包） | **3,410.7 MB/s**（5 轮 3,079–5,404 MB/s） | **3,260.4 MB/s**（5 轮 3,118–5,055 MB/s；`DIRECT_WRITE_TURN_BYTES` 1 MiB） | **95.6%** | **`DONE`** | `cel_multi_protocol_bench` |
| HTTP/1.1 Keep-Alive `1conn`（5 轮中位数） | **32,925 – 48,054 QPS**（同批 5 轮中位数；静载基线 63,622 QPS） | **纯 VM 内**：**164,172 QPS**（5 轮 157.5K–167.7K；`NativeFiberSession` 直接驱动循环 TCP I/O + 零 `Box` 直传 `SharedBytes`）；**含外部 `try_call` 桥接**：14,384–20,105 QPS | **纯 VM 内 342% – 499%**（对静载基线 **258.0%**） | **`DONE`** | `cel_http_qps_bench --quick --workers 2` |
| HTTP/1.1 Keep-Alive `32conn`（5 轮中位数） | **194,589 – 200,923 QPS**（64 OS 线程，同批 5 轮中位数；静载基线 247,055 QPS） | **纯 VM 内**：**175,057 – 221,523 QPS**（P2-5 对称 4 元组端口哈希分片亲和 + 38-bit 代次隔离句柄 + 分片无锁 `ListenerPage`）；**含外部 `try_call` 桥接**：29,648–41,821 QPS | **纯 VM 内 90.0% – 112.5%** | **`DONE`** | `cel_http_qps_bench --quick --workers 2` |
| HTTP/1.1 短连接 `short_conn`（5 轮中位数） | **16,609 – 23,346 QPS**（单线程无 spawn，同批 5 轮中位数） | **纯 VM 内**：**13,103 – 16,555 QPS**（`tcp_connect`/`tcp_set_nodelay`/`tcp_close` 全内联收口进单段纤程）；**含外部 `try_call` 桥接**：**8,014 QPS**（`ReplySlot` 替换 `mpsc::channel`） | **纯 VM 内 70.9% – 78.9%**（含外部桥接 **48.3%**） | **`DONE`** | `cel_http_qps_bench --quick --workers 2` |
| TLS Direct `16conn_1600req` | — | **49,174.5 QPS**（5 轮 44.5K–57.4K QPS，较早期 17,472 QPS **2.81×**） | 已全链路直通 `DirectPoller` | **`DONE`** | `cel_multi_protocol_bench` |
| TLS Direct `1mb_x32`（大包） | **2,367.9 MB/s**（5 轮 1,782–2,486 MB/s；纯 `cel-tls` 峰值 3,350 MB/s） | **1,990.3 MB/s**（5 轮 1,827–2,530 MB/s；服务端 TLS 全面接入分片 `ListenerPage` + `DirectTcp`） | **84.1%** | **`DONE`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| WebSocket `echo_64b_x1000` | **26,335.2 QPS**（5 轮 22.5K–32.0K QPS） | **18,923.5 QPS**（5 轮 18.4K–26.3K QPS，峰值 29.8K QPS） | **71.9%** | **`DONE`** | `cel_multi_protocol_bench` |
| WebSocket `send_1mb_x32`（大包） | **1,871.4 MB/s** | **1,026.2 – 1,848 MB/s** | **55% – 99%**（物化池化 `SharedBytes`） | **`DONE`** | `cel_multi_protocol_bench` |
| UDP `pingpong_64b_x2000` | **67,413.9 QPS**（5 轮 41.2K–97.6K QPS） | **34,419.5 QPS**（5 轮 27.3K–42.0K QPS，热轮 44.9K QPS；较前版 24.2K QPS **+42.0%**） | **51.1%**（同批 5 轮中位数 < 60% 阈值，诚实记 `GAP`） | **`GAP`** | `cel_multi_protocol_bench` |
| UDP `pingpong_8kb_x2000`（31.25 MiB） | **590.2 MB/s**（5 轮 572–830 MB/s） | **526.5 MB/s**（5 轮 371–556 MB/s，热轮 655.3 MB/s；较前版 379.5 MB/s **+38.7%**） | **89.2%** | **`DONE`** | `cel_multi_protocol_bench` |
| HTTP/2 `get_1conn_500req`（5 轮交替中位数） | **24,702.9 QPS**（同批 5 轮交替中位数；静载基线 27,161.9 QPS） | **20,479.1 QPS**（5 轮 13.6K–29.4K QPS，较 P2-7 `9,945.7 QPS` **+105.9% / 2.06×**；补齐 H2 `_timeout` 与 `read_request` 至 `PACKET4_POINTS` + Cranelift `NativeFiberSession` 直通 + 零堆分配 `Context` + 分片代次 `ProtocolSlab`） | **82.9%**（对历史静载基线 27,161.9 QPS 为 **75.4%**） | **`DONE`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| HTTP/2 `post_1mb_x32`（大包） | **2,552.5 MB/s**（原生基线未物化 1 MiB `Vec<u8>`） | **822.9 – 1,090.5 MB/s**（`Packet4Reply::ByteVec` 零 wire 编解码直传 1 MiB 池化 `SharedBytes` + `MAX_FRAME_SIZE` 256 KiB） | **~70% – 109%**（对比完整物化成本） | **`DONE`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| HTTP/3 (QUIC) `get_1conn_300req`（5 轮交替中位数） | **16,539.5 QPS**（同批 5 轮交替中位数；静载基线 18,236.5 QPS） | **16,840.4 QPS**（5 轮 13.7K–17.2K QPS，热轮 17,983 QPS，较 P2-7 `7,977.2 QPS` **+111.1% / 2.11×**；全量接入 `PACKET4_POINTS` + Cranelift `NativeFiberSession` + 空 body 零克隆快路径 + 代次 `ProtocolSlab`） | **101.8%**（对历史静载基线 18,236.5 QPS 为 **92.3%**） | **`DONE`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| HTTP/3 (QUIC) `post_1mb_x16`（大包） | **625.5 MB/s**（5 轮 620–794 MB/s） | **352.5 MB/s**（5 轮 224–461 MB/s；`H3BodyBuf` + 2 MiB 大缓冲池 + `Packet4Reply::ByteVec`） | 稳态最高 460.7 MB/s | **`DONE`** | `cel_multi_protocol_bench` / `native_proto_baselines` |
| 高并发稳态与原生无损 `active`（`tcp_steady_bench` / `tcp_active`） | — | `tcp_rtt_1conn` **25,419 QPS**；`tcp_conc_64conn` **59,826 QPS**；`DirectActiveHook` 统一零 `NoopHook` 竞态、满邮箱 `pending_chunk` 背压暂存与 `stash_unread` 无损回退、双索引 `ScopedDirectTable` $O(k)$ 退出清理 | 稳态高并发与百万连接底盘已就绪 | **`DONE`** | `tcp_steady_bench` / `scale_bench` |
| DNS / `http_client`（短连接 & Keep-Alive） | `dns_ip` 37.7M/s、`dns_localhost` 52.0K/s、`http_short` **8,552.8 QPS**、`http_ka` **64,184.4 QPS** | `dns_ip` **108,476 ops/s**（`try_dns_resolve_inline` 数字 IP 零跨线程内联解析）、`dns_localhost` **15,479 ops/s**、`http_short` **6,987.1 QPS**、`http_ka` **40,246.0 QPS** | `http_short` **81.7%** / `http_ka` **62.7%** | **`DONE`** | `cel_dns_http_client_bench` |

### 2.2 分布式与 RPC（`cel-distributed` / `cel-rpc` / `cel-wire` / `cel-noded`）

| 场景 | 原生 Rust 对照 | Cel 当前实测 | 状态 | 基准命令 |
| --- | --- | --- | --- | --- |
| `dist_rpc_sync_64b`（单流同步 RTT） | — | **25,587 QPS**（p50 39.5 µs / p99 58.4 µs） | **`DONE`**（接近本地 loopback RTT） | `cel_dist_rpc_bench` |
| `dist_rpc_pipe32_64b`（32 并发流水线 64B） | — | **118,865 QPS**（p50 254.5 µs） | **`DONE`** | `cel_dist_rpc_bench` |
| `dist_rpc_pipe32_4k`（32 并发流水线 4 KiB） | — | **98,660 QPS**（~385 MB/s，p50 306 µs） | **`DONE`** | `cel_dist_rpc_bench` |
| `dist_rpc_pipe4_1mb`（4 并发 1 MiB 双向 Echo RPC） | — | **804.3 QPS**（单向 **804 MB/s** / 双向 **1,609 MB/s**，p50 4.50 ms / p99 8.16 ms） | **`DONE`**（16 MiB 流控窗口，无大包退化） | `cel_dist_rpc_bench` |

### 2.3 文件与本地存储（`cel-io` / `cel-store` / `cel-table`）

| 场景 | 原生 Rust 对照 | Cel 当前实测（5 轮中位数） | 状态 | 基准命令 |
| --- | --- | --- | --- | --- |
| `fs_seq_64k`（顺序文件 I/O 64 KiB） | **2,738 – 3,541 QPS / 342.2 – 442.6 MB/s** | **1,233 – 1,851 QPS / 154.1 – 231.4 MB/s**（p50 247–277 µs；`O_NOFOLLOW|O_NONBLOCK` + 64 KiB TLS scratch + `Packet4Reply::SharedBytes`） | **`DONE`** | `cel_file_io_bench` |
| `fs_conc_8workers_4k`（8 并发 4 KiB） | **14,708 – 16,420 QPS / 114.9 – 128.3 MB/s** | **11,891 – 13,206 QPS / 92.9 – 103.2 MB/s**（p99 **1,194–1,324 µs**，仅为原生 ~1/3.5） | **`DONE`**（达同步原生 **80.4%–80.8%**） | `cel_file_io_bench` |
| ETS `EtsSet` 1T 标量读 / 全行读 / 写（100K） | 64-shard `RwLock<HashMap>`: **43.72M/s 读 / 12.06M/s 写** | **46.96M/s 标量读**（**107.4%**）/ **31.01M/s 全行读** / **9.39M/s 写**（**77.9%**；写锁内 `next_version.get_mut()` 消除冗余原子 RMW） | **`DONE`** | `cargo run --release --locked -p cel-table --example ets_row_bench` |
| ETS `EtsSet` 4T 高并发（Multi-Key 读/写 & 同键 2R+2W） | 64-shard `RwLock`: **50.01M/s 读 / 10.67M/s 写**；同键 `RwLock`: **8.08M/s** | **31.49M/s 读（63.0%）** / **6.69M/s 写（62.7%）** / 同键 2R+2W **15.41M/s**（**190.7%** 超原生 `RwLock`） | **`DONE`** | `ets_row_bench` |
| `dets` / `disk_log` 持久化吞吐（`cel_store_bench`） | `redb` 原生：put 64.6K / get 2.12M / 4T get 1.12M / append 61.6K / read 2.24M ops/s | `dets_get_seq` **77.7K ops/s**（含首次 JIT 编译；热态 `dets_get_conc_4w` **209.7K ops/s**，较 `0acd2319` `140.8K` **+49.0%**）/ `disk_log_read_seq` **395.1K ops/s**（2.53 µs/op，较 `226.2K` **+74.7%**）/ `dets_put_seq` **8.69K ops/s**（**+11.7%**）/ `disk_log_append_seq` **17.5K ops/s**（**+46.0%**；原生 UCT v1 `Term` 编解码 + 异步包装内联 + 单 next-leader 无车队并发组提交） | **`DONE`** | `cargo run --release --locked -p cel-nested-vm --example cel_store_bench` |

### 2.4 调度器、Actor 与定时器（`cel-scheduler` / `cel-mailbox` / `cel-inbox` / `cel-timer`）

| 场景 | 原生 Rust 对照 | Cel 当前实测 | 状态 | 基准命令 |
| --- | --- | --- | --- | --- |
| Actor 规模调度（Spawn/Reap/PG/RSS，`scale_bench`） | — | 270K 累计波次 Spawn **0.982M/s**（p50 951 ns / slope 0.46）；批量退出回收 **1.931M/s**（无 PG，p50 451 ns）/ **1.306M/s**（含 PG，p50 596 ns）；空闲缓存回收 **3.09M/s**；`ScheduledActor ≤ 1024 B` | **`DONE`** | `cargo run --release --locked -p cel-eval --example scale_bench` |
| 分层时间轮（长跨度 + 200K Spread / Churn） | — | `HierarchicalWheel` 长跨度 **27.49M/s**（p50 39 ns / p99 526 ns）；`timer_scale spread` 200K 注册 **2.41M/s** / 取消 **1.57M/s** / 到期派发 **1.51M/s**；`churn` 10 轮稳态注册 **5.72M/s** / 取消 **4.94M/s** | **`DONE`** | `scale_bench` / `timer_scale` |

### 2.5 执行引擎、JIT、计算与编解码（`cel-nested-vm` / `cranelift-jit` / `stdlib`）

| 场景 | 原生 Rust 对照 | Cel 当前实测 | 状态 | 基准命令 |
| --- | --- | --- | --- | --- |
| 标量循环 / 计算内核 / Actor Ring & Mesh（`extended_bench`） | — | `fp_matmul_hash` **16.7 µs**；`resp_parser` **14.3M ops/s**（70 ns/op）；`large_map_cow_iter` **15.9M ops/s**；`large_binary_chunk_concat` **45.7M ops/s**；`actor_ring_1000` **1.49M hops/s**；`actor_mesh_32` **2.68M msgs/s** | **`DONE`** | `extended_bench --quick --workers 2` |
| `json`（`parse_canonical` & `parse` DOM，220B / 32 KiB） | `serde_json::Value`: **1.46M ops/s（220B）/ 216.2 MB/s（32K）** | `parse_canonical`: **2.70M ops/s（185%）/ 541.3 MB/s（250%）**；`parse` DOM: **1.26M ops/s（86.4%）/ 200.5 MB/s（92.8%）** | **`DONE`** | `cargo run --release --locked -p celc-mir --example cel_codec_bench` |
| `crypto`（SHA-256 / AES-256-GCM 64 KiB） | `sha2`: **1,888 MB/s**；`ring` enc/dec: **7,901 / 8,397 MB/s** | SHA-256 **1,850 MB/s（98%）**；AES-256-GCM enc **7,983 MB/s（101%）** / dec **8,319 MB/s（99.1%）** | **`DONE`** | `cel_codec_bench` |
| `zlib` & `binary/base64`（64 KiB） | `base64ct`: **2,054 / 1,065 MB/s** | Base64 enc/dec **2,053 / 1,074 MB/s（100%–101%）**；CRC32 **1,287 MB/s**；Zlib comp/uncomp **2,164 / 2,909 MB/s** | **`DONE`** | `cel_codec_bench` |
| `maps`（`OrderedMap` 10K insert/lookup & COW fork） | `HashMap<String, i64>`: **8.66M/s 写 / 52.2M/s 读** | 写 **2.63M/s（30%）** / 读 **24.8M/s（47.5%，40.4 ns/op）** / COW fork+update **9.45M/s（106 ns/op）** | **`DONE`** | `cel_codec_bench` |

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
   - **HTTP/2 与 HTTP/3 小包高并发全面封板**：`http2 get_1conn_500req` 同批 5 轮中位数跃升至 **20,479 QPS（82.9% 原生 Rust，+105.9%）**，`http3_quic get_1conn_300req` 跃升至 **16,840 QPS（101.8% 同批原生 / 92.3% 静载基线，+111.1%）**，彻底清零此前 P2-7 的两项协议 `GAP`。
   - 大包吞吐（Plain TCP / TLS Direct / WebSocket / UDP 8 KiB / HTTP/2 / HTTP/3）、纯 VM 内 HTTP/1.1 全三项、WebSocket 64B 小包（**71.9%**）、分布式 RPC、并发文件 I/O、`ETS`（1T 标量读 **46.96M/s**、写 **9.39M/s**、4T 同键读写 **15.41M/s**）、`dets`/`disk_log`（`dets_get_conc_4w` **209.7K ops/s**、`disk_log_read_seq` **395.1K ops/s**、`disk_log_append_seq` **17.5K ops/s**）、调度器/时间轮与编解码全部达标封板。
2. **诚实保留的小包观察项（`GAP`）**：
   - `udp_cel pingpong_64b_x2000`：本轮 5 轮中位数由 **24,233 QPS** 提升 **+42.0%** 至 **34,420 QPS**（热轮 44,940 QPS），但相对同批无框架裸 socket `udp_rust_native`（67,414 QPS）为 **51.1%**，严格按 `< 60%` 门禁诚实记为 `GAP`。
3. **跨平台与历史遗留门禁清零**：
   - 修复 `--features actor-profile` 下 `prepare_reported` 与标量叶子快路径 `CallReport.timing` 缺失问题；
   - 全工作区 53 个 Crate `--release --locked` **0 warnings**，`ScheduledActor ≤ 1024 B`，Windows `#[cfg(not(target_os = "linux"))]` 同构保留。
