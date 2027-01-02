# 模块 `tcp`

TCP 字节流、长度帧及控制 Actor 的主动与被动收包。网络操作在等待期间挂起当前任务。

## 导出类型

### `enum Packet`

```cer
enum Packet {
    Packet2,
    Packet4,
    Line
}
```

2 字节、4 字节网络字节序长度帧，或以 LF 结尾的行。

### `enum ActivePacket`

```cer
enum ActivePacket {
    Raw,
    Line,
    Packet2,
    Packet4
}
```

主动投递的包边界。

## 导出函数

### `tcp:listen/1`

```cer
listen(address: String): Result<u64, String>
```

绑定本地地址并开始监听。端口 `0` 由系统分配。

### `tcp:listen_timeout/2`

```cer
listen_timeout(address: String, timeout_ms: u64): Result<u64, String>
```

绑定本地地址并开始监听。端口 `0` 由系统分配。 使用毫秒超时。

### `tcp:connect/1`

```cer
connect(address: String): Result<u64, String>
```

连接数值 IP 地址与端口。域名可先交给 `dns:resolve`。

### `tcp:connect_timeout/2`

```cer
connect_timeout(address: String, timeout_ms: u64): Result<u64, String>
```

连接数值 IP 地址与端口。域名可先交给 `dns:resolve`。使用毫秒超时。

### `tcp:accept/1`

```cer
accept(listener: u64): Result<u64, String>
```

等待一个连接。多个 Actor 可以共享一个监听器。

### `tcp:accept_timeout/2`

```cer
accept_timeout(listener: u64, timeout_ms: u64): Result<u64, String>
```

等待一个连接。多个 Actor 可以共享一个监听器。 使用毫秒超时。

### `tcp:accept_or_shutdown/1`

```cer
accept_or_shutdown(listener: u64): Result<u64, String>
```

等待连接，服务开始关闭时结束等待。

### `tcp:accept_or_shutdown_timeout/2`

```cer
accept_or_shutdown_timeout(listener: u64, timeout_ms: u64): Result<u64, String>
```

等待连接，服务开始关闭时结束等待。 使用毫秒超时。

### `tcp:recv/2`

```cer
recv(socket: u64, max_bytes: u64): Result<Binary, String>
```

读取最多指定字节数。空 Binary 表示对端结束发送。

### `tcp:recv_timeout/3`

```cer
recv_timeout(socket: u64, max_bytes: u64, timeout_ms: u64): Result<Binary, String>
```

读取最多指定字节数。空 Binary 表示对端结束发送。 使用毫秒超时。

### `tcp:recv_exact/2`

```cer
recv_exact(socket: u64, bytes: u64): Result<Binary, String>
```

读取指定字节数。提前 EOF 返回错误。

### `tcp:recv_exact_timeout/3`

```cer
recv_exact_timeout(socket: u64, bytes: u64, timeout_ms: u64): Result<Binary, String>
```

读取指定字节数。提前 EOF 返回错误。 使用毫秒超时。

### `tcp:recv_exact_or_shutdown/2`

```cer
recv_exact_or_shutdown(socket: u64, bytes: u64): Result<Binary, String>
```

读取指定字节数。提前 EOF 或服务关闭时返回错误。

### `tcp:recv_exact_or_shutdown_timeout/3`

```cer
recv_exact_or_shutdown_timeout(socket: u64, bytes: u64, timeout_ms: u64): Result<Binary, String>
```

读取指定字节数，可在服务关闭或毫秒超时时结束等待。

### `tcp:write/2`

```cer
write(socket: u64, bytes: Binary): Result<u64, String>
```

发送原始字节，返回正文长度。

### `tcp:write_timeout/3`

```cer
write_timeout(socket: u64, bytes: Binary, timeout_ms: u64): Result<u64, String>
```

发送原始字节，返回正文长度。 使用毫秒超时。

### `tcp:recv_until/3`

```cer
recv_until(socket: u64, delimiter: Binary, max_bytes: u64): Result<Option<Binary>, String>
```

读取至分隔符，结果包含分隔符。

### `tcp:recv_until_timeout/4`

```cer
recv_until_timeout(socket: u64, delimiter: Binary, max_bytes: u64, timeout_ms: u64): Result<Option<Binary>, String>
```

读取至分隔符，结果包含分隔符。 使用毫秒超时。

### `tcp:recv_until_or_shutdown/3`

```cer
recv_until_or_shutdown(socket: u64, delimiter: Binary, max_bytes: u64): Result<Option<Binary>, String>
```

等待分隔符，正常 EOF 或服务关闭时返回 `Ok(None)`。

### `tcp:recv_until_or_shutdown_timeout/4`

```cer
recv_until_or_shutdown_timeout(socket: u64, delimiter: Binary, max_bytes: u64, timeout_ms: u64): Result<Option<Binary>, String>
```

等待分隔符，正常 EOF 或服务关闭时返回 `Ok(None)`。 使用毫秒超时。

### `tcp:close/1`

```cer
close(socket: u64): Result<bool, String>
```

关闭连接或监听器。`false` 表示句柄已经失效。

### `tcp:close_timeout/2`

```cer
close_timeout(socket: u64, timeout_ms: u64): Result<bool, String>
```

关闭连接或监听器。`false` 表示句柄已经失效。 使用毫秒超时。

### `tcp:sockname/1`

```cer
sockname(socket: u64): Result<String, String>
```

返回本地地址和端口。

### `tcp:sockname_timeout/2`

```cer
sockname_timeout(socket: u64, timeout_ms: u64): Result<String, String>
```

返回本地地址和端口。 使用毫秒超时。

### `tcp:peername/1`

```cer
peername(socket: u64): Result<String, String>
```

返回连接对端的地址和端口。

### `tcp:peername_timeout/2`

```cer
peername_timeout(socket: u64, timeout_ms: u64): Result<String, String>
```

返回连接对端的地址和端口。 使用毫秒超时。

### `tcp:recv_packet/3`

```cer
recv_packet(socket: u64, packet: Packet, max_bytes: u64): Result<Option<Binary>, String>
```

读取一帧。正常 EOF 返回 `Ok(None)`，长度为零的帧返回 `Ok(Some(<<>>))`。

### `tcp:recv_packet_timeout/4`

```cer
recv_packet_timeout(socket: u64, packet: Packet, max_bytes: u64, timeout_ms: u64): Result<Option<Binary>, String>
```

读取一帧。正常 EOF 返回 `Ok(None)`，长度为零的帧返回 `Ok(Some(<<>>))`。 使用毫秒超时。

### `tcp:recv_packet_or_shutdown/3`

```cer
recv_packet_or_shutdown(socket: u64, packet: Packet, max_bytes: u64): Result<Option<Binary>, String>
```

读取一帧，正常 EOF 或服务关闭时返回 `Ok(None)`。

### `tcp:recv_packet_or_shutdown_timeout/4`

```cer
recv_packet_or_shutdown_timeout(socket: u64, packet: Packet, max_bytes: u64, timeout_ms: u64): Result<Option<Binary>, String>
```

读取一帧，正常 EOF 或服务关闭时返回 `Ok(None)`。 使用毫秒超时。

### `tcp:send_packet/3`

```cer
send_packet(socket: u64, packet: Packet, bytes: Binary): Result<u64, String>
```

发送一帧并返回正文长度。Packet2 正文最多 65535 字节，Line 正文不得含 LF。

### `tcp:send_packet_timeout/4`

```cer
send_packet_timeout(socket: u64, packet: Packet, bytes: Binary, timeout_ms: u64): Result<u64, String>
```

发送一帧并返回正文长度。Packet2 正文最多 65535 字节，Line 正文不得含 LF。 使用毫秒超时。

### `tcp:nodelay/1`

```cer
nodelay(socket: u64): Result<bool, String>
```

读取已连接 TCP 或 TLS 套接字的 TCP_NODELAY 设置。

### `tcp:nodelay_timeout/2`

```cer
nodelay_timeout(socket: u64, timeout_ms: u64): Result<bool, String>
```

读取已连接 TCP 或 TLS 套接字的 TCP_NODELAY 设置。使用毫秒超时。

### `tcp:set_nodelay/2`

```cer
set_nodelay(socket: u64, enabled: bool): Result<bool, String>
```

设置已连接 TCP 或 TLS 套接字的 TCP_NODELAY，成功返回 Ok(true)。

### `tcp:set_nodelay_timeout/3`

```cer
set_nodelay_timeout(socket: u64, enabled: bool, timeout_ms: u64): Result<bool, String>
```

设置已连接 TCP 或 TLS 套接字的 TCP_NODELAY，成功返回 Ok(true)。使用毫秒超时。

### `tcp:recv_or_shutdown/2`

```cer
recv_or_shutdown(socket: u64, max_bytes: u64): Result<Binary, String>
```

读取一段原始字节，正常 EOF 返回空 Binary，服务关闭返回 Err。

### `tcp:recv_or_shutdown_timeout/3`

```cer
recv_or_shutdown_timeout(socket: u64, max_bytes: u64, timeout_ms: u64): Result<Binary, String>
```

读取一段原始字节，正常 EOF 返回空 Binary，服务关闭返回 Err。使用毫秒超时。

### `tcp:active/3`

```cer
active(socket: u64, packet: ActivePacket, max_bytes: u64): Result<bool, String>
```

持续向当前控制 Actor 的 TcpEvent 处理器投递。

### `tcp:active_once/3`

```cer
active_once(socket: u64, packet: ActivePacket, max_bytes: u64): Result<bool, String>
```

投递一条数据消息后自动转为被动模式。

### `tcp:active_n/4`

```cer
active_n(socket: u64, count: u64, packet: ActivePacket, max_bytes: u64): Result<bool, String>
```

新设 1 至 32767 个数据包的投递额度，额度耗尽时通知 TcpEvent。

### `tcp:passive/1`

```cer
passive(socket: u64): Result<bool, String>
```

停止主动读取，正在组装的半包仍可从连接读取。已完成事件继续投递，驱动队列排空后可被动读取或移交控制权。

### `tcp:write_vectored/2`

```cer
write_vectored(socket: u64, chunks: Vec<Binary>): Result<u64, String>
```

按顺序写入所有分段，返回总字节数。

### `tcp:write_vectored_timeout/3`

```cer
write_vectored_timeout(socket: u64, chunks: Vec<Binary>, timeout_ms: u64): Result<u64, String>
```

按顺序写入所有分段，返回总字节数。 等待上限由 timeout_ms 指定。

### `tcp:recv_frames/3`

```cer
recv_frames(socket: u64, max_bytes: u64, max_messages: u64): Result<Option<Vec<Binary>>, String>
```

批量读取四字节大端长度帧，正常 EOF 返回 None。

### `tcp:recv_frames_timeout/4`

```cer
recv_frames_timeout(socket: u64, max_bytes: u64, max_messages: u64, timeout_ms: u64): Result<Option<Vec<Binary>>, String>
```

批量读取四字节大端长度帧，正常 EOF 返回 None。 等待上限由 timeout_ms 指定。

### `tcp:send_frames/2`

```cer
send_frames(socket: u64, messages: Vec<Binary>): Result<u64, String>
```

批量发送四字节大端长度帧。

### `tcp:send_frames_timeout/3`

```cer
send_frames_timeout(socket: u64, messages: Vec<Binary>, timeout_ms: u64): Result<u64, String>
```

批量发送四字节大端长度帧。 等待上限由 timeout_ms 指定。

### `tcp:exchange/3`

```cer
exchange(address: String, request: Binary, max_bytes: u64): Result<Binary, String>
```

单次请求-响应短连接辅助：连接指定地址、发送请求并读取最多 `max_bytes` 字节响应后关闭。

### `tcp:controlling_process/2`

```cer
controlling_process<P>(socket: u64, new_owner: P): Result<bool, String>
```

将已连接套接字的控制权（所有权及后续主动投递目标）移交给另一个 C1M 进程 `Pid`。

### `tcp:linger_close/1`

```cer
linger_close(socket: u64): Result<bool, String>
```

半关闭发送端并排空内核已到达字节后再关闭套接字（防止 HTTP 413/早关闭触发 TCP RST）。
