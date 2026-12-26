# Cel 容器、动态词项与全仓数据组织全景架构审计及重构方案

本文档基于 `next_perf` 分支（实测平台：Intel Xeon Platinum 8481C，48 KiB L1d / 64 页 L1 dTLB / 2 MiB L2）的 21 容器基准、5 层异构动态 `Term` 基准与 7 槽混合结构体 `RichItem` 基准，从第一性原理出发对 `cranelift_jit`、`celc-mir/src/codecs`、`cel-table` 与 `stdlib/std` 进行全仓数据组织审计，并给出保持上层 `.cer` 语法与函数签名 100% 兼容的底层重构方案。

---

## 一、五维正交场景矩阵（为何不能靠点状测试打补丁）

运行时数据访问性能由 **5 个正交维度的笛卡尔积**决定；纯 64 位标量同步叶函数基准仅覆盖总状态空间不到 **3%**：

| 正交维度 | 分档与微观内存拐点 | 已达峰值象限 | 核心盲区与退化触发点 |
| --- | --- | --- | --- |
| **A. 数据形态与槽拓扑** | A1 单槽标量 (1 slot) · A2 宽标量聚合 (2–8 slots) · A3 变长字节/文本 (`SmallBytes <=15B`, `CowBinary <=23B`, `TextSlot`) · A4 多句柄混合 `Struct/Enum` · A5 动态递归 `Term / Json / List` | A1 全覆盖；`CowBinary` 零拷贝切片 | `>=5` 槽结构体溢出 `SmallSlots([u64; 4])` 逐项 `Box<[u64]>`；`TextSlot` 无 SSO 与子切片视图；嵌套 `Term` 坠入全局锁 `OwnedCell`；`Json` 退化为纯文本重扫 |
| **B. 容器与序列家族** | B1 连续序列 (`Vec/Stack/Queue/lists/proplists/Ordsets`) · B2 哈希关联 (`Map/Sets/Pdict`) · B3 树与链表 (`GbTree/list/tree`) · B4 并发表 (`ETS/Table/ZSet/Bag/PTerm/Atomics`) | 标量增删改查、`Atomic` 数组、`ZSet` Treap | `GbTree` AoS 节点混排大值 `V`；`lists:sublist/split` 未复用 CoW 切片；`lists:uniq` 与 `proplists:get_keys` $O(N^2)$ 查重；`lists:sort` 每趟新建无预留 `Vec` |
| **C. 所有权、别名与生命周期** | C1 唯一拥有原地写 (`strong_count == 1`) · C2 只读字段/存在性投影 · C3 只读快照共享 · C4 CoW 分支单点写 · C5 百万次长驻循环句柄水位 | `Vec` 原地写与下标 `elide_clone` | `maps:get` / `gb_trees:lookup` / `stack:peek` / `proplists` 只读查询被迫全量深克隆；非标量 `Map` 克隆退化为 $O(N \times M)$ 全表深拷；持外部容器时关闭 `loop_arena_rewind` |
| **D. 执行引擎与跨界通道** | D1 同步叶函数 (`lower.rs`) · D2 可挂起进程 (`proc_stackless.rs`) · D3 编解码与协议 (`term_to_binary / iolist / json / http`) · D4 本地 Actor 消息 (`flat_msg.rs`) | D1 同步叶函数与标量消息直传 | D2 缺失内联表/字典快路径；D3 复杂 `Term`、7 字段 `WireToken` `iolist` 与 HTTP 协议结构反复物化 `celc_mir::Value` 树；D4 混合 `Struct` 消息回退慢路径 |
| **E. 规模与键分布特征** | `<=8` 扁平内联 · `<=16` 字 `Vec` CoW 阈值 · `48 KiB` L1d · `256 KiB` L1 dTLB · `>2 MiB` L3 · 高公共前缀键分布 | 递增整数键与均匀短随机键 | `UCT\x01` 魔数头序列化键、URL、路径与多租户前缀键首 8B 100% 碰撞，击穿 `BPlusTree` `prefixes` 加速数组 |

---

## 二、实测性能断崖基线（Xeon Platinum 8481C）

### 1. 混合嵌套 `Struct` 容器实测（$N = 8,192$，`RichItem` 含 7 槽及 5 个子容器句柄）

- **`Vec<RichItem>`**：插入 `146 ns` / 读取 **`12 ns`**（`elide_clone` 生效，对比 Erlang `array` `143 ns` 快 **11.9×**）/ 更新 `277 ns` / 遍历 `3 ns`。
- **`Map<u64, RichItem>`**：插入 `478 ns` / 读取 **`250 ns`**（标量仅 `8.45 ns`，放大 **29.6×**；Erlang `map` 为 `127 ns`）/ 更新 `236 ns` / 遍历 `460 ns`。
- **`Map<String, RichItem>`**：插入 `635 ns` / 读取 **`331 ns`**（Erlang `map` 为 `174 ns`）。
- **`GbTree<u64, RichItem>`**：插入 **`2,525 ns`** / 读取 **`795 ns`** / 删除 **`1,937 ns`**（标量读取仅 `88 ns`；Erlang `gb_trees` 为 `606 / 123 / 86 ns`）。
- **`TableOrdDs`（5 层复杂序列化键，$N = 8,192$）**：读取 **`604.93 ns`**（标量 `SEtsOrdDs` 仅 `90.69 ns`，`TableSetDs` 为 `184.85 ns`，Erlang `utEtsOrdDs` 为 `203.29 ns`）。

### 2. 动态 `Term` 二进制编解码实测（`term_to_binary` / `binary_to_term` vs Erlang BEAM JIT）

| 数据结构复杂度 | 编码字节数 (Cel / Erl) | Cel `term_to_binary` | Erlang `term_to_binary` | Cel `binary_to_term` | Erlang `binary_to_term` | 现行差距 (Enc / Dec) |
| --- | --- | --- | --- | --- | --- | --- |
| 1. 纯标量 `UInt` | 13 B / 6 B | 76 ns | 39 ns | 86 ns | 41 ns | 1.9× / 2.1× |
| 2. 单层 3 元组 `{u64, f64, Binary}` | 43 B / 30 B | 16,906 ns | 83 ns | 62,563 ns | 80 ns | **204× / 782×** |
| 3. 二层嵌套 `Tuple + List` (`make_nested_v`) | 116 B / 86 B | 107,585 ns | 310 ns | 116,566 ns | 267 ns | **347× / 437×** |
| 4. 三层 `Map + 嵌套 Tuple/List` | 284 B / 221 B | 113,793 ns | 524 ns | 118,834 ns | 760 ns | **217× / 156×** |
| 5. 32 项二层嵌套列表 | 3,593 B / 2,727 B | 150,028 ns | 4,507 ns | 234,194 ns | 7,213 ns | **33× / 32×** |

---

## 三、全仓十五项系统性隐患清单（源码级根因）

1. **外部容器函数长循环句柄失控**（`cranelift_jit/lower.rs:10959`、`binary.rs:1068`、`cranelift_jit.rs:240`）：`func_has_outer_containers` 为真时直接跳过整个函数的 `loop_arena_headers`；且 `jit_loop_arena_rewind` 原本只回卷 `binaries` 与 `texts`，从不回卷 `ctx.vecs`、`ctx.maps` 及 append-only 的 `ctx.map_strings`。长循环读取复合容器会持续推高句柄表直至触发 `FAULT_MEMORY`。
2. **非标量 `Map` 丧失惰性 CoW 与 4 槽溢出分配**（`cranelift_jit.rs:1255`、`map.rs:460, 529, 2470`）：`CloneAction::Map` 仅对纯标量值走 `Arc::clone`；一旦值含子句柄（哪怕是 `Map<u64, String>`），每次 `clone` 立即调用 `budgeted_clone_shallow` 全表复制 $O(N \times M)$。同时 `SmallSlots::Inline` 上限仅 4 槽，`>=5` 槽结构体在 `MultiTable` 中每项都单独分配 `Box<[u64]>`，且 `MultiTable` 无持久化 HAMT 分支写结构共享。
3. **嵌套短 `Vec` 拷贝逐次触发堆分配**（`cranelift_jit/vec.rs:599`）：`jit_vec_clone` 在 `words <= 16` 时不走 `VecStorage::Shared`，而 `VecStorage::Owned(ArenaVec)` 无内联小缓冲（SVO），导致嵌在 `Struct` 内的短数组每次随结构体被读取或克隆时都执行一次堆分配 + `memcpy`。
4. **`Option<V>` 返回容器缺失只读借用消除**（`cranelift_jit/lower.rs:14978`、`stdlib/std/{stack,queue,gb_trees}.cer`）：`elide_clone` 仅覆盖 `Vec` 的 `Op::Index`；返回 `Option<V>` 的 `maps:get`、`gb_trees:lookup`、`stack:peek`、`queue:peek` 在只读查字段或判断 `is_some` 时仍无条件深克隆全部子句柄。
5. **`GbTree` 节点 AoS 键值混排与 `Ordsets` 线性搬移**（`stdlib/std/gb_trees.cer:22`、`ordsets.cer:28`）：`Node<K, V>` 将大负载 `V` 与左右子树索引混排，污染 64B 缓存行并在 AVL 旋转写回时反复克隆 `V`；`Ordsets` 基于单块扁平数组，大规模随机插入为 $O(N)$ 搬移。
6. **同步叶函数与可挂起进程 JIT 后端分叉**（`cranelift_jit/lower.rs` vs `proc_stackless.rs`）：`proc_stackless.rs` 仅同步了 `Atomic*` 快路径，缺失 `Pdict` 内联桶探测、`DirectTableOp`/`FastTableOp`、`ephemeral_pack_u64`/`fused_get_unpack_u64` 与 `elide_clone`，在含 `receive/await` 的 Actor 函数中静默退回通用 `call_host_call`（慢 3×–15×）。
7. **有序并发表 `BPlusTree` 固定首 8B 前缀失效**（`cel-table/src/bplus_tree.rs:21`）：`key_prefix` 硬编码取 `k[0..8]`；对 `UCT\x01` 编码键、URL、路径或多租户前缀键，所有键首 8 字节完全一致，`prefixes` 数组 100% 碰撞失效，每层二分退化为跨堆追逐 `Arc<[u8]>` 全长比较。
8. **混合 `Struct` 跨本地 Actor 消息回退慢速树编码**（`cranelift_jit/flat_msg.rs:106-195`）：`FlatShapeWalk::compile` 遇到 `Binary`、嵌套 `Vec`、嵌套 `Map` 或 `>8` 个字符串字段直接返回 `None`，回退为 `decode_entry_value` 构造 `celc_mir::Value` 树并在接收端重编码。
9. **`Term` 双轨分裂堆与全局锁编解码瀑布**（`stdlib/std/term.cer:7`、`host_heap.rs:451`、`heap_codec.rs:435, 945`、`host_call.rs:1404`）：`Term` 固定占 24B 宽槽且子元素强制包 `Heap<Term>`；本地 `FastHostCell` 仅支持第 0 层叶节点，`>=2` 层嵌套立即转 `celc_mir::Value` 树并抢全局分片 `Mutex` 锁分配 `Arc<OwnedCell>`；`try_fast_uct_pattern` 不支持 `Map`、`>=2` 层嵌套、`>64` 项及非默认原子，慢路径每解码一个子节点都要加一次全局锁并往返转换 `Value` 树。
10. **`iolist` 7 字段胖 `WireToken` 数组展平**（`stdlib/std/term.cer:291, 396`、`term_wire.rs:299`）：`iolist_size` 与 `iolist_to_binary` 先在 Cel 层把每个节点展平为 `Result<{u64, u64, i64, f64, atom, String, Binary}, ...>` 数组（每项白白构造空 `""` 与 `<<>>` 句柄），再经 `jit_value_codec_slow` 解码为 `Vec<Value>`。
11. **`Json` 纯文本包裹无索引重扫**（`celc-mir/src/codecs.rs:92`、`cranelift_jit/codecs.rs:472`）：`Json` 物理上仅存一段原始 `String`；每次 `json:get` / `json:at` 都从字节 0 重新词法扫描全文并将子串 `to_owned()` 深拷贝为新 `String`（多字段读取退化为 $O(K \times N)$～$O(N^2)$），`json:array/object` 构造走 `Value` 树慢路径。
12. **`String` 缺失零拷贝子切片致文本解析器分配雪崩**（`cranelift_jit/text.rs:9`、`string.cer:26`、`csv/toml/yaml/xml.cer`、`celc-mir/src/codecs.rs:667`）：`TextSlot` 既无 `<=23B` SSO 内联也无 `(start, end)` 共享子串视图；`csv/toml/yaml` 逐字节调用 `string:slice(line, i, i+1)` 每扫 1 字节触发一次堆分配；`string:join` 绕道 `Vec<Binary>` 重验 UTF-8；`xml:escape` 串行全量替换 5 遍文档；`binary:split` 逐段 `to_vec()` 深拷而非复用 `CowBinary::slice_view`。
13. **`lists` / `proplists` 二次方去重、全克隆切片与 `heap_cells` 禁用**（`stdlib/std/lists.cer:48, 208, 257`、`proplists.cer:6-94`、`lower.rs:14405`）：`lists:uniq` 与 `proplists:get_keys` 双重循环 $O(N^2)$ 查重；`sublist/nthtail/split` 逐元素克隆而非返回 `VecStorage::Shared` 切片；`lists:sort` 每趟归并新建无预留 `Vec`；`proplists` 查找对每个未命中项深克隆完整 `{K, V}`；`lower.rs:14405` 在 `host_heap_ops.is_some()` 时一刀切禁用本地内联 `heap_cells`。
14. **`re::Pattern` 伪编译句柄与结果集树化**（`stdlib/std/re.cer:35`、`codecs/re.rs:65`）：`Pattern { source: String }` 存原始字符串而非缓存槽 ID，每次匹配仍做哈希查表与 `Regex::clone`，`find_all/split/captures` 经 `Value::Vector` 中转。
15. **HTTP 协议桥全表长度线性扫描与 `Value` 树转换**（`cranelift_jit/host_call.rs:5118, 5247-5270`）：`fast_direct_protocol`（HTTP1/2/3）每次收发前调用 `sync_all_vec_lens` + `sync_all_binary_lens` 全表扫描，并将请求/响应结构体与 Header 数组经 `decode_entry_value` 树化拷贝。

---

## 四、具体代码级修改方案（八大统一架构支柱）

所有改造均保持对外 `.cer` 标准库签名与语法 **100% 兼容**，按模块直接替换底层数据表示与编译器分析 Pass：

### 1. 动态词项与 JSON 连续带（根治隐患 9、10、11）
- **`TermArena` 进程内连续词项池（`host_heap.rs`、`host_call.rs`、`term.cer`）**：
  - 顶层 `Term` 保持 `[tag, w0, w1]` 寄存器 ABI 不变；在 `JitContext` 与 `SlimActorHeap` 新增连续 `term_nodes: ArenaVec<u64>`，彻底移除嵌套节点对全局锁 `owned_cells` 与 `host_vm_cells` 的依赖。
  - 在 `term_nodes` 内：常见标量（`Nil/Bool/Atom/Char/I8..U32/F32` 及 59 位内整数）直接编码为单字 64 位带标签立即数（0 子槽位分配）；`Str/Bin` 存 `(tag, arena_handle)`；任意深度的 `Tuple/List/Map` 在同一连续数组内写入 `[header(kind, len), child_0, ...]` 相对偏移。
  - 删除 `term.cer` 中 7 字段 `WireToken` 的 `iodata_tokens` 展平；`term_to_binary`、`iolist_size`、`iolist_to_binary` 共用非递归显式小栈直接扫 `term_nodes` 写出 `Vec<u8>`；`binary_to_term` 单趟解析直填 `term_nodes`，其中 `Bin` 字段直接调 `CowBinary::slice_view` 生成 $O(1)$ 零拷贝视图，原子白名单复用 `FastBuildHasher` 小表。同时为静态 `Struct` 提供编译期槽位直通 `WirePlan`。
- **`JsonTape` 扁平 64 位索引带（`celc-mir/src/codecs.rs`、`cranelift_jit/codecs.rs`）**：
  - 将 `Json` 改为 `JitContext::jsons: Vec<Arc<JsonDoc>>`（`{ raw: Box<str>, tape: Box<[u64]> }`，64 位节点高 8 位存类型 Tag，容器存跨子树跳转索引 `skip_idx`，标量/键存 `raw` 内的 `(offset, len)`），单槽句柄打包 `(doc_id: u32, node_idx: u32)`。`json:get` 与 `json:at` 在 `tape` 上 $O(1)$ 零拷贝跳转，彻底消除重解析与 `to_owned()` 拷贝。

### 2. `CowText` 零拷贝子串视图与单趟字节游标（根治隐患 12、14）
- **`TextSlot` 升级为三态 `CowText`（`cranelift_jit/text.rs`、`string.cer`）**：
  - 对称复刻 `CowBinary`，支持 `Inline { len: u8, buf: [u8; 23] }`（短串零堆分配）、`Slice { base: Arc<Box<str>>, start: u32, end: u32 }`（已验证 UTF-8 边界的 $O(1)$ 零拷贝子切片）与 `Owned(String)`（保留 `text_fast_ptr/len/cap` 原地追加快路径）。
  - `string:slice`、`string:trim`、`string:split` 及 `binary:split` 全部变为 $O(1)$ 零字节复制；`string:join` 改为预估总字节长单趟写入 `String`。
- **字节游标重写解析器与真编译 `re::Pattern`（`csv/toml/yaml/xml.cer`、`re.cer`、`codecs/re.rs`）**：
  - 新增零分配 `string:byte_at(s, idx): u8`，将 `csv/toml/yaml` 的逐字符 `string:slice` 替换为 `byte_at` 游标推进 + 整段字段一次零拷贝 `slice`；`xml:escape/unescape` 改为单趟扫描写入。
  - `re::Pattern` 携带缓存槽 ID，命中时以 `&Regex` 只读借用执行匹配免除 `Regex::clone`，并在 `cranelift_jit/codecs.rs` 为 `find_all/split/captures` 增加直写 `CowText::Slice` 数组的快路径。

### 3. 容器扁平槽池、全惰性 CoW、SSA 五表回卷与借用消除（根治隐患 1、2、3、4、5、13）
- **`MultiTable` 连续扁平槽池 + 全类型惰性 CoW + 短 `Vec` 共享（`map.rs`、`vec.rs`、`cranelift_jit.rs`）**：
  - 将 `MultiTable` 改为连续 `slots: ArenaVec<u64>`（每项连续占 `key_slots + val_slots` 字）+ 存活位图 + `HashTable<u32>` 索引，消除 $>4$ 槽结构体的逐项 `Box<[u64]>`。
  - `CloneAction::Map` 对任意值类型一律只执行 `Arc::clone`（$<5\text{ ns}$），推迟至 `ensure_writable`（`strong_count > 1`）写冲突时再分裂并克隆存活子句柄；对规模 $>64$ 的高频写分裂多槽表提供 32 叉 `PersistentMultiTable`（写复杂度 $O(\log_{32} N)$）。
  - 对复合元素或嵌套短 `Vec`（`<=16` 字）克隆时启用 `VecStorage::Shared` 零分配共享；动态 `Map<String, V>` 的 `get/has` 直接借用 `&str` 查表，不向 `ctx.map_strings` 插入未命中或纯查询键。
- **SSA 逃逸分析五表循环回卷 + 本地 `heap_cells` 解耦（`lower.rs`、`binary.rs`）**：
  - 正向追踪循环内新句柄是否流入循环头 `phi` 或写入循环外容器：无逃逸时即便函数持有外层只读容器，也在回边统一回卷 `binaries`、`texts`、`vecs`、`maps`、`term_nodes` 五张表水位；有外部写入且超阈值时复用 `SlimActorHeap` 可达根压缩。同时按具体 `ValueShape` 解耦 `lower.rs:14405`，保留含宿主调用函数内普通 `List/Tree` 的本地内联 `heap_cells` 快路径。
- **跨 `Option`/元组的 `ReadOnlyProjection` 借用 Pass + 标准库 SoA（`lower.rs`、`gb_trees.cer`、`lists.cer`、`proplists.cer`）**：
  - 向后追踪 `maps:get`、`gb_trees:lookup`、`stack:peek`、`queue:peek`、`proplists` 扫描与 `Some(x)` 解构，对非逃逸只读访问直接从容器连续槽读取字段，跳过 `ClonePlan`。
  - `gb_trees.cer` 重构为 **SoA 键值物理分离**：`keys: Vec<K>` + 16B 拓扑头 `topo: Vec<{u32, u32, i32, u32}>`（`left, right, height, val_idx`）+ 独立负载池 `vals: Vec<V>`，使树查找与 AVL 旋转 0 次搬移或克隆 `V`。
  - `lists:sublist/nthtail/split` 改用 $O(1)$ 共享切片；`lists:sort` 改为单次预留的双缓冲乒乓归并；`lists:uniq` 与 `proplists:get_keys` 改为哈希辅助 $O(N)$ 去重；`proplists` 查找改为先只读比对键、命中后再克隆值。

### 4. 并发表自适应 LCP 前缀、双 JIT 共享内核与零树协议桥（根治隐患 6、7、8、15）
- **`BPlusTree` 节点级 `lcp_skip` 判别前缀（`cel-table/src/bplus_tree.rs`、`ordered_set.rs`）**：
  - 在 `InternalNode` 与 `LeafNode` 头部记录首尾键最长公共前缀长度 `lcp_len: u16`，使 `prefixes: [u64; CAP]` 截取 `k[lcp_len .. lcp_len + 8]`，在寄存器内直接完成具有区分度的 8 字节二分，并新增 `contains_key` 零分配布尔探针。
- **双 JIT 共享快路径模块 + 复合 `flat_msg` 与脏追踪协议桥（`lower.rs`、`proc_stackless.rs`、`flat_msg.rs`、`host_call.rs`）**：
  - 抽取非挂起快路径至 `cranelift_jit/shared_fast_ops.rs` 同时接入 `lower.rs` 与 `proc_stackless.rs`（仅约束借用不跨 `Yield/Receive/Await` 点）。
  - 扩展 `flat_msg.rs` 支持附带 `SmallVec<[SharedAttachment; 4]>` 零树转移 `CowBinary/CowText/Vec/Map` 的 `Arc` CoW 引用；以 `dirty_vecs/dirty_bins` 脏索引栈替代 HTTP 协议桥的 `sync_all_*_lens` 全表扫描，并为 `HttpRequest/Response` 提供直接槽位读写。

---

## 五、分批次推进计划与四道自动化验证门禁

### 1. 四批次独立交付与量化目标

| 批次 | 改造范围 | 解决隐患 | 核心量化验收目标（Xeon 8481C） |
| --- | --- | --- | --- |
| **Batch 1 · 动态词项与文本底座** | `TermArena`、直通 `UCT/iolist`、`CowText`、`JsonTape`、`csv/toml/yaml/xml`、`re` | 9, 10, 11, 12, 14 | 2 层嵌套 `Term` 编解码从 `107.6k / 116.6k ns` 降至 `<= 220 ns`；`Json/CSV` 切片零字节重拷 |
| **Batch 2 · 容器内存与借用回卷** | `MultiTable` 扁平池、全惰性 CoW、短 `Vec` 共享、SSA 五表回卷、`ReadOnlyProjection`、`heap_cells` | 1, 2, 3, 4 | $10^5$ 循环五表句柄零增长；`Map<u64, RichItem>` 只读查询从 `250 ns` 降至 `<= 25 ns`；分支克隆 `< 10 ns` |
| **Batch 3 · 标准库 SoA 与序列算法** | `gb_trees.cer` SoA 拆分、`ordsets` 分块、`lists/proplists` $O(N)$ 与共享切片 | 5, 13 | `GbTree<RichItem>` 查找从 `795 ns` 降至 `<= 95 ns`、插入降至 `<= 340 ns`；消除 $O(N^2)$ 去重 |
| **Batch 4 · 并发表 LCP 与双后端统一** | `bplus_tree.rs` `lcp_skip`、`shared_fast_ops.rs`、`flat_msg` 复合信封、HTTP 脏追踪 | 6, 7, 8, 15 | `TableOrdDs` 复杂键读取从 `604.9 ns` 降至 `<= 155 ns`；`proc_stackless` 与 `lower` 快路径 100% 对齐 |

### 2. 四道自动化不变量门禁

1. **形状×编解码差分属性模糊测试**：随机生成多层嵌套 `Struct/Enum/Term/Json` 与 CoW 分支修改序列，在解释器、`lower.rs`、`proc_stackless.rs`、`UCT/JSON` 往返与跨 Actor 通道五端做逐位等价断言。
2. **$10^5$ 长循环稳态水位零增长断言**：在持外层容器的函数内运行 $10^5$ 次复合查询、编解码、`json:get` 与字符串切片，强制断言热身后全部竞技场表与 `heap_bytes` 净增量 $\Delta = 0$。
3. **多分布渐近复杂度斜率回归**：在 $N = 64, 512, 4096, 32768$ 四档规模及“均匀整数 / `UCT\x01` 公共前缀键 / 深层嵌套词项 / 100 KB CSV·JSON”四类分布下自动校验耗时斜率，拦截任何隐式 $O(N)$ 或 $O(N^2)$ 退化。
4. **双后端快路径对齐与热路径零 `Value` 树审计**：在 `jit_stats` 与运行时计数器中断言同步函数与异步 Actor 函数命中相同快路径，且热路径 `decode_entry_value` 与全局锁 `cell_alloc_owned` 调用计数严格为 `0`。
