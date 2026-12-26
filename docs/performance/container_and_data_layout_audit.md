# Cel 全仓四大有限闭集 100% 销账式全景架构审计与统一重构总方案

本文档基于**代码基线 `9c4ed259`**（后续 `90256b6e` $\rightarrow$ `c769a1b2` $\rightarrow$ `c919014a` $\rightarrow$ `53238589` 均为纯文档演进提交，源码行号零漂移；历史实测硬件：Intel Xeon Platinum 8481C，48 KiB L1d / 64 页 L1 dTLB / 2 MiB L2），对全仓 **四大有限闭集（`src/` 下全部 `54/54` 个核心与工具 Crate、`19/19` 种 `ValueShape` × `5/5` 套存续执行引擎、`65` 行 / `68` 处入口值编解码慢路径标识符、`stdlib/std/` 下全部 `87/87` 个 `.cer` 标准库模块）** 完成逐项销账式源码普查，完整归档 **48 项底层数据组织与运行时断层**、**十二大统一架构支柱（含 10 条 P0 级安全/并发硬不变量与 3 条 P1 级物理布局契约）**、**六批次实施路线图**、**六道自动化门禁** 以及 **48 项全映射主索引表**。

---

## 零、全仓四大有限闭集 100% 销账总台账（含核查口径与精确计数）

> **Workspace 包范围说明**：根目录 `Cargo.toml` 共包含 **66 个 Workspace 成员包**，由 `src/*` 下的 **54 个核心/运行时/工具 Crate** 与 `examples/*` 下的 **12 个示例包**组成。以下闭集一至闭集三完整核销 `src/` 下全部 **`54/54` 个 Crate（`15` 个编译器与 VM Crate + `39` 个其余运行时/宿主/存储/网络/分布式 Crate = `54`，零跨组重复计数）**。

### 1. 闭集一 & 二：编译器前端与 `19` 种 `ValueShape` × `5` 套存续执行引擎（`15/15` 编译器/VM Crate + 入口值编解码慢路径）

- **15/15 编译器与核心虚拟机 Crate 核销（`13` 个 `celc-*` + `cel-nested-vm` + `cel-async-vm`）**：
  - **检出优化源头或运行期隐患（6 个）**：
    1. `celc-ownership`（`await` 严禁借用视图 `#27`）；
    2. `celc-mir`（`clone_elision.rs` 严苛准入与 $O(K^2)$ 熔断 `#26`、`value_wire.rs` `#24`、`codecs/heap_codec` `#9/#11`）；
    3. `celc-async-mir`（跨段 `carry` 强制按值克隆且拒收捕获 `#27`）；
    4. `celc-continuation`（`FrameType` 仅支持 4 种标量 `#27`）；
    5. `cel-nested-vm`（承载 5 套执行引擎、`cranelift_jit`、`async_actor`、`ets_bridge`、`persistent_term` `#32` 及 `actor_dedup` `#34`）；
    6. `cel-async-vm`（`PlanMachine` 仅支持 4 种标量帧类型 `#27`）。
  - **核实无独立数据布局热路径隐患（9 个，附核查依据）**：
    - `celc-actor`（编译期 Actor 契约生成，含遗留死标志 `llvm_core`）；
    - `celc-cli`（编译器 CLI 入口；`src/celc-cli/src/main.rs:90-99` 已将 **19 条** LLVM/原生构建子命令——`build`、`build-project`、`emit-llvm`、`emit-project-llvm`、`emit-async-llvm`、`run-native`、`actor-arb-sign` 及 12 条 `*-llvm-*`——全部硬编码退役报错；**全仓确认不存在 `celc-llvm` Crate**）；
    - `celc-compat`（纯编译期热升级 v1-to-v2 Schema 兼容校验）；
    - `celc-effects`（纯编译期副作用静态检查）；
    - `celc-hir`（前端语义降级，无运行期分配）；
    - `celc-lexer`（字节切片词法扫描，仅编译期运行）；
    - `celc-packager`（离线将预编译动态库与契约元数据做 Ed25519 `.arb` 签名打包，无运行期热路径）；
    - `celc-parser`（编译期语法解析与单态化 AST 构建）；
    - `celc-project`（离线闭世界静态模块链接器）。
- **19/19 `ValueShape` × 5/5 存续执行引擎核销**：
  - **19 种 `ValueShape`（`celc-mir/src/sum_layout.rs:22-38`）**：`I64`, `U64`, `Narrow`, `Wide`, `Float`, `Bool`, `Char`, `Text`, `HeapText`, `Atom`, `Vector`, `Map`, `Binary`, `Array`, `Slice`, `Option`, `Result`, `Struct`, `Enum`。
  - **5 套存续执行引擎（`src/cel-nested-vm/src/`）**：① `cranelift_jit/lower.rs`（同步叶函数 Tier-1 JIT）；② `cranelift_jit/proc_stackless.rs`（C1M 无栈进程 JIT）；③ `resumable_jit.rs` + `scalar.rs`（可挂起标量窗口 JIT）；④ `eval_bytecode.rs` + `eval_compiled.rs`（字节码 VM）；⑤ `eval.rs`（MIR 解释器，另附受限 4 标量 `cel-async-vm::PlanMachine`）。
- **入口值编解码慢路径（`decode_entry_value | encode_entry_value | jit_value_codec_slow`）精确机器核销**：
  - 在 `src/cel-nested-vm/src/cranelift_jit*` 中共命中 **65 行、68 个标识符 token（= 3 处函数定义 + 8 处 `use` 导入 + 1 处注释 + 56 处实际调用）**：
    - `cranelift_jit.rs`：29 行 / 29 token（2 处定义 + **27 处调用**，含内部递归与顶层进出边界）；
    - `cranelift_jit/host_call.rs`：13 行 / 14 token（2 处导入 + **12 处调用**，见 `#15/#30`）；
    - `cranelift_jit/map.rs`：7 行 / 7 token（**7 处调用**，对应 `JitMap::Host` 写入回退，见 `#30`）；
    - `cranelift_jit/codecs.rs`：5 行 / 6 token（1 处定义 + 2 处导入 + **3 处调用**，见 `#11/#12/#14`）；
    - `cranelift_jit/host_heap.rs`：5 行 / 6 token（2 处导入 + **4 处调用**，见 `#9/#24`）；
    - `cranelift_jit/proc_stackless.rs`：5 行 / 5 token（2 处导入 + **3 处调用**）；
    - `cranelift_jit/flat_msg.rs`：1 行 / 1 token（1 处注释引用，0 调用）。
  - 另核实宿主异步 I/O 返回值树装箱枚举 `FiberIoReply::Value`：全仓字面共 **21 处**（`cranelift_jit/host_call.rs` **19 处**、`owned_async.rs` **2 处**，见 `#30`）。

### 2. 闭集三：其余全部 `39/39` 个运行时、调度、存储、网络与分布式 Crate 核销（`25` 干净 + `14` 隐患 = `39`）

- **已核实底层设计优良或属冷控制面（25 个 Crate，逐项附核查口径）**：
  1. `cel-abi`（纯 `#[repr(C)]` FFI 类型与函数指针声明，0 运行期分配）；
  2. `cel-allocator`（`<=512 KiB` 走 MiMalloc 且已禁 THP，大块走 System 分配器）；
  3. `cel-app`（宿主程序加载与重放窗口控制面，不在 C1M 消息热路径）；
  4. `cel-arb`（启动/发布期 Ed25519 + SHA-256 签名校验冷路径）；
  5. `cel-async-host`（外部 Rust 宿主异步会话管理控制面）；
  6. `cel-cache`（实为原生动态库磁盘暂存 `ImageCache` 冷路径；运行期 `cache_table` 在 `cel-table/src/cache.rs`，且其 `get` 已确认采用分片读锁 + 原子 `fetch_max`，无全局 `Mutex`）；
  7. `cel-cli`（顶层命令行参数分发入口）；
  8. `cel-code-lifetime`（`CodeRegistry` 仅在模块加载/热更切换时访问）；
  9. `cel-counter`（发布期单调计数器落盘工具，纯冷路径）；
  10. `cel-eval`（CLI/测试驱动与宿主求值入口层，运行期热点均下沉至 `cel-nested-vm`）；
  11. `cel-inbox`（持久化收件箱与尾恢复组件，不在内存态 C1M 热路径）；
  12. `cel-lifecycle`（镜像驻留登记控制面）；
  13. `cel-loader`（动态库加载期 64 KiB 栈缓冲流式哈希校验冷路径）；
  14. `cel-mailbox`（已实现侵入式双链表 + `by_tag: HashMap<K, TagList, FastBuildHasher>` 预期 $O(1)$ 标签选择性接收）；
  15. `cel-noded`（节点发现守护进程 `main` 启动壳，核心逻辑在 `cel-distributed`）；
  16. `cel-release`（版本准入与无状态路由校验控制面）；
  17. `cel-scheduler`（工作窃取调度器，热字段均已 `CachePadded` 隔离并提供无锁原子统计视图）；
  18. `cel-schema`（冷路径快照/契约 Schema 定义）；
  19. `cel-store`（实为不可变快照文件存储 `SnapshotStore` 冷路径，非 `dets`）；
  20. `cel-supervisor`（监督树子进程表走读多写少 `RwLock`，仅崩溃重启时写）；
  21. `cel-timer`（已实现按 Worker 分片的 6 层 64 槽位图分层时间轮 `HierarchicalWheel`，24B 紧凑侵入式节点）；
  22. `cel-upgrade`（`VersionedActorRoute` 仅热升级切换时获取写锁）；
  23. `cel-value-audit`（30 行诊断用分配器包装工具）；
  24. `cel-value-runtime`（除已归入 `#24` 的 `heap_fast.rs:402` `value_wire` 回退外，无独立锁或容器退化）；
  25. `cel-wire`（`WireRegistry` 读写分离且 `encode` 已预分配 `Vec::with_capacity`）。
- **检出锁竞争、双重清零、帧拷贝或结构退化隐患（14 个独立 Crate，归入 `#7` 及 `#31–#40`）**：
  `cel-coro` (`#40`), `cel-distributed` (`#39`), `cel-effects-executor` (`#35`), `cel-io` (`#35`), `cel-memory` (`#31`), `cel-native-adapter` (`#40`), `cel-native-async` (`#40`), `cel-net` (`#37`), `cel-proc` (`#34`), `cel-protocol` (`#36`), `cel-rpc` (`#38`), `cel-runtime` (`#40`), `cel-table` (`#7/#33`), `cel-tls` (`#37`)。（注：`#32` `persistent_term` 与 `#34` `actor_dedup` 位于闭集一的 `cel-nested-vm` 中，不在此处重复计入 Crate 数。）

### 3. 闭集四：`stdlib/std/` 全部 `87/87` 个 `.cer` 标准库模块核销（共 9,641 行）

- **已核实无标准库 `.cer` 层算法或数据布局缺陷（41 个模块，按核查依据分两类）**：
  - *纯宿主/编译器内建薄转发（31 个，`.cer` 层仅做类型签名转发，关联宿主层隐患已单列）*：`atomic.cer`, `bag_table.cer`, `binary.cer`, `cache_table.cer`, `code.cer`, `crypto.cer`, `distributed.cer`, `dns.cer`, `duplicate_bag_table.cer`, `file.cer`, `hex.cer`, `http.cer`, `http2.cer`, `http3.cer`, `io.cer`, `io_lib.cer`, `json.cer`（宿主层见 `#11`）, `math.cer`, `mutex.cer`, `observer.cer`, `ordered_set_table.cer`, `os.cer`, `persistent_term.cer`（宿主层见 `#32`）, `process.cer`, `tcp.cer`, `time.cer`, `tls.cer`, `udp.cer`, `ws.cer`, `zlib.cer`, `zset_table.cer`（宿主层见 `#33`）。
  - *纯标量/零额外克隆控制流或内联代数投影（10 个）*：`cel.cer`, `config.cer`, `debug.cer`, `filelib.cer`, `gen_server.cer`（直跑 C1M `receive` 循环无多余状态克隆）, `option.cer`, `result.cer`, `sys.cer`, `timer.cer`, `unicode.cer`（`31 + 10 = 41` 个）。
- **检出算法复杂度、数据表示、循环克隆或隐式序列化隐患（46 个模块，完整映射至 `#5, #9, #10, #12, #13, #14, #23` 与 `#41–#48`）**：
  `application.cer`, `base64.cer`, `bigint.cer`, `calendar.cer`, `csv.cer`, `decimal.cer`, `dets.cer`, `disk_log.cer`, `erpc.cer`, `ets.cer`, `filename.cer`, `fs.cer`, `gb_trees.cer`, `gen_statem.cer`, `glock.cer`, `http1.cer`, `http_client.cer`, `list.cer`, `lists.cer`, `logger.cer`, `maps.cer`, `node_message.cer`, `ordsets.cer`, `pg.cer`, `port.cer`, `process_dict.cer`, `proplists.cer`, `queue.cer`, `rand.cer`, `re.cer`, `sets.cer`, `stack.cer`, `string.cer`, `supervisor.cer`, `table.cer`, `template.cer`, `term.cer`, `test.cer`, `toml.cer`, `tree.cer`, `uri_string.cer`, `utTc.cer`, `vec.cer`, `xml.cer`, `yaml.cer`, `zip.cer`（`41 + 46 = 87/87` 精确闭合）。

---

## 一、六维正交场景矩阵（从编译器前端、单容器基准到生产级分布式 Actor）

| 正交维度 | 分档与微观物理拐点 | 已达峰值象限 | 核心盲区与生产退化触发点 |
| --- | --- | --- | --- |
| **A. 数据、枚举与各类数组形态** | A1 单槽标量 · A2 定长数组 `[T; N]` (`<=64B` vs `[0; 1024]`) · A3 窄标量/大整数 (`Vec<u8..f32>`, `Wide`, `BigInt`) · A4 变长字节/文本/切片 (`CowBinary`, `CowText`, `Slice`) · A5 混合 `Struct` 与 JIT 槽位下的 `Enum/Option` · A6 动态递归 `Term / Json / List` | A1 标量；`CowBinary` 零拷贝切片 | `[f64; 3]` 变堆 `JitVec`；`[0; 1024]` 1,025 次 C 调用；`Vec<u8>` 占 8B/元素膨胀 8×；JIT 64 位槽位下不对称 `Enum` 占满 104B、`Option<bool>` 占 16B；`BigInt` 每 `u64` 仅存 1 位十进制（膨胀 19×） |
| **B. 容器与标准库模块家族** | B1 连续序列 (`Vec/lists/proplists/Ordsets`) · B2 哈希关联 (`Map/Sets/Pdict`) · B3 树与队列 (`GbTree/Queue/tree`) · B4 并发表与存储 (`ETS/Table/ZSet/Bag/Cache/PTerm/Dets`) | 标量 CRUD、`Atomic`、`CacheTable` 读、`Mailbox` 标签接收、`ShardedTimer` | `GbTree` AoS 大值混排；`vec:dedup` / `lists:uniq` $O(N^2)$；`lists:sort/2` 单次比较 3× 克隆；`ets:match` 用两次 `term_to_binary` 判等；`persistent_term` 与 `ZSetTable` 全局单 `RwLock` |
| **C. 所有权、克隆消除与左值链** | C1 独占原地写与逐跳唯一链式左值 (`state.items[i].tags[j] = x`) · C2 编译器 `clone_elision`（跨分支/循环/`await`） · C3 快照共享 · C4 CoW 分支单点写 · C5 长循环八表水位 | 单基本块纯标量 Copy 输出只读借用；顶层 `Vec` 原地写 | `clone_elision.rs` 遇非 Copy 字段、`if/match` 分支、循环或 `await` 立即放弃消除；非标量 `Map` 克隆 $O(N \times M)$；持外层容器关闭 `loop_arena_rewind` |
| **D. Actor 状态与 `value_wire` 触发层** | D1 C1M `proc_stackless` 挂载/卸载 (`SlimActorHeap <= 128B`，0 次 `value_wire`) · D2 旧版 `actor Name` (`async_actor.rs` + `ActorStore`) · D3 `hibernate()` 收缩与大扇出 `links/monitors` · D4 `.cer` 隐式 `value_wire` 三触发点 vs 宿主按需快照导出 | C1M + `std::table` 零 `value_wire`；`<=8` 字段纯整数声明式 Actor | `mount/unmount` 每回合 $O(N_{\text{handles}})$ 扫描；旧 `actor Name` 含 `Map` 或 `len < cap` `Vec` 每回合触发 `ActorStore` 整包 `value_wire` 序列化；`links/monitors > 2` 线性扫描 |
| **E. 五套执行引擎、I/O 与分布式跨界** | E1 同步叶函数 (`lower.rs`) · E2 无栈进程 (`proc_stackless.rs`) · E3 闭包/窄下标 JIT 准入 · E4 跨进程信封与 TCP/UDP/WS/HTTP/TLS 栈 · E5 分布式 `cel-rpc / cel-distributed` | 纯无捕获标量下标函数；TCP `DirectReadBytes` | 带捕获闭包（如 `vec:filter` 回调）或 `u32` 下标导致**整函数踢出 Cranelift JIT**；`http1:chunks` 双重解析拷贝；`BufferPool` 双重清零；`cel-io/rpc/distributed` 多处全局单 `Mutex` |
| **F. 规模与键分布特征** | `<=64B` 定长数组内联 · `128B` Actor 堆头上限 · `48 KiB` L1d · `256 KiB` L1 dTLB · `1M` 并发常驻 · 高公共前缀键分布 | 递增整数键与短随机键 | `UCT\x01` 魔数头序列化键、URL 与多租户前缀键首 8B 100% 碰撞，击穿 `BPlusTree` `prefixes` 加速数组 |

---

## 二、历史实测性能断崖（可复现入口）与全仓静态核算基线

> **基准可复现入口说明**：以下第 1、2 项延迟数据测自代码基线 `9c4ed259`（同机对比 Erlang/OTP 25 BEAM JIT，硬件 Intel Xeon Platinum 8481C，规模 $N = 8,192$，预热后 12 轮均值）。仓库内直接对应的可复现基准套件为：
> - **Cel 21 容器标量/复杂 `RichItem` 与 5 档 `Term` 编解码基准**：`tests/performance/measure/src/ds_test.cer`、`tests/performance/measure/src/bench.cer`、`tests/performance/measure/measure_test.cer` 及 `tests/performance/cel-self/cel_codec_bench.cer`。构建：`CARGO_BUILD_JOBS=2 cargo build --release`（Linux 产物 `./target/release/cel`，Windows 为 `target\release\cel.exe`）；直接运行命令：`node tests/performance/measure/run-ds-test.cjs --compare-erlang`（复杂负载加 `--complex`，脚本自动适配 `cel` / `cel.exe`）以及 `./target/release/cel test tests/performance/measure/measure_test.cer`；
> - **Erlang 配对对照基准**：`tests/performance/measure/erlang/paired_measure.erl`；
> - **仓库历史归档报告参照**：根目录 `cel_e0e9fae5_benchmark_report.md`、`cel_batch2_benchmark_report.md`。

1. **混合嵌套 `Struct` 容器历史测得基线（$N = 8,192$，7 槽 5 子句柄 `RichItem`）**：
   - `Vec<RichItem>` 读 **`12 ns`**（对比 Erlang `array` `143 ns` 快 **11.9×**）；而 `Map<u64, RichItem>` 读放大 **29.6×** 至 **`250 ns`**（标量 `8.45 ns`，Erlang `127 ns`），`GbTree<u64, RichItem>` 查/插放大至 **`795 / 2,525 ns`**（Erlang `123 / 606 ns`），`TableOrdDs` 复杂键读 **`604.93 ns`**（Erlang `203.29 ns`）。
2. **动态 `Term` 二进制编解码 5 档历史测得基线（`ds_test.cer` vs `paired_measure.erl`）**：
   - 标量 `UInt` `76 / 86 ns`（vs `39 / 41 ns`）$\rightarrow$ 单层 3 元组 **`16,906 / 62,563 ns`**（vs `83 / 80 ns`，慢 **204× / 782×**）$\rightarrow$ 二层嵌套 `Tuple+List` **`107,585 / 116,566 ns`**（vs `310 / 267 ns`，慢 **347× / 437×**）$\rightarrow$ 三层 `Map+Nested` **`113,793 / 118,834 ns`**（vs `524 / 760 ns`）$\rightarrow$ 32 项嵌套列表 **`150,028 / 234,194 ns`**（vs `4,507 / 7,213 ns`）。
3. **生产级数组、JIT 槽宽、闭包与混合状态 Actor 静态核算放大倍数**：
   - **物理空间膨胀**：`Vec<u8>` **8×**（10 万 Actor × 4KB = `3.2 GB` vs `400 MB`）；**Cranelift JIT 64 位槽位布局（`cranelift_jit.rs:796-870` `slot_count`）**下 `Option<bool>` 占 2 槽 **16B**（较 1B `bool` 膨胀 **16×**；注：`celc-mir/src/sum_layout.rs` 的便携字节布局 `ShapeLayout::layout()` 中 `Option<bool>` 为 `2 B`，膨胀专指 JIT 运行期帧/容器槽位）、含 12 槽变体的不对称 `Enum` 空变体占 **104B**（13×）；`BigInt` 十进制单数字 `u64` 存储膨胀 **19×**（乘法基本运算量放大 **~361×**）。
   - **整函数踢出 JIT 悬崖**：传入带外部捕获变量的闭包（`!captures.is_empty()`）或使用 `u32` 作数组下标，直接令整函数从 Cranelift 机器码跌回窗口/字节码解释路径（慢 **20×–100×**）。
   - **每回合固定空转与分配风暴**：常驻 200 项 `Vec<RichItem>` 的 C1M Actor 处理空载心跳空跑 **1,002 次句柄头扫描**；旧版 `actor Name` 持 `Map` 或预留容量 `Vec` 每回合触发 **`ActorStore` + `value_wire` 全量字节序列化**；C1M `UnboxedProcMsg` 发送 1K 项 `Map` 触发 **2,001 次独立堆分配**；`BufferPool` 每次借还缓冲执行 **2× 全量清零**；`http1:chunks` 对分块正文执行 **2× 解析与 2× 内存拷贝**。

---

## 三、全仓四十八项底层数据组织与运行时断层总表（严格按 #1–#48 递增编号）

### A 组：容器内存、所有权回卷与跨界快路径（#1–#8）
1. **外部容器函数长循环句柄失控**（`lower.rs:10959`、`binary.rs:1068`）：持任意外层 `Vec/Map` 即关闭 `loop_arena_headers`，且未回卷 `vecs/maps/map_strings/heap_cells` 与 `ctx.heap_bytes`。
2. **非标量 `Map` 丧失惰性 CoW 与 4 槽溢出**（`cranelift_jit.rs:1255`、`map.rs:460, 2470`）：值含子句柄时 `clone` 立即 $O(N \times M)$ 全表深拷；`SmallSlots > 4` 槽逐项分配 `Box<[u64]>`。
3. **嵌套短 `Vec` 拷贝逐次触发堆分配**（`vec.rs:599`）：`words <= 16` 不走 `VecStorage::Shared` 且无内联缓冲，随外层 `Struct` 读取逐次 `malloc`。
4. **`Option<V>` 返回容器缺失只读借用消除**（`lower.rs:14978`）：`elide_clone` 未覆盖 `maps:get`、`gb_trees:lookup`、`stack:peek`、`queue:peek`。
5. **`GbTree` 节点 AoS 键值混排与 `Ordsets` 移位**（`gb_trees.cer:22, 434-503`、`ordsets.cer:28, 109-124`）：`Node<K, V>` 内联大值污染缓存且旋转/遍历全克隆；`Ordsets` 线性搬移且归并每趟新建未预留 `Vec`。
6. **双 Cranelift JIT 后端容器/表快路径不对称**（`lower.rs` vs `proc_stackless.rs`）：`proc_stackless` 虽已有 `Atomic*` 与 `pdict_fast_ptr` 挂载，仍缺 `Pdict` 内联桶探测 IR、非原子 `DirectTableOp/FastTableOp`、大端融合与借用消除。
7. **有序并发表 `BPlusTree` 固定首 8B 前缀失效**（`cel-table/src/bplus_tree.rs:21`）：`key_prefix` 硬取 `k[0..8]`，遇 `UCT\x01`、URL、多租户键 100% 碰撞退化为跨堆全长 `memcmp`。
8. **`ScheduledActor` `flat_msg.rs` 对混合 `Struct` 回退树编码**（`flat_msg.rs:106-195`）：含 `Binary`、嵌套 `Vec/Map` 或 `>8` 个字符串字段直接返回 `None` 回退 `Value` 树。

### B 组：动态词项、JSON、字符串切片、基础列表与协议桥（#9–#15）
9. **`Term` 双轨分裂堆与全局锁编解码瀑布**（`term.cer:7`、`host_heap.rs:451`、`heap_codec.rs:435, 945`）：`Term` 占 24B 宽槽且子项强制包 `Heap<Term>`；`>=2` 层嵌套转 `Value` 树并抢全局 `Mutex` 分配 `OwnedCell`。
10. **`iolist` 7 字段胖 `WireToken` 数组展平**（`term.cer:291, 396`）：逐节点展平为含空 `String/Binary` 的 7 字段嵌套 `Result` 数组再解码为 `Vec<Value>`。
11. **`Json` 纯文本包裹无索引重扫**（`celc-mir/src/codecs.rs:92`、`cranelift_jit/codecs.rs:472`）：仅包原始 `String`，每次 `json:get/at` 从头词法扫描并 `to_owned()` 深拷贝子串（$O(K \times N)$～$O(N^2)$）。
12. **`String` 缺失零拷贝子切片致文本解析器分配雪崩**（`text.rs:9`、`csv/toml/yaml/xml.cer`、`string.cer:26`）：`TextSlot` 无 SSO 与子切片视图，`csv/toml/yaml` 逐字节 `string:slice` 堆分配，`string:join` 绕道 `Vec<Binary>` 重验 UTF-8，`binary:split` 逐段深拷。
13. **`lists` / `proplists` 二次方去重、全克隆切片、比较 3× 克隆与 `heap_cells` 门控**（`lists.cer:48, 208, 257, 481-483`、`proplists.cer:6-94`、`lower.rs:8180, 14405`）：`uniq/get_keys` $O(N^2)$；`sublist/split` 逐项深拷；`lists:sort/2` 每次比较 `before(clone(a), clone(b))` 加 `push(clone)` 触发 **3× 深克隆**；`lower.rs:14405` 在 `host_heap_ops.is_some()` 时对构造与通用解箱一刀切禁用本地 `heap_cells`。
14. **`re::Pattern` 伪编译句柄与结果集树化**（`re.cer:35`、`codecs/re.rs:65`）：仅存原始字符串，每次匹配查表并 `Regex::clone`，多匹配结果走 `Value::Vector`。
15. **HTTP 协议桥全表长度线性扫描与 `Value` 树转换**（`host_call.rs:5118, 5247-5270`）：每次收发全表扫 `sync_all_vec/binary_lens` 并经 `decode_entry_value` 树化拷贝。

### C 组：各类数组物理失真、生产级混合状态 Actor 与 `value_wire` 边界（#16–#25）
16. **小定长数组 `[T; N]` 堆句柄化失真与 GC/入口头提升耦合风险**（`cranelift_jit.rs:808, 1125`、`proc_stackless.rs:761`、`lower.rs:8331`）：`[f64; 3]`、`[u64; 8]` 未内联进结构体/Actor 状态槽而分配堆 `JitVec`；挂起 GC 与 `entry_vec_hdrs` 均假设 `Array` 第 0 槽为 `vecs` 下标。
17. **中大定长数组字面量 `[val; N]` $N$ 次 C-ABI 调用爆炸**（`ops.rs:998-1033`、`lower.rs:8307`）：`Op::Array` 展开为 `1` 次 `vec_new` + $N$ 次 `call_vec_push` + $N$ 次故障分支，且禁用了只读头部提升。
18. **窄标量与 16/32 位数组 2×–8× 槽宽膨胀与嵌套左值写退化**（`cranelift_jit.rs:798-804`、`vec.rs:33`、`ops.rs:913-965`）：`Vec<u8..f32>` 每元素占 8B `u64` 槽；嵌套链式写 `state.items[i].tags[j] = x` 缺逐跳唯一性原地投影保护。
19. **C1M `proc_stackless` 每回合唤醒/挂起 $O(N_{\text{handles}})$ 固定扫描税**（`proc_stackless.rs:448-460, 508-513`）：`mount_into_ctx` 遍历全部 `vecs/maps` 重建头部，`unmount_from_ctx` 全表扫 `sync_all_vec/binary_lens`。
20. **`SlimActorHeap` 紧贴 128B 上限与 `SlimColdArenas` 360B+ 阶跃膨胀**（`proc_stackless.rs:225-294`）：当前有效载荷 126B（对齐后 128B）；状态帧 `>20` 字或 1 个动态字符串键即整块分配含空 `HashMap` 的 `SlimColdArenas`，且 `Box<SlimColdPayload>` 受最大变体尺寸牵连。
21. **旧版声明式 `actor Name { state }` 四重悬崖（含每回合 `ActorStore` 序列化暗税）**（`async_actor.rs:109-111, 444, 459, 1212, 1280`、`value_wire.rs:197, 205`、`cranelift_jit.rs:2752`）：① 非 `i64/u64/bool` 字段即跌入 `Vec<Value>`；② 每回合全量导入导出 `Value` 树；③ 每回合第 `444` 行调 `validate_deferred_value` 被 `Map` 或 `len < cap` `Vec` 拒绝，迫使第 `459` 行调 `encode_digested` 将整个 `state` 序列化成 `Vec<u8>` 写入 `ActorStore`；④ `state_len > 8` 关闭原地更新与 `flat_batch`。
22. **C1M 跨进程消息 `UnboxedProcMsg` 逐项堆分配风暴**（`proc_stackless.rs:1906-1925`）：`pack_composite_slots` 发送非标量 `Map` 时逐键值 `.to_vec()` 产生 $2N+1$ 次独立堆分配，含 `Term/Json` 回退 `Value` 树。
23. **`process_dict` 复杂状态双重编解码税与 `hibernate()` 块收缩盲区**（`process_dict.cer:13`、`process_dict.rs`）：通用层仅收序列化 `Binary` 且底层为 `BTreeMap<Vec<u8>, Vec<u8>>`；`hibernate()` 缺分块池空块释放契约。
24. **`value_wire.rs` 两层触发边界（`.cer` 三大隐式触发点 vs Rust 宿主快照 API）与大数组百万递归配额误杀**（`value_wire.rs:188-205, 237-240`）：`actor_snapshot/checkpoint` 仅限外部 Rust 宿主 API（C1M + `std::table` 0 次调用）；`.cer` 隐式触发点为 ① 旧 `actor Name` 每回合落库、② `ets_bridge.rs:327, 348, 550` 非标量项、③ `heap_codec.rs:985` / `cel-value-runtime/src/heap_fast.rs:402` / `format_values.rs:135` `Heap<T>` 慢路径。遇 `1 MB` `Vec<u8>` 时逐元素递归 104 万次并撞爆 `max_wire_nodes()` 报错。
25. **两层布局体系（JIT 64 位槽位布局 vs 便携字节布局）跨五套引擎契约与 Observer 无锁自省边界**（`celc-cli/src/main.rs:90-99`、`celc-mir/src/sum_layout.rs`、`cranelift_jit.rs:796-870`、`observer`）：代码库同时存在两套布局——Cranelift 双后端（`lower.rs` / `proc_stackless.rs`）运行的 **64 位寄存器/栈槽布局（`slot_count`）** 与 `sum_layout.rs` 的 **便携字节布局（`ShapeLayout::layout()`）**；引入内联数组、`PackedScalar` 与单槽 niche 后，必须在“双 Cranelift 后端槽位布局逐位一致”与“其余三套引擎（`resumable_jit`、`eval_bytecode/compiled`、`eval.rs`）及 `.arb`/宿主边界经统一 `ValueShape` 语义层无损桥接”两层分别锁定裁判标准；Observer 与 `process:info` 须无锁原子读 `heap_bytes`。

### D 组：编译器前端所有权消除、整函数 JIT 弃权与 JIT 槽宽膨胀层（#26–#30）
26. **MIR `clone_elision.rs` 严苛准入与 $O(K^2)$ 预算熔断致只读借用克隆大面积失效**（`celc-mir/src/clone_elision.rs:127, 164-166, 205-338, 644`）：① `is_pure_readonly_copy_out_op` (`:229`) 要求读取结果 `!contains_heap() && is_copy_value()`，提取 `String/Binary/Vec/Map/Option<Struct>` 字段一律保留深克隆；② `can_elide_readonly_borrow` (`:319`) 仅允许无分支 `Exit::Jump`（`hops < 16`），遇 `if/match` (`Exit::Branch`) 或循环立即放弃；③ 不识别带 `borrowed_params` 的只读调用；④ 别名去重线性扫 `replaced_sources` 呈 $O(K^2)$ 且 `MAX_LIVENESS_WORK` 超限整函数静默放弃优化。
27. **`celc-ownership` 跨 `await` 严禁借用视图与 `celc-async-mir` 跨段全量克隆**（`celc-ownership/src/lib.rs:1348-1376`、`celc-async-mir/src/owned.rs:160, 200, 208`、`celc-continuation/src/lib.rs:11`、`cel-async-vm/src/lib.rs:27`）：`await` 处存在任何活跃 `borrowed_view` 直接报 `BorrowAcrossSuspend`；`celc-async-mir` 跨段 `carry` 强制按值克隆且拒绝捕获函数。
28. **闭包捕获、`recoverable` 与窄整数下标触发“整函数踢出 Cranelift JIT”全局悬崖**（`cranelift_jit.rs:1542-1560, 1585-1824`、`proc_stackless.rs:5020, 5064, 5717`、`resumable_jit/scalar.rs:671-745`）：任何带环境捕获的闭包（`!func.captures.is_empty()`）、`func.recoverable`、`Narrow(u8..u32)/Wide` 作下标或长度、`BinaryPush` 推浮点/`i128`、`!supports_equal(shape)` 都会令整函数从双 Cranelift JIT 弃权跌落至 `resumable_jit` 或字节码/解释器，慢 **20×–100×**。
29. **Cranelift JIT 64 位槽位布局下的不对称 `Enum` / `Option` / `Result` / `Slice` 槽宽膨胀**（`cranelift_jit.rs:796-870`）：尽管 `sum_layout.rs` 便携字节布局中 `Option<bool>` 仅为 `2 B`，但在 Cranelift JIT 运行时 `slot_count` 中，`Option/Result/Enum` 无 niche 优化且固定加 1 个 8B tag 槽（使 JIT 栈帧/容器槽内 `Option<bool>` 占 `16 B`，较 1B `bool` 膨胀 16×）；不对称 `Enum` 固定占 `1 + max_variant_slots` 槽（含 1 个 12 槽冷变体即令所有空变体占 `104 B`）；`Slice<T>` 退化为 1 槽独立堆 `JitVec` 句柄而非母 `Vec` 上的双字区间视图。
30. **双 Cranelift 后端位串/跳表/编解码失配与宿主 I/O `FiberIoReply::Value` 装箱**（`lower.rs` vs `proc_stackless.rs`、`host_call.rs:1006-1380, 3797, 4135, 4484, 4676`、`map.rs:2142-3537`）：`proc_stackless` 缺失位串 `BinaryPush/Concat` 内联（49 vs 6）、模式匹配 `BrTable` 跳表（1 vs 0）与部分 `codecs/Text` 内联；`host_call.rs` 除 TCP 读已有 `DirectReadBytes` 外，仍保留 **19 处** `FiberIoReply::Value` 匹配（全仓 21 处，另 2 处在 `owned_async.rs`），在 UDP 收（每次拼 3 元素 `Value::Record`）、TCP 写、WS 收、DNS、Store 回调上构造 `Value`；`map.rs` 持宿主 `JitMap::Host` 时存在 **7 处** `encode_entry_value` 调用。

### E 组：运行时内存池、并发存储、网络协议栈与分布式集群层（#31–#40）
31. **`cel-memory` `BufferPool` 全局单锁 `BTreeMap`、归还+借出双重清零与 `SharedBytes` 额外拷贝**（`cel-memory/src/lib.rs:8-13, 34-106`）：`drop` 执行 `data.fill(0)` 且 `checkout` 再次 `resize(len, 0)`（2× 带宽浪费）；全局单 `Mutex<BTreeMap>`；`SharedBytes::new(Vec<u8>)` 调 `Arc::from(bytes)` 触发 `ArcInner` 重分配与整块拷贝。
32. **`persistent_term:get` 全局单把 `RwLock` 读者缓存行乒乓**（`cel-nested-vm/src/concurrent.rs:252, 1729-1790`）：多核高频读取全局配置常量时争抢同一把 `RwLock<Constants>` 读者计数并原子增减 `Arc`，引发跨核 cache-line bouncing。
33. **`cel-table` 中 `ZSetTable` 未分片单 `RwLock` 与 `duplicate_bag` 同键线性删除**（`cel-table/src/zset.rs:713-714`、`ets/duplicate_bag.rs:20, 307-325`、`bag.rs:55-100`）：`ZSetTable` 单把 `RwLock<ZSetInner>` 串行化全表读写；`ets/duplicate_bag` 同键桶无哈希索引致 `delete_object` 线性 `retain` $O(M)$，`DupIndexedBag` 高重复值删除下标修正 $O(K \log K + K \cdot D)$。
34. **`cel-proc` 大扇出进程 `links/monitors` 溢出后 $O(N)$ 扫描与 `actor_dedup` 全表 `retain`**（`cel-proc/src/pcb.rs:348-350`、`cel-nested-vm/src/actor_dedup.rs:63-67, 119`）：监督者/网关进程挂载 `>2` 个 `link/monitor` 后退化为无索引 `Vec` 线性查找删除；`actor_dedup` 单锁 `HashMap` 过期清理持锁执行全表 $O(N)$ `retain`。
35. **`cel-io` 全局单锁 `OperationTable` 与 `cel-effects-executor` 接收端单锁串行**（`cel-io/src/lib.rs:81-96`、`cel-effects-executor/src/lib.rs:22, 37, 91, 101`）：所有异步 I/O 令牌注册/完成争抢单把 `Mutex<Table>`；阻塞副作用线程池全部 Worker 争抢单把 `Arc<Mutex<mpsc::Receiver<Task>>>`。
36. **`cel-protocol` HTTP/1.1 头 `BTreeMap` 逐项分配与 HTTP/WS 帧拷贝解掩码**（`cel-protocol/src/lib.rs:12-15, 35, 41-52, 71-98, 139-140`）：每请求建 `BTreeMap<String, String>` 产生 $2H+4$ 次堆分配；body/chunk 与 WS 帧无条件 `.to_vec()` 且 WS 按单字节 `i % 4` 解掩码。
37. **`cel-net` 共享 `Mutex<WireIngress>`、反应器每次零初始化分配与 `cel-tls` 半包残留拷贝**（`cel-net/src/wire_service.rs:65, 72`、`read_reactor.rs:465`、`cel-tls/src/lib.rs:354-372`）：多连接入站争抢同一 `Arc<Mutex<WireIngress>>`；`read_reactor` 每次读分配清零 `vec![0u8; max_chunk]`；`cel-tls` 半包残留每次 `.to_vec()`。
38. **`cel-rpc` 全局单锁 `pending` 表 + 每请求 `Condvar` 阻塞 OS 线程**（`cel-rpc/src/lib.rs:17-51, 58-78`）：单把 `Mutex<HashMap>` 串行化全部 RPC 注册完成，每请求分配 `Arc<Slot>`（`Mutex+Condvar`）阻塞工作线程。
39. **`cel-distributed` 节点级多把全局锁、字符串 `BTreeMap` 路由与 `cel-noded` 单锁串行**（`cel-distributed/src/rpc.rs:212, 237-240`、`discovery.rs:220-226`、`rpc_pg.rs:15, 29, 251`）：`Shared` 挂全局 `exports: RwLock<BTreeMap<String,_>>`、`monitors/groups/events: Mutex`、`peers: BTreeMap`；`discovery` 与 `ReplayCache` 单锁串行；`rpc_pg` 多层字符串 `BTreeMap`。
40. **原生宿主适配层每回合零初始化缓冲与遗留 `cel-coro/cel-runtime` 锁开销**（`cel-native-adapter/src/lib.rs:27, 30-33`、`cel-native-async/src/lib.rs:119-125`、`cel-coro/src/lib.rs:43-47`、`cel-runtime/src/lib.rs:143-165, 433`）：每次原生宿主调用/续体恢复分配清零 1–3 个 `4 KiB` 缓冲；遗留 `cel-coro/cel-runtime` 每帧/每邮箱独立 `Mutex`。

### F 组：标准库 `87/87` `.cer` 全量扫描检出的算法与数据表示层（#41–#48）
41. **`bigint.cer` 单 `u64` 仅存 1 位十进制数字（19× 空间 / ~361× 乘法膨胀）与 `decimal.cer` 双重 UTF-8 往返**（`bigint.cer:6, 124-176`、`decimal.cer:10-74, 116`）：`digits: Vec<u64>` 每 8B 仅存 `0..9`，`divmod` 每轮新建 `Vec` 搬移并逐次减法试商；`decimal:parse/format` 经历两次全量 UTF-8 往返与冗余 `clone`。
42. **`vec.cer` $O(N^2)$ 去重、谓词前预克隆、无预留扩容与 `rand:shuffle` 克隆交换**（`vec.cer:47-181`、`rand.cer:68-82`）：`vec:dedup` 线性查重 $O(N^2)$ 且重复项先克隆再丢弃；`vec:filter/find` 先 `clone(xs[i])` 再跑 `pred`；`map/slice/repeat/zip/enumerate` 未调 `with_capacity`；`rand:shuffle` 每次交换 2× 深克隆（未调用编译器内建 `vec:swap`）。
43. **多模块循环内 `string:concat` $O(N^2)$ 重分配与 URI/Calendar/Base64 低效编码**（`template.cer:6-62`、`csv.cer:86-105`、`filename.cer:35-44`、`uri_string.cer:28-77, 152-278`、`calendar.cer:105-120`、`base64.cer:6-16`）：`template:render`、`csv:stringify`（行内+行间双重）、`filename:join_list` 循环内 `string:concat` 呈 $O(N^2)$；`uri_string` 逐字节宿主 `binary:push`；`calendar:rfc3339_format` 11+ 次拼接；`base64` 绕道 `String` 多重 UTF-8 校验。
44. **`ets.cer` 用“双次 `term_to_binary` + `crypto:hash_equals`”判等及 `fold/match_object` 全表反序列化**（`ets.cer:145-152, 194-200, 222-224, 247, 257`）：`bind_object` 每个待匹配字段调两次 `term_to_binary` 再走密码学恒定时间比较判等；`foldl/foldr/match_object` 调 `tab2list` 全表反序列化成 `Vec<Term>`；`dets/disk_log/node_message/table` 复杂项读写均受 `term_to_binary` 直连放大。
45. **`http1.cer` 分块正文“拼回原始 chunk 流再二次解析拷贝”双倍开销**（`http1.cer:50-75, 113, 129`、`http_client.cer:25-35, 54`）：`http1:chunks` 已逐块读出 `data`，却把 `size_line + data + crlf + trailer` 拼回完整原始流后再调 `http:decode_chunked` 做第二次解析与正文分配拷贝（2× 内存峰值 + 2× 拷贝）。
46. **`logger.cer` 每条日志全量重解析 `process_dict` JSON 元数据、$O(N^2)$ 键值拼接与 7 次 `traceparent` 堆切片**（`logger.cer:83-97, 114-127, 211-220, 249-253, 288-294`）：每次 `emit` 从 `process_dict` 取字节 `decode_utf8 -> json:parse -> json:stringify`；`format_kv` 循环 4 层 `string:concat`；`traceparent_parse` 连续 7 次 `string:slice`。
47. **`sets.cer` / `maps.cer` / `list.cer` / `tree.cer` / `queue.cer` 遍历与集合运算强制物化中间全表 `Vec`**（`sets.cer:47-120`、`maps.cer:52-61, 111-138`、`list.cer:208, 236-245`、`tree.cer:26`、`queue.cer:140-170`）：`sets` 交并差/子集与 `maps` 合并/映射/过滤均先列表推导物化整份 `Vec` 再逐项 `clone`；`tree:split` 每节点强制 `clone(branch.value)`。
48. **`zip:extract_file` 整包解压取单文件及 OTP / 分布式控制模块循环整表克隆**（`zip.cer:30-65`、`erpc.cer:19, 32, 60`、`glock.cer:98, 165, 262-291`、`gen_statem.cer:20, 24-26`、`application.cer:79, 106`、`pg.cer:86`、`supervisor.cer:95`、`fs.cer:92-112`、`port.cer:84`、`test.cer:64`、`utTc.cer:100`）：`zip:extract_file` 解压归档全部文件仅取 1 个；`erpc` 每次请求克隆 `state.exports` 且循环内每次解码克隆 `state.atoms`；`glock:update` $O(W \cdot R)$ 循环克隆；`gen_statem:next_state` 为判等深克隆两状态并全量克隆 `deferred` 队列。

---

## 四、十二大统一架构支柱、十条 P0 级安全硬不变量与三条 P1 级物理契约

所有改造均保持对外 `.cer` 语法、公开标准库签名与现有安全/快照单测 **100% 兼容**，按以下十二大底层架构支柱系统性收口。

> **现状符号与 `【提案】` 符号区分约定**：凡当前代码基线 `9c4ed259` 中尚未存在、由本重构方案新引入的类型、函数或模块名（如 `【提案】is_inline_array`、`【提案】PackedScalar`、`【提案】has_u64_max_niche`、`【提案】CowText`、`【提案】VecArena / MapArena`、`【提案】TaggedColdPtr`、`【提案】SlimDataArenas`、`【提案】HostBridgeCold`、`【提案】materialize_canonical_state_to_store`、`【提案】FlatEnvelope`、`【提案】JitSlotLayout`、`【提案】shared_fast_ops.rs`、`【提案】TermArena / JsonTape`、`【提案】BulkBlit`、`【提案】checkout_for_overwrite`），在首次定义处均显式标注 **`【提案】`**，以便与源码现有符号（如 `SlimActorHeap`、`JitVecHeader`、`ScalarMapHeader`、`MultiTable`、`VecStorage`、`SharedBytes`）严格区分，防止审计脚本误做现状 `grep`。

### 支柱一：三档数组、唯一 `VecArena` 冷变体和类型与纯句柄对 `Slice` 物理布局统一——根治 #16、#17、#18、#29
- **权威内联定长数组谓词 `【提案】is_inline_array(elem, len)`（`<=64 B` / `<=8` 槽扁平展开）**：
  - **【P0 安全不变量 1 · 全链路内联数组根扫描、入口头提升过滤与五引擎桥接】**：双 Cranelift JIT 的 `【提案】JitSlotLayout`、`ClonePlan`、`proc_stackless.rs:761` `mark_and_remap_slots`、`FlatEnvelope`、`encode/decode_entry_value` 及面向其余三套引擎的宿主桥**必须共享同一 `is_inline_array(elem, len)`**：① 为 `true` 时 GC 按 $N$ 个连续 `elem` 槽原地递归扫描，严禁将 `slots[0]` 误作 `ctx.vecs` 下标覆写用户数值；② `lower.rs:8285, 8331, 11139` 的 `entry_vec_hdrs` 与循环索引预加载必须剔除 `is_inline_array == true` 的 `Array` 入参（防将第 0 元素比特位当 `vec_headers` 下标导致 SIGSEGV），并对双字 `Slice<T>` 严格遵守**空切片 `(u64::MAX, 0)` 先判空后访存指令序**（见【P0 不变量 4 ③】：在 `lower.rs:8331` 序言块与 `:11139` 循环预加载块中必须先以 `brif (w1 & 0xFFFF_FFFF) == 0` 分支菱形短路为 `(null, 0)`，非空分支才加载 `vec_headers[w0].ptr + start * elem_byte_stride`——严禁无条件 `load` 后再用 Cranelift `select`，否则 `w0 = u64::MAX` 会访问 `vec_headers_ptr - 16` 当场触发 SIGSEGV！），在此前提下放开 `lower.rs:8307` 的 `Op::Array` 头提升。
- **`[val; N]` 单次批量初始化**：同值数组走 `jit_array_splat`（单次定容分配 + `memset`/字广播），异构大字面量走只读模板 `memcpy`。
- **`【提案】PackedScalar`（`1/2/4 B` 紧凑步长 `Vec<u8..f32>`）**：
  - 底层独占分配采用 8 字节对齐 `ArenaVec<u8>` + Cranelift `uload8..32 / sload8..32 / istore8..32`，`Vec<u8>` 内存降 **8×**。
  - **【P0 对齐与配额不变量 2 · 基址对齐前提校验与 `elem_byte_stride` 统一计量】**：`JitVec` 与 `VecStorage` 显式携带 `elem_byte_stride`（`1`、`2`、`4` 或 `8 * K`）：① **基址对齐前提**：从自有 `ArenaVec<u8>`（首址天然 8B 对齐）按 `elem_idx * elem_byte_stride` 派生的 `VecStorage::Shared` 子切片天然满足 `2B/4B` 对齐；若从任意外部字节切片（如 `SharedBytes` / `BinaryPool` 任意字节偏移 `start`）构造 `PackedScalar` 视图，**入口必须校验 `(base_ptr as usize) % elem_byte_stride == 0`，不满足对齐时立即退回分配 8B 对齐副本**，严禁构造非对齐类型化视图；② 脏位同步与回卷扣减 `ctx.heap_bytes` 严格按 `delta_elems * elem_byte_stride` 计量，禁止误乘 `8`。
- **JIT 槽位层紧凑 `Option/Enum`、`VecArena` 冷变体句柄与纯句柄对 `Slice<T>`**：
  - **单槽 `Option<句柄>` 唯一 `u64::MAX` 哨兵与防嵌套碰撞法则**：句柄 `0` 与最高位 `1 << 63`（`CONST_TEXT_TAG` / `CONS_HANDLE_BIT`）均被占用，单槽 `Option` 的 `None` 哨兵唯一固定为 **`u64::MAX`（`!0u64`）**，且谓词 `【提案】has_u64_max_niche(T)` **严格非递归**——仅对直接非空句柄 `Text | HeapText | Binary | Vector(_) | Map(_)`、限定 `doc_id < u32::MAX` 的 `Json` 及直接 `Heap<T>` 载体返回 `true`，对任何嵌套 `Option<U>`、`Result` 或 59 位立即数 `Term` 返回 `false`（使 `Option<Option<String>>` 自动维持 `2` 槽 `tag + inner`，杜绝 `Some(None)` 与 `None` 碰撞），且 `mark_and_remap_slots` 与 `ops.rs:2061` `Op::Equal` 遇 `u64::MAX` 均必须先短路判空（仅双侧均 `!= u64::MAX` 时才调 `str_eq/vec_eq` 内容判等）；JIT 槽内 `Option<bool>` 单槽采用 `0 = false, 1 = true, 2 = None`，且同样**严格非递归**（`Option<Option<bool>>` 外层维持 `2` 槽 `tag + inner`）。
  - **【P0 防泄漏与扫根不变量 3 · 极大冷变体唯一固定置入 `ctx.vecs`（`VecArena`）并按 `tag` 动态扫根】**：因 JIT 无 `Drop` 胶水且 `proc_stackless` 的 `ctx.heap_cells` 驻留于 Worker 不随 Actor 挂载，不对称 `Enum` 的大冷变体（`>4` 槽）**严禁用 `Box<[u64]>` 或 `heap_cells`，唯一固定分配于 `ctx.vecs`（`VecArena`）中**；含间接冷变体的 `Enum` 取消 `is_self_contained_flat_shape`，GC、`ClonePlan` 与 `FlatEnvelope` 均读取 `tag` 条件重映射 `vecs` 句柄。
  - **【P0 防悬垂与边界不变量 4 · `Slice<T>` 纯句柄对表示、4G 边界与空切片规范】**：`Slice<T>` 在双字槽位中**唯一固定为 `(base_vec_handle: u64, (start << 32) | len)`（严禁在槽中存裸指针 `ptr`）**：① **容量与上限校验**：构造切片时强制校验 `start <= u32::MAX` 且 `len <= u32::MAX`（单切片上限 $2^{32}-1$ 元素，超限触发 `FAULT_INVALID_VALUE`）；② **规范空切片与句柄生命周期**：零长空切片规范化为 **`(u64::MAX, 0)`**（不绑定也不保活任何母 `Vec`，GC 遇第 0 字为 `u64::MAX` 直接跳过）；非空切片（`len > 0`）在存活期内由所有权检查器冻结母 `Vec` 扩容，并在挂起紧缩 GC 中作为强根保活且重映射 `base_vec_handle`，严防母句柄被回收或复用；③ **Cranelift IR 指令序硬护栏（`P0-1 × P0-4` 交叉点）**：在 `entry_vec_hdrs`（`lower.rs:8331`）与循环预加载（`lower.rs:11139`）中必须用基本块分支先判 `len == 0`（或 `w0 == u64::MAX`）短路返回 `(null, 0)`，严禁在判空前对 `vec_headers_ptr + (w0 << 4)` 发 `MemFlags::trusted()` 加载；在未提升的 `Slice<T>` `Op::Index` 中必须**先拿 `w1 & 0xFFFF_FFFF` 执行 `idx >= len` 越界陷阱跳转**，仅在越界检查通过后的非空块（必有 `len > 0` 且 `w0 != u64::MAX`）才加载 `vec_headers[w0].ptr`；在子切片 `Op::Slice` 中仅用 `w1` 校验区间并在 `new_len == 0` 时统一规范化为 `(u64::MAX, 0)`。

### 支柱二：扁平多槽哈希池、逐跳唯一左值投影链与安全惰性 CoW——根治 #2、#3、#18、#30（`map.rs`）
- **`MultiTable` 连续 `ArenaVec<u64>` 槽池 + 32 叉 `PersistentMultiTable` + 宿主 `JitMap::Host` 首次触达即转原生表**（消除 `map.rs` 7 处 `encode_entry_value` 调用与 `SmallSlots > 4` 堆溢出）。
- **【P0 正确性不变量 5 · 逐跳自身唯一性校验（防独占父容器持共享子容器写穿）+ 父共享提取递归降级 + GC 去重】**：
  1. **链式左值写与 `Take-Modify-Put` 必须逐跳校验当前节点自身的共享态**：独占父容器完全可能持有已被单独 `Clone` 或跨进程共享出去的子容器（例如 `state.items` 独占 `strong_count == 1`，但 `state.items[i].tags` 自身 `strong_count == 2`）！因此嵌套左值链 `state.items[i].tags[j] = x`（Unique In-Place Lens）与 `Take-Modify-Put` **绝不可仅凭最外层父容器独占就一路放行**，必须**在路径每一跳分别检查该层节点自身的 `fast_cap > 0` / `writable_cap > 0`（由【P0 不变量 9】保证单向安全蕴含 `cap > 0 ⇒ strong_count == 1`）**——命中 `cap > 0` 的独占层零拷贝穿透；若 `cap == 0` 则进入慢路径核查实际 `strong_count`（若兄弟副本已释放回落至 `1` 则原地刷新头部恢复快路径，若仍 `> 1` 则精确在该层触发 CoW 分裂并写回父槽）！
  2. **从共享父容器按值提取元素时递归降级（`Demote-on-Extract`）**：当任一父容器本身处于共享态（`Arc::strong_count > 1` 或 `VecStorage::Shared`）时，因其子句柄在父克隆时仅浅拷贝了下标而未递增子容器自身的 `Arc`，按值提取出的非只读元素（或写分裂兄弟槽）必须递归将其内部全部子句柄的 `fast_cap / writable_cap` 置 `0`，封死借道穿透原快照。
  3. **紧缩 GC 按 `Arc::as_ptr` 去重保共享**：`compact_ctx_from_frame_roots` 按底层 `Arc::as_ptr` 去重重映射，禁止 `Arc::make_mut` 拆散共享或将共享子缓冲误还原为 `Owned`。

### 支柱三：编译器前端跨控制流/`await` 借用克隆消除与 Cranelift 全准入扩容——根治 #4、#13、#26、#27、#28
- **升级 MIR `clone_elision.rs` 为基于支配树与 `BitSet` 活跃性的全控制流只读投影消除**：解除 `is_pure_readonly_copy_out_op` 仅限标量的封锁，支持非逃逸复合字段投影（`ReadOnlyProjection`，贯穿 `maps:get`、`gb_trees:lookup`、`stack/queue:peek`、`Some(x)` 解构与只读比较器 `lists:sort/2` / `vec:filter`）；支持跨 `Exit::Branch` 与循环不变量回边消除只读克隆；用别名根等价类 `HashSet` + `BitSet` 取代 $O(K^2)$ 线性扫描消除预算熔断。
- **跨 `await` 只读共享句柄保留（`celc-ownership` + `celc-async-mir`）**：允许只读竞技场/CoW 句柄引用及纯句柄对 `Slice<T>` 保存在挂起帧并在紧缩 GC 中重映射，消除异步前置手写 `clone(...)`。
- **扫除 Cranelift JIT 整函数弃权悬崖（`cranelift_jit.rs` + `proc_stackless.rs`）**：为带捕获闭包引入扁平环境指针 ABI（`(fn_ptr, env_handle)`，捕获容器句柄时遵守【P0 不变量 9】清零源写容量）直编入双 Cranelift JIT；支持 `Narrow(u8..u32)` 下标零/符号扩展；将 `STACKTRACE`/`recoverable` 局部化为慢路径块；按具体 `Heap<T>` 形状解耦 `lower.rs:14405` 本地 `heap_cells`（在 `proc_stackless` 中因 `:7722` 每次挂起清空 Worker `heap_cells`，仅当 `Heap<T>` 零跨挂起点活跃且五通道零逃逸时启用本地 `heap_cells` 并初始化 `cons_cells_ptr = &EMPTY_CONS_SENTINEL`，否则走 `host_cells`）。

### 支柱四：全通道逃逸屏障与八表 + `heap_bytes` 配额同步循环回卷——根治 #1
- **【P0 防溢出不变量 6 · 八表（含 `heap_cells / host_cells`）与按步长 `heap_bytes` 同步回卷】**：正向追踪五类逃逸屏障（循环头 `phi`、外层 `Vec/Map` 写、`process_dict/persistent_term/ets/table/bag/zset/cache` 写、Actor `send`、可变闭包捕获）；无逃逸时在循环回边统一回卷 **`binaries`、`texts`、`vecs`、`maps`、`term_nodes`、`jsons`、`map_strings` 及第 8 类 `heap_cells`（`heap_cell_words`）/ `host_cells`** 八表水位（失效对应 `string_key_cache`），并按实际 `elem_byte_stride` 精确扣减 `ctx.heap_bytes`；动态 `Map<String, V>` 只读查找零驻留借用比对。

### 支柱五：双字位打包真 16B SoA 有序树、内建 `vec:swap` 步长修复与零物化集合算法——根治 #5、#13、#42、#47
- `gb_trees.cer` 采用双 64 位字位打包拓扑数组 `topo: Vec<{u64, u64}>` + `keys: Vec<K>` + `vals: Vec<V>` 实现严格物理 **16 B/节点**（单缓存行 4 节点，旋转与键遍历 0 次触碰 `V`）。
- 直接在 `rand.cer` 调用编译器已单态化映射的原地变异内建 `vec:swap(out, i, j)`（`monomorphize.rs:1551` -> `Op::VecSwap`，不在 `vec.cer` 写值传递包装以免触发 `moved == 0` 整数组深拷），并将 `vec.rs:1677` 硬编码 `&mut [u64]` 的 `jit_vec_swap` 升级为按 `elem_byte_stride`（1/2/4/8K B）分支的 Cranelift 内联交换 IR + `ops.rs:1129` `Narrow` 有符号下标扩展。
- 新增 `Map`/`Set` 零中间 `Vec` 内部迭代/交并差原语（根治 `sets.cer`、`maps.cer`、`queue:fold` 全表临时 `Vec` 物化）；`vec:dedup`、`lists:uniq`、`proplists:get_keys` 升级为 $O(N)$ 哈希判重并预留 `with_capacity`；`lists:sublist/split` 复用 $O(1)$ `VecStorage::Shared` 切片。

### 支柱六：B+ 树三路锚点预判 `lcp_skip` 与边界重算——根治 #7
- **【P0 正确性不变量 7 · 查询键 vs 节点锚点前缀三路预判】**：查询键 `q` 进入节点先执行 `cmp = q[..min(q.len(), lcp_len)].cmp(&keys[0][..lcp_len])`（`<` 直返 `0`，`>` 直返 `len`，仅 `Equal` 提取 `q[lcp_len..lcp_len+8]` 二分 `prefixes`）；触及首尾槽改变 `lcp_len` 时原地刷新全部 16/32 个前缀；补齐 `contains_key` 零拷贝探针。

### 支柱七：栈顶尾追加 `TermArena`、结构直判 `term:eq` 与防钉住 `JsonTape`——根治 #9、#10、#11、#44
- **`【提案】TermArena` + 原生 `【提案】term:eq`**：`term_nodes: ArenaVec<u64>` 支持栈顶独占 $O(1)$ 原地尾追加与挂起紧缩 GC，`term_to_binary / binary_to_term / iolist` 无锁单趟流式直通（同步提速 `dets`、`disk_log`、`node_message`、`table:put_term`）；新增 `term:eq(a, b)` 在竞技场槽上直接递归判等，拔除 `ets.cer:247` “两次 `term_to_binary` + `crypto:hash_equals`” 判等暗税，并为 `ets:foldl/match_object` 提供分片流式游标免 `tab2list` 全表物化。
- **`【提案】JsonTape` 扁平索引**：`(doc_id, node_idx)`（强制 `doc_id < u32::MAX` 配合单槽 `Option<Json>` niche）跨界导出时按子节点字节跨度切片，挂起 GC 对 `>4 KiB` 大母串仅剩 `<1/8` 存活子串时自动切出独立小文档防钉住。

### 支柱八：指数分块池 `【提案】CowText`、单趟 `StringBuilder` 与基数 $10^9 / 2^{64}$ `BigInt`——根治 #12、#14、#41、#43、#46
- **【P0 安全不变量 8 · 指数分块固定地址防裸指针 UAF】**：`TextArena` 升级为与 `BinaryPool` 同构的永不重分配指数分块池 `chunks: Vec<Vec<CowText>>`（含 23B `CowText::Inline`，`as_string -> as_str`）。
- **单趟缓冲构建器与下沉编解码**：基于 `string:byte_at` 与单块预留缓冲重写 `csv`（解析+序列化）、`toml/yaml/xml`、`template:render`、`filename:join_list`、`calendar:rfc3339_format`、`logger:format_kv`（在 `logger.cer` 缓存已格式化进程元数据后缀并用字节下标解析 `traceparent`）；`uri_string` 与 `base64` 直通 Rust `&[u8]` 切片快路径；正则采用 `Pattern { source: String, cache_id: u64 }`。
- **`BigInt` 紧凑基数重构**：将 `bigint.cer` 从“每 `u64` 存 1 位十进制”升级为 base-$10^9$ / base-$2^{64}$ limb + Knuth D 除法与零 UTF-8 往返 `Decimal` 格式化，内存降 **19×**。

### 支柱九：C1M 与声明式 Actor 统一底座（$O(1)$ 挂载、源头部同步失效、`TaggedColdPtr` 与按需快照导出契约）——根治 #19、#20、#21、#23、#24、#34、#40
- **严格 24B 配对单块池 `【提案】VecArena / MapArena` 与源头部即时失效**：
  - 精确字段类型锁定为 **`VecArena { hdrs_ptr: *mut JitVecHeader, items_ptr: *mut JitVec, len: u32, cap: u32 }`** 与 **`MapArena { hdrs_ptr: *mut ScalarMapHeader, items_ptr: *mut JitMap, len: u32, cap: u32 }`**（`8 + 8 + 4 + 4 = 24 B`，严禁将 `len/cap` 写成 `usize` 导致膨胀至 `32 B` 撑破 `128 B` 堆头！与原 `Vec<JitVec>` 尺寸完全等宽，并附加编译期断言 `assert!(size_of::<VecArena>() == 24 && size_of::<MapArena>() == 24)`）。`mount_into_ctx` 变为纯 **$O(1)$ 24B 结构体交换**（0 循环重建），`unmount_from_ctx` 凭脏位标志 **$O(1)$ 跳过全表长度扫描**。
  - **【P0 跨核并发安全不变量 9 · 新建共享引用时同步清零源头以维持 `cap > 0 ⇒ 独占` 单向不变量】**：移除 `mount_into_ctx` 循环重算 `Arc::strong_count` 后，正确性依赖**充分非必要单向不变量 `writable_cap > 0 / fast_cap > 0 ⇒ strong_count == 1`**（当其他副本释放使引用计数回落到 `1` 后，头部仍为 `0` 仅使当次走慢路径重验并刷新头部，不影响正确性）。为此，**一切新建共享引用的路径（本地 `Op::Clone`、`FlatEnvelope` 跨进程零拷贝转移 `Arc::clone`、闭包环境捕获、以及从共享父容器浅拷贝提取子句柄）必须在同一执行点将源句柄持久化头部 `map_scalar_headers[h].writable_cap = 0` / `vec_headers[h].fast_cap = 0`**，彻底封死跨核无锁原地写穿 UB。
- **【P1 物理内存布局契约 1 · `size_of::<SlimActorHeap>() <= 128` 字节核算与 `【提案】TaggedColdPtr(usize)` 真按需分级冷分配】**：
  1. **128B 静态死线核算**：代入上述 24B `VecArena/MapArena` 后，`SlimActorHeap` 有效字段为 `16(frame_tail) + 32(texts) + 24(VecArena) + 24(MapArena) + 8(heap_bytes) + 4(gc_threshold) + 2(init_compacted, has_empty_bin0) + 8(cold) + 8(rare_aux_ptr) = 126 B`（加 2B 填充对齐为 `128 B`）；新增 `inline_vec_dirty / inline_bin_dirty` 两个 `bool` 后有效字段恰为 `128 B`（仍满足现行编译期断言 `assert!(size_of::<SlimActorHeap>() <= 128)`，严禁塞入 `24B` 脏栈 `Vec`；将 4 个布尔标志可选合并为 `flags: u8/u16` 位掩码可额外留出 `2–3 B` 演进余量）。
  2. **规避 Rust `Box<Enum>` 最大变体尺寸膨胀**：将 `SlimActorHeap::cold` 改为**低 2 位打标指针 `【提案】TaggedColdPtr(usize)`**：`00` 为空；`01` 指向独立 `Box<CowBinary>`（堆实占 **`32 B`**）；`10` 指向紧凑定长帧溢出块 `Box<Box<[u64]>>`（堆实占 **`16 B`** 胖指针盒 + 切片）；`11` 指向 `Box<【提案】SlimDataArenas>`（`BinaryArena 32B + frame_overflow: Box<[u64]> 16B + 4×8B Option<Box<TermArena/JsonArena/MapStrings/【提案】HostBridgeCold>> = 80 B <= 96 B`）。
- **旧版 `actor Name`（`ScheduledActor`）统一收敛至 C1M `SlimActorHeap` 及按需 `ActorStore` 导出替换契约**：
  - **运行期零序列化**：废除 `HotState { values: Vec<Value> }`、`state_len <= 8` 硬截断及 `async_actor.rs:444, 459` 每回合触发的 `validate_deferred_value` + `commit_async_state_only`（`value_wire` 整包落库），正常消息回合以 `SlimActorHeap + state_slots: Box<[u64]>` 为唯一权威热状态（**每回合 0 次 `Value` 转换、0 次 `ActorStore/value_wire` 写入**）。
  - **快照 / 挂起票据 / 热升级按需物化契约**：当外部 Rust 宿主显式调用 `ActorStore::export_snapshot`（`actor_snapshot.rs`）、`actor_checkpoint.rs` 分离挂起任务、触发 `queued_upgrade`（`code_change` 热代码升级）、或执行受控持久化落盘时，统一调用 **`【提案】materialize_canonical_state_to_store(&slim_heap, &state_slots)` 一次性从 `SlimActorHeap` 导出规范 `Value` 状态并提交至 `ActorStore`**，确保现有快照、挂起恢复与热升级单测及外部嵌入语义 100% 兼容无损。
- **大扇出 `links/monitors` 自适应哈希化、`process_dict` 直挂与 `hibernate()` 深度收缩**：`cel-proc` `ColdData` 在 `links/monitors > 8` 时自动升级为紧凑哈希集；`actor_dedup` 维护有序过期 `VecDeque` 均摊 $O(1)$ 淘汰；`process_dict` 换紧凑哈希表并支持竞技场直挂；`hibernate()` 释放尾部空分块并 `shrink_to_fit`；原生宿主适配层复用线程本地缓冲免每回合 `4 KiB` 清零。

### 支柱十：统一跨进程信封 `【提案】FlatEnvelope`、两层布局桥接与 `value_wire` `【提案】BulkBlit`——根治 #6、#8、#22、#24、#25、#30
- **【P0 线程安全不变量 10 · 单块连续 `FlatEnvelope`、`mark_pinned(Release)`、源写容量清零与接收端单趟 $O(K)$ 零分配重定位】**：合并 C1M `UnboxedProcMsg`（消除 1K 项 `Map` 的 2,001 次逐项分配）与 `flat_msg` 为单块连续 `Box<[u64]>` 槽带信封；发送端对 `CowBinary::Shared` 调 `mark_pinned()`（`Ordering::Release`）并清零 `binary_caps`，对直传 `Arc` 的纯标量 `Vec/Map` 同步清零发送端持久化 `fast_cap / writable_cap`（联动【P0 不变量 9】）；含 $K$ 个局部句柄附件的复合结构（含 `VecArena` 冷变体 `Enum` 与纯句柄 `Slice<T>`）在接收端执行**单趟 $O(K)$ 线性重定位绑定（0 次逐项堆分配，每句柄均摊 $O(1)$）**。
- **`【提案】shared_fast_ops.rs` 双 Cranelift 后端全对齐 + 两层布局桥接契约**：① `lower.rs` 与 `proc_stackless.rs` 共用同一 `JitSlotLayout`（64 位槽位布局逐位一致）及 `shared_fast_ops.rs`（`Pdict*`、非原子 `DirectTableOp/FastTableOp`、位串 `BinaryPush/Concat`、`BrTable` 跳表、`codecs::operation`、`Text*`）；② `resumable_jit`、`eval_bytecode/compiled`、`eval.rs` 与 `.arb` 便携边界保持 `sum_layout.rs` 字节/逻辑 `ValueShape` 语义层，通过共享 `is_inline_array` 与 `has_u64_max_niche` 的边界编解码器无损互转；Observer 无锁原子读 `heap_bytes`。
- **`value_wire.rs` 原生数值数组 `BulkBlit`**：在砍掉 `.cer` 热路径隐式 `value_wire` 调用后，对仍经 `value_wire` 的边界（`ets` 大负载、非 JIT `Heap<T>`、`format`、宿主 `actor_snapshot`）为原生固定位宽标量 `[T; N]` / `Vec<T>` 增加小端连续字节块 `BulkBlit`（计 1 节点配额 + 字节长度）。

### 支柱十一：无锁/分片并发运行时与分布式集群数据面（`ArcSwap` 常量池、兼容配额 `BufferPool`、分片 I/O & RPC）——根治 #31、#32、#33、#35、#38、#39
- **【P1 标准库布局与单测兼容契约 2 · `SharedBytes` 零载荷复制与 `BufferPool` 安全单测 100% 兼容】**：
  1. 将 `cel-memory/src/lib.rs:8` 的 `SharedBytes.data` 改为 **`Arc<Vec<u8>>`（对齐 `sum_layout.rs:48` `ByteStorage::Vector`）**：现行 `Arc::from(bytes)` 构造 `Arc<[u8]>` 时需执行**一次含 16B 引用计数头的 `ArcInner` 新分配 + 一次全量字节载荷 `memcpy`**，改为 `Arc<Vec<u8>>` 后仅分配 24B 外层控制块、**0 字节 payload 拷贝**。
  2. **仅删除 `Drop`（`:97`）中的第 1 次冗余 `data.fill(0)`**，保留默认 `checkout(len)` 单次清零，新增 `【提案】checkout_for_overwrite(len)` 供套接字直读免清零；TLS 缓存槽通过 `AtomicUsize` 向所属 `BufferPool` 预借配额并精确维护 `cached_bytes() / cached_buffers()` 与最小充分容量桶语义（`:112-172` 单测 100% 通过）。
- **`persistent_term` 无锁 `ArcSwap` 快照直读 + 并发表/I/O/RPC/分布式去单锁**：`persistent_term` 换用无锁读 `ArcSwap<HashMap<..., FastBuildHasher>>`；`ZSetTable` 拆分点查分片哈希与排名快照；`ets/duplicate_bag` 同键 `>8` 行建哈希索引；`cel-io::OperationTable`、`cel-rpc::RpcTable`、`cel-distributed`（`monitors/groups/ReplayCache`）改为 `CachePadded` 分片哈希表（对接无栈续体唤醒）；`ExportTable/peers/DiscoveryServer/rpc_pg` 换用 `ArcSwap` 快照 + 整数 ID 扁平槽；`cel-effects-executor` 换用无锁 MPMC 队列。

### 支柱十二：零拷贝网络协议栈（含 Keep-Alive 安全排空）与按需单文件归档/OTP 去克隆——根治 #15、#30（I/O 桥）、#36、#37、#45、#48
- **全链路零 `Value` 套接字直通与零拷贝帧解析**：将 `DirectReadBytes` 模式扩展至 TCP 写、UDP 收发（直写扁平槽 `{ip_text_id, port, bin_id}`）、WS 收发、DNS 与 Store（清零 `host_call.rs` 19 处热路径 `FiberIoReply::Value`），HTTP 桥按脏位同步长度；`cel-net::read_reactor` 复用线程本地 `checkout_for_overwrite` 缓冲并分片 `WireIngress`；`cel-tls` 改用游标环形缓冲/`SharedBytes` 切片；`cel-protocol` HTTP/1.1 头改用输入缓冲偏移 `SmallVec` 视图，WS 按 `u64` 8B 字宽原地解掩码。
- **【P1 协议安全契约 3 · `http1.cer:chunks` 保留 Keep-Alive Trailer 排空并去密码学判等】**：`data_parts` 仅收集有效 chunk 正文后单次 `binary:concat_parts(data_parts)` 返回，**完整保留 `http1.cer:68-74` 末尾 `trailer` 循环读取排空逻辑**（防污染 Keep-Alive 复用连接下一响应头），并将第 `64` 行的 `crypto:hash_equals(crlf, <<13,10>>)` 与第 `71` 行的 `crypto:hash_equals(trailer, <<13,10>>)` 分别换为普通字节判等 `crlf == <<13,10>>` 与 `trailer == <<13,10>>`。
- **单文件中央目录直解 `zip:extract_file` 与 OTP/RPC 控制模块借用化**：新增宿主 `std::zip::extract_file(archive, name)` 仅解压目标条目；清理 `erpc`、`glock`（$O(W+R)$ 哈希判冲突）、`gen_statem`、`application`、`pg`、`fs`、`port`、`test`、`utTc` 中的整表与循环冗余 `clone`。

---

## 五、六批次实施路线图与编译期可选“零慢路径白名单遥测”六道门禁

### 1. 六批次解耦交付计划

| 批次 | 改造范围（对应支柱） | 根治断层编号 | 核心量化验收目标（Xeon 8481C） |
| --- | --- | --- | --- |
| **Batch 1 · 编译器借用消除、JIT 全准入与三档数组底座** | 支柱一、支柱三：`is_inline_array <=64B`（含 `entry_vec_hdrs` 过滤）、`[val; N]` 批量初始化、带基址对齐校验与 `elem_byte_stride` 的 `PackedScalar`、`VecArena` 冷变体 `Enum`、单槽非递归 `u64::MAX` `Option` 与纯句柄 `Slice<T>`；升级 `clone_elision.rs`、跨 `await` 只读共享句柄、闭包扁平环境指针与 `Narrow` 下标直入双 Cranelift JIT、安全解耦 `heap_cells` | #4, #13(部分), #16, #17, #18, #26, #27, #28, #29 | `Vec<u8>` 内存降 **8×** 且任意来源切片对齐安全；带捕获闭包 `vec:filter/lists:sort` 100% 编译进 Cranelift JIT（提速 **20×–50×**）；只读分支/循环字段读取 **0 克隆** |
| **Batch 2 · 分块 `CowText`、单趟构建器、`TermArena/JsonTape` 与 `BigInt`** | 支柱七、支柱八：指数分块 `CowText`（防 UAF）、单趟 `StringBuilder`（重写 `csv/toml/yaml/xml/template/filename/calendar/logger`）、Rust 直通 `uri_string/base64`、`Pattern {source, cache_id}`；栈顶尾追加 `TermArena` + `term:eq` + `JsonTape`(`doc_id < u32::MAX`) + `value_wire` `BulkBlit`；紧凑 limb `BigInt/Decimal` | #9, #10, #11, #12, #14, #24, #41, #43, #44, #46 | 2 层嵌套 `Term` 编解码 `<= 220 ns`（提速 **~500×**）；`ets` 复合匹配判等提速 **>200×**；`BigInt` 内存降 **19×**；模板/CSV/日志格式化消除 $O(N^2)$ |
| **Batch 3 · 逐跳安全 CoW、八表回卷与标准库算法** | 支柱二、支柱四、支柱五：`MultiTable` 连续槽池 + 宿主 `Map` 直转、**逐跳自身唯一性校验左值链** + 父共享提取递归降级 + GC `Arc::as_ptr` 去重；全逃逸屏障**八表（含 `heap_cells/host_cells`）**+按步长 `heap_bytes` 回卷；16B 位打包 SoA `GbTree`、按步长内联 `Op::VecSwap`、零物化 `sets/maps` 迭代、$O(N)$ `vec:dedup/lists:uniq`、`zip:extract_file` 与 OTP 去克隆 | #1, #2, #3, #5, #13, #18, #30(`map.rs`), #42, #47, #48 | $10^5$ 循环八表与 `heap_bytes` 零净增；独占父容器持共享子容器写零穿透；`Map<u64, RichItem>` 只读查字段 `15–25 ns`；`GbTree<RichItem>` 查 `~90 ns` |
| **Batch 4 · 生产级 Actor 统一 `<=128B` 底座与按需快照契约** | 支柱九：24B 配对 `VecArena/MapArena` $O(1)$ 挂载 + `1 -> >1` 共享跃迁源头部 `writable_cap/fast_cap` 同步清零 + 脏位跳过卸载扫描、`TaggedColdPtr(usize)` 真按需分级冷分配（严守 `<=128B`）、旧 `actor Name` 收敛至 C1M `SlimActorHeap` + **快照/挂起/热更按需导出 `ActorStore` 契约**、大扇出 `links/monitors` 哈希升级、`actor_dedup` 队列淘汰、`hibernate()` 收缩 | #19, #20, #21, #23, #24, #34, #40 | 600+ 句柄混合 Actor 心跳挂载+卸载 **$< 15\text{ ns}$**；跨核 `Clone/Send` 零写穿竞争；声明式 `actor` 每回合 **0 次 `value_wire`** 且快照/热更单测 100% 通过 |
| **Batch 5 · 单块 `FlatEnvelope`、三路锚点 LCP 与两层布局对齐** | 支柱六、支柱十：合并 `UnboxedProcMsg` 与 `flat_msg` 为单块 `FlatEnvelope`（`mark_pinned(Release)` + 发送端写容量清零 + 接收端单趟 $O(K)$ 零分配重定位）、`bplus_tree.rs` 三路锚点预判 `lcp_skip`、`shared_fast_ops.rs` 双 Cranelift 后端全快路径共享、两层布局五引擎桥接与无锁 Observer | #6, #7, #8, #22, #25, #30(JIT) | C1M 发 1K 项 `Map` 从 2,001 次分配降至 **1 次连续块分配 + 单趟 $O(K)$ 绑定**；`TableOrdDs` 复杂同前缀键读 `<= 155 ns`；双 Cranelift 后端快路径等价 |
| **Batch 6 · 无锁/分片并发底座、零拷贝网络栈与分布式去单锁** | 支柱十一、支柱十二：`SharedBytes(Arc<Vec<u8>>)` 零载荷复制、兼容单测的配额预借 TLS `BufferPool` + `checkout_for_overwrite`、`ArcSwap` 无锁读 `persistent_term`、分片 `ZSet/duplicate_bag/OperationTable/RpcTable/distributed`、全套接字去 `FiberIoReply::Value`、零拷贝 HTTP/WS/TLS 解析与保留 trailer 排空的 `http1:chunks` 单趟直拼 | #15, #30(I/O), #31, #32, #33, #35, #36, #37, #38, #39, #45 | `cel-memory` 现有单测 100% 通过且零双重清零；多核 `persistent_term:get` 线性扩展；`http1` Keep-Alive 复用连接零串包且分块拷贝减半 |

### 2. 六道生产级自动化不变量与编译期可选遥测门禁

1. **门禁 1 · 编译期门控（`#[cfg(feature = "perf-telemetry")]`）的线程本地慢路径白名单遥测门禁**：
   - **零基准污染**：所有慢路径计数器（统计 `decode_entry_value`、`encode_entry_value`、`jit_value_codec_slow`、`value_wire::encode*`、`validate_deferred_value`、`cell_alloc_owned`、`jit_bailout_count`）统一置于 `#[cfg(feature = "perf-telemetry")]` 编译特性下，并使用**线程本地非原子（`Cell<u64>`）累加**，确保默认 `--release` 构建与生产二进制 **0 指令开销**。
   - **调用点显式白名单 + 批次到期机制**：在预热后热稳态区间采样；对合法宿主 `Value` 边界或尚未轮到迁移批次的已知调用点建立结构化白名单 `(call_site_id, allow_until_batch)`——凡未在白名单内的新增慢路径命中，或当前已完成批次达到 `allow_until_batch` 仍未清零的调用点，CI 立即报错拦截（既不误伤合法宿主边界，又强制未迁移项按批次到期清零）。
2. **门禁 2 · 逐跳 CoW×跨核写穿×纯句柄 `Slice`×`Option<Option<T>>` 差分模糊门禁**：并发覆盖“独占外层 `Vec` 持共享内层 `Vec` 链式写、`Op::Clone` / `FlatEnvelope` 跨核发送后源 Actor 立即原地写、`Map<K, Option<String>>` `Some(None)` vs `None`、空/非空 `Slice<u16/u32>` 跨 `await` 紧缩 GC、外部非对齐 `SharedBytes` 转 `PackedScalar`、`VecArena` 冷变体 `Enum`”，五套引擎结果逐位比对。
3. **门禁 3 · 混合状态 Actor 空载心跳 $O(1)$ 挂载、`<=128B` 静态断言与按需快照恢复门禁**：编译期断言 `size_of::<SlimActorHeap>() <= 128`，运行期校验 `TaggedColdPtr` 三档真实堆分配（`32B / 16B+slice / <=96B`）；1,000 句柄混合 Actor 跑 $10^5$ 条标量心跳与空 Actor 单回合差距 `< 10 ns`；并在跑完热回合后执行 `actor_snapshot / actor_checkpoint / code_change` 验证按需导出 `ActorStore` 100% 一致。
4. **门禁 4 · $10^5$ 长循环八表（含 `heap_cells/host_cells`）水位与按步长 `ctx.heap_bytes` 零净增门禁**：运行 $10^5$ 轮含局部 `List/Tree`、`VecArena` 冷变体 `Enum`、`PackedScalar` 子切片、带捕获闭包过滤、循环 `term:push` 与子 JSON 导出的长循环，断言全部八表水位与 `ctx.heap_bytes` 净增量严格 $\Delta = 0$。
5. **门禁 5 · 大数组 `BulkBlit`、跨前缀 B+ 树、Keep-Alive 分块流与线性斜率门禁**：`1 MB` `Vec<u8>` 经 `value_wire` 达 `memcpy` 带宽；`BPlusTree` 混合 `UCT\x01`、短键与异前缀键 100% 精确路由；同一 HTTP/1.1 Keep-Alive 连接连收多条带 `trailer` 的 chunked 响应零串包；`csv/template/logger/vec:dedup/lists:uniq/http1:chunks` 在 $N \to 4N$ 下耗时比 `< 5×`。
6. **门禁 6 · `cel-memory` 单测契约、多核无锁扩展与休眠回落门禁**：`cel-memory:112-172` 单测 100% 通过；8–32 线程并发压测 `persistent_term:get`、`BufferPool`、`OperationTable` 与 `RpcTable` 近线性扩展；突发峰值后 `process:hibernate()` 物理容量回落基线且 Observer 无锁采样零阻塞。

---

## 六、48 项断层 → 源码定位 → 架构支柱 → 交付批次 → 验收门禁全映射主索引表

| 编号 | 断层简称 | 核心源码文件与行号 | 归口支柱 | 交付批次 | 验收门禁 |
| ---: | --- | --- | --- | --- | --- |
| **#1** | 外部容器函数长循环八表与配额未回卷 | `cranelift_jit/lower.rs:10959`, `binary.rs:1068` | 支柱四 (P0-6) | Batch 3 | 门禁 4 |
| **#2** | 非标量 `Map` 丧失惰性 CoW 与 4 槽溢出 | `cranelift_jit.rs:1255`, `map.rs:460, 2470` | 支柱二 (P0-5) | Batch 3 | 门禁 2, 4 |
| **#3** | 嵌套短 `Vec` (`<=16` 字) 拷贝逐次堆分配 | `cranelift_jit/vec.rs:599` | 支柱二 (P0-5) | Batch 3 | 门禁 2, 4 |
| **#4** | `Option<V>` 返回容器缺失只读借用消除 | `cranelift_jit/lower.rs:14978` | 支柱三 | Batch 1 | 门禁 1, 4 |
| **#5** | `GbTree` AoS 混排与 `Ordsets` 线性移位 | `stdlib/std/gb_trees.cer:22`, `ordsets.cer:28` | 支柱五 | Batch 3 | 门禁 2, 5 |
| **#6** | 双 Cranelift 后端容器/表/字典快路径不对称 | `cranelift_jit/lower.rs` vs `proc_stackless.rs` | 支柱十 | Batch 5 | 门禁 1, 3 |
| **#7** | `BPlusTree` 固定首 8B 前缀碰撞退化 | `cel-table/src/bplus_tree.rs:21` | 支柱六 (P0-7) | Batch 5 | 门禁 5 |
| **#8** | `flat_msg.rs` 对混合 `Struct` 回退 `Value` 树 | `cranelift_jit/flat_msg.rs:106-195` | 支柱十 (P0-10) | Batch 5 | 门禁 1, 2 |
| **#9** | `Term` 双轨分裂堆与全局锁 `OwnedCell` | `term.cer:7`, `host_heap.rs:451`, `heap_codec.rs:435, 945` | 支柱七 | Batch 2 | 门禁 1, 4 |
| **#10** | `iolist` 7 字段胖 `WireToken` 展平与树化 | `stdlib/std/term.cer:291, 396` | 支柱七 | Batch 2 | 门禁 1, 4 |
| **#11** | `Json` 纯字符串包裹无索引重扫拷贝 | `celc-mir/src/codecs.rs:92`, `cranelift_jit/codecs.rs:472` | 支柱七 | Batch 2 | 门禁 1, 4 |
| **#12** | `String` 缺零拷贝切片与分块内联致解析雪崩 | `cranelift_jit/text.rs:9`, `csv/toml/yaml/xml.cer` | 支柱八 (P0-8) | Batch 2 | 门禁 2, 5 |
| **#13** | `lists/proplists` $O(N^2)$、比较 3× 克隆与 `heap_cells` 门控 | `lists.cer:48, 208, 481`, `proplists.cer:6`, `lower.rs:14405` | 支柱三 & 五 | Batch 1 & 3 | 门禁 1, 4, 5 |
| **#14** | `re::Pattern` 伪编译句柄与多匹配结果树化 | `stdlib/std/re.cer:35`, `codecs/re.rs:65` | 支柱八 | Batch 2 | 门禁 1, 4 |
| **#15** | HTTP 协议桥全表扫长度与 `decode_entry_value` | `cranelift_jit/host_call.rs:5118, 5247-5270` | 支柱十二 | Batch 6 | 门禁 1, 5 |
| **#16** | 小定长数组 `[T; N]` 堆句柄化与 GC/入口头耦合 | `cranelift_jit.rs:808`, `proc_stackless.rs:761`, `lower.rs:8331` | 支柱一 (P0-1) | Batch 1 | 门禁 2 |
| **#17** | 大定长数组 `[val; N]` $N$ 次 C 调用爆炸 | `cranelift_jit/ops.rs:998-1033`, `lower.rs:8307` | 支柱一 | Batch 1 | 门禁 1, 2 |
| **#18** | 窄数值数组 2×–8× 膨胀与链式左值写退化 | `cranelift_jit.rs:798`, `vec.rs:33`, `ops.rs:913` | 支柱一 & 二 (P0-2,5) | Batch 1 & 3 | 门禁 2, 4 |
| **#19** | C1M 每回合 `mount/unmount` $O(N_{\text{handles}})$ 扫描税 | `cranelift_jit/proc_stackless.rs:448-460, 508-513` | 支柱九 (P0-9) | Batch 4 | 门禁 2, 3 |
| **#20** | `SlimActorHeap` 紧贴 128B 与冷区 `Box<Enum>` 阶跃膨胀 | `cranelift_jit/proc_stackless.rs:225-294` | 支柱九 (P1-1) | Batch 4 | 门禁 3 |
| **#21** | 旧版 `actor Name` 四重悬崖与每回合 `ActorStore` 序列化 | `async_actor.rs:109, 444, 459, 1212`, `value_wire.rs:197, 205` | 支柱九 | Batch 4 | 门禁 1, 3 |
| **#22** | C1M `UnboxedProcMsg` 发送 `Map` 逐项堆分配风暴 | `cranelift_jit/proc_stackless.rs:1906-1925` | 支柱十 (P0-10) | Batch 5 | 门禁 1, 2 |
| **#23** | `process_dict` 双重编解码与 `hibernate()` 收缩盲区 | `stdlib/std/process_dict.cer:13`, `process_dict.rs` | 支柱九 | Batch 4 | 门禁 3, 6 |
| **#24** | `value_wire` `.cer` 三触发点与大数组百万递归配额误杀 | `celc-mir/src/value_wire.rs:188-205, 237`, `cel-nested-vm/src/concurrent/ets_bridge.rs:327` | 支柱九 & 十 | Batch 2 & 4 | 门禁 1, 5 |
| **#25** | 两层布局（JIT 槽位 vs 便携字节）五引擎契约与无锁自省 | `celc-cli/src/main.rs:90`, `sum_layout.rs`, `cranelift_jit.rs:796` | 支柱十 | Batch 5 | 门禁 2, 6 |
| **#26** | `clone_elision.rs` 四重保守封锁与 $O(K^2)$ 预算熔断 | `celc-mir/src/clone_elision.rs:127, 229, 319, 644` | 支柱三 | Batch 1 | 门禁 1, 4 |
| **#27** | `celc-ownership` 跨 `await` 禁借用与 `async-mir` 全克隆 | `celc-ownership/src/lib.rs:1348`, `celc-async-mir/src/owned.rs:160` | 支柱三 | Batch 1 | 门禁 2, 4 |
| **#28** | 闭包捕获、`recoverable` 与窄下标致整函数踢出 JIT | `cranelift_jit.rs:1542-1595`, `proc_stackless.rs:5020, 5064` | 支柱三 | Batch 1 | 门禁 1, 4 |
| **#29** | JIT 64 位槽位下不对称 `Enum` / `Option` / `Slice` 膨胀 | `cel-nested-vm/src/cranelift_jit.rs:796-870` | 支柱一 (P0-3,4) | Batch 1 | 门禁 2, 4 |
| **#30** | 双 JIT 位串/跳表差距、`map.rs` 7 处与 I/O 19 处 `Value` 装箱 | `host_call.rs:3797, 4484`, `map.rs:2142-3537`, `proc_stackless.rs` | 支柱二, 十 & 十二 | Batch 3, 5 & 6 | 门禁 1 |
| **#31** | `BufferPool` 双重清零、单锁与 `SharedBytes` `ArcInner` 拷贝 | `cel-memory/src/lib.rs:8-13, 34-106` | 支柱十一 (P1-2) | Batch 6 | 门禁 6 |
| **#32** | `persistent_term:get` 全局单 `RwLock` 读者缓存行乒乓 | `cel-nested-vm/src/concurrent.rs:252, 1729-1790` | 支柱十一 | Batch 6 | 门禁 6 |
| **#33** | `ZSetTable` 单 `RwLock` 与 `duplicate_bag` 线性删除 | `cel-table/src/zset.rs:713`, `ets/duplicate_bag.rs:307` | 支柱十一 | Batch 6 | 门禁 6 |
| **#34** | 大扇出 `links/monitors` 线性扫描与 `actor_dedup` 全表清理 | `cel-proc/src/pcb.rs:348`, `cel-nested-vm/src/actor_dedup.rs:119` | 支柱九 | Batch 4 | 门禁 3 |
| **#35** | `cel-io::OperationTable` 与副作用线程池接收端全局单锁 | `cel-io/src/lib.rs:81`, `cel-effects-executor/src/lib.rs:91` | 支柱十一 | Batch 6 | 门禁 6 |
| **#36** | `cel-protocol` HTTP 头 `BTreeMap` 分配与 WS 单字节解掩码 | `cel-protocol/src/lib.rs:12-52, 71-140` | 支柱十二 | Batch 6 | 门禁 5, 6 |
| **#37** | `cel-net` 共享入站锁、反应器清零分配与 `cel-tls` 半包拷贝 | `wire_service.rs:65`, `read_reactor.rs:465`, `cel-tls/src/lib.rs:354` | 支柱十二 | Batch 6 | 门禁 5, 6 |
| **#38** | `cel-rpc` 全局单锁 `pending` 表与每请求 `Condvar` 阻塞 | `cel-rpc/src/lib.rs:17-78` | 支柱十一 | Batch 6 | 门禁 6 |
| **#39** | `cel-distributed` 多把节点单锁、字符串 `BTreeMap` 与 `discovery` 单锁 | `cel-distributed/src/rpc.rs:212, 237`, `discovery.rs:220`, `rpc_pg.rs:15` | 支柱十一 | Batch 6 | 门禁 6 |
| **#40** | 原生宿主适配层每回合 4KB 清零缓冲与遗留 `cel-coro` 锁 | `cel-native-adapter/src/lib.rs:27, 30-33`, `cel-native-async/src/lib.rs:119` | 支柱九 | Batch 4 | 门禁 3 |
| **#41** | `BigInt` 单 `u64` 存 1 位十进制（19×）与 `Decimal` 双重转码 | `stdlib/std/bigint.cer:6, 124-176`, `decimal.cer:10-74` | 支柱八 | Batch 2 | 门禁 5 |
| **#42** | `vec:dedup` $O(N^2)$、谓词前克隆、缺预留与 `shuffle` 克隆交换 | `stdlib/std/vec.cer:47-181`, `rand.cer:68-82` | 支柱五 | Batch 3 | 门禁 4, 5 |
| **#43** | 多模块循环 `string:concat` $O(N^2)$ 与 URI/时间逐段拼接 | `template.cer:6`, `csv.cer:86`, `filename.cer:35`, `uri_string.cer:152` | 支柱八 | Batch 2 | 门禁 5 |
| **#44** | `ets` 双次 `term_to_binary` 密码学判等与 `tab2list` 全表物化 | `stdlib/std/ets.cer:145, 194, 222, 247, 257` | 支柱七 | Batch 2 | 门禁 1, 5 |
| **#45** | `http1:chunks` 拼回原始流二次 `decode_chunked` 解析拷贝 | `stdlib/std/http1.cer:50-75` | 支柱十二 (P1-3) | Batch 6 | 门禁 5 |
| **#46** | `logger` 每条重解析进程字典 JSON 与 `traceparent` 7 次切片 | `stdlib/std/logger.cer:118, 211, 249, 288-294` | 支柱八 | Batch 2 | 门禁 5 |
| **#47** | `sets/maps/list/tree/queue` 集合与高阶遍历物化全表临时 `Vec` | `sets.cer:47`, `maps.cer:52`, `tree.cer:26`, `queue.cer:140` | 支柱五 | Batch 3 | 门禁 4, 5 |
| **#48** | `zip:extract_file` 整包解压取单文件及 OTP/RPC 循环整表克隆 | `zip.cer:55`, `erpc.cer:19, 32`, `glock.cer:262`, `gen_statem.cer:20` | 支柱十二 | Batch 3 | 门禁 4, 5 |
