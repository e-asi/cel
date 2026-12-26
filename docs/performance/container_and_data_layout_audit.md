# Cel 全仓四大有限闭集 100% 销账式全景架构审计与统一重构总方案

本文档基于 `next_perf` 分支 `c769a1b2` 基线（实测平台：Intel Xeon Platinum 8481C，48 KiB L1d / 64 页 L1 dTLB / 2 MiB L2），摒弃“按微基准或局部线索抽查”的碎片化模式，对全仓 **四大有限闭集（`54/54` 个 Workspace Crate、`19/19` 种 `ValueShape` × `5/5` 套真实执行引擎、`65/65` 处 JIT 跨界 AST 慢路径、`87/87` 个 `stdlib/std/*.cer` 标准库模块）** 完成 **100% 逐项销账式源码普查**，完整归档 **48 项底层数据组织与运行时断层**、**十二大统一架构支柱（含 6 条 P0 级安全硬不变量）**、**六批次实施路线图** 与 **含零慢路径遥测硬计数器的六道自动化门禁**。

---

## 零、全仓四大有限闭集 100% 销账总台账（零盲区完备性证明）

为确保无任何死角遗漏，本次普查对代码库全部可数单元建立闭集核销账本：

### 1. 闭集一 & 二：编译器前端与 `19` 种 `ValueShape` × `5` 套真实执行引擎（`15/15` 编译器/VM Crate + `65/65` AST 慢路径）

- **13/13 编译器 `celc-*` Crate 核销**：
  - **检出核心优化源头隐患（4 个）**：`celc-ownership`（`await` 严禁借用视图 `#27`）、`celc-mir`（`clone_elision.rs` 严苛准入与 $O(K^2)$ 预算熔断 `#26`、`sum_layout.rs` 不对称枚举/Option/Slice 槽宽失真 `#29`、`value_wire.rs` `#24`、`codecs/heap_codec` `#9/#11`）、`celc-async-mir`（跨段 `carry` 强制按值 `clone` 且拒收捕获 `#27`）、`celc-continuation`（`FrameType` 仅支持 4 种标量 `#27`）。
  - **核实无独立数据布局热路径隐患（9 个）**：`celc-actor`（含遗留 `llvm_core` 死标志）、`celc-cli`（`:90-99` 已将全部 17 个 `*-llvm*`/`build`/`run-native` 命令硬编码退役报错；**全仓确认不存在 `celc-llvm` Crate，已修正原 `#25`**）、`celc-compat`、`celc-effects`、`celc-hir`、`celc-lexer`、`celc-packager`（仅对预编译动态库与元数据做 Ed25519 `.arb` 签名）、`celc-parser`、`celc-project`。
- **19/19 `ValueShape` × 5/5 真实执行引擎核销（`cel-nested-vm` + `cel-async-vm`）**：
  - **19 种形状**：`I64`, `U64`, `Narrow`, `Wide`, `Float`, `Bool`, `Char`, `Text`, `HeapText`, `Atom`, `Vector`, `Map`, `Binary`, `Array`, `Slice`, `Option`, `Result`, `Struct`, `Enum`。
  - **5 套真实执行引擎**：① `cranelift_jit/lower.rs`（同步叶函数 Tier-1 JIT）；② `cranelift_jit/proc_stackless.rs`（C1M 无栈进程 JIT）；③ `resumable_jit.rs` + `scalar.rs`（可挂起标量窗口 JIT）；④ `eval_bytecode.rs` + `eval_compiled.rs`（字节码 VM）；⑤ `eval.rs`（MIR 解释器，外加受限 4 标量 `cel-async-vm::PlanMachine`）。
- **65/65 `decode_entry_value` / `encode_entry_value` / `jit_value_codec_slow` 跨界点核销**：
  - `cranelift_jit.rs`（28 处：2 定义 + 14 内部递归 + 12 宿主进出边界）、`host_call.rs`（13 处 + 43 处 `FiberIoReply::Value` 装箱分支，见 `#15/#30`）、`map.rs`（7 处 `JitMap::Host` 写入编码回退，见 `#30`）、`codecs.rs`（5 处 `ValueBuiltin` 慢路径，见 `#11/#12/#14`）、`proc_stackless.rs`（5 处）、`host_heap.rs`（5 处，见 `#9/#24`）、`flat_msg.rs`（1 处注释）。

### 2. 闭集三：其余全部 `39/39` 个运行时、调度、存储、网络与分布式 Crate 核销（合计 `54/54` Workspace Crate 目录）

- **已核实底层设计优良 / 仅冷控制面无热路径隐患（24 个）**：
  `cel-abi`, `cel-allocator`（`<=512 KiB` MiMalloc 禁 THP）, `cel-app`, `cel-arb`, `cel-async-host`, `cel-cache`（实为原生 DLL 磁盘暂存冷缓存，运行期 `cache_table` 在 `cel-table/src/cache.rs` 且 `get` 已为纯分片读锁 + `fetch_max`）, `cel-cli`, `cel-code-lifetime`, `cel-counter`, `cel-eval`, `cel-inbox`, `cel-lifecycle`, `cel-loader`, `cel-mailbox`（已实现侵入式双链表 + `by_tag: HashMap<K, TagList, FastBuildHasher>` $O(1)$ 选择性接收）, `cel-noded`, `cel-release`, `cel-scheduler`（工作窃取队列与唤醒游标均已 `CachePadded` + 无锁 Observer 视图）, `cel-schema`, `cel-store`（实为不可变快照文件存储，非 `dets`）, `cel-supervisor`, `cel-timer`（已实现按 Worker 分片的 6 层 64 槽位图分层时间轮，24B 紧凑节点）, `cel-upgrade`, `cel-value-audit`, `cel-wire`（另含 `cel-value-runtime`，其 `heap_fast.rs:402` 已归入 `#24`）。
- **检出并发锁竞争、双重清零、帧拷贝或结构退化隐患（15 个 Crate，归入 `#31–#40`）**：
  `cel-coro`, `cel-distributed`, `cel-effects-executor`, `cel-io`, `cel-memory`, `cel-native-adapter`, `cel-native-async`, `cel-net`, `cel-proc`, `cel-protocol`, `cel-rpc`, `cel-runtime`, `cel-table`（`zset` / `duplicate_bag` / `bag`）, `cel-tls`（外加 `cel-nested-vm` 中的 `persistent_term` 与 `actor_dedup`）。

### 3. 闭集四：`stdlib/std/` 全部 `87/87` 个 `.cer` 标准库模块核销（共 9,641 行）

- **已核实纯宿主直通或无标准库层算法/布局缺陷（41 个）**：
  `atomic.cer`, `bag_table.cer`, `binary.cer`, `cache_table.cer`, `cel.cer`, `code.cer`, `config.cer`, `crypto.cer`, `debug.cer`, `distributed.cer`, `dns.cer`, `duplicate_bag_table.cer`, `file.cer`, `filelib.cer`, `gen_server.cer`, `hex.cer`, `http.cer`, `http2.cer`, `http3.cer`, `io.cer`, `io_lib.cer`, `json.cer`（宿主层见 `#11`）, `math.cer`, `mutex.cer`, `observer.cer`, `option.cer`, `ordered_set_table.cer`, `os.cer`, `persistent_term.cer`（宿主层见 `#32`）, `process.cer`, `result.cer`, `sys.cer`, `tcp.cer`, `time.cer`, `timer.cer`, `tls.cer`, `udp.cer`, `unicode.cer`, `ws.cer`, `zlib.cer`, `zset_table.cer`（宿主层见 `#33`）。
- **检出算法复杂度、数据表示、循环克隆或隐式序列化隐患（46 个模块，完整覆盖于 `#5/#9/#10/#12/#13/#14/#23` 及新增 `#41–#48`）**：
  `application.cer`, `base64.cer`, `bigint.cer`, `calendar.cer`, `csv.cer`, `decimal.cer`, `dets.cer`, `disk_log.cer`, `erpc.cer`, `ets.cer`, `filename.cer`, `fs.cer`, `gb_trees.cer`, `gen_statem.cer`, `glock.cer`, `http1.cer`, `http_client.cer`, `list.cer`, `lists.cer`, `logger.cer`, `maps.cer`, `node_message.cer`, `ordsets.cer`, `pg.cer`, `port.cer`, `process_dict.cer`, `proplists.cer`, `queue.cer`, `rand.cer`, `re.cer`, `sets.cer`, `stack.cer`, `string.cer`, `supervisor.cer`, `table.cer`, `template.cer`, `term.cer`, `test.cer`, `toml.cer`, `tree.cer`, `uri_string.cer`, `utTc.cer`, `vec.cer`, `xml.cer`, `yaml.cer`, `zip.cer`（精确合计 `41 + 46 = 87/87`）。

---

## 一、六维正交场景矩阵（从编译器前端、单容器基准到生产级分布式 Actor）

| 正交维度 | 分档与微观物理拐点 | 已达峰值象限 | 核心盲区与生产退化触发点 |
| --- | --- | --- | --- |
| **A. 数据、枚举与各类数组形态** | A1 单槽标量 · A2 定长数组 `[T; N]` (`<=64B` vs `[0; 1024]`) · A3 窄标量/大整数 (`Vec<u8..f32>`, `Wide`, `BigInt`) · A4 变长字节/文本/切片 (`CowBinary`, `CowText`, `Slice`) · A5 混合 `Struct` 与不对称 `Enum/Option` · A6 动态递归 `Term / Json / List` | A1 标量；`CowBinary` 零拷贝切片 | `[f64; 3]` 变堆 `JitVec`；`[0; 1024]` 1,025 次 C 调用；`Vec<u8>` 占 8B/元素膨胀 8×；不对称 `Enum` 按最大变体占满 104B、`Option<bool>` 占 16B；`BigInt` 每 `u64` 仅存 1 位十进制（膨胀 19×） |
| **B. 容器与标准库模块家族** | B1 连续序列 (`Vec/lists/proplists/Ordsets`) · B2 哈希关联 (`Map/Sets/Pdict`) · B3 树与队列 (`GbTree/Queue/tree`) · B4 并发表与存储 (`ETS/Table/ZSet/Bag/Cache/PTerm/Dets`) | 标量 CRUD、`Atomic`、`CacheTable` 读、`Mailbox` 标签接收、`ShardedTimer` | `GbTree` AoS 大值混排；`vec:dedup` / `lists:uniq` $O(N^2)$；`lists:sort/2` 单次比较 3× 克隆；`ets:match` 用两次 `term_to_binary` 判等；`persistent_term` 与 `ZSetTable` 全局单 `RwLock` |
| **C. 所有权、克隆消除与左值链** | C1 独占原地写与链式左值 (`state.items[i].tags[j] = x`) · C2 编译器 `clone_elision`（跨分支/循环/`await`） · C3 快照共享 · C4 CoW 分支单点写 · C5 长循环水位 | 单基本块纯标量 Copy 输出只读借用；顶层 `Vec` 原地写 | `clone_elision.rs` 遇非 Copy 字段、`if/match` 分支、循环或 `await` 立即放弃消除；非标量 `Map` 克隆 $O(N \times M)$；持外层容器关闭 `loop_arena_rewind` |
| **D. Actor 状态与 `value_wire` 触发层** | D1 C1M `proc_stackless` 挂载/卸载 (`SlimActorHeap <= 128B`，0 次 `value_wire`) · D2 旧版 `actor Name` (`async_actor.rs` + `ActorStore`) · D3 `hibernate()` 收缩与大扇出 `links/monitors` · D4 `.cer` 隐式 `value_wire` 三大触发点 vs Rust 宿主快照 API | C1M + `std::table` 零 `value_wire`；`<=8` 字段纯整数声明式 Actor | `mount/unmount` 每回合 $O(N_{\text{handles}})$ 扫描；旧 `actor Name` 含 `Map` 或 `len < cap` `Vec` 每回合触发 `ActorStore` 整包 `value_wire` 序列化；`links/monitors > 2` 线性扫描 |
| **E. 五套执行引擎、I/O 与分布式跨界** | E1 同步叶函数 (`lower.rs`) · E2 无栈进程 (`proc_stackless.rs`) · E3 闭包/窄下标 JIT 准入 · E4 跨进程信封与 TCP/UDP/WS/HTTP/TLS 栈 · E5 分布式 `cel-rpc / cel-distributed` | 纯无捕获标量下标函数；TCP `DirectReadBytes` | 带捕获闭包（如 `vec:filter` 回调）或 `u32` 下标导致**整函数踢出 Cranelift JIT**；`http1:chunks` 双重解析拷贝；`BufferPool` 双重清零；`cel-io/rpc/distributed` 多处全局单 `Mutex` |
| **F. 规模与键分布特征** | `<=64B` 定长数组内联 · `128B` Actor 堆头死线 · `48 KiB` L1d · `256 KiB` L1 dTLB · `1M` 并发常驻 · 高公共前缀键分布 | 递增整数键与短随机键 | `UCT\x01` 魔数头序列化键、URL 与多租户前缀键首 8B 100% 碰撞，击穿 `BPlusTree` `prefixes` 加速数组 |

---

## 二、实测性能断崖与全仓静态核算失真基线（Xeon Platinum 8481C）

1. **混合嵌套 `Struct` 容器实测（$N = 8,192$，7 槽 5 子句柄 `RichItem`）**：
   - `Vec<RichItem>` 读 **`12 ns`**（对比 Erlang `array` `143 ns` 快 **11.9×**）；而 `Map<u64, RichItem>` 读放大 **29.6×** 至 **`250 ns`**（标量 `8.45 ns`，Erlang `127 ns`），`GbTree<u64, RichItem>` 查/插放大至 **`795 / 2,525 ns`**（Erlang `123 / 606 ns`），`TableOrdDs` 复杂键读 **`604.93 ns`**（Erlang `203.29 ns`）。
2. **动态 `Term` 二进制编解码 5 档实测（Cel vs Erlang BEAM JIT）**：
   - 标量 `UInt` `76 / 86 ns`（vs `39 / 41 ns`）$\rightarrow$ 单层 3 元组 **`16.9k / 62.6k ns`**（vs `83 / 80 ns`，慢 **204× / 782×**）$\rightarrow$ 二层嵌套 `Tuple+List` **`107.6k / 116.6k ns`**（vs `310 / 267 ns`，慢 **347× / 437×**）$\rightarrow$ 三层 `Map+Nested` **`113.8k / 118.8k ns`**（vs `524 / 760 ns`）$\rightarrow$ 32 项嵌套列表 **`150.0k / 234.2k ns`**（vs `4.5k / 7.2k ns`）。
3. **生产级数组、枚举、闭包与混合状态 Actor 核心放大倍数**：
   - **空间膨胀**：`Vec<u8>` **8×**（10 万 Actor × 4KB = `3.2 GB` vs `400 MB`）；`Option<bool>` **16×**（16B vs 1B）；12 槽不对称 `Enum` 空变体 **13×**（104B vs 8B）；`BigInt` 十进制单数字 `u64` 存储 **19×**（乘法运算量放大 **~361×**）。
   - **整函数踢出 JIT 悬崖**：传入一个带外部捕获变量的闭包（`!captures.is_empty()`）或使用 `u32` 作数组下标，直接令函数从原生机器码跌回解释/窗口路径（慢 **20×–100×**）。
   - **每回合固定空转与分配风暴**：常驻 200 项 `Vec<RichItem>` 的 C1M Actor 处理空载心跳空跑 **1,002 次句柄头扫描**；旧版 `actor Name` 持 `Map` 或预留容量 `Vec` 每回合触发 **`ActorStore` + `value_wire` 全量字节序列化**；C1M `UnboxedProcMsg` 发送 1K 项 `Map` 触发 **2,001 次独立堆分配**；`BufferPool` 每次借还缓冲执行 **2× 全量清零**；`http1:chunks` 对分块正文执行 **2× 解析与 2× 内存拷贝**。

---

## 三、全仓四十八项底层数据组织与运行时断层总表（100% 闭集归档）

### A 组：容器内存、所有权回卷与核心序列（#1–#8，#13）
1. **外部容器函数长循环句柄失控**（`lower.rs:10959`、`binary.rs:1068`）：持任意外层 `Vec/Map` 即关闭 `loop_arena_headers`，且未回卷 `vecs/maps/map_strings` 与 `ctx.heap_bytes`。
2. **非标量 `Map` 丧失惰性 CoW 与 4 槽溢出**（`cranelift_jit.rs:1255`、`map.rs:460, 2470`）：值含子句柄时 `clone` 立即 $O(N \times M)$ 全表深拷；`SmallSlots > 4` 槽逐项分配 `Box<[u64]>`。
3. **嵌套短 `Vec` 拷贝逐次触发堆分配**（`vec.rs:599`）：`words <= 16` 不走 `VecStorage::Shared` 且无内联缓冲，随外层 `Struct` 读取逐次 `malloc`。
4. **`Option<V>` 返回容器缺失只读借用消除**（`lower.rs:14978`）：`elide_clone` 未覆盖 `maps:get`、`gb_trees:lookup`、`stack:peek`、`queue:peek`。
5. **`GbTree` 节点 AoS 键值混排与 `Ordsets` 移位**（`gb_trees.cer:22, 434-503`、`ordsets.cer:28, 109-124`）：`Node<K, V>` 内联大值污染缓存且旋转/遍历全克隆；`Ordsets` 线性搬移且归并每趟新建未预留 `Vec`。
6. **双 Cranelift JIT 后端容器/表快路径不对称**（`lower.rs` vs `proc_stackless.rs`）：`proc_stackless` 虽已有 `Atomic*` 与 `pdict_fast_ptr` 挂载，仍缺 `Pdict` 内联桶探测 IR、非原子 `DirectTableOp/FastTableOp`、大端融合与借用消除。
7. **有序并发表 `BPlusTree` 固定首 8B 前缀失效**（`cel-table/src/bplus_tree.rs:21`）：`key_prefix` 硬取 `k[0..8]`，遇 `UCT\x01`、URL、多租户键 100% 碰撞退化为跨堆全长 `memcmp`。
8. **`ScheduledActor` `flat_msg.rs` 对混合 `Struct` 回退树编码**（`flat_msg.rs:106-195`）：含 `Binary`、嵌套 `Vec/Map` 或 `>8` 个字符串字段直接返回 `None` 回退 `Value` 树。
13. **`lists` / `proplists` 二次方去重、全克隆切片、比较 3× 克隆与 `heap_cells` 门控**（`lists.cer:48, 208, 257, 481-483`、`proplists.cer:6-94`、`lower.rs:8180, 14405`）：`uniq/get_keys` $O(N^2)$；`sublist/split` 逐项深拷；`lists:sort/2` 每次比较 `before(clone(a), clone(b))` 加 `push(clone)` 触发 **3× 深克隆**；`lower.rs:14405` 在 `host_heap_ops.is_some()` 时对构造与通用解箱一刀切禁用本地 `heap_cells`。

### B 组：动态词项、JSON、字符串切片与协议编解码（#9–#12，#14–#15）
9. **`Term` 双轨分裂堆与全局锁编解码瀑布**（`term.cer:7`、`host_heap.rs:451`、`heap_codec.rs:435, 945`）：`Term` 占 24B 宽槽且子项强制包 `Heap<Term>`；`>=2` 层嵌套转 `Value` 树并抢全局 `Mutex` 分配 `OwnedCell`。
10. **`iolist` 7 字段胖 `WireToken` 数组展平**（`term.cer:291, 396`）：逐节点展平为含空 `String/Binary` 的 7 字段嵌套 `Result` 数组再解码为 `Vec<Value>`。
11. **`Json` 纯文本包裹无索引重扫**（`celc-mir/src/codecs.rs:92`、`cranelift_jit/codecs.rs:472`）：仅包原始 `String`，每次 `json:get/at` 从头词法扫描并 `to_owned()` 深拷贝子串（$O(K \times N)$～$O(N^2)$）。
12. **`String` 缺失零拷贝子切片致文本解析器分配雪崩**（`text.rs:9`、`csv/toml/yaml/xml.cer`、`string.cer:26`）：`TextSlot` 无 SSO 与子切片视图，`csv/toml/yaml` 逐字节 `string:slice` 堆分配，`string:join` 绕道 `Vec<Binary>` 重验 UTF-8，`binary:split` 逐段深拷。
14. **`re::Pattern` 伪编译句柄与结果集树化**（`re.cer:35`、`codecs/re.rs:65`）：仅存原始字符串，每次匹配查表并 `Regex::clone`，多匹配结果走 `Value::Vector`。
15. **HTTP 协议桥全表长度线性扫描与 `Value` 树转换**（`host_call.rs:5118, 5247-5270`）：每次收发全表扫 `sync_all_vec/binary_lens` 并经 `decode_entry_value` 树化拷贝。

### C 组：各类数组物理失真、生产级混合状态 Actor 与 `value_wire` 边界（#16–#25）
16. **小定长数组 `[T; N]` 堆句柄化失真与 GC 扫根耦合风险**（`cranelift_jit.rs:808, 1125`、`proc_stackless.rs:761`）：`[f64; 3]`、`[u64; 8]` 未内联进结构体/Actor 状态槽而分配堆 `JitVec`；且挂起 GC 将 `Array` 的 `slots[0]` 硬当 `vecs` 下标重映射。
17. **中大定长数组字面量 `[val; N]` $N$ 次 C-ABI 调用爆炸**（`ops.rs:998-1033`、`lower.rs:8307`）：`Op::Array` 展开为 `1` 次 `vec_new` + $N$ 次 `call_vec_push` + $N$ 次故障分支，且禁用了只读头部提升。
18. **窄标量与 16/32 位数组 2×–8× 槽宽膨胀与嵌套左值写退化**（`cranelift_jit.rs:798-804`、`vec.rs:33`、`ops.rs:913-965`）：`Vec<u8..f32>` 每元素占 8B `u64` 槽；嵌套链式写 `state.items[i].tags[j] = x` 缺独占左值投影保护。
19. **C1M `proc_stackless` 每回合唤醒/挂起 $O(N_{\text{handles}})$ 固定扫描税**（`proc_stackless.rs:448-460, 508-513`）：`mount_into_ctx` 遍历全部 `vecs/maps` 重建头部，`unmount_from_ctx` 全表扫 `sync_all_vec/binary_lens`。
20. **`SlimActorHeap == 128 B` 零余量碰撞与 `SlimColdArenas` 360B+ 阶跃膨胀**（`proc_stackless.rs:225-294`）：堆头已满 128B；状态帧 `>20` 字或 1 个动态字符串键即整块分配含空 `HashMap` 的 `SlimColdArenas`。
21. **旧版声明式 `actor Name { state }` 四重悬崖（含每回合 `ActorStore` 序列化暗税）**（`async_actor.rs:109-111, 444, 459, 1212, 1280`、`value_wire.rs:197, 205`、`cranelift_jit.rs:2752`）：① 非 `i64/u64/bool` 字段即跌入 `Vec<Value>`；② 每回合全量导入导出 `Value` 树；③ 每回合第 `444` 行调 `validate_deferred_value` 被 `Map` 或 `len < cap` `Vec` 拒绝，迫使第 `459` 行调 `encode_digested` 将整个 `state` 序列化成 `Vec<u8>` 写入 `ActorStore`；④ `state_len > 8` 关闭原地更新与 `flat_batch`。
22. **C1M 跨进程消息 `UnboxedProcMsg` 逐项堆分配风暴**（`proc_stackless.rs:1906-1925`）：`pack_composite_slots` 发送非标量 `Map` 时逐键值 `.to_vec()` 产生 $2N+1$ 次独立堆分配，含 `Term/Json` 回退 `Value` 树。
23. **`process_dict` 复杂状态双重编解码税与 `hibernate()` 块收缩盲区**（`process_dict.cer:13`、`process_dict.rs`）：通用层仅收序列化 `Binary` 且底层为 `BTreeMap<Vec<u8>, Vec<u8>>`；`hibernate()` 缺分块池空块释放契约。
24. **`value_wire.rs` 两层触发边界（`.cer` 三大隐式触发点 vs Rust 宿主快照 API）与大数组百万递归配额误杀**（`value_wire.rs:188-205, 237-240`）：`actor_snapshot/checkpoint` 仅限外部 Rust 宿主 API（C1M + `std::table` 0 次调用）；`.cer` 隐式触发点为 ① 旧 `actor Name` 每回合落库、② `ets_bridge.rs:327, 348, 550` 非标量项、③ `heap_codec.rs:985` / `cel-value-runtime/src/heap_fast.rs:402` / `format_values.rs:135` `Heap<T>` 慢路径。遇 `1 MB` `Vec<u8>` 时逐元素递归 104 万次并撞爆 `max_wire_nodes()` 报错。
25. **五套真实执行引擎 `ShapeLayout` 对齐与 Observer 无锁自省边界**（`celc-cli/src/main.rs:90-99`、`celc-packager`、`cel-nested-vm`、`observer`）：修正此前对已退役 `celc-llvm` 的引用——实际须在 **Cranelift 双后端（`lower.rs` + `proc_stackless.rs`）、`resumable_jit`、`eval_bytecode/compiled` 与 `eval.rs`** 五套存续引擎及 `.arb` 宿主边界间保持 `ShapeLayout` 逐位一致；Observer 与 `process:info` 必须无锁原子读取 `heap_bytes`。

### D 组：编译器前端所有权消除、整函数 JIT 弃权与形状填充层（#26–#30，闭集一 & 二新增）
26. **MIR `clone_elision.rs` 严苛准入与 $O(K^2)$ 预算熔断致只读借用克隆大面积失效**（`celc-mir/src/clone_elision.rs:127, 164-166, 205-338, 644`）：① `is_pure_readonly_copy_out_op` (`:229`) 要求读取结果 `!contains_heap() && is_copy_value()`，凡提取 `String/Binary/Vec/Map/Option<Struct>` 字段一律保留深克隆；② `can_elide_readonly_borrow` (`:319`) 仅允许无分支 `Exit::Jump`（`hops < 16`），遇 `if/match` (`Exit::Branch`) 或循环立即放弃；③ 不识别带 `borrowed_params` 的只读函数调用；④ 别名去重线性扫描 `replaced_sources` 呈 $O(K^2)$ 且 `MAX_LIVENESS_WORK` 超限整函数静默放弃优化。
27. **`celc-ownership` 跨 `await` 严禁借用视图与 `celc-async-mir` 跨段全量克隆**（`celc-ownership/src/lib.rs:1348-1376`、`celc-async-mir/src/owned.rs:160, 200, 208`、`celc-continuation/src/lib.rs:11`）：`await` 处存在任何活跃 `borrowed_view` 直接报编译错误 `BorrowAcrossSuspend`，迫使标准库与业务代码大量手写前置 `clone(...)`；`celc-async-mir` 跨段 `carry` 强制按值克隆且拒绝捕获函数。
28. **闭包捕获、`recoverable` 与窄整数下标触发“整函数踢出 Cranelift JIT”全局悬崖**（`cranelift_jit.rs:1542-1560, 1585-1824`、`proc_stackless.rs:5020, 5064, 5717`、`resumable_jit/scalar.rs:671-745`）：任何带环境捕获的闭包（`!func.captures.is_empty()`，如传给 `vec:filter`/`lists:sort` 的匿名函数）、`func.recoverable`、`Narrow(u8..u32)/Wide` 作下标或长度、`BinaryPush` 推浮点/`i128`、`!supports_equal(shape)` 都会令整函数（及调用链）从 Cranelift JIT 弃权跌落至 `resumable_jit`（其标量窗口遇 `Map/VecPush/TextConcat/Call` 再次截断）或字节码/解释器，慢 **20×–100×**。
29. **不对称 `Enum` / `Option` / `Result` / `Slice` 物理槽宽膨胀**（`cranelift_jit.rs:796-870`、`sum_layout.rs:22-38`）：`Option/Result/Enum` 无 niche 优化且固定加 1 个 8B tag 槽（`Option<bool>` 膨胀 16× 至 16B）；不对称 `Enum` 固定占 `1 + max_variant_slots`（含 1 个 12 槽冷变体即令所有空变体占 `104 B`）；`Slice<T>` 占 1 槽堆句柄而非零分配 `(ptr, len)` 胖指针视图。
30. **双 Cranelift 后端位串/跳表/编解码失配与 UDP/WS/TCP-Write/DNS/Store 宿主回调 `Value` 装箱**（`lower.rs` vs `proc_stackless.rs`、`host_call.rs:1006-1380, 3797, 4135, 4484, 4676`、`map.rs:2142-3537`）：`proc_stackless` 缺失位串 `BinaryPush/Concat` 内联（49 vs 6）、模式匹配 `BrTable` 跳表（1 vs 0）与部分 `codecs/Text` 内联；`host_call.rs` 除 TCP 读已有 `DirectReadBytes` 外，UDP 收（每次拼 3 元素 `Value::Record`）、TCP 写、WS 收、DNS、Store 仍走 `FiberIoReply::Value` 装箱；`map.rs` 持宿主 `JitMap::Host` 时存在 7 处 `encode_entry_value` 慢路径。

### E 组：运行时内存池、并发存储、网络协议栈与分布式集群层（#31–#40，闭集三 39 Crate 新增）
31. **`cel-memory` `BufferPool` 全局单锁 `BTreeMap`、归还+借出双重清零与 `SharedBytes` 额外拷贝**（`cel-memory/src/lib.rs:10-12, 34-106`）：`drop` 执行 `data.fill(0)` 且 `checkout` 再次 `resize(len, 0)`（2× 带宽浪费）；全局单 `Mutex<BTreeMap>`；`SharedBytes::new(Vec<u8>)` 调 `Arc::from(bytes)` 整块重分配拷贝。
32. **`persistent_term:get` 全局单把 `RwLock` 读者缓存行乒乓**（`cel-nested-vm/src/concurrent.rs:252, 1729-1790`）：多核高频读取全局配置常量时争抢同一把 `RwLock<Constants>` 读者计数并原子增减 `Arc`，引发跨核 cache-line bouncing。
33. **`cel-table` 中 `ZSetTable` 未分片单 `RwLock` 与 `duplicate_bag` 同键线性删除**（`cel-table/src/zset.rs:713-714`、`ets/duplicate_bag.rs:20, 307-325`、`bag.rs:55-100`）：`ZSetTable` 单把 `RwLock<ZSetInner>` 串行化全表读写；`ets/duplicate_bag` 同键桶无哈希索引致 `delete_object` 线性 `retain` $O(M)$，`DupIndexedBag` 高重复值删除下标修正 $O(K \log K + K \cdot D)$。
34. **`cel-proc` 大扇出进程 `links/monitors` 溢出后 $O(N)$ 扫描与 `actor_dedup` 全表 `retain`**（`cel-proc/src/pcb.rs:348-350`、`cel-nested-vm/src/actor_dedup.rs:63-67, 119`）：监督者/网关进程挂载 `>2` 个 `link/monitor` 后退化为无索引 `Vec` 线性查找删除；`actor_dedup` 单锁 `HashMap` 过期清理持锁执行全表 $O(N)$ `retain`。
35. **`cel-io` 全局单锁 `OperationTable` 与 `cel-effects-executor` 接收端单锁串行**（`cel-io/src/lib.rs:81-96`、`cel-effects-executor/src/lib.rs:22, 37, 91, 101`）：所有异步 I/O 令牌注册/完成争抢单把 `Mutex<Table>`；阻塞副作用线程池全部 Worker 争抢单把 `Arc<Mutex<mpsc::Receiver<Task>>>`。
36. **`cel-protocol` HTTP/1.1 头 `BTreeMap` 逐项分配与 HTTP/WS 帧拷贝解掩码**（`cel-protocol/src/lib.rs:12-15, 35, 41-52, 71-98, 139-140`）：每请求建 `BTreeMap<String, String>` 产生 $2H+4$ 次堆分配；body/chunk 与 WS 帧无条件 `.to_vec()` 且 WS 按单字节 `i % 4` 解掩码。
37. **`cel-net` 共享 `Mutex<WireIngress>`、反应器每次零初始化分配与 `cel-tls` 半包残留拷贝**（`cel-net/src/wire_service.rs:65, 72`、`read_reactor.rs:465`、`cel-tls/src/lib.rs:354-372`）：多连接入站争抢同一 `Arc<Mutex<WireIngress>>`；`read_reactor` 每次读分配清零 `vec![0u8; max_chunk]`；`cel-tls` 半包残留每次 `.to_vec()`。
38. **`cel-rpc` 全局单锁 `pending` 表 + 每请求 `Condvar` 阻塞 OS 线程**（`cel-rpc/src/lib.rs:17-51, 58-78`）：单把 `Mutex<HashMap>` 串行化全部 RPC 注册完成，每请求分配 `Arc<Slot>`（`Mutex+Condvar`）阻塞工作线程。
39. **`cel-distributed` 节点级多把全局锁、字符串 `BTreeMap` 路由与 `cel-noded` 单锁串行**（`cel-distributed/src/rpc.rs:212, 237-240`、`discovery.rs:220-226`、`rpc_pg.rs:15, 29, 251`）：`Shared` 挂全局 `exports: RwLock<BTreeMap<String,_>>`、`monitors/groups/events: Mutex`、`peers: BTreeMap`；`discovery` 与 `ReplayCache` 单锁串行；`rpc_pg` 多层字符串 `BTreeMap`。
40. **原生宿主适配层每回合零初始化缓冲与遗留 `cel-coro/cel-runtime` 锁开销**（`cel-native-adapter/src/lib.rs:27-33`、`cel-native-async/src/lib.rs:119-125`、`cel-coro/src/lib.rs:43-47`、`cel-runtime/src/lib.rs:143-165, 433`）：每次原生宿主调用/续体恢复分配清零 1–3 个 `4 KiB` 缓冲；遗留 `cel-coro/cel-runtime` 每帧/每邮箱独立 `Mutex`。

### F 组：标准库 `87/87` `.cer` 全量扫描检出的算法与数据表示层（#41–#48，闭集四新增）
41. **`bigint.cer` 单 `u64` 仅存 1 位十进制数字（19× 空间 / ~361× 乘法膨胀）与 `decimal.cer` 双重 UTF-8 往返**（`bigint.cer:6, 124-176`、`decimal.cer:10-74, 116`）：`digits: Vec<u64>` 每 8B 仅存 `0..9`，`divmod` 每轮新建 `Vec` 搬移并逐次减法试商；`decimal:parse/format` 经历两次全量 UTF-8 往返与冗余 `clone`。
42. **`vec.cer` $O(N^2)$ 去重、谓词前预克隆、无预留扩容与 `rand:shuffle` 克隆交换**（`vec.cer:47-181`、`rand.cer:68-82`）：`vec:dedup` 线性查重 $O(N^2)$ 且重复项先克隆再丢弃；`vec:filter/find` 先 `clone(xs[i])` 再跑 `pred`；`map/slice/repeat/zip/enumerate` 未调 `with_capacity`；`rand:shuffle` 每次交换 2× 深克隆（缺 `vec_swap` 原语）。
43. **多模块循环内 `string:concat` $O(N^2)$ 重分配与 URI/Calendar/Base64 低效编码**（`template.cer:6-62`、`csv.cer:86-105`、`filename.cer:35-44`、`uri_string.cer:28-77, 152-278`、`calendar.cer:105-120`、`base64.cer:6-16`）：`template:render`、`csv:stringify`（行内+行间双重）、`filename:join_list` 循环内 `string:concat` 呈 $O(N^2)$；`uri_string` 逐字节宿主 `binary:push`；`calendar:rfc3339_format` 11+ 次拼接；`base64` 绕道 `String` 多重 UTF-8 校验。
44. **`ets.cer` 用“双次 `term_to_binary` + `crypto:hash_equals`”判等及 `fold/match_object` 全表反序列化**（`ets.cer:145-152, 194-200, 222-224, 247, 257`）：`bind_object` 每个待匹配字段调两次 `term_to_binary` 再走密码学恒定时间比较判等；`foldl/foldr/match_object` 调 `tab2list` 全表反序列化成 `Vec<Term>`；`dets/disk_log/node_message/table` 复杂项读写均受 `term_to_binary` 直连放大。
45. **`http1.cer` 分块正文“拼回原始 chunk 流再二次解析拷贝”双倍开销**（`http1.cer:50-75, 113, 129`、`http_client.cer:25-35, 54`）：`http1:chunks` 已逐块读出 `data`，却把 `size_line + data + crlf + trailer` 拼回完整原始流后再调 `http:decode_chunked` 做第二次解析与正文分配拷贝（2× 内存峰值 + 2× 拷贝）。
46. **`logger.cer` 每条日志全量重解析 `process_dict` JSON 元数据、$O(N^2)$ 键值拼接与 7 次 `traceparent` 堆切片**（`logger.cer:83-97, 114-127, 211-220, 249-253, 288-294`）：每次 `emit` 从 `process_dict` 取字节 `decode_utf8 -> json:parse -> json:stringify`；`format_kv` 循环 4 层 `string:concat`；`traceparent_parse` 连续 7 次 `string:slice`。
47. **`sets.cer` / `maps.cer` / `list.cer` / `tree.cer` / `queue.cer` 遍历与集合运算强制物化中间全表 `Vec`**（`sets.cer:47-120`、`maps.cer:52-61, 111-138`、`list.cer:208, 236-245`、`tree.cer:26`、`queue.cer:140-170`）：`sets` 交并差/子集与 `maps` 合并/映射/过滤均先列表推导物化整份 `Vec` 再逐项 `clone`；`tree:split` 每节点强制 `clone(branch.value)`。
48. **`zip:extract_file` 整包解压取单文件及 OTP / 分布式控制模块循环整表克隆**（`zip.cer:30-65`、`erpc.cer:19, 32, 60`、`glock.cer:98, 165, 262-291`、`gen_statem.cer:20, 24-26`、`application.cer:79, 106`、`pg.cer:86`、`supervisor.cer:95`、`fs.cer:92-112`、`port.cer:84`、`test.cer:64`、`utTc.cer:100`）：`zip:extract_file` 解压归档全部文件仅取 1 个；`erpc` 每次请求克隆 `state.exports` 且循环内每次解码克隆 `state.atoms`；`glock:update` $O(W \cdot R)$ 循环克隆；`gen_statem:next_state` 为判等深克隆两状态并全量克隆 `deferred` 队列。

---

## 四、十二大统一架构支柱与六条 P0 级安全硬不变量（成批收敛全部 48 项断层）

所有改造均保持对外 `.cer` 语法与公开标准库签名 **100% 兼容**，不打零散补丁，按以下十二大底层架构支柱系统性收口：

### 支柱一：三档数组、紧凑和类型与 `Slice` 胖指针物理布局统一——根治 #16、#17、#18、#29
- **权威内联定长数组谓词 `is_inline_array(elem, len)`（`<=64 B` / `<=8` 槽扁平展开）**：
  - **【P0 安全不变量 1 · 全链路内联数组根扫描与五引擎一致性】**：`ShapeLayout`、`ClonePlan`、`proc_stackless.rs:761` `mark_and_remap_slots`、`FlatEnvelope`、`encode/decode_entry_value` 及全部五套存续执行引擎**必须共享同一 `is_inline_array(elem, len)`**；为 `true` 时按 $N$ 个连续 `elem` 槽原地递归扫描，严禁将 `slots[0]` 误作 `ctx.vecs` 下标覆写用户数值。
- **`[val; N]` 单次批量初始化与只读头提升**：同值数组走 `jit_array_splat`（单次定容分配 + `memset`/字广播），异构大字面量走只读模板 `memcpy`，放开 `lower.rs:8307` 头部提升。
- **`PackedScalar`（`1/2/4 B` 紧凑步长 `Vec<u8..f32>`）**：底层 `ArenaVec<u8>` + Cranelift `uload8..32 / sload8..32 / istore8..32`，`Vec<u8>` 内存降 **8×**。
- **紧凑 `Option/Enum` 判别码与零分配 `Slice<T>` 视图**：为 `Option<bool/NonZero/句柄>` 引入 niche / 单槽位打包判别码；对极大冷变体不对称 `Enum` 支持自动间接装箱（Boxed cold payload）消除 `104 B` 帧膨胀；`Slice<T>` 在借用周期内表示为双字 `(base_handle_or_ptr, offset_len)` 视图。

### 支柱二：扁平多槽哈希池、独占左值投影链与安全惰性 CoW——根治 #2、#3、#18、#30（`map.rs`）
- **`MultiTable` 连续 `ArenaVec<u64>` 槽池 + 32 叉 `PersistentMultiTable` + 宿主 `JitMap::Host` 首次触达即转原生表**（消除 `map.rs` 7 处 `encode_entry_value` 回退与 `SmallSlots > 4` 堆溢出）。
- **【P0 正确性不变量 2 · 仅父共享态降级、独占左值保 `Owned` 与紧缩 GC 去重】**：
  1. `Demote-on-Extract` **严格仅在外层父容器共享（`Arc::strong_count > 1` 或 `VecStorage::Shared`）时**才递归清零子句柄 `fast_cap / writable_cap`；独占父容器（`strong_count == 1`）下的嵌套链式写 `state.items[i].tags[j] = x`（Unique In-Place Lens）与 `Take-Modify-Put` 全程保 `Owned` 零深拷。
  2. `compact_ctx_from_frame_roots` 按 `Arc::as_ptr` 建立去重映射表，禁止 `Arc::make_mut` 拆散共享或将共享子缓冲误写回 `Owned`。

### 支柱三：编译器前端跨控制流/`await` 借用克隆消除与 Cranelift 全准入扩容——根治 #4、#13、#26、#27、#28
- **升级 MIR `clone_elision.rs` 为基于支配树与 `BitSet` 活跃性的全控制流只读投影消除**：
  - 解除 `is_pure_readonly_copy_out_op` 仅限标量的封锁，支持非逃逸复合字段投影（`ReadOnlyProjection`，贯穿 `maps:get`、`gb_trees:lookup`、`stack/queue:peek`、`Some(x)` 解构与只读比较器 `lists:sort/2` / `vec:filter`）；支持跨 `Exit::Branch` 与循环不变量回边消除只读克隆；用别名根等价类 `HashSet` + `BitSet` 取代 $O(K^2)$ 线性扫描，彻底消除大函数预算熔断。
- **跨 `await` 只读共享句柄保留（`celc-ownership` + `celc-async-mir`）**：区分“裸指针视图（不可跨挂起点）”与“只读竞技场/CoW 句柄引用（可安全保存在挂起帧并在紧缩 GC 中重映射）”，消除异步代码被迫手写的前置 `clone(...)`。
- **扫除 Cranelift JIT 整函数弃权悬崖（`cranelift_jit.rs` + `proc_stackless.rs`）**：
  - 为闭包引入统一扁平环境指针 ABI（`(fn_ptr, env_handle)`）直编入 Cranelift JIT（彻底激活 `vec:filter/map/find`、`lists:sort` 等高阶闭包原生机器码执行）；支持 `Narrow(u8..u32)` 下标自动零/符号扩展；将 `STACKTRACE`/`recoverable` 等冷特性局部化为慢路径块而非整函数弃权；按具体 `Heap<T>` 形状解耦 `lower.rs:14405` 本地 `heap_cells`。

### 支柱四：全通道逃逸屏障与七表 + `heap_bytes` 配额循环回卷——根治 #1
- 正向追踪五类逃逸屏障（循环头 `phi`、外层 `Vec/Map` 写、`process_dict/persistent_term/ets/table/bag/zset/cache` 写、Actor `send`、可变闭包捕获）；无逃逸时在循环回边统一回卷 **`binaries`、`texts`、`vecs`、`maps`、`term_nodes`、`jsons`、`map_strings`** 七表水位并精确扣减 `ctx.heap_bytes`；动态 `Map<String, V>` 只读查找零驻留借用比对。

### 支柱五：双字位打包真 16B SoA 有序树、原生 `vec_swap` 与零物化集合算法——根治 #5、#13、#42、#47
- `gb_trees.cer` 采用双 64 位字位打包拓扑数组 `topo: Vec<{u64, u64}>` + `keys: Vec<K>` + `vals: Vec<V>` 实现严格物理 **16 B/节点**（单缓存行 4 节点，旋转与键遍历 0 次触碰 `V`）。
- 新增编译器内联槽交换原语 `vec_swap(v, i, j)`（根治 `rand:shuffle` / 排序交换克隆）及 `Map`/`Set` 零中间 `Vec` 内部迭代/交并差原语（根治 `sets.cer`、`maps.cer`、`queue:fold` 全表临时 `Vec` 物化）；`vec:dedup`、`lists:uniq`、`proplists:get_keys` 全部升级为 $O(N)$ 哈希判重且统一预留 `with_capacity`；`lists:sublist/split` 复用 $O(1)$ `VecStorage::Shared` 切片。

### 支柱六：B+ 树三路锚点预判 `lcp_skip` 与边界重算——根治 #7
- **【P0 正确性不变量 3 · 查询键 vs 节点锚点前缀三路预判】**：查询键 `q` 进入节点先执行 `cmp = q[..min(q.len(), lcp_len)].cmp(&keys[0][..lcp_len])`（`<` 直返 `0`，`>` 直返 `len`，仅 `Equal` 提取 `q[lcp_len..lcp_len+8]` 二分 `prefixes`）；触及首尾槽改变 `lcp_len` 时原地刷新全部 16/32 个前缀；补齐 `contains_key` 零拷贝探针。

### 支柱七：栈顶尾追加 `TermArena`、结构直判 `term:eq` 与防钉住 `JsonTape`——根治 #9、#10、#11、#44
- **`TermArena` + 原生 `term:eq`**：`term_nodes: ArenaVec<u64>` 支持栈顶独占 $O(1)$ 原地尾追加与挂起紧缩 GC，`term_to_binary / binary_to_term / iolist` 无锁单趟流式直通（同步提速 `dets`、`disk_log`、`node_message`、`table:put_term` 百倍以上）；新增 `term:eq(a, b)` 在竞技场槽上直接递归判等，彻底拔除 `ets.cer:247` “两次 `term_to_binary` + `crypto:hash_equals`” 判等暗税，并为 `ets:foldl/match_object` 提供分片流式游标免 `tab2list` 全表物化。
- **`JsonTape` 扁平索引**：`(doc_id, node_idx)` 句柄跨界导出时按子节点字节跨度切片，挂起 GC 对 `>4 KiB` 大母串仅剩 `<1/8` 存活子串时自动切出独立小文档防钉住。

### 支柱八：指数分块池 `CowText`、单趟 `StringBuilder` 与基数 $10^9 / 2^{64}$ `BigInt`——根治 #12、#14、#41、#43、#46
- **【P0 安全不变量 4 · 指数分块固定地址防裸指针 UAF】**：`TextArena` 升级为与 `BinaryPool` 同构的永不重分配指数分块池 `chunks: Vec<Vec<CowText>>`（含 23B `CowText::Inline`，`as_string -> as_str`）。
- **单趟缓冲构建器与下沉编解码**：提供基于字节游标 `string:byte_at` 与单块预留缓冲的 `string:join / concat_parts`，一次性重写 `csv`（解析+序列化）、`toml/yaml/xml`、`template:render`、`filename:join_list`、`calendar:rfc3339_format`、`logger:format_kv`（消除全部循环 `string:concat` $O(N^2)$ 退化，同时在 `logger.cer` 缓存已格式化进程元数据后缀并用字节下标解析 `traceparent`）；`uri_string` 与 `base64` 直通 Rust `&[u8]` 切片快路径；正则采用 `Pattern { source: String, cache_id: u64 }`。
- **`BigInt` 紧凑基数重构**：将 `bigint.cer` 从“每 `u64` 存 1 位十进制（`0..9`）”升级为 base-$10^9$（或宿主 `u64` base-$2^{64}$ limb + Knuth D 除法与零 UTF-8 往返 `Decimal` 格式化），内存立降 **19×**、乘除吞吐提升两个数量级。

### 支柱九：C1M 与声明式 Actor 统一底座（$O(1)$ 挂载、严守 `128B`、砍掉 `ActorStore` 暗税、大扇出哈希升级）——根治 #19、#20、#21、#23、#34、#40
- **24B 配对单块池 `VecArena / MapArena { hdrs_ptr, items_ptr, len, cap }`**：`mount_into_ctx` 变为纯 **$O(1)$ 结构体交换**（0 循环重建），`unmount_from_ctx` 凭 `inline_vec_dirty / inline_bin_dirty` 标志 **$O(1)$ 跳过全表长度扫描**。
- **【P0 内存死线不变量 5 · `SlimActorHeap == 128 B` 精确账本与三级冷扩展】**：Tier 0 `SlimActorHeap` 严守 `128 B`（`16+32+24+24+8+8+8+8`）；Tier 1a `SingleBin0(32B) / FrameOnly(16B)`；Tier 1b `SlimDataArenas(<=96B)`；Tier 2 `HostBridgeCold`（隔离罕见 `host_vm_cells`）。
- **旧版 `actor Name`（`ScheduledActor`）与遗留宿主协程统一收敛至 C1M `SlimActorHeap`**：废除 `HotState { values: Vec<Value> }`、`state_len <= 8` 限制及 `async_actor.rs:444, 459` 每回合触发的 `validate_deferred_value` + `ActorStore::commit_async_state_only`（`value_wire` 整包序列化暗税），达成与 C1M 一致的**每回合 0 次 `Value` 转换、0 次 `value_wire` 调用**；原生宿主适配层复用线程本地可增长缓冲免每回合 `4 KiB` 零初始化。
- **大扇出 `links/monitors` 自适应哈希化、`process_dict` 直挂与 `hibernate()` 深度收缩**：`cel-proc` `ColdData` 在 `links/monitors > 8` 时自动由 `SmallVec` 升级为 `FastBuildHasher` 紧凑哈希集（$O(1)$ `demonitor/unlink`）；`actor_dedup` 增加按过期时间排序的 `VecDeque` 均摊 $O(1)$ 淘汰；`process_dict` 换用紧凑哈希表并支持竞技场直挂；`hibernate()` 强制释放尾部空分块并 `shrink_to_fit`。

### 支柱十：统一跨进程信封 `FlatEnvelope`、双 JIT 全快路径共享与 `value_wire` `BulkBlit`——根治 #6、#8、#22、#24、#25、#30
- **【P0 线程安全不变量 6 · 单块连续 `FlatEnvelope` 与 `SharedBytes::mark_pinned(Release)`】**：合并 C1M `UnboxedProcMsg`（消除 1K 项 `Map` 的 2,001 次分配）与 `flat_msg` 为单块连续 `Box<[u64]>` 槽带信封；发送前对 `CowBinary::Shared` 调 `mark_pinned()` 并清零写容量；含句柄复合结构经扁平重定位表在接收端 $O(1)$ 批量绑定。
- **`shared_fast_ops.rs` 双 Cranelift 后端全对齐**：将 `Pdict*` 内联探测、非原子 `DirectTableOp/FastTableOp`、位串 `BinaryPush/Concat`、模式匹配 `BrTable` 跳表、`codecs::operation` 与 `Text*` 快路径统一共享给 `lower.rs` 与 `proc_stackless.rs`。
- **收敛 `.cer` 隐式 `value_wire` 触发面 + 原生数值数组 `BulkBlit`**：热路径消除 `value_wire` 调用后，在 `value_wire.rs` 对原生固定位宽标量数组 `[T; N]` / `Vec<T>` 增加小端连续字节块直写 `BulkBlit`（计 1 节点配额 + 字节长度，根治 `1 MB` `Vec<u8>` 104 万次递归与配额误杀）；五套存续执行引擎共享 `ShapeLayout`，Observer 无锁原子读取 `heap_bytes`。

### 支柱十一：无锁/分片并发运行时与分布式集群数据面（`ArcSwap` 常量池、TLS 缓冲池、分片 I/O & RPC）——根治 #31、#32、#33、#35、#38、#39
- **`BufferPool` 线程本地无锁自由链表与单次按需清零**（`cel-memory`）：按线程本地 2 的幂次桶缓存缓冲，仅在需要零缓冲时清零 1 次，`SharedBytes::new` 直转 `into_boxed_slice()` 零重拷。
- **`persistent_term` 无锁 `ArcSwap` 快照直读 + 并发表细粒度扩展**：将 `persistent_term` 的全局 `RwLock` 换为无锁读 `ArcSwap<HashMap<..., FastBuildHasher>>`（多核读 **0 锁、0 缓存行写争用**）；`ZSetTable` 拆分点查分片哈希与排名快照；`ets/duplicate_bag` 在同键行 `>8` 时建立整行哈希索引或频次计数，消除 $O(M)$ 线性 `retain`。
- **I/O、副作用池、RPC 与分布式路由全面去全局单锁**：`cel-io::OperationTable`、`cel-rpc::RpcTable`、`cel-distributed`（`monitors`、`groups`、`ReplayCache`）统一改为 `CachePadded` 分片哈希表（对接无栈续体唤醒替代阻塞 `Condvar`）；`ExportTable`、`peers`、`DiscoveryServer` 与 `rpc_pg` 改用 `ArcSwap` 读快照 + 整数 ID 扁平槽索引取代热路径字符串 `BTreeMap`；`cel-effects-executor` 换用无锁 MPMC 队列。

### 支柱十二：零拷贝网络协议栈与按需单文件归档/OTP 控制面去克隆——根治 #15、#30（I/O 桥）、#36、#37、#45、#48
- **全链路零 `Value` 套接字直通与零拷贝帧解析**：将 `host_call.rs` 的 `DirectReadBytes` 模式扩展至 TCP 写、UDP 收发（直写扁平槽 `{ip_text_id, port, bin_id}`，废除 3 元素 `Value::Record`）、WS 收发、DNS 与 Store，HTTP 桥改用脏栈替代全表长度扫描；`cel-net::read_reactor` 复用线程本地未清零读缓冲并分片 `WireIngress`；`cel-tls` 改用游标环形缓冲/`SharedBytes` 切片消除半包 `.to_vec()`；`cel-protocol` HTTP/1.1 头改用基于输入缓冲偏移的 `SmallVec` 切片视图（消除 `BTreeMap<String, String>`），WS 解掩码按 `u64` 8 字节字宽原地异或；**修复 `http1.cer:chunks` 直接拼接有效 payload 切片返回，砍掉拼回原始流再二次 `decode_chunked` 的双倍开销**。
- **单文件中央目录直解 `zip:extract_file` 与 OTP/RPC 控制模块借用化**：新增宿主 `std::zip::extract_file(archive, name)` 仅解压目标条目；清理 `erpc`、`glock`（$O(W+R)$ 哈希判冲突）、`gen_statem`（直接判等 + 原地队列交换）、`application`、`pg`、`fs`、`port`、`test`、`utTc` 中的整表与循环冗余 `clone`。

---

## 五、六批次实施路线图与含“零慢路径遥测硬计数器”的六道门禁

### 1. 六批次解耦交付计划

| 批次 | 改造范围（对应支柱） | 根治断层编号 | 核心量化验收目标（Xeon 8481C） |
| --- | --- | --- | --- |
| **Batch 1 · 编译器借用消除、JIT 全准入与三档数组底座** | 支柱一、支柱三：`is_inline_array <=64B`、`[val; N]` 批量初始化、`1/2/4B` `PackedScalar`、紧凑 `Option/Enum/Slice`；升级 `clone_elision.rs`（跨分支/循环/复合投影/`BitSet`）、跨 `await` 只读共享句柄、闭包扁平环境指针与 `Narrow` 下标直入 Cranelift JIT、解耦 `heap_cells` | #4, #13(部分), #16, #17, #18, #26, #27, #28, #29 | `Vec<u8>` 内存降 **8×**；带捕获闭包的高阶 `vec:filter/lists:sort` 100% 编译进 Cranelift JIT（提速 **20×–50×**）；只读分支/循环字段读取 **0 克隆** |
| **Batch 2 · 分块 `CowText`、单趟构建器、`TermArena/JsonTape` 与 `BigInt`** | 支柱七、支柱八：指数分块 `CowText`（防 UAF）、单趟 `StringBuilder`（重写 `csv/toml/yaml/xml/template/filename/calendar/logger`）、Rust 直通 `uri_string/base64`、`Pattern {source, cache_id}`；栈顶尾追加 `TermArena` + `term:eq` + `JsonTape` + `value_wire` `BulkBlit`；base-$10^9/2^{64}$ `BigInt/Decimal` | #9, #10, #11, #12, #14, #24, #41, #43, #44, #46 | 2 层嵌套 `Term` 编解码 `<= 220 ns`（提速 **~500×**）；`ets` 复合匹配判等提速 **>200×**；`BigInt` 内存降 **19×**；模板/CSV/日志格式化彻底消除 $O(N^2)$ |
| **Batch 3 · 安全惰性 CoW、左值链、七表回卷与标准库算法** | 支柱二、支柱四、支柱五：`MultiTable` 连续槽池 + 宿主 `Map` 直转、仅父共享态降级 CoW + 独占左值链保 `Owned` + GC `Arc::as_ptr` 去重；全逃逸屏障七表+`heap_bytes` 回卷；16B 位打包 SoA `GbTree`、`vec_swap`、零物化 `sets/maps` 迭代、$O(N)$ `vec:dedup/lists:uniq`、`zip:extract_file` 与 OTP 去克隆 | #1, #2, #3, #5, #13, #42, #47, #48 | $10^5$ 循环七表与 `heap_bytes` 零净增；`Map<u64, RichItem>` 只读查字段 `15–25 ns`；`GbTree<RichItem>` 查 `~90 ns`；`lists:sort/2` 比较 0 克隆 |
| **Batch 4 · 生产级 Actor 统一 `128B` 底座与零 `ActorStore` 暗税** | 支柱九：24B 配对 `VecArena/MapArena` $O(1)$ 挂载 + 脏位跳过卸载扫描、`SlimActorHeap == 128B` 三级冷扩展、旧 `actor Name` 收敛至 C1M `SlimActorHeap`（砍掉每回合 `ActorStore + value_wire`）、大扇出 `links/monitors` 哈希升级、`actor_dedup` 队列淘汰、`hibernate()` 空块收缩、原生宿主缓冲复用 | #19, #20, #21, #23, #34, #40 | 600+ 句柄混合 Actor 心跳挂载+卸载 **$< 15\text{ ns}$**；声明式混合 `actor` 每回合 **0 次 `Value` 转换与 0 次 `value_wire`**；数千 `monitor` 增删 $O(1)$ |
| **Batch 5 · 统一 `FlatEnvelope`、三路锚点 LCP 与五引擎对齐** | 支柱六、支柱十：合并 `UnboxedProcMsg` 与 `flat_msg` 为单块 `FlatEnvelope`（`mark_pinned(Release)`）、`bplus_tree.rs` 三路锚点预判 `lcp_skip`、`shared_fast_ops.rs` 补齐 `proc_stackless` 位串/`BrTable`/表/字典快路径、五引擎 `ShapeLayout` 对齐与无锁 Observer | #6, #7, #8, #22, #25, #30(JIT) | C1M 发 1K 项 `Map` 从 2,001 次分配降至 **1 次连续块分配**；`TableOrdDs` 复杂同前缀键读取 `<= 155 ns`；双 Cranelift 后端快路径 100% 等价 |
| **Batch 6 · 无锁/分片并发底座、零拷贝网络栈与分布式去单锁** | 支柱十一、支柱十二：TLS 自由链表 `BufferPool`（单次按需清零）、`ArcSwap` 无锁读 `persistent_term`、分片 `ZSet/duplicate_bag` 哈希索引、分片 `OperationTable/RpcTable/distributed` + `ArcSwap` 导出路由表、全套接字直通槽位（免 `FiberIoReply::Value`）、零拷贝 HTTP/WS/TLS 帧解析与 `http1:chunks` 单趟直拼 | #15, #30(I/O), #31, #32, #33, #35, #36, #37, #38, #39, #45 | 多核 `persistent_term:get` 线性扩展（0 锁争用）；`http1` 分块收包内存与拷贝减半；高并发 I/O 与分布式 RPC 彻底消除单 `Mutex` 串行瓶颈 |

### 2. 六道生产级自动化不变量与“零慢路径遥测”CI 门禁

1. **【新增核心防漏卡口】门禁 1 · 零慢路径硬计数器门禁（Zero-Fallback Telemetry Gate）**：在 `JitContext` 与运行时测试桩中内置原子性能遥测计数器，精确统计 `decode_entry_value`、`encode_entry_value`、`jit_value_codec_slow`、`value_wire::encode*`、`validate_deferred_value`、`cell_alloc_owned` 及 `jit_bailout_count`（整函数踢出 Cranelift JIT 次数）。**所有标准容器、高阶闭包、协议收发与混合状态 Actor 基准测试在运行期要求上述慢路径计数器严格等于 `0`**——任何未覆盖语法组合或未来新提交一旦偷偷跌回 AST 树/解释器慢路径，CI 当场红灯拦截。
2. **门禁 2 · 内联数组×共享隔离×GC×跨进程全链路差分模糊门禁**：随机生成含 `[f64; 3]`、`Vec<u8>`、不对称 `Enum`、`Map<String, RichItem>`、`Term`、`Json` 的混合 Actor，交错执行“快照克隆 $\rightarrow$ 独占链式写 vs 共享提取 `push` $\rightarrow$ 挂起紧缩 GC $\rightarrow$ `hibernate()` $\rightarrow$ `FlatEnvelope` 投递”，在五套存续执行引擎间逐位断言一致且 `CowText` 扩容零 UAF。
3. **门禁 3 · 混合状态 Actor 空载心跳 $O(1)$ 挂载与 `128B` 静态死线门禁**：编译期静态断言 `size_of::<SlimActorHeap>() == 128`；对常驻 1,000 个子句柄的 C1M 进程与 `>12` 字段混合声明式 `actor` 投递 $10^5$ 条标量心跳，断言单回合与空 Actor 差距 `< 10 ns`。
4. **门禁 4 · $10^5$ 长循环七表水位与 `ctx.heap_bytes` 零净增门禁**：运行 $10^5$ 轮复合只读查询、带捕获闭包过滤、循环 `term:push`、子 JSON 导出与未命中动态键查找，断言七表水位与 `ctx.heap_bytes` 净增量 $\Delta = 0$。
5. **门禁 5 · 大数组 `BulkBlit`、跨前缀 B+ 树与线性复杂度斜率门禁**：验证 `1 MB` `Vec<u8>` 经 `value_wire` 往返零配额误杀且达 `memcpy` 带宽；在 `BPlusTree` 中注入 `UCT\x01`、短键与异前缀边界键断言 100% 路由精确；对 `csv/template/logger/vec:dedup/lists:uniq/http1:chunks` 做规模翻倍（$N \to 4N$）耗时比断言（严格 $< 5\times$，封死 $O(N^2)$ 回退）。
6. **门禁 6 · 多核无锁扩展、休眠回落与无锁观测门禁**：8–32 线程并发压测 `persistent_term:get`、`BufferPool`、`OperationTable` 与 `RpcTable` 吞吐近线性扩展；突发峰值后调用 `process:hibernate()` 物理容量回落基线；并发 `process:info` 与 Observer 采样零锁阻塞。
