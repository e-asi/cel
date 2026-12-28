# Cel 标准库现状与 Erlang/OTP 接口对照

## 当前可用接口

实现基线为优化分支 `opt/actor-runtime-performance-20261129` 的 `5b9f2f68`。原有 65 个模块、894 个导出函数条目。修改后有 **79 个源码模块、1,127 个导出函数条目**。计数来自 `cel doc stdlib/std`，一个名称的不同元数分别计数。由编译器按消息类型展开的 `gen_server:call/2,3` 等入口另见各模块说明。[当前完整 API 索引](api/README.md)

| 用途 | 这次可以直接调用的接口 | 调用时要知道的行为 |
| --- | --- | --- |
| 打印与日志 | `io:format/1,2,3`、`io_lib:format/1,2`、`io:get_line/1`、`io:get_chars/2`、`logger:add_handler/3`、`logger:set_process_metadata/1` | `~p` 展开链表、元组、Map、动态 Term、结构体、枚举和 Tree。另支持 `~P`、`~s`、`~B`、`~~`、`~n`。格式参数支持直接使用带 `?` 的表达式。深度和输出字节受运行时预算限制。`io_lib` 返回 UTF-8 String。[io](api/io.md) · [io_lib](api/io_lib.md) · [logger](api/logger.md) |
| 集合 | `lists:map/filter/foldl/foldr`、`maps:update_with/3,4`、`maps:merge_with/3`、`tree:fold`、`gb_trees`、`queue:split/2` | `lists` 接受 Vec，`list` 接受链表。`gb_trees` 的排序向量使查找为 O(log n)，更新可移动 O(n) 项。[lists](api/lists.md) · [list](api/list.md) · [maps](api/maps.md) · [gb_trees](api/gb_trees.md) |
| 文本与编解码 | `string:split/replace`、`unicode`、`binary:encode_unsigned`、`term:iolist_to_binary`、`re:compile`、`uri_string:resolve`、`calendar:rfc3339_to_system_time` | `string:length/1` 计算 UTF-8 字节，`grapheme_length/1` 计算字素簇。日期支持时区、小数秒和 1970 年以前的值。[string](api/string.md) · [calendar](api/calendar.md) |
| 文件、环境与密码学 | `file:open/read/write/position/sync/close`、`file:list_dir/1`、`fs`、`filelib:wildcard/1`、`os:getenv`、`crypto:hash_init/update/final` | 文件访问以 I/O 根目录为界。宿主环境变量由 CLI 的 `--allow-env` 选入。[file](api/file.md) · [fs](api/fs.md) · [crypto](api/crypto.md) |
| Actor 服务 | `gen_server` 请求与回复、`gen_statem` 状态超时与事件推迟、`sys:get_status`、`supervisor:which_children`、`application:ensure_all_started` | `application:load/1` 登记依赖和启动、停止回调。启动失败时逆序回滚此次启动的应用。[application](api/application.md) · [gen_statem](api/gen_statem.md) |
| 进程组与远程调用 | `pg:join/2,3`、`leave/2,3`、`get_members/1,2`、`get_local_members/1,2`、`monitor/1,2`、`erpc:call/5`、`multicall/5` | pg 的命名作用域共享，重复成员逐次退出，成员 Actor 终止时清除全部记录。跨节点成员身份为 {节点名, 实例号, 本地 ID}，可见节点异步收敛。监视者用 `poll/1` 取通知。RPC 服务端配置可执行函数的白名单。[pg](api/pg.md) · [erpc](api/erpc.md) |
| 表、持久化与配置 | `ets:info/foldl/foldr/match_object/select`、`persistent_term`、`dets`、`disk_log` | `ets:select` 使用 Cel 表过滤表达式和 continuation。`dets` 实现磁盘 Set，`disk_log` 实现追加和按记录号读取，两者使用 Cel 磁盘格式。[ets](api/ets.md) · [dets](api/dets.md) · [disk_log](api/disk_log.md) |
| 网络 | TCP 批帧、`udp:open/send/recv/close`、`http1` 正文与 `http_client:request/1,4` | UDP 保留数据报边界和源地址。HTTP/1 支持定长、chunked、读至 EOF、无正文响应和正文限额。[udp](api/udp.md) · [http_client](api/http_client.md) |

```cer
// 格式串后的外层方括号收集各个待打印的值，可以混合类型。
io:format("list=~p~ntuple=~p~nmap=~p~nterm=~p~ntree=~p~n", [xs, pair, m, t, tree]).
```

一次实际运行输出如下。普通 Map 保留字符串键，Term Map 保留 atom 键，递归树显示左右子树。

```text
list=[7, 9]
tuple={true, 42}
map=#{"count" => 2}
term=#{'id' => 42}
tree=Node({value = 1, left = Node({value = 2, left = Empty, right = Empty}), right = Empty})
```

`pg` 的原调用方需要迁移。用 `pg:start('rooms')` 建立命名作用域，`pg:join('rooms',"lobby",id)` 接收存活的本地 Actor ID。默认作用域使用 `pg:join("lobby",id)`。全局查询返回带节点身份的成员，本地查询返回本节点的 Actor ID。断连、退出及监视溢出的行为见 API 和跨节点集成用例。[迁移用例](../tests/stdlib/rand_logger_pg_test.cer) · [回环和持久化用例](../tests/integration/otp-stdlib.py)

## 本次功能验收

在 Linux x86-64 上通过公开入口运行了以下检查。

| 检查 | 结果 |
| --- | --- |
| `cel test tests/stdlib --json` | 115 项通过。CLI 报告 110 项使用 Cranelift JIT，5 项使用混合后端。 |
| `python3 tests/integration/otp-stdlib.py target/debug/cel` | 13 组通过。包含格式参数错误、文件句柄、分级日志、UDP、6 种 HTTP 正文场景、强制终止后重开磁盘表与日志，以及独立 Cel 节点间的 RPC 和进程组。需要同一构建目录里的 `cel-noded`。 |
| Cel / OTP 29.2 同输入对照 | 9 组输出一致。覆盖格式串、左右折叠、Map 更新和缺键、字符串切分、整数字符串后缀、Unicode 字素簇与大小写折叠、端序、1970 年以前的 RFC 3339、进程组重复加入和逐次退出。 |
| Rust 库测试 | `cel-distributed`、`cel-nested-vm`、`celc-async-mir`、`celc-mir`、`celc-parser`、`celc-project` 共 1,090 项通过，3 项按现有标记跳过。 |

## 逐模块新增接口

本次新增 234 个模块、函数名和元数组合，移除了旧的 `pg:new/0`，净增 233 项。保留名称但改变语义的 `pg:join/3` 等函数见上方迁移说明。下表可以直接点进模块查看每项的类型和注释。

| 模块 | 变更 | 新增函数及元数 |
| --- | --- | --- |
| [application](api/application.md) | 已有模块 | `load/1`、`ensure_all_started/1`、`which_applications/0`、`stop_application/1` |
| [binary](api/binary.md) | 已有模块 | `integer_to_binary/1`、`integer_to_binary/2`、`binary_to_integer/1`、`binary_to_integer/2`、`encode_unsigned/1`、`encode_unsigned/2`、`decode_unsigned/1`、`decode_unsigned/2`、`match/2` |
| [calendar](api/calendar.md) | 已有模块 | `rfc3339_to_system_time/1`、`rfc3339_to_system_time/2`、`system_time_to_rfc3339/2` |
| [crypto](api/crypto.md) | 已有模块 | `strong_rand_bytes/1`、`hash_init/1`、`hash_update/2`、`hash_final/1` |
| [dets](api/dets.md) | 新增模块 | `open_file/2`、`insert/2`、`lookup/2`、`lookup/3`、`delete/2`、`sync/1`、`close/1` |
| [disk_log](api/disk_log.md) | 新增模块 | `open/1`、`log/2`、`read/2`、`read/3`、`sync/1`、`close/1` |
| [erpc](api/erpc.md) | 新增模块 | `start/2`、`call/5`、`multicall/5`、`call_bytes/5` |
| [ets](api/ets.md) | 已有模块 | `foldl/3`、`foldr/3`、`info/1`、`info/2`、`select_rows/2`、`select_rows/3`、`select_rows/1`、`match_object/2`、`matches_object/2`、`is_match_variable/1`、`bind_object/3`、`bind_sequence/3` |
| [file](api/file.md) | 新增模块 | `open/2`、`read/2`、`read_line/1`、`write/2`、`position/2`、`sync/1`、`close/1`、`list_dir/1`、`read_file_info/1`、`make_dir/1`、`del_dir/1`、`rename/2`、`delete/1` |
| [filelib](api/filelib.md) | 新增模块 | `ensure_dir/1`、`is_regular/1`、`is_dir/1`、`wildcard/1` |
| [filename](api/filename.md) | 已有模块 | `absname/1` |
| [fs](api/fs.md) | 已有模块 | `read_file_info/1`、`list_dir/1`、`make_dir/1`、`del_dir/1`、`delete/1`、`rename/2`、`ensure_dir/1`、`is_regular/1`、`is_dir/1` |
| [gb_trees](api/gb_trees.md) | 新增模块 | `empty/0`、`is_empty/1`、`size/1`、`lookup/2`、`enter/3`、`delete/2`、`iterator/1`、`next/1` |
| [gen_statem](api/gen_statem.md) | 新增模块 | `new/1`、`postpone/2`、`next_state/2`、`next_event/1`、`arm_timeout/2`、`timeout_generation/1`、`accepts_timeout/2` |
| [http1](api/http1.md) | 已有模块 | `recv_request/3`、`recv_response/4` |
| [http_client](api/http_client.md) | 新增模块 | `request/1`、`request/4` |
| [io](api/io.md) | 已有模块 | `format/2`、`put_chars/1`、`nl/0`、`format/1`、`get_line/1`、`get_chars/2`、`put_chars/2`、`format/3` |
| [io_lib](api/io_lib.md) | 新增模块 | `format/2`、`format/1` |
| [list](api/list.md) | 已有模块 | `from_vec/1`、`to_vec/1`、`foldl/3`、`foldr/3`、`map/2`、`filter/2` |
| [lists](api/lists.md) | 已有模块 | `map/2`、`filter/2`、`foldl/3`、`foldr/3`、`foreach/2`、`any/2`、`all/2`、`partition/2`、`flatmap/2`、`filtermap/2`、`search/2`、`takewhile/2`、`dropwhile/2`、`sort/2`、`keysort/2`、`length/1` |
| [logger](api/logger.md) | 已有模块 | `debug/2`、`info/2`、`notice/2`、`warning/2`、`error/2`、`debug/1`、`info/1`、`notice/1`、`warning/1`、`error/1`、`set_process_metadata/1`、`get_process_metadata/0`、`add_handler/3`、`remove_handler/1`、`emit/2` |
| [maps](api/maps.md) | 已有模块 | `get/2`、`update/3`、`update_with/3`、`update_with/4`、`merge_with/3`、`map/2`、`filter/2`、`fold/3`、`iterator/1`、`next/1` |
| [math](api/math.md) | 已有模块 | `sin/1`、`sqrt/1`、`log/1` |
| [option](api/option.md) | 已有模块 | `map/2`、`and_then/2` |
| [ordsets](api/ordsets.md) | 已有模块 | `fold/3`、`filter/2` |
| [os](api/os.md) | 新增模块 | `getenv/1`、`getenv/2` |
| [persistent_term](api/persistent_term.md) | 新增模块 | `get/1`、`get/2`、`put/2`、`erase/1` |
| [pg](api/pg.md) | 已有模块 | `start/1`、`self_pid/0`、`join/2`、`leave/2`、`get_members/1`、`which_groups/0`、`monitor/2`、`monitor_scope/1`、`poll/1`、`demonitor/1`、`get_local_members/1`、`get_local_members/2`、`which_local_groups/0`、`which_local_groups/1`、`monitor/1`、`monitor_scope/0` |
| [proplists](api/proplists.md) | 已有模块 | `get_value/2`、`to_map/1` |
| [queue](api/queue.md) | 已有模块 | `fold/3`、`split/2` |
| [re](api/re.md) | 已有模块 | `compile/1`、`run/3` |
| [result](api/result.md) | 已有模块 | `map/2`、`map_err/2`、`and_then/2` |
| [sets](api/sets.md) | 已有模块 | `fold/3`、`filter/2` |
| [string](api/string.md) | 已有模块 | `split/2`、`split/3`、`replace/3`、`replace/4`、`lexemes/2`、`to_integer/1`、`to_float/1`、`grapheme_length/1`、`to_graphemes/1`、`next_grapheme/1`、`casefold/1`、`lowercase/1`、`uppercase/1` |
| [supervisor](api/supervisor.md) | 已有模块 | `which_children/1`、`count_children/1` |
| [sys](api/sys.md) | 新增模块 | `self_id/0`、`get_status/1` |
| [tcp](api/tcp.md) | 已有模块 | `write_vectored/2`、`write_vectored_timeout/3`、`recv_frames/3`、`recv_frames_timeout/4`、`send_frames/2`、`send_frames_timeout/3` |
| [term](api/term.md) | 已有模块 | `tuple_to_list/1`、`list_to_tuple/1`、`atom_to_binary/1`、`binary_to_existing_atom/1`、`iolist_size/1`、`iolist_to_binary/1` |
| [test](api/test.md) | 已有模块 | `assert_eq/3` |
| [time](api/time.md) | 已有模块 | `convert_time_unit/3` |
| [tree](api/tree.md) | 已有模块 | `fold/3`、`to_list/1` |
| [udp](api/udp.md) | 新增模块 | `open/2`、`sockname/1`、`send/4`、`recv/3`、`close/1` |
| [unicode](api/unicode.md) | 新增模块 | `characters_to_nfc_binary/1`、`characters_to_nfd_binary/1` |
| [uri_string](api/uri_string.md) | 已有模块 | `normalize/1`、`resolve/2` |

`gen_server:call/2,3`、`cast/2`、`send_request/2`、`receive_response/2` 以及 `gen_statem:call/2,3`、`cast/2` 由编译器根据消息类型展开，各自的模块文档列出调用方式。

## 实施前的接口盘点

以下保留修改前的公开签名、OTP 对照和当时的建议，便于核对本次新增能力。当前签名在上方的 API 索引。

最初盘点时的远端优化分支 `opt/actor-runtime-performance-20261129`，提交 `b2bed59f`。按项目模块注册表核对 `stdlib/std/*.cer`，再用该提交的 `cel doc` 从源码生成清单，共 **65 个公开源码模块、894 个导出函数条目**。计数单位为模块、函数名和元数的组合，包含 `export_all` 暴露的辅助函数。OTP 参考版本为 29.2。建议项是面向 Cel 程序员的功能清单，按可观察行为逐项对照。[模块注册表](../src/celc-project/src/lib.rs) · [Erlang/OTP 参考文档](https://www.erlang.org/doc/)

### 修改前的模块一览

| 用途 | 已有模块 | 模块数 | 函数条目 |
| --- | --- | ---: | ---: |
| 输出、日志与开发工具 | `io`、`logger`、`debug`、`test`、`utTc`、`observer`、`code` | 7 | 57 |
| 值与集合 | `term`、`option`、`result`、`list`、`lists`、`maps`、`proplists`、`queue`、`stack`、`tree`、`set`、`sets`、`ordsets` | 13 | 170 |
| 文本、数值与编解码 | `string`、`binary`、`re`、`uri_string`、`json`、`config`、`base64`、`hex`、`bigint`、`decimal`、`math`、`rand`、`crypto`、`zip`、`zlib` | 15 | 171 |
| 时间、路径与文件 | `calendar`、`time`、`timer`、`filename`、`fs` | 5 | 64 |
| Actor、监督与同步 | `gen_server`、`supervisor`、`application`、`distributed`、`node_message`、`pg`、`process_dict`、`glock`、`mutex`、`atomic` | 10 | 101 |
| 共享表与缓存 | `ets`、`table`、`ordered_set_table`、`bag_table`、`duplicate_bag_table`、`cache_table`、`zset_table` | 7 | 209 |
| 网络与协议 | `dns`、`tcp`、`tls`、`http`、`http1`、`http2`、`http3`、`ws` | 8 | 122 |
| **合计** | | **65** | **894** |

附录逐一列出每个函数。以源码为准，例如仓库原有文档索引把 `ets` 记作 51 个函数，当前源码还导出 `lookup_versioned_row/2` 和 `select_page/4`，合计 53 个。[ETS 源码](../stdlib/std/ets.cer)

## 修改前识别出的公共接口需求

下表按普通 Cel 程序会遇到的任务排序。待补项列出 OTP 参考函数的名称和元数，Cel 可沿用自己的模块名，例如把 `file` 的目录操作加进 `fs`。标为「Cel 扩展」的名字是设计建议。

| 是否需要新模块 | 建议 |
| --- | --- |
| 第一批新增 | `io_lib` 负责把值格式化为文本，与写到当前输出的 `io:format/2` 共用实现。 |
| 第一批扩展现有模块 | 日常集合算法归 `lists`、`maps`，文本操作归 `string`，目录操作归 `fs`，可选值和错误传播归 `option`、`result`。 |
| 有独立职责的新模块 | `unicode` 负责 Unicode 规范化，`os` 可提供受控宿主环境查询，`udp` 负责数据报。HTTP 客户端可设 `http_client`，参考 OTP 的 `httpc`。 |
| 按具体应用引入 | `gb_trees` 用于不可变有序映射，`gen_statem` 用于事件状态机，`erpc` 用于跨节点调用，`dets` 和 `disk_log` 用于落盘。 |

### 第一批 · 写程序每天会用到

| 任务 | 今天在 Cel 怎么做 | 待补接口或契约 |
| --- | --- | --- |
| **在代码里打印一个值或多个不同类型的值** | `io:write/1`、`io:println/1` 接受 `String`。`i64`、`u64`、`bool` 各有单独函数。Shell 可展示多种复合值。 | **补 `io:format/2`，新增 `io_lib:format/2`**。前者写当前输出，后者返回 `String`。先做 `~p`、`~n`、`~~`，随后补字符串 `~s`、整数 `~B` 和受深度限制的 `~P`。 |
| 写文本和读一行 | `io:write/1` 可以原样写文本，`println/1` 可以顺带换行。 | 对齐 `io:put_chars/1`、`io:nl/0`、`io:get_line/1`、`io:get_chars/2`。输入要区分空行、EOF 与错误。需要标准错误、文件等设备时接 `io:format/3`、`io:put_chars/2`，明确设备和输出限额。 |
| 遍历、筛选、累加序列 | `lists` 有 `reverse/1`、`sort/1`、`zip/2` 等，主要接受 `Vec<T>`。链表 `List<T>` 有字面量、模式和 `list:uncons/1`。 | `lists:map/2`、`filter/2`、`foldl/3`、`foldr/3`、`foreach/2`、`any/2`、`all/2`、`partition/2`。写明每个入口支持 `Vec<T>`、`List<T>` 中的哪些类型。两个 fold 的回调都按 OTP 的 `(元素, 累加器)` 调用。 |
| 查、改、合并 Map | `maps:find/2` 返回 `Option<V>`，`get/3` 支持默认值，`put/3` 可插入或覆盖，`merge/2` 保留右表冲突值。 | `maps:update/3`、`update_with/3,4`、`merge_with/3`、`map/2`、`filter/2`、`fold/3`。补 `maps:get/2` 前先确定缺键错误如何映射。`update_with/4` 遇到缺键应直接使用初始值。 |
| 切分、替换、解析文本 | `string` 有 `trim/1`、`join/2`、`find/2`、`lower_ascii/1`。`binary:split/2` 与 `re:split/2` 接受的输入和模式各不相同。 | `string:split/2,3`、`replace/3,4`、`lexemes/2`、`to_integer/1`、`to_float/1`。OTP 的 `split/2` 默认只切首处，`to_integer/1` 接受数字前缀并返回剩余文本。 |
| 把字节、整数、文本互转 | `binary` 有 `from_utf8/1`、`to_utf8/1`、`part/3`、`split_all/2` 等，`bigint`、`decimal` 有 `parse/1`、`format/1`。 | 对齐 `erlang:integer_to_binary/1,2`、`binary_to_integer/1,2` 与 `binary:encode_unsigned/1,2`、`decode_unsigned/1,2`。要区分十进制文本 `<<"42">>` 和按端序编码的整数。 |
| 元组、atom 和动态值 | 普通元组可解构。动态元组有 `term:empty_tuple/0`、`tuple_push/2`、`at/2`、`size/1`，动态 Map 的键为 atom。 | 参照 `erlang:tuple_to_list/1`、`list_to_tuple/1` 补动态容器转换，写明静态异构元组如何映射到 `Term`。对齐 `erlang:atom_to_binary/1`、`binary_to_existing_atom/1` 时，需区分查找已有 atom 与创建新 atom。 |
| 处理可选值、错误并做断言 | `option`、`result` 有判别和默认值，`test` 能比较四种标量/文本，`cel test` 可运行用例。 | Cel 扩展 `option:map/2`、`and_then/2`、`result:map/2`、`map_err/2`、`and_then/2`。给支持相等比较的值补通用 `test:assert_eq`，让集合、枚举断言失败时能打印实际值和期望值。 |
| 目录与文件元数据 | `fs` 支持整文件读写、追加、限量读和偏移读。`filename` 处理路径字符串。 | 对齐 `file:list_dir/1`、`read_file_info/1`、`make_dir/1`、`del_dir/1`、`rename/2`、`delete/1` 及 `filelib:ensure_dir/1`、`is_regular/1`、`is_dir/1`。沿用 `--io-root`，区分路径不存在、类型不符和无权限。 |

**格式化的验收例子**。下面是目标调用。任意用户定义的结构和枚举与标准库类型走同一条打印路径。

```cer
io:format("list=~p tuple=~p map=~p term=~p tree=~p~n", [xs, pair, m, t, tree]).
```

`~p` 应能显示嵌套 List、元组、Map、Term，以及 `tree::Tree<T>` 的 `Empty`、`Node` 和左右子树。当前 `Tree` 的子树通过 `Heap<Tree<T>>` 保存，Shell 的通用回退会显示底层堆数据。实现需要保留字段和泛型子值的类型信息，并允许不同类型实参出现在同一格式串里。`io:format` 和 `io_lib:format` 应共享渲染器。建议用同一组用例检验空容器、深树、转义、指令与参数数量不符、输出预算，以及打印后仍需使用原值的情形。OTP 的 `io_lib:format/2` 返回可嵌套的字符列表，Cel 返回 `String` 是建议的类型映射。[Shell 的值显示](../src/cel-eval/src/shell_cli.rs) · [Tree 的表示](../stdlib/std/tree.cer) · [OTP io](https://www.erlang.org/doc/apps/stdlib/io.html) · [OTP io_lib](https://www.erlang.org/doc/apps/stdlib/io_lib.html)

### 第二批 · 补齐现有模块，减少业务代码重复

| 任务 | 已有基础 | 建议对齐或补充 |
| --- | --- | --- |
| Unicode 文本 | `String` 使用 UTF-8，`string:length/1`、`find/2` 和 `slice/3` 使用字节，大小写转换显式限于 ASCII。 | `string:to_graphemes/1`、`next_grapheme/1`、`casefold/1`、`uppercase/1`、`lowercase/1`。新增 `unicode`，先对齐 `characters_to_nfc_binary/1`、`characters_to_nfd_binary/1`。Cel 可新增 `grapheme_length/1`。 |
| 查找、拼接和排序集合 | `lists` 有 `keyfind/2`，其输入限定为二元组，按首字段查找。`sets`、`ordsets`、`queue` 有基础集合操作。 | `lists:flatmap/2`、`filtermap/2`、`search/2`、`takewhile/2`、`dropwhile/2`、`sort/2`、`keysort/2`。`sets:fold/3`、`filter/2`，`queue:fold/3`、`split/2`，`proplists:get_value/2`、`to_map/1`。Map 逐项遍历可补 `maps:iterator/1`、`next/1`。 |
| 树和有序映射 | `tree` 有 `new/0`、`node/3`、`split/1`、`size/1`，表示普通二叉树。共享有序表也已存在。 | Cel 的普通树可补 `fold` 和遍历。若业务需要按键排序的不可变字典，可另设 `gb_trees`，从 `empty/0`、`lookup/2`、`enter/3`、`delete/2`、`iterator/1`、`next/1` 起步。 |
| 二进制分块与匹配 | `binary:concat_parts/1` 能拼接 `Vec<Binary>`，位段语法可打包协议字段。 | 对齐 `erlang:iolist_size/1`、`iolist_to_binary/1` 的嵌套字节输入模型。明确整数字节的范围。`binary:match/2` 返回位置和长度，现有 `find/2` 只返回偏移。 |
| 正则和 URI | `re:run/2` 返回首个整体匹配的位置和长度，URI 有 `parse/1`、`recompose/1`。 | `re:compile/1`、`run/3` 的选项和捕获组。`uri_string:resolve/2`、`normalize/1`。列明 Cel 引擎接受的正则特性。 |
| 日期、计时 | `calendar:unix_seconds_to_rfc3339/1` 可生成 UTC 文本，`time` 提供时钟，`send_after`、`cancel_timer` 是运行时入口。 | `calendar:rfc3339_to_system_time/1,2`、`system_time_to_rfc3339/2`、`erlang:convert_time_unit/3`。覆盖时区偏移、小数秒与负时间戳。 |
| 文件流、路径和环境 | `fs:read_range/3` 用路径和偏移读。`application:args/0` 能读启动参数，`get_env/3` 读取 `AppSpec` 的配置。 | 参照 `file:open/2`、`read/2`、`write/2`、`read_line/1`、`position/2`、`sync/1`、`close/1` 设计文件句柄。补 `filename:absname/1`、`filelib:wildcard/1`。新增或映射 `os:getenv/1,2`，写明宿主环境变量的访问范围。 |
| 日志、数学与随机 | `logger:format/3` 接受级别、标签、消息，`log/4` 也接受最小级别。`math:pow/2` 做整数幂，`rand` 维护显式伪随机状态，`crypto` 有一次性哈希和 AEAD。 | `logger:info/2` 等接入通用格式化。`logger:set_process_metadata/1` 可映射 Actor 元数据。补 `math:sqrt/1`、`log/1`、`sin/1`，`crypto:strong_rand_bytes/1` 以及分段 `hash_init/1`、`hash_update/2`、`hash_final/1`。 |

### 服务、并发与存储 · 根据要支持的应用选择

| 任务 | 已有基础 | 需要的模块或接口 |
| --- | --- | --- |
| 有状态服务和监督树 | `gen_server:call/2,3` 已可用。`send`、`request`、监视、注册、`terminate_child`、`restart_child` 等也已有语言入口。 | 先用类型化消息映射 `gen_server:cast/2`、`send_request/2`、`receive_response/2`。梳理 `supervisor:which_children/1`、`count_children/1`。超时、迟到回复和退出原因分别验收。 |
| 进程组、诊断与应用启动 | `pg` 使用调用方持有的 `Scope<T>`，组内成员去重。另有远程组原语、`observer:start/1`、应用停机和模块加载。 | 要兼容 OTP `pg`，需决定作用域、重复加入、成员退出清理和监视通知。服务诊断可对齐 `sys:get_status/1`，应用依赖管理可对齐 `application:ensure_all_started/1`、`which_applications/0`。 |
| 状态机与跨节点调用 | 现有 Actor、定时消息、`remote_request`、节点监视以及 `node_message` 已能收发消息。 | 状态机密集的服务再加 `gen_statem`，覆盖 `call/2`、`cast/2`、状态超时和推迟事件。基于现有远端请求评估 `erpc:call/5`、`multicall/5`，定义节点断连、超时和远端异常的结果。 |
| ETS 表与持久化 | `ets` 已有四种表、条件更新、计数器、表主和继承人、`select_filter/3`、`select_page/4`。`table` 已有批读写和定长键值快速入口。 | 优先评估 `ets:info/1,2`、`foldl/3`、`foldr/3`、`match_object/2`。如需要 OTP 的 match spec，再定义 `select/2,3` 与 continuation 的契约。落盘键值或日志是独立需求，对应 `dets:open_file/2`、`sync/1`、`disk_log:open/1`、`log/2`。 |
| TCP、UDP | TCP 已支持主动与被动收包、超时、行帧和长度帧。`std::net::tcp_write_vectored`、`tcp_read_frames`、`tcp_write_frames` 已存在。 | 先加 `tcp` 模块的类型化批帧与分段写入口。数据报场景再新增 `udp`，对齐 `gen_udp:open/2`、`send/4`、`recv/3`、`close/1` 的数据报边界和地址语义。 |
| HTTP 客户端 | `http` 解析/构造报文，`http1` 在连接上收发并读头，HTTP/2、HTTP/3 已有会话级请求。 | 先补 HTTP/1 完整响应和请求正文读取，涵盖长度、chunked、无正文、提前 EOF 与正文限额。再统一高层请求入口，参照 `httpc:request/1,4`。 |
| 服务运维和共享配置 | `code` 有加载、查询导出和 `soft_purge/1`。`config`、`table` 和 `cache_table` 已能服务多种配置与缓存场景。 | 多后端日志有需求时再做 `logger:add_handler/3`。跨 Actor 的读多写少常量可评估 `persistent_term:get/1`、`put/2`、`erase/1`，先定义更新可见性和生命周期。 |

其他面向特定领域的 OTP 应用，如 `mnesia`、`ssh`、`snmp`，需要各自的协议、持久性或部署契约。是否纳入 Cel 标准发行版，取决于目标应用。上述优先级按日常编程、CLI 和 Actor 服务的使用场景拟定。

## 已有同名函数，还要核对哪些行为

| 操作 | Erlang/OTP 29.2 | Cel 优化分支 | 对调用方的影响 |
| --- | --- | --- | --- |
| `io:write/1` 打印元组 | 可以输出 term 的文本表示 | 传 `{42, "ok"}` 得到 `TypeMismatch`，形参是 `String` | 需要通用值打印。直接把现有 `write(String)` 改成带引号的 term 打印还会改变已有输出。 |
| `string:length/1` 对 `e` 加组合重音符 U+0301 | `1` 个字素簇 | `3` 个 UTF-8 字节 | 用户可见字符计数和字节预算需要分别命名。 |
| `lists:zip/2` 输入 `[1,2]` 和 `[3]` | 两列不等长触发 `function_clause` | 两个 `Vec` 得到仅含 `{1,3}` 的结果 | 两侧输入对齐错误在 Cel 会被截短。调用方需要知道这一点。 |
| `maps:find/2` 缺键 | `error`。命中为 `{ok, V}` | `None`。命中为 `Some(V)` | 可以保留查找语义，公开返回类型的对应关系。 |
| `term_to_binary/1` 的线格式 | Erlang External Term Format | `term:term_to_binary/1` 采用 Cel UCT v1。`Term::Map` 的键是 atom | 跨语言交换需要显式编解码协议。打印 `~p` 只涉及文本展示。 |

现场用本分支 `cel eval` 复核了 `io:format("~p~n", [42])` 的 `E_LINK`、`io:write/1` 的元组类型错误、字符串长度和不等长 `zip`，并用本机 OTP 29.2 对照格式指令、字符串和 `zip`。本盘点记录导出和上述代表性行为。逐函数的边界测试仍是实施时的验收工作。[值表示](../stdlib/std/term.cer) · [二进制格式](language/Term二进制格式.md) · [OTP lists](https://www.erlang.org/doc/apps/stdlib/lists.html)

## 语言和运行时另外提供的入口

| 能力 | 现有入口举例 | 在接口规划中的作用 |
| --- | --- | --- |
| 核心值和容器 | `len`、`clone`、`Some`、`Ok`、`vec:push`、`map:get`、`map:put`、元组解构、列表/映射推导 | 区分基础构造和面向应用的集合算法。 |
| 异常与资源收尾 | `try ... of ... catch ... after ... end`、`defer`、`exception:throw/1`、`exception:raise/2`、`exception:stacktrace/0`、`process:exit_self/1` | 四段式局部容错与词法 LIFO 收尾同源归一；详见 [`exception`](api/exception.md) 与 [语言参考](language/语言参考.md#defer-清理)。 |
| Actor 通信和监视 | `spawn`、`self`、`send`、`request`、`receive`、`monitor`、`demonitor`、`link`、`whereis`、`gen_server:call/2,3` | `gen_server:call` 由编译器识别。标准库函数计数不含这两个入口。 |
| 定时、监督和远程 | `send_after`、`cancel_timer`、`supervise_start`、`child_status`、`restart_child`、`nodes`、`remote_request`、`monitor_node` | 新的模块 API 可以封装已有调度与生命周期操作。 |
| 宿主 I/O | `std::fs::*`、`std::net::*`、`std::env::args`、`std::process::*` 等 | 只缺公共封装的条目可以先在 `.cer` 层实现。 |

[项目内置函数](../src/celc-project/src/lib.rs) · [Actor 原语定义](../src/celc-parser/src/runtime_primitives.rs) · [类型化 call 的解析](../src/celc-parser/src/receive_selectors.rs) · [宿主原语参考](runtime-api/system-primitives.md)

## 附录 · 修改前每个模块的公开接口

以下按 `模块` 和 `函数名/元数` 列出，同名不同元数分列。每行的模块链接指向本次盘点版本的 `.cer` 源码，可查看参数类型、次序、返回值和导出声明。

### 输出、日志与开发工具

| 模块 | 导出类型 | 导出函数 |
| --- | --- | --- |
| [io](../stdlib/std/io.cer) | — | `write/1`、`println/1`、`write_i64/1`、`println_i64/1`、`write_u64/1`、`println_u64/1`、`write_bool/1`、`println_bool/1` |
| [logger](../stdlib/std/logger.cer) | — | `level_debug/0`、`level_info/0`、`level_notice/0`、`level_warning/0`、`level_error/0`、`level_name/1`、`should_log/2`、`format/3`、`format_kv/4`、`log/4`、`debug/3`、`info/3`、`warning/3`、`error/3` |
| [debug](../stdlib/std/debug.cer) | — | `stacktrace/0`、`print_stacktrace/0` |
| [test](../stdlib/std/test.cer) | — | `assert_true/2`、`assert_false/2`、`assert_eq_i64/3`、`assert_eq_u64/3`、`assert_eq_bool/3`、`assert_eq_str/3` |
| [utTc](../stdlib/std/utTc.cer) | `Stats`、`Memory`、`Timed`、`Measured`、`TimedMemory` | `tc/1`、`tc/2`、`tc/3`、`tc_parallel/4`、`summarize/2`、`tm/3`、`tmc/3`、`table_bytes/0`、`compare/2`、`to_file/2`、`to_shell/1` |
| [observer](../stdlib/std/observer.cer) | — | `start/1` |
| [code](../stdlib/std/code.cer) | — | `add_patha/1`、`add_pathz/1`、`del_path/1`、`get_path/0`、`which/1`、`is_loaded/1`、`all_loaded/0`、`ensure_loaded/1`、`load_file/1`、`apply/3`、`function_exported/3`、`exports/1`、`load_source/2`、`soft_purge/1`、`eval/1` |

### 值与集合

| 模块 | 导出类型 | 导出函数 |
| --- | --- | --- |
| [term](../stdlib/std/term.cer) | `Term` | `nil/0`、`bool/1`、`int/1`、`uint/1`、`float/1`、`atom/1`、`str/1`、`bin/1`、`empty_list/0`、`empty_tuple/0`、`empty_map/0`、`box_term/1`、`unbox_term/1`、`push/2`、`tuple_push/2`、`at/2`、`size/1`、`put/3`、`get/2`、`tag/1`、`is_nil/1`、`as_bool/1`、`as_int/1`、`as_uint/1`、`as_float/1`、`as_atom/1`、`as_str/1`、`as_bin/1`、`i8/1`、`as_i8/1`、`u8/1`、`as_u8/1`、`i16/1`、`as_i16/1`、`u16/1`、`as_u16/1`、`i32/1`、`as_i32/1`、`u32/1`、`as_u32/1`、`i128/1`、`as_i128/1`、`u128/1`、`as_u128/1`、`f32/1`、`as_f32/1`、`char/1`、`as_char/1`、`term_to_binary/1`、`binary_to_term/1`、`binary_to_term_with_atoms/2` |
| [option](../stdlib/std/option.cer) | — | `is_some/1`、`is_none/1`、`unwrap_or/2`、`or_else/2` |
| [result](../stdlib/std/result.cer) | — | `is_ok/1`、`is_err/1`、`unwrap_or/2`、`ok/1`、`err/1` |
| [list](../stdlib/std/list.cer) | `List`、`Link` | `new/0`、`cons/2`、`uncons/1` |
| [lists](../stdlib/std/lists.cer) | — | `reverse/1`、`append/2`、`concat/1`、`member/2`、`nth/2`、`nthtail/2`、`sublist/3`、`last/1`、`droplast/1`、`duplicate/2`、`seq/2`、`seq_step/3`、`sum/1`、`max/1`、`min/1`、`delete/2`、`zip/2`、`unzip/1`、`sort/1`、`usort/1`、`uniq/1`、`enumerate/1`、`join/2`、`split/2`、`prefix/2`、`suffix/2`、`keyfind/2`、`keymember/2`、`keydelete/2`、`keyreplace/3` |
| [maps](../stdlib/std/maps.cer) | — | `new/0`、`size/1`、`is_key/2`、`find/2`、`get/3`、`put/3`、`remove/2`、`take/2`、`keys/1`、`values/1`、`to_list/1`、`from_list/1`、`merge/2`、`with/2`、`without/2` |
| [proplists](../stdlib/std/proplists.cer) | — | `get_value/3`、`lookup/2`、`lookup_all/2`、`get_all_values/2`、`get_keys/1`、`is_defined/2`、`delete/2` |
| [queue](../stdlib/std/queue.cer) | `Queue` | `new/0`、`size/1`、`is_empty/1`、`push/2`、`pop/1`、`in_back/2`、`in_r/2`、`out/1`、`out_r/1`、`peek/1`、`peek_r/1`、`reverse/1`、`to_list/1`、`from_list/1`、`join/2`、`member/2` |
| [stack](../stdlib/std/stack.cer) | `Stack` | `new/0`、`size/1`、`push/2`、`pop/1` |
| [tree](../stdlib/std/tree.cer) | `Tree`、`Branch` | `new/0`、`node/3`、`split/1`、`size/1` |
| [set](../stdlib/std/set.cer) | `Set` | `new/0`、`size/1`、`contains/2`、`insert/2`、`remove/2` |
| [sets](../stdlib/std/sets.cer) | `Set` | `new/0`、`is_empty/1`、`size/1`、`is_element/2`、`add_element/2`、`del_element/2`、`to_list/1`、`from_list/1`、`union/2`、`intersection/2`、`subtract/2`、`is_subset/2`、`is_disjoint/2` |
| [ordsets](../stdlib/std/ordsets.cer) | — | `new/0`、`is_empty/1`、`size/1`、`is_element/2`、`add_element/2`、`del_element/2`、`from_list/1`、`to_list/1`、`union/2`、`intersection/2`、`subtract/2`、`is_subset/2`、`is_disjoint/2` |

### 文本、数值与编解码

| 模块 | 导出类型 | 导出函数 |
| --- | --- | --- |
| [string](../stdlib/std/string.cer) | — | `length/1`、`is_empty/1`、`eq/2`、`concat/2`、`contains/2`、`starts_with/2`、`ends_with/2`、`find/2`、`slice/3`、`repeat/2`、`join/2`、`to_bytes/1`、`to_binary/1`、`from_bytes/1`、`from_binary/1`、`trim/1`、`lower_ascii/1`、`upper_ascii/1` |
| [binary](../stdlib/std/binary.cer) | — | `length/1`、`is_empty/1`、`at/2`、`slice/3`、`concat/2`、`concat_parts/1`、`to_hex/1`、`from_hex/1`、`to_utf8/1`、`from_utf8/1`、`base64_encode/1`、`base64_decode/1`、`base64url_encode/1`、`base64url_decode/1`、`find/2`、`starts_with/2`、`ends_with/2`、`matches/2`、`split/2`、`split_all/2`、`replace/3`、`replace_all/3`、`copy/2`、`part/3`、`first/1`、`last/1`、`longest_common_prefix/2`、`longest_common_suffix/2` |
| [re](../stdlib/std/re.cer) | — | `run/2`、`is_match/2`、`find_all/2`、`replace/3`、`replace_all/3`、`split/2` |
| [uri_string](../stdlib/std/uri_string.cer) | — | `is_unreserved/1`、`hex_byte/1`、`from_hex_byte/1`、`percent_encode/1`、`percent_decode/1`、`parse/1`、`recompose/1`、`compose_query/1`、`dissect_query/1` |
| [json](../stdlib/std/json.cer) | — | `parse/1`、`stringify/1`、`null/0`、`bool/1`、`int/1`、`uint/1`、`str/1`、`array/1`、`object/1`、`get/2`、`at/2`、`as_str/1`、`as_i64/1`、`as_u64/1`、`as_bool/1`、`is_null/1`、`size/1`、`float64/1`、`as_f64/1`、`keys/1` |
| [config](../stdlib/std/config.cer) | — | `parse/1`、`merge/2`、`get/2`、`string/3`、`integer/3`、`boolean/3`、`required/2`、`keys/1`、`set/3` |
| [base64](../stdlib/std/base64.cer) | — | `encode/1`、`encode_to_string/1`、`decode/1`、`decode_to_string/1`、`encode_url/1`、`decode_url/1` |
| [hex](../stdlib/std/hex.cer) | — | `encode/1`、`decode/1`、`concat/2`、`concat_parts/1` |
| [bigint](../stdlib/std/bigint.cer) | `BigInt` | `from_u64/1`、`parse/1`、`format/1`、`compare/2`、`add/2`、`subtract/2`、`multiply/2`、`shift_decimal/2`、`divmod/2` |
| [decimal](../stdlib/std/decimal.cer) | `Decimal` | `parse/1`、`format/1`、`add/2`、`subtract/2`、`multiply/2`、`compare/2`、`divide/3`、`round/2` |
| [math](../stdlib/std/math.cer) | — | `abs/1`、`abs_f32/1`、`abs_f64/1`、`min/2`、`max/2`、`clamp/3`、`sign/1`、`is_even/1`、`is_odd/1`、`pow/2`、`gcd/2`、`lcm/2` |
| [rand](../stdlib/std/rand.cer) | `State` | `seed/1`、`next_u64/1`、`uniform_n/2`、`uniform_range/3`、`chance/2`、`shuffle/2`、`pick/2` |
| [crypto](../stdlib/std/crypto.cer) | — | `hash/2`、`mac/3`、`hmac/3`、`hash_equals/2`、`sha256/1`、`sha384/1`、`sha512/1`、`hmac_sha256/2`、`crypto_one_time_aead_encrypt/5`、`crypto_one_time_aead_decrypt/6`、`aes_256_gcm_encrypt/4`、`aes_256_gcm_decrypt/5`、`aes_128_gcm_encrypt/4`、`aes_128_gcm_decrypt/5`、`chacha20_poly1305_encrypt/4`、`chacha20_poly1305_decrypt/5`、`pbkdf2_hmac/5` |
| [zip](../stdlib/std/zip.cer) | — | `create/1`、`zip/1`、`extract/1`、`unzip/1`、`list_dir/1`、`table/1`、`entry_names/1`、`contains/2`、`extract_file/2`、`extract_text/2` |
| [zlib](../stdlib/std/zlib.cer) | — | `compress/1`、`uncompress/1`、`gzip/1`、`gunzip/1`、`zip/1`、`unzip/1`、`crc32/1`、`adler32/1` |

### 时间、路径与文件

| 模块 | 导出类型 | 导出函数 |
| --- | --- | --- |
| [calendar](../stdlib/std/calendar.cer) | — | `is_leap_year/1`、`last_day_of_the_month/2`、`valid_date/3`、`date_to_gregorian_days/3`、`gregorian_days_to_date/1`、`day_of_the_week/3`、`time_to_seconds/3`、`seconds_to_time/1`、`datetime_to_gregorian_seconds/6`、`gregorian_seconds_to_datetime/1`、`unix_seconds_to_datetime/1`、`datetime_to_unix_seconds/6`、`digit_str/1`、`pad2/1`、`pad4/1`、`rfc3339_format/6`、`unix_seconds_to_rfc3339/1` |
| [time](../stdlib/std/time.cer) | — | `sleep_ms/1`、`monotonic_ms/0`、`monotonic_us/0`、`monotonic_ns/0`、`unix_ms/0` |
| [timer](../stdlib/std/timer.cer) | — | `sleep/1`、`seconds/1`、`minutes/1`、`hours/1`、`hms/3`、`monotonic_ms/0`、`monotonic_us/0`、`unix_ms/0`、`elapsed_ms/1`、`elapsed_us/1`、`deadline_ms/1`、`remaining_ms/1`、`is_expired/1` |
| [filename](../stdlib/std/filename.cer) | — | `is_sep/1`、`is_drive_root_prefix/2`、`trim_trailing_seps/1`、`join/2`、`join_list/1`、`basename/1`、`dirname/1`、`extension/1`、`rootname/1`、`split/1`、`pathtype/1` |
| [fs](../stdlib/std/fs.cer) | — | `read/1`、`read_text/1`、`write/2`、`write_text/2`、`read_timeout/3`、`read_text_timeout/3`、`write_timeout/3`、`write_text_timeout/3`、`append/2`、`append_timeout/3`、`append_text/2`、`append_text_timeout/3`、`size/1`、`size_timeout/2`、`read_range/3`、`read_range_timeout/4`、`read_limited/2`、`read_text_limited/2` |

### Actor、监督与同步

| 模块 | 导出类型 | 导出函数 |
| --- | --- | --- |
| [gen_server](../stdlib/std/gen_server.cer) | `CallReply`、`CastReply`、`CallError`、`CallOptions` | `default_timeout_ms/0`、`options/1`、`reply/2`、`noreply_call/1`、`stop_call/3`、`noreply/1`、`stop_cast/2`、`unwrap_call_result/1`、`finish_call/2` |
| [supervisor](../stdlib/std/supervisor.cer) | `Strategy`、`Restart`、`SupFlags`、`ChildSpec` | `strategy_name/1`、`restart_name/1`、`flags/3`、`default_flags/0`、`window_ms/1`、`child_spec/2`、`permanent_child/1`、`transient_child/1`、`temporary_child/1` |
| [application](../stdlib/std/application.cer) | `StartType`、`AppStatus`、`AppSpec` | `spec/2`、`with_env/3`、`get_env/3`、`is_shutdown_requested/0`、`request_shutdown/0`、`wait_shutdown/0`、`args/0` |
| [distributed](../stdlib/std/distributed.cer) | `ClusterSnapshot` | `self_node/0`、`peers/0`、`peer_count/0`、`is_connected/1`、`snapshot/0` |
| [node_message](../stdlib/std/node_message.cer) | — | `send_term/2`、`recv_term/2`、`recv_term_with_atoms/3`、`send_binary/2`、`recv_binary/2`、`send_batch/2`、`recv_batch/3`、`send_batch_timeout/3`、`recv_batch_timeout/4` |
| [pg](../stdlib/std/pg.cer) | `Scope` | `new/0`、`join/3`、`leave/3`、`get_members/2`、`which_groups/1`、`member_count/2`、`has_member/3` |
| [process_dict](../stdlib/std/process_dict.cer) | — | `get/0`、`get/1`、`put/2`、`erase/0`、`erase/1`、`size/0` |
| [glock](../stdlib/std/glock.cer) | `LockPool`、`LockKey`、`LockRead`、`LockWrite`、`Txn` | `new/1`、`close/1`、`slot/2`、`key/1`、`table_key/2`、`try_lock/2`、`lock/2`、`lock_timeout/3`、`release/2`、`holder/2`、`holders/2`、`try_lock_many/2`、`lock_many/3`、`lock_many/2`、`release_many/2`、`lock_apply/3`、`lock_apply/4`、`lock_apply_many/4`、`lock_apply_many/3`、`lock_get/3`、`lock_get/2`、`txn/4`、`txn/3` |
| [mutex](../stdlib/std/mutex.cer) | — | `new/0`、`try_lock/1`、`lock_timeout/2`、`unlock/1`、`holder/1`、`close/1` |
| [atomic](../stdlib/std/atomic.cer) | — | `new_bool/1`、`load_bool/1`、`store_bool/2`、`exchange_bool/2`、`compare_exchange_bool/3`、`new_i64/1`、`load_i64/1`、`store_i64/2`、`exchange_i64/2`、`compare_exchange_i64/3`、`fetch_add_i64/2`、`fetch_sub_i64/2`、`new_u64/1`、`load_u64/1`、`store_u64/2`、`exchange_u64/2`、`compare_exchange_u64/3`、`fetch_add_u64/2`、`fetch_sub_u64/2`、`close/1` |

### 共享表与缓存

| 模块 | 导出类型 | 导出函数 |
| --- | --- | --- |
| [ets](../stdlib/std/ets.cer) | `VersionedRow`、`SelectPage` | `new/3`、`new_set/2`、`new_ordered_set/2`、`new_bag/2`、`new_duplicate_bag/2`、`new_tuple_key/3`、`close/1`、`len/1`、`used_bytes/1`、`clear/1`、`delete_all_objects/1`、`set_access/2`、`register_name/2`、`whereis/1`、`self_id/0`、`owner_id/1`、`set_heir/2`、`give_away/2`、`safe_fixtable/2`、`insert/2`、`insert_new/2`、`insert_many/2`、`lookup/2`、`lookup_versioned/2`、`lookup_versioned_row/2`、`lookup_element/3`、`member/2`、`count/2`、`update_element/4`、`update_counter/4`、`update_counter_capped/6`、`update_counter_default/5`、`compare_exchange/3`、`take/2`、`delete/2`、`delete_object/2`、`first/1`、`last/1`、`next/2`、`prev/2`、`range/4`、`remove_range/3`、`tab2list/1`、`insert_u64_4/5`、`lookup_element_u64/3`、`update_counter_u64/4`、`update_element_u64/4`、`member_u64/2`、`delete_u64/2`、`select_filter/3`、`select_page/4`、`select_count_filter/2`、`select_delete_filter/2` |
| [table](../stdlib/std/table.cer) | — | `new/0`、`new/2`、`close/1`、`get/2`、`get_versioned/2`、`put/3`、`put_if_absent/3`、`compare_exchange/4`、`remove/2`、`remove_if_version/3`、`init_counter/3`、`get_counter/2`、`update_counter/3`、`get_many/2`、`put_many/3`、`key/1`、`put_term/3`、`get_term/2`、`get_term_with_atoms/3`、`size/1`、`used_bytes/1`、`clear/1`、`scan/3`、`set_access/2`、`register_name/2`、`lookup_name/1`、`self_id/0`、`owner_id/1`、`set_heir/2`、`give_away/2`、`memory_stats/0`、`put_str/3`、`get_str/2`、`remove_str/2`、`put_u64/3`、`get_u64/2`、`put_i64/3`、`get_i64/2`、`put_bool/3`、`get_bool/2`、`put_u64_by_u64/3`、`get_u64_by_u64/2`、`put_str_by_u64/3`、`get_str_by_u64/2`、`remove_u64/2` |
| [ordered_set_table](../stdlib/std/ordered_set_table.cer) | — | `new/0`、`new/2`、`close/1`、`size/1`、`used_bytes/1`、`clear/1`、`set_access/2`、`register_name/2`、`lookup_name/1`、`get/2`、`get_versioned/2`、`put/3`、`put_if_absent/3`、`compare_exchange/4`、`remove/2`、`remove_if_version/3`、`init_counter/3`、`get_counter/2`、`update_counter/3`、`first/1`、`last/1`、`next/2`、`prev/2`、`range/4`、`prefix/3`、`remove_range/3`、`self_id/0`、`owner_id/1`、`set_heir/2`、`give_away/2` |
| [bag_table](../stdlib/std/bag_table.cer) | — | `new/0`、`new/2`、`close/1`、`size/1`、`used_bytes/1`、`clear/1`、`set_access/2`、`register_name/2`、`lookup_name/1`、`insert/3`、`lookup/2`、`contains/3`、`count/2`、`delete_key/2`、`delete_object/3`、`self_id/0`、`owner_id/1`、`set_heir/2`、`give_away/2` |
| [duplicate_bag_table](../stdlib/std/duplicate_bag_table.cer) | — | `new/0`、`new/2`、`close/1`、`size/1`、`used_bytes/1`、`clear/1`、`set_access/2`、`register_name/2`、`lookup_name/1`、`insert/3`、`lookup/2`、`contains/3`、`count/2`、`delete_key/2`、`delete_object/3`、`self_id/0`、`owner_id/1`、`set_heir/2`、`give_away/2` |
| [cache_table](../stdlib/std/cache_table.cer) | — | `new/2`、`close/1`、`size/1`、`used_bytes/1`、`clear/1`、`set_access/2`、`register_name/2`、`lookup_name/1`、`self_id/0`、`owner_id/1`、`set_heir/2`、`give_away/2`、`put/3`、`put_ex/4`、`get/2`、`ttl/2`、`persist/2`、`touch/2`、`remove/2`、`evict_expired/2`、`stats/1` |
| [zset_table](../stdlib/std/zset_table.cer) | — | `new/2`、`close/1`、`size/1`、`zcard/1`、`used_bytes/1`、`clear/1`、`set_access/2`、`register_name/2`、`lookup_name/1`、`self_id/0`、`owner_id/1`、`set_heir/2`、`give_away/2`、`zadd/3`、`zincrby/3`、`zscore/2`、`zrem/2`、`zrank/2`、`zrevrank/2`、`zrange/3`、`zrevrange/3`、`zrange_by_score/4` |

### 网络与协议

| 模块 | 导出类型 | 导出函数 |
| --- | --- | --- |
| [dns](../stdlib/std/dns.cer) | — | `resolve/2`、`resolve_timeout/3` |
| [tcp](../stdlib/std/tcp.cer) | `Packet`、`ActivePacket` | `listen/1`、`listen_timeout/2`、`connect/1`、`connect_timeout/2`、`accept/1`、`accept_timeout/2`、`accept_or_shutdown/1`、`accept_or_shutdown_timeout/2`、`recv/2`、`recv_timeout/3`、`recv_exact/2`、`recv_exact_timeout/3`、`recv_exact_or_shutdown/2`、`recv_exact_or_shutdown_timeout/3`、`write/2`、`write_timeout/3`、`recv_until/3`、`recv_until_timeout/4`、`recv_until_or_shutdown/3`、`recv_until_or_shutdown_timeout/4`、`close/1`、`close_timeout/2`、`sockname/1`、`sockname_timeout/2`、`peername/1`、`peername_timeout/2`、`recv_packet/3`、`recv_packet_timeout/4`、`recv_packet_or_shutdown/3`、`recv_packet_or_shutdown_timeout/4`、`send_packet/3`、`send_packet_timeout/4`、`nodelay/1`、`nodelay_timeout/2`、`set_nodelay/2`、`set_nodelay_timeout/3`、`recv_or_shutdown/2`、`recv_or_shutdown_timeout/3`、`active/3`、`active_once/3`、`active_n/4`、`passive/1` |
| [tls](../stdlib/std/tls.cer) | — | `listen/3`、`listen_timeout/4`、`connect/2`、`connect_timeout/3`、`connect_with_ca/3`、`connect_with_ca_timeout/4` |
| [http](../stdlib/std/http.cer) | — | `parse_head/1`、`parse_request/1`、`parse_response_head/1`、`parse_response/1`、`build_response/3`、`build_request/5`、`header/2`、`chunk_size/1`、`decode_chunked/2`、`encode_chunked/1` |
| [http1](../stdlib/std/http1.cer) | — | `send_request/7`、`send_response/5`、`recv_request_head/2`、`recv_request_head_limited/3`、`recv_response_head/2`、`recv_response_head_limited/3` |
| [http2](../stdlib/std/http2.cer) | — | `listen/3`、`listen_timeout/4`、`local_addr/1`、`local_addr_timeout/2`、`connect/3`、`connect_timeout/4`、`accept/1`、`accept_timeout/2`、`send_request/5`、`send_request_timeout/6`、`accept_request/1`、`accept_request_timeout/2`、`read_request/1`、`read_request_timeout/2`、`respond/4`、`respond_timeout/5`、`close/1`、`close_timeout/2` |
| [http3](../stdlib/std/http3.cer) | — | `listen/3`、`listen_timeout/4`、`local_addr/1`、`local_addr_timeout/2`、`connect/3`、`connect_timeout/4`、`accept/1`、`accept_timeout/2`、`send_request/5`、`send_request_timeout/6`、`accept_request/1`、`accept_request_timeout/2`、`read_request/1`、`read_request_timeout/2`、`respond/4`、`respond_timeout/5`、`close/1`、`close_timeout/2` |
| [ws](../stdlib/std/ws.cer) | — | `listen/3`、`listen_timeout/4`、`local_addr/1`、`local_addr_timeout/2`、`connect/3`、`connect_timeout/4`、`accept/1`、`accept_timeout/2`、`recv/1`、`recv_timeout/2`、`send_message/3`、`send_message_timeout/4`、`close/1`、`close_timeout/2`、`connect_protocols/4`、`connect_protocols_timeout/5`、`accept_protocols/2`、`accept_protocols_timeout/3`、`handshake_info/1`、`handshake_info_timeout/2` |
