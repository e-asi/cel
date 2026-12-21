# 专题 05：P2 局部微架构补齐（`binary_match` JIT 代码生成、`retained-map` 结构共享与 `table_leaderboard`）

* **对应原路线图条目**：`P2 — 局部微架构补齐（cranelift_jit binary_match 代码生成 + retained-map 高共享率轻量结构共享节点）` 及 `table_leaderboard` 跨 Actor 查表优化

---

## 一、`cranelift_jit` `binary_match` 代码生成优化（缩小与 Rust 3.31x 差距）

### 1.1 实测现状
* Suite 1 `language`：`binary_match` (`N = 2,048`) 在 `97a899e0` 中消除 3 次 `mark/rewind` C 调用后耗时为 **`10.68 us`**（`batch2` 为 `10.7 us`），虽然大幅快于 Erlang（`58.27 us`，`0.18x`），但仍慢于 Rust（`3.23 us`，**`3.31x`**）、C++（`2.75 us`）与 Go（`2.38 us`）。
* 同类微基准：`branch_match_option` (`N = 32,768`) 耗时 `70.31 us` vs Rust `38.60 us`（**`1.82x`**）。

### 1.2 源码级根因定位（`tests/performance/four-language/binary_kernels.cer:7-33` & `cranelift_jit/lower.rs`）
查看 `binary_match` 压测源码：
```cel
fn decode_packet(data: Binary) -> u64 {
    return case data of
        <<202, length, word:16/little, body:length/binary>> when length == 3 ->
            word + body[0] * 3 + body[1] * 5 + body[2] * 7;
        _ -> 0
    end;
}
```
1. **缺少小纯叶函数自动内联（MIR Leaf Function Inlining）**：
   * Rust / C++ / Go 编译器均将 6 行的 `decode_packet` 完全内联进了 `binary_match` 的 2,048 次 `while` 循环体中；
   * Cel JIT 目前对每次 `decode_packet(first)` 执行完整的函数调用（保存上下文、传递 binary handle、检查 `slice_fuel`、从 `ctx.binary_headers[handle]` 重新加载 `(ptr, len)`），仅 2,048 次函数调用序言/尾声就消耗了 `~6–7 us`（占总耗时 60% 以上）！
2. **连续字节匹配存在碎片化边界检查与逐字节移位拼装**：
   * 对 `<<202, length, word:16/little, body:length/binary>>`：当前生成代码对每个字段分别检查长度并逐字节读取移位（`b2 | (b3 << 8)`），随后在 `when length == 3` 为真的分支内访问 `body[0]`、`body[1]`、`body[2]` 时，又重复对 `ephemeral` 切片做 3 次动态越界检查和 `(ptr, len)` 重载。

### 1.3 具体修改方案
1. **在 `celc-mir` / `cranelift_jit` 引入受控小纯叶函数内联 Pass（`inline_small_pure_leaves`）**：
   * **触发条件**：被调函数无递归、无循环、无宿主机异步调用、MIR 指令数 `≤ 24`（如 `decode_packet` 及 `Option`/`Result` 小包装函数）。
   * **收益**：直接消除 2,048 次跨函数调用、寄存器溢出及 `ctx.binary_headers` 重复寻址，同时连带加速 `branch_match_option`、`ok_path`、`error_path` 与 `records_result`。
2. **二进制模式前缀长度合并检查与非对齐宽整数直读（`cranelift_jit/lower.rs`）**：
   * **前缀边界合并（Coalesced Prefix Guard）**：识别二进制模式开头连续的定长字段（如 `202` (1B) + `length` (1B) + `word:16/little` (2B) = 固定 4 字节前缀），合并为**单条** `if len < 4 { br fail_block }`；
   * **非对齐整数直读**：在 x86_64 / AArch64 上，对 `16/32/64-bit` `little`/`big` 整数字段直接发射单条 Cranelift `load.i16` / `load.i32` / `load.i64`（大端补一条 `bswap` 指令），代替多次单字节 `load.i8` + `shl` + `bor`；
   * **Guard 常量长度传播**：当 `body:length/binary` 后紧跟 `when length == K`（编译期常量 `K = 3`）时，在命中基本块内将 `len(body)` 常量折叠为 `3`，直接消除 `body[0..3]` 的 3 次越界分支！

---

## 二、`retained-map` 高共享率结构共享优化（消除 3.06x–4.96x 差距，100% 保留独占路径领先）

### 2.1 实测现状（Suite 5 `containers`）
* **独占原地更新（`retained = false`）**：Cel `77.2 / 99.7 / 118.4 ns` vs OTP 29 `149.3 / 329.2 / 421.9 ns` —— **Cel 快 1.88x – 3.39x（绝对强项，必须零回退保留）**。
* **保留旧快照（`retained = true`）**：Cel `768.4 / 1089.1 / 1168.8 ns` vs OTP 29 `152.4 / 324.1 / 380.8 ns` —— **Cel 慢 3.06x – 4.96x**（`97a899e0` 将 `PosBranch` 改为 4 槽内联后仅从 `3.37x` 微降至 `3.06x`）。

### 2.2 源码级根因定位（`src/celc-mir/src/ordered_map.rs` & `src/celc-mir/tests/retained_map.rs`）
追踪 `retained_map.rs:19-32`（每轮执行 `let previous = m.clone(); m.put(k, v); lookup(&previous, &k); lookup(&m, &k);`，共 `16,384` 次已有键更新）：
1. **永久滞留 `MapRepr::Overlay` 且 `PosBranch` CoW 节点过大（核心根因）**：
   * 前 `DELTA_CAP` 次更新使 `m` 从 `MapRepr::Large` 转为 `Delta`，第 `DELTA_CAP + 1` 次后转入 **`MapRepr::Overlay { base, overlay: Arc<Overlay> }`**（`ordered_map.rs:1914-1926`）；
   * 在随后的 **16,360+ 次更新**中，每次 `previous = m.clone()` 都使 `Arc::strong_count(&overlay) == 2`。`Overlay` 上的已有键覆盖（`ordered_map.rs:1815-1818, 1965-1974`）**从不触发 `should_compact`**，`overwrites: Option<Arc<PosBranch>>` 很快填满全部 16 个分叉（超过 `POS_INLINE_CAP = 4`，退化为 `PosChildren::Heap(Box<[PosChild]>)`）！
   * 由于 `PosChild::Leaf { pos: u32, entry: Option<(Value, Value)> }` 内联存了两个完整的 `Value`（单槽 ~56B，16 槽单节点高达 **~896 Bytes**），每次 `m.put` 执行 `Arc::make_mut` 沿着 16 叉 `PosBranch` 向下复制 2~3 层时，**每次 `put` 都要堆分配并拷贝 1.5 KiB – 2.5 KiB 的 `PosChild` 数组**！
   * 同时每次 `lookup` 都要先在 `base` 做一次哈希探测拿到 `pos`，再去 `PosBranch` 树里按 `pos` 查找二次覆盖值（双重查找开销）。
2. **`OrderedMapInner` 原本就具备现成的持久树结构却未被复用**：
   * 看 `ordered_map.rs:4-7` 顶部设计注释：`OrderedMapInner` 内部本身就是 **`entries: EntryTree`（8 叉 `Arc<BranchNode>` / `Arc<LeafNode>` 持久化基数树）+ `index: Option<Arc<HashIndex>>`（`Arc` 包装的哈希槽与插入顺序索引）**！
   * 当更新一个**已存在的键**时，键集合与插入顺序**完全没有变化**（`Arc<HashIndex>` 根本不需要修改！），却被强行绕道进了 `Delta -> Overlay -> PosBranch`！
3. **标量键哈希过重**：
   * `hash_value_key` 默认对 `Value::U64(i)` 走标准库 `RandomState`（SipHash-1-3），每轮 1 次 `put` + 2 次 `lookup` 共执行 3 次 SipHash，占去 ~60 ns。

### 2.3 具体修改方案
1. **已有键共享覆盖直走 `Large` 原生 `EntryTree` 路径复制（彻底绕过 `Delta`/`Overlay`）**：
   * 在 `OrderedMap::put` / `put_returning_old` 处理 `MapRepr::Large(arc)`（`ordered_map.rs:1854`）时：
     * **若 `Arc::get_mut(arc)` 成功（`retained = false` 独占路径）**：保持现有原地修改代码一字不动，**100% 保留 1.88x–3.39x 领先优势**；
     * **若 `arc` 被共享（`retained = true`）且 `arc.probe(&key)` 命中已有位置 `Some(pos)`**：
       直接构造新的 `Arc<OrderedMapInner>`，其中 **`index` 直接 `Arc::clone(&arc.index)`（0 字节哈希表拷贝！）**，`entries` 仅沿 `pos` 对 `EntryTree` 做 $O(\log_8 N)$ 路径复制更新该槽位的 `(key, value)`！
     * **进一步压缩 `LeafNode` CoW 粒度**：将 `EntryTree` 叶子中的 `Option<Entry>` 保持 8 路（或对共享路径采用 4 路紧凑块 / `Arc<Entry>` 大值外置），单次 `put` 路径复制总拷贝量从 ~2,000B 骤降至 ~250B，且后续 `lookup(&previous)` 与 `lookup(&m)` 均享受 `MapRepr::Large` 单次探测直达，**彻底消除 `PosBranch` 二次树查找**！
2. **增删键 `Overlay` 路径减重与摊销 Compact**：
   * 对确实新增或删除了键而进入 `Overlay` 的场景：将 `PosChild::Leaf` 中的 `Option<Entry>` 改为 `Option<Arc<Entry>>`（使 16 槽 `PosBranch` 节点体积缩小 3.5x 至 ~256B），并在 `put` 路径同样加入 `ov.should_compact(base)` 检查（当覆盖数 `> base.len() / 2` 时摊销合并回 `Large`）。
3. **整数/布尔/Atom 标量键切换带随机种子的快速折叠哈希（`FastSeedHasher`）**：
   * 在保持进程级随机种子防 HashDoS 的前提下，对 `Value::U64 / I64 / Bool / Atom` 采用单次 64-bit 乘法混合（如 `foldhash` / `fxhash` 带 per-process seed），同时将 Suite 14 中 `OrderedMap lookup_10k`（当前 48.1% Native）提升至 80%+ Native。

---

## 三、`table_leaderboard` 跨 Actor 有序表读写加速（Suite 2.2）

* **实测现状**：`actor_scale_bench` 中 `table_leaderboard` 在 `97a899e0` 为 **`983.8K ops/s`**（较 `batch2` `861.4K` 提升 14.2%，但对比 Erlang OTP 29 ETS `3.21M ops/s` 仍有 **3.26x** 差距）。
* **根因定位（`src/cel-eval/examples/actor_scale_bench.rs:185-230`）**：
  * 压测中 `board` Actor 每次生成排行榜字节快照 `Value::Bytes(snap)`，再跨宿主 `try_call` 编码/拷贝投递，且 `OrderedTable` 读取与 Top-K 切片存在逐行反序列化开销。
* **优化方案**：
  1. 在 `celc_async_mir::owned_table_points` 与 `cranelift_jit/host_call.rs`（`FastTableOp`）中为有序表排行榜常用操作（`zset_top_k` / `ordered_first_n_u64`）补充零序列化寄存器级 JIT 内联点，直接从 `EtsOrderedSet` / `ZSet` 分区锁内读取前 $K$ 个 `(u64, i64)` 标量写入 `JitVec`；
  2. 结合 [专题 01](./01_p0_bug_and_regressions.md) 的 `StripedRwLock` 单状态字瘦身与 [专题 03](./03_p1_small_packet_protocols_and_http_bridge.md) 的 `CompletionSlot`，将 `table_leaderboard` 吞吐推升至 **`2.5M+ ops/s`**。

---

## 四、验证清单与验收门禁

1. `language` 微基准：
   * `binary_match/2048` 从 `10.68 us` 降至 **`≤ 4.5 us`**（与 Rust `3.23 us` 差距收敛至 `1.4x` 以内）；
   * `branch_match_option/32768` 从 `70.31 us` 降至 **`≤ 45 us`**。
2. `containers` (`retained-map`) 基准：
   * `retained = false`（64 / 256 / 1024）保持 **`≤ 80 / 100 / 120 ns`**（零回退，维持对 OTP 2x–3.4x 领先）；
   * `retained = true`（64 / 256 / 1024）从 `768 / 1089 / 1169 ns` 压降至 **`≤ 160 / 260 / 350 ns`**（全面追平甚至反超 OTP 29 HAMT）。
3. `actors` (`actor_scale_bench`)：
   * `table_leaderboard` 从 `983.8K ops/s` 提升至 **`≥ 2.5M ops/s`**。
