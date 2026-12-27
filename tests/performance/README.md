# 性能测试与对照

这些 PowerShell 脚本从仓库根目录执行。Rust 侧测量程序由 Cargo 构建为 Release。部分对照需要 Erlang 的 `erl` 和 `erlc`。

## 统一入口

从仓库根目录运行。默认执行四语言矩阵并复测 VM 后端。驱动按顺序执行选中的套件，每次创建新结果目录，在 `run.json` 登记命令和退出状态。每个子任务的标准输出和错误输出单独保留。

```sh
node tests/performance/run.cjs --quick
node tests/performance/run.cjs --suite language
node tests/performance/run.cjs --suite actors --suite network
node tests/performance/run.cjs --suite containers --suite tables --suite timers
node tests/performance/run.cjs --suite patterns
node tests/performance/run.cjs --suite all --output target/performance-full
```

可选套件为 `language`、`actors`、`network`、`distributed`、`containers`、`tables`、`timers`、`handlers`、`shell`、`patterns`、`extended`、`scale`、`tcp-steady` 和 `cel-self`。Linux x86-64 可运行全部统一入口，需要 Node.js 22、Rust、Clang、Erlang/OTP 29、Python 3 和 PowerShell 7。只跑四语言矩阵时可直接使用相应入口，无需 PowerShell 或 Python。热点邮箱和私有 Erlang 分布节点由统一入口在 Linux 上启动。百万定时器跨运行时对照可在 Linux 和 Windows 上运行。仓库的 Windows 专项脚本仍可单独运行。

## 模式匹配与函数分派

`--suite patterns` 用 Cel MIR、Cel Cranelift JIT 和单调度器 Erlang/OTP 对照 39 个场景。数字键使用 4、8、64、512 个字面量子句，测同等子句数下的稠密键和稀疏键，含全命中、范围外未命中和命中／未命中混合。稀疏键还测范围内空洞。其他用例包含多参数函数头与等价 `case` 的守卫命中、守卫失败和混合路径，字符串命中／未命中／混合、列表前缀、嵌套 Option、元组和列表解构。

每个后端运行三个独立进程轮次，每轮预热两次、正式测量七次，单样本循环 16,384 次。循环包含固定种子输入生成、输入选择、分派和校验和累加。空洞用例的输入生成还包括一次范围内取模。列表和嵌套夹具在循环前按种子构造，构造时间包含在单样本内。各轮用独立的 JavaScript 校验值核对所有输出。若 JIT 无法进入指定后端，原因写入 `summary.json`。

`pattern-matching/samples.jsonl` 保留逐轮数据，`summary.csv` 报告每操作耗时，`ratios.csv` 用同轮中位数计算倍数并保留各轮范围。`numerator / denominator` 大于 1 表示分子路径耗时更高。`--quick` 用于核验结果和入口。

## 单节点 Actor：多发送者打同一个邮箱

在 Linux 从仓库根目录运行，需要 Python 3、Cargo 和 Erlang/OTP 29。默认取 9 轮正式结果的中位数，可用 `--otp-bin` 指定 OTP 29 的 `bin` 目录。先编译 Cel Release 和 Erlang fixture，再按轮换顺序逐个进程运行；第 0 轮是预检，不计入汇总。

```bash
# 8→1，80 万条本地标量 send；分别对照 BEAM on_heap / off_heap
python3 tests/performance/actor-hot-room.py --queue both --output target/room-bulk.jsonl

# 同一场景加一个轻量请求，单独测饱和时的 Ping 延迟
python3 tests/performance/actor-hot-room.py --ping --output target/room-ping.jsonl

# 每个发送者每 5 ms 发 1,250 条，8 个发送者的计划速率是 200 万条/秒
python3 tests/performance/actor-hot-room.py --pace-chunk 1250 --output target/room-paced.jsonl
```

[Cel fixture](../../src/cel-eval/examples/actor_hot_room.rs) 和 [Erlang fixture](erlang/actor_hot_room.erl) 在发送完毕与房间收齐两个时点分别计时。每个发送者最后发自己的结束标记；只有房间收齐标记、且累计值等于总消息数才算完成。吞吐用收齐耗时计算。Cel 宿主观察者读取独立计数，不向被测邮箱插入查询；完成观测不等于 Actor 内的精确处理时间。

JSONL 保存工具链、提交、逐轮吞吐、发送/收齐耗时和探针原始数据。饱和 Ping 是每次等回复再发下一次，探针样本少时不要用 P99 推断生产表现。固定速率 Ping 从计划时间计起，另记发送迟到；若两边迟到差异明显，就不是实际到达速率完全一致的对照。这里只测单节点本地标量单向发送，不代表跨节点 RPC；本地单次标量 RPC 另用 `actor_bench --local-only 1`，与 `compare_erlang:local/0`、`compare_gen_server:local/0` 对照。

## Web Observer

交互验收使用 [Observer 验收台](../../examples/observer-lab/README.md)。一键启动真实 Actor、监督树、共享表、网络连接和验收终端，也可切换压力档。

从仓库根目录运行。参数依次为真实 Actor 数和 Set 行数。程序分别报告 Actor 翻页和并发覆盖写入期间的 Set 翻页 P50、P99，以及遇锁次数。

```powershell
cargo run --release --locked -p cel-eval --example observer_scale -- 10000 1000000
```

浏览器回归会生成应用包，实际打开 Chrome 或 Edge，验证 WebSocket 101 握手、九个页签、当前页采样、Actor 详情、表行翻页和暂停。两个可执行文件路径之后可指定表行数，例如追加 `1000000`，默认 111。应用默认在写入数据后调用 `observer:start(0)` 开启监控。在行数之后追加 `cli` 可验证 `--observer` 启动方式。临时包及独立浏览器配置放在仓库 `target/tmp` 下，结束时清理。

```powershell
cargo build --locked -p cel
node tests/performance/observer-browser.mjs target/debug/cel.exe "C:/Program Files/Google/Chrome/Application/chrome.exe"
```

## 共享表和定时器

Windows 上使用 PowerShell 7 和仓库的 Rust 工具链。默认跑一轮快速检查，首次执行会编译 Release，后续复用仓库 `target/release`。清空 `target` 后用同一条命令即可重新构建。

```powershell
pwsh -NoProfile -File tests/performance/run-table-timer.ps1
pwsh -NoProfile -File tests/performance/run-table-timer.ps1 -Suite Tables -Full
pwsh -NoProfile -File tests/performance/run-table-timer.ps1 -Suite Timers -Full
```

| 场景 | 快速检查 | 完整压测（默认三轮，可用 `-Trials 1` 改为一轮） |
| --- | --- | --- |
| [7 种表的原生 Actor 增删查改](tables/table_scale.rs) | 每表 1,024 条，1 和 8 个 Actor | 每表 10 万、100 万、1,000 万条，1 和 8 个 Actor，记录各阶段吞吐、工作集和采样峰值 |
| [6 种表的 .cer Actor 增删查改](tables/managed_table_crud.rs) | 每表 1,024 条，1 和 8 个 Actor | 每表 10 万条，验证插入、读回、修改、复查、删除和表长 |
| [普通表批量容量验收](tables/managed_table_scale.cer)和 [Bag 热键](tables/ets_table_bench.rs) | 1,024 条 | 普通表写入 1,000 万条，核对表长、首中末值和清表。Bag 在同一个键下逐个删除 2 万个值 |
| [ETS 微基准](tables/ets_table_bench.rs)和 [Redis 风格微基准](tables/redis_table_bench.rs) | 各跑一轮固定负载 | 每轮记录扫描、计数器、TTL 写入、LRU 淘汰、ZSet 排名等操作耗时 |
| [定时器](timers/timer_scale.rs) | 每场景 1,024 个，覆盖相同到期时间、并发注册和宿主取消 | 每场景 100 万个，增加分散到期、真实时钟到期洪峰、宿主回调洪峰、反复注册和取消，记录 CPU、工作集与延迟 |

每次运行的原始结果保存在 `artifacts/performance/<运行编号>/`。工作集以字节计，`mops` 表示每秒百万次操作。每个场景独立启动进程，断言或构建失败时脚本返回错误。用 `-ResultsRoot` 可指定结果目录。编译和链接的临时文件放在仓库的 `target/tmp`。

只测指定表、规模、定时器场景或单个语言入口时，可直接运行下列命令。在 PowerShell 7 会话中直接调用脚本即可传入数组。

```powershell
./tests/performance/table-scale-windows.ps1 -Tables set,cache -Counts 100000,1000000 -Actors 1,8 -Trials 1
./tests/performance/timer-scale-windows.ps1 -Workloads spread -Count 1000000 -IdleMs 10000 -Trials 1
cargo run --locked --release -p cel-eval --example managed_table_crud -- set --count 100000 --actors 8
cargo run --locked --release -p cel-eval --example managed_table_scale -- --count 10000000
```

### 普通 Set 的语言层读取分解

在 PowerShell 7 中运行。默认使用 10 万个不同键、1 和 8 个 Actor、每种配置三个新进程。每个 Actor 负责一段连续独立键。每条调用均等待回复并校验处理行数。

```powershell
./tests/performance/set-read-windows.ps1
./tests/performance/set-read-windows.ps1 -Confirm -Count 1000000 -Trials 1
```

四组读测量分别为空消息往返（P50、P99）、8 字节大端构造与解码、预构造键向量的逐条命中检查，以及每消息 1、8、64 行的完整读取和解码校验。预构造键向量在计时前生成，消息传参和 VM 处理向量的时间计入结果。另测每消息 64 行的更新，计时后逐行复查更新值和表长。`-Confirm` 在大规模下只计完整读取和更新。`-BaselineExe` 可传入旧版支持 `read-path` 的可执行文件，逐轮交换前后版顺序。结果写到 `artifacts/performance/set-read-*/samples.jsonl`。[实测结果](tables/history/2026-12-02/set-read.md)

### 与 Erlang/OTP ETS 对照

Windows 上安装有 `erl` 和 `erlc` 的 Erlang/OTP 27+ 后，`Compare` 会依次启动两个运行时。每种配置各用一个新进程，同一轮内交替安排先后顺序。机器缺少对应 OTP 工具链时，同一个入口会运行 cel 的测试，并在结果中留空 ETS 列。已启动的基准发生编译错误、断言失败或采样异常时会报错退出。

```powershell
# 快速检查，包含跨进程内存采样和双方结果校验
pwsh -NoProfile -File tests/performance/run-table-timer.ps1 -Suite Compare
# 跑一次 10 万、100 万、1,000 万条原生表，两端各用 1 和 8 个 Actor
pwsh -NoProfile -File tests/performance/run-table-timer.ps1 -Suite Compare -Full -Trials 1
# 在 PowerShell 会话中指定规模；语言层每条消息处理最多 64 行
./tests/performance/ets-comparison-windows.ps1 -Counts 100000,1000000 -Actors 1,8 -ManagedCount 100000 -HotCount 20000 -Trials 3
# 专测原生 OrderedSet 和语言层 Actor Set，两端执行相同的 CRUD 和复查
./tests/performance/ets-comparison-windows.ps1 -OrderedAndActorSet -Counts 1000000,10000000 -ManagedCount 100000 -Trials 3
# 只测普通 Actor Set。如需用退出码验收读、插入和覆盖写均超过 ETS，追加 -RequireFaster。
./tests/performance/ets-comparison-windows.ps1 -ActorSetOnly -ManagedCount 100000 -Actors 1,8 -Trials 5
```

| 结果中的模式 | 两端实际执行的工作 |
| --- | --- |
| `native` | cel 原生 Actor 与 Erlang 进程各处理一段互不重叠的数据，每个阶段每个工作者收一条消息。二进制 set、ordered_set、bag、duplicate_bag 使用 8 字节大端值。Bag 每键最多 8 个对象，更新时先删除指定旧对象再插入新对象。读阶段 cel 调用 `contains`，ETS 用 `lookup` 加 `lists:member` 检验同一个对象。 |
| `managed` | 编译的 cel `.cer` 处理函数与 Erlang 消息处理函数都按 64 行分批，同一工作者同时只有一条待回复请求，每条消息解析一次具名表。校验完整值和每阶段表长，包含语言执行和消息往返耗时。 |
| `typed` 和 `cache-plain` 表 | 原生 `u64` 键值与 ETS 整数 set 对照，更新后的 64 位补码值在 BEAM 中可能占用大整数。CacheTable 关闭 TTL，容量容纳全部记录，只比较普通增删查改。 |
| `batch`、`hot`、`ops` | 两端分别测每消息最多 256 条的批量插入、同一 Bag 键下逐个删除、单键原子计数、每页 256 条的遍历、有序首行与后继遍历、Bag 整组读取和相同对象重复插入。Bag 整组读取以每秒查询次数计，其他操作以每秒处理对象数计。 |
| cel 独立项目 | 原生 `cache` 带 TTL，`zset` 包含按分数更新。单独的 Redis 风格微基准还记录实际 LRU 淘汰和排名查询。这些列只报告 cel 自身成绩。 |

跨进程比较使用双方的满表工作集减去空表工作集，原始记录另存 ETS 自身的分配字节数。计时排除进程启动、内存采样和阶段间表长检查。ETS 在单工作者时使用默认并发设置，多工作者时使用 `read_concurrency=true` 和 `write_concurrency=auto`，普通 BEAM 调度器数与 cel 工作者数相同。[Erlang ETS 选项](https://www.erlang.org/doc/apps/stdlib/ets.html#new/2)

结果保存在 `artifacts/performance/ets-<运行编号>/`。查看 `comparison.csv` 中每个阶段的中位吞吐和内存，`ratio_cel_to_ets` 大于 1 表示该阶段 cel 吞吐较高。`samples.jsonl` 保留每次独立测量，`environment.json` 记录运行时和参数。[普通 Actor Set 最新逐条读写与千万行实测](tables/history/2026-12-02/actor-set.md) · [各表 10 万至 1,000 万条实测与原始数据](tables/history/2026-12-02/README.md) · [对照脚本](ets-comparison-windows.ps1) · [Erlang 工作负载](erlang/ets_compare.erl)

## 其他性能测试

| 场景 | 入口 |
| --- | --- |
| Rust、Erlang、cel、C++、Go 五语言进程内微基准与 `startup` 冷启动对照 | `node tests/performance/four-language/run.cjs` |
| 全容器多尺度矩阵对照（21 类简单标量容器 + 20 类复杂异构 `Term` 容器，Cel vs Erlang/OTP `DsTestSimple` / `DsTest`，自动写入 `ds-simple.jsonl` / `ds-complex.jsonl`） | `node tests/performance/run.cjs --suite containers --quick` |
| 跨语言稳态 TCP Echo 吞吐/RTT 对照（Rust / Go / Erlang / Cel，单连接 RTT + 64 并发连接，逐帧内容校验） | `node tests/performance/run.cjs --suite tcp-steady --quick` |
| Cel 自身子系统 QPS 与分阶段编译基准（前端 parse/prepare/compile、稳态 `std::fs`、HTTP/1.1 keep-alive/短连接、2 节点分布式 RPC） | `node tests/performance/run.cjs --suite cel-self --quick` |
| Cel 规模退化验收套件（目录累计 spawn、mass exit pg A/B、idle RSS、OrderedMap CoW 斜率、Cache 字节淘汰、WalkCache、DuplicateBag、正则 LRU、时间轮） | `node tests/performance/run.cjs --suite scale --quick` |
| 普通 VM 启用取消和截止时间时的吞吐量与实际取消延迟 | `cargo run --release --locked -p cel-eval --example vm_control_bench` |
| 常驻 Actor 中的 VM、签名原生和 Erlang 延迟 | `pwsh -File tests/performance/hosted/run-windows.ps1` |
| 单节点和节点间 Actor 请求、TCP、延迟与吞吐 | `pwsh -File tests/performance/node-performance-windows.ps1` |
| cel / Rust / Erlang 计数器与 TCP 工作负载 | `pwsh -File tests/performance/language-performance-comparison.ps1` |
| cel / Rust / Erlang 集合遍历、构建和求和 | `pwsh -File tests/performance/collection-comparison-windows.ps1` |
| 两份构建交替 A/B | `pwsh -File tests/performance/actor-handoff-ab.ps1 -BeforeExecutable OLD -AfterExecutable NEW` |
| 同一 Handler 的普通 JIT、可恢复 JIT、256 步 Actor、Tokio 和 Erlang | [测试说明、重跑命令和逐请求原始数据](handler-jit/README.md) |
| Actor 等待策略对照 | `pwsh -File tests/performance/actor-wait-comparison.ps1 -OutputDirectory target/actor-wait` |
| 10 万 Actor 多载荷并发调度与内存统计（含 Erlang 对照） | `cargo run --release --locked -p cel-eval --example actor_scale_bench -- --workers 4 --actors 100000` |
| P0/P2：内部 `send` 洪峰、100 万 Actor 密度、5,000 深度精确 `Ref` 与 200 持表者崩溃风暴（含 Erlang 对照） | `cargo run --release --locked -p cel-eval --example p0_p2_bench -- --workers 4 --million 1000000` |
| P1：满载重计算公平抢占 P99 与 64 KiB / 256 KiB 大载荷跨 Actor 移交（含 Erlang 对照） | `cargo run --release --locked -p cel-eval --example p1_bench -- --workers 4` |

跑分程序位于 [cel-eval 的 Actor 基准](../../src/cel-eval/examples/actor_bench.rs)、[cel-distributed 的网络基准](../../src/cel-distributed/examples/)和 [Erlang 对照源码](erlang/)。脚本支持调整预热、测量时长和重复次数。比较时保持这些设置和工作负载一致，并保留脚本输出的版本、协议配置和原始数据。历史样本保存在 [measure/history](measure/history/)。

## 五语言基准（含 Go 参照）

入口构建 Rust、Erlang、cel、C++ 与 Go 的实现，并依次运行，避免不同运行时互相争用 CPU。Linux 和 Windows 上需要 Node.js、Cargo、`rustc`、`erl`、`erlc` 和带链接工具链的 `clang++`；若安装 Go 工具链则自动启用第五列 `go_us`（缺失时自动跳过并打印一次提示，传 `--require-go` 可改为强制失败）。可用 `CXX` 指定兼容 Clang/GCC 命令行的 C++ 编译器。Rust 使用 `-O` 和 ThinLTO，C++ 使用 C++20 `-O3`，Go 使用 `go build -trimpath`（不开 `-race`、`GOGC` 默认，固定 `GOMAXPROCS=1`，仅作外部参照列不设门禁），cel 的进程内测试由 Release VM 执行 `.cer`，冷启动场景（`startup`）走 `cel run`。Erlang 进程内测试使用单调度器。

```powershell
node tests/performance/four-language/run.cjs
node tests/performance/four-language/run.cjs --quick
node tests/performance/four-language/run.cjs
node tests/performance/four-language/run.cjs --list
node tests/performance/four-language/run.cjs --group operators --group branches --group binary
node tests/performance/four-language/run.cjs --case indexed_update --case map_updates --seed 83
node tests/performance/four-language/run.cjs --baseline target/four-language-previous
```

| 计时口径 | 场景 | 同一份工作定义 |
| --- | --- | --- |
| 进程内 | `--group operators` | 整数加减乘除和余数、按位与/或/异或/取反、左右移位、六种关系比较、短路与/或及取反、浮点四则/取负/比较分别计时 |
| 进程内 | `--group branches` | 高可预测、交替和混合条件分支、条件链、字面量 case、带 guard 的 case、Option 解构和多子句分派 |
| 进程内 | `--group binary` | 协议包匹配、混合段构造、逐字节追加和 4 字节块追加 |
| 进程内 | `integer_branch`、`float_accumulate` | 有数据依赖的整数分支，以及浮点累加和比较 |
| 进程内 | `insertion_sort`、`binary_search` | 插入排序的完整有序结果，以及二分查找的命中和未命中 |
| 进程内 | `filter_map`、`indexed_update`、`map_updates` | 构建和筛选集合、对每个下标更新一次、Map 插入/覆盖/删除/查找 |
| 进程内 | `text_search`、`records_result`、`binary_roundtrip` | ASCII 拼接与搜索、记录分配与 `Result` 成功/失败、16 位大端编码解码 |
| 进程内 | `recursion`、`alloc_churn` | 朴素递归的调用总数（浅深度），以及分批创建、遍历、丢弃记录对象的分配压力 |
| 进程内 | `list_recursion`、`bitmix` | 递归堆类型的构建与求和，32 位混合运算加字节缓冲扫描 |
| 进程内 | `ok_path`、`error_path` | 同一校验函数在全成功与半数失败下的成本差，两侧计算量相同 |
| 进程冷启动（非稳态运行） | `startup` | 启动新进程、返回 42、退出（含进程创建与退出开销，不代表稳态运行性能；稳态前端/文件 I/O/TCP 分别见 `cel-self` 与 `tcp-steady`） |

进程内场景使用同一组规模、起始种子和每轮调用数。计时包含场景内的数据构建、计算和结果摘要，并由驱动用参考算法校验每一轮摘要。各语言使用自己的容器，例如 Rust/C++ 的动态数组和哈希表、Erlang 的 `array` 与 `maps`、cel 的 `Vec` 与 `Map`，所以集合结果同时反映实现和容器。冷启动场景（`startup`）计时包含进程创建、运行和退出；稳态文件 I/O、HTTP/RPC 与 TCP 基准已分别拆入 `cel-self` 与 `tcp-steady` 套件。

独立运算符和分支用例每次调用执行 1,024、8,192 或 32,768 次迭代。每组输入生成与校验口径保持一致，记录的耗时包含循环、更新输入及累积校验值的成本。编译器可以采用等效的无分支指令或向量化实现。

二进制用例每次处理 128、512 或 2,048 个包或追加操作。匹配用例先构建四个输入包，循环交替处理两个有效包和两个无效包，后者分别使用错误的类型字节和长度字段。构造用例混合固定字节、16 位小端字段和二进制段。两种追加用例分别构建每次增长 1 字节和 4 字节的缓冲，最后校验完整字节摘要。Rust/C++ 使用各自的动态字节缓冲，Cel/Erlang 使用二进制段语法。四个新二进制用例走 VM、Erlang、Rust 和 C++，其 Cel LLVM 列留空。

默认每个进程内场景三档规模，每档预热 2 轮、测量 7 轮、每轮 16 次调用。`--quick` 跑各场景的最小档，预热 1 轮、测量 3 轮。`--case` 和 `--group` 可重复传入，选择结果取并集。`--batch`、`--warmup`、`--samples` 和 `--seed` 可覆盖相应参数。端到端场景每轮启动一次进程。至少 20 轮输出 p95，至少 100 轮输出 p99，均针对测量轮次。

结果保存在 `target/four-language-*`。`comparison.csv` 按场景并排给出五种实现（Rust / Erlang / cel / C++ / Go）的中位数，`samples.csv` 保留每轮原始计时和校验值，`summary.csv` 汇总范围、每单位开销及 cel 的燃料和逻辑内存峰值，`environment.json` 记录工具、机器、种子及文件哈希。[多语言实现与驱动](four-language/)

`--with-native` 给支持原生后端的进程内场景增加 `cel_native_us`。它把同一个 `.cer` 内核库用 LLVM 和 `-O3` 编译，再与 C++ 共用计时驱动和同一批种子。该列测量的是编译完成后的原生函数调用。端到端场景继续按原来的 CLI 与进程口径测量。内核库用到 `Heap` 等原生原语时，驱动构建并链接 Release 值运行库。可用 `CEL_VALUE_RUNTIME_LIBRARY` 显式指定旧库，复现历史配置。`environment.json` 保存实际链接的静态库路径及哈希。`list_recursion` 的运行时间包含 Heap 载荷的编解码，比较历史结果时需核对运行库的构建配置。

`list_recursion` 每轮构建并遍历一条 64 节点的链，重复 `n / 64 + 1` 轮（整数除法）。例如 2,048 档实际创建 2,112 个节点。该组规模改变的是建链次数，测量链长增长时的开销需要单独改变链长。

`Heap` 用于跨边界自包含的便携堆节点：独立 AOT 与解释器均默认启用进程内惰性节点（$O(1)$ 打包/解包，跨 wire/JSON/边界时按需递归物化为逐字节一致的 28 字节头 + 128 位摘要便携格式；可用 `CEL_HEAP_FAST=0` 关闭 AOT 惰性路径做对照）。进程内高频递归数据结构（链表、树、AST）推荐优先使用 `Owned<T>`（见 `owned_recursion`，AOT 性能与 Rust/C++ 同档）。

`--baseline DIR` 读取上一轮目录里的 `comparison.csv`，写出 `comparison-delta.csv`，并打印变化超过 5% 的格子，用于确认一次优化的收益没有被其他场景的退化抵消。

编译参数对齐：Rust 用 `-C target-cpu=native`，C++ 与 cel 原生路径共用 `-march=native`，都关闭浮点收缩（`-ffp-contract=off`）；Go 使用 `go build -trimpath`。

`startup` 返回 42，衡量"启动新进程到返回结果退出"的冷启动总成本（含 cel CLI 进程启动与最小脚本解析，不宜按稳态计算性能解读）；更细粒度的前端 `parse / prepare / compile` 分阶段耗时见 `--suite cel-self` 中的 `cel_frontend_bench`。

已知限制：峰值内存目前只采集 cel 的 VM 逻辑字节（`vm_peak_logical_bytes`），尚未采集各语言的 RSS 峰值；进程内场景不覆盖消息传递成本，Actor 的请求延迟与吞吐见常驻 Actor 基准。内核源码里逻辑运算符写 `andalso` / `orelse`，位运算写 `band` / `bor` / `bxor` / `bsl` / `bsr` / `bnot`。

## 普通 VM 字节码与调用帧

字节码覆盖 bool、i64、u64、f32、f64、分支、普通调用、标量打印和聚合读写。算术指令占 8 字节。加载时解析常量、分支目标和传参槽位。常规运行对支持的入口使用连续帧。执行器在 span 之间处理分支和标量 Phi，遇到调用、构造、打印或需要移动聚合值的 Phi 时回到外层。

字段读、变体判断、序列长度、序列取元素和 sum 取值可按静态类型编成 span 内指令，直接读取寄存器槽。普通字节码 VM 在预算宽裕时预检最多 32 个 span。启用取消或 deadline 时，执行器累计跨帧执行步数，在达到检查间隔后的下一批边界检查，打印和需要复制聚合值的操作也会先检查。预算紧张时逐 span 检查，用整个 span 作为最小计费单位。故障所在 span 的计数可以包含未执行的指令，逻辑内存峰值也可以包含为整批预留的临时空间。含不支持的指令或调用目标的入口在执行前选择 MIR 路径。

普通字节码把含一至四个 `i64`、`u64`、`bool`、`f32` 或 `f64` 字段的 struct 内联到寄存器槽，`Vec<Struct>` 使用连续的 32 字节记录。追加时可移动的向量复用原有缓冲，快照保留自己的内容。一次执行最多缓存一个已释放的记录缓冲，上限 64 KiB，内存紧张时释放。宿主边界按需转换为公共 `Value`。长记录向量的复制和边界转换分批检查取消与 deadline。

四语言运行后可用 `node tests/performance/four-language/vm-engines.cjs <结果目录>` 复测。用同一份 `kernels.cer` 交替跑 MIR、独立帧字节码和连续帧字节码，另跑 Erlang。每种方式取 20 个正式样本的中位数，校验结果摘要，并记录各自的 ATP 和逻辑内存峰值。两种字节码方式共用执行器和计量逻辑。脚本要求测试入口实际进入字节码。

## 普通 VM 的取消与截止时间

`cargo run --release --locked -p cel-eval --example vm_control_bench` 在同一进程中交替测量三种配置。分别关闭控制选项、设置始终为 `false` 的取消标志、设置足够远的 deadline。每种配置预热 2 轮，取 9 轮中位数，并核对返回值、输出、燃料、步数和逻辑内存。

取消延迟用独立线程给正在执行的标量循环设置取消标志，从发送标志计时到 VM 返回 `E_CANCELLED`。报告 100 次有效样本的 p50、p95、p99 和最大值，同时核对取消前输出。样本受操作系统调度影响，单个 Rust 集合原语的取消延迟需要另测。

## 常驻 Actor 基准

Windows 脚本以单个 Actor、一条在途请求测量整数分支 Handler。cel 分别使用 VM、签名 stackless 原生和签名同步原生 Handler，Erlang 使用常驻进程与邮箱。每条回复和完成计数都会校验。两条原生路径都会切换到第二个签名版本，检查同一个 Actor 地址、累积状态及切换前提交的回复。

```powershell
pwsh -File tests/performance/hosted/run-windows.ps1 -SkipSync -Items 8192 -Calls 1024
```

在 PowerShell 中可对同一批签名包比较调度片大小。`-BeforeStackless` 接收上一轮的结果目录，从中加载原来的 `worker-v1.arb` 和 `worker-v2.arb`，使用同一个宿主复测。

```powershell
& ./tests/performance/hosted/run-windows.ps1 -SchedulerBudgets 16,256,16384 `
    -BeforeStackless target/hosted-previous
```

CSV 的 `scheduler_budget` 列记录解释和 stackless 路径每个调度片最多可执行的 MIR 步数，默认 16。同步原生和 Erlang 的行留空。运行日志提供每次请求实际使用的调度片数。

结果包含请求速率、p50、p95 和 p99。编译和进程启动在计时区间之外。Erlang 时钟信息随结果保存，在单次延迟接近时钟分辨率时，优先比较整批请求的速率。这个用例用于测量实际托管路径的单 Actor 成本。高并发、网络流量和生产尾延迟需要另外加压验证。

对计算密集型 stackless Actor，可用 `CooperativeVmActor::set_native_slice_budget` 单独配置步数，上限为创建 Actor 时指定的 `quantum`。传入 `None` 恢复调度器预算。下面的命令固定调度器预算，比较四档原生步数，其中 0 代表沿用调度器预算。

```powershell
& ./tests/performance/hosted/run-windows.ps1 -SchedulerBudgets 16 -NativeSliceBudgets 0,256,1024,16384
```

`native-slices.csv` 记录单 Actor 吞吐和往返延迟。`mixed-slices.csv` 用一个工作线程运行两个计算 Actor 和一个短消息 Actor。每轮向两个计算 Actor 各发一条请求，观测到第一个开始执行后发送短消息，从发送前计时到短消息 Handler 入口，记录 p50、p95、p99 和长请求吞吐。

## 集合回归基准

三种实现读取 512、2,048 和 8,192 个连续整数，保留偶数并计算 `x * 3 + 1`。生成集合的两种写法分别为推导式（Rust 用迭代器链）和手写循环（Erlang 用尾递归和反转结果）。另测只求和的遍历。各实现都核对输出元素的顺序和值，求和基准核对总和。[.cer 工作负载](collections/workload.cer) · [Rust](collections/rust_bench.rs) · [Erlang](erlang/collection_compare.erl)

cel 有两条测量路径。普通 Typed MIR VM 使用发行版分配器，计时包含入口参数验证与复制。LLVM 原生路径由 Clang 以 `-O2` 构建，计时只包括内核调用。Rust 用优化的原生程序和 `Vec<u64>`，Erlang 用单调度器和链表。各实现都在计时前准备输入并预热，报告 7 轮的中位数。Rust 和 Erlang 每轮聚合 2,000 次调用，结果释放或垃圾回收计入各自运行成本。两条 cel 路径每轮计时一次执行，结果核对和调用方释放在计时后。耗时比较针对同样的业务操作和各语言常用容器，燃料仅用于 VM 的版本间回归。

脚本需要 `clang`、`erl` 和 `erlc`，将原始 CSV、汇总、工具版本以及 `cel-bench.exe`、`cel-native-bench.exe` 保存到 `target/collection-comparison-*`。保留这两个可执行文件即可在下一次测量时重跑基线。

```powershell
pwsh -File tests/performance/collection-comparison-windows.ps1 `
    -BeforeExecutable target/previous/cel-bench.exe `
```

## 百万 Actor 并发调度与 Erlang OTP 对照（P0 / P1 / P2）

用于验证单 VM 一套 Actor 系统、无全局 STW `Shared GC`、无锁 MPSC 直投邮箱、可复用快速直投帧与写时复制 `SharedBytes`（Refc Binary）在高并发与百万 Actor 密度下的真实表现，并与 Erlang OTP 做**同调度宽度**的对照。

> **2026-11-28 复核：本文件早先发布的 P0/P1/P2 对照表已作废。** 那份数据有三处硬伤：
> 1. Erlang 侧按默认 scheduler 数（本机 32）运行，却与 4 个 worker 的 VM 并列，宽度不对等；
> 2. `P1-2` 的 `4,882,812 ops/s` 在 64 KiB 与 256 KiB 上完全相同，折算 297 GB/s，不可能是实测值；
> 3. `P1-1` 的 Erlang 侧 P50/P95/P99 全等于 `102.400 µs` —— 那是本机 OTP 29（ERTS 17.0）在 Windows 上 `monotonic_time(nanosecond)` 的量化步长，不是延迟。
>
> 两个对照程序现在都强制 `+S N:N`、多轮取中位数、并把 `clock_resolution_ns` 打进输出。

### 口径（不遵守就别比）

| 项 | 约定 |
| --- | --- |
| 调度宽度 | cel `--workers N` 必须对应 Erlang `+S N:N`。OTP 默认按核数开 scheduler，不 pin 就是 32 打 4。 |
| 统计量 | 每项多轮取中位数；单轮数字不作为基线。 |
| 时钟分辨率 | 程序启动先测 `clock_resolution_ns`。本轮实测 **102400 ns**，因此 Erlang 侧任何小于 102.4 µs 的尾延迟都不可分辨。 |
| 内存 | cel 报进程 RSS 增量，Erlang 报 `erlang:memory(total)`。不是同一口径，只能看数量级。 |
| 大载荷"带宽" | refc binary 与 `SharedBytes` 都按引用传递，`payload_rate_mib_s` 是载荷速率而不是拷贝带宽，不能和 memcpy 吞吐相比。 |
| `P0-3` | Erlang 侧是 `self() ! Msg` + 选择性接收，cel 侧是 `RefMailbox` 按精确 `Ref` 领取。语义相近但实现不同源。 |

### 复现命令

```powershell
# 1. P0 + P2：内部 send 洪峰、100 万 Actor 创建/RSS/随机唤醒、5,000 深度精确 Ref、200 持表者崩溃风暴
cargo run --release --locked -p cel-eval --example p0_p2_bench -- --workers 4 --million 1000000
#    P0-1 的负载形状可用 --pairs / --per-pair 调（默认 8 对 × 20,000 条）

# 2. P1：4 线程满载重计算下短 Actor 公平抢占，以及 64 KiB / 256 KiB 大载荷跨 Actor 移交
cargo run --release --locked -p cel-eval --example p1_bench -- --workers 4

# 3. 10 万 Actor 多载荷（标量 / Struct / Binary / Map）并发调度与内存统计
cargo run --release --locked -p cel-eval --example actor_scale_bench -- --workers 4 --actors 100000

# 4. Erlang OTP 同宽对照（需已安装 erlc 与 erl，输出至 target/erl-bench）
New-Item -ItemType Directory -Force target/erl-bench | Out-Null
erlc -o target/erl-bench tests/performance/erlang/p0_p2_compare.erl tests/performance/erlang/p1_compare.erl tests/performance/erlang/scale_compare.erl
erl -noshell +S 4:4 +P 2000000 -pa target/erl-bench -eval "p0_p2_compare:main()."
erl -noshell +S 4:4 -pa target/erl-bench -eval "p1_compare:main()."
erl -noshell +S 4:4 -pa target/erl-bench -eval "scale_compare:main()."
```

### 覆盖场景说明

| 编号 | 场景 | 关注指标 |
| --- | --- | --- |
| `P0-1` | `p0_internal_send_burst` | 8 对 Actor 在 4 工作线程下执行 160,000 条纯内部 `send(target, Sink::Push(1))` 的总吞吐、发送端耗时与单条发送成本 |
| `P0-2` | `p0_million_actors` | 单 VM 连续创建 1,000,000 个真实 Actor 的总耗时、RSS 增量（每 Actor 字节数）及随机唤醒 10,000 个耗时 |
| `P0-3` | `p0_deep_ref_selective` | 5,000 条无关消息积压下按精确 `Ref` 选择性接收 2,000 次的吞吐与 P50/P95/P99 |
| `P1-1` | `p1_preemption_p99` | 8 个重计算 Actor（8,192 步 LCG 循环）打满 4 线程时，独立短 Actor 的 P50/P95/P99 与长请求吞吐 |
| `P1-2` | `p1_large_payload_64k` / `256k` | 4 对 Actor 高频跨边界移交 64 KiB（4,000 次）与 256 KiB（2,000 次）`Binary` 的往返吞吐与 RSS 增量 |
| `P2-1` | `p2_table_crash_storm` | 200 个持表 Actor 并发创建/写表/崩溃回收风暴期间，独立玩家 Actor 的 P50/P95/P99 |

### 实测基线（Windows x86_64，32 核，cel `--workers 4` vs Erlang `+S 4:4`，中位数）

| 场景 | cel VM | Erlang OTP 29 (ERTS 17.0) | 对比 |
| --- | ---: | ---: | --- |
| `P0-1` 1 对 200,000 条 `send`（无竞争） | **2,373,124 msgs/s**（wall 84.3 ms，发送端 66.2 ms，端到端 421 ns/条） | — | 缓存行隔离 + freelist 后收发并行重叠 |
| `P0-1` 内部 16 万条 `send` 洪峰（4 vs `+S 4:4`） | **4,955,678 msgs/s**（wall 32.3 ms，发送端 22.9 ms） | 24,801,587 msgs/s（wall 6.45 ms，发送端 6.35 ms） | Erlang 快 **5.0x** |
| `P0-1` 内部 16 万条 `send` 洪峰（8 vs `+S 8:8`） | **8,102,579 msgs/s**（wall 19.75 ms，发送端 15.2 ms） | 15,782,828 msgs/s（wall 10.14 ms，发送端 9.93 ms） | Erlang 快 **1.95x** |
| `P0-2` 100 万 Actor 创建 | **978.4 ms**（102.2 万/s） | 996.4 ms（100.4 万/s） | cel 略快 |
| `P0-2` 100 万 Actor 内存增量 | **1,110.1 B/个**（Actor 结构 960 B） | 2,664.4 B/个（`erlang:memory(total)`） | cel 省 **58%**（不同口径） |
| `P0-2` 随机唤醒 1 万个 | **9.92 ms** | 13.62 ms | cel 快 **1.37x** |
| `P0-3` 5,000 深度精确 `Ref` | **3,866,976 ~ 3,929,273 ops/s**（P99 0.2 µs） | 3,906,250 ops/s（P50/P95/P99 均 <1 tick） | 同档 |
| `P1-1` 满载重计算下短 Actor | P50 11.1 / P95 20.3 / **P99 26.1 µs** | mean 63.1 µs，max 204.8 µs，P95 102.4 / P99 204.8 µs | Erlang 侧分辨率 102.4 µs，**不可比** |
| `P1-2` 64 KiB 跨 Actor | **160,969 ops/s**（**6.21 µs/往返**） | 5,425,347 ops/s（0.184 µs/往返） | Erlang 快 **33.7x** *(较 18 µs 提速 3.2x)* |
| `P1-2` 256 KiB 跨 Actor | **149,712 ops/s**（**6.68 µs/往返**） | 4,882,812 ops/s（0.205 µs/往返） | Erlang 快 **32.6x** *(较 18 µs 提速 2.7x)* |
| `P2-1` 200 持表者崩溃风暴 | P50 2.1 / P95 2.7 / **P99 4.0 µs** | 574 ops，P99 = 0 tick | Erlang 量化，**不可比** |

结论要分两块读，不要合成一个"1.00x 基准"：

- **已经领先**：Actor 密度（1.1 KB/个 vs 2.7 KB/个）、百万创建、随机唤醒、精确 `Ref` 领取。
- **明显落后**：`P0-1` 的 5.2x 与 `P1-2` 的 83–96x。`P1-2` 的 64 KiB 与 256 KiB 往返耗时几乎相同（18.2 vs 18.7 µs），说明 O(1) 零拷贝成立，那 18 µs/往返全是 `await` 停泊与跨线程唤醒的固定成本，跟载荷无关。

### 本轮修复（2026-11-28）

`P0-1` 从 **2,787,223 → 4,431,000 msgs/s（+59%）**，其中最大的一项不是微优化，而是修好了一条**从来没生效过的快路径**：

1. **快速直投帧（`FastBurst`）此前永远不可达**（[async_actor.rs](../../src/cel-nested-vm/src/async_actor.rs)）。
   `can_fast_direct()` 要求 `options.shared.is_none()`，而 `Service::attach_local` 必然给 `config.frame.shared` 赋一个配额；同时 `run_direct_fast()` 见到 `options.is_some()` 就直接退回通用队列，而 `send` 又会把发送方的配额继承给消息。两道门槛叠加，等于所有服务 Actor 的直投都走"入队 + 新建帧"的慢路径。
   现在复用帧按消息自己的 options 运行（`Frame::adopt_options`），语义与新建帧一致（同样的配额记帐、同样的 deadline 检查），快路径真正生效。
   *限制*：`can_fast_direct` 仍拒绝带 deadline/cancel 的调用，这类 Actor 继续走通用路径。
2. **邮箱缓存行拆分**（[mpsc_inbox.rs](../../src/cel-nested-vm/src/mpsc_inbox.rs)）：`head/pushed/capacity/closed` 与 `popped/tail/tail_is_stub` 分到两条 64 B 行，`pushed`/`popped` 各自单写者，不再每条消息在收发之间来回抢同一条行。
   *代价*：`ScheduledActor` 从 800 → 896 B（每个 Actor +96 B，百万 Actor 多约 100 MB）。
3. **去掉每条消息的 `Box<Options>`**：`DirectMessage.options` 与 `run_direct_fast` 参数由 `Option<Box<Options>>` 改为内联 `Option<Options>`，省掉每次投递一次 malloc + Arc clone。
4. **`is_direct_send` 去掉 `rsplit_once` + `parse::<u32>()`**：改为有界字节扫描，热路径上每条消息都要跑这个判定。
5. **`schedule_atomic` 稳态短路**：先读一次 relax，已调度就不再付一次 locked CAS。
6. **准入前先把直投积压并入 FIFO**（[scheduled_actor.rs](../../src/cel-nested-vm/src/scheduled_actor.rs) `fold_directs_for_ordering`）。
   快路径按条消费 `direct_inbox`，而普通调用进的是另一个 `queue`；一条 `try_call` 如果赶在直投积压跑完之前被准入，就会插到这些 `send` 前面 —— 对同一发送方而言这是可观察的顺序倒置。现在准入时（已持 `state` 锁、Actor 不可能并发消费）先把 inbox 排空并入 FIFO，保证"先发的 `send` 先执行"。
7. **压测程序自身的两个坑**：`P0-1` 原来只读一次 `Total()` 就断言总和，而不同发送方的消息在 Actor 模型里没有跨源顺序保证，读请求可以插到未跑完的 `send` 积压前面 —— 现在改成轮询到精确值再断言（修好后每个 sink 稳定一次读满，`drain_polls` = 8）；`P0-1` 的 `--pairs/--per-pair` 也从硬编码改为参数，才能复现 worker×pairs 矩阵。
8. **去掉默认配额下的每条 `Options` 克隆 + 编译期分离 `direct_send` 站点**（[scheduled_actor.rs](../../src/cel-nested-vm/src/scheduled_actor.rs)、[async_actor.rs](../../src/cel-nested-vm/src/async_actor.rs)、[resumable_jit.rs](../../src/cel-nested-vm/src/resumable_jit.rs)、[owned_async.rs](../../src/cel-nested-vm/src/owned_async.rs)）：发送方使用与 VM 默认相同 `SharedBudget` 且无 `deadline` 时直接传 `None`，接收方 `FastBurst` 亦免除每条消息的 `adopt_options` 克隆；`resumable_jit` 在编译期将 `direct_send` 绑定为专用站点直调 `Host::direct_send`，消除热路径上的 `is_direct_send` 字符串判定与通用 `before()` 分发。4 核发送端由 `26.1 ms → 19.6 ms`，8 核等宽吞吐提升至 **6.62M msgs/s**（与 Erlang `+S 8:8` 差距缩至 **2.39x**）。

9. **调度器 worker 本地队列优先入队 + `MpscInbox` 64 槽线程本地 freelist + 本地 `request`/`receive` 零 `Driver` 线程直连**（[cel-scheduler/src/lib.rs](../../src/cel-scheduler/src/lib.rs)、[mpsc_inbox.rs](../../src/cel-nested-vm/src/mpsc_inbox.rs)、[vm_actor_bridge.rs](../../src/cel-nested-vm/src/vm_actor_bridge.rs)、[scheduled_actor.rs](../../src/cel-nested-vm/src/scheduled_actor.rs)）：
   - `SchedulerHandle::enqueue` 在 worker 线程内直推本地 FIFO 队列（消除跨核 `Injector` 竞争）；
   - `MpscInbox` 回收 `DataNode` 消除热路径 `malloc`/`free`，8 核 `P0-1` 提升至 **8.10M msgs/s**（与 Erlang OTP 29 `+S 8:8` 差距缩至 **1.95x**）；
   - 本地 `request`/`receive`/`cancel_request` 绕过单线程 `local_actor::Driver` 与 `value_wire` 编解码，由目标完成回调直写调用方 `DirectRefBox` 并本地唤醒，`P1-2` 64 KiB / 256 KiB 往返延迟由 `18~20 µs` 压至 **`6.2~6.7 µs`**（吞吐 **150K~161K ops/s，提速 ~3x**）。

### 已知未解决

- **`P1-2`（83–96x）**：`request`/`receive` 的往返会让 relay Actor 停泊，回复又要经 `local_actor::Driver` 的 `Command::Wake`（`mpsc::SyncSender` + 全局 injector）多跳一次，单次往返固定 ~18 µs。要在同 worker 内直接切换、并让 VM 内部等待者绕过 Driver 通道，属于等待注册表的设计改动，本轮未动。
- **`P0-1` 剩余 5.2x**：单条 `send` 仍有 1 次节点分配、3 次跨核原子、以及 JIT→host 回调与字符串路由解析。下一步是节点 freelist/slab 复用，并把 `(type, handler)` 在编译期编码进 MIR 立即数。
- `cel-nested-vm` 的 `owned_async::control_tests::sibling_helper_invocations_validate_their_own_parameters` 在 `main` 上本来就是失败的（`index_executions >= 36` 断言），与本轮改动无关。
