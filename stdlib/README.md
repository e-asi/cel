# .cer 标准库

模块名就是 `stdlib/std/` 下去掉 `.cer` 的文件名，保留大小写。例如 `math.cer` 声明 `module math.`，`utTc.cer` 声明 `module utTc.`。在单文件、项目或 Shell 中都可以直接调用 `math:clamp(12, 0, 10)`。需要导入时写 `import math;`，在 Shell 中写 `load("math").`。

同名的项目模块优先。已有代码仍可用 `std_math:clamp(...)` 或 `import std.math;` 指定内置模块。库实现中的 `std::` 调用还用于访问运行时原语。使用 `cel doc stdlib/std --out docs/api` 可重新生成 [标准库 API 文档](../docs/api/README.md)。

标准库用文件、网络、时钟、Actor 消息等系统能力构建可复用组件。编写自己的封装时，可查 [.cer 系统原语 API](../docs/runtime-api/system-primitives.md)。运行时负责宿主资源、I/O 和平台差异，宿主集成接口见 [Rust 运行时 API](../docs/runtime-api/README.md)。

| 模块 | 类型 | 公共操作 |
| --- | --- | --- |
| `atomic` | 共享标量 | bool、i64、u64 的顺序一致读写、交换、比较交换及整数加减。[API](../docs/api/atomic.md) |
| `glock` | 同域分槽键锁 | 单键和批量锁、持有者查询、自动释放回调及加锁读写共享表。[迁移与测试](../tests/performance/measure/README.md) |
| `utTc` | 性能测量 | 单次、重复和并发计时、百分位、吞吐量及自定义内存采样。[源码](std/utTc.cer) |
| `table` | 分片共享表 | 单键快照、版本比较更新、计数器、批量读写及 Term 键和值。[API](../docs/api/table.md) |
| `mutex` | 回合互斥 | 有时限等待、尝试获取、显式解锁和回合结束自动释放。[API](../docs/api/mutex.md) |
| `process_dict` | Actor 私有进程字典 | 跨回合查询、写入、删除和枚举 Binary 键值，Actor 退出时释放。[源码](std/process_dict.cer) |
| `math` | 数值工具 | `abs`、`abs_f32`、`abs_f64`、`min`、`max`、`clamp`、`sign`、`is_even`、`is_odd`、`pow`、`gcd`、`lcm` |
| `string` | `String` 工具 | `length`、`is_empty`、`eq`、`concat`、`contains`、`starts_with`、`ends_with`、`find`、`slice`、`repeat`、`join`、`to_bytes`、`from_bytes` |
| `option` | `Option<T>` | `is_some`、`is_none`、`unwrap_or`、`or_else` |
| `result` | `Result<T, E>` | `is_ok`、`is_err`、`unwrap_or`、`ok`、`err` |
| `io` | 标准输出 | `write`、`println`、`write_i64`、`println_i64`、`write_u64`、`println_u64`、`write_bool`、`println_bool` |
| `test` | 测试断言 | `assert_true`、`assert_false`、`assert_eq_i64`、`assert_eq_u64`、`assert_eq_bool`、`assert_eq_str` |
| `json` | `Json` | `parse`、`stringify`、`null`/`bool`/`int`/`uint`/`str`/`array`/`object`、`get`/`at`/`as_*`/`is_null`/`size` |
| `config` | 配置文本 / `Json` | `parse`、`merge`、`get`、`string`、`integer`、`boolean`、`required`、`keys`、`set` |
| `binary` | `Binary` | 长度、索引、安全切片、拼接、UTF-8 与 Hex 编解码 |
| `dns` | DNS | `resolve`、`resolve_timeout` |
| `tcp` | TCP 监听器与连接 | 连接和监听、主动与被动收包、2/4 字节长度帧、行帧、地址查询、TCP_NODELAY 和停机等待。[API](../docs/api/tcp.md) |
| `tls` | TLS 监听器与连接 | `listen`、`connect`、`connect_with_ca` 及各自的超时版本 |
| `http` | HTTP/1.x 报文 | 请求和响应解析、`build_request`、`build_response`、头字段查询、分块编解码 |
| `http2` | HTTP/2 会话 | 明文或 TLS、多路请求与响应、超时与关闭 |
| `http3` | HTTP/3 会话 | QUIC 监听与连接、多路请求与响应、超时与关闭 |
| `ws` | WebSocket 会话 | ws/wss 握手、子协议、文本与二进制消息、Ping/Pong 与关闭 |
| `http1` | HTTP/1.x 连接 | `send_request`、`send_response`、`recv_request_head`、`recv_response_head` |
| `hex` | `Binary` / Hex | `encode`、`decode`、`concat`、`concat_parts` |
| `time` | 时钟与定时 | `sleep_ms`、`monotonic_ms`、`monotonic_us`、`unix_ms` |
| `exception`（`exception`） | 进程内异常与堆栈 | `throw/1`、`raise/2`、`stacktrace/0`（配合四段式 `try ... of ... catch ... after ... end` 与 `defer`）[API](../docs/api/exception.md) |
| `debug`（`debug`） | 调试与堆栈 | `stacktrace`、`print_stacktrace`（含异步 await 链、同步调用链与源码行号） |
| `fs` | 文件 I/O | 限量读取、按偏移读取、写入、追加、大小查询及超时接口。用 `--io-root DIR` 指定文件根目录。[API](../docs/api/fs.md) |
| `fs_watch` | 跨平台文件监听 | 原生内核事件（inotify / FSEvents / ReadDirectoryChangesW / kqueue）与 Docker/NFS 轮询回退、内核级 `.git`/`.svn`/`.idea` 噪声目录剪枝过滤、滑动防抖合并与平台诊断。[API](../docs/api/fs_watch.md) |
| `term`（`term`） | `Term` | 支持各宽度整数和浮点、字符、atom、文本、Binary、列表、元组和 Map。提供构造、查询、按类型提取和 `term_to_binary`、`binary_to_term`、`binary_to_term_with_atoms`。[UCT v1 格式与限制](../docs/language/Term二进制格式.md) |
| `bigint`（`bigint`） | `BigInt` | `from_u64`、`parse`、`format`、`compare`、`add`、`subtract`、`multiply`、`divmod`、`shift_decimal` |
| `decimal`（`decimal`） | `Decimal` | `parse`、`format`、`compare`、`add`、`subtract`、`multiply`、`divide`、`round` |
| `list`（`list`） | `List<T>` | `new`、`cons`、`uncons` |
| `queue`（`queue`） | `Queue<T>` | `new`、`size`、`push`、`pop`，先进先出 |
| `stack`（`stack`） | `Stack<T>` | `new`、`size`、`push`、`pop`，后进先出 |
| `set`（`set`） | `Set<T>` | `new`、`size`、`contains`、`insert`、`remove` |
| `tree`（`tree`） | `Tree<T>` | `new`、`node`、`split`、`size` |
| `gen_server`（`gen_server`） | `CallReply` / `CastReply` / `CallError` | `call/2`、`call/3`、`finish_call`、`default_timeout_ms`、`options`、`reply`、`noreply_call`、`stop_call`、`noreply`、`stop_cast`、`unwrap_call_result` |
| `supervisor`（`supervisor`） | `Strategy` / `Restart` / `SupFlags` / `ChildSpec` | OTP 监督树策略与子规格：`strategy_name`、`restart_name`、`flags`、`default_flags`、`window_ms`、`child_spec`、`permanent_child`、`transient_child`、`temporary_child` |
| `application`（`application`） | `StartType` / `AppStatus` / `AppSpec` | OTP 应用生命周期与环境变量：`spec`、`with_env`、`get_env`、`is_shutdown_requested`、`request_shutdown`、`wait_shutdown`、`args` |
| `distributed`（`distributed`） | `ClusterSnapshot` | 分布式节点集群观测：`self_node`、`peers`、`peer_count`、`is_connected`、`snapshot` |
| `lists`（`lists`） | 纯 `.cer` 序列 | `reverse`、`append`、`concat`、`member`、`nth`、`nthtail`、`sublist`、`last`、`droplast`、`duplicate`、`seq`、`seq_step`、`sum`、`max`、`min`、`delete`、`zip`、`unzip`、`sort`、`usort`、`uniq`、`enumerate`、`join` |
| `maps`（`maps`） | 纯 `.cer` 映射 | `new`、`size`、`is_key`、`find`、`get`、`put`、`remove`、`take`、`keys`、`values`、`to_list`、`from_list`、`merge`、`with`、`without` |
| `proplists`（`proplists`） | 纯 `.cer` 属性列表 | `get_value`、`lookup`、`lookup_all`、`get_all_values`、`get_keys`、`is_defined`、`delete` |
| `sets`（`sets`） | 纯 `.cer` 集合 | `new`、`is_empty`、`size`、`is_element`、`add_element`、`del_element`、`to_list`、`from_list`、`union`、`intersection`、`subtract`、`is_subset`、`is_disjoint` |
| `ordsets`（`ordsets`） | 纯 `.cer` 有序集合 | `new`、`is_empty`、`size`、`is_element`、`add_element`、`del_element`、`from_list`、`to_list`、`union`、`intersection`、`subtract`、`is_subset`、`is_disjoint` |
| `filename`（`filename`） | 纯 `.cer` 路径处理 | `join`、`join_list`、`basename`、`dirname`、`extension`、`rootname`、`split`、`pathtype` |
| `calendar`（`calendar`） | 纯 `.cer` 历法换算 | `is_leap_year`、`last_day_of_the_month`、`valid_date`、`date_to_gregorian_days`、`gregorian_days_to_date`、`day_of_the_week`、`time_to_seconds`、`seconds_to_time`、`datetime_to_gregorian_seconds`、`gregorian_seconds_to_datetime`、`unix_seconds_to_datetime`、`datetime_to_unix_seconds` |
| `uri_string`（`uri_string`） | 纯 `.cer` URI | `percent_encode`、`percent_decode`、`parse`、`recompose`、`compose_query`、`dissect_query` |
| `zlib`（`zlib`） | 原生压缩与校验 | `compress`、`uncompress`、`gzip`、`gunzip`、`zip`、`unzip`、`crc32`、`adler32` |
| `zip`（`zip`） | 原生 ZIP 归档 | `create`、`zip`、`extract`、`unzip`、`list_dir`、`table`、`entry_names`、`contains`、`extract_file`、`extract_text` |
| `base64`（`base64`） | 原生 Base64 | `encode`、`encode_to_string`、`decode`、`decode_to_string`、`encode_url`、`decode_url` |
| `crypto`（`crypto`） | 原生哈希、HMAC、AEAD 与 PBKDF2 | `hash`、`mac`、`hmac`、`hash_equals`、`sha256`、`sha384`、`sha512`、`hmac_sha256`、`crypto_one_time_aead_encrypt`/`decrypt`、`aes_128_gcm_*`、`aes_256_gcm_*`、`chacha20_poly1305_*`、`pbkdf2_hmac` |
| `re`（`re`） | 原生线性时间正则 | `run`、`is_match`、`find_all`、`replace`、`replace_all`、`split` |
| `timer`（`timer`） | 异步定时与时间工具 | `sleep`、`seconds`、`minutes`、`hours`、`hms`、`monotonic_ms`、`monotonic_us`、`unix_ms`、`elapsed_ms`、`elapsed_us`、`deadline_ms`、`remaining_ms`、`is_expired` |
| `rand`（`rand`） | 纯 `.cer` 高速伪随机 | `seed`、`next_u64`、`uniform_n`、`uniform_range`、`chance`、`shuffle`、`pick` |
| `logger`（`logger`） | 纯 `.cer` 分级结构化日志 | `level_*`、`level_name`、`should_log`、`format`、`format_kv`、`log`、`debug`、`info`、`warning`、`error` |
| `pg`（`pg`） | 纯 `.cer` 命名分组 | `new`、`join`、`leave`、`get_members`、`which_groups`、`member_count`、`has_member` |

## 网络

CLI 默认启用网络 I/O，可用 `--no-io` 关闭。网络操作在等待期间挂起当前任务。可以顺序调用 `tcp:listen`、`tcp:accept`，也可以由多个 Actor 在同一监听器上并发等待连接。`accept_or_shutdown` 可配合服务优雅停机。带 `_timeout` 的接口使用毫秒超时，接收操作的字节上限始终显式传入。

字节流用 `recv` 和 `write`。调用 `recv_packet` 或 `send_packet` 时，以 `tcp::Packet::Packet2`、`Packet4` 或 `Line` 指定本次收发方式。`Packet2` 和 `Packet4` 使用与 Erlang `{packet, 2}`、`{packet, 4}` 相同的大端长度前缀。前缀长度不计入正文，收包时会剥离。`Ok(Some(<<>>))` 是一个空包，`Ok(None)` 是正常 EOF 或停机感知接口的停机结果。行模式在发送侧追加 LF，在读取侧去掉 LF。长度和分隔符读取都会保留缓冲区里属于下一次收包的字节。[Erlang `inet` 选项](https://www.erlang.org/doc/apps/kernel/inet.html#t:socket_option/0)

`http` 提供纯报文操作。`http1` 在现有 TCP 或 TLS 连接上收发请求、响应。收头接口读取至 CRLF 空行（默认 256 KiB，与 HTTP 头部默认预算对齐；更大头部可用 `recv_request_head_limited` / `recv_response_head_limited` 指定），剩余正文留在连接中。调用者负责按方法、状态码及消息定界读取正文，也负责连接复用和关闭。异步读写失败后的连接处理沿用现有 socket 运行时语义。HTTP/2 会话使用 `http2`，HTTP/3 会话使用 `http3`，WebSocket 通过 `ws` 完成 HTTP/1.1 Upgrade。TLS 上的 HTTP/2 和 QUIC 上的 HTTP/3 分别协商 h2 和 h3。WebSocket 使用独立的 ws/wss 连接。[HTTP/2](https://www.rfc-editor.org/rfc/rfc9113) · [HTTP/3](https://www.rfc-editor.org/rfc/rfc9114) · [WebSocket](https://www.rfc-editor.org/rfc/rfc6455) · [HTTP/2 上的 WebSocket](https://www.rfc-editor.org/rfc/rfc8441)

控制连接的 Actor 可定义 `on TcpEvent(socket: u64, kind: u64, data: Binary)` 并调用 `tcp:active`、`active_once`、`active_n` 或 `passive`。事件种类 0 为数据，1 为计数耗尽，2 为 EOF，3 为错误（载荷为 UTF-8 说明）。`active_n` 设定新的额度。邮箱满时暂停读取，已有数据按顺序交付。切回被动模式后，在途半包仍可读取。已完成的事件由原控制 Actor 接收，驱动队列排空后才能开始被动读或移交控制权。

## 数值

`abs`、`sign`、`is_even`、`is_odd`、`pow`、`gcd` 和 `lcm` 支持 8 至 128 位的有符号和无符号整数。`min`、`max` 和 `clamp` 也支持浮点数。浮点绝对值使用 `abs_f32` 或 `abs_f64`，两者都将负零转换为正零。

`BigInt` 文本可带 `+` 或 `-`，位数受 VM 资源限额约束。`divmod(a, b)` 返回 `Ok({quotient, remainder})`，商朝零截断，非零余数与被除数同号。`shift_decimal(value, n)` 乘以 10 的 n 次方。两种数值的 `compare` 都返回 `-1`、`0` 或 `1`。

`Decimal` 使用整数系数和 0 至 4096 位小数刻度。加减使用两个输入中较大的刻度，乘法将两者刻度相加。加、减和刻度有效的乘法都精确计算，格式化保留末尾零。`divide(a, b, scale)` 和 `round(value, scale)` 使用调用者指定的结果刻度，遇到正中间的值时舍入到末位为偶数的一侧。`2.345` 保留两位得到 `2.34`，`-2.355` 得到 `-2.36`。刻度越界和除零返回 `Err`。

## 集合

构造空集合时用注解给出元素类型，例如 `queue: queue::Queue<u64> = queue:new();`。队列与栈的 `push` 返回新状态，`pop` 返回 `{新状态, Option<T>}`。队列用两个向量，出队向量为空时批量转移并反转入队向量。Set 的键支持 `i64`、`u64`、`bool`、`String` 和 `atom`。

`List<T>` 支持 `[]`、`[1, 2, 3]` 和 `[head | tail]` 字面量。它和数组、Vec、Slice 共用 `case` 与 `=` 中的方括号模式。`[a, b | tail]` 匹配链表时，`tail` 的类型为 `List<T>`。同名绑定要求值相等，例如 `[a, a]`。`cons(head, tail)` 与 `uncons(list)` 提供返回 `Result` 的构造和读取接口。[方括号序列模式](../docs/language/语言参考.md#方括号序列模式) · [链表字面量](../docs/language/语言参考.md#链表字面量与模式)

`node(value, left, right)` 按给出的顺序保存两棵子树。`split` 读取根和两棵子树，空树返回 `Ok(None)`。

链表尾部和二叉树子树通过 `Heap<T>` 存储。构造与读取会编码或解码子值，并受执行预算和堆值大小限制。传递拥有型实参时，可以用 `clone(value)` 保留原值。

```powershell
cel run examples/data-structures/queue_demo.cer
cel run-project examples/data-structures main --json
cel run-project examples/otp-demo main --json
cel doc stdlib/std --out docs/api --json
```

队列示例按先进先出的顺序出队并输出 `42`。多模块示例返回 `Ok("-0.1500")`，OTP 示例返回 `Ok("otp_ok:mode=prod,strategy=one_for_one")`。[队列示例](../examples/data-structures/queue_demo.cer) · [数据结构示例](../examples/data-structures/main.cer) · [OTP 示例](../examples/otp-demo/src/main.cer) · [API 参考文档](../docs/api/README.md)


## Tier-2 独立业务基础设施标准库（自动发现预编译 `.ccm`）

| 库目录 | 模块门面 | 定位与核心特性 |
| --- | --- | --- |
| `stdlib/eWSrv/` | `eWSrv` | 统一高并发 HTTP/1.1 + HTTPS + HTTP/2 + HTTP/3 (QUIC) + WebSocket + SSE 服务端 |
| `stdlib/eWCli/` | `eWCli` | 统一高并发连接池化 HTTP/1.1 + HTTP/2 + HTTP/3 (QUIC) + WebSocket 客户端 |
| `stdlib/gTimer/` | `gTimer` | 全局多工作协程定时调度器：裸 `TimerRef` 零开销模式 + 防 ABA Token 具名/ID 分片 ETS 托管双模式，`Inline` 同步 FIFO 保序 vs `Spawn` 异步防队头阻塞双执行策略 |
| `stdlib/eLog/` | `eLog` | 高吞吐异步微批轮转日志库：8 级位掩码 `persistent_term` 零分配快拒、常驻句柄 `64 KiB`/`1s` 聚合刷盘与 `error` 级强制 `fsync`、大小 + `$H/$D/$W/$M` 日期双轮转、外部删除自愈、`trunc_size`/`hwm`/`async_threshold`/`flush_threshold` 四重防爆、多 Sink 与动态 `Trace` |
| `stdlib/eNet/` | `eNet` | 四层高并发接入网关库：`cel:schedulers() * 4` 动态原地晋升 TCP / TLS / HAProxy PROXY Protocol (v1 & v2 + TLV/SSL) 接入池、C1M `DirectUdp` `{IP, Port}` 会话自动多路解复用与空闲回收、双栈 CIDR 黑白名单与无锁毫秒令牌桶限流 |
| `stdlib/eSync/` | `eSync` | 免外部子进程（零 `--allow-port`）实时增量热编译、级联热加载、配表热刷与分布式集群两跳 `.ccm` 广播同步引擎：底层将监控后缀、`.git`/`.svn`/`.idea` 剪枝及 `extraDirs` 四策略直推 `std.fs_watch` 内核注册层 |
