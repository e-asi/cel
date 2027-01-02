# .cer 系统原语 API

`std::net::tcp_listen` 这类名字由编译器注册，普通 `.cer` 源码可以直接调用。表达式中的 `::` 组成限定路径。比如 `std::binary::concat(a, b)` 按完整名字调用内建原语，`binary:concat(a, b)` 通过单冒号调用标准库封装。[语言参考](../language/语言参考.md#挂起与系统-io) · [`std_tcp` 封装](../../stdlib/std/tcp.cer) · [Rust 与 C ABI 参考](README.md)

## 权限、挂起与错误

- 文件和网络操作需要 `--allow-io`。文件路径受 `--io-root DIR` 限制，网络调用还受宿主配置的字节、套接字与在途操作限额约束。
- 支持操作超时的 I/O 原语另有 `_timeout` 版本，签名末尾增加 `timeout_ms: u64`，单位为毫秒。执行仍受调用者的总期限约束。具体签名见下表。
- 文件与网络 I/O 会挂起。编译器会沿函数调用链推导可挂起性，也可以显式写 `await`。用 `cel run FILE.cer --check --allow-io` 检查只涉及 I/O 的签名，不执行程序。
- TCP/TLS 句柄属于创建它们的 VM。监听器和已连接套接字承担不同操作。被取消的读取或写入可能已经消耗部分字节，运行时会关闭该连接。帧和分隔符读取在正常 EOF 返回 `Ok(None)`，空长度帧则返回 `Ok(Some(<<>>))`。帧中途 EOF 或超限返回错误。
- 纯值操作不需要 I/O 授权。类型、布局和逻辑内存限制按执行配置生效。

## Cranelift JIT 支持范围

| 类别 | 执行方式 |
| --- | --- |
| 纯值原语 | 例如文本分割、二进制编码和增量摘要。Cranelift 编译调用代码，经桥接执行与 MIR 共用的 Rust 实现。 |
| 宿主 I/O | 例如文件读写、UDP 收发和 `std::crypto::strong_rand_bytes`。需要等待时，任务将执行权交还调度器，完成后恢复执行。 |
| 共享资源与 Actor 服务 | 例如共享表、原子量、互斥锁及进程组。由运行时管理状态，需要等待的加锁操作可以挂起调用者。 |

可用 `outcome.stats.backend == "cranelift-jit"` 检查实际执行的后端。回归测试遍历编译器注册的纯值原语，对照 JIT 和 MIR 的结果，并覆盖 TCP 挂起后的恢复执行。[JIT 原语与 TCP 恢复测试](../../src/cel-nested-vm/src/cranelift_jit/tests.rs)

## 封装示例

```cer
recv_small_packet(socket: u64): Result<Option<Binary>, String> ->
    std::net::tcp_read_frame2_timeout(socket, 4096, 1000).
```

该封装最多读取一个 4096 字节的 2 字节长度帧，为操作指定 1000 毫秒超时。对端正常结束发送时得到 `Ok(None)`。

## 计时、参数和停机

| 签名 | 行为 |
| --- | --- |
| `std::time::sleep_ms(milliseconds: u64) -> void` | 挂起当前任务至少指定毫秒数，受调用的取消和执行期限约束。 |
| `std::time::monotonic_ms() -> u64` | 读取进程上下文的单调毫秒计数，用于计算间隔与剩余预算。 |
| `std::env::args() -> Vec<String>` | 读取服务或程序传入的参数快照，排除工具选项、源码路径和程序名。 |
| `std::process::wait_shutdown() -> void` | 挂起到停机信号到达，已有信号时立即完成。 |
| `std::process::shutdown_requested() -> bool` | 查询当前服务是否收到停机请求。 |
| `std::process::request_shutdown() -> bool` | 提交停机请求。首次成功设置标志时返回 `true`。 |
| `std::time::monotonic_us() -> u64` | 返回当前进程上下文的单调微秒计数，用于计算间隔。 |
| `std::time::unix_ms() -> i64` | 返回自 Unix 纪元起的有符号毫秒数，系统校时可使时间倒退。 |

### 日期、时间单位与数学函数

| 签名 | 行为 |
| --- | --- |
| `std::math::sin(x: f64) -> f64` | 计算以弧度表示的角的正弦。 |
| `std::math::sqrt(x: f64) -> f64` | 计算平方根，负数会触发执行错误。 |
| `std::math::log(x: f64) -> f64` | 计算自然对数，参数必须大于零且结果有限。 |
| `std::calendar::parse_rfc3339(text: String, unit: atom) -> Result<i64, String>` | 按 RFC 3339 解析含时区的时间戳，返回指定单位的 Unix 时间。 |
| `std::calendar::format_rfc3339(ticks: i64, unit: atom) -> Result<String, String>` | 将指定单位的 Unix 时间格式化为 UTC 的 RFC 3339 时间戳，保留该单位的精度。 |
| `std::time::convert(ticks: i64, from: atom, to: atom) -> Result<i64, String>` | 在 `'second'`、`'millisecond'`、`'microsecond'`、`'nanosecond'` 间换算。降低精度时向下取整。 |

### 标准输入、标准错误和环境变量

先由宿主启用标准输入，`get_line` 和 `get_chars` 才能读取数据。

| 签名 | 行为 |
| --- | --- |
| `std::io::get_line() -> Result<Option<String>, String>` | 从标准输入读取一行 UTF-8 文本，保留换行符。EOF 返回 `None`。 |
| `std::io::get_chars(count: u64) -> Result<Option<String>, String>` | 读取至多 `count` 个 Unicode 标量，返回实际读到的文本。 |
| `std::io::write_stderr(text: String) -> Result<bool, String>` | 将文本写入标准错误输出，成功返回 `true`。 |
| `std::os::getenv(key: String) -> Result<Option<String>, String>` | 从宿主提供给程序的环境变量中取值，缺少该键时返回 `None`。 |

## 文件 I/O

| 签名 | 行为 |
| --- | --- |
| `std::fs::read(path: String, max_bytes: u64) -> Result<Binary, String>` | 读取根目录允许范围内的整个文件。超出 `max_bytes` 返回错误。 |
| `std::fs::read_text(path: String, max_bytes: u64) -> Result<String, String>` | 限量读取文件并严格解码 UTF-8。 |
| `std::fs::write(path: String, bytes: Binary) -> Result<u64, String>` | 创建或截断文件并写入原始字节，返回字节数。 |
| `std::fs::write_text(path: String, text: String) -> Result<u64, String>` | 创建或截断文件并写入 UTF-8，返回字节数。 |
| `std::fs::append(path: String, bytes: Binary) -> Result<u64, String>` | 追加字节并返回本次写入的字节数，文件不存在时创建。 |
| `std::fs::append_text(path: String, text: String) -> Result<u64, String>` | 追加 UTF-8 文本并返回本次写入的字节数，文件不存在时创建。 |
| `std::fs::size(path: String) -> Result<u64, String>` | 返回普通文件当前的字节数。 |
| `std::fs::read_range(path: String, offset: u64, max_bytes: u64) -> Result<Binary, String>` | 从字节偏移开始读至多 max_bytes 个字节，EOF 返回空 Binary。 |

### 路径与目录

| 签名 | 行为 |
| --- | --- |
| `std::fs::absname(path: String) -> Result<String, String>` | 将相对路径转换为 I/O 根目录下的绝对路径。 |
| `std::fs::list_dir(path: String) -> Result<Vec<String>, String>` | 返回目录下的直接子项名称，按名称排序。 |
| `std::fs::read_file_info(path: String) -> Result<{String, u64}, String>` | 返回 `{类型, 字节数}`。类型为 `file`、`directory` 或 `other`。 |
| `std::fs::is_regular(path: String) -> Result<bool, String>` | 检查路径是否为普通文件，路径不存在时返回 `false`。 |
| `std::fs::is_dir(path: String) -> Result<bool, String>` | 检查路径是否为目录，路径不存在时返回 `false`。 |
| `std::fs::make_dir(path: String) -> Result<bool, String>` | 创建一级目录，父目录必须存在。 |
| `std::fs::ensure_dir(path: String) -> Result<bool, String>` | 递归创建给定路径所需的父目录。 |
| `std::fs::del_dir(path: String) -> Result<bool, String>` | 删除一个空目录。 |
| `std::fs::delete(path: String) -> Result<bool, String>` | 删除文件。 |
| `std::fs::rename(path: String, destination: String) -> Result<bool, String>` | 在同一 I/O 根目录内移动文件或目录。 |
| `std::fs::wildcard(pattern: String) -> Result<Vec<String>, String>` | 按通配模式在 I/O 根目录内查找，返回匹配的相对路径。 |

### 文件句柄

| 签名 | 行为 |
| --- | --- |
| `std::file::open(path: String, mode: atom) -> Result<u64, String>` | 打开普通文件，返回句柄。模式为 `'read'`、`'write'`、`'append'` 或 `'read_write'`。`'write'` 会截断文件。 |
| `std::file::read(handle: u64, bytes: u64) -> Result<Option<Binary>, String>` | 从当前位置读取至多 `bytes` 个字节。非零长度读取遇到 EOF 时返回 `None`。 |
| `std::file::read_line(handle: u64) -> Result<Option<Binary>, String>` | 读取一行的原始字节，保留读到的换行符。EOF 返回 `None`。 |
| `std::file::write(handle: u64, bytes: Binary) -> Result<u64, String>` | 写入全部字节并返回写入长度。 |
| `std::file::position(handle: u64, offset: u64) -> Result<u64, String>` | 从文件开头定位到给定字节偏移，返回新的位置。 |
| `std::file::sync(handle: u64) -> Result<bool, String>` | 将文件数据和元数据同步到存储设备。 |
| `std::file::close(handle: u64) -> Result<bool, String>` | 关闭文件，返回是否移除了该句柄。 |

### 磁盘键值表与顺序日志

| 签名 | 行为 |
| --- | --- |
| `std::store::open(path: String, mode: atom, keypos: u64) -> Result<u64, String>` | 打开或新建磁盘存储。`'set'` 为键值表，`'log'` 为顺序日志。重新打开时会校验模式及键位置。 |
| `std::store::get(id: u64, key: Binary) -> Result<Option<Binary>, String>` | 按键读取键值表的记录，键不存在时返回 `None`。 |
| `std::store::put(id: u64, key: Binary, value: Binary) -> Result<bool, String>` | 插入或替换该键对应的二进制记录。 |
| `std::store::remove(id: u64, key: Binary) -> Result<bool, String>` | 按键删除记录，返回是否删除了已有记录。 |
| `std::store::append(id: u64, data: Binary) -> Result<u64, String>` | 向顺序日志追加记录并返回其索引，首条记录索引为 0。 |
| `std::store::read(id: u64, index: u64) -> Result<Option<Binary>, String>` | 按索引读取日志记录，记录不存在时返回 `None`。 |
| `std::store::sync(id: u64) -> Result<bool, String>` | 提交同步事务，成功返回 `true`。 |
| `std::store::close(id: u64) -> Result<bool, String>` | 关闭存储句柄，返回是否移除了句柄。 |

## UDP 数据报

| 签名 | 行为 |
| --- | --- |
| `std::udp::open(port: u64, ip: String) -> Result<u64, String>` | 绑定本地 IP 和端口，返回 UDP 套接字句柄。端口 0 由系统分配。 |
| `std::udp::local_addr(socket: u64) -> Result<{String, u64}, String>` | 返回套接字绑定的本地 IP 与端口。 |
| `std::udp::send(socket: u64, ip: String, port: u64, data: Binary) -> Result<u64, String>` | 向指定 IP 和端口发送一个数据报，返回发送的字节数。 |
| `std::udp::recv(socket: u64, limit: u64) -> Result<{String, u64, Binary}, String>` | 接收一个数据报，返回 `{来源 IP, 来源端口, 内容}`。`limit` 为 0 时使用宿主上限，超限的数据报被丢弃并返回 `Err`。 |
| `std::udp::close(socket: u64) -> Result<bool, String>` | 关闭 UDP 套接字，重复关闭返回 `false`。 |

## TCP、TLS 和 DNS

监听与直连地址使用 `IP:port`，IPv6 地址用方括号。操作最大长度由调用预算、宿主 `max_bytes` 和帧或平台表示共同决定。分隔符、长度前缀与已读的后续字节由 socket 驱动维护。[驱动配置](../../src/cel-nested-vm/src/std_io.rs)

| 签名 | 行为 |
| --- | --- |
| `std::net::tcp_exchange(address: String, request: Binary, max_bytes: u64) -> Result<Binary, String>` | 连接、发送请求、关闭写半边，再读取响应直到 EOF。限制响应长度。 |
| `std::net::tcp_listen(address: String) -> Result<u64, String>` | 绑定数值 IP 地址与端口，返回监听器句柄。端口 0 由系统分配。 |
| `std::net::tls_listen(address: String, certificate: String, key: String) -> Result<u64, String>` | 绑定 TLS 监听器，证书链与私钥使用 PEM。通过 `tcp_accept` 接收连接。 |
| `std::net::tls_connect(address: String, server_name: String) -> Result<u64, String>` | 以编译进来的公共根证书验证服务。`server_name` 用于 SNI 与证书验证，握手成功才返回。 |
| `std::net::tls_connect_with_ca(address: String, server_name: String, ca: String) -> Result<u64, String>` | 以指定的 PEM CA 验证服务，其余连接与握手语义同 `tls_connect`。 |
| `std::net::tcp_connect(address: String) -> Result<u64, String>` | 连接数值 IP 地址与端口，返回连接句柄。 |
| `std::net::tcp_accept(listener: u64) -> Result<u64, String>` | 在监听器上等待一个连接。多个任务可以使用同一个监听器。 |
| `std::net::tcp_accept_or_shutdown(listener: u64) -> Result<u64, String>` | 等待连接或服务停机。停机返回 `Err`。 |
| `std::net::tcp_read_frame_or_shutdown(socket: u64, max_bytes: u64) -> Result<Option<Binary>, String>` | 读取 4 字节长度帧，正常 EOF 或停机返回 `Ok(None)`。 |
| `std::net::tcp_read_frame2_or_shutdown(socket: u64, max_bytes: u64) -> Result<Option<Binary>, String>` | 读取 2 字节长度帧，正常 EOF 或停机返回 `Ok(None)`。 |
| `std::net::tcp_read_line_or_shutdown(socket: u64, max_bytes: u64) -> Result<Option<Binary>, String>` | 读取一行，正常 EOF 或停机返回 `Ok(None)`。 |
| `std::net::tcp_read(socket: u64, max_bytes: u64) -> Result<Binary, String>` | 读取当前可用的一段字节，最多 `max_bytes`。正常 EOF 返回空 `Binary`。 |
| `std::net::tcp_read_exact(socket: u64, bytes: u64) -> Result<Binary, String>` | 读取正好 `bytes` 个字节，提前 EOF 返回错误。 |
| `std::net::tcp_read_exact_or_shutdown(socket: u64, bytes: u64) -> Result<Binary, String>` | 读取正好 `bytes` 个字节。提前 EOF 或停机返回错误。 |
| `std::net::tcp_write(socket: u64, bytes: Binary) -> Result<u64, String>` | 写入全部原始字节，成功返回正文长度。 |
| `std::net::tcp_close(socket: u64) -> Result<bool, String>` | 关闭连接或监听器。句柄已失效时返回 `Ok(false)`。 |
| `std::net::tcp_local_addr(socket: u64) -> Result<String, String>` | 查询连接或监听器的本地地址。 |
| `std::net::tcp_peer_addr(socket: u64) -> Result<String, String>` | 查询连接对端地址。监听器没有对端。 |
| `std::net::tcp_read_frame(socket: u64, max_bytes: u64) -> Result<Option<Binary>, String>` | 读取一个 4 字节大端长度帧。结果去掉长度头。 |
| `std::net::tcp_write_frame(socket: u64, bytes: Binary) -> Result<u64, String>` | 在正文前加 4 字节大端长度头并发送，返回正文长度。 |
| `std::net::tcp_read_frame2(socket: u64, max_bytes: u64) -> Result<Option<Binary>, String>` | 读取一个 2 字节大端长度帧。结果去掉长度头。 |
| `std::net::tcp_write_frame2(socket: u64, bytes: Binary) -> Result<u64, String>` | 在正文前加 2 字节大端长度头并发送，正文最多 65535 字节。 |
| `std::net::tcp_read_line(socket: u64, max_bytes: u64) -> Result<Option<Binary>, String>` | 读取 LF 终止的行，结果去掉 LF。 |
| `std::net::tcp_write_line(socket: u64, bytes: Binary) -> Result<u64, String>` | 发送一行并追加 LF。正文已有 LF 时返回错误。 |
| `std::net::tcp_read_until(socket: u64, delimiter: Binary, max_bytes: u64) -> Result<Option<Binary>, String>` | 读到指定分隔符，结果包含分隔符。分隔符长度为 1–8 字节。 |
| `std::net::tcp_read_until_or_shutdown(socket: u64, delimiter: Binary, max_bytes: u64) -> Result<Option<Binary>, String>` | 读到分隔符，正常 EOF 或停机返回 `Ok(None)`。 |
| `std::net::resolve(host: String, port: u64) -> Result<Vec<String>, String>` | 解析域名与端口，返回去重后的数值 IP 地址加端口，最多 16 条。 |
| `std::net::tcp_nodelay(socket: u64) -> Result<bool, String>` | 读取已连接 TCP 或 TLS 套接字的 TCP_NODELAY 设置。 |
| `std::net::tcp_set_nodelay(socket: u64, enabled: bool) -> Result<bool, String>` | 设置已连接 TCP 或 TLS 套接字的 TCP_NODELAY，成功返回 Ok(true)。 |
| `std::net::tcp_read_or_shutdown(socket: u64, max_bytes: u64) -> Result<Binary, String>` | 读取一段原始字节，正常 EOF 返回空 Binary，服务关闭返回 Err。 |
| `std::net::tcp_set_active(socket: u64, mode: u64, count: u64, packet: u64, max_bytes: u64) -> Result<bool, String>` | 控制 Actor 设置 0 被动、1 单次、2 持续或 3 计数模式。计数模式传 1–32767，其他模式传 0。packet 为 0 原始、1 行、2 或 4 字节长度头。 |

主动读取使用控制 Actor 的无返回值处理器 `TcpEvent(socket: u64, kind: u64, data: Binary)`。kind 是数据 0、额度耗尽 1、EOF 2 或错误 3。仅计数模式发送额度耗尽消息，已完成的数据按收取顺序进入邮箱。切回被动读取时，运行时保留正在组装的帧。用 `tcp:active`、`active_once`、`active_n`、`passive` 可以省去底层的模式编号。

## UTF-8 和二进制

编解码和拼接遵循对应的长度、表示和资源约束。Hex 编码每个输入字节产生两个字符。大值操作使用[值与 codec 配置](../language/语义契约.md#值布局与资源预算)及执行内存预算。

| 签名 | 行为 |
| --- | --- |
| `std::text::encode_utf8(text: String) -> Binary` | 使用 UTF-8 将字符串转换为字节。 |
| `std::text::decode_utf8(bytes: Binary) -> Result<String, String>` | 严格校验 UTF-8。非法编码返回 `Err`。 |
| `std::binary::hex_encode(bytes: Binary) -> String` | 生成小写 Hex 文本，每字节两个字符。 |
| `std::binary::hex_decode(text: String) -> Result<Binary, String>` | 解码偶数个十六进制字符。支持大小写，拒绝空白和符号。 |
| `std::binary::concat(left: Binary, right: Binary) -> Result<Binary, String>` | 依顺序拼接两个字节串。超过 codec 限额时报执行错误。 |
| `std::binary::concat_parts(parts: Vec<Binary>) -> Result<Binary, String>` | 依顺序拼接所有字节串。超过 codec 限额时报执行错误。 |
| `std::binary::base64_encode(bytes: Binary) -> String` | 使用标准字母表编码 Base64，末尾按需添加填充。 |
| `std::binary::base64_decode(text: String) -> Result<Binary, String>` | 解码带标准填充的 Base64。非法字符、空白或错误的填充返回 Err。 |
| `std::binary::base64_encode_bytes(bytes: Binary) -> Binary` | 编码标准 Base64 并直接输出 ASCII `Binary`，免除 `String` 中转。 |
| `std::binary::base64_decode_bytes(bytes: Binary) -> Result<Binary, String>` | 直接解码标准 Base64 `Binary` 切片。非法字符或错误填充返回 `Err`。 |
| `std::binary::base64url_encode(bytes: Binary) -> String` | 使用 URL 安全字母表编码 Base64，省略填充。 |
| `std::binary::base64url_decode(text: String) -> Result<Binary, String>` | 解码无填充的 URL 安全 Base64。非法输入返回 Err。 |
| `std::binary::find(bytes: Binary, pattern: Binary) -> Option<u64>` | 返回首次匹配的字节偏移。空模式匹配偏移 0。 |
| `std::binary::starts_with(bytes: Binary, prefix: Binary) -> bool` | 按原始字节比较前缀。 |
| `std::binary::ends_with(bytes: Binary, suffix: Binary) -> bool` | 按原始字节比较后缀。 |
| `std::text::trim(text: String) -> String` | 去掉两端的 Unicode 空白。 |
| `std::text::lower_ascii(text: String) -> String` | 将 ASCII 大写字母转为小写，保留其他字符。 |
| `std::text::upper_ascii(text: String) -> String` | 将 ASCII 小写字母转为大写，保留其他字符。 |
| `std::text::byte_at(text: String, index: u64) -> u64` | 按字节下标 `O(1)` 读取 UTF-8 字符串的单个无符号字节值（越界触发值错误）。 |
| `std::text::join(parts: Vec<String>, separator: String) -> String` | 单遍统计总字节长度并一次性预分配拼接字符串列表。 |

### 字素、大小写与文本转换

| 签名 | 行为 |
| --- | --- |
| `std::text::split(text: String, separator: String, direction: atom) -> Vec<String>` | 按分隔串切分。`'leading'`、`'trailing'`、`'all'` 分别取首次、末次或全部匹配。 |
| `std::text::replace(text: String, pattern: String, replacement: String, direction: atom) -> String` | 按 `'leading'`、`'trailing'` 或 `'all'` 替换首次、末次或全部匹配。空模式保留原文。 |
| `std::text::lexemes(text: String, separators: Vec<String>) -> Vec<String>` | 按给定字素分词并丢弃空片段。每个分隔符必须恰好包含一个字素簇。 |
| `std::text::to_integer(text: String) -> Result<{i64, String}, String>` | 解析有符号十进制整数前缀，返回数值和剩余文本。缺少数字或溢出时返回 `Err`。 |
| `std::text::to_float(text: String) -> Result<{f64, String}, String>` | 解析带小数点的十进制浮点前缀，可带指数。返回数值和剩余文本。 |
| `std::unicode::grapheme_length(text: String) -> u64` | 按 Unicode 扩展字素簇统计长度。 |
| `std::unicode::graphemes(text: String) -> Vec<String>` | 将文本拆为 Unicode 扩展字素簇。 |
| `std::unicode::next_grapheme(text: String) -> Option<{String, String}>` | 返回首个字素簇与剩余文本。空串返回 `None`。 |
| `std::unicode::casefold(text: String) -> String` | 执行 Unicode 大小写折叠，适用于忽略大小写的比较。 |
| `std::unicode::lowercase(text: String) -> String` | 返回 Unicode 小写文本。 |
| `std::unicode::uppercase(text: String) -> String` | 返回 Unicode 大写文本。 |
| `std::unicode::nfc(text: String) -> Binary` | 将文本规范化为 NFC，返回 UTF-8 字节。 |
| `std::unicode::nfd(text: String) -> Binary` | 将文本规范化为 NFD，返回 UTF-8 字节。 |

### URI 引用

| 签名 | 行为 |
| --- | --- |
| `std::uri::normalize(uri: String) -> Result<String, String>` | 按 RFC 3986 规范化绝对 URI，处理大小写、转义和点路径段。 |
| `std::uri::resolve(reference: String, base: String) -> Result<String, String>` | 按 RFC 3986 将 URI 引用解析到不带片段的绝对基址上。 |
| `std::uri::percent_encode(text: String) -> String` | 按 RFC 3986 非保留字符集执行单遍百分号编码。 |
| `std::uri::percent_decode(text: String) -> Result<String, String>` | 单遍解码百分号转义序列并校验 UTF-8 合法性。 |
| `std::uri::compose_query(pairs: Vec<{String, String}>) -> String` | 将 `{键, 值}` 列表按 `application/x-www-form-urlencoded` 编码为查询串。 |
| `std::uri::dissect_query(query: String) -> Result<Vec<{String, String}>, String>` | 单遍解析 URL 查询串并返回解码后的 `{键, 值}` 列表。 |

## JSON

JSON 文本、嵌套深度与节点规模使用编解码、类型深度和 wire 节点预算。`Json` 的内部布局由运行时管理。[JSON 编解码](../../src/celc-mir/src/codecs.rs)

| 签名 | 行为 |
| --- | --- |
| `std::json::parse(text: String) -> Result<Json, String>` | 解析完整 JSON 文本。拒绝重复键和尾随内容。 |
| `std::json::stringify(value: Json) -> String` | 把 `Json` 转为紧凑 JSON 文本，对象键按顺序写出。 |
| `std::json::null() -> Json` | 构造 JSON null。 |
| `std::json::boolean(value: bool) -> Json` | 构造 JSON 布尔值。 |
| `std::json::integer(value: i64) -> Json` | 构造 JSON 有符号整数。 |
| `std::json::unsigned(value: u64) -> Json` | 构造 JSON 无符号整数。 |
| `std::json::string(value: String) -> Json` | 构造 JSON 字符串。 |
| `std::json::array(values: Vec<Json>) -> Json` | 将 `Vec<Json>` 转为 JSON 数组。 |
| `std::json::object(fields: Map<String, Json>) -> Json` | 将字符串键的 `Map` 转为 JSON 对象。 |
| `std::json::get(object: Json, key: String) -> Option<Json>` | 按键查找对象字段。缺失或非对象返回 `None`。 |
| `std::json::at(array: Json, index: u64) -> Option<Json>` | 按从零开始的下标查找数组元素。越界或非数组返回 `None`。 |
| `std::json::as_string(value: Json) -> Option<String>` | 读取 JSON 字符串。其它类型返回 `None`。 |
| `std::json::as_i64(value: Json) -> Option<i64>` | 读取可表示为 `i64` 的 JSON 整数。其它值返回 `None`。 |
| `std::json::as_u64(value: Json) -> Option<u64>` | 读取可表示为 `u64` 的 JSON 整数。其它值返回 `None`。 |
| `std::json::as_bool(value: Json) -> Option<bool>` | 读取 JSON 布尔值。其它类型返回 `None`。 |
| `std::json::is_null(value: Json) -> bool` | 判断 `Json` 是否为 null。 |
| `std::json::len(value: Json) -> Option<u64>` | 获取数组或对象的元素个数。其它类型返回 `None`。 |
| `std::json::float64(value: f64) -> Result<Json, String>` | 构造有限浮点数，NaN 和无穷大返回 Err。 |
| `std::json::as_f64(value: Json) -> Option<f64>` | 把 JSON 数字转换为有限 f64，可能按浮点精度舍入。 |
| `std::json::keys(value: Json) -> Option<Vec<String>>` | 返回按字典序排列的对象键，其他类型返回 None。 |

## 配置

解析输入受 codec 字节预算限制。源节名与键最长 192 字节，使用相应的 ASCII 名称规则。重复的完整键报错。[解析实现](../../src/celc-mir/src/codecs.rs)

| 签名 | 行为 |
| --- | --- |
| `std::config::parse(text: String) -> Result<Json, String>` | 把配置文本解析为以字符串为值的对象。节名与键组合成扁平路径。 |
| `std::config::merge(base: Json, overlay: Json) -> Result<Json, String>` | 递归合并两个配置对象，右侧覆盖同名值。 |
| `std::config::get(config: Json, path: String) -> Option<Json>` | 按配置路径查值。先查完整键，再按点分隔访问嵌套对象。 |
| `std::config::string(config: Json, path: String, default: String) -> String` | 读字符串，也可把数值和布尔值转换成文本。缺失或非标量用默认值。 |
| `std::config::integer(config: Json, path: String, default: i64) -> Result<i64, String>` | 读取 `i64` 配置。缺失用默认值，格式无效返回 `Err`。 |
| `std::config::boolean(config: Json, path: String, default: bool) -> Result<bool, String>` | 读取布尔配置。缺失用默认值，格式无效返回 `Err`。 |
| `std::config::required(config: Json, path: String) -> Result<String, String>` | 读取必填字符串。缺失或类型错误返回 `Err`。 |
| `std::config::keys(config: Json) -> Result<Vec<String>, String>` | 列出顶层键，按键排序。 |
| `std::config::set(config: Json, path: String, value: String) -> Result<Json, String>` | 在配置对象中设置字符串值并返回新对象。 |

## HTTP/1.x 报文

HTTP/1 头部默认预算为 256 KiB 和 1024 个头字段，分别由 `CEL_HTTP_MAX_HEADER_BYTES` 和 `CEL_HTTP_MAX_HEADERS`（兼容旧名 `UCELL_HTTP_MAX_*`）在首次使用时配置。完整报文解析的实现上限为 64 MiB。限量头部函数接收本次字节预算。头部解析可报告 `chunked`，调用者收齐分块后可单独解码。完整请求和响应解析使用已知长度，头部解析拒绝同时出现的 Transfer-Encoding 和 Content-Length。[实现](../../src/celc-mir/src/http.rs)

| 签名 | 行为 |
| --- | --- |
| `std::http::parse_head(data: Binary) -> Result<Json, String>` | 解析 HTTP/1.x 请求起始行和头部，可在正文到达前调用。 |
| `std::http::max_header_bytes() -> u64` | 读取当前进程的 HTTP/1 默认头部字节预算。 |
| `std::http::parse_head_limited(data: Binary, max_bytes: u64) -> Result<Json, String>` | 按调用者给出的字节预算解析请求头。 |
| `std::http::parse_request(data: Binary) -> Result<Json, String>` | 解析带已知长度正文的完整 HTTP/1.x 请求，返回消费字节数，正文表示为 Hex。 |
| `std::http::parse_response_head(data: Binary) -> Result<Json, String>` | 解析 HTTP/1.x 响应状态行和头部，报告长度和传输编码。 |
| `std::http::parse_response_head_limited(data: Binary, max_bytes: u64) -> Result<Json, String>` | 按调用者给出的字节预算解析响应头。 |
| `std::http::parse_response(data: Binary) -> Result<Json, String>` | 解析带已知长度正文的完整 HTTP/1.x 响应，返回消费字节数，正文表示为 Hex。 |
| `std::http::build_response(status: u64, headers: Json, body: Binary) -> Result<Binary, String>` | 按状态码、头字段和正文构造 HTTP/1.1 响应，并生成长度与连接头。 |
| `std::http::build_request(method: String, target: String, host: String, headers: Json, body: Binary) -> Result<Binary, String>` | 按方法、目标路径、Host、头字段和正文构造 HTTP/1.1 请求。自动生成 Host 和 Content-Length。 |
| `std::http::chunk_size(line: Binary) -> Result<u64, String>` | 按十六进制解释 HTTP 分块长度行，忽略分块扩展。 |
| `std::http::decode_chunked(data: Binary, max_bytes: u64) -> Result<Binary, String>` | 解码完整 chunked 正文，校验终止块、尾字段与解码字节上限。 |
| `std::http::header(message: Json, name: String) -> Option<String>` | 按不区分 ASCII 大小写的名字读取已解析报文的头字段。 |
| `std::http::encode_chunked(body: Binary) -> Result<Binary, String>` | 把最多 64 MiB 的正文编码为分块正文，包含终止块。 |

## I/O 超时变体

| 签名 | 行为 |
| --- | --- |
| `std::fs::read_timeout(path: String, max_bytes: u64, timeout_ms: u64) -> Result<Binary, String>` | 与 `std::fs::read` 行为相同，按操作限定等待时间。 |
| `std::fs::read_text_timeout(path: String, max_bytes: u64, timeout_ms: u64) -> Result<String, String>` | 与 `std::fs::read_text` 行为相同，按操作限定等待时间。 |
| `std::fs::write_timeout(path: String, bytes: Binary, timeout_ms: u64) -> Result<u64, String>` | 与 `std::fs::write` 行为相同，按操作限定等待时间。 |
| `std::fs::write_text_timeout(path: String, text: String, timeout_ms: u64) -> Result<u64, String>` | 与 `std::fs::write_text` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_exchange_timeout(address: String, request: Binary, max_bytes: u64, timeout_ms: u64) -> Result<Binary, String>` | 与 `std::net::tcp_exchange` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_listen_timeout(address: String, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_listen` 行为相同，按操作限定等待时间。 |
| `std::net::tls_listen_timeout(address: String, certificate: String, key: String, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tls_listen` 行为相同，按操作限定等待时间。 |
| `std::net::tls_connect_timeout(address: String, server_name: String, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tls_connect` 行为相同，按操作限定等待时间。 |
| `std::net::tls_connect_with_ca_timeout(address: String, server_name: String, ca: String, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tls_connect_with_ca` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_connect_timeout(address: String, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_connect` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_accept_timeout(listener: u64, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_accept` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_accept_or_shutdown_timeout(listener: u64, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_accept_or_shutdown` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_frame_or_shutdown_timeout(socket: u64, max_bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 与 `std::net::tcp_read_frame_or_shutdown` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_frame2_or_shutdown_timeout(socket: u64, max_bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 与 `std::net::tcp_read_frame2_or_shutdown` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_line_or_shutdown_timeout(socket: u64, max_bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 与 `std::net::tcp_read_line_or_shutdown` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_timeout(socket: u64, max_bytes: u64, timeout_ms: u64) -> Result<Binary, String>` | 与 `std::net::tcp_read` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_exact_timeout(socket: u64, bytes: u64, timeout_ms: u64) -> Result<Binary, String>` | 与 `std::net::tcp_read_exact` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_exact_or_shutdown_timeout(socket: u64, bytes: u64, timeout_ms: u64) -> Result<Binary, String>` | 与 `std::net::tcp_read_exact_or_shutdown` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_write_timeout(socket: u64, bytes: Binary, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_write` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_write_vectored(socket: u64, chunks: Vec<Binary>) -> Result<u64, String>` | 通过操作系统向量写（`writev`/`WSASend`）零拷贝发送多个 `Binary` 片段，返回总写入字节数。 |
| `std::net::tcp_write_vectored_timeout(socket: u64, chunks: Vec<Binary>, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_write_vectored` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_close_timeout(socket: u64, timeout_ms: u64) -> Result<bool, String>` | 与 `std::net::tcp_close` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_local_addr_timeout(socket: u64, timeout_ms: u64) -> Result<String, String>` | 与 `std::net::tcp_local_addr` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_peer_addr_timeout(socket: u64, timeout_ms: u64) -> Result<String, String>` | 与 `std::net::tcp_peer_addr` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_frame_timeout(socket: u64, max_bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 与 `std::net::tcp_read_frame` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_write_frame_timeout(socket: u64, bytes: Binary, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_write_frame` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_frame2_timeout(socket: u64, max_bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 与 `std::net::tcp_read_frame2` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_write_frame2_timeout(socket: u64, bytes: Binary, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_write_frame2` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_line_timeout(socket: u64, max_bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 与 `std::net::tcp_read_line` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_write_line_timeout(socket: u64, bytes: Binary, timeout_ms: u64) -> Result<u64, String>` | 与 `std::net::tcp_write_line` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_until_timeout(socket: u64, delimiter: Binary, max_bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 与 `std::net::tcp_read_until` 行为相同，按操作限定等待时间。 |
| `std::net::tcp_read_until_or_shutdown_timeout(socket: u64, delimiter: Binary, max_bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 与 `std::net::tcp_read_until_or_shutdown` 行为相同，按操作限定等待时间。 |
| `std::net::resolve_timeout(host: String, port: u64, timeout_ms: u64) -> Result<Vec<String>, String>` | 与 `std::net::resolve` 行为相同，按操作限定等待时间。 |
| `std::fs::append_timeout(path: String, bytes: Binary, timeout_ms: u64) -> Result<u64, String>` | 追加字节并返回本次写入的字节数，文件不存在时创建。使用毫秒超时。 |
| `std::fs::append_text_timeout(path: String, text: String, timeout_ms: u64) -> Result<u64, String>` | 追加 UTF-8 文本并返回本次写入的字节数，文件不存在时创建。使用毫秒超时。 |
| `std::fs::size_timeout(path: String, timeout_ms: u64) -> Result<u64, String>` | 返回普通文件当前的字节数。使用毫秒超时。 |
| `std::fs::read_range_timeout(path: String, offset: u64, max_bytes: u64, timeout_ms: u64) -> Result<Binary, String>` | 从字节偏移开始读至多 max_bytes 个字节，EOF 返回空 Binary。使用毫秒超时。 |
| `std::net::tcp_nodelay_timeout(socket: u64, timeout_ms: u64) -> Result<bool, String>` | 读取已连接 TCP 或 TLS 套接字的 TCP_NODELAY 设置。使用毫秒超时。 |
| `std::net::tcp_set_nodelay_timeout(socket: u64, enabled: bool, timeout_ms: u64) -> Result<bool, String>` | 设置已连接 TCP 或 TLS 套接字的 TCP_NODELAY，成功返回 Ok(true)。使用毫秒超时。 |
| `std::net::tcp_read_or_shutdown_timeout(socket: u64, max_bytes: u64, timeout_ms: u64) -> Result<Binary, String>` | 读取一段原始字节，正常 EOF 返回空 Binary，服务关闭返回 Err。使用毫秒超时。 |
| `std::net::tcp_set_active_timeout(socket: u64, mode: u64, count: u64, packet: u64, max_bytes: u64, timeout_ms: u64) -> Result<bool, String>` | 以毫秒超时设置主动模式。 |

### 标准流、文件、存储、UDP 与随机字节

| 签名 | 行为 |
| --- | --- |
| `std::io::get_line_timeout(timeout_ms: u64) -> Result<Option<String>, String>` | 为 `std::io::get_line` 设置操作超时。 |
| `std::io::get_chars_timeout(count: u64, timeout_ms: u64) -> Result<Option<String>, String>` | 为 `std::io::get_chars` 设置操作超时。 |
| `std::io::write_stderr_timeout(text: String, timeout_ms: u64) -> Result<bool, String>` | 为 `std::io::write_stderr` 设置操作超时。 |
| `std::os::getenv_timeout(key: String, timeout_ms: u64) -> Result<Option<String>, String>` | 为 `std::os::getenv` 设置操作超时。 |
| `std::fs::absname_timeout(path: String, timeout_ms: u64) -> Result<String, String>` | 为 `std::fs::absname` 设置操作超时。 |
| `std::fs::list_dir_timeout(path: String, timeout_ms: u64) -> Result<Vec<String>, String>` | 为 `std::fs::list_dir` 设置操作超时。 |
| `std::fs::read_file_info_timeout(path: String, timeout_ms: u64) -> Result<{String, u64}, String>` | 为 `std::fs::read_file_info` 设置操作超时。 |
| `std::fs::is_regular_timeout(path: String, timeout_ms: u64) -> Result<bool, String>` | 为 `std::fs::is_regular` 设置操作超时。 |
| `std::fs::is_dir_timeout(path: String, timeout_ms: u64) -> Result<bool, String>` | 为 `std::fs::is_dir` 设置操作超时。 |
| `std::fs::make_dir_timeout(path: String, timeout_ms: u64) -> Result<bool, String>` | 为 `std::fs::make_dir` 设置操作超时。 |
| `std::fs::ensure_dir_timeout(path: String, timeout_ms: u64) -> Result<bool, String>` | 为 `std::fs::ensure_dir` 设置操作超时。 |
| `std::fs::del_dir_timeout(path: String, timeout_ms: u64) -> Result<bool, String>` | 为 `std::fs::del_dir` 设置操作超时。 |
| `std::fs::delete_timeout(path: String, timeout_ms: u64) -> Result<bool, String>` | 为 `std::fs::delete` 设置操作超时。 |
| `std::fs::rename_timeout(path: String, destination: String, timeout_ms: u64) -> Result<bool, String>` | 为 `std::fs::rename` 设置操作超时。 |
| `std::fs::wildcard_timeout(pattern: String, timeout_ms: u64) -> Result<Vec<String>, String>` | 为 `std::fs::wildcard` 设置操作超时。 |
| `std::file::open_timeout(path: String, mode: atom, timeout_ms: u64) -> Result<u64, String>` | 为 `std::file::open` 设置操作超时。 |
| `std::file::read_timeout(handle: u64, bytes: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 为 `std::file::read` 设置操作超时。 |
| `std::file::read_line_timeout(handle: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 为 `std::file::read_line` 设置操作超时。 |
| `std::file::write_timeout(handle: u64, bytes: Binary, timeout_ms: u64) -> Result<u64, String>` | 为 `std::file::write` 设置操作超时。 |
| `std::file::position_timeout(handle: u64, offset: u64, timeout_ms: u64) -> Result<u64, String>` | 为 `std::file::position` 设置操作超时。 |
| `std::file::sync_timeout(handle: u64, timeout_ms: u64) -> Result<bool, String>` | 为 `std::file::sync` 设置操作超时。 |
| `std::file::close_timeout(handle: u64, timeout_ms: u64) -> Result<bool, String>` | 为 `std::file::close` 设置操作超时。 |
| `std::store::open_timeout(path: String, mode: atom, keypos: u64, timeout_ms: u64) -> Result<u64, String>` | 为 `std::store::open` 设置操作超时。 |
| `std::store::get_timeout(id: u64, key: Binary, timeout_ms: u64) -> Result<Option<Binary>, String>` | 为 `std::store::get` 设置操作超时。 |
| `std::store::put_timeout(id: u64, key: Binary, value: Binary, timeout_ms: u64) -> Result<bool, String>` | 为 `std::store::put` 设置操作超时。 |
| `std::store::remove_timeout(id: u64, key: Binary, timeout_ms: u64) -> Result<bool, String>` | 为 `std::store::remove` 设置操作超时。 |
| `std::store::append_timeout(id: u64, data: Binary, timeout_ms: u64) -> Result<u64, String>` | 为 `std::store::append` 设置操作超时。 |
| `std::store::read_timeout(id: u64, index: u64, timeout_ms: u64) -> Result<Option<Binary>, String>` | 为 `std::store::read` 设置操作超时。 |
| `std::store::sync_timeout(id: u64, timeout_ms: u64) -> Result<bool, String>` | 为 `std::store::sync` 设置操作超时。 |
| `std::store::close_timeout(id: u64, timeout_ms: u64) -> Result<bool, String>` | 为 `std::store::close` 设置操作超时。 |
| `std::udp::open_timeout(port: u64, ip: String, timeout_ms: u64) -> Result<u64, String>` | 为 `std::udp::open` 设置操作超时。 |
| `std::udp::local_addr_timeout(socket: u64, timeout_ms: u64) -> Result<{String, u64}, String>` | 为 `std::udp::local_addr` 设置操作超时。 |
| `std::udp::send_timeout(socket: u64, ip: String, port: u64, data: Binary, timeout_ms: u64) -> Result<u64, String>` | 为 `std::udp::send` 设置操作超时。 |
| `std::udp::recv_timeout(socket: u64, limit: u64, timeout_ms: u64) -> Result<{String, u64, Binary}, String>` | 为 `std::udp::recv` 设置操作超时。 |
| `std::udp::close_timeout(socket: u64, timeout_ms: u64) -> Result<bool, String>` | 为 `std::udp::close` 设置操作超时。 |
| `std::crypto::strong_rand_bytes_timeout(count: u64, timeout_ms: u64) -> Result<Binary, String>` | 为 `std::crypto::strong_rand_bytes` 设置操作超时。 |

## HTTP/2、HTTP/3 和 WebSocket 会话

连接和监听地址使用数值 IP 与端口。HTTP/2 明文使用 prior knowledge，客户端以空 server_name、服务端以空证书和密钥选用明文。TLS 模式协商 h2。HTTP/3 使用 QUIC、TLS 和 h3 ALPN，服务端需要 PEM 证书和密钥。wss 和 HTTPS 客户端验证服务名，ca 为空时使用公共根证书。文件描述符及会话、请求句柄受宿主容量限制。异步操作需要 I/O 权限。

HTTP 请求头参数是按名称、值交替排列的 Binary，可保留重复字段。会话允许多个请求流，各原语按完整正文收发，正文受宿主 max_bytes 限制。应用可读初始头字段，协议层消费尾字段。HTTP/2 和 HTTP/3 的 `.cer` 请求接口要求绝对 URI。头字段总量最多 16 KiB，出站最多 100 对。HTTP 的 `send_request` 封装调用 `request` 原语。WebSocket 的消息载荷支持文本、二进制、Close、Ping 和 Pong，分别使用操作码 1、2、8、9、10。优雅关闭时发送 Close 并接收对端 Close，close(handle) 直接释放本地资源。WebSocket 的 `send_message` 封装调用 `send` 原语。子协议协商以及握手完成后的请求目标和头字段由 `connect_protocols`、`accept_protocols`、`handshake_info` 提供。

### http2

| 签名 | 行为 |
| --- | --- |
| `std::http2::listen(address: String, certificate: String, key: String) -> Result<u64, String>` | 监听指定地址。 |
| `std::http2::listen_timeout(address: String, certificate: String, key: String, timeout_ms: u64) -> Result<u64, String>` | 监听指定地址。使用毫秒超时。 |
| `std::http2::local_addr(listener: u64) -> Result<String, String>` | 返回监听地址和实际端口。 |
| `std::http2::local_addr_timeout(listener: u64, timeout_ms: u64) -> Result<String, String>` | 返回监听地址和实际端口。使用毫秒超时。 |
| `std::http2::connect(address: String, server_name: String, ca: String) -> Result<u64, String>` | 建立客户端会话。 |
| `std::http2::connect_timeout(address: String, server_name: String, ca: String, timeout_ms: u64) -> Result<u64, String>` | 建立客户端会话。使用毫秒超时。 |
| `std::http2::accept(listener: u64) -> Result<u64, String>` | 接收并建立服务端会话。 |
| `std::http2::accept_timeout(listener: u64, timeout_ms: u64) -> Result<u64, String>` | 接收并建立服务端会话。使用毫秒超时。 |
| `std::http2::request(session: u64, method: String, uri: String, headers: Vec<Binary>, body: Binary) -> Result<Vec<Binary>, String>` | 发送请求并读取响应，结果依次为状态码 ASCII、正文、重复的字段名与值。 |
| `std::http2::request_timeout(session: u64, method: String, uri: String, headers: Vec<Binary>, body: Binary, timeout_ms: u64) -> Result<Vec<Binary>, String>` | 发送请求并读取响应，结果依次为状态码 ASCII、正文、重复的字段名与值。使用毫秒超时。 |
| `std::http2::accept_request(session: u64) -> Result<u64, String>` | 取得下一个请求句柄。 |
| `std::http2::accept_request_timeout(session: u64, timeout_ms: u64) -> Result<u64, String>` | 取得下一个请求句柄。使用毫秒超时。 |
| `std::http2::read_request(request: u64) -> Result<Vec<Binary>, String>` | 读取请求的方法、URI、正文以及重复的字段名与值。 |
| `std::http2::read_request_timeout(request: u64, timeout_ms: u64) -> Result<Vec<Binary>, String>` | 读取请求的方法、URI、正文以及重复的字段名与值。使用毫秒超时。 |
| `std::http2::respond(request: u64, status: u64, headers: Vec<Binary>, body: Binary) -> Result<bool, String>` | 回复请求并释放请求句柄。 |
| `std::http2::respond_timeout(request: u64, status: u64, headers: Vec<Binary>, body: Binary, timeout_ms: u64) -> Result<bool, String>` | 回复请求并释放请求句柄。使用毫秒超时。 |
| `std::http2::close(handle: u64) -> Result<bool, String>` | 释放监听器、会话或请求。 |
| `std::http2::close_timeout(handle: u64, timeout_ms: u64) -> Result<bool, String>` | 释放监听器、会话或请求。使用毫秒超时。 |

### http3

| 签名 | 行为 |
| --- | --- |
| `std::http3::listen(address: String, certificate: String, key: String) -> Result<u64, String>` | 监听指定地址。 |
| `std::http3::listen_timeout(address: String, certificate: String, key: String, timeout_ms: u64) -> Result<u64, String>` | 监听指定地址。使用毫秒超时。 |
| `std::http3::local_addr(listener: u64) -> Result<String, String>` | 返回监听地址和实际端口。 |
| `std::http3::local_addr_timeout(listener: u64, timeout_ms: u64) -> Result<String, String>` | 返回监听地址和实际端口。使用毫秒超时。 |
| `std::http3::connect(address: String, server_name: String, ca: String) -> Result<u64, String>` | 建立客户端会话。 |
| `std::http3::connect_timeout(address: String, server_name: String, ca: String, timeout_ms: u64) -> Result<u64, String>` | 建立客户端会话。使用毫秒超时。 |
| `std::http3::accept(listener: u64) -> Result<u64, String>` | 接收并建立服务端会话。 |
| `std::http3::accept_timeout(listener: u64, timeout_ms: u64) -> Result<u64, String>` | 接收并建立服务端会话。使用毫秒超时。 |
| `std::http3::request(session: u64, method: String, uri: String, headers: Vec<Binary>, body: Binary) -> Result<Vec<Binary>, String>` | 发送请求并读取响应，结果依次为状态码 ASCII、正文、重复的字段名与值。 |
| `std::http3::request_timeout(session: u64, method: String, uri: String, headers: Vec<Binary>, body: Binary, timeout_ms: u64) -> Result<Vec<Binary>, String>` | 发送请求并读取响应，结果依次为状态码 ASCII、正文、重复的字段名与值。使用毫秒超时。 |
| `std::http3::accept_request(session: u64) -> Result<u64, String>` | 取得下一个请求句柄。 |
| `std::http3::accept_request_timeout(session: u64, timeout_ms: u64) -> Result<u64, String>` | 取得下一个请求句柄。使用毫秒超时。 |
| `std::http3::read_request(request: u64) -> Result<Vec<Binary>, String>` | 读取请求的方法、URI、正文以及重复的字段名与值。 |
| `std::http3::read_request_timeout(request: u64, timeout_ms: u64) -> Result<Vec<Binary>, String>` | 读取请求的方法、URI、正文以及重复的字段名与值。使用毫秒超时。 |
| `std::http3::respond(request: u64, status: u64, headers: Vec<Binary>, body: Binary) -> Result<bool, String>` | 回复请求并释放请求句柄。 |
| `std::http3::respond_timeout(request: u64, status: u64, headers: Vec<Binary>, body: Binary, timeout_ms: u64) -> Result<bool, String>` | 回复请求并释放请求句柄。使用毫秒超时。 |
| `std::http3::close(handle: u64) -> Result<bool, String>` | 释放监听器、会话或请求。 |
| `std::http3::close_timeout(handle: u64, timeout_ms: u64) -> Result<bool, String>` | 释放监听器、会话或请求。使用毫秒超时。 |

### ws

| 签名 | 行为 |
| --- | --- |
| `std::ws::listen(address: String, certificate: String, key: String) -> Result<u64, String>` | 监听指定地址。 |
| `std::ws::listen_timeout(address: String, certificate: String, key: String, timeout_ms: u64) -> Result<u64, String>` | 监听指定地址。使用毫秒超时。 |
| `std::ws::local_addr(listener: u64) -> Result<String, String>` | 返回监听地址和实际端口。 |
| `std::ws::local_addr_timeout(listener: u64, timeout_ms: u64) -> Result<String, String>` | 返回监听地址和实际端口。使用毫秒超时。 |
| `std::ws::connect(address: String, uri: String, ca: String) -> Result<u64, String>` | 连接并完成 ws 或 wss 升级握手。 |
| `std::ws::connect_timeout(address: String, uri: String, ca: String, timeout_ms: u64) -> Result<u64, String>` | 连接并完成 ws 或 wss 升级握手。使用毫秒超时。 |
| `std::ws::accept(listener: u64) -> Result<u64, String>` | 接收并建立服务端会话。 |
| `std::ws::accept_timeout(listener: u64, timeout_ms: u64) -> Result<u64, String>` | 接收并建立服务端会话。使用毫秒超时。 |
| `std::ws::recv(session: u64) -> Result<Vec<Binary>, String>` | 接收一条消息，返回单字节操作码和载荷。 |
| `std::ws::recv_timeout(session: u64, timeout_ms: u64) -> Result<Vec<Binary>, String>` | 接收一条消息，返回单字节操作码和载荷。使用毫秒超时。 |
| `std::ws::send(session: u64, opcode: u64, body: Binary) -> Result<bool, String>` | 发送文本、二进制、关闭、Ping 或 Pong 消息。 |
| `std::ws::send_timeout(session: u64, opcode: u64, body: Binary, timeout_ms: u64) -> Result<bool, String>` | 发送文本、二进制、关闭、Ping 或 Pong 消息。使用毫秒超时。 |
| `std::ws::close(handle: u64) -> Result<bool, String>` | 释放监听器、会话或请求。 |
| `std::ws::close_timeout(handle: u64, timeout_ms: u64) -> Result<bool, String>` | 释放监听器、会话或请求。使用毫秒超时。 |
| `std::ws::connect_protocols(address: String, uri: String, ca: String, protocols: Vec<String>) -> Result<u64, String>` | 建立连接并协商列表中的一个子协议。 |
| `std::ws::connect_protocols_timeout(address: String, uri: String, ca: String, protocols: Vec<String>, timeout_ms: u64) -> Result<u64, String>` | 建立连接并协商列表中的一个子协议。使用毫秒超时。 |
| `std::ws::accept_protocols(listener: u64, protocols: Vec<String>) -> Result<u64, String>` | 按服务端优先顺序协商子协议并接受连接。 |
| `std::ws::accept_protocols_timeout(listener: u64, protocols: Vec<String>, timeout_ms: u64) -> Result<u64, String>` | 按服务端优先顺序协商子协议并接受连接。使用毫秒超时。 |
| `std::ws::handshake_info(session: u64) -> Result<Vec<Binary>, String>` | 返回请求目标、选中的子协议和对端握手头字段。 |
| `std::ws::handshake_info_timeout(session: u64, timeout_ms: u64) -> Result<Vec<Binary>, String>` | 返回请求目标、选中的子协议和对端握手头字段。使用毫秒超时。 |

## 原子量

原语的读写顺序、所有权及跨 Actor 用法见 [std_atomic](../api/atomic.md)。

| 签名 | 行为 |
| --- | --- |
| `std::atomic::new_bool(initial: bool) -> Result<u64, String>` | 创建初值为 initial 的 bool 原子量，返回本运行域的句柄。 |
| `std::atomic::load_bool(handle: u64) -> Result<bool, String>` | 返回当前 bool 值。 |
| `std::atomic::store_bool(handle: u64, value: bool) -> Result<bool, String>` | 写入 bool 值，成功返回 true。 |
| `std::atomic::exchange_bool(handle: u64, value: bool) -> Result<bool, String>` | 写入 bool 值并返回写入前的值。 |
| `std::atomic::compare_exchange_bool(handle: u64, expected: bool, value: bool) -> Result<bool, String>` | 当前值等于 expected 时写入 value 并返回 true。条件不成立时返回 false。 |
| `std::atomic::new_i64(initial: i64) -> Result<u64, String>` | 创建初值为 initial 的 i64 原子量，返回本运行域的句柄。 |
| `std::atomic::load_i64(handle: u64) -> Result<i64, String>` | 返回当前 i64 值。 |
| `std::atomic::store_i64(handle: u64, value: i64) -> Result<bool, String>` | 写入 i64 值，成功返回 true。 |
| `std::atomic::exchange_i64(handle: u64, value: i64) -> Result<i64, String>` | 写入 i64 值并返回写入前的值。 |
| `std::atomic::compare_exchange_i64(handle: u64, expected: i64, value: i64) -> Result<bool, String>` | 当前值等于 expected 时写入 value 并返回 true。条件不成立时返回 false。 |
| `std::atomic::fetch_add_i64(handle: u64, delta: i64) -> Result<i64, String>` | 加上 delta 并返回旧值。超出 i64 范围返回 Err，此次调用不写入。 |
| `std::atomic::fetch_sub_i64(handle: u64, delta: i64) -> Result<i64, String>` | 减去 delta 并返回旧值。超出 i64 范围返回 Err，此次调用不写入。 |
| `std::atomic::new_u64(initial: u64) -> Result<u64, String>` | 创建初值为 initial 的 u64 原子量，返回本运行域的句柄。 |
| `std::atomic::load_u64(handle: u64) -> Result<u64, String>` | 返回当前 u64 值。 |
| `std::atomic::store_u64(handle: u64, value: u64) -> Result<bool, String>` | 写入 u64 值，成功返回 true。 |
| `std::atomic::exchange_u64(handle: u64, value: u64) -> Result<u64, String>` | 写入 u64 值并返回写入前的值。 |
| `std::atomic::compare_exchange_u64(handle: u64, expected: u64, value: u64) -> Result<bool, String>` | 当前值等于 expected 时写入 value 并返回 true。条件不成立时返回 false。 |
| `std::atomic::fetch_add_u64(handle: u64, delta: u64) -> Result<u64, String>` | 加上 delta 并返回旧值。超出 u64 范围返回 Err，此次调用不写入。 |
| `std::atomic::fetch_sub_u64(handle: u64, delta: u64) -> Result<u64, String>` | 减去 delta 并返回旧值。超出 u64 范围返回 Err，此次调用不写入。 |
| `std::atomic::close(handle: u64) -> Result<bool, String>` | 创建者关闭原子量，所有别名同时失效。 |
| `std::atomic::new_u64_array(size: u64) -> Result<u64, String>` | 创建长度为 `size`、初值为 0 的扁平连续 `AtomicU64` 数组，返回句柄。 |
| `std::atomic::new_i64_array(size: u64) -> Result<u64, String>` | 创建长度为 `size`、初值为 0 的扁平连续 `AtomicI64` 数组，返回句柄。 |
| `std::atomic::array_len(handle: u64) -> Result<u64, String>` | 返回原子整数数组的元素个数。 |
| `std::atomic::array_load_u64(handle: u64, index: u64) -> Result<u64, String>` | 读取 `u64` 原子数组在 `index` 处的当前值。 |
| `std::atomic::array_store_u64(handle: u64, index: u64, value: u64) -> Result<bool, String>` | 向 `u64` 原子数组的 `index` 位置写入 `value`。 |
| `std::atomic::array_exchange_u64(handle: u64, index: u64, value: u64) -> Result<u64, String>` | 原子替换 `u64` 数组在 `index` 处的值并返回旧值。 |
| `std::atomic::array_compare_exchange_u64(handle: u64, index: u64, expected: u64, value: u64) -> Result<bool, String>` | 当 `u64` 数组在 `index` 处等于 `expected` 时写入 `value` 并返回 `true`。 |
| `std::atomic::array_fetch_add_u64(handle: u64, index: u64, delta: u64) -> Result<u64, String>` | 对 `u64` 数组 `index` 处原子加 `delta` 并返回旧值（溢出不写入并返回 `Err`）。 |
| `std::atomic::array_fetch_sub_u64(handle: u64, index: u64, delta: u64) -> Result<u64, String>` | 对 `u64` 数组 `index` 处原子减 `delta` 并返回旧值（下溢不写入并返回 `Err`）。 |
| `std::atomic::array_load_i64(handle: u64, index: u64) -> Result<i64, String>` | 读取 `i64` 原子数组在 `index` 处的当前值。 |
| `std::atomic::array_store_i64(handle: u64, index: u64, value: i64) -> Result<bool, String>` | 向 `i64` 原子数组的 `index` 位置写入 `value`。 |
| `std::atomic::array_exchange_i64(handle: u64, index: u64, value: i64) -> Result<i64, String>` | 原子替换 `i64` 数组在 `index` 处的值并返回旧值。 |
| `std::atomic::array_compare_exchange_i64(handle: u64, index: u64, expected: i64, value: i64) -> Result<bool, String>` | 当 `i64` 数组在 `index` 处等于 `expected` 时写入 `value` 并返回 `true`。 |
| `std::atomic::array_fetch_add_i64(handle: u64, index: u64, delta: i64) -> Result<i64, String>` | 对 `i64` 数组 `index` 处原子加 `delta` 并返回旧值（溢出不写入并返回 `Err`）。 |
| `std::atomic::array_fetch_sub_i64(handle: u64, index: u64, delta: i64) -> Result<i64, String>` | 对 `i64` 数组 `index` 处原子减 `delta` 并返回旧值（溢出不写入并返回 `Err`）。 |

## 行为细节与签名维护

- [网络、TLS、HTTP 与多节点服务](../services/network.md) · [Actor 与服务生命周期](../services/actor.md) · [I/O 与节点通信设计](../architecture/io-distribution.md) · [标准库使用约定](../api/使用约定.md)
- [语言参考](../language/语言参考.md)说明集合原语、Actor 操作、`Heap<T>` 和其他语言级接口。此页对应 `std::...` 的两张编译器注册表。

### 新增原语或封装

1. **纯值 `std::...` 原语**。在 [纯值注册表](../../src/celc-parser/src/value_builtins.rs) 添加名字和签名，在 [共享 codec](../../src/celc-mir/src/codecs.rs) 实现行为。JIT 桥接按注册表分派。参数与返回值沿用已有布局时，一般无需为新原语添加独立的 Cranelift 指令生成代码。引入新布局时，需核对 [JIT 参数与返回值桥接](../../src/cel-nested-vm/src/cranelift_jit/codecs.rs) 的转换和限额处理。
2. **异步 `std::...` 原语**。在 [异步签名表](../../src/celc-async-mir/src/builtins.rs) 注册签名，并在相应宿主驱动中实现提交、完成和取消流程。文件与套接字的入口在 [标准 I/O 驱动](../../src/cel-nested-vm/src/std_io.rs)。
3. **已有原语的 `.cer` 封装**。在标准库模块里定义并导出函数即可。例如 `binary:concat` 调用已有的 `std::binary::concat`。[封装源码](../../stdlib/std/binary.cer)

新增或修改内建签名时更新对应表行。文档测试对照两张编译器注册表核验名称、参数类型、返回类型及超时变体。纯值原语另跑后端覆盖测试，需要时为新原语补充测试参数。

```sh
cargo test --locked -p celc-project --test system_api_docs
cargo test --locked -p cel-nested-vm --lib every_standard_value_primitive_runs_on_cranelift
cargo test --locked -p cel-nested-vm --lib tcp_wait_resumes_into_a_cranelift_codec_segment
```

## Actor 回合互斥锁

| 系统原语 | 行为 |
| --- | --- |
| `std::mutex::new() -> Result<u64, String>` | 创建当前 Actor 拥有的互斥锁。 |
| `std::mutex::try_lock(handle: u64) -> Result<bool, String>` | 当前回合尝试立即取锁，有竞争返回 Ok(false)。 |
| `std::mutex::lock_timeout(handle: u64, timeout_ms: u64) -> Result<bool, String>` | 在指定毫秒数内按队列取得互斥锁，超时返回 Ok(false)，0 表示尝试一次。 |
| `std::mutex::unlock(handle: u64) -> Result<bool, String>` | 持有回合释放互斥锁，唤醒队首等待者。 |
| `std::mutex::holder(handle: u64) -> Result<Option<u64>, String>` | 查询当前持有互斥锁的域内 Actor ID，空闲时返回 None。 |
| `std::mutex::close(handle: u64) -> Result<bool, String>` | 创建 Actor 关闭互斥锁，排队中的回合收到错误。 |

锁的持有期、取消和回收规则见 [std_mutex](../api/mutex.md)。

## Term 二进制

这些纯值原语供 `std_term` 封装使用。Token 最外层的 Ok 存原有 0～10 号标签，Err 内的 Ok 存 11～16 号窄整数，Err 内的 Err 存 17～20 号宽整数、单精度浮点和字符。每组首字段是标签，每个标量只写出所选字段。业务代码可调用 `term_to_binary` 和 `binary_to_term`。[版本与限制](../language/Term二进制格式.md)

| 签名 | 语义 |
| --- | --- |
| `std::term::encode_tokens(tokens: Vec<Result<{u64, u64, i64, f64, atom, String, Binary}, Result<{u64, i8, u8, i16, u16, i32, u32}, {u64, i128, u128, f32, char}>>>) -> Result<Binary, String>` | 校验前序节点的结构、大小和深度并输出 UCT v1。 |
| `std::term::decode_tokens(bytes: Binary, allowed: Vec<atom>) -> Result<Vec<Result<{u64, u64, i64, f64, atom, String, Binary}, Result<{u64, i8, u8, i16, u16, i32, u32}, {u64, i128, u128, f32, char}>>>, String>` | 完整校验 UCT v1，按前序返回普通值节点，允许列表之外的自定义 atom 返回 Err。 |

### I/O 列表

| 签名 | 行为 |
| --- | --- |
| `std::term::iolist_size(tokens: Vec<Result<{u64, u64, i64, f64, atom, String, Binary}, Result<{u64, i8, u8, i16, u16, i32, u32}, {u64, i128, u128, f32, char}>>>) -> Result<u64, String>` | 校验 I/O 列表的节点序列并统计展开后的字节数。 |
| `std::term::iolist_to_binary(tokens: Vec<Result<{u64, u64, i64, f64, atom, String, Binary}, Result<{u64, i8, u8, i16, u16, i32, u32}, {u64, i128, u128, f32, char}>>>) -> Result<Binary, String>` | 按顺序将 I/O 列表的字节和二进制片段展开为一个 `Binary`。 |

## 分片共享表

键和值均按 Binary 保存。高层接口支持 Term。每次写入受条数和字节限额约束，失败或删除后的版本不会复用到同一个键。[共享表 API](../api/table.md)

| 系统原语 | 行为 |
| --- | --- |
| `std::table::new_unbounded() -> Result<u64, String>` | 无参数 new() 的运行时入口，表按需增长。 |
| `std::table::new(max_entries: u64, max_bytes: u64) -> Result<u64, String>` | 创建当前 Actor 拥有的分片表。容量按调用者显式指定的条数和键值字节数执行。 |
| `std::table::close(table: u64) -> Result<bool, String>` | 创建者关闭表并使别名失效。重复关闭返回 false。 |
| `std::table::get(table: u64, key: Binary) -> Result<Option<Binary>, String>` | 读取独立字节快照。缺少该键返回 None。 |
| `std::table::get_versioned(table: u64, key: Binary) -> Result<Option<{u64, Binary}>, String>` | 一次读取同一条目的版本号和字节快照。 |
| `std::table::put(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | 插入或替换一个键，成功返回 true。 |
| `std::table::put_if_absent(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | 仅在键不存在时插入，已存在返回 false。 |
| `std::table::compare_exchange(table: u64, key: Binary, version: u64, value: Binary) -> Result<bool, String>` | 版本匹配时替换。键不存在或版本已变返回 false。 |
| `std::table::remove(table: u64, key: Binary) -> Result<bool, String>` | 删除一个键，返回是否删除了记录。 |
| `std::table::remove_if_version(table: u64, key: Binary, version: u64) -> Result<bool, String>` | 仅删除该版本的记录。 |
| `std::table::update_counter(table: u64, key: Binary, delta: i64) -> Result<i64, String>` | 原子累加已有的 8 字节大端 i64，返回新值。缺失、长度错误和溢出返回 Err。 |
| `std::table::init_counter(table: u64, key: Binary, initial: i64) -> Result<bool, String>` | 原子创建 i64 计数器，键已存在时返回 false。 |
| `std::table::get_counter(table: u64, key: Binary) -> Result<Option<i64>, String>` | 读取 i64 快照，缺少键时返回 None，长度错误返回 Err。 |
| `std::table::get_many(table: u64, keys: Vec<Binary>) -> Result<Vec<Option<Binary>>, String>` | 按输入顺序返回各键的独立快照，返回值受逻辑内存及集合的表示预算约束。 |
| `std::table::put_many(table: u64, keys: Vec<Binary>, values: Vec<Binary>) -> Result<u64, String>` | 两个向量长度须相同。按顺序写入，遇到容量或字节配额时停止，返回已写入前缀长度。 |

## 压缩与归档（zlib / zip）

| 签名 | 行为 |
| --- | --- |
| `std::zlib::compress(data: Binary) -> Result<Binary, String>` | 使用 zlib 格式压缩二进制数据。 |
| `std::zlib::uncompress(data: Binary) -> Result<Binary, String>` | 解压 zlib 格式二进制数据（带解压上限保护）。 |
| `std::zlib::gzip(data: Binary) -> Result<Binary, String>` | 使用 gzip 格式压缩二进制数据。 |
| `std::zlib::gunzip(data: Binary) -> Result<Binary, String>` | 解压 gzip 格式二进制数据（带解压上限保护）。 |
| `std::zlib::zip(data: Binary) -> Result<Binary, String>` | 使用裸 deflate 格式压缩二进制数据。 |
| `std::zlib::unzip(data: Binary) -> Result<Binary, String>` | 解压裸 deflate 格式二进制数据（带解压上限保护）。 |
| `std::zlib::crc32(data: Binary) -> u64` | 计算 IEEE CRC-32 校验和。 |
| `std::zlib::adler32(data: Binary) -> u64` | 计算 Adler-32 校验和。 |
| `std::zip::create(entries: Vec<{String, Binary}>) -> Result<Binary, String>` | 将 `{路径, 内容}` 列表打包为内存 ZIP 归档。 |
| `std::zip::extract(archive: Binary) -> Result<Vec<{String, Binary}>, String>` | 从内存 ZIP 归档解包所有文件条目。 |
| `std::zip::list_dir(archive: Binary) -> Result<Vec<{String, u64, u64, u64}>, String>` | 列出内存 ZIP 归档的条目名、未压缩大小、压缩大小与 CRC-32。 |
| `std::zip::extract_file(archive: Binary, name: String) -> Result<Option<Binary>, String>` | 按中央目录定向解压指定文件条目，不存在时返回 `Ok(None)`。 |

## 密码学（crypto）

| 签名 | 行为 |
| --- | --- |
| `std::crypto::hash(alg: String, data: Binary) -> Result<Binary, String>` | 计算哈希摘要（支持 `md5`/`sha1`/`sha256`/`sha384`/`sha512`/`blake2b`/`blake2s`）。 |
| `std::crypto::mac(alg: String, key: Binary, data: Binary) -> Result<Binary, String>` | 计算 HMAC（支持 `sha256`/`sha384`/`sha512`/`sha1`）。 |
| `std::crypto::hash_equals(a: Binary, b: Binary) -> bool` | 常量时间比较两个字节串是否相等。 |
| `std::crypto::aead_encrypt(alg: String, key: Binary, nonce: Binary, aad: Binary, plaintext: Binary) -> Result<{Binary, Binary}, String>` | AEAD 认证加密（支持 `aes_256_gcm`/`chacha20_poly1305`），返回 `{密文, 认证标签}`。 |
| `std::crypto::aead_decrypt(alg: String, key: Binary, nonce: Binary, aad: Binary, ciphertext: Binary, tag: Binary) -> Result<Binary, String>` | AEAD 认证解密并校验标签。 |
| `std::crypto::pbkdf2(alg: String, password: Binary, salt: Binary, iterations: u64, key_len: u64) -> Result<Binary, String>` | 使用 PBKDF2-HMAC 派生指定长度的密钥。 |

### 随机字节与增量摘要

| 签名 | 行为 |
| --- | --- |
| `std::crypto::strong_rand_bytes(count: u64) -> Result<Binary, String>` | 从操作系统的随机数源读取 `count` 个字节，长度受 I/O 字节预算限制。 |
| `std::crypto::hash_init(algorithm: String) -> Result<Binary, String>` | 初始化增量摘要状态，支持 `sha1`、`sha256`、`sha384`、`sha512`。 |
| `std::crypto::hash_update(state: Binary, data: Binary) -> Result<Binary, String>` | 把新数据计入摘要并返回更新后的状态，供下一次更新或结束计算使用。 |
| `std::crypto::hash_final(state: Binary) -> Result<Binary, String>` | 从增量状态生成最终摘要字节。 |

## 正则表达式（re）

| 签名 | 行为 |
| --- | --- |
| `std::re::run(subject: String, pattern: String) -> Result<Option<{u64, u64}>, String>` | 匹配首个子串并返回字节区间 `{start, len}`。 |
| `std::re::find_all(subject: String, pattern: String) -> Result<Vec<String>, String>` | 返回所有匹配子串。 |
| `std::re::replace(subject: String, pattern: String, replacement: String, global: bool) -> Result<String, String>` | 替换首个或全部匹配子串。 |
| `std::re::split(subject: String, pattern: String) -> Result<Vec<String>, String>` | 按正则模式切分字符串。 |

### 模式校验与捕获组

| 签名 | 行为 |
| --- | --- |
| `std::re::compile(pattern: String) -> Result<String, String>` | 校验并准备正则表达式，成功时返回模式文本，可交给 `captures`。 |
| `std::re::captures(subject: String, pattern: String, offset: u64) -> Result<Option<Vec<Option<{u64, u64}>>>, String>` | 从 UTF-8 字符边界的字节偏移处搜索，返回整体及各捕获组的 `{字节起点, 字节数}`。未匹配的组及未命中的搜索各用对应层的 `None` 表示。 |
| `std::re::compile_id(pattern: String) -> Result<u64, String>` | 编译并驻留正则表达式，返回线程本地缓存自动机 ID。 |
| `std::re::captures_id(subject: String, id: u64, pattern: String, offset: u64) -> Result<Option<Vec<Option<{u64, u64}>>>, String>` | 按预编译自动机 ID `O(1)` 命中缓存并从 `offset` 搜索捕获组（未命中时按 `pattern` 回填）。 |

## 二进制检索与变换（binary）

| 签名 | 行为 |
| --- | --- |
| `std::binary::matches(subject: Binary, pattern: Binary) -> Vec<{u64, u64}>` | 返回所有不重叠匹配的 `{pos, len}` 列表。 |
| `std::binary::split(subject: Binary, pattern: Binary, global: bool) -> Vec<Binary>` | 按字节模式切分一次或全部。 |
| `std::binary::replace(subject: Binary, pattern: Binary, replacement: Binary, global: bool) -> Result<Binary, String>` | 替换首个或全部匹配的字节模式。 |
| `std::binary::copy(subject: Binary, count: u64) -> Result<Binary, String>` | 重复拼接二进制数据指定次数。 |
| `std::binary::pack_i64(value: i64, little: bool) -> Binary` | 将有符号 64 位整数按大端或小端编码为 8 字节 Binary。 |
| `std::binary::pack_u64(value: u64, little: bool) -> Binary` | 将无符号 64 位整数按大端或小端编码为 8 字节 Binary。 |
| `std::binary::unpack_u64(data: Binary, little: bool) -> u64` | 将 8 字节 Binary 按大端或小端解码为无符号 64 位整数。 |
| `std::binary::read_i64(data: Binary, offset: u64, bits: u64, little: bool) -> i64` | 从指定偏移按 8/16/24/32/40/48/56/64 位大端或小端读取有符号整数并执行二补数符号扩展。 |
| `std::binary::encode_float(value: f64, bits: u64, little: bool) -> Binary` | 将浮点数按 32/64 位大端或小端 IEEE-754 编码为字节串。 |
| `std::binary::read_f64(data: Binary, offset: u64, bits: u64, little: bool) -> f64` | 从指定偏移按 32/64 位大端或小端 IEEE-754 读取浮点数。 |
| `std::binary::encode_utf8_char(codepoint: u64) -> Binary` | 将 Unicode 标量码点编码为 1–4 字节 UTF-8 字节串（非法标量触发值错误）。 |
| `std::binary::read_utf8_char(data: Binary, offset: u64) -> Option<{u64, u64}>` | 从指定偏移按 RFC 3629 解码单个 UTF-8 码点，返回 `Some({codepoint, byte_len})`。 |
| `std::binary::encode_utf16_char(codepoint: u64, little: bool) -> Binary` | 将 Unicode 标量码点按大端或小端编码为 2 或 4 字节 UTF-16 字节串。 |
| `std::binary::read_utf16_char(data: Binary, offset: u64, little: bool) -> Option<{u64, u64}>` | 从指定偏移按大端或小端解码单个 UTF-16 码点（含代理对），返回 `Some({codepoint, byte_len})`。 |
| `std::binary::encode_utf32_char(codepoint: u64, little: bool) -> Binary` | 将 Unicode 标量码点按大端或小端编码为 4 字节 UTF-32 字节串。 |
| `std::binary::read_utf32_char(data: Binary, offset: u64, little: bool) -> Option<{u64, u64}>` | 从指定偏移按大端或小端解码单个 UTF-32 标量码点，返回 `Some({codepoint, 4})`。 |

### 原子与整数编码

| 签名 | 行为 |
| --- | --- |
| `std::binary::atom_to_binary(value: atom) -> Binary` | 将 atom 名称编码为 UTF-8 字节。 |
| `std::binary::binary_to_existing_atom(value: Binary) -> Result<atom, String>` | 查找 UTF-8 名称对应的已有 atom。名称未知或编码无效时返回 `Err`。 |
| `std::binary::integer_to_binary(value: i64, base: u64) -> Result<Binary, String>` | 将有符号整数编码为 2 至 36 进制的 ASCII 数字，高于 9 的数码使用大写字母。 |
| `std::binary::binary_to_integer(value: Binary, base: u64) -> Result<i64, String>` | 按 2 至 36 进制解析整段数字文本。数字无效或超出 `i64` 范围时返回 `Err`。 |
| `std::binary::encode_unsigned(value: u64, order: atom) -> Result<Binary, String>` | 按 `'big'` 或 `'little'` 字节序编码无符号整数，使用最少字节。零编码为一个零字节。 |
| `std::binary::decode_unsigned(value: Binary, order: atom) -> Result<u64, String>` | 按指定的大端或小端字节序解码无符号整数，溢出返回 `Err`。 |

## ETS 与 Redis 共享表扩展原语

| 签名 | 行为 |
| --- | --- |
| `std::table::len(table: u64) -> Result<u64, String>` | `table` 共享表原语 `len`。 |
| `std::table::used_bytes(table: u64) -> Result<u64, String>` | `table` 共享表原语 `used_bytes`。 |
| `std::table::clear(table: u64) -> Result<u64, String>` | `table` 共享表原语 `clear`。 |
| `std::table::set_access(table: u64, mode: String) -> Result<bool, String>` | `table` 共享表原语 `set_access`。 |
| `std::table::register_name(table: u64, name: String) -> Result<bool, String>` | `table` 共享表原语 `register_name`。 |
| `std::table::whereis(name: String) -> Result<Option<u64>, String>` | `table` 共享表原语 `whereis`。 |
| `std::table::self_id() -> Result<u64, String>` | `table` 共享表原语 `self_id`。 |
| `std::table::memory_stats() -> Result<{u64, u64, u64, u64}, String>` | `table` 共享表原语 `memory_stats`。 |
| `std::table::owner_id(table: u64) -> Result<u64, String>` | `table` 共享表原语 `owner_id`。 |
| `std::table::set_heir(table: u64, heir: u64) -> Result<bool, String>` | `table` 共享表原语 `set_heir`。 |
| `std::table::give_away(table: u64, new_owner: u64) -> Result<bool, String>` | `table` 共享表原语 `give_away`。 |
| `std::table::scan(table: u64, cursor: u64, limit: u64) -> Result<{u64, Vec<{Binary, Binary}>}, String>` | `table` 共享表原语 `scan`。 |
| `std::ordered_set_table::new_unbounded() -> Result<u64, String>` | 无参数 new() 的运行时入口，表按需增长。 |
| `std::ordered_set_table::new(max_entries: u64, max_bytes: u64) -> Result<u64, String>` | `ordered_set_table` 共享表原语 `new`。 |
| `std::ordered_set_table::close(table: u64) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `close`。 |
| `std::ordered_set_table::len(table: u64) -> Result<u64, String>` | `ordered_set_table` 共享表原语 `len`。 |
| `std::ordered_set_table::used_bytes(table: u64) -> Result<u64, String>` | `ordered_set_table` 共享表原语 `used_bytes`。 |
| `std::ordered_set_table::clear(table: u64) -> Result<u64, String>` | `ordered_set_table` 共享表原语 `clear`。 |
| `std::ordered_set_table::set_access(table: u64, mode: String) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `set_access`。 |
| `std::ordered_set_table::register_name(table: u64, name: String) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `register_name`。 |
| `std::ordered_set_table::whereis(name: String) -> Result<Option<u64>, String>` | `ordered_set_table` 共享表原语 `whereis`。 |
| `std::ordered_set_table::self_id() -> Result<u64, String>` | `ordered_set_table` 共享表原语 `self_id`。 |
| `std::ordered_set_table::owner_id(table: u64) -> Result<u64, String>` | `ordered_set_table` 共享表原语 `owner_id`。 |
| `std::ordered_set_table::set_heir(table: u64, heir: u64) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `set_heir`。 |
| `std::ordered_set_table::give_away(table: u64, new_owner: u64) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `give_away`。 |
| `std::ordered_set_table::get(table: u64, key: Binary) -> Result<Option<Binary>, String>` | `ordered_set_table` 共享表原语 `get`。 |
| `std::ordered_set_table::get_versioned(table: u64, key: Binary) -> Result<Option<{u64, Binary}>, String>` | `ordered_set_table` 共享表原语 `get_versioned`。 |
| `std::ordered_set_table::put(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `put`。 |
| `std::ordered_set_table::put_if_absent(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `put_if_absent`。 |
| `std::ordered_set_table::compare_exchange(table: u64, key: Binary, version: u64, value: Binary) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `compare_exchange`。 |
| `std::ordered_set_table::remove(table: u64, key: Binary) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `remove`。 |
| `std::ordered_set_table::remove_if_version(table: u64, key: Binary, version: u64) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `remove_if_version`。 |
| `std::ordered_set_table::init_counter(table: u64, key: Binary, initial: i64) -> Result<bool, String>` | `ordered_set_table` 共享表原语 `init_counter`。 |
| `std::ordered_set_table::get_counter(table: u64, key: Binary) -> Result<Option<i64>, String>` | `ordered_set_table` 共享表原语 `get_counter`。 |
| `std::ordered_set_table::update_counter(table: u64, key: Binary, delta: i64) -> Result<i64, String>` | `ordered_set_table` 共享表原语 `update_counter`。 |
| `std::ordered_set_table::first(table: u64) -> Result<Option<{Binary, Binary}>, String>` | `ordered_set_table` 共享表原语 `first`。 |
| `std::ordered_set_table::last(table: u64) -> Result<Option<{Binary, Binary}>, String>` | `ordered_set_table` 共享表原语 `last`。 |
| `std::ordered_set_table::next(table: u64, key: Binary) -> Result<Option<{Binary, Binary}>, String>` | `ordered_set_table` 共享表原语 `next`。 |
| `std::ordered_set_table::prev(table: u64, key: Binary) -> Result<Option<{Binary, Binary}>, String>` | `ordered_set_table` 共享表原语 `prev`。 |
| `std::ordered_set_table::range(table: u64, start: Binary, end: Binary, limit: u64) -> Result<Vec<{Binary, Binary}>, String>` | `ordered_set_table` 共享表原语 `range`。 |
| `std::ordered_set_table::prefix(table: u64, prefix: Binary, limit: u64) -> Result<Vec<{Binary, Binary}>, String>` | `ordered_set_table` 共享表原语 `prefix`。 |
| `std::ordered_set_table::remove_range(table: u64, start: Binary, end: Binary) -> Result<u64, String>` | `ordered_set_table` 共享表原语 `remove_range`。 |
| `std::bag_table::new_unbounded() -> Result<u64, String>` | 无参数 new() 的运行时入口，表按需增长。 |
| `std::bag_table::new(max_entries: u64, max_bytes: u64) -> Result<u64, String>` | `bag_table` 共享表原语 `new`。 |
| `std::bag_table::close(table: u64) -> Result<bool, String>` | `bag_table` 共享表原语 `close`。 |
| `std::bag_table::len(table: u64) -> Result<u64, String>` | `bag_table` 共享表原语 `len`。 |
| `std::bag_table::used_bytes(table: u64) -> Result<u64, String>` | `bag_table` 共享表原语 `used_bytes`。 |
| `std::bag_table::clear(table: u64) -> Result<u64, String>` | `bag_table` 共享表原语 `clear`。 |
| `std::bag_table::set_access(table: u64, mode: String) -> Result<bool, String>` | `bag_table` 共享表原语 `set_access`。 |
| `std::bag_table::register_name(table: u64, name: String) -> Result<bool, String>` | `bag_table` 共享表原语 `register_name`。 |
| `std::bag_table::whereis(name: String) -> Result<Option<u64>, String>` | `bag_table` 共享表原语 `whereis`。 |
| `std::bag_table::self_id() -> Result<u64, String>` | `bag_table` 共享表原语 `self_id`。 |
| `std::bag_table::owner_id(table: u64) -> Result<u64, String>` | `bag_table` 共享表原语 `owner_id`。 |
| `std::bag_table::set_heir(table: u64, heir: u64) -> Result<bool, String>` | `bag_table` 共享表原语 `set_heir`。 |
| `std::bag_table::give_away(table: u64, new_owner: u64) -> Result<bool, String>` | `bag_table` 共享表原语 `give_away`。 |
| `std::bag_table::insert(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | `bag_table` 共享表原语 `insert`。 |
| `std::bag_table::lookup(table: u64, key: Binary) -> Result<Vec<Binary>, String>` | `bag_table` 共享表原语 `lookup`。 |
| `std::bag_table::contains(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | `bag_table` 共享表原语 `contains`。 |
| `std::bag_table::count(table: u64, key: Binary) -> Result<u64, String>` | `bag_table` 共享表原语 `count`。 |
| `std::bag_table::delete_key(table: u64, key: Binary) -> Result<u64, String>` | `bag_table` 共享表原语 `delete_key`。 |
| `std::bag_table::delete_object(table: u64, key: Binary, value: Binary) -> Result<u64, String>` | `bag_table` 共享表原语 `delete_object`。 |
| `std::duplicate_bag_table::new_unbounded() -> Result<u64, String>` | 无参数 new() 的运行时入口，表按需增长。 |
| `std::duplicate_bag_table::new(max_entries: u64, max_bytes: u64) -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `new`。 |
| `std::duplicate_bag_table::close(table: u64) -> Result<bool, String>` | `duplicate_bag_table` 共享表原语 `close`。 |
| `std::duplicate_bag_table::len(table: u64) -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `len`。 |
| `std::duplicate_bag_table::used_bytes(table: u64) -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `used_bytes`。 |
| `std::duplicate_bag_table::clear(table: u64) -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `clear`。 |
| `std::duplicate_bag_table::set_access(table: u64, mode: String) -> Result<bool, String>` | `duplicate_bag_table` 共享表原语 `set_access`。 |
| `std::duplicate_bag_table::register_name(table: u64, name: String) -> Result<bool, String>` | `duplicate_bag_table` 共享表原语 `register_name`。 |
| `std::duplicate_bag_table::whereis(name: String) -> Result<Option<u64>, String>` | `duplicate_bag_table` 共享表原语 `whereis`。 |
| `std::duplicate_bag_table::self_id() -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `self_id`。 |
| `std::duplicate_bag_table::owner_id(table: u64) -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `owner_id`。 |
| `std::duplicate_bag_table::set_heir(table: u64, heir: u64) -> Result<bool, String>` | `duplicate_bag_table` 共享表原语 `set_heir`。 |
| `std::duplicate_bag_table::give_away(table: u64, new_owner: u64) -> Result<bool, String>` | `duplicate_bag_table` 共享表原语 `give_away`。 |
| `std::duplicate_bag_table::insert(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | `duplicate_bag_table` 共享表原语 `insert`。 |
| `std::duplicate_bag_table::lookup(table: u64, key: Binary) -> Result<Vec<Binary>, String>` | `duplicate_bag_table` 共享表原语 `lookup`。 |
| `std::duplicate_bag_table::contains(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | `duplicate_bag_table` 共享表原语 `contains`。 |
| `std::duplicate_bag_table::count(table: u64, key: Binary) -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `count`。 |
| `std::duplicate_bag_table::delete_key(table: u64, key: Binary) -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `delete_key`。 |
| `std::duplicate_bag_table::delete_object(table: u64, key: Binary, value: Binary) -> Result<u64, String>` | `duplicate_bag_table` 共享表原语 `delete_object`。 |
| `std::zset_table::new(max_entries: u64, max_bytes: u64) -> Result<u64, String>` | `zset_table` 共享表原语 `new`。 |
| `std::zset_table::close(table: u64) -> Result<bool, String>` | `zset_table` 共享表原语 `close`。 |
| `std::zset_table::len(table: u64) -> Result<u64, String>` | `zset_table` 共享表原语 `len`。 |
| `std::zset_table::used_bytes(table: u64) -> Result<u64, String>` | `zset_table` 共享表原语 `used_bytes`。 |
| `std::zset_table::clear(table: u64) -> Result<u64, String>` | `zset_table` 共享表原语 `clear`。 |
| `std::zset_table::set_access(table: u64, mode: String) -> Result<bool, String>` | `zset_table` 共享表原语 `set_access`。 |
| `std::zset_table::register_name(table: u64, name: String) -> Result<bool, String>` | `zset_table` 共享表原语 `register_name`。 |
| `std::zset_table::whereis(name: String) -> Result<Option<u64>, String>` | `zset_table` 共享表原语 `whereis`。 |
| `std::zset_table::self_id() -> Result<u64, String>` | `zset_table` 共享表原语 `self_id`。 |
| `std::zset_table::owner_id(table: u64) -> Result<u64, String>` | `zset_table` 共享表原语 `owner_id`。 |
| `std::zset_table::set_heir(table: u64, heir: u64) -> Result<bool, String>` | `zset_table` 共享表原语 `set_heir`。 |
| `std::zset_table::give_away(table: u64, new_owner: u64) -> Result<bool, String>` | `zset_table` 共享表原语 `give_away`。 |
| `std::zset_table::zadd(table: u64, member: Binary, score: f64) -> Result<bool, String>` | `zset_table` 共享表原语 `zadd`。 |
| `std::zset_table::zincrby(table: u64, member: Binary, delta: f64) -> Result<f64, String>` | `zset_table` 共享表原语 `zincrby`。 |
| `std::zset_table::zscore(table: u64, member: Binary) -> Result<Option<f64>, String>` | `zset_table` 共享表原语 `zscore`。 |
| `std::zset_table::zrem(table: u64, member: Binary) -> Result<bool, String>` | `zset_table` 共享表原语 `zrem`。 |
| `std::zset_table::zrank(table: u64, member: Binary) -> Result<Option<u64>, String>` | `zset_table` 共享表原语 `zrank`。 |
| `std::zset_table::zrevrank(table: u64, member: Binary) -> Result<Option<u64>, String>` | `zset_table` 共享表原语 `zrevrank`。 |
| `std::zset_table::zrange(table: u64, start: u64, stop: u64) -> Result<Vec<{Binary, f64}>, String>` | `zset_table` 共享表原语 `zrange`。 |
| `std::zset_table::zrevrange(table: u64, start: u64, stop: u64) -> Result<Vec<{Binary, f64}>, String>` | `zset_table` 共享表原语 `zrevrange`。 |
| `std::zset_table::zrange_by_score(table: u64, min_score: f64, max_score: f64, limit: u64) -> Result<Vec<{Binary, f64}>, String>` | `zset_table` 共享表原语 `zrange_by_score`。 |
| `std::cache_table::new(max_entries: u64, max_bytes: u64) -> Result<u64, String>` | `cache_table` 共享表原语 `new`。 |
| `std::cache_table::close(table: u64) -> Result<bool, String>` | `cache_table` 共享表原语 `close`。 |
| `std::cache_table::len(table: u64) -> Result<u64, String>` | `cache_table` 共享表原语 `len`。 |
| `std::cache_table::used_bytes(table: u64) -> Result<u64, String>` | `cache_table` 共享表原语 `used_bytes`。 |
| `std::cache_table::clear(table: u64) -> Result<u64, String>` | `cache_table` 共享表原语 `clear`。 |
| `std::cache_table::set_access(table: u64, mode: String) -> Result<bool, String>` | `cache_table` 共享表原语 `set_access`。 |
| `std::cache_table::register_name(table: u64, name: String) -> Result<bool, String>` | `cache_table` 共享表原语 `register_name`。 |
| `std::cache_table::whereis(name: String) -> Result<Option<u64>, String>` | `cache_table` 共享表原语 `whereis`。 |
| `std::cache_table::self_id() -> Result<u64, String>` | `cache_table` 共享表原语 `self_id`。 |
| `std::cache_table::owner_id(table: u64) -> Result<u64, String>` | `cache_table` 共享表原语 `owner_id`。 |
| `std::cache_table::set_heir(table: u64, heir: u64) -> Result<bool, String>` | `cache_table` 共享表原语 `set_heir`。 |
| `std::cache_table::give_away(table: u64, new_owner: u64) -> Result<bool, String>` | `cache_table` 共享表原语 `give_away`。 |
| `std::cache_table::put(table: u64, key: Binary, value: Binary) -> Result<bool, String>` | `cache_table` 共享表原语 `put`。 |
| `std::cache_table::put_ex(table: u64, key: Binary, value: Binary, ttl_ms: u64) -> Result<bool, String>` | `cache_table` 共享表原语 `put_ex`。 |
| `std::cache_table::get(table: u64, key: Binary) -> Result<Option<Binary>, String>` | `cache_table` 共享表原语 `get`。 |
| `std::cache_table::ttl(table: u64, key: Binary) -> Result<Option<u64>, String>` | `cache_table` 共享表原语 `ttl`。 |
| `std::cache_table::persist(table: u64, key: Binary) -> Result<bool, String>` | `cache_table` 共享表原语 `persist`。 |
| `std::cache_table::touch(table: u64, key: Binary) -> Result<bool, String>` | `cache_table` 共享表原语 `touch`。 |
| `std::cache_table::remove(table: u64, key: Binary) -> Result<bool, String>` | `cache_table` 共享表原语 `remove`。 |
| `std::cache_table::evict_expired(table: u64, budget: u64) -> Result<u64, String>` | `cache_table` 共享表原语 `evict_expired`。 |
| `std::cache_table::stats(table: u64) -> Result<{u64, u64, u64, u64}, String>` | `cache_table` 共享表原语 `stats`。 |

## 进程字典、时钟、批帧 TCP、观察器与代码服务扩展原语

| 签名 | 行为 |
| --- | --- |
| `std::process_dict::get(key: Binary) -> Result<Option<Binary>, String>` | 读取当前 Actor 进程字典中的指定键。 |
| `std::process_dict::put(key: Binary, value: Binary) -> Result<Option<Binary>, String>` | 写入或替换进程字典键值并返回原值。 |
| `std::process_dict::erase(key: Binary) -> Result<Option<Binary>, String>` | 删除进程字典中的指定键并返回原值。 |
| `std::process_dict::entries() -> Result<Vec<{Binary, Binary}>, String>` | 返回当前 Actor 进程字典的键值快照列表。 |
| `std::process_dict::erase_all() -> Result<Vec<{Binary, Binary}>, String>` | 清空当前 Actor 进程字典并返回清空前的全部条目。 |
| `std::process_dict::size() -> Result<u64, String>` | 返回当前 Actor 进程字典的条目数。 |
| `std::time::monotonic_ns() -> u64` | 返回当前运行域单调时钟纳秒数。 |
| `std::net::tcp_read_frames(socket: u64, max_bytes: u64, max_messages: u64) -> Result<Option<Vec<Binary>>, String>` | 从 TCP 套接字批量读取 4 字节定长帧。 |
| `std::net::tcp_read_frames_timeout(socket: u64, max_bytes: u64, max_messages: u64, timeout_ms: u64) -> Result<Option<Vec<Binary>>, String>` | 带超时的 TCP 批量定长帧读取。 |
| `std::net::tcp_write_frames(socket: u64, messages: Vec<Binary>) -> Result<u64, String>` | 向 TCP 套接字批量写入 4 字节定长帧。 |
| `std::net::tcp_write_frames_timeout(socket: u64, messages: Vec<Binary>, timeout_ms: u64) -> Result<u64, String>` | 带超时的 TCP 批量定长帧写入。 |
| `std::observer::listen(port: u64) -> Result<String, String>` | 在本地端口启动运行域观察器监听并返回监听地址。 |
| `std::observer::stop() -> Result<bool, String>` | 停止当前运行域的 Observer 并断开客户端。端口释放后返回 true，未监听时返回 false。 |
| `std::code::add_patha(directory: String) -> Result<bool, String>` | 将目录添加到模块搜索路径头部。 |
| `std::code::add_pathz(directory: String) -> Result<bool, String>` | 将目录添加到模块搜索路径尾部。 |
| `std::code::del_path(directory: String) -> Result<bool, String>` | 从模块搜索路径中移除指定目录。 |
| `std::code::get_path() -> Result<Vec<String>, String>` | 返回当前模块搜索路径列表。 |
| `std::code::which(module: String) -> Result<String, String>` | 查找模块对应的源文件路径。 |
| `std::code::is_loaded(module: String) -> Result<bool, String>` | 查询模块是否已加载到代码服务器。 |
| `std::code::all_loaded() -> Result<Vec<String>, String>` | 返回代码服务器中全部已加载模块名。 |
| `std::code::load_file(module: String) -> Result<String, String>` | 从路径加载或重载指定模块。 |
| `std::code::ensure_loaded(module: String) -> Result<String, String>` | 确保指定模块已加载，未加载时自动加载。 |
| `std::code::apply(module: atom, function: atom, arguments: Vec<Term>) -> Result<Term, String>` | 动态调用公开的同步函数。目标或其调用链需要调度器时返回 `Err`，同模块的其他同步函数仍可调用。已加载的目标可在当前 Actor 中执行，首次加载可能挂起。支持字面量列表实参 `[20, 22]`。 |
| `std::code::function_exported(module: String, function: String, arity: u64) -> Result<bool, String>` | 查询已加载模块是否导出指定名称与参数个数的函数。 |
| `std::code::exports(module: String) -> Result<Vec<String>, String>` | 返回已加载模块的导出函数列表（`name/arity`）。 |
| `std::code::load_source(module: String, source: String) -> Result<String, String>` | 动态编译并热加载内存中的模块源码。 |
| `std::code::soft_purge(module: String) -> Result<bool, String>` | 在无旧版本引用时清理模块上一代映像。 |
| `std::code::eval(source: String) -> Result<String, String>` | 在沙箱中执行纯同步表达式并返回结果文本。 |

### 进程组

| 签名 | 行为 |
| --- | --- |
| `std::pg::start(scope: atom) -> Result<bool, String>` | 启动命名作用域，可重复调用。 |
| `std::pg::self_pid() -> Result<{String, u64, u64}, String>` | 返回当前 Actor 的 `{节点名, 节点实例号, Actor ID}`。 |
| `std::pg::join(scope: atom, group: String, pid: Vec<u64>) -> Result<bool, String>` | 将给定的本地 Actor 加入组。重复加入会增加其成员记录次数。 |
| `std::pg::leave(scope: atom, group: String, pid: Vec<u64>) -> Result<bool, String>` | 按传入的 Actor 列表撤销加入记录。最后一个成员退出后组消失。 |
| `std::pg::members(scope: atom, group: String) -> Result<Vec<{String, u64, u64}>, String>` | 返回组中各成员的 `{节点名, 节点实例号, Actor ID}`，保留重复项。 |
| `std::pg::local_members(scope: atom, group: String) -> Result<Vec<u64>, String>` | 列出本节点在该组中的 Actor ID。 |
| `std::pg::local_groups(scope: atom) -> Result<Vec<String>, String>` | 列出该作用域内含本地成员的组名。 |
| `std::pg::groups(scope: atom) -> Result<Vec<String>, String>` | 列出该作用域内所有非空组的名称。 |
| `std::pg::monitor(scope: atom, group: String) -> Result<{u64, Vec<{String, u64, u64}>}, String>` | 订阅一个组的变更，返回 `{订阅句柄, 成员快照}`。 |
| `std::pg::monitor_scope(scope: atom) -> Result<{u64, Vec<{String, Vec<{String, u64, u64}>}>}, String>` | 订阅整个作用域，返回订阅句柄及各组的成员快照。 |
| `std::pg::poll(reference: u64) -> Result<Option<{String, String, {String, u64, u64}, u64}>, String>` | 读取下一条 `{变更类型, 组名, 成员身份, 次数}` 通知。没有变更时返回 `None`，订阅落后超过日志容量时返回 `Err`。 |
| `std::pg::demonitor(reference: u64) -> Result<bool, String>` | 取消当前 Actor 持有的订阅。 |

### Actor 状态、运行域共享值与日志目标

| 签名 | 行为 |
| --- | --- |
| `std::persistent_term::get(key: Binary) -> Result<Option<Binary>, String>` | 从运行域的共享存储读取二进制值。键不存在时返回 `None`。 |
| `std::persistent_term::put(key: Binary, value: Binary) -> Result<bool, String>` | 插入或替换运行域内共享的键值。超过存储预算时返回 `Err`。 |
| `std::persistent_term::erase(key: Binary) -> Result<bool, String>` | 删除共享键，返回是否删除了已有键。 |
| `std::persistent_term::entries() -> Result<Vec<{Binary, Binary}>, String>` | 无锁读取当前运行域全部 `persistent_term` 键值快照列表。 |
| `std::persistent_term::info() -> Result<{u64, u64}, String>` | 无锁返回 `{条目总数, 累计键值字节数}` 统计信息。 |
| `std::sys::get_status(actor: u64) -> Result<String, String>` | 读取指定 Actor 的运行状态文本。 |
| `std::sys::count_children(parent: u64) -> Result<{u64, u64}, String>` | 返回 `{子项总数, 处于 ready 状态的子项数}`。 |
| `std::sys::which_children(parent: u64) -> Result<Vec<{u64, u64, String}>, String>` | 列出子项的 `{规格 ID, 当前 Actor ID, 阶段}`。无当前 Actor 时其 ID 为 0。 |
| `std::sys::suspend(actor: u64) -> Result<bool, String>` | 挂起指定 Actor 的消息处理循环，直到收到恢复信号。 |
| `std::sys::resume(actor: u64) -> Result<bool, String>` | 恢复被挂起的指定 Actor。 |
| `std::sys::is_suspended(actor: u64) -> Result<bool, String>` | 查询指定 Actor 当前是否处于挂起状态。 |
| `std::sys::trace(actor: u64, enabled: bool) -> Result<bool, String>` | 开启或关闭指定 Actor 的系统消息追踪开关。 |
| `std::sys::get_state_summary(actor: u64) -> Result<String, String>` | 读取指定 Actor 的状态摘要文本。 |
| `std::logger::add(id: String, minimum: u64, kind: u64, handle: u64) -> Result<bool, String>` | 注册日志处理器。`kind` 为 0、1、2 时依次写到标准输出、标准错误、文件，文件目标使用 `handle`。 |
| `std::logger::remove(id: String) -> Result<bool, String>` | 按名称移除日志处理器，返回是否移除了已有处理器。 |
| `std::logger::targets(level: u64) -> Result<Vec<{u64, u64}>, String>` | 按最低日志级别筛选目标，返回 `{设备类型, 句柄}` 列表。 |

### 进程共享行表（`std::ets::*`，对齐 Erlang ETS 四表）

| 签名 | 说明 |
| --- | --- |
| `std::ets::new(kind: String, schema: String, keypos: u64) -> Result<u64, String>` | 按类型（`set`/`ordered_set`/`bag`/`duplicate_bag`）、列模式和主键列下标创建无界 ETS 行表。 |
| `std::ets::new_set(schema: String, keypos: u64) -> Result<u64, String>` | 创建无界 `EtsSet` 分片哈希行表。 |
| `std::ets::new_ordered_set(schema: String, keypos: u64) -> Result<u64, String>` | 创建无界 `EtsOrderedSet` 分区有序行表。 |
| `std::ets::new_bag(schema: String, keypos: u64) -> Result<u64, String>` | 创建无界 `EtsBag` 同键去重行表。 |
| `std::ets::new_duplicate_bag(schema: String, keypos: u64) -> Result<u64, String>` | 创建无界 `EtsDuplicateBag` 允许重复行表。 |
| `std::ets::new_tuple_key(kind: String, schema: String, key_cols: Vec<u64>) -> Result<u64, String>` | 创建支持复合元组主键的 ETS 行表。 |
| `std::ets::close(table: u64) -> Result<bool, String>` | 创建者关闭表并回收资源。 |
| `std::ets::len(table: u64) -> Result<u64, String>` | 返回表内当前记录条数。 |
| `std::ets::used_bytes(table: u64) -> Result<u64, String>` | 返回表内估算占用字节数。 |
| `std::ets::clear(table: u64) -> Result<u64, String>` | 清空表内所有记录并返回删除条数。 |
| `std::ets::delete_all_objects(table: u64) -> Result<u64, String>` | 清空表内所有记录并返回删除条数（对齐 `ets:delete_all_objects/1`）。 |
| `std::ets::set_access(table: u64, mode: String) -> Result<bool, String>` | 设置访问权限（`private`/`protected`/`public`）。 |
| `std::ets::register_name(table: u64, name: String) -> Result<bool, String>` | 为表注册命名别名。 |
| `std::ets::whereis(name: String) -> Result<Option<u64>, String>` | 按命名别名查找表句柄。 |
| `std::ets::self_id() -> Result<u64, String>` | 返回当前 Actor 标识。 |
| `std::ets::owner_id(table: u64) -> Result<u64, String>` | 返回表当前所有者 Actor 标识。 |
| `std::ets::set_heir(table: u64, heir: u64) -> Result<bool, String>` | 设置表继承者 Actor。 |
| `std::ets::give_away(table: u64, new_owner: u64) -> Result<bool, String>` | 转移表所有权给目标 Actor。 |
| `std::ets::safe_fixtable(table: u64, fix: bool) -> Result<bool, String>` | 固定或解除固定表以支持安全迭代。 |
| `std::ets::insert(table: u64, object: Term) -> Result<bool, String>` | 插入或替换完整 struct/tuple 行对象。 |
| `std::ets::insert_new(table: u64, object: Term) -> Result<bool, String>` | 仅当主键不存在时插入完整行对象。 |
| `std::ets::insert_many(table: u64, objects: Vec<Term>) -> Result<u64, String>` | 批量插入完整行对象并返回成功条数。 |
| `std::ets::lookup(table: u64, key: Term) -> Result<Option<Term>, String>` | 按主键查询完整行对象（或行列表）。 |
| `std::ets::lookup_versioned(table: u64, key: Term) -> Result<Option<Term>, String>` | 按主键查询版本号与完整行对象。 |
| `std::ets::lookup_versioned_typed(table: u64, key: Term) -> Result<Option<{u64, Term}>, String>` | 按主键查询强类型 `{version, row}` 二元组，供 `ets::lookup_versioned_row/2` 包装为 `VersionedRow`。 |
| `std::ets::lookup_element(table: u64, key: Term, col: u64) -> Result<Option<Term>, String>` | 按主键和 0-based 列下标单列读取（零整行拷贝）。 |
| `std::ets::member(table: u64, key: Term) -> Result<bool, String>` | 零拷贝检查主键是否存在。 |
| `std::ets::count(table: u64, key: Term) -> Result<u64, String>` | 返回指定主键下的记录条数。 |
| `std::ets::update_element(table: u64, key: Term, col: u64, value: Term) -> Result<bool, String>` | 按主键和列下标原地更新非主键列（标量列走共享读锁无写锁原子更新）。 |
| `std::ets::update_counter(table: u64, key: Term, col: u64, delta: i64) -> Result<i64, String>` | 原地原子加减整型计数列（共享读锁下无写锁 CAS）。 |
| `std::ets::update_counter_capped(table: u64, key: Term, col: u64, delta: i64, threshold: i64, set_value: i64) -> Result<i64, String>` | 带阈值回绕/封顶的原地原子计数器更新。 |
| `std::ets::update_counter_default(table: u64, key: Term, col: u64, delta: i64, default_row: Term) -> Result<i64, String>` | 键缺失时先插入默认行再执行原子计数更新。 |
| `std::ets::compare_exchange(table: u64, version: u64, object: Term) -> Result<bool, String>` | 乐观版本匹配时替换完整行对象。 |
| `std::ets::take(table: u64, key: Term) -> Result<Option<Term>, String>` | 原子读取并删除主键对应的记录。 |
| `std::ets::delete(table: u64, key: Term) -> Result<bool, String>` | 按主键删除记录。 |
| `std::ets::delete_object(table: u64, object: Term) -> Result<bool, String>` | 仅当整行完全匹配时删除记录。 |
| `std::ets::first(table: u64) -> Result<Option<Term>, String>` | 返回首条记录（`ordered_set` 按键升序）。 |
| `std::ets::last(table: u64) -> Result<Option<Term>, String>` | 返回末条记录（`ordered_set` 按键最大）。 |
| `std::ets::next(table: u64, key: Term) -> Result<Option<Term>, String>` | 返回严格大于 `key` 的下一条记录。 |
| `std::ets::prev(table: u64, key: Term) -> Result<Option<Term>, String>` | 返回严格小于 `key` 的上一条记录。 |
| `std::ets::range(table: u64, from: Term, to: Term, limit: u64) -> Result<Vec<Term>, String>` | 返回 `[from, to]` 闭区间内最多 `limit` 条有序记录。 |
| `std::ets::remove_range(table: u64, from: Term, to: Term) -> Result<u64, String>` | 删除 `[from, to]` 闭区间内所有记录并返回删除条数。 |
| `std::ets::tab2list(table: u64) -> Result<Vec<Term>, String>` | 导出表内所有记录。 |
| `std::ets::lookup_element_u64(table: u64, key: u64, col: u64) -> Result<Option<u64>, String>` | JIT 寄存器直通快速路径：按 `u64` 主键读取标量列，零 `Term` 装箱与堆分配。 |
| `std::ets::update_counter_u64(table: u64, key: u64, col: u64, delta: i64) -> Result<i64, String>` | JIT 寄存器直通快速路径：按 `u64` 主键在共享读锁下无写锁原子增减计数列。 |
| `std::ets::update_element_u64(table: u64, key: u64, col: u64, value: u64) -> Result<bool, String>` | JIT 寄存器直通快速路径：按 `u64` 主键在共享读锁下无写锁更新标量列。 |
| `std::ets::member_u64(table: u64, key: u64) -> Result<bool, String>` | JIT 寄存器直通快速路径：零装箱检查 `u64` 主键是否存在。 |
| `std::ets::delete_u64(table: u64, key: u64) -> Result<bool, String>` | JIT 寄存器直通快速路径：零装箱按 `u64` 主键删除记录。 |
| `std::ets::select_filter(table: u64, filter: String, limit: u64) -> Result<Vec<Term>, String>` | 下推过滤表达式在分片读锁内就地匹配并返回最多 `limit` 条完整行。 |
| `std::ets::select_filter_page(table: u64, filter: String, limit: u64, cursor: u64) -> Result<{Vec<Term>, Option<u64>}, String>` | 下推过滤分页扫描，返回当前页匹配行与无状态继续游标（`None` 表示扫描结束）。 |
| `std::ets::select_count_filter(table: u64, filter: String) -> Result<u64, String>` | 下推过滤表达式在分片读锁内零拷贝计数。 |
| `std::ets::select_delete_filter(table: u64, filter: String) -> Result<u64, String>` | 下推过滤表达式在分片内就地批量删除并返回删除条数。 |
| `std::ets::insert_u64_4(table: u64, c0: u64, c1: u64, c2: u64, c3: u64) -> Result<bool, String>` | JIT 寄存器直通快速路径：零装箱插入 4 列标量行（内联零堆分配）。 |

### Atom 表原语（`std::cel::*`）

| 签名 | 行为 |
| --- | --- |
| `std::cel::atom_to_string(value: atom) -> String` | 将 Atom 转换为其对应的字符串文本。 |
| `std::cel::string_to_atom(text: String) -> Result<atom, String>` | 将字符串转换为 Atom，不存在时在全局 Atom 表中注册（受表上限约束）。 |
| `std::cel::string_to_existing_atom(text: String) -> Result<atom, String>` | 仅当全局 Atom 表中已存在该名称时返回对应 Atom，否则返回 `Err`。 |
| `std::cel::atom_count() -> u64` | 返回当前全局 Atom 表中已注册的 Atom 数量。 |
| `std::cel::schedulers() -> u64` | 返回当前 VM 运行域配置的活跃调度器工作线程数（至少为 `1`）。 |

### 外部进程端口原语（`std::port::*`）

| 签名 | 行为 |
| --- | --- |
| `std::port::open(command: String, args: Vec<String>, framing: String) -> Result<u64, String>` | 启动外部子进程并按指定分帧模式（如 `line`、`packet4`、`stream`）创建端口句柄。 |
| `std::port::open_timeout(command: String, args: Vec<String>, framing: String, timeout_ms: u64) -> Result<u64, String>` | 在 `timeout_ms` 毫秒内启动外部子进程并创建端口句柄。 |
| `std::port::send(port: u64, data: Binary) -> Result<bool, String>` | 向指定端口的标准输入写入一帧二进制数据。 |
| `std::port::send_timeout(port: u64, data: Binary, timeout_ms: u64) -> Result<bool, String>` | 在 `timeout_ms` 毫秒内向指定端口写入数据。 |
| `std::port::close_stdin(port: u64) -> Result<bool, String>` | 关闭端口的标准输入通道，通知子进程输入结束（EOF）。 |
| `std::port::close_stdin_timeout(port: u64, timeout_ms: u64) -> Result<bool, String>` | 在 `timeout_ms` 毫秒内关闭端口的标准输入通道。 |
| `std::port::recv(port: u64) -> Result<Binary, String>` | 从指定端口读取下一帧二进制输出。 |
| `std::port::recv_timeout(port: u64, timeout_ms: u64) -> Result<Binary, String>` | 在 `timeout_ms` 毫秒内从指定端口读取下一帧输出。 |
| `std::port::exit_status(port: u64) -> Result<String, String>` | 查询外部子进程的退出状态描述文本。 |
| `std::port::exit_status_timeout(port: u64, timeout_ms: u64) -> Result<String, String>` | 在 `timeout_ms` 毫秒内查询外部子进程的退出状态。 |
| `std::port::os_pid(port: u64) -> Result<u64, String>` | 返回端口关联外部子进程的操作系统 PID。 |
| `std::port::os_pid_timeout(port: u64, timeout_ms: u64) -> Result<u64, String>` | 在 `timeout_ms` 毫秒内返回端口关联外部子进程的操作系统 PID。 |
| `std::port::close(port: u64) -> Result<bool, String>` | 关闭端口并回收关联的外部子进程资源。 |
| `std::port::close_timeout(port: u64, timeout_ms: u64) -> Result<bool, String>` | 在 `timeout_ms` 毫秒内关闭端口并回收资源。 |
| `std::port::run(command: String, args: Vec<String>, stdin: String) -> Result<Vec<String>, String>` | 运行外部子进程并等待完成，返回 `[exit_code, stdout, stderr]` 三元素字符串向量。 |
| `std::port::run_timeout(command: String, args: Vec<String>, stdin: String, timeout_ms: u64) -> Result<Vec<String>, String>` | 在 `timeout_ms` 毫秒内运行外部子进程并返回 `[exit_code, stdout, stderr]`，超时时自动终止进程组。 |

### 文件系统变更监听原语（`std::fs_watch::*`）

| 签名 | 行为 |
| --- | --- |
| `std::fs_watch::open(mode: String, debounce_ms: u64, poll_interval_ms: u64) -> Result<u64, String>` | 按指定后端模式（`auto`、`native`、`poll`）、滑动防抖窗口与轮询间隔打开跨平台文件监听器句柄。 |
| `std::fs_watch::open_timeout(mode: String, debounce_ms: u64, poll_interval_ms: u64, timeout_ms: u64) -> Result<u64, String>` | 在 `timeout_ms` 毫秒内打开跨平台文件监听器句柄。 |
| `std::fs_watch::set_filter(handle: u64, flags: u64, rules: Vec<String>) -> Result<bool, String>` | 更新监听器的内核级目录剪枝与文件过滤位掩码及规则集（如 `ed:`、`ie:`、`ee:`、`ig:`、`eg:`、`ah:`）。 |
| `std::fs_watch::set_filter_timeout(handle: u64, flags: u64, rules: Vec<String>, timeout_ms: u64) -> Result<bool, String>` | 在 `timeout_ms` 毫秒内更新监听器的内核级目录剪枝与文件过滤规则。 |
| `std::fs_watch::watch(handle: u64, path: String, recursive: bool) -> Result<bool, String>` | 在 `--io-root` 沙箱边界内添加目录或单文件监听路径，递归模式下自动在底层剪枝跳过排除目录。 |
| `std::fs_watch::watch_timeout(handle: u64, path: String, recursive: bool, timeout_ms: u64) -> Result<bool, String>` | 在 `timeout_ms` 毫秒内添加目录或单文件监听路径。 |
| `std::fs_watch::unwatch(handle: u64, path: String) -> Result<bool, String>` | 解除对指定路径及其子树的底层监听。 |
| `std::fs_watch::unwatch_timeout(handle: u64, path: String, timeout_ms: u64) -> Result<bool, String>` | 在 `timeout_ms` 毫秒内解除对指定路径的底层监听。 |
| `std::fs_watch::recv(handle: u64) -> Result<Vec<Binary>, String>` | 挂起当前协程等待下一批防抖合并后的文件变更事件，返回成对 `[kind, path, ...]` 二进制切片数组。 |
| `std::fs_watch::recv_timeout(handle: u64, timeout_ms: u64) -> Result<Vec<Binary>, String>` | 在 `timeout_ms` 毫秒内等待下一批防抖合并后的文件变更事件。 |
| `std::fs_watch::backend(handle: u64) -> Result<String, String>` | 查询当前监听器实际激活的底层后端标识（如 `inotify`、`fsevents`、`windows`、`kqueue`、`poll` 或 `poll(fallback:...)`）。 |
| `std::fs_watch::backend_timeout(handle: u64, timeout_ms: u64) -> Result<String, String>` | 在 `timeout_ms` 毫秒内查询监听器实际激活的底层后端标识。 |
| `std::fs_watch::platform_info() -> Result<String, String>` | 返回当前宿主平台的文件监听能力摘要（操作系统、架构、原生内核后端支持度与轮询支持度）。 |
| `std::fs_watch::platform_info_timeout(timeout_ms: u64) -> Result<String, String>` | 在 `timeout_ms` 毫秒内返回当前宿主平台的文件监听能力摘要。 |
| `std::fs_watch::watched_count(handle: u64) -> Result<u64, String>` | 返回当前在操作系统内核或轮询器中实际挂载的底层目录与文件监听描述符数量。 |
| `std::fs_watch::watched_count_timeout(handle: u64, timeout_ms: u64) -> Result<u64, String>` | 在 `timeout_ms` 毫秒内返回当前实际挂载的底层监听描述符数量。 |
| `std::fs_watch::inject_overflow(handle: u64) -> Result<bool, String>` | 向监听器注入一条合成 `overflow` 队列溢出事件以触发上层增量重扫自愈验证。 |
| `std::fs_watch::inject_overflow_timeout(handle: u64, timeout_ms: u64) -> Result<bool, String>` | 在 `timeout_ms` 毫秒内向监听器注入一条合成 `overflow` 事件。 |
| `std::fs_watch::close(handle: u64) -> Result<bool, String>` | 关闭文件监听器并立即释放全部底层系统监听描述符，同时唤醒挂起中的等待方。 |
| `std::fs_watch::close_timeout(handle: u64, timeout_ms: u64) -> Result<bool, String>` | 在 `timeout_ms` 毫秒内关闭文件监听器并释放底层系统资源。 |
