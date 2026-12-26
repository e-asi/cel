# Cel 全仓文档体系整理与融合规划（基准 `next_perf` @ `8e19b140`）

本规划基于对仓库全部约 265 份 Markdown 文档（共 32,142 行）、54 个 `src/*` Rust crate（66 个 Workspace 成员）、87 个 `stdlib/std/*.cer` 标准库模块以及 `examples/cel-website` 双语构建管线的全量交叉审计制定，可直接作为后续分批执行的工程操作手册。

## 一、盘点基线与两条不可违背的执行红线

### 1.1 当前全仓文档规模与症结概览

| 文档分区 | 现存路径 | 文件数 / 行数 | 核心问题诊断 |
| ----- | ----- | ----- | ----- |
| 仓库根目录 | `./README.md` + 4 份 `cel_*_benchmark_report.md` | 5 篇 / 1,716 行 | 根 `README.md` 仍写“64 个标准库模块”与旧名 `std_term`；4 份单次 commit 基准报告（1,639 行）直接堆积在根目录 |
| 架构与系统设计 | `docs/architecture/` + `docs/system-design/` | 29 篇 / 5,087 行 | 双目录按同批子系统平行重复；残留已退役的 LLVM AOT 与已删文件 `native_segments.rs`；已落地的 `cel-proc` C1M、GFP 所有权、`CCM2/CELX1` 打包仍挂 `[目标架构规范]`，现役文档反而在讲旧 `ActorDirectory`；`语言成熟度路线图.md` 单篇 1,353 行历史日志混入其中 |
| 标准库 API | `docs/api/` + `stdlib/README.md` + `docs/stdlib-otp-inventory.md` | 84 篇 / \~9,800 行 | 源码已有 87 个 `.cer` 模块，`docs/api/` 仅 79 篇（缺 9 个现役模块、多 1 篇孤儿 `set.md`）；`sys.md` 等残桩漏导出函数；共享表 7 篇（1,907 行）主入口打架；`stdlib/README.md` 仍用废弃的分号 `import math;` |
| 语言、指南、服务与部署 | `docs/language/`、`guide/`、`services/`、`deployment/`、`migration/`、`embedding/`、`security/`、`runtime-api/`、`tutorial/` | 45 篇 / \~7,900 行 | `Actor数据所有权与回收.md` 与 `语义契约.md` 重叠；`atomic.md` 误称存在 `Shared GC`；23 处过时手写 `clone()` 提示；`-pa/-pz` 参数自相矛盾；5 处重复复制粘贴 LLVM AOT 退役声明；裸 `Fn[...](...)` 与 44+ 条 `target/doc` 死链 |
| 性能与测试验收 | `docs/performance/`、`docs/validation/`、`tests/` | 20+ 篇 / \~4,300 行 | `plan_97a899e0/`（6 篇）与 `validation/*-2026-12-*.md`（6 篇）历史快照混入常青目录，含 `E:/ucell` 本地路径与悬空文件引用；`scorecard.md` 与 `tests/performance/README.md` 模块/套件计数滞后 |
| 官网与示例说明 | `examples/cel-website/` + `examples/*/README.md` | 80+ 篇 / \~3,300 行 | `sync-docs.mjs` 强绑定 44 篇源文件路径与中英文 H1/H2/H3 标题层级 1:1 校验；官网仍展示 11 月底旧报告与旧 Actor 架构，漏掉 C1M、打包规范与计分板 |

### 1.2 执行红线（任何批次必须严守）

1. **活跃容器与数据布局重构冻结保护**：另一路重构正在执行 `docs/performance/container_and_data_layout_audit.md` 的 Batch 1–6。在该重构彻底合入前，**严禁移动、重命名或修改 `docs/performance/container_and_data_layout_audit.md` 的路径与任何章节标题**；同时对 `values-and-aggregates.md`、`ordered-map.md`、`sequences-and-bytes.md` 三篇底层数据结构文档，在容器重构完成前仅做“剥离已退役 LLVM AOT 描述”的最小化清理，待 Batch 1–6 收官后再同步 24B `VecArena`/`MapArena` 与 CoW 头布局细节。

2. **官网 `sync-docs.mjs` 双语标题骨架原子同步**：`examples/cel-website/scripts/sync-docs.mjs` 对绑定的 44 篇源文档强制校验三项不变量：（a）必须存在 `# H1` 标题；（b）中文源文档与 `examples/cel-website/docs/en/<key>.md` 的全部 H1/H2/H3 标题数量及层级顺序必须逐一严格相等；（c）文档间相对链接若带 `#fragment` 必须在目标文档标题 slug 中存在，且单篇编译后 JSON 不超过 `524,288` 字节。凡修改这 44 篇源文档的标题结构、合并或改名，必须在同一提交内同步更新 `sync-docs.mjs`、`frontend/reading.ts`、`frontend/performance-reading.ts` 与 `docs/en/<key>.md`。

## 二、全仓文档文件级处置总表

### 2.1 历史快照与阶段工作日志归档清单（迁入 `docs/archive/`）

新建 `docs/archive/benchmarks/`、`docs/archive/audits/` 与 `docs/archive/plans/`，将总计 **18 份（5,170 行）** 时间点快照移出根目录和常青目录，并在 `docs/archive/README.md` 建立历史索引（归档文件顶部注明对应历史 commit，不再充当现役规范）：

| 现存路径 | 行数 | 目标路径 | 处置说明 |
| ----- | ----- | ----- | ----- |
| `./cel_batch2_benchmark_report.md` | 490 | `docs/archive/benchmarks/2026-12-20-batch2-26211936.md` | 迁出仓库根目录，保留 commit `26211936` 基线记录 |
| `./cel_97a899e0_benchmark_report.md` | 378 | `docs/archive/benchmarks/2026-12-20-97a899e0.md` | 迁出仓库根目录，更新 `plan_97a899e0` 内相对引用 |
| `./cel_4a618bc0_benchmark_report.md` | 270 | `docs/archive/benchmarks/2026-12-21-4a618bc0.md` | 迁出仓库根目录 |
| `./cel_e0e9fae5_benchmark_report.md` | 501 | `docs/archive/benchmarks/2026-12-24-e0e9fae5.md` | 迁出仓库根目录；注：待容器重构完成后再修正 `container_and_data_layout_audit.md:104` 中的路径文字说明 |
| `docs/performance/plan_97a899e0/00..05*.md`（共 6 篇） | 580 | `docs/archive/plans/plan_97a899e0/00..05*.md` | 已完成的阶段整改拆解单，整目录归档 |
| `docs/validation/语言与运行时审核-2026-12-11.md` | 138 | `docs/archive/audits/2026-12-11-language-runtime-review.md` | 归档早期时间点审核 |
| `docs/validation/规模退化审计-2026-12-16.md` | 262 | `docs/archive/audits/2026-12-16-scale-degradation-audit.md` | 归档时间点规模退化审计 |
| `docs/validation/测试代码问题清单-2026-12-17.md` | 153 | `docs/archive/audits/2026-12-17-test-issues.md` | 归档并清理文内硬编码的 `E:/ucell` 本地路径 |
| `docs/validation/测试覆盖审计-2026-12-17.md` | 573 | `docs/archive/audits/2026-12-17-test-coverage-audit.md` | 归档，清理 `E:/ucell` 与指向不存在文件 `cel_scalability_audit_and_fix_plan.md` 的死链 |
| `docs/validation/语言成熟度评估-2026-12-17.md` | 208 | `docs/archive/audits/2026-12-17-maturity-assessment-v2.md` | 已被 12-21（v4）取代，移入历史归档 |
| `docs/validation/语言成熟度评估-2026-12-21.md` | 264 | `docs/archive/audits/2026-12-21-maturity-assessment-v4.md` | 归档历史评估快照，常青状态统一由 `scorecard.md` 与 `docs/roadmap.md` 承载 |
| `docs/architecture/语言成熟度路线图.md` | 1,353 | `docs/archive/plans/2026-12-21-maturity-roadmap-log.md` + 新建 `docs/roadmap.md` | 原文含大量 `4a618bc0` 阶段复盘与打勾流水账，归档原稿并提炼 150 行以内的常青 `docs/roadmap.md` |
| `docs/stdlib-otp-inventory.md` | 305 | `docs/archive/plans/2026-11-29-stdlib-otp-inventory.md` | 旧分支 `65 -> 79` 模块盘点快照，现役模块索引统一归口至 `docs/api/README.md` |

### 2.2 `docs/architecture/` 与 `docs/system-design/` 单源融合与 RFC 分流表

消除 `architecture/`（宏观短文）与 `system-design/`（底层实现）同题双写。推荐以 **`docs/architecture/` 作为唯一常青架构与底层实现目录**，另设 **`docs/rfcs/` 仅存放尚未落地到源码的目标设计提案**（一旦代码合入即转正并入 `docs/architecture/` 对应主题，绝不长期保留双份）：

| 领域主题 | 被吸收 / 合并的现存文件 | 融合后的单一权威文档 | 核心融合与改写要求 |
| ----- | ----- | ----- | ----- |
| 设计初衷与选型 | `architecture/为什么设计Cel语言.md`（107 行） | `docs/architecture/why-cel.md`（或保原名兼容官网） | 保持现有跨语言取舍与服务器成本模型，更新标准库与 C1M 进程实测指标口径 |
| 编译器、泛型与后端契约 | `architecture/compiler-design.md`（54 行）、`architecture/执行器共同约束与后端契约.md`（28 行）、`system-design/generics-traits-and-tail-calls.md`（108 行） | `docs/architecture/compiler-and-backends.md` + `docs/architecture/generics-traits-and-tail-calls.md` | 明确 Cranelift JIT + 嵌套 VM / 字节码为现役执行闭环，统一声明外部 LLVM AOT（`cel build` / `--native-segments`）已退役，修复 `architecture/README.md:3` 的矛盾表述 |
| 值表示、序列与有序 Map | `system-design/values-and-aggregates.md`（283 行）、`ordered-map.md`（161 行）、`sequences-and-bytes.md`（141 行）、`architecture/性能优化方案与原理.md`（相关段落） | `docs/architecture/{values-and-aggregates,ordered-map,sequences-and-bytes}.md` | 第一步仅剥离 `llvm_storage_type`、`heap_fast.rs`、`cel_native_begin_v2` 等已退役 LLVM AOT 段落；第二步待 `container_and_data_layout_audit.md` Batch 1–6 完成后同步新布局 |
| 模式匹配编译 | `system-design/pattern-matching.md`（249 行）、`architecture/性能优化方案与原理.md`（相关段落） | `docs/architecture/pattern-matching.md` | 吸收 `性能优化方案与原理.md` 的摘要，删除第 171–175、231 行残留的 LLVM 后端并列表述 |
| 所有权、别名安全与免 Clone 推导 | `system-design/ownership-and-borrowing.md`（130 行）+ `system-design/ownership-safety-and-clone-ergonomics-design.md`（98 行） | `docs/architecture/ownership-and-borrowing.md` | **RFC 转正合并**：将已落地的 `src/celc-mir/src/alias_safety.rs`、`VectorPlan` 投影根守卫、移除 `READONLY_STD_PREFIXES` 的全程序单调不动点只读推导（GFP）、NLL `borrowed_view` 与只读 `case` 免 `clone` 正式写入现役所有权文档，删除旧文档第 118 行 LLVM 引用与 `[目标架构规范]` 标签 |
| C1M 进程运行时、邮箱、调度与时间轮 | `architecture/runtime-design.md`（70 行）、`system-design/erlang-actor-c1m-architecture.md`（528 行）、`actor-messaging.md`（140 行）、`scheduler-and-resumable-jit.md`（112 行）、`wait-registry-and-timers.md`（101 行） | `docs/architecture/c1m-process-and-messaging.md` + `docs/architecture/scheduler-timers-and-stackless-jit.md` | **核心重写（五合一收敛为两篇上下游正交文档）**：以现役 `cel-proc` 为主干（28-bit 代次 `Pid`、320B `ProcessSlot`、`SlimActorHeap`、`actor_to_proc.rs` 对 `actor Name` 的编译降级、双槽书签无锁邮箱、`Ref` O(1) 选择性接收、4000 Reductions 抢占、64-bit Per-Worker 时间轮），彻底删除已不存在的 `native_segments.rs` 第 5 节，将 `ActorDirectory` / `scheduled_actor.rs` 明确降格为兼容层说明；若 C1M Phase 5 尚余未完尾项，单独列在 `docs/roadmap.md` |
| 分片网络轮询与分布式协议 | `architecture/io-distribution.md`（34 行）、`architecture/sharded-netpoller-c1m.md`（241 行）、`system-design/distributed-wire-and-flow-control.md`（115 行） | `docs/architecture/netpoller-and-distributed-wire.md` | **三合一融合**：补齐已落地的 `src/cel-nested-vm/src/proc_io_bridge.rs`（清理 `sharded-netpoller-c1m.md` 中“已落地”与“待实施”并存的自相矛盾标题），并将分布式协议说明从 `CELACT06` 升级到现役 `CELACT07`（与 `rpc_wire.rs:7-14` 及 `compatibility-policy.md:12` 对齐） |
| 共享表与槽目录 | `architecture/data-services.md`（40 行）+ `system-design/shared-tables-and-slot-dir.md`（107 行） | `docs/architecture/shared-tables-and-slot-dir.md` | 吸收 `data-services.md` 概览表后删除短篇重复文件 |
| 内存计量、代码生命周期与热更新持久性 | `system-design/memory-and-code-lifetime.md`（99 行）、`architecture/release-durability.md`（38 行）、`architecture/compatibility-policy.md`（29 行） | `docs/architecture/memory-and-code-lifetime.md` + `docs/architecture/compatibility-and-durability.md` | 剥离 `memory-and-code-lifetime.md` 第 46–52 行已退役的原生段 AOT 描述；将未编入索引的 `compatibility-policy.md` 与 `release-durability.md` 整合编入主索引 |
| 打包与单文件分发架构 | `system-design/packaging-and-distribution-architecture.md`（335 行） | `docs/architecture/packaging-and-distribution.md` | **RFC 转正**：核对 `cel-cli` 与 `cel-eval/src/spawn.rs` 已落地的 `CCM2`、`CELX1` 自克隆单文件封装与 `.cpr` 签名实现，移除 `[目标架构规范]` 标签，区分已落地格式与后续外置库规划 |
| 零开销异常与抗崩溃 `defer`（未落地 RFC） | `system-design/try-catch-after-and-defer-design.md`（300 行） | `docs/rfcs/try-catch-after-and-defer-design.md` | 源码尚未开始实现（等待容器重构完成），作为唯一活跃 RFC 独立放入 `docs/rfcs/`，与现役架构严格区分 |

### 2.3 标准库 87 模块 API 对齐与重叠模块导览规划

针对 `stdlib/std/*.cer`（87 个模块）与 `docs/api/`（79 个模块文档 + 孤儿文件 + 编务杂项）的断层，执行以下四步标准化：

1. **删除孤儿文件与移出非 API 杂项**：

   * 删除 `docs/api/set.md`（源码 `stdlib/std/set.cer` 已不存在，现役集合模块为 `sets.cer` 与 `ordsets.cer`）。

   * 将 `docs/api/erlang-stdlib-alignment.md`（29 行，“路线图任务 #62”）移出 `docs/api/`，核心模块对照表并入 `docs/migration/erlang-to-cel.md`。

2. **补齐缺失的 9 个现役标准库模块文档**（通过 `cel doc` 提取模块导出签名与契约补写至 `docs/api/` 并登记到 `docs/api/README.md`）：

   * 核心与容器：`docs/api/cel.md`、`docs/api/vec.md`

   * 进程与外部端口：`docs/api/process.md`、`docs/api/port.md`

   * 数据格式与模板：`docs/api/csv.md`、`docs/api/toml.md`、`docs/api/yaml.md`、`docs/api/xml.md`、`docs/api/template.md`

3. **刷新过期残桩文档的函数签名与中文说明**：

   * `docs/api/sys.md`：从当前仅 2 个函数补齐至 `stdlib/std/sys.cer` 全部 7 个导出函数（增补 `suspend/1`、`resume/1`、`is_suspended/1`、`trace/2`、`get_state/1`）。

   * `docs/api/os.md`：增补缺失的 `args/0`。

   * `docs/api/observer.md`：替换第 3 行未翻译英文残桩，补齐完整用法。

   * 同步复核 \~21 行短桩文档（`debug.md`、`dns.md`、`http_client.md`、`io_lib.md`、`unicode.md`）与 `.cer` 导出函数 1:1 一致。

4. **重叠模块家族在 `docs/api/README.md` 与 `docs/api/使用约定.md` 中统一主次导览**：

   * **共享表家族（7 篇 1,907 行）**：统一将 `ets.md` 定为 Erlang/OTP 风格通用主入口，在 `使用约定.md:35` 修正主次顺序；`table.md`、`ordered_set_table.md`、`bag_table.md`、`duplicate_bag_table.md`、`cache_table.md`、`zset_table.md` 标明强类型直调专有表 API 的适用场景，消除重复概念铺垫。

   * **集合与列表**：在导览页明确 `lists`（Erlang 对齐高阶库）与 `list`（基础原语）、`sets`（哈希集合）与 `ordsets`（有序集合）的分工。

   * **文件、网络与时间**：在导览页明确 `fs` vs `file`、`http`（报文编解码）vs `http1`（服务端/连接）vs `http_client`（客户端便捷请求）、`time`（时钟与时间戳）vs `timer`（进程定时消息与延迟执行）的职责边界。

### 2.4 语言参考、工程指南、部署与根级文档整合表

| 现存文件 | 目标文件 | 处置动作与修改要点 |
| ----- | ----- | ----- |
| `./README.md` | `./README.md` | “64 个内置标准库模块（841 个导出函数）”更新为现役 **87 个内置标准库模块**及最新导出数；清除 `std_term` / `std_gen_server` / `std_supervisor` 旧前缀写法 |
| `stdlib/README.md` | `stdlib/README.md` | 将全部废弃的 `import math;` / `import std.math;` 分号语法修正为现行句点语法 `import math.`；移除过时的强制手写 `clone(value)` 示例 |
| `docs/language/Actor数据所有权与回收.md`（36 行）+ `docs/language/语义契约.md`（116 行） | `docs/language/语义契约.md` | 将 36 行短篇完整吸收进 `语义契约.md` 的所有权与进程堆回收章节，消除两处重复维护（同步处理官网 `ownership` 键合并或重定向） |
| `docs/language/Ref与选择性接收.md`（57 行） | `docs/language/Ref与选择性接收.md` | 第 53 行源码指引从旧 `scheduled_actor.rs` 更新为 `cel-proc` + `proc_engine.rs` 的 O(1) `Ref` 选择性接收路径 |
| `docs/language/语言参考.md`（1,720 行） | `docs/language/语言参考.md` | 更新所有权传参章节以反映 GFP 只读自动借用（清理无必要的手写 `clone()` 教条）；修复第 128、129、1246、1261、1276 行未加反引号导致的 `Fn[...](...)` Markdown 坏链 |
| `docs/deployment/Windows候选包.md`（53 行）+ `docs/deployment/发布打包指南.md`（121 行） | `docs/deployment/发布打包指南.md` | 将 `Windows候选包.md` 作为平台打包专节并入 `发布打包指南.md`，并与 `CCM2`/`CELX1` 单文件分发规范对齐 |
| `docs/guide/{README.md, cli.md, 模块加载与Observer.md}` + `docs/deployment/README.md` | 原路径保留 | 将散落在 5 篇文档中的 LLVM AOT（`cel build` / `cel_value_runtime.lib`）退役长段落删减为指向 `compatibility-and-durability.md` 的一句话链接；删除 `deployment/README.md:12` 中尚未实现的 `-pa` / `-pz` 可用声明 |
| `docs/runtime-api/README.md`（62 行） | `docs/runtime-api/README.md` | 将 44+ 条指向未生成本地构建目录 `../../target/doc/<crate>/index.html` 的死链改为 `cargo doc --workspace --no-deps` 生成指引与 `src/<crate>/` 源码路径 |
| `docs/performance/scorecard.md`（128 行） | `docs/performance/scorecard.md` | 修正 `53 crates / 81 stdlib` 为 `54 crates / 87 stdlib`，对齐最新 `e0e9fae5` / `8e19b140` 基准状态 |
| `tests/performance/README.md`（365 行）+ `tests/README.md`（15 行） | 原路径保留 | `tests/performance/README.md` 从 14 套基准补齐至全部 16 套（补入 `soak` 等缺失套件）并补充 Linux/macOS 命令；`tests/README.md:13` 移除“Windows 原生验证需要 clang”的旧 AOT 依赖描述 |

## 三、事实错误、过期代码引用与 Markdown 坏链逐项修复核对单

后续执行整理时，必须逐条核销以下已定位的精确缺陷：

1. **错误 `Shared GC` 表述**：`docs/api/atomic.md:26` 声称“同一运行域的 Actor 仍可能因其他数据触发的 Shared GC 暂停”——必须删除并修正为进程独立堆与无全局 GC 暂停语义。

2. **已删除源码文件引用**：`docs/system-design/scheduler-and-resumable-jit.md:12,92-98,112` 整节引用的 `src/cel-nested-vm/src/native_segments.rs`（`llvm-owned-checkpoints-v2`）已在源码中删除——必须彻底移除。

3. **分布式协议版本号滞后**：`docs/architecture/io-distribution.md` 与 `docs/system-design/distributed-wire-and-flow-control.md` 均停留在 `CELACT06`——必须根据 `src/cel-distributed/src/rpc_wire.rs:7-14`（`MAGIC_V7 = b"CELACT07"`）升级至 `CELACT07`。

4. **CLI `-pa` / `-pz` 参数自相矛盾**：`docs/deployment/README.md:12` 宣称支持 `-pa` / `-pz`，与 `docs/guide/模块加载与Observer.md:13`、`docs/guide/cli.md:113`（明确说明未实现）冲突——以真实 CLI 解析器代码为准统一修正。

5. **废弃的分号导入语法**：`stdlib/README.md:3,5,94` 的 `import math;` / `import std.math;`——全部改为 Erlang 风格句点结尾 `import math.`。

6. **23 处过时 `clone(value)` 指引**：分布在 `docs/language/语言参考.md`、`docs/language/语义契约.md`、`docs/guide/Shell.md`、`stdlib/README.md` 中在 GFP 只读借用推导落地前编写的“只读传参也必须先 `clone`”示例——区分真正的“所有权转移/跨进程发送后复用”与“普通只读函数借用免 `clone`”。

7. **未转义 `Fn[...](...)` 语法坏链与笔误**：修复 `docs/language/语义契约.md:60`、`docs/language/语言参考.md:128,129,1246,1261,1276`、`docs/guide/模块加载与Observer.md:127` 中被 Markdown 解析器误识别为链接的裸类型签名（统一包裹反引号），并修复 `docs/services/actor.md:38` 的 `Ok(42))` 笔误及旧架构锚点链接。

8. **未编入导航索引的孤立文档**：将 `compatibility-policy.md`、`deployment/graceful-shutdown.md`、`deployment/overload-contract.md`、`migration/erlang-to-cel.md`、`security/threat-model.md`、`validation/runtime-capacity-audit.md` 全部纳入 `docs/README.md` 及对应子目录 `README.md` 索引。

## 四、官网 `examples/cel-website` 双语管线同步方案

`examples/cel-website/scripts/sync-docs.mjs` 目前管理 44 个键值（`reading.ts` 38 篇 + `performance-reading.ts` 6 篇）。执行整理时有两种可选策略：

### 策略 A（最小改动过渡，适合在阶段 2 先行落地）

保持 `sync-docs.mjs` 现有 44 个文件路径不变；若修改其中任意文件（如 `语义契约.md`、`语言参考.md`、`发布打包指南.md`）并增删了 `##` / `###` 标题，同步在 `examples/cel-website/docs/en/<key>.md` 对齐相同层级的英文标题，确保 `node examples/cel-website/scripts/sync-docs.mjs` 零报错通过。

### 策略 B（目标态全面升级，在阶段 4 原子落地）

随 `architecture/` 与 `system-design/` 单源融合同步升级 `sync-docs.mjs`、`frontend/reading.ts`、`frontend/performance-reading.ts`、`examples/cel-website/README.md`（修正“31 篇”旧统计）与 `PLAN.md`：

| 官网变更类别 | 涉及 Article Key | 变更动作 |
| ----- | ----- | ----- |
| 合并退役旧键 | `ownership`、`scheduler`、`data-services`、`optimization`、`io-design`、`sd-actor-messaging`、`sd-wait-registry-and-timers` | 内容已分别并入 `semantics`、`c1m-process-and-messaging`、`scheduler-timers-and-stackless-jit`、`sd-shared-tables-and-slot-dir`、`pattern-matching`、`netpoller-and-distributed-wire`；从 `sources` 移除旧键并在前端路由配置旧 key 跳转至合并后主文 |
| 路径更新键 | `compiler`、`backends`、`durability`、`sd-values-and-aggregates`、`sd-ordered-map`、`sd-sequences-and-bytes`、`sd-pattern-matching`、`sd-ownership-and-borrowing`、`sd-generics-traits-and-tail-calls`、`sd-scheduler-and-resumable-jit`、`sd-shared-tables-and-slot-dir`、`sd-memory-and-code-lifetime`、`sd-distributed-wire-and-flow-control` | 指向融合后的 `docs/architecture/*.md` 权威路径，并同步更新对应的 `docs/en/<key>.md`（清除英文版中的 LLVM AOT 与旧 `ActorDirectory` 章节） |
| 新增上架核心文档 | `c1m-process-and-messaging`、`packaging-and-distribution`、`performance-scorecard`、`erlang-migration`、`graceful-shutdown`、`overload-contract`、`threat-model` | 补齐官网长期缺失的 C1M 进程运行时、`CCM2/CELX1` 打包分发、性能计分板、Erlang 迁移指南与生产运维安全契约，并编写对应 `docs/en/<key>.md` |

## 五、分阶段执行顺序与验收门禁

为避免一次性大面积改名引发跨分支合并冲突，后续实际整理按 **4 个独立提交批次** 推进：

### 阶段 1：零耦合历史归档与根目录清理（可随时安全执行）

* **范围**：仅执行表 2.1 的 18 份历史报告/审计/旧计划迁入 `docs/archive/{benchmarks,audits,plans}/`，新建 `docs/archive/README.md` 与精简版 `docs/roadmap.md`。

* **安全保证**：44 篇官网绑定文档 0 触碰；`docs/performance/container_and_data_layout_audit.md` 0 触碰。

* **验收命令**：`node examples/cel-website/scripts/sync-docs.mjs` 直接通过，仓库根目录仅保留 `README.md`。

### 阶段 2：标准库 87 模块 API 补齐与语言/指南事实纠错（可在容器重构期间执行）

* **范围**：删除 `docs/api/set.md`；将 `erlang-stdlib-alignment.md` 并入 `docs/migration/erlang-to-cel.md`；补齐 9 个缺失标准库 API 文档并刷新 `sys.md`、`os.md`、`observer.md`；更新根 `README.md`、`stdlib/README.md`、`atomic.md`、`Ref与选择性接收.md`、`runtime-api/README.md`、`scorecard.md`、`tests/README.md`；修复裸 `Fn[...](...)` 坏链、`-pa/-pz` 矛盾、5 处重复 AOT 声明及 23 处过时 `clone()` 说明。

* **安全保证**：对 `sync-docs.mjs` 绑定的文档在不改变 `H1/H2/H3` 标题数量与顺序的前提下完成正文纠错（或同步微调对应 `docs/en/<key>.md`）。

* **验收命令**：核对 `stdlib/std/*.cer` 与 `docs/api/*.md`（除 `README.md` 和 `使用约定.md` 外）达到 **87 : 87 精确一一对应**，且 `node examples/cel-website/scripts/sync-docs.mjs` 零报错。

### 阶段 3：架构与系统设计单源融合及已落地 RFC 转正

* **范围**：按表 2.2 合并 `docs/architecture/` 与 `docs/system-design/`，重写 `cel-proc` C1M 运行时与 `proc_io_bridge` / `CELACT07` 网络规范，转正 GFP 所有权与 `CCM2/CELX1` 打包规范，彻底清除已删 `native_segments.rs` 与退役 LLVM AOT 描述，将未落地的 `try-catch-after-and-defer-design.md` 迁入 `docs/rfcs/`；合并 `Actor数据所有权与回收.md` 与 `Windows候选包.md`。

* **容器重构衔接点**：若执行阶段 3 时 `container_and_data_layout_audit.md` Batch 1–6 已合入，则一并刷新 `values-and-aggregates.md`、`ordered-map.md`、`sequences-and-bytes.md` 的容器内存布局并将 `container_and_data_layout_audit.md` 归档或转正；若尚未合入，则保持 `container_and_data_layout_audit.md` 原地不动。

### 阶段 4：官网双语索引原子升级与全仓死链门禁验收

* **范围**：按第四节策略 B 同步更新 `sync-docs.mjs`、`reading.ts`、`performance-reading.ts`、`examples/cel-website/docs/en/*.md` 及官网 `README.md` / `PLAN.md`。

* **最终验收门禁**：

  1. 运行 `node examples/cel-website/scripts/sync-docs.mjs`，确认全部双语文档标题层级、锚点 `#fragment` 与 512 KiB 体积门禁 100% 通过。

  2. 运行全仓 Markdown 相对路径扫描脚本，确认 `docs/`、`stdlib/`、`tests/`、`examples/` 下所有本地文件链接与图片引用 **0 死链**。

  3. 校验 `stdlib/std/*.cer` 模块集合与 `docs/api/*.md` 文档集合差集为空。
