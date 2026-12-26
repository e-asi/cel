# Cel 容器、各类数组、生产级混合状态 Actor 与全仓数据组织全景架构审计及重构方案

本文档基于 `next_perf` 分支 `90256b6e` 基线（实测平台：Intel Xeon Platinum 8481C，48 KiB L1d / 64 页 L1 dTLB / 2 MiB L2），从**单容器微基准**进一步穿透至**真实生产级有状态 Actor 全生命周期**（`state` 同时混装定长/窄标量数组、多类容器、嵌套结构体、二进制、动态 `Term` 与 `Json`，并高频收发消息、挂起唤醒、深度休眠、持久化快照、热代码升级、AOT 编译与 Observer 观测），完整归档全仓 **25 项底层数据组织断层**、**十大统一架构支柱（含 6 条 P0 级安全硬不变量）** 与 **五批次演进路线图**。

---

## 一、六维正交场景矩阵（从单容器基准到生产级混合状态 Actor）

真实线上性能由 **6 个正交维度的笛卡尔积**决定；单容器纯 64 位标量同步叶函数基准仅覆盖总状态空间不到 **2%**：

| 正交维度 | 分档与微观物理拐点 | 已达峰值象限 | 核心盲区与生产退化触发点 |
| --- | --- | --- | --- |
| **A. 数据与数组形态** | A1 单槽标量 · A2 小定长数组 `[T; N]` (`<=64B`) 与中大定长数组 `[0; 1024]` · A3 窄数值数组 `Vec<u8..f32>` (`1/2/4B` 步长) · A4 变长字节/文本 (`SmallBytes <=15B`, `CowBinary <=23B`, `CowText`) · A5 多句柄混合 `Struct/Enum` · A6 动态递归 `Term / Json / List` | A1 标量；`CowBinary` 零拷贝切片 | `[f64; 3]` 退化为堆 `JitVec`；`[0; 1024]` 展开为 1,025 次 C 调用；`Vec<u8>` 每元素占 8B 膨胀 8×；`>=5` 槽结构体溢出 `SmallSlots`；嵌套 `Term` 抢全局锁 `OwnedCell`；`Json` 纯文本重扫 |
| **B. 容器与序列家族** | B1 连续序列 (`Vec/[T;N]/Stack/Queue/lists/proplists/Ordsets`) · B2 哈希关联 (`Map/Sets/Pdict`) · B3 树与链表 (`GbTree/list/tree`) · B4 并发表 (`ETS/Table/ZSet/Bag/PTerm/Atomics`) | 标量 CRUD、`Atomic` 数组、`ZSet` Treap | `GbTree` AoS 节点混排大值 `V`；`lists:sublist/split` 未复用共享切片；`lists:uniq` 与 `proplists:get_keys` $O(N^2)$ 查重；`process_dict` 存复杂值需二次编解码 + `BTreeMap` |
| **C. 所有权、别名与左值链** | C1 独占原地写与链式左值 (`state.items[i].tags[j] = x` / `Take-Modify-Put`) · C2 只读字段投影 · C3 只读快照共享 · C4 CoW 分支单点写 · C5 百万次长循环水位 | 顶层 `Vec` 原地写与单层下标 `elide_clone` | `maps:get` / `gb_trees:lookup` 只读全量深克隆；非标量 `Map` 克隆 $O(N \times M)$ 深拷；外层独占链式写若误清零 `fast_cap` 触发深拷；持外层容器时关闭 `loop_arena_rewind` |
| **D. Actor 状态与 `value_wire` 触发层** | D1 C1M `proc_stackless` 挂载/卸载 (`SlimActorHeap <= 128B`，**0 次**调 `value_wire`) · D2 旧语法声明式 `actor Name { state }` (`async_actor.rs` + `ActorStore`) · D3 `hibernate()` 休眠紧缩与 Observer 自省 · D4 `.cer` 隐式 `value_wire` 三大触发点 vs 仅限 Rust 宿主的 `actor_snapshot/checkpoint` | C1M + `std::table` 全程零 `value_wire`；`<=8` 字段纯 `i64/u64/bool` 声明式 Actor | `mount/unmount` 每回合 $O(N_{\text{handles}})$ 扫描；旧 `actor Name` 含 `Map` 或 `len < cap` 的 `Vec` 时每回合 `validate_deferred_value` 失败并调 `encode_digested` 整包序列化写 `ActorStore`；`ets` 复杂项与 `Heap<T>` 慢路径暗调 `value_wire` 且大数值数组撞爆节点配额 |
| **E. 执行后端与消息通道** | E1 同步叶函数 (`lower.rs`) · E2 无栈进程 (`proc_stackless.rs`) · E3 跨 Actor 投递 (`flat_msg` + C1M `UnboxedProcMsg`) · E4 编解码/HTTP 协议桥 · E5 MIR/Bytecode VM 与 LLVM AOT (`celc-llvm`) | E1 同步叶函数与纯标量消息直传 | E2 缺失非原子表/字典内联 IR；`UnboxedProcMsg` 发送 1,000 项 `Map` 触发 2,001 次 `Vec<u64>` 分配；HTTP 桥全表扫长度；三端 `ShapeLayout` 需对齐内联/紧凑数组 |
| **F. 规模与键分布特征** | `<=8` 扁平内联 · `<=16` 字 `Vec` 阈值 · `48 KiB` L1d · `256 KiB` L1 dTLB · `1M` Actor 并发常驻 · 高公共前缀键分布 | 递增整数键与短随机键 | `UCT\x01` 魔数头序列化键、URL 与租户前缀键首 8B 100% 碰撞，击穿 `BPlusTree` `prefixes` 加速数组 |

---

## 二、实测性能断崖与生产态膨胀基线（Xeon Platinum 8481C）

### 1. 混合嵌套 `Struct` 容器实测（$N = 8,192$，`RichItem` 含 7 槽及 5 个子容器句柄）

- **`Vec<RichItem>`**：插入 `146 ns` / 读取 **`12 ns`**（`elide_clone` 生效，对比 Erlang `array` `143 ns` 快 **11.9×**）/ 更新 `277 ns` / 遍历 `3 ns`。
- **`Map<u64, RichItem>`**：插入 `478 ns` / 读取 **`250 ns`**（标量仅 `8.45 ns`，放大 **29.6×**；Erlang `map` 为 `127 ns`）/ 更新 `236 ns` / 遍历 `460 ns`。
- **`GbTree<u64, RichItem>`**：插入 **`2,525 ns`** / 读取 **`795 ns`** / 删除 **`1,937 ns`**（标量读取仅 `88 ns`；Erlang `gb_trees` 为 `606 / 123 / 86 ns`）。
- **`TableOrdDs`（5 层复杂序列化键，$N = 8,192$）**：读取 **`604.93 ns`**（标量 `SEtsOrdDs` 仅 `90.69 ns`，Erlang `utEtsOrdDs` 为 `203.29 ns`）。

### 2. 动态 `Term` 二进制编解码实测（`term_to_binary` / `binary_to_term` vs Erlang BEAM JIT）

| 数据结构复杂度 | 编码字节数 (Cel / Erl) | Cel `term_to_binary` | Erlang `term_to_binary` | Cel `binary_to_term` | Erlang `binary_to_term` | 现行差距 (Enc / Dec) |
| --- | --- | --- | --- | --- | --- | --- |
| 1. 纯标量 `UInt` | 13 B / 6 B | 76 ns | 39 ns | 86 ns | 41 ns | 1.9× / 2.1× |
| 2. 单层 3 元组 `{u64, f64, Binary}` | 43 B / 30 B | 16,906 ns | 83 ns | 62,563 ns | 80 ns | **204× / 782×** |
| 3. 二层嵌套 `Tuple + List` (`make_nested_v`) | 116 B / 86 B | 107,585 ns | 310 ns | 116,566 ns | 267 ns | **347× / 437×** |
| 4. 三层 `Map + 嵌套 Tuple/List` | 284 B / 221 B | 113,793 ns | 524 ns | 118,834 ns | 760 ns | **217× / 156×** |
| 5. 32 项二层嵌套列表 | 3,593 B / 2,727 B | 150,028 ns | 4,507 ns | 234,194 ns | 7,213 ns | **33× / 32×** |

### 3. 生产级数组与混合状态 Actor 静态核算失真度

- **窄字节数组内存膨胀**：`Vec<u8>` / `[u8; 4096]` 每字节占 1 个 `u64`（8B），**膨胀 8×**（10 万 Actor 各持 4 KB `Vec<u8>` 从 `400 MB` 暴涨至 **`3.2 GB`**）；`Vec<f32>` / `Vec<u32>` **膨胀 2×**，`Vec<i16>` **膨胀 4×**。
- **字面量数组编译与指令膨胀**：`[0; 1024]` 生成 **1,025 次 C-ABI 调用**与 1,025 次故障分支跳转。
- **常驻容器 Actor 空载消息税**：持 200 项 `Vec<RichItem>` 的会话 Actor（401 个 `JitVec` + 200 个 `Binary`），哪怕收到一条仅执行 `state.seq += 1` 的心跳消息，每次挂载+卸载仍空跑 **1,002 次句柄头遍历**。
- **C1M 复合消息分配风暴**：`UnboxedProcMsg` 发送 1,000 项非标量 `Map` 单条消息触发 **2,001 次独立 `Vec<u64>` 堆分配**。
- **旧版 `actor Name` 每回合 `ActorStore` + `value_wire` 整包序列化暗税**：C1M（`process:spawn` / `gen_server`）+ `std::table` 运行期调用 `value_wire.rs` 严格为 **0 次**（`actor_snapshot.rs` / `actor_checkpoint.rs` 仅暴露给 Rust 嵌入宿主 API 与单测，`.cer` 标准库与 CLI 完全不调用）；但旧版 `actor Name { state }` 只要 `state` 含 `Map` 或 `len < cap` 的 `Vec`，每回合结束都在 `async_actor.rs:444, 459` 触发全量 `value_wire::encode_digested` 序列化进 `ActorStore`。

---

## 三、全仓二十五项底层数据组织与运行时断层总表

### A 组：容器内存、所有权回卷与标准库序列（#1–#8，#13）
1. **外部容器函数长循环句柄失控**（`lower.rs:10959`、`binary.rs:1068`）：`func_has_outer_containers` 一刀切关闭 `loop_arena_headers`，且未回卷 `vecs`、`maps`、`map_strings` 与 `ctx.heap_bytes`。
2. **非标量 `Map` 丧失惰性 CoW 与 4 槽溢出**（`cranelift_jit.rs:1255`、`map.rs:460, 2470`）：值含子句柄时 `clone` 立即 $O(N \times M)$ 全表深拷；`SmallSlots` `>4` 槽逐项分配 `Box<[u64]>`。
3. **嵌套短 `Vec` 拷贝逐次触发堆分配**（`vec.rs:599`）：`words <= 16` 不走 `VecStorage::Shared` 且无内联缓冲，随外层 `Struct` 读取/克隆时逐次 `malloc`。
4. **`Option<V>` 返回容器缺失只读借用消除**（`lower.rs:14978`）：`elide_clone` 未覆盖 `maps:get`、`gb_trees:lookup`、`stack:peek`、`queue:peek`。
5. **`GbTree` 节点 AoS 键值混排与 `Ordsets` 移位**（`gb_trees.cer:22`、`ordsets.cer:28`）：`Node<K, V>` 内联大值污染缓存并放大旋转克隆；`Ordsets` 大规模插入 $O(N)$ 搬移。
6. **双 Cranelift JIT 后端快路径不对称**（`lower.rs` vs `proc_stackless.rs`）：`proc_stackless.rs` 虽已有 `Atomic*/AtomicArray*` 与 `pdict_fast_ptr` 挂载，仍缺失 `Pdict` 内联探测 IR、非原子 `DirectTableOp/FastTableOp`、大端编解码融合与借用消除。
7. **有序并发表 `BPlusTree` 固定首 8B 前缀失效**（`cel-table/src/bplus_tree.rs:21`）：`key_prefix` 硬编码取 `k[0..8]`，对 `UCT\x01`、URL、多租户键 100% 碰撞退化为跨堆全长 `memcmp`。
8. **`ScheduledActor` `flat_msg.rs` 对混合 `Struct` 回退树编码**（`flat_msg.rs:106-195`）：含 `Binary`、嵌套 `Vec/Map` 或 `>8` 个字符串字段直接返回 `None` 回退 `Value` 树。
13. **`lists` / `proplists` 二次方去重、全克隆切片与非只读 `heap_cells` 门控**（`lists.cer:48, 208, 257`、`proplists.cer:6-94`、`lower.rs:8180, 14405`）：`uniq/get_keys` $O(N^2)$ 查重；`sublist/split` 逐项深拷；`sort` 每趟新建无预留 `Vec`；`lower.rs:14405` 在 `host_heap_ops.is_some()` 时对构造与非只读链表一刀切禁用本地 `heap_cells`。

### B 组：动态词项、JSON、字符串切片与协议编解码（#9–#12，#14–#15）
9. **`Term` 双轨分裂堆与全局锁编解码瀑布**（`term.cer:7`、`host_heap.rs:451`、`heap_codec.rs:435, 945`）：`Term` 占 24B 宽槽且子元素强制包 `Heap<Term>`；`>=2` 层嵌套转 `Value` 树并抢全局 `Mutex` 锁分配 `OwnedCell`。
10. **`iolist` 7 字段胖 `WireToken` 数组展平**（`term.cer:291, 396`）：逐节点展平为含空 `String`/`Binary` 的 7 字段嵌套 `Result` 数组再转 `Vec<Value>`。
11. **`Json` 纯文本包裹无索引重扫**（`celc-mir/src/codecs.rs:92`、`cranelift_jit/codecs.rs:472`）：仅包原始 `String`，每次 `json:get/at` 从头词法扫描并 `to_owned()` 深拷贝子串（$O(K \times N)$～$O(N^2)$）。
12. **`String` 缺失零拷贝子切片致文本解析器分配雪崩**（`text.rs:9`、`csv/toml/yaml/xml.cer`、`string.cer:26`）：`TextSlot` 无 SSO 与子切片视图，`csv/toml/yaml` 逐字节 `string:slice` 堆分配，`string:join` 绕道 `Vec<Binary>` 重验 UTF-8，`binary:split` 逐段深拷。
14. **`re::Pattern` 伪编译句柄与结果集树化**（`re.cer:35`、`codecs/re.rs:65`）：仅存原始字符串，每次匹配查表并 `Regex::clone`，多匹配结果走 `Value::Vector`。
15. **HTTP 协议桥全表长度线性扫描与 `Value` 树转换**（`host_call.rs:5118, 5247-5270`）：每次收发全表扫 `sync_all_vec/binary_lens` 并经 `decode_entry_value` 树化拷贝。

### C 组：各类数组物理失真、生产级混合状态 Actor 与跨周期设施（#16–#25，新增深挖）
16. **小定长数组 `[T; N]` 堆句柄化失真**（`cranelift_jit.rs:808, 1125`）：`[f64; 3]`、`[u64; 8]` 等小定长纯值数组未内联展开进结构体/Actor 状态槽，强行分配堆 `JitVec` 并污染句柄表。
17. **中大定长数组字面量 `[val; N]` $N$ 次 C-ABI 调用爆炸**（`ops.rs:998-1033`、`lower.rs:8307`）：`Op::Array` 展开为 `1` 次 `vec_new` + $N$ 次 `call_vec_push` + $N$ 次故障检查，且未启用只读头部提升。
18. **窄标量与 16/32 位数组 2×–8× 槽宽膨胀与嵌套左值写退化**（`cranelift_jit.rs:798-804`、`vec.rs:33`、`ops.rs:913-965`）：`Vec<u8..f32>` 每元素强占 8B `u64` 槽（`Vec<u8>` 膨胀 8×，丧失紧凑字节布局与 SIMD/FFI 兼容性）；嵌套数组链式写 `state.items[i].tags[j] = x` 缺乏独占左值投影保护。
19. **C1M `proc_stackless` 每回合唤醒/挂起 $O(N_{\text{handles}})$ 固定扫描税**（`proc_stackless.rs:448-460, 508-513`）：每次 `mount_into_ctx` 遍历全部 `vecs/maps` 重建头部表，每次 `unmount_from_ctx` 全表扫描 `sync_all_vec/binary_lens`，令常驻大容器 Actor 处理空载心跳也付出千次指针遍历。
20. **`SlimActorHeap == 128 B` 零余量碰撞与 `SlimColdArenas` 阶跃膨胀**（`proc_stackless.rs:225-294`）：`SlimActorHeap` 已占满 128B；状态帧 `>20` 字或用 1 个 `Map<String,_>` 即触发 `promote_cold_full()` 整块分配含空 `HashMap<usize, Value>` 的 `360+ B` 冷结构。
21. **旧版声明式 `actor Name { state }` 双引擎割裂与四重悬崖（含每回合 `ActorStore` 序列化暗税）**（`async_actor.rs:109-111, 444, 459, 1212, 1280`、`value_wire.rs:197, 205`、`cranelift_jit.rs:2752`）：① 混入任意非 `i64/u64/bool` 字段（含 `f64`、`atom`、`String`、`Vec`、`Map`）即跌入 `HotState { values: Vec<Value> }`；② 每条消息全量递归导入导出 `Value` 树（$O(N_{\text{state}})$）；③ **最隐蔽的每回合 `value_wire` 序列化暗税**：哪怕完全不做快照，每次更新 `HotState` 后第 `444` 行都会调 `value_wire::validate_deferred_value` 遍历整个容器，而 `value_wire.rs:197, 205` 在 `deferred` 模式下对**所有 `Map` 及任意 `len < cap`（含预留容量）的 `Vec`** 直接返回需急切归一化失败，迫使第 `459` 行 `commit_async_state_only` 当场调 `value_wire::encode_digested` 将整个 `state` 序列化成 `Vec<u8>` 写进 `ActorStore`；④ `state_len > 8` 直接禁用原地更新与 `flat_batch` 批处理。
22. **C1M 跨进程消息 `UnboxedProcMsg` 逐项堆分配风暴**（`proc_stackless.rs:1906-1925`）：`pack_composite_slots` 发送非标量 `Map` 时逐键值 `.to_vec()` 产生 $2N+1$ 次独立堆分配，含 `Term/Json` 仍回退 `Value` 树。
23. **`process_dict` 复杂状态双重编解码税与 `hibernate()` 块收缩盲区**（`process_dict.cer:13`、`process_dict.rs`）：通用层仅收 `Binary` 且底层为 `BTreeMap<Vec<u8>, Vec<u8>>`；引入分块池与扁平槽池后若 `hibernate()` 不释放尾部空块并 `shrink_to_fit`，休眠内存无法回落。
24. **`value_wire.rs` 两层触发边界（`.cer` 三大隐式触发点 vs Rust 宿主快照 API）与大数组节点配额误杀**（`value_wire.rs:188-205, 237-240`）：
    - **第一层（`actor_snapshot.rs` / `actor_checkpoint.rs`）**：目前仅为 `cel-nested-vm` / `cel-release` 暴露给外部 Rust 嵌入宿主的 `pub` 接口及单元测试，`.cer` 标准库、`cel` CLI 与 C1M（`process:spawn` / `gen_server` + `std::table`）**0 次调用**。
    - **第二层（运行 `.cer` 代码时的 3 个真实隐式触发点）**：① 旧语法 `actor Name { state }` 持 `Map/Vec/String` 时每回合尾的 `validate_deferred_value` + `ActorStore` 整包 `encode_digested`（`async_actor.rs:444, 459`）及非扁平消息回退（`scheduled_actor.rs:4065, 6503`）；② `ets` 表存取未命中标量快路径的动态词项/复合元组（`concurrent/ets_bridge.rs:327, 348, 550`）；③ `Heap<T>` 递归类型在解释器/VM/AOT、`format` 打印或因函数含宿主调用被 `lower.rs:14405` 禁用本地 `heap_cells` 时的编解码回退（`heap_codec.rs:985`、`cel-value-runtime/src/heap_fast.rs:402`、`format_values.rs:135`）。一旦这三处遇到大数值数组（如 `1 MB` `Vec<u8>`），`write_sequence` 逐元素递归并计入 `max_wire_nodes()`，直接跑 104 万次递归并因节点配额耗尽报错。
25. **三端 `ShapeLayout` 对齐与 Observer 无锁自省边界**（`celc-llvm`、`cel-release`、`observer`）：内联/紧凑数组布局必须跨 Cranelift JIT、VM 与 LLVM AOT 严格一致；Observer / `process:info` 观测复杂 Actor 严禁加锁遍历或克隆 `Value` 树。

---

## 四、具体代码级修改方案与六条 P0 级安全硬不变量（十大统一架构支柱）

所有改造均保持对外 `.cer` 语法、标准库签名与公开字段 **100% 兼容**，并严格执行以下物理布局与内存安全不变量：

### 支柱一：三档数组物理布局统一（内联定长槽、批量模板分配、`PackedScalar` 紧凑步长）——根治 #16、#17、#18

- **小定长数组 `[T; N]` 内联扁平化（`sum_layout.rs`、`cranelift_jit.rs:808`、`ops.rs`）**：
  - 定义跨全编译器唯一的权威判定函数 **`is_inline_array(elem: &ValueShape, len: usize) -> bool`**：当 `len * elem_physical_bytes <= 64`（最多 8 个 64 位槽）且元素为扁平或固定槽宽类型时，`[T; N]` 直接在父 `Struct`、栈帧与 Actor 状态槽中展开为连续扁平槽位（0 `JitVec` 堆分配、0 `vecs` 句柄占用）；常量下标编译为固定偏移寄存器/栈读写，动态下标编译为带边界检查的栈帧基址寻址。
  - **【P0 安全不变量 1 · 全链路内联数组根扫描与 ABI 一致性】**：`ShapeLayout`、`ClonePlan`、`proc_stackless.rs:761` 挂起紧缩器 `mark_and_remap_slots`、跨 Actor 消息打包解包（`FlatEnvelope`）、宿主导入导出（`encode/decode_entry_value`）、MIR/Bytecode VM 与 LLVM AOT（`celc-llvm`）**必须全部调用同一 `is_inline_array(elem, len)`**。当返回 `true` 时，`mark_and_remap_slots` 按 $N$ 个连续 `elem` 槽原地递归扫描内部子句柄，严禁把 `slots[0]` 误作 `ctx.vecs` 下标重映射覆写用户数值！
- **中大定长数组 `[val; N]` 单次批量初始化与只读头提升（`ops.rs:998`、`lower.rs:8307`）**：
  - 废除 $N$ 次 `call_vec_push` 循环展开：同值填充 `[v; N]` 发射单次 `jit_array_splat(ctx, count, elem_info, val_ptr)`（定容分配 + `memset` / 字块广播）；异构大字面量超过 8 项时由只读数据段或栈模板单次 `memcpy` 构建，并在 `lower.rs:8307` 放开堆置定长数组的只读头部提升。
- **窄标量与 32/16 位紧凑步长数组 `PackedScalar`（`vec.rs`、`ops.rs`）**：
  - 当元素 $T \in \{\text{u8}, \text{i8}, \text{bool}, \text{u16}, \text{i16}, \text{u32}, \text{i32}, \text{f32}\}$ 时，`JitVec` 采用紧凑字节缓冲（`stride = 1 / 2 / 4 B`，底层 `ArenaVec<u8>` 8 字节对齐），Cranelift IR 直接按字节偏移 `idx * stride` 发射 `uload8/16/32`、`sload8/16/32`、`istore8/16/32` 及 32 位浮点加载存储指令，将 `Vec<u8>` 内存立降 **8×**、`Vec<f32/u32>` 立降 **2×**。

### 支柱二：扁平多槽哈希池、独占左值投影链与安全惰性 CoW——根治 #2、#3、#18

- **`MultiTable` 连续槽池与短 `Vec` 共享**：`MultiTable` 改为连续 `slots: ArenaVec<u64>`（每项 `key_slots + val_slots` 字）+ 存活位图 + `HashTable<u32>` 索引，消除 $>4$ 槽 `Box<[u64]>`；高频写分裂大表升级 32 叉 `PersistentMultiTable`（$O(\log_{32} N)$）。
- **【P0 正确性不变量 2 · 共享提取降级、独占左值保 `Owned` 与紧缩 GC 去重】**：
  1. **严格限定 `Demote-on-Extract` 前置条件（防误伤同 Actor 独占链式写）**：**仅当外层父容器本身处于共享态（`Arc::strong_count > 1` 或 `VecStorage::Shared`）时**，按值提取出的非只读元素（或 `ensure_writable` 分裂出的兄弟槽位）才递归将其子容器句柄降级为只读共享态（置 `fast_cap = 0`、`writable_cap = 0`）；当外层父容器独占（`strong_count == 1`）时，无论是嵌套左值链 `state.items[i].tags[j] = x`、`grid[x][y] = v`（通过 Unique In-Place Lens 原地投影），还是 `maps:take` / 尾弹出后的“取-改-写回（Take-Modify-Put）”，子容器全程保留 `Owned`（`fast_cap > 0`）零拷贝原地更新！
  2. **挂起紧缩 GC 按 `Arc::as_ptr` 去重保共享（修复 `proc_stackless.rs:778-850`）**：`compact_ctx_from_frame_roots` 按底层 `Arc::as_ptr` 建立去重映射表，同一共享底层缓冲仅重映射一次子句柄，所有引用槽在紧缩后继续共享同一 `Arc` 且维持 `Shared`（严禁无条件 `Arc::make_mut` 拆散共享或将共享子 `Vec` 误写回 `Owned`）。

### 支柱三：全通道逃逸屏障与七表 + `heap_bytes` 配额循环回卷——根治 #1

- 正向追踪循环体内新分配句柄，完整纳入五类逃逸屏障：① 循环头 `phi`；② 外层存活 `Vec/Map` 写；③ `process_dict`、`persistent_term`、`ets/table/bag/zset/cache` 写；④ Actor `send`；⑤ 可变闭包环境捕获。
- 无逃逸时在循环回边统一回卷 **`binaries`、`texts`、`vecs`、`maps`、`term_nodes`、`jsons`、`map_strings`** 七类水位（失效对应 `string_key_cache`），**并精确扣减 `ctx.heap_bytes` 配额账本**；动态 `Map<String, V>` 只读查找直接借用 `&str` 哈希比对，零驻留。

### 支柱四：跨 `Option` 通用只读借用投影与按形状解耦本地 `heap_cells`——根治 #4、#13

- 向后活跃性 Pass `ReadOnlyProjection` 覆盖 `maps:get`、`gb_trees:lookup`、`stack:peek`、`queue:peek`、`proplists` 扫描与 `Some(x)` 解构，非逃逸只读字段读取直接借用底层连续槽位跳过 `ClonePlan`。
- 按每个 `Heap<T>` 具体 `ValueShape` 是否跨越宿主 ABI 解耦 `lower.rs:14405`，与 `lower.rs:8180` 的只读 `hoisted_host_heap_view` 形成构造+解箱+只读遍历完整本地内联闭环。

### 支柱五：位打包真 16B SoA 有序树与零拷贝序列算法——根治 #5、#13

- 因 `cranelift_jit.rs:800` 窄整数在通用元组中占 8B 槽，`gb_trees.cer` 拓扑数组采用**双 64 位字位打包 `topo: Vec<{u64, u64}>`**（字 0 打包 `(left << 32) bor right`，字 1 打包 `((height as u64) << 32) bor val_idx`，哨兵 `0xFFFF_FFFF`）+ `keys: Vec<K>` + 独立 `vals: Vec<V>`，实现严格物理 **16 B/节点**（单条 64B 缓存行装 4 个节点，AVL 旋转 0 次触碰 `V`，并保留 `Node<K, V>` 兼容导出声明）。
- `ordsets` 大规模分块化；`lists:sublist/nthtail/split` 复用 $O(1)$ `VecStorage::Shared` 切片；`lists:sort` 双缓冲乒乓归并；`lists:uniq` 与 `proplists:get_keys` 哈希 $O(N)$ 去重。

### 支柱六：B+ 树三路锚点预判 `lcp_skip` 与边界重算——根治 #7

- **【P0 正确性不变量 3 · 查询键 vs 节点锚点前缀三路预判】**：节点维护首尾键最长公共前缀 `P = keys[0][..lcp_len]`。外部查询键 `q` 进入节点时**必须先执行 `cmp = q[..min(q.len(), lcp_len)].cmp(P)`**：`< P` 直走下标 `0`（最左），`> P` 直走下标 `len`（最右），**仅 `cmp == Equal` 时**才提取 `key_slice_u64_be(q, lcp_len)` 在寄存器内二分 `prefixes: [u64; CAP]`；触及槽位 `0` 或 `len - 1` 的增删分裂合并只要 `new_lcp != old_lcp` 立即原地刷新该节点全部 16/32 个前缀。同时补齐 `contains_key` 零拷贝布尔探针。

### 支柱七：带尾追加的 `TermArena` 与多后端子跨度切片 `JsonTape`——根治 #9、#10、#11

- **`TermArena` 栈顶原地尾追加**：`term_nodes: ArenaVec<u64>` 内标量编码为 59 位立即数，容器头携带预留容量 `[header(kind, len, cap), ...]`，位于栈顶独占时支持 **$O(1)$ 原地尾追加（tip-extension）**消除循环增量 `term:push/put` 的 $O(N^2)$ 拷贝，非栈顶几何扩容并接入挂起紧缩 GC。`term_to_binary`、`binary_to_term`（`Bin` 字段 `CowBinary::slice_view` 零拷贝）与 `iolist` 直接在 `term_nodes` 上非递归单趟流式读写；辅以静态 `Struct` 编译期 `WirePlan`。
- **`JsonTape` 扁平索引与防钉住紧缩**：64 位 Tape 索引 + `(doc_id: u32, node_idx: u32)` 句柄；在返回宿主/CLI/Shell/解释器边界当 `node_idx != 0` 时严格按子节点字节跨度 `raw[span_start..span_end]` 导出子 JSON，且挂起 GC 对 `>4 KiB` 大母串仅剩 `<1/8` 存活子串时自动切出独立小 `JsonDoc`。

### 支柱八：指数分块池 `CowText`、字节游标解析器与双字段 `re::Pattern`——根治 #12、#14

- **【P0 安全不变量 4 · 指数分块固定地址防裸指针 UAF】**：引入 23B 内联 `CowText::Inline` 时，`TextArena` 必须同步升级为与 `BinaryPool`（`binary.rs:385`）同构的**永不重分配指数分块池 `chunks: Vec<Vec<CowText>>`**（`4 -> 16 -> 64 -> 256 -> 1024 -> +1024...`），`as_string()` 全量迁移为 `as_str()`，确保 `borrowed_texts`、`text_fast_ptr` 与寄存器裸指针在后续扩容下永不悬垂。
- 新增 `string:byte_at(s, idx): u8` 重写 `csv/toml/yaml/xml` 消除逐字节堆分配；`string:join` 两趟直写；`binary:split` 产出 `CowBinary::slice_view`；正则采用兼容公开字段的 `struct Pattern { source: String, cache_id: u64 }`（含代次校验与淘汰透明重编译）。

### 支柱九：C1M 与声明式 Actor 统一状态底座（$O(1)$ 挂载、`<=128B` 账本、`ScheduledActor` 去 `Value` 化）——根治 #19、#20、#21、#23

- **配对双数组竞技场实现 $O(1)$ `mount/unmount`（消除每回合千次句柄扫描）**：
  - 将 `SlimActorHeap` 中的 `vecs: Vec<JitVec>`（24B）与 `maps: Vec<JitMap>`（24B）分别替换为同为 **24B** 的配对单块竞技场 **`VecArena { hdrs_ptr: *mut JitVecHeader, items_ptr: *mut JitVec, len: u32, cap: u32 }`** 与 **`MapArena { hdrs_ptr: *mut ScalarMapHeader, items_ptr: *mut JitMap, len: u32, cap: u32 }`**（单次分配同时容纳连续头部数组与元数据数组）！
  - 唤醒 `mount_into_ctx` 变为**纯 $O(1)$ 24B 结构体交换 + 1 条 `ctx.vec_headers_ptr = ctx.vecs.hdrs_ptr` 赋值（0 循环、0 跨堆重建）**；挂起 `unmount_from_ctx` 通过 `ctx.inline_vec_dirty` / `ctx.inline_bin_dirty` 标志（或小脏栈）在未发生内联尾追加的回合 **$O(1)$ 直接跳过长度同步**！
- **【P0 内存死线不变量 5 · `SlimActorHeap == 128 B` 精确字节账本与三级分层冷扩展】**：
  - **Tier 0（`SlimActorHeap` 本体，严格 `128 B`，零字节突破）**：`frame_tail: [u64; 2]` (`16 B`) + 分块 `TextArena` (`24 B Vec + 4 B len + 4 B pad/flags = 32 B`) + `VecArena` (`24 B`) + `MapArena` (`24 B`) + `heap_bytes: usize` (`8 B`) + `gc_threshold: u32 + 状态/脏位标志` (`8 B`) + `cold: Option<Box<SlimColdPayload>>` (`8 B`) + `rare_aux_ptr: *mut ()` (`8 B`) = **`128 B`**。
  - **Tier 1a（轻量单点冷载荷，`16–32 B`）**：`SlimColdPayload::SingleBin0(CowBinary)` (`32 B`) 与新增的 `SlimColdPayload::FrameOnly(Box<[u64]>)` (`16 B`，状态帧 `>20` 字但无冷容器的 Actor 仅付 `16 B` 头，不再误触 `360+ B` 全冷结构！）。
  - **Tier 1b（常规混合数据冷扩展 `SlimDataArenas`，`<= 96 B`）**：承载紧凑 `BinaryArena` (`32 B`)、`frame_overflow: Box<[u64]>` (`16 B`)，以及按需 `Option<Box<...>>` 指针（`TermArena` `8 B`、`JsonArena` `8 B`、`MapStrings` `8 B`、`HostBridgeCold` `8 B` = 总计 **`80 B`**）。
  - **Tier 2（罕见宿主桥冷层 `HostBridgeCold`）**：将 `host_vm_cells: HashMap<usize, Value>`、`host_cells`、`pinned_binary_buffers`、`runtime_clone_plans` 彻底剥离出普通混合状态 Actor。
- **旧版声明式 `actor Name`（`ScheduledActor` / `async_actor.rs`）统一收敛至 C1M `SlimActorHeap` 底座（一举砍掉每回合 `ActorStore` + `value_wire` 暗税）**：
  - 废除 `HotState { values: Vec<Value> }` 每回合全量 `decode/encode` 往返、`async_actor.rs:444, 459` 每回合 `validate_deferred_value` 失败触发的 `ActorStore::commit_async_state_only`（`value_wire::encode_digested` 整包序列化）以及 `state_len <= 8` 硬截断：声明式 `actor Name` 的 `state` 直接收敛至与 C1M 同构的持久化 **`SlimActorHeap` + 任意长度扁平槽 `state_slots: Box<[u64]>`**，使带 `Map`/`Vec`/`String`/定长与窄数组的声明式 Actor 与 C1M + `std::table` 一样达成**运行期每回合 0 次 `Value` 树转换、0 次 `value_wire` 校验与序列化**，仅在外部 Rust 宿主显式请求 `actor_snapshot/checkpoint` 或热迁移时按需导出。
- **竞技场直挂 `process_dict` 与 `hibernate()` 深度收缩契约**：`process_dict.rs` 通用层由 `BTreeMap` 换为 `FastBuildHasher` 紧凑哈希表并支持挂载进程本地竞技场词项槽；调用 `process:hibernate()` 时，除紧缩重映射存活根外，**强制释放分块池尾部空块并对全部存活 `ArenaVec/VecArena/MapArena/TermArena` 执行 `shrink_to_fit`**，确保休眠后物理内存回落基线。

### 支柱十：统一跨进程信封 `FlatEnvelope`、双 JIT 共享内核、`value_wire` 块直写与三端自省对齐——根治 #6、#8、#15、#22、#24、#25

- **【P0 线程安全不变量 6 · 统一 `FlatEnvelope` 替代 `UnboxedProcMsg` + `flat_msg.rs`】**：
  - 合并 C1M `UnboxedProcMsg`（消除 `proc_stackless.rs:1911-1925` 发送 1,000 项 `Map` 时的 2,001 次 `Vec<u64>` 分配）与 `ScheduledActor` `flat_msg.rs` 为单一连续信封 `FlatEnvelope`：所有复合键值打包进**单块连续 `Box<[u64]>` 槽带**；`CowBinary::Shared` 跨线程前必须在发送端调 `mark_pinned()`（`Ordering::Release`）并清零 `binary_caps`；仅纯标量自包含 `Vec/Map` 直传 `Arc`，含局部句柄的复合结构/动态词项一律经信封扁平附件重定位表在接收端 $O(1)$ 批量绑定。
- **双 JIT 共享快路径模块 + HTTP 脏追踪**：抽取 `Pdict*` 内联桶探测、非原子表快路径、大端打包融合与借用消除至 `shared_fast_ops.rs` 同时供给 `lower.rs` 与 `proc_stackless.rs`；HTTP 协议桥复用 `dirty_vecs/dirty_bins` 替代全表扫描并直读槽位。
- **收敛 `.cer` 隐式 `value_wire` 触发面 + `value_wire.rs` 原生数值数组 `BulkBlit` 块直写**：
  - **砍掉热路径隐式调用**：通过支柱九将 `actor Name` 收敛至 C1M 底座（砍掉 `async_actor.rs:444, 459` 每回合 `value_wire` 暗税）、通过支柱四按形状解耦 `lower.rs:14405` 本地 `heap_cells`（砍掉 JIT 函数含宿主调用时的 `Heap<T>` `value_wire` 回退）、并为 `ets_bridge.rs` 扩展竞技场 `TermArena` 直通编码，将 `.cer` 常规运行期的 `value_wire` 调用压降至零。
  - **兜底边界 `BulkBlit` 快路径**：对仍需经过 `value_wire` 的真实边界（`ets` 复合大负载、解释器/VM/AOT `heap_fast.rs:402`、`format_values.rs:135` 打印及外部 Rust 宿主 `actor_snapshot/checkpoint` API），在 `celc-mir/src/value_wire.rs` 中对原生固定位宽标量（`u8..u64`、`i8..i64`、`f32`、`f64`、`bool`）的 `[T; N]` 与 `Vec<T>` 增加小端连续字节块 `BulkBlit`，按 **1 个容器节点 + 字节总长配额**计费（消除 `1 MB` `Vec<u8>` 104 万次递归与 `max_wire_nodes()` 误杀），且跨宿主快照边界保持 `ValueShape` 逻辑语义隔离。
- **三端 `ShapeLayout` 一致性与 Observer 无锁账本**：Cranelift JIT、MIR/Bytecode VM 与 LLVM AOT 共享同一套内联定长数组与 `PackedScalar` 布局描述符；Observer 与 `process:info(pid)` 直接原子读取实时 `heap_bytes` 账本，零锁、零 `Value` 克隆。

---

## 五、五批次推进计划与五道生产级验证门禁

### 1. 五批次独立交付与量化验收目标

| 批次 | 改造范围 | 根治断层编号 | 核心量化验收目标（Xeon 8481C） |
| --- | --- | --- | --- |
| **Batch 1 · 三档数组布局与分块文本底座** | `is_inline_array`（`<=64B` 内联槽 + 全链路根扫描对齐）、`[val; N]` 单次批量初始化、`PackedScalar`（`1/2/4B` 紧凑步长 `Vec`）、指数分块池 `CowText`、`byte_at` 解析器、双字段 `re::Pattern` | #12, #14, #16, #17, #18 | `Vec<u8>` 内存降 **8×**（10 万 Actor × 4KB 从 `3.2 GB` 降至 `400 MB`）；`[f64; 3]` 零堆句柄；`[0; 1024]` 降至 1 次调用；`TextArena` 扩容零 UAF |
| **Batch 2 · 动态词项、`JsonTape` 与 `value_wire` 块直写** | 带栈顶尾追加与 GC 的 `TermArena`、直通 `UCT/iolist`、多后端子跨度导出与防钉住紧缩 `JsonTape`、`value_wire.rs` 数值数组 `BulkBlit` | #9, #10, #11, #24 | 2 层嵌套 `Term` 编解码从 `107.6k / 116.6k ns` 降至 `<= 220 ns`；`ets`/`Heap<T>`/宿主快照传 `1 MB` `Vec<u8>` 从配额失败变为微秒级 `memcpy` |
| **Batch 3 · 安全惰性 CoW、左值链与七表回卷** | `MultiTable` 连续槽池、仅共享态降级的惰性 CoW + 独占左值链保 `Owned`、紧缩 GC 按 `Arc::as_ptr` 去重、全通道逃逸七表+`heap_bytes` 回卷、`ReadOnlyProjection`、`heap_cells` 解耦 | #1, #2, #3, #4 | $10^5$ 循环七表与 `heap_bytes` 零净增；`Map<u64, RichItem>` 只读查字段 `15–25 ns`；独占 `state.items[i].tags.push` 零深拷、共享快照零穿透 |
| **Batch 4 · 生产级 Actor 统一状态底座** | `24B` `VecArena/MapArena` $O(1)$ 挂载 + 脏标志跳过卸载扫描、`SlimActorHeap == 128B` 三级冷扩展、声明式 `ScheduledActor` 接入 `SlimActorHeap`（解除 `<=8` 字段与标量限制）、哈希+直挂 `process_dict`、`hibernate()` 块释放收缩、Observer 无锁账本 | #19, #20, #21, #23, #25 | 常驻 600 句柄的混合状态 Actor 处理轻量消息挂载+卸载从千次遍历降至 **$O(1)$（`< 15 ns`）**；声明式混合 `actor` 跨回合 **0 次 `Value` 转换与 0 次 `ActorStore/value_wire` 序列化**；`SlimActorHeap` 严守 `128 B` |
| **Batch 5 · 统一信封、三路锚点 LCP 与双后端对齐** | 统一 `FlatEnvelope`（合并 `UnboxedProcMsg` 与 `flat_msg`，`mark_pinned` + 单块连续键值带）、`bplus_tree.rs` 三路锚点预判 `lcp_skip`、`shared_fast_ops.rs` 双 JIT 快路径对齐、HTTP 脏栈与三端 AOT 对齐 | #5, #6, #7, #8, #13, #15, #22 | C1M 发送 1K 项 `Map` 从 2,001 次分配降至 **1 次连续块分配**；`GbTree<RichItem>` 查 `~90 ns`（`{u64,u64}` 真 16B SoA）；`TableOrdDs` 读 `<= 155 ns` |

### 2. 五道自动化不变量与对抗验证门禁

1. **内联数组×共享隔离×GC×热更全链路模糊门禁**：随机生成含 `[f64; 3]`、`[u8; 64]`、`Vec<u8>`、`Map<String, RichItem>`、`Term`、`Json` 的混合 Actor `state`，交错执行“快照克隆 $\rightarrow$ 独占左值链原地写 vs 共享提取子容器 `push` $\rightarrow$ 挂起紧缩 GC $\rightarrow$ `hibernate()` 收缩 $\rightarrow$ `code_change` 热升级 $\rightarrow$ 跨 Actor `pid ! msg`”，在 Cranelift 双后端、MIR/Bytecode VM 与 LLVM AOT 间做逐位一致性断言。
2. **混合状态 Actor 空载心跳 $O(1)$ 挂载门禁**：构造 `state` 常驻 1,000 个子容器句柄的 C1M 进程与声明式 `ScheduledActor`（`>12` 个混合字段），连续投递 $10^5$ 条仅修改标量计数器的消息，断言单条消息延迟与空容器 Actor 差距 `< 10 ns`，且 `decode_entry_value`、`validate_deferred_value` 与 `value_wire::encode*` 调用次数严格为 `0`。
3. **$10^5$ 长循环七表水位与 `ctx.heap_bytes` 零增长门禁**：运行 $10^5$ 轮复合只读查询、循环 `term:push/put`、大 JSON 局部子串读取与未命中动态键查找，断言七表长度与 `ctx.heap_bytes` 净增量 $\Delta = 0$，且 `SlimActorHeap` 编译期尺寸严格 $\le 128\text{ B}$。
4. **大数值数组快照/热更与跨前缀 B+ 树对抗门禁**：验证 `1 MB` `Vec<u8>` / `Vec<f64>` 通过 `value_wire` 快照往返零配额误杀且耗时处于 `memcpy` 量级；在 `BPlusTree` 中混合注入 `UCT\x01` 同前缀键、短于 `lcp_len` 的短键及跨租户异前缀边界键，断言 100% 路由精确。
5. **休眠物理水位与无锁观测门禁**：验证经历峰值突发分配的混合状态 Actor 调用 `process:hibernate()` 后空分块被释放、容量收缩回基线；并发高频调用 `process:info(pid)` 与 Observer 采样时零锁阻塞、零 `Value` 树克隆。
