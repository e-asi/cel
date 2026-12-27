# eGLock 与 eUtils 性能测量迁移

## Cel 锁接口

由长期存活的 Actor 调用 `std_glock:new(stripes)` 创建一次，把返回的 `LockPool` 传给同一运行域里操作这组资源的 Actor。`stripes` 支持 1–4096，并占用该域的 mutex 句柄配额。同一个 `Binary` 键映射到同一锁槽，碰撞键共用一把锁。可以用 `std_table:key` 将业务 Term 编码成键。锁池作用域与原 eGLock 的 BEAM 实例作用域对应，双方的槽数与哈希函数各自独立。

| 用途 | Cel 接口 |
| --- | --- |
| 立即尝试与释放 | `try_lock`、`try_lock_many`、`release`、`release_many` |
| 等待锁 | `lock`、`lock_timeout`、`lock_many`，默认 5 秒，显式上限 24 小时 |
| 查询当前持有者 | `holder`、`holders`，返回域内 Actor ID 或 `None` |
| 自动释放的回调 | `lock_apply`、`lock_apply_many`，回调返回 `Result<T, String>` |
| 加锁读写共享表 | `lock_get`、`txn`，使用 `LockRead`、`LockWrite` 和 `Txn<T>` |

批量获取按锁槽去重。碰到竞争先释放已经取得的槽，再挂起等待，之后在同一总超时内重试。同一回合重复取得已持有的锁会立即返回 `Err`。持有资格属于当前 Handler 回合，回合取消、失败或退出时由运行时清理。`close` 由创建锁池的 Actor 调用。

`LockRead` 支持具体的默认字节值，`std_glock:key` 用于参与加锁但无需访问表的键。`Txn::Keep(value)` 直接返回，`Txn::Write({value, writes})` 按顺序写回，`LockWrite.value = None` 删除记录。写入前检查所有目标均来自本次读集。事务的隔离依赖所有参与者使用同一锁池。表写入途中发生配额或权限错误时，已经完成的写入会保留。

## 计时、内存和对照

- [标准库 `utTc.cer`](../../../stdlib/std/utTc.cer) 可通过 `std_ut_tc:tc` 或 `utTc:tc` 调用。它支持单次计时、带参数回调、重复计时、Actor 并发采样、吞吐量和 P50/P90/P95/P99。`tm` 和 `tmc` 接受显式内存采样函数。`table_bytes` 采样 Cel 共享表的逻辑行载荷。Erlang 的进程内存和 VM 总内存口径由原 `utTc.erl` 保留。输出既可以写终端，也可以经允许的文件 I/O 追加文本。
- `erlang/` 保留 eUtils `measure` 的 56 个原始 Erlang 源文件，包含 `utTc.erl`、数据结构、队列、系统信息和 profiler。依赖第三方 NIF 或 eUtils 其他模块的源例沿用各自的依赖。`erlang/eglock/` 另带原 eGLock、NIF 源码、构建配置和 `tcGL` 自测。
- `run-paired.ps1` 用相同的大小、轮次和四次预热运行双方，按轮交替启动顺序。八个共同负载覆盖向量与 `array`、Map、Set、FIFO、共享表与 ETS、原子量、单键锁和带重复键的批量锁。每条 NDJSON 记录表示一次运行。`batches_per_second` 是每秒完成的批次，一个批次执行 `size` 个项目所定义的操作。

在仓库根目录运行。需要 `pwsh`、`erl` 和 `erlc`。两个锁用例需要 C++20 工具链。Linux 使用 OTP 的 `erl_nif.h` 直接构建 NIF，Windows 使用 `rebar3` 和 `eNpc`。生成的 BEAM、NIF 和构建日志位于 `target/measure-paired`。

```powershell
cargo build --release --locked --bin cel
./tests/performance/measure/run-paired.ps1 -Repetitions 30 -Size 256 -Trials 5 -Output target/measure-paired.ndjson
./target/release/cel test tests/stdlib/glock_test.cer --timeout-ms 15000
./target/release/cel test tests/performance/measure/measure_test.cer --timeout-ms 15000
```

可通过 `-Cases` 选用例、`-Cel` 选二进制、`-Schedulers` 指定 Erlang 调度器数。在支持进程亲和性的环境中，可用 `-CpuMask` 让两个子进程继承同一组 CPU。若短批次的延迟读数为零，增大 `-Size` 再比较百分位。

计时结果以纳秒表示，覆盖回调分派和实际挂起时间。正式采样排除预热与排序。短操作先合并成批次，同机测量空回调可了解本次运行的计时开销。

## 数据结构逐项基准

`src/crud.cer` 按 eUtils `DsTest` 的方式逐项计时。一次样本从空结构开始，依次插入、查询、修改、遍历和删除。各端使用同一组 `1..size` 键，读写和遍历结果均做校验。容器创建、阶段间校验和资源清理位于计时窗口之外。Erlang 逐项测试通过 `os:perf_counter(nanosecond)` 取时，Windows 上也能测短操作。

| `-Cases` | Cel | Erlang | Rust | 阶段与说明 |
| --- | --- | --- | --- | --- |
| `vector` | `Vec` | `array` | `Vec` | 五项。尾部弹出或缩短数组。 |
| `struct` | `Vec<BenchRecord>` | `array` 中的 Erlang record | `Vec<BenchRecord>` | 五项。构造并插入三字段记录、按下标读字段、原位修改值和代数、顺序遍历、从尾部删除记录。C++ 另有 `std::vector<Record>` 对照。 |
| `list` | `List<{key,value}>` | 键值链表 | 单向键值链表 | 五项。按键线性查找、替换和删除。 |
| `map` | `Map` | `maps` | `HashMap` | 五项。覆盖同一批已存在的键。 |
| `set`、`ordset` | `std_sets`、`std_ordsets` | `sets`、`ordsets` | `HashSet`、`BTreeSet` | 增、查、遍历、删。查询成员资格。 |
| `queue` | `std_queue` | `queue` | `VecDeque` | 入队、查看队首、遍历、出队。原 `DsTest` 把出队计入读取。 |
| `stack` | `std_stack` | 链表栈 | `Vec` | 压栈和弹栈。 |
| `table`、`ordered_table` | set / ordered set 共享表 | ETS set / ordered set | `RwLock<HashMap>`、`RwLock<BTreeMap>` | 五项。set 分页扫描，有序表从首条开始逐条取下一笔。 |
| `atomic` | `std_atomic` 句柄组 | `atomics` 数组 | `Vec<AtomicU64>` | 初始化写、读、原子加一、遍历。最多 4096 个槽。 |
| `process_dict` | `std_process_dict` | 进程字典 | 执行上下文持有的局部 `HashMap` | 五项，使用等长 Binary 键值。最多 4096 项。 |

每行 NDJSON 对应一个结构的一个阶段。`wall_ns` 为该阶段各样本耗时之和，`ns_per_item` 和 `items_per_second` 按该阶段处理的元素数量计算。未定义的操作不产生记录。Erlang 特有的 `persistent_term`、`gb_trees` 和外部 NIF 容器保留原始基准入口。

Cel 行同时记录 `backend`、`jit_frames` 和 `metered`。阶段时钟经由托管 Host，执行路径以当次二进制报告的字段为准。一条记录里的 `metered=true` 不能证明热循环实际发生过让出和恢复。通过 [五语言报告生成脚本](../four-language/make-report.cjs) 按需生成的 HTML 报告（默认输出到运行产物目录，不再提交静态 `report.html`）中，标注 `jit_metered=no` 的数据来自未计量的同步内核。

向量和 Map 的热循环放在独立函数内，由外层围绕整个阶段取时钟。扫描共享表和枚举进程字典时，拿到记录后也由独立函数遍历解码。这样能让编译器对容器循环使用专用路径，同时保持原有的 API 访问次数和校验。

`-WithRust` 用 `rustc -O -C target-cpu=native` 构建标准库基线。`-WithCpp` 为 `struct` 增加 C++20 原生基线，可与 `-WithRust` 一起启用。各端预热四次，按轮轮换顺序。Rust 直接访问本地容器，共享表每笔读写获取读写锁，哈希表分页遍历在同一读锁下完成。不同实现的分配、值语义和运行时调用成本都体现在结果中。

```powershell
./tests/performance/measure/run-paired.ps1 -PerOperation -WithRust -Repetitions 24 -Size 64 -Trials 6 -Output target/measure-crud.ndjson
./tests/performance/measure/run-paired.ps1 -PerOperation -Cases list,map,process_dict -Repetitions 10 -Size 32
./tests/performance/measure/run-paired.ps1 -PerOperation -WithRust -WithCpp -Cases struct -Repetitions 24 -Size 1024 -Trials 6 -Output target/struct-crud.ndjson
```

### 登记可复核的 CRUD 基线（T0.6）

用 PowerShell 7.4 或更高版本运行。以下命令关闭小函数内联，登记 vector 和 map 的同版本对照。省略 `-Cases` 可选取全部 12 类。

```powershell
$env:CEL_MIR_INLINE = '0'
$env:CEL_EXPERIMENTAL_ACTOR_NATIVE_JIT = '0'
./tests/performance/measure/register-baseline.ps1 -Directory target/t06-control -Cases vector,map
```

每次使用一个新目录。脚本通过 Cargo 的构建消息定位本次 release 产物，登记提交、相对提交有变动的构建及负载输入的 SHA-256、二进制 SHA-256、工具链、CPU、亲和性和 OTP 调度器数。默认对 64、256、1024 项各跑 6 个独立 trial，每个运行时每轮先预热 4 次，再采 24 个批次。工作负载自带结果断言。

托管 Actor 默认走可恢复帧。只有显式设置 `CEL_EXPERIMENTAL_ACTOR_NATIVE_JIT=1` 才会尝试实验性的整段原生执行和辅助函数直调。该路径在 Actor 循环的计量回归中未通过，仅供专项验证；普通同步函数的原生 JIT 不受这个开关影响。



`phases.ndjson` 保留逐阶段数据。`summary.json` 先在每轮内将各阶段每项耗时相加，再给出跨轮中位数和范围。只有各阶段收齐且复核输入及二进制未变化，`manifest.json` 才会标记为 `complete`。中断的目录可用于诊断，重跑时另选目录。比较候选配置时保持相同用例、规模和硬件设置，按实验要求设置开关；基线数据本身不能说明某项优化的收益。

## 全容器多尺度矩阵基准（`ds_test.cer`，对齐 `DsTestSimple` / `DsTest`）

`src/ds_test.cer` 与 `run-ds-test.cjs` 按 `erlang/DsTestSimple/utSTestDs.erl` 和 `erlang/DsTest/utTestDs.erl` 的口径输出分尺度逐项耗时与内存表（`DsName / V_Num / insert/per / read/per / update/per / for/per / delete/per / termSize`）：默认覆盖 `V_Num = [8, 16, 32, 64, 128, 256, 516, 1024, 2048, 4096, 8192, 16384]`、每尺度采样 `Cnt = 12` 轮并剔除最大与最小值后求截尾均值。

- **简单标量键值矩阵（21 类）**：`SPdDs`、`STupleDs`、`SVecDs`、`SStructDs`、`SListsDs`、`SMapsDs`、`SQueueDs`、`SStackDs`、`SSetsDs`、`SOrdsetsDs`、`SGb_treesDs`、`SEtsSetDs`、`SEtsOrdDs`、`STableSetDs`、`STableOrdDs`、`SBagTableDs`、`SDupBagDs`、`SCacheTblDs`、`SZsetTblDs`、`SPTermDs`、`SAtomicsDs`。
- **复杂异构 `Term` 键值矩阵（`--complex`，20 类）**：使用 `utTestDs:makeK/makeV/makeV2` 同构的整数、元组、嵌套列表、浮点与二进制混合动态键值，覆盖 `PdDs`、`TupleDs`、`VecDs`、`StructDs`、`ListsDs`、`MapsDs`、`QueueDs`、`StackDs`、`SetsDs`、`OrdsetsDs`、`Gb_treesDs`、`EtsSetDs`、`EtsOrdDs`、`TableSetDs`、`TableOrdDs`、`BagTableDs`、`DupBagDs`、`CacheTblDs`、`ZsetTblDs`、`PTermDs`。
- **Erlang 同机对照与全量集成**：传入 `--compare-erlang` 会在简单与复杂两种模式下自动编译运行对应的 Erlang `DsTestSimple` / `DsTest` 模块（补齐 `SStackDs`、`SBagTableDs`、`SDupBagDs`、`SPTermDs`、`SAtomicsDs` 与 `QueueDs`、`StackDs`、`BagTableDs`、`DupBagDs`、`PTermDs` 五阶段完整计时与清理），打印 `erl_ns / cel_ns` 加速比与内存比汇总表；传入 `--jsonl=<FILE>` 输出兼容 `metrics-bridge.cjs` 的标准化 JSONL 指标。统一入口 `node tests/performance/run.cjs --suite containers` 已默认串联执行 `ds-simple` 与 `ds-complex` 并汇总入 `metrics.json`。

```sh
# 完整 12 轮 * 12 尺度矩阵（也可直接在 Cel 代码中调用 ds_test:start()）
node tests/performance/measure/run-ds-test.cjs

# 简单标量与复杂异构 Term 两种模式下与本机 Erlang/OTP 同尺度对照并导出 JSONL
node tests/performance/measure/run-ds-test.cjs --quick --compare-erlang --jsonl=target/ds-simple.jsonl
node tests/performance/measure/run-ds-test.cjs --complex --quick --compare-erlang --jsonl=target/ds-complex.jsonl

# 通过统一性能入口一并执行容器套件（含 CRUD、ds-simple、ds-complex 与 retained-map）
node tests/performance/run.cjs --suite containers --quick

# 打印逐轮明细（--detail）或只跑指定容器（--only）
node tests/performance/measure/run-ds-test.cjs --detail --cnt=5 --sizes=8,64,516 --only=SPdDs,SVecDs,SMapsDs,SEtsSetDs
```
