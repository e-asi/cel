# API 文档索引

> 由 `cel doc` 根据源码 `//!` 与 `///` 注释自动生成。

| 模块 | 导出类型 | 导出函数 | 说明 |
| --- | ---: | ---: | --- |
| [`application`](application.md) | 4 | 11 | OTP 应用（`Application`）生命周期、环境配置与优雅停机模块。 |
| [`atomic`](atomic.md) | 0 | 35 | 跨 Actor 共享的顺序一致（SeqCst）原子量与连续原子数组，支持 bool、i64、u64。 |
| [`bag_table`](bag_table.md) | 0 | 19 | 当前运行域的分片一键多值去重表（ETS `bag` 语义）。 |
| [`base64`](base64.md) | 0 | 6 | 仿 Erlang `base64` 的 Base64 / Base64URL 编解码模块（直通 Rust `&[u8]` 零中间 `String` 转码）。 |
| [`bigint`](bigint.md) | 1 | 11 | 任意精度十进制有符号大整数模块（低位在前的 base-10^9 紧凑数位肢数组表示）。 |
| [`binary`](binary.md) | 1 | 53 | 二进制字节串的边界检查、拼接、编码与预编译模式匹配（`Cp`）。 |
| [`cache_table`](cache_table.md) | 0 | 21 | Redis 风格高性能分片缓存表（`cache_table`）：支持毫秒 TTL 过期与 O(1) 采样近似 LRU 淘汰。 |
| [`calendar`](calendar.md) | 0 | 20 | 仿 Erlang `calendar` 的纯 `.cer` 格里高利历法与时间戳换算模块（100% 走 Cranelift JIT）。 |
| [`cel`](cel.md) | 0 | 20 | Cel 核心基础转换与运行时辅助模块（对标 Erlang 的 `erlang` 模块）。 |
| [`code`](code.md) | 0 | 18 | Per-VM module discovery and versioned loading. |
| [`compile`](compile.md) | 2 | 9 | 模块字节码编译器标准库（对标 Erlang `compile` 模块）。 |
| [`config`](config.md) | 0 | 9 | 配置文本解析、合并和按键读取。 |
| [`crypto`](crypto.md) | 1 | 21 | 仿 Erlang `crypto` 的哈希、HMAC 与常量时间比较模块。 |
| [`csv`](csv.md) | 0 | 4 | RFC 4180 风格纯 `.cer` CSV 解析与序列化模块（`byte_at` 零分配扫描 + `CowText` 子切片 + 单趟构建器）。 |
| [`debug`](debug.md) | 0 | 4 | 运行时调试、执行堆栈与 Actor 观测模块。 |
| [`decimal`](decimal.md) | 1 | 8 | 精确十进制小数模块（支持 0～4096 位小数刻度与银行家舍入）。 |
| [`dets`](dets.md) | 1 | 7 | Cel 磁盘 Set 表，每个对象为 Term 元组。同键替换，写操作事务提交。 |
| [`disk_log`](disk_log.md) | 1 | 6 | 顺序追加的本地磁盘日志。每条记录在独立事务中提交，读取使用从零开始的记录号。 |
| [`distributed`](distributed.md) | 1 | 10 | OTP 分布式节点状态查询与集群视图封装模块。 |
| [`dns`](dns.md) | 0 | 2 | 异步 DNS 查询。 |
| [`duplicate_bag_table`](duplicate_bag_table.md) | 0 | 19 | 当前运行域的分片一键多值可重复表（ETS `duplicate_bag` 语义）。 |
| [`erpc`](erpc.md) | 0 | 4 | serve-node 可将 erpc::Endpoint 以 cel.erpc 名导出，仅公开 Invoke，并用启动参数列出 module:function/arity。 |
| [`ets`](ets.md) | 5 | 65 | 对齐 Erlang ETS 的四类进程共享行表（`set` / `ordered_set` / `bag` / `duplicate_bag`）。 |
| [`exception`](exception.md) | 0 | 3 | 进程内非局部控制流、显式三元组异常抛出与堆栈获取模块。 |
| [`file`](file.md) | 1 | 13 | 有当前位置的二进制文件流。句柄属于当前运行域，关闭后失效。 |
| [`filelib`](filelib.md) | 0 | 4 | 基于 fs 受控根目录的路径查询和目录准备。 |
| [`filename`](filename.md) | 0 | 14 | 仿 Erlang `filename` 的纯 `.cer` 路径处理模块（`byte_at` 零分配扫描 + 单趟 `join_list` 构建器，零 I/O，100% 走 Cranelift JIT）。 |
| [`fs`](fs.md) | 1 | 29 | 受控异步文件 I/O 模块。CLI 默认启用 I/O，可用 `--io-root DIR` 限定文件根目录。 |
| [`fs_watch`](fs_watch.md) | 3 | 23 | 跨平台非阻塞文件系统监听标准库（内置内核级目录剪枝过滤、滑动防抖合并与 Docker/NFS 轮询回退）。 |
| [`gb_trees`](gb_trees.md) | 3 | 13 | 按键升序的平衡二叉搜索树（AVL），采用 16B 双字位打包拓扑 SoA（`topo + keys + vals`），查找、插入、原地更新与删除均为 O(log n)。 |
| [`gen_server`](gen_server.md) | 11 | 26 | OTP `GenServer` 通用有状态服务契约与编译期单态化辅助模块。 |
| [`gen_statem`](gen_statem.md) | 1 | 7 | 类型化 Actor 状态机辅助函数。Handler 使用 gen_statem:call/2,3 或 cast/2 收发事件。 |
| [`glock`](glock.md) | 5 | 23 | 基于 eGLock（AICells，MIT）的同域分槽键锁。 |
| [`hex`](hex.md) | 0 | 4 | 十六进制编解码与 `Binary` 拼接模块。 |
| [`http`](http.md) | 0 | 10 | HTTP/1.x 请求与响应的解析、HTTP/1.1 报文构造和分块解码。 |
| [`http1`](http1.md) | 1 | 8 | 基于现有 TCP 或 TLS 连接的 HTTP/1.x 异步报文收发。 |
| [`http2`](http2.md) | 0 | 18 | HTTP/2 客户端与服务端，支持明文直连及 TLS ALPN。 |
| [`http3`](http3.md) | 0 | 22 | HTTP/3 客户端与服务端，基于 QUIC 和 TLS 1.3（RFC 9114）。 |
| [`http_client`](http_client.md) | 0 | 2 | 单次 HTTP/1.1 客户端。http 使用 TCP，https 验证公开 CA 和服务名。 |
| [`io`](io.md) | 1 | 16 | 标准输出（stdout）打印模块。 |
| [`io_lib`](io_lib.md) | 0 | 2 | 格式化 Cel 数据，返回可继续拼接、记录或传输的 UTF-8 字符串。 |
| [`json`](json.md) | 0 | 20 | JSON 解析、构造、访问与序列化模块。 |
| [`list`](list.md) | 2 | 13 | 不可变单向链表模块，配合 `[a, b | tail]` 字面量与模式匹配使用。 |
| [`lists`](lists.md) | 0 | 52 | 仿 Erlang `lists` 的纯 `.cer` 序列操作模块（100% 走 Cranelift JIT）。 |
| [`logger`](logger.md) | 0 | 42 | 仿 Erlang `logger` 的分级与结构化日志模块，支持按级别分流到输出设备。 |
| [`maps`](maps.md) | 1 | 19 | 持久化有序映射 `Map<K, V>` 标准库模块（纯 `.cer`，100% 走 Cranelift JIT，零中间 `Vec` 物化迭代）。 |
| [`math`](math.md) | 0 | 15 | 通用数学函数模块（支持 `i8`～`i128` / `u8`～`u128` 泛型整数与浮点极值）。 |
| [`mutex`](mutex.md) | 0 | 6 | 同一运行域内的互斥锁。锁的持有资格属于取得它的 Handler 回合。 |
| [`node_message`](node_message.md) | 0 | 9 | 点对点消息。每条消息是四字节大端正文长度，随后是 Binary 或 UCT Term 正文。 |
| [`observer`](observer.md) | 0 | 2 | Start or stop the current VM's browser Observer. |
| [`option`](option.md) | 0 | 6 | `Option<T>` 可选值辅助模块。 |
| [`ordered_set_table`](ordered_set_table.md) | 0 | 30 | 当前运行域的有序共享表（ETS `ordered_set` 语义）。 |
| [`ordsets`](ordsets.md) | 0 | 15 | 仿 Erlang `ordsets` 的有序无重复集合模块（升序 `Vec<T>` + 二分查找 + 线性归并）。 |
| [`os`](os.md) | 0 | 3 | 宿主环境。CLI 通过可重复的 --allow-env NAME 选择程序可见的环境变量；`args/0` 返回 `--` 之后传入的命令行参数。 |
| [`persistent_term`](persistent_term.md) | 0 | 6 | 当前运行域共享的只读多、更新少的键值。原始键和值为 Binary，多个 Actor 可见同一次更新。 |
| [`pg`](pg.md) | 0 | 24 | 可见节点共享的进程组。成员身份为 {节点名, 节点实例号, Actor ID}，本地加入和退出接受 Actor ID。 |
| [`port`](port.md) | 1 | 13 | 外部进程隔离 Port 标准库模块（类似 Erlang `port`）。 |
| [`process`](process.md) | 0 | 24 | C1M Erlang-on-Cel 轻量进程原语与生命周期控制模块。 |
| [`process_dict`](process_dict.md) | 0 | 6 | Actor 私有的进程字典。当前 Actor 的 Handler 可以跨回合读写同一个字典。 |
| [`proplists`](proplists.md) | 0 | 10 | 仿 Erlang `proplists` 的属性列表（`Vec<{K, V}>`）查询与维护模块。 |
| [`queue`](queue.md) | 1 | 18 | 双栈实现的先进先出（FIFO）双端队列模块（兼容既有 `push`/`pop` 与 Erlang `queue` 接口）。 |
| [`rand`](rand.md) | 1 | 7 | 仿 Erlang `rand` 的纯 `.cer` 高速伪随机数模块（Xorshift64，100% 走 Cranelift JIT）。 |
| [`re`](re.md) | 1 | 8 | 仿 Erlang `re` 的线性时间正则表达式模块（Thompson NFA，免疫 ReDoS）。 |
| [`result`](result.md) | 0 | 8 | `Result<T, E>` 结果与错误处理辅助模块。 |
| [`sets`](sets.md) | 1 | 15 | 仿 Erlang `sets` 的纯 `.cer` 集合模块（基于 `Map<T, bool>`，零中间 `Vec` 物化集合运算）。 |
| [`stack`](stack.md) | 1 | 7 | 后进先出（LIFO）栈模块。 |
| [`string`](string.md) | 0 | 24 | UTF-8 字符串常用工具模块。 |
| [`supervisor`](supervisor.md) | 4 | 15 | OTP 声明式监督树（`Supervisor`）策略、子进程规格与声明式启动/停机入口。 |
| [`sys`](sys.md) | 0 | 8 | 查询与控制当前运行域中的 Actor 状态（类似 Erlang `sys`）。 |
| [`table`](table.md) | 0 | 45 | [DEPRECATED 通用别名] 当前运行域的分片共享表。支持版本化条件更新、独立读取快照和批量操作。 |
| [`tcp`](tcp.md) | 2 | 51 | TCP 字节流、长度帧及控制 Actor 的主动与被动收包。网络操作在等待期间挂起当前任务。 |
| [`template`](template.md) | 0 | 2 | 轻量级纯 `.cer` Mustache 风格模板引擎（`CowText` 零拷贝切片 + 单趟构建器，消除循环 `string:concat` O(N^2)）。 |
| [`term`](term.md) | 1 | 58 | 动态纯数据模块，可在容器中混放数值、字符、atom、字符串、Binary 和嵌套 Term。 |
| [`test`](test.md) | 0 | 15 | 单元测试断言与属性测试辅助模块。 |
| [`time`](time.md) | 0 | 6 | 异步定时器与单调时钟模块（调用自动推导挂起）。 |
| [`timer`](timer.md) | 0 | 18 | 仿 Erlang `timer` 的异步定时消息投递（Per-Worker `biz_wheel` 96B 节点）、时间单位换算与截止时间工具模块。 |
| [`tls`](tls.md) | 0 | 14 | TLS 监听、连接、ALPN 协商与代理隧道原地升级。返回的句柄使用 `tcp` 接口收发与关闭。 |
| [`toml`](toml.md) | 0 | 3 | 轻量级纯 `.cer` TOML 配置解析与序列化模块（`byte_at` 零分配扫描 + 单趟构建器）。 |
| [`tree`](tree.md) | 2 | 6 | 受托管堆承载的递归二叉树模块。 |
| [`udp`](udp.md) | 0 | 7 | 被动 UDP 数据报。端口 0 由系统分配，地址接受 IPv4 和 IPv6 数字文本。 |
| [`unicode`](unicode.md) | 0 | 2 | Unicode 文本规范化。输入为 UTF-8 String，输出为 UTF-8 Binary。 |
| [`uri_string`](uri_string.md) | 0 | 11 | 仿 Erlang `uri_string` 的 RFC 3986 URI 解析、重组与百分比编解码模块（直通 Rust `&[u8]` 切片与零拷贝 `CowText`）。 |
| [`utTc`](utTc.md) | 5 | 11 | 测量回调的单调时间、延迟分布、吞吐量和调用方指定的内存指标。 |
| [`vec`](vec.md) | 0 | 21 | 连续内存动态数组 `Vec<T>` 标准库模块（纯 `.cer`，100% 走 Cranelift JIT）。 |
| [`ws`](ws.md) | 0 | 20 | WebSocket 客户端与服务端，支持 ws、wss、子协议和控制消息。 |
| [`xml`](xml.md) | 0 | 5 | 轻量级纯 `.cer` XML 转义、元素构建与标签提取模块（单趟属性构建器）。 |
| [`yaml`](yaml.md) | 0 | 2 | 轻量级纯 `.cer` YAML 键值配置解析与序列化模块（`byte_at` 零分配扫描 + 单趟构建器）。 |
| [`zip`](zip.md) | 0 | 10 | 仿 Erlang `zip` 的内存 ZIP 归档读写模块（Store/Deflate + CRC-32 校验 + 压缩炸弹限额）。 |
| [`zlib`](zlib.md) | 0 | 8 | 仿 Erlang `zlib` 的压缩、解压与校验和模块（底层走受控 Rust 原生 ValueBuiltin + JIT 直调）。 |
| [`zset_table`](zset_table.md) | 0 | 22 | Redis 风格有序集合共享表（`zset_table`）。 |
