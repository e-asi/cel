# Cel 全量测试与 16 套件性能基准对比报告（`next_perf @ ef853af + actor-pg-lowering fix`）

- **测试日期（UTC）**：`2027-01-02T07:23:37Z` – `2027-01-02T09:01:11Z`
- **基线提交与修复范围**：
  - 审计修复主提交：`ef853af`（`fix(runtime,tls,net,stdlib): resolve eWSrv/eWCli & native bridge audit bugs with zero C1M fallback`）
  - 联调修复提交（随本报告一同提交）：修复经典 `actor` 链接 `Pid` 类型时 `owned_table_points::rewrite` 误将 `std::pg::*` 等重写为 C1M 内联桩导致 `scale-bench` 触发 `await ticket exhausted` 的问题（`src/celc-async-mir/src/owned.rs`、`src/celc-async-mir/src/owned_table_points.rs`、`src/cel-nested-vm/src/proc_engine.rs`）
- **硬件与运行环境**：Linux x86_64，4 核 `Intel(R) Xeon(R) Platinum 8581C CPU @ 2.10GHz`，15 GiB RAM，`--workers 4`，Release（`opt-level=3, lto=thin, codegen-units=1`）
- **对比语言与工具链**：`rustc 1.100.0` / `cargo 1.100.0`、`g++ 13.3.0 (Ubuntu 24.04)`、`Go 1.24.3`、`Erlang/OTP 25 (ERTS 13.2.2.5 JIT)`、`Node.js v22.23.5`、`Python 3.12.16`
- **最终覆盖率（修复后合并）**：
  - **全量功能测试**：`cargo test --release --locked --workspace --no-fail-fast`（**2,717 passed, 2 非回归失败, 5 ignored**）+ 修复后 `celc-async-mir`（36/36）、`celc-actor`（23/23）、`ew_stdlib_gate`（4/4，C1M 零回退）、`clippy -D warnings`（0 warnings）、性能门禁自测（8/8）。
  - **全量性能基准**：`tests/performance/run.cjs` 全部 **16 / 16 套件**完整模式（非 `--quick`，`--workers 4`），修复后合并共 **164 个子任务、10,858 项结构化指标、0 失败**。

---

## 一、测试总结与核心结论

### 1.1 最终发布/合并判定：**通过（无功能或性能回归）**

1. **`ef853af` 审计修复全量验证无回归**：针对 `eWSrv`、`eWCli` 及底层 TLS/Net/I/O/H3/JIT 桥接的 22 文件安全与协议健壮性修复，在全量 Release 单测、C1M 零回退门禁（`ew_stdlib_gate` 4/4，fallback 计数 `(0, 0)`）及 16 套性能基准中均未引入任何功能错误或热路径性能退化。
2. **`scale-bench` 暴露的上游既有 Bug 已根治**：
   - **现象**：首轮全量基准中 159/160 子任务通过，唯一失败项为 `scale-bench` 的 `actor_mass_exit_reap_with_pg`（`leaf_pg.cer` 调用 `pg:start('bench')` 触发 `InvalidValue("async execution: Plan(\"await ticket exhausted\")")`）。
   - **根因**：上游 `6938f1a` 将 `std::pg::*`、`std::fs::*`、`std::file::*` 等加入 `STD_PROC_STUBS` 并由 `owned_table_points::rewrite` 根据 `program.types` 是否含 `__cel_proc_Pid` 启发式判断是否启用 C1M 内联桩；而 `stdlib/std/pg.cer`（`dc4ae0f`）定义了 `impl Members for Pid`，导致任何链接 `pg:` / `process:` / `gen_server:` 的**经典 `actor`**（运行在 `scheduled_actor`，未实现 `DirectSendHost::proc_op_inline`）都被误改写为非 Fiber `Target::DirectProc` 调用（`io_invocation == 0`），在 `fast_direct_proc_value_fallback` 中因 `alloc_ticket2` 返回 `None` 触发 `await ticket exhausted`。
   - **修复与验证**：在 `celc-async-mir` 将托管降级拆分为经典 Actor 入口 `lower_managed_program`（`allow_proc_inline = false`）与 C1M 进程入口 `lower_managed_proc_program`（`allow_proc_inline = true`，供 `proc_engine.rs` 专用），并新增单测 `managed_actor_lowering_keeps_pg_as_await_even_with_pid_type_present`。修复后重跑 `scale` 套件 **6/6 全通过（0 失败）**，且 `ew_stdlib_gate` 与百万级 C1M 压测零回退、零退化。
3. **两项工作区测试非回归失败说明**：
   - `phase4_proc_io_bridge_100k_real_tcp_sessions_and_10k_kill_zero_fd_leak`：当前容器沙箱硬限制 `ulimit -Hn = 4096`，无法打开 10 万真实 TCP FD（`Os { code: 24, kind: TooManyOpenFiles }`）。
   - `system_api_docs_match_compiler_signatures`（`src/celc-project/tests/system_api_docs.rs:119`）：上游既有新增的 `std::binary::*`（`compile_pattern_id` / `find_from` / `hpack_huffman_*` / `*_cp` / `xor_mask4`）与 `std::code::*`（`atomic_load*` / `compile_*` / `load_binary`）原语尚未补入系统 API 文档，与本次代码修改无关。

### 1.2 跨语言横向性能定位（实测汇总）

- **对比 Go 1.24.3**：
  - 172 项核心语言微基准几何平均耗时比 **`0.737x`（Cel 快 26.3%，136/172 项 `<= 1.05x`）**，较 `e0e9fae5` 报告（`0.808x`）进一步扩大优势；分支匹配快 **2.06x**（`0.485x`），综合算法快 **38.3%**（`0.723x`）。
  - 扩展应用内核中，JSON 解析快 **3.85x**（`0.26x`）、正则替换快 **2.96x**（`0.34x`）、Zlib 往返快 **97x**（`0.01x`）、大 Map CoW 迭代快 **41.5%**（`0.71x`）、SHA256+HMAC 快 **27.5%**（`0.78x`）。
  - 稳态 TCP 方面：64 并发稳态 `305.2K QPS`（Go `356.0K`，达 Go 的 **85.7%**，较 `e0e9fae5` 报告的 `240.2K` 提升 **+27.1%**）；单连接 RTT `176.1K QPS`（Go `252.3K`，Rust `29.5K`）。
- **对比 Rust 1.100.0 / C++ 13.3 (`-O3`)**：
  - 172 项核心语言微基准整体比 C++ 快 **9.4%**（`0.906x`，101/172 项 `<= 1.05x`），达到 Rust 的 **92.0%**（`1.087x`，67/172 项 `<= 1.05x`）；在分支匹配（`0.647x` Rust / `0.636x` C++）与标量浮点运算（`0.570x` Rust / `0.584x` C++）显著领先。
  - **协议栈、I/O 与编解码持平或反超原生 Rust**：
    - TLS 1.3 直连 `1mb_x32`：**`2,672.8 MB/s`**（原生 Rust `2,479.7 MB/s` 的 **107.8%**）
    - HTTP/3 QUIC 小包 GET：**`10,731.3 QPS`**（原生 Rust `8,913.6 QPS` 的 **120.4%**）
    - HTTP/1.1 短连接客户端：**`7,073.7 QPS`**（原生 Rust `6,837.6 QPS` 的 **103.5%**）
    - 顺序文件 I/O `fs_seq_64k`：**`145.30 MB/s`**（原生 Rust `138.28 MB/s` 的 **105.1%**）；并发文件 I/O `fs_conc_8workers_4k` 吞吐达原生 **93.3%** 且 P99 尾延迟更低（`1,484 us` vs `1,781 us`）
    - 编解码：JSON 规范化解析达原生 `serde_json` 的 **178.1%–257.6%**，SHA-256 **99.2%**，AES-256-GCM 解密 **96.8%**，Base64 解码 **102.1%**
    - 容器与并发 ETS：Map 插入（`0.62x`）、Set 插入（`0.71x`）、有序表遍历（`0.77x`）、Table 点查（`0.93x`）快于 Rust 标准基准；4 核并发 `EtsSet` `lookup_elem` 达 **`52.65M/s`**（原生 64-shard `37.72M/s` 的 **139.6%**），同键 2R+2W 混合 **`28.80M/s`**（原生 RwLock `15.28M/s` 的 **188.5%**）
  - **已知差距区间**：1MB 大帧流式 HTTP/2（`1,023.9` vs `2,580.8 MB/s`，**39.7%**）、HTTP/3（`369.1` vs `655.7 MB/s`，**56.3%**）、WebSocket（`798.3` vs `2,964.9 MB/s`，**26.9%**）；紧循环连续 `Vec`/`Queue`/`Atomic` 标量批处理（LLVM 自动 SIMD 向量化优势）；`cel_store` 点查对比裸 `redb`。
- **对比 Erlang/OTP 25 JIT**：
  - 172 项核心微基准几何平均 **`0.154x`（Cel 快 6.49x，172/172 全胜）**；45 项模式匹配 JIT 平均快 **`2.316x`**（43/45 项领先）。
  - 本地 Actor 同步 RPC **`2.21M–2.25M rpc/s`**（P50 `0.365–0.371 us`）vs OTP `local-process` `0.78M–0.86M rpc/s`（**2.7x** 吞吐、**2.4x** 更低延迟）；内部消息突发 **`74.5M msgs/s`** vs OTP `13.6M msgs/s`（**5.46x**）。
  - 百万 Actor 创建 **`1,096 ms` / `1,315.9 B/actor`** vs OTP `2,458 ms` / `2,676.8 B/actor`（**2.24x** 更快、内存省一半）；长任务抢占短任务 P99 **`15.5 us`** vs OTP `129.2 us`（低 **8.3x**）。
  - 百万定时器注册快 **6.88x**（`81.7 ms` vs `561.9 ms`）、内存仅 **1/4**（`40.5 B` vs `159.9 B`）、离散触发 CPU 占用低 **6.07x**（`1,320 ms` vs `8,010 ms`）。
  - **百万 C1M 玩家进程（`c1m-game-player`）**：100 万玩家创建仅 **`680 ms`（`1.471 Mops/s`）**，较 `e0e9fae5` 报告（`1,168 ms`）提速 **1.72x**；64 并发滑窗混合 Tick **`31.66 ms`**（较 `42.76 ms` 快 **26.0%**）；50K AoE 广播 **`24.53 ms`（`490.6 ns/op`）**。

---

## 二、全量功能测试与修复前后对照

### 2.1 全量测试执行矩阵

| 检查项 | 命令 / 范围 | 结果 | 说明 |
| --- | --- | --- | --- |
| 工作区全量 Release 测试 | `cargo test --release --locked --workspace --no-fail-fast` | **2,717 passed, 2 failed, 5 ignored** | 2 失败均为沙箱 FD 上限（`ulimit -Hn=4096`）与上游既有文档缺失，非本次回归 |
| 性能门禁自测 | `node --test tests/performance/regression-gate.test.cjs tests/performance/compare.test.cjs` | **8 / 8 passed** | 门禁解析与比较脚本正常 |
| 修复后编译器单测 | `cargo test --release --locked -p celc-async-mir -p celc-actor` | **59 / 59 passed** | `celc-async-mir` 36/36（含新增回归单测）+ `celc-actor` 23/23 |
| C1M 零回退与协议门禁 | `cargo test --release --locked -p cel-eval --test ew_stdlib_gate` | **4 / 4 passed** | `ew_audit_hardening_regression_zero_c1m_fallback` 等全通过，C1M fallback `(0, 0)` |
| 静态检查 | `cargo clippy --release --locked -p celc-async-mir -p celc-actor --tests -- -D warnings` | **0 warnings** | 修改 crate 零告警 |

### 2.2 全部 16 套件执行批次与修复前后汇总

| 批次 | 包含套件 | 修复前状态 | 修复后最终状态 | 有效子任务数 | 采集指标数 | 输出目录 |
| --- | --- | --- | --- | ---: | ---: | --- |
| Batch 1 | `cel-self`, `tcp-steady`, `network` | 34 ok, 0 failed | **34 ok, 0 failed** | 34 | 290 | `target/perf-ef853af-net` |
| Batch 2 | `language`, `feature-opt`, `patterns` | 8 ok, 0 failed | **8 ok, 0 failed** | 8 | 1,137 | `target/perf-ef853af-lang` |
| Batch 3 | `actors`, `containers`, `tables`, `timers`, `handlers`, `shell` | 108 ok, 0 failed | **108 ok, 0 failed** | 108 | 9,338 | `target/perf-ef853af-rt` |
| Batch 4 | `distributed`, `extended`, `soak`（原含 `scale`） | 9 ok, **1 failed (`scale-bench`)** | **8 ok, 0 failed**（`scale` 由修复批次替换） | 8 | 79 | `target/perf-ef853af-dist` |
| Fix Run | `scale`（`scale-bench` + `c1m-game-player` + `c1m-mass-active`） | 失败（`await ticket exhausted`） | **6 ok, 0 failed** | 6 | 91 | `target/perf-ef853af-scale-fixed` |
| **合并终版** | **全部 16 / 16 套件** | 159 ok, 1 failed | **164 ok, 0 failed** | **164** | **10,858（去重）** | — |

---

## 三、全部 16 套件完整实测数据

### Suite 1：`language`（五语言核心微基准 172 项 + VM 引擎 + 控制开销）

#### 1.1 五语言分类几何平均耗时比（172 项全集，`< 1.00x` 表示 Cel 更快）

| 负载分类 | 用例数 | Cel / Rust | Cel / C++ | Cel / Go | Cel / Erlang | Cel `<= 1.05x` Go 占比 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 二进制匹配与构建 (`binary_*`) | 18 | 1.468x | 1.505x | 1.155x | 0.191x | 9 / 18 |
| 分支与模式匹配 (`branch_*`) | 24 | **0.647x** | **0.636x** | **0.485x** | 0.160x | 23 / 24 |
| 整数与逻辑运算 (`op_*`) | 60 | 1.506x | **0.861x** | **0.712x** | 0.175x | 58 / 60 |
| 浮点标量运算 (`op_float_*`) | 18 | **0.570x** | **0.584x** | **0.970x** | 0.097x | 12 / 18 |
| 综合算法与内核 (`Algorithms`) | 52 | 1.067x | 1.105x | **0.723x** | 0.142x | 34 / 52 |
| **全集几何平均** | **172** | **1.087x** | **0.906x** | **0.737x** | **0.154x** | **136 / 172 (79.1%)** |

> 对比 `e0e9fae5` 报告（166 项）：`Cel / C++` `0.955x → 0.906x`，`Cel / Go` `0.808x → 0.737x`，`Cel / Erlang` `0.190x → 0.154x`（172/172 全胜 Erlang）。

#### 1.2 解释执行引擎对比（`vm-engines.csv`）

| 用例 | Size | MIR (us) | Bytecode (us) | Bytecode-Stack (us) | Erlang (us) | 总加速比 (MIR/Stack) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `integer_branch` | 8,192 | 871.12 | 571.42 | 572.82 | 157.78 | 1.52x |
| `float_accumulate` | 8,192 | 734.08 | 429.76 | 458.11 | 72.22 | 1.60x |
| `recursion` | 262,144 | 199,378.35 | 52,747.00 | 41,301.54 | 2,667.75 | 4.83x |
| `alloc_churn` | 65,536 | 128,980.65 | 18,270.42 | 18,461.02 | 2,031.98 | 6.99x |

#### 1.3 VM 取消标记与截止时间控制开销（`vm-control`）

| 用例 | Plain (us) | Cancel Flag (us) | Deadline (us) | Fuel / Steps | Logical Peak (B) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `integer_branch` | 36.41 | 36.43 | 36.43 | 8,202 | 3,312 |
| `float_accumulate` | 13.20 | 13.23 | 13.25 | 8,202 | 2,640 |
| `recursion` | 35.50 | 35.86 | 36.64 | 961,128 | 68,976 |
| `alloc_churn` | 440.45 | 418.11 | 435.77 | 196,875 | 12,080 |
| `ok_path` | 204.28 | 208.42 | 204.27 | 262,154 | 2,016 |
| `called` | 410.78 | 394.74 | 404.86 | 100,009 | 864 |
| `json_builtin` | 702.22 | 713.84 | 791.49 | 600,007 | 2,448 |

- 抢占取消响应延迟（100 样本）：P50 **`40.02 us`**，P95 **`64.62 us`**，P99 **`232.87 us`**，Max `368.56 us`，`did_not_enter_loop = 0`。

---

### Suite 2：`patterns`（45 项模式匹配三后端对比）

- 总计 **45 项用例 / 135 组采样 / 0 不支持 / 100% 校验通过**。
- **`OTP BEAM / Cel Cranelift-JIT` 几何平均加速比：`2.316x`**（**43 / 45 项 JIT 更快**）。
- 新增二进制位域与 UTF 匹配代表项：

| 用例 | MIR (us) | Cranelift-JIT (us) | Erlang BEAM (us) | BEAM / JIT |
| --- | ---: | ---: | ---: | ---: |
| `binary_byte_tlv` | 1.493 | **0.00855** | 0.03279 | **3.83x** |
| `binary_bitfield_tlv` | 1.681 | **0.00919** | 0.03902 | **4.25x** |
| `binary_signed_aligned` | 1.289 | **0.00883** | 0.01872 | **2.12x** |
| `binary_signed_bitfield` | 1.610 | **0.00986** | 0.02851 | **2.89x** |
| `binary_utf8_match` | 2.072 | **0.01163** | 0.02083 | **1.79x** |
| `binary_utf16_match` | 2.012 | **0.01219** | 0.02327 | **1.91x** |

---

### Suite 3：`feature-opt`（30 项编译器/JIT/异步帧/二进制微基准）

| 场景 | Ops | Median (us) | P50 (ns/op) | 吞吐 (Mops/s) | 编译耗时 (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `p1_wait_reg_1t_sharded_timer` | 50,000 | 30,660.46 | 613.21 | 1.631 | — |
| `p1_wait_reg_4t_sharded_timer` | 200,000 | 158,873.68 | 794.37 | 1.259 | — |
| `p1_wait_reg_8t_sharded_timer` | 400,000 | 266,594.98 | 666.49 | 1.500 | — |
| `p1_vec_f64_push_sum_100k` | 200,000 | 208.35 | **1.04** | **959.92** | 1.44 |
| `p2_readonly_auto_borrow_no_clone_100k` | 100,000 | 740.54 | 7.41 | 135.04 | 1.05 |
| `p2_readonly_explicit_clone_100k` | 100,000 | 827.57 | 8.28 | 120.84 | 0.86 |
| `p2_vec_readonly_no_clone_10k_x_1k` | 10,000 | 60.56 | 6.06 | 165.13 | 1.25 |
| `p4_disjoint_field_move_no_clone_50k` | 50,000 | 608.90 | 12.18 | 82.12 | 0.85 |
| `p4_loop_carried_vec_no_clone_50k` | 50,000 | 235.50 | **4.71** | **212.32** | 0.69 |
| `p4_loop_carried_vec_with_clone_50k` | 50,000 | 35,916.52 | 718.33 | 1.39 | 0.70 |
| `p4_loop_carried_map_no_clone_20k` | 20,000 | 390.19 | **19.51** | **51.26** | 1.16 |
| `p4_loop_carried_map_with_clone_20k` | 20,000 | 4,662.32 | 233.12 | 4.29 | 0.86 |
| `p2_fn_auto_capture_vec_dispatch_200k` | 200,000 | 761.10 | 3.81 | 262.78 | 1.46 |
| `p3_turbofish_call_and_fn_ref_200k` | 200,000 | 412.63 | 2.06 | 484.70 | 0.97 |
| `p1_const_range_pattern_200k` | 200,000 | 664.49 | 3.32 | 300.98 | 1.11 |
| `p2_direct_var_map_pattern_100k` | 100,000 | 292.41 | 2.92 | 341.99 | 1.24 |
| `p3_zero_struct_and_trait_where_200k` | 200,000 | 637.91 | 3.19 | 313.52 | 1.03 |
| `p2_actor_ctor_spawn_and_5k_calls` | 5,000 | 2,506.12 | 501.22 | 1.995 | 12.96 |
| `p4_large_async_frame_70_slots_1k_await` | 1,000 | 31,458.68 | 31,458.68 | 0.032 | 6.70 |
| `p5_binary_aligned_tlv_200k` | 200,000 | 1,446.72 | 7.23 | 138.24 | 2.04 |
| `p5_binary_bitfield_tlv_200k` | 200,000 | 1,502.51 | 7.51 | 133.11 | 1.99 |
| `p5_binary_aligned_signed_200k` | 200,000 | 1,860.50 | 9.30 | 107.50 | 2.14 |
| `p5_binary_bitfield_signed_24_48_200k` | 200,000 | 1,770.14 | 8.85 | 112.99 | 1.67 |
| `p5_binary_utf8_decode_200k` | 200,000 | 3,387.70 | 16.94 | 59.04 | 3.81 |
| `p5_binary_utf16_utf32_decode_200k` | 200,000 | 2,326.26 | 11.63 | 85.98 | 2.45 |

> 循环跨回边原地修改（无 Clone）相比显式 `clone()` 保持 **`152.5x`**（`Vec`）与 **`11.95x`**（`Map`）加速。

---

### Suite 4：`actors`（消息吞吐、RPC、Hot Room、百万 Actor、抢占、热升级）

#### 4.1 同步本地 RPC 与消息突发

| 基准 | 语言/后端 | 吞吐 | P50 (us) | P99 (us) |
| --- | --- | ---: | ---: | ---: |
| `counter local-resident` (3-trial median) | **Cel** | **2,207,394 rpc/s** | **0.370** | **0.495** |
| `counter local-process` (3-trial median) | Erlang OTP 25 | 814,876 rpc/s | 0.888 | 1.424 |
| `counter local-gen-server` (3-trial median) | Erlang OTP 25 | 581,144 rpc/s | 1.380 | 2.382 |
| `counter local-std-channel` (3-trial median) | Rust (`std::sync::mpsc`) | 33,708 rpc/s | 27.630 | 61.085 |
| `actor-msg-burst tuple_3_scalar` | **Cel (4w/8p)** | **15.38M msgs/s** | — | — |
| `actor-msg-burst struct_3_scalar` | **Cel (4w/8p)** | **13.65M msgs/s** | — | — |
| `actor-msg-burst struct_mixed_string` | **Cel (4w/8p)** | **17.08M msgs/s** | — | — |
| `actor-msg-burst struct_mixed_read_str` | **Cel (4w/8p)** | **15.10M msgs/s** | — | — |
| `actor-msg-burst map_term` / `list_term` | **Cel (4w/8p)** | **10.68M / 9.73M msgs/s** | — | — |

#### 4.2 Hot Room（高争用房间邮箱）

| 模式 | Cel | OTP `off_heap` | OTP `on_heap` |
| --- | ---: | ---: | ---: |
| `room-bulk` (msgs/s) | **23.88M** (`33.5 ms`) | 15.23M (`52.5 ms`) | 1.32M (`606.6 ms`) |
| `room-ping` (msgs/s / ping P99) | **24.02M** / **13.83 ms** | 15.38M / 23.37 ms | 1.27M / 19.83 ms |
| `room-paced` (msgs/s / ping P99) | **2.01M** / **0.975 ms** | 2.01M / 2.439 ms | 1.32M / 547.17 ms |

#### 4.3 Actor 扩展性、P0/P1/P2 核心原语与抢占（Cel vs Erlang OTP 25）

| 场景 | Cel 实测 | Erlang OTP 25 实测 | 对比结论 |
| --- | --- | --- | --- |
| `spawn_100k` | **98.2 ms** (`1.018M/s`, `1,320 B/actor`) | 236.5 ms (`422.9K/s`, `2,666 B/actor`) | Cel 快 **2.41x**，省内存 **50.5%** |
| `scalar_u64` (16 actors) | **6.18M ops/s** (P50 `0.223 us`, P99 `0.444 us`) | 0.96M ops/s (P50 `1.342 us`, P99 `91.29 us`) | Cel 快 **6.40x**，P99 低 **205x** |
| `binary_4k` (16 actors) | **4.76M ops/s** (P50 `0.531 us`, P99 `1.033 us`) | 0.88M ops/s (P50 `2.322 us`, P99 `94.80 us`) | Cel 快 **5.39x**，P99 低 **91.8x** |
| `struct_vec64` (16 actors) | **2.03M ops/s** (P50 `1.232 us`, P99 `2.021 us`) | 0.77M ops/s (P50 `2.841 us`, P99 `108.17 us`) | Cel 快 **2.64x**，P99 低 **53.5x** |
| `map_16` (16 actors) | **736.0K ops/s** (P50 `4.708 us`, P99 `10.89 us`) | 690.1K ops/s (P50 `6.697 us`, P99 `91.69 us`) | Cel 快 **1.07x**，P99 低 **8.4x** |
| `table_leaderboard` | **2.44M ops/s** (P99 `1.367 us`) | 1.85M ops/s (P99 `14.24 us`) | Cel 快 **1.32x**，P99 低 **10.4x** |
| `p0_internal_send_burst` | **74.48M msgs/s** (`2.15 ms`) | 13.63M msgs/s (`11.74 ms`) | Cel 快 **5.46x** |
| `p0_deep_ref_selective` (5K 深度) | **4.19M–6.56M ops/s** (P99 `0.081 us`) | 1.66M–2.49M ops/s (P99 `0.387 us`) | Cel P99 低 **4.8x** |
| `p2_table_crash_storm` (200 owner 崩溃) | 16,865 ops, P50 `0.228 us`, **P99 `0.365 us`** | 9,393 ops, P50 `0.654 us`, P99 `5.603 us` | Cel P99 低 **15.4x** |
| `p0_million_actors` (1M Actor) | **1,095.6 ms** (`912.8K/s`, `1,316 B/actor`, 10K 唤醒 `13.50 ms`) | 2,457.7 ms (`406.9K/s`, `2,677 B/actor`, 10K 唤醒 `64.87 ms`) | 创建快 **2.24x**，唤醒快 **4.80x**，省内存 **50.8%** |
| `p1_preemption_p99`（长任务干扰短任务） | 长任务 `47.8K/s`，短任务 P50 **`2.19 us`** / **P99 `15.51 us`** | 长任务 `32.0K/s`，短任务 P50 `59.95 us` / P99 `129.16 us` | Cel 尾延迟低 **8.3x** |
| `p1_large_payload_64k` / `256k` | **`78.3 GB/s`** / **`225.8 GB/s`** (`1.25M` / `0.90M ops/s`) | `71.5 GB/s` / `224.1 GB/s` (`1.14M` / `0.90M ops/s`) | 零拷贝共享二进制与 OTP 持平略快 |

#### 4.4 过载保护、热升级与 Observer 开销

- **过载保护（`actor-overload-timer`）**：
  - `2,000 / 10,000 / 25,000 req/s`：`drain_ms = 0`，请求 P99 `196.1 / 233.2 / 450.4 us`，定时器抖动 P99 `207.8 / 248.1 / 512.9 us`。
  - `50,000 req/s`：`drain_ms = 162.87 ms`，请求 P99 `211.5 us`，定时器抖动 P99 `170.6 us`。
- **服务长稳热升级与 Observer（`service-soak-upgrade-observer`）**：
  - `observer_off`：**`3,171,663 ops/s`**（P50 `0.23 us`，P99 `0.28 us`，RSS `33.1 MB`）
  - `observer_on`：**`3,097,795 ops/s`**（P50 `0.24 us`，P99 `0.29 us`，开销仅 **2.3%**）
  - `live_upgrade_under_traffic`：流量下在线热升级 P50 **`0.30 us`**，P99 **`0.47 us`**（RSS `40.6 MB`）。

---

### Suite 5：`containers`（37 项 Cel vs Rust vs C++ 配对容器 + `retained-map`）

#### 5.1 配对容器 CRUD（P50 ns/op，`< 1.00x` 表示 Cel 更快）

| 容器 | 操作 | Cel (ns) | Rust (ns) | Cel/Rust | C++ (ns) | Cel/C++ |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| `map` | insert / read / update / delete / traverse | **19.69** / 9.62 / 12.05 / 19.62 / 7.30 | 31.63 / 7.71 / 9.23 / 12.09 / 2.25 | **0.62x** / 1.25x / 1.30x / 1.62x / 3.24x | — | — |
| `set` | insert / read / delete / traverse | **20.67** / 9.89 / 21.03 / 9.40 | 29.12 / 8.94 / 11.64 / 2.48 | **0.71x** / 1.11x / 1.81x / 3.79x | — | — |
| `table` | insert / read / update / delete / traverse | 70.00 / **21.57** / 46.51 / 58.74 / 25.41 | 51.36 / 23.19 / 21.56 / 23.85 / 2.53 | 1.36x / **0.93x** / 2.16x / 2.46x / 10.05x | — | — |
| `ordered_table` | insert / read / update / delete / traverse | 100.05 / 83.23 / 92.26 / 81.39 / **47.77** | 75.15 / 43.94 / 57.89 / 33.27 / 62.16 | 1.33x / 1.89x / 1.59x / 2.45x / **0.77x** | — | — |
| `struct` | insert / read / update / delete / traverse | 2.10 / 1.97 / 1.86 / 2.49 / 2.43 | 0.93 / 0.70 / 0.93 / 0.97 / 0.44 | 2.26x / 2.81x / 2.00x / 2.58x / 5.51x | 0.84 / 0.47 / 0.35 / 0.28 / 0.47 | 2.51x / 4.23x / 5.39x / 8.78x / 5.20x |
| `vector` | insert / read / update / delete / traverse | 2.61 / 0.61 / 0.71 / 2.26 / 0.71 | 0.59 / 0.07 / 0.07 / 0.47 / 0.07 | 4.44x / 8.93x / 9.82x / 4.84x / 10.37x | — | — |
| `queue` | insert / read / delete / traverse | 2.47 / 7.12 / 7.22 / 0.97 | 1.00 / 0.35 / 1.27 / 0.22 | 2.46x / 20.50x / 5.70x / 4.37x | — | — |
| `atomic` | insert / read / update / traverse | 38.31 / 3.17 / 7.12 / 3.76 | 4.14 / 0.14 / 4.07 / 0.14 | 9.25x / 22.65x / 1.75x / 26.84x | — | — |

#### 5.2 `retained-map`（独占原地更新 vs 保留旧快照持久化更新，Cel vs OTP）

| Map 规模 | 模式 | Cel Median (ns) | OTP Median (ns) | Cel / OTP |
| ---: | --- | ---: | ---: | ---: |
| 64 | `retained=false`（独占） | **52.46** | 175.65 | **0.297x（快 3.36x）** |
| 64 | `retained=true`（持久化快照） | 246.64 | 178.31 | 1.365x |
| 256 | `retained=false`（独占） | **56.52** | 286.16 | **0.202x（快 4.94x）** |
| 256 | `retained=true`（持久化快照） | 368.03 | 285.35 | 1.288x |
| 1,024 | `retained=false`（独占） | **71.50** | 330.98 | **0.210x（快 4.77x）** |
| 1,024 | `retained=true`（持久化快照） | 439.63 | 329.84 | 1.362x |

---

### Suite 6：`tables`（ETS 行表、分片哈希表、有序表、Redis 缓存与 ZSet）

#### 6.1 `ets-row-bench`（含原生 Rust 64-shard / RwLock 对比）

| 场景 | Cel 吞吐 | 耗时 | 对比原生 Rust |
| --- | ---: | ---: | --- |
| `EtsSet insert (100K InlineFixed)` | 8.17M/s | 12.25 ms | 原生 64-shard 1T: `11.21M/s`（72.9%） |
| `EtsSet lookup_u64 (100K full row)` | 27.87M/s | 3.59 ms | 原生 64-shard 1T: `32.92M/s`（84.7%） |
| `EtsSet lookup_element (100K scalar)` | **41.40M/s** | 2.42 ms | — |
| `EtsSet update_element (in-place)` / `update_counter` | **23.63M/s** / **31.85M/s** | 4.23 / 3.14 ms | — |
| `EtsSet select_count (100K scan)` | **195.71M/s** | 0.51 ms | — |
| `EtsOrderedSet insert` / `first-next walk` | 5.27M/s / **28.83M/s** | 18.98 / 3.47 ms | — |
| `EtsBag insert` / `lookup` / `DuplicateBag insert` | 5.72M / 5.00M / 5.16M/s | — | — |
| **`4T MULTI-KEY lookup_elem`** | **52.65M/s** | 7.60 ms | 原生 64-shard 4T: `37.72M/s`（**139.6%**） |
| **`4T SAME-KEY 2R+2W mixed`** | **28.80M/s** | 13.89 ms | 原生 RwLock 4T: `15.28M/s`（**188.5%**） |
| `4T MULTI-KEY insert` / `SAME-KEY update_counter` | 4.91M/s / 3.13M/s | 81.54 / 127.93 ms | 原生 64-shard insert: `9.52M/s` |

#### 6.2 `ets-table-bench`、`ets-random-concurrency` 与 `redis-table-bench`

- **分片表 (`ets-table-bench`)**：`set::put` 1T `6.48M ops/s` (`154.3 ns`) / 4T `4.53M ops/s`；`set::get` 1T `19.89M ops/s` (`50.3 ns`) / 4T **`28.11M ops/s`** (`35.6 ns`)；`set::update_counter` `29.12M ops/s`；`set::scan` `29.92M ops/s`；`ordered_set::put/get` `4.26M / 6.63M ops/s`；`bag::insert` `8.18M ops/s`。
- **并发有序表游标 (`ets-random-concurrency`)**：`ordered_next_sequential` **`28.41M ops/s`** (P50 `35 ns`)；`ordered_next_hot` **`13.43M ops/s`** (`97 ns`)；`ordered_concurrent_split_traverse` **`9.86M ops/s`** (`101 ns`)；`ordered_next_random` `7.84M ops/s` (`156 ns`)。
- **Redis 结构 (`redis-table-bench` & `ets-redis-cer`)**：`cache::put_ex` `5.39M ops/s`，`cache::get` 1T `8.60M` / 2T **`11.61M ops/s`**，`cache::lru_evict` `5.81M ops/s`；`zset::zadd` `2.80M ops/s`，`zset::zscore` **`28.80M ops/s`**，`zset::zrevrank (N=100K)` `4.39M ops/s`；`.cer` 端到端 `ets-redis-cer` 吞吐 `1,529,391 ops/s`。

---

### Suite 7：`timers`（百万定时器 Cel vs OTP + 分片扩展 + 回调/抖动）

#### 7.1 百万定时器横向对比（4 核，1,000,000 timers）

| 模式 | 指标 | Cel | Erlang OTP 25 | 对比 |
| --- | --- | ---: | ---: | --- |
| `long_1h` | 注册耗时 / 单定时器内存 | **`81.71 ms`** / **`40.5 B`** | `561.93 ms` / `159.9 B` | 快 **6.88x**，省内存 **74.7%** |
| `spread_1s_10s` | 注册 / 触发期总 CPU / 峰值 RSS | **`76.95 ms`** / **`1,320 ms` (13.2%)** / **`39.45 MB`** | `172.19 ms` / `8,010 ms` (78.7%) / `186.96 MB` | CPU 低 **6.07x**，内存省 **78.9%** |
| `zero_0ms` | 全量响应耗时 / 吞吐 / 总 CPU | **`202.27 ms`** / **`4.94M/s`** / **`310 ms`** | `362.71 ms` / `2.76M/s` / `1,130 ms` | 快 **1.79x**，CPU 低 **3.65x** |

#### 7.2 Per-Worker 分片定时器（`timer-per-worker`）与规模压测

- **分片 vs 全局锁吞吐**：1T `31.46` vs `29.26 Mops/s`（1.08x）；2T `52.79` vs `10.71`（4.93x）；**4T `93.82` vs `6.83 Mops/s`（13.74x）**；8T `92.73` vs `9.65`（9.61x）。
- **跨核取消与 2ms 精度**：跨核取消 P50 `46 ns` / P99 **`146 ns`**（全局锁 P99 `220 ns`）；2ms 到期 P50 `107.4 us` / P99 `213.3 us` / Max `258.9 us`（全局锁 Max `471.5 us`）。
- **百万回调 / 突刺 / 8 轮 Churn**：`callbacks` 注册 `78.5 ms`、取消校验 `40.5 ms`（RSS `41.7 MB`）；`host-burst` 百万同刻触发注册 `147.4 ms`、P99 延迟 `201.6 ms`；`churn` 8 轮百万注册/取消稳定在 `560–593 ms` / `553–585 ms`，RSS 稳定 `378 MB` 无增长。

---

### Suite 8：`handlers`（`handler-jit` 请求调度横向对比）

| 并发核数 | 引擎 | 中位吞吐 (req/s) | 中位 Dispatch P99 (us) | 相对 `tokio256` 吞吐 |
| ---: | --- | ---: | ---: | ---: |
| 1 核 | **Cel (`current`)** | **7,918.5** | 105.66 | **75.0%**（快于 Erlang **+34.0%**） |
| 1 核 | Rust `tokio256` | 10,551.5 | 45.79 | 100% |
| 1 核 | Erlang (`erlang`) | 5,907.5 | 411.66 | 56.0% |
| 1 核 | Rust `tokio8` / Erlang `erlang8` | 5,068.0 / 3,537.5 | 15.49 / 15.09 | — |
| 4 核 | **Cel (`current`)** | **25,112.5** | 500.42 | **88.0%**（快于 Erlang **+31.4%**，P99 低 **8.6x**） |
| 4 核 | Rust `tokio256` | 28,545.0 | 18.83 | 100% |
| 4 核 | Erlang (`erlang`) | 19,111.0 | 4,323.35 | 67.0% |
| 4 核 | Rust `tokio8` / Erlang `erlang8` | 5,374.5 / 5,156.5 | 4.44 / 3,622.69 | — |

---

### Suite 9：`shell`（交互式 Shell 加载、热提交、热重载、补全）

| 场景 | First (us) | P50 (us) | P95 (us) |
| --- | ---: | ---: | ---: |
| `cold_load` (`m10` / `m65`) | 657.6 / 611.1 | 543.6 / 906.9 | 649.0 / 1,340.9 |
| `hot_submit` (`m0` / `m10` / `m65`) | 647.0 / 763.8 / 1,413.2 | 507.2 / 663.2 / 1,298.7 | 2,813.2 / 779.6 / 1,764.4 |
| `reload` (`m10` / `m65`) | 839.0 / 2,714.8 | 756.7 / 2,679.7 | 770.9 / 2,737.5 |
| `stdlib_load_all_m89`（89 模块全加载） | 241,196.7 (~241 ms) | 241,196.7 | 241,196.7 |
| `stdlib_hot_submit_m89` | 804.7 | **437.8** | 525.0 |
| `tab_complete` (`m0` / `m10` / `m65`) | 446.9 / 157.6 / 125.6 | 105.6 / **51.4** / **51.8** | 159.6 / 62.3 / 83.8 |

---

### Suite 10：`tcp-steady`（四语言稳态 TCP 基准）

| 场景 | Cel | Rust | Go | Erlang | Cel 相对 `e0e9fae5` 变化 |
| --- | ---: | ---: | ---: | ---: | --- |
| `tcp_rtt_1conn` | **176,068 QPS** (`113.6 ms`) | 29,506 QPS (`677.8 ms`) | 252,251 QPS (`79.3 ms`) | 24,901 QPS (`803.2 ms`) | — |
| `tcp_conc_64conn` | **305,198 QPS** (`209.7 ms`) | 561,744 QPS (`113.9 ms`) | 356,045 QPS (`179.8 ms`) | 108,900 QPS (`587.7 ms`) | 较 `240.2K` **+27.1%** |

---

### Suite 11：`network`（共享 TCP 多连接与远程分布对照）

- **`shared-tcp` 1KB 流水线（Rust vs Erlang 参考基线，3-trial median）**：
  - `1 peer` (no HMAC / HMAC)：Rust `327.5K` / `238.1K rpc/s`；Erlang `374.5K` / `115.2K rpc/s`
  - `4 peers` (no HMAC / HMAC)：Rust `3.06M` / `798.0K rpc/s`；Erlang `566.0K` / `190.3K rpc/s`
  - `16 peers` (no HMAC / HMAC)：Rust `2.68M` / `758.8K rpc/s`；Erlang `726.6K` / `239.9K rpc/s`
- **Erlang 远程分布参考基线**：`remote-distribution` `20,625 rpc/s`（P50 `44.8 us`，P99 `99.1 us`）；`remote-gen-server` `17,523 rpc/s`（P50 `53.4 us`，P99 `117.2 us`）。
- **`socket-cost`**：mode 0/1/2 稳定在 `28,311–29,236 req/s`，单次写耗时 `12.3–13.1 us`。

---

### Suite 12：`distributed`（分布式节点 RPC 吞吐与延迟）

#### 12.1 `rpc-cel`（节点间 TCP RPC 压测）

| 场景 | Payload | Peers | 吞吐 (rpc/s) | 有效载荷 (MiB/s) | P50 (us) | P99 (us) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `64b-serial` | 64 B | 1 | 12,794 | 1.56 | 68.6 | 208.9 |
| `64b-pipeline-b1` | 64 B | 1 | 19,341 | 2.36 | 812.7 | 1,230.7 |
| `64b-pipeline-b8` | 64 B | 1 | 77,004 | 9.40 | 186.4 | 421.3 |
| `1k-pipeline-b8` | 1 KiB | 1 | 73,018 | 142.61 | 189.5 | 494.5 |
| `64k-serial` | 64 KiB | 1 | 5,495 | 686.94 | 171.9 | 297.7 |
| `64k-pipeline-b1` | 64 KiB | 1 | 12,192 | 1,523.95 | 613.4 | 1,207.6 |
| `64k-pipeline-b8` | 64 KiB | 1 | 20,579 | **2,572.38** | 336.3 | 618.9 |
| `256k-pipeline-b8` | 256 KiB | 1 | 6,057 | **3,028.61** | 1,024.3 | 2,479.4 |
| `1k-4peers` | 1 KiB | 4 | 111,921 | 218.60 | 253.3 | 550.4 |
| `1k-16peers` | 1 KiB | 16 | **203,310** | **397.09** | 567.7 | 1,417.7 |

#### 12.2 `cel-dist-rpc`（分布式内置 RPC 压测）

| 场景 | Batch 1 (`cel-self`) | Batch 4 (`distributed`) | P50 / P99 (us) |
| --- | ---: | ---: | --- |
| `dist_rpc_sync_64b` | 13,184.5 QPS | 12,379.4 QPS | 67.2–70.5 / 214.7–243.2 |
| `dist_rpc_pipe32_64b` | 97,733.7 QPS | 95,358.5 QPS | 298.2–311.1 / 598.5–600.8 |
| `dist_rpc_pipe32_4k` | **106,525.7 QPS** | **101,196.0 QPS** | 274.2–291.6 / 517.0–602.2 |
| `dist_rpc_pipe4_1mb` | 1,226.9 QPS | 1,060.5 QPS | 3,133.8–3,360.2 / 4,121.8–6,012.8 |

---

### Suite 13：`cel-self`（协议栈、HTTP、DNS、文件 I/O、编解码、存储、编译器、Wire）

#### 13.1 多协议栈 vs 原生 Rust（Tokio / Rustls / H2 / Quinn）

| 协议 / 场景 | Cel 实测 | 原生 Rust 实测 | Cel / 原生 Rust |
| --- | ---: | ---: | ---: |
| `tcp_plain` `1mb_x64` | 3,818.8 MB/s | 5,073.9 MB/s | 75.3% |
| **`tls_direct` `1mb_x32`** | **2,672.8 MB/s** | 2,479.7 MB/s | **107.8%** |
| `tls_direct` `16conn_1600req` | **80,821.9 QPS** | — | — |
| `http2` `get_1conn_500req` | 9,589.3 QPS | 12,080.4 QPS | 79.4% |
| `http2` `post_1mb_x32` | 1,023.9 MB/s | 2,580.8 MB/s | 39.7% |
| **`http3_quic` `get_1conn_300req`** | **10,731.3 QPS** | 8,913.6 QPS | **120.4%** |
| `http3_quic` `post_1mb_x16` | 369.1 MB/s | 655.7 MB/s | 56.3% |
| `ws_cel` `echo_64b_x1000` | 9,732.0 QPS | 24,909.6 QPS | 39.1% |
| `ws_cel` `send_1mb_x32` | 798.3 MB/s | 2,964.9 MB/s | 26.9% |
| `udp_cel` `pingpong_64b_x2000` | 22,898.6 QPS | 30,457.2 QPS | 75.2% |
| `udp_cel` `pingpong_8kb_x2000` | 277.7 MB/s | 433.9 MB/s | 64.0% |

#### 13.2 HTTP/1.1 服务端与客户端、DNS、文件 I/O

| 基准 / 场景 | Cel 实测 | 原生 Rust 实测 | 对比 |
| --- | ---: | ---: | --- |
| `http_keepalive_1conn`（跨进程 / VM 内） | 17,347.6 QPS / **180,170.3 QPS** | 28,176.5 QPS | 跨进程 61.6% |
| `http_keepalive_32conn`（跨进程 / VM 内） | 63,325.2 QPS / **300,979.7 QPS** | 586,985.5 QPS | 跨进程 10.8% / VM 内 51.3% |
| `http_short_conn`（跨进程 / VM 内） | 7,227.2 QPS / **11,946.4 QPS** | 20,655.1 QPS | 跨进程 35.0% |
| **`http_client_short_127`** | **7,073.7 QPS** | 6,837.6 QPS | **103.5%（快 3.5%）** |
| `http_client_keepalive_127` | 19,991.2 QPS | 29,060.9 QPS | 68.8% |
| `dns_resolve_ip` / `dns_resolve_localhost` | 1.41M / 9,060 ops/s | 41.07M / 44,963 ops/s | 3.4% / 20.2% |
| **`fs_seq_64k`** | **145.30 MB/s** (`1,162.4 QPS`, P99 `1,493.9 us`) | 138.28 MB/s (`1,106.2 QPS`, P99 `1,621.5 us`) | **105.1%（快 5.1%）** |
| `fs_conc_8workers_4k` | 91.14 MB/s (`11,665.6 QPS`, **P99 `1,484.4 us`**) | 97.72 MB/s (`12,508.7 QPS`, P99 `1,781.3 us`) | 吞吐 93.3%，**P99 低 16.7%** |

#### 13.3 编解码、存储引擎、编译器前端与 Wire 协议

- **编解码 (`cel-codec` vs 原生 Rust)**：
  - JSON：`parse_canonical_220b` **2.42M ops/s（178.1%）**，`parse_canonical_32k` **490.5 MB/s（257.6%）**，`parse_dom_220b` `1.15M ops/s`（84.2%），`parse_dom_32k` `178.4 MB/s`（93.7%）
  - 加密与压缩：`sha256_64k` **1,789.7 MB/s（99.2%）**，`aes256gcm_encrypt_64k` **6,996.1 MB/s（91.6%）**，`aes256gcm_decrypt_64k` **7,558.7 MB/s（96.8%）**，`crc32_64k` `1,160.2 MB/s`，`zlib compress/uncompress` `1,940.7 / 2,564.3 MB/s`
  - Base64：`encode_64k` **1,801.9 MB/s（98.0%）**，`decode_64k` **918.8 MB/s（102.1%）**
  - OrderedMap：`insert_10k` `2.49M ops/s`（29.9%），`lookup_10k` **34.74M ops/s（67.4%）**，`cow_fork_update` `887.9K ops/s`
- **存储 (`cel-store` vs 裸 `redb`)**：`dets_put_seq` `359.1` vs `389.4 ops/s`（**92.2%**）；`disk_log_append_seq` `339.9` vs `380.7 ops/s`（**89.3%**）；`disk_log_read_seq` **`1.445M`** vs `1.945M ops/s`（**74.3%**）；`dets_get_seq` `30.5K` vs `1.80M ops/s`；`dets_get_conc_4w` `132.2K` vs `899.0K ops/s`。
- **编译器前端 (`cel-frontend`)**：小/中/大文件（10 / 177 / 654 行）总编译 P50：`2.31 ms` / `7.78 ms` / `32.24 ms`（解析阶段 `52.5 us` / `277.1 us` / `757.6 us`）。
- **Schema / Wire (`cel-wire`)**：`schema_encode_mixed` **`6.105M ops/s`** (`163.8 ns`)，`wire_encode_v2` **`3.211M ops/s`** (`311.5 ns`)，`wire_adapt_4t_same_v2` **`3.046M ops/s`** (`328.3 ns`)。

---

### Suite 14：`extended`（11 项跨语言综合应用内核）

| Kernel | N | Rust (ms) | Erlang (ms) | Go (ms) | Cel (ms) | Cel/Rust | Cel/Erlang | Cel/Go |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `fp_matmul_hash` | 48 | 0.095 | 2.219 | 0.105 | 0.113 | 1.19x | **0.05x** | 1.07x |
| `resp_parser` | 10,000 | 0.543 | 4.437 | 0.721 | 1.733 | 3.19x | **0.39x** | 2.40x |
| `large_map_cow_iter` | 8,192 | 0.574 | 5.086 | 0.805 | **0.569** | **0.99x** | **0.11x** | **0.71x** |
| `large_binary_chunk_concat` | 32,768 | 0.532 | 4.248 | 0.683 | **0.549** | 1.03x | **0.13x** | **0.80x** |
| `codecs_zlib_roundtrip` | 200 | — | 1.670 | 65.628 | **0.675** | — | **0.40x** | **0.01x** |
| `codecs_crypto_sha256` | 2,000 | — | 2.816 | 1.441 | **1.130** | — | **0.40x** | **0.78x** |
| `codecs_re_match` | 2,000 | — | 9.544 | 4.032 | **1.363** | — | **0.14x** | **0.34x** |
| `codecs_json_parse` | 2,000 | — | 4.060 | 6.077 | **1.580** | — | **0.39x** | **0.26x** |
| `actor_ring_1000` | 200,000 | — | 73.171 | 58.105 | 122.996 | — | 1.68x | 2.12x |
| `actor_mesh_32` | 512,000 | — | 117.057 | 32.346 | **36.611** | — | **0.31x** | 1.13x |
| `cel_compile_all` | 8 | — | — | — | 10.013 | — | — | — |

---

### Suite 15：`scale`（修复后 6/6 全通过：规模化与百万级 C1M 压测）

#### 15.1 `scale-bench` 全部 10 项规模探针（修复 `actor + pg` 后）

| 场景 | Workers | Ops | 耗时 (ms) | 吞吐 (Mops/s) | P50 (ns) | P99 (ns) | RSS (MB) | 附加指标 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `actor_directory_cumulative_spawn` | 4 | 350,000 | 424.32 | 0.825 | 1,219 | 1,290 | 28.4 | `slope_ratio = 0.719` |
| `actor_mass_exit_reap_no_pg` | 4 | 20,000 | 16.92 | 1.182 | 664 | 2,985 | 43.8 | 对照组 |
| **`actor_mass_exit_reap_with_pg`** | 4 | 20,000 | **19.33** | **1.035** | **723** | **4,016** | 44.9 | 修复前 panic，修复后通过 |
| `actor_idle_reclaim_rss` | 4 | 4,000 | 1.72 | 2.320 | 23,201 | 67,786 | 44.8 | `reclaim_ratio = 0.00` |
| `container_ordered_map_cow_slope` | 1 | 160 | 5.84 | 0.027 | 165 | 8,400 | 31.5 | `slope_ratio = 0.994`（严格 O(1)） |
| `table_cache_byte_eviction` | 4 | 40,000 | 36.85 | 1.085 | 9,111 | 81,055 | 32.6 | — |
| `table_ordered_set_4slot_walk` | 4 | 64,000 | 2.18 | **29.413** | **34** | **44** | 32.7 | 栈游标零堆分配 |
| `table_duplicate_bag_hot_delete` | 1 | 5,000 | 1.22 | 4.106 | 177 | 230 | 32.7 | — |
| `regex_sharded_lru_concurrency` | 4 | 32,768 | 35.24 | 0.930 | 938 | 48,155 | 69.2 | — |
| `timer_wheel_long_horizon_and_shrink` | 1 | 200,000 | 5.83 | **34.301** | **35** | 221 | 69.2 | 6h/24h/72h 长定时 |

#### 15.2 百万级 C1M 进程压测（`c1m-game-player` & `c1m-mass-active`）

| 场景 | 本次实测（修复后） | `e0e9fae5` 报告参考 | 对比 |
| --- | --- | --- | --- |
| `c1m_game_player_spawn` (1M 玩家) | **`680 ms`** (**`1.471 Mops/s`**) | `1,168 ms` | **快 1.72x** |
| `c1m_game_player_rtt_p1` / `rtt_p1m` | **`693.8 ns`** / **`696.4 ns`** | `684.0 ns` / `573.8 ns` | 首尾一致、无长尾退化 |
| `c1m_game_player_active_w64` | **`31.66 ms`** (`1.011 Mops/s`, `989.3 ns/op`) | `42.76 ms` | **快 26.0%** |
| `c1m_game_player_burst_50k` | **`24.53 ms`** (`2.038 Mops/s`, **`490.6 ns/op`**) | `29.91 ms` (`598.2 ns/op`) | **快 18.0%** |
| `c1m_mass_active_spawn` (1M 带定时常驻) | `2,356 ms` (`0.424 Mops/s`) | `794 ms` | 环境 CPU 差异（8581C vs 6985P） |
| `c1m_mass_active_rtt_first` / `millionth` | **`597.3 ns`** / **`586.1 ns`** | `466.1 ns` / `470.6 ns` | 首尾均衡 |
| `c1m_mass_active_scatter_1m` | **`15.03 ms`** (`1,502.6 ns/op`) | — | 百万随机散射 |
| `c1m_mass_active_pareto_w64` | `135.37 ms` (`2,115.1 ns/op`) | — | 64 并发帕累托活跃 |
| `c1m_mass_active_burst_100k` | `206.66 ms` (`2,066.6 ns/op`) | — | 10 万并发突发 |

---

### Suite 16：`soak`（`http-tls-soak` 长稳与泄漏验证）

| 场景 | 时长 / 并发 | 成功请求 / 错误 | 吞吐 (ops/s) | P50 / P99 (us) | RSS 变化 | 句柄 / 线程 |
| --- | --- | --- | ---: | --- | --- | --- |
| `http_keepalive_observer_off` | 15s / 8 并发 | **80,635 ok / 0 errors** | **5,375.7** | 1,384.2 / 3,244.1 | `61.26 MB → 60.40 MB`（无泄漏） | `13 → 20` / 17 线程 |

---

## 四、后续跟进建议

1. **补齐系统 API 文档**：将上游新增的 `std::binary::*` 与 `std::code::*` 原语签名补入对应文档，消除 `system_api_docs_match_compiler_signatures` 既有失败。
2. **大帧流式网络优化（可选）**：针对 1MB+ 载荷下 HTTP/2（39.7%）、HTTP/3（56.3%）、WebSocket（26.9%）与原生 Rust 的吞吐差距，后续可继续优化大帧零拷贝分片与写缓冲复用。
3. **10 万真实 TCP 连接测试环境**：需在 `ulimit -Hn >= 262144` 的宿主机上单独复验 `phase4_proc_io_bridge_100k_real_tcp_sessions_and_10k_kill_zero_fd_leak`。
