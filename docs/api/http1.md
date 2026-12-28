# 模块 `http1`

基于现有 TCP 或 TLS 连接的 HTTP/1.x 异步报文收发。

## 导出类型

### `struct Message`

```cer
struct Message { head: Json, body: Binary }
```

完整的 HTTP/1 消息，head 保留解析过的元数据，body 保留原始正文字节。

## 导出函数

### `http1:send_request/7`

```cer
send_request(socket: u64, method: String, target: String, host: String, headers: Json, body: Binary, timeout_ms: u64): Result<u64, String>
```

发送 HTTP/1.1 请求及正文，返回写出的字节数。timeout_ms 限制写入操作。

### `http1:send_response/5`

```cer
send_response(socket: u64, status: u64, headers: Json, body: Binary, timeout_ms: u64): Result<u64, String>
```

发送 HTTP/1.1 响应及正文，返回写出的字节数。timeout_ms 限制写入操作。

### `http1:recv_request_head/2`

```cer
recv_request_head(socket: u64, timeout_ms: u64): Result<Option<Json>, String>
```

读取并解析请求头（与 `UCELL_HTTP_MAX_HEADER_BYTES` 配置联动，默认 256 KiB；自定义上限请用 `recv_request_head_limited`）。正常 EOF 返回 Ok(None)。

### `http1:recv_request_head_limited/3`

```cer
recv_request_head_limited(socket: u64, max_bytes: u64, timeout_ms: u64): Result<Option<Json>, String>
```

读取并解析请求头，对收包与解析层使用同一个 `max_bytes` 上限。正常 EOF 返回 Ok(None)。

### `http1:recv_response_head/2`

```cer
recv_response_head(socket: u64, timeout_ms: u64): Result<Option<Json>, String>
```

读取并解析响应头（与 `UCELL_HTTP_MAX_HEADER_BYTES` 配置联动，默认 256 KiB；自定义上限请用 `recv_response_head_limited`）。正常 EOF 返回 Ok(None)。

### `http1:recv_response_head_limited/3`

```cer
recv_response_head_limited(socket: u64, max_bytes: u64, timeout_ms: u64): Result<Option<Json>, String>
```

读取并解析响应头，对收包与解析层使用同一个 `max_bytes` 上限。正常 EOF 返回 Ok(None)。

### `http1:recv_request/3`

```cer
recv_request(socket: u64, max_body: u64, timeout_ms: u64): Result<Option<Message>, String>
```

读取一条请求。无长度、无分块编码的请求正文为空，保留连接上的后续报文。

### `http1:recv_response/4`

```cer
recv_response(socket: u64, method: String, max_body: u64, timeout_ms: u64): Result<Option<Message>, String>
```

读取一条响应，按原请求方法判断 HEAD 和 CONNECT。1xx 可逐条读取。
有长度时要求精确字节数，无长度响应读到 EOF，所有分段共享一个毫秒超时。
