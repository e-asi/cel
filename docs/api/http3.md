# 模块 `http3`

HTTP/3 客户端与服务端，基于 QUIC 和 TLS 1.3（RFC 9114）。

C1M 进程与 Actor 可共用监听器和会话并发发起接受连接、接受请求或客户端多路复用请求。
接受请求的进程负责读取、应答或关闭该请求句柄；关闭监听器和会话由各自的控制进程执行。
会话请求队列超过 4096 并发流上限时，驱动以 `H3_EXCESSIVE_LOAD` 关闭该会话。

## 导出函数

### `http3:listen/3`

```cer
listen(address: String, certificate: String, key: String): Result<u64, String>
```

监听指定 UDP 地址并启用 QUIC + ALPN `"h3"`。

### `http3:listen_timeout/4`

```cer
listen_timeout(address: String, certificate: String, key: String, timeout_ms: u64): Result<u64, String>
```

监听指定 UDP 地址（带毫秒超时）。

### `http3:local_addr/1`

```cer
local_addr(listener: u64): Result<String, String>
```

返回监听器或会话绑定的本地地址与实际端口。

### `http3:local_addr_timeout/2`

```cer
local_addr_timeout(listener: u64, timeout_ms: u64): Result<String, String>
```

返回监听器或会话绑定的本地地址与实际端口（带毫秒超时）。

### `http3:peer_addr/1`

```cer
peer_addr(handle: u64): Result<String, String>
```

返回服务端会话、客户端会话或请求流的远端 QUIC 对端地址。

### `http3:controlling_process/2`

```cer
controlling_process<P>(handle: u64, new_owner: P): Result<bool, String>
```

将 HTTP/3 监听器或会话的控制权移交给目标进程 `new_owner`。

### `http3:connect/3`

```cer
connect(address: String, server_name: String, ca: String): Result<u64, String>
```

建立客户端 QUIC + HTTP/3 会话（`ca == ""` 使用系统公共信任根，否则按 PEM CA 校验）。

### `http3:connect_timeout/4`

```cer
connect_timeout(address: String, server_name: String, ca: String, timeout_ms: u64): Result<u64, String>
```

建立客户端 QUIC + HTTP/3 会话（带毫秒超时）。

### `http3:connect_opts/4`

```cer
connect_opts(address: String, server_name: String, ca: String, verify_none: bool): Result<u64, String>
```

带可选 PEM CA 与 `verify_none` 证书跳过开关（用于开发/自签名证书）建立客户端 HTTP/3 会话。

### `http3:connect_opts_timeout/5`

```cer
connect_opts_timeout(address: String, server_name: String, ca: String, verify_none: bool, timeout_ms: u64): Result<u64, String>
```

带可选 PEM CA、`verify_none` 开关与毫秒超时建立客户端 HTTP/3 会话。

### `http3:accept/1`

```cer
accept(listener: u64): Result<u64, String>
```

接收并建立服务端 QUIC + HTTP/3 会话。

### `http3:accept_timeout/2`

```cer
accept_timeout(listener: u64, timeout_ms: u64): Result<u64, String>
```

接收并建立服务端 QUIC + HTTP/3 会话（带毫秒超时）。

### `http3:send_request/5`

```cer
send_request(session: u64, method: String, uri: String, headers: Vec<Binary>, body: Binary): Result<Vec<Binary>, String>
```

发送请求并读取响应，结果依次为 `[状态码 ASCII, 正文, 名0, 值0, ...]`。

### `http3:send_request_timeout/6`

```cer
send_request_timeout(session: u64, method: String, uri: String, headers: Vec<Binary>, body: Binary, timeout_ms: u64): Result<Vec<Binary>, String>
```

发送请求并读取响应（带毫秒超时），结果依次为 `[状态码 ASCII, 正文, 名0, 值0, ...]`。

### `http3:accept_request/1`

```cer
accept_request(session: u64): Result<u64, String>
```

从服务端会话取得下一个请求流句柄。

### `http3:accept_request_timeout/2`

```cer
accept_request_timeout(session: u64, timeout_ms: u64): Result<u64, String>
```

从服务端会话取得下一个请求流句柄（带毫秒超时）。

### `http3:read_request/1`

```cer
read_request(request: u64): Result<Vec<Binary>, String>
```

读取请求的方法、URI、正文以及扁平化小写名值对 `[method, uri, body, k0, v0, ...]`。

### `http3:read_request_timeout/2`

```cer
read_request_timeout(request: u64, timeout_ms: u64): Result<Vec<Binary>, String>
```

读取请求的方法、URI、正文以及扁平化小写名值对（带毫秒超时）。

### `http3:respond/4`

```cer
respond(request: u64, status: u64, headers: Vec<Binary>, body: Binary): Result<bool, String>
```

回复请求并释放请求流句柄。

### `http3:respond_timeout/5`

```cer
respond_timeout(request: u64, status: u64, headers: Vec<Binary>, body: Binary, timeout_ms: u64): Result<bool, String>
```

回复请求并释放请求流句柄（带毫秒超时）。

### `http3:close/1`

```cer
close(handle: u64): Result<bool, String>
```

释放监听器、会话或未应答的请求流句柄。

### `http3:close_timeout/2`

```cer
close_timeout(handle: u64, timeout_ms: u64): Result<bool, String>
```

释放监听器、会话或未应答的请求流句柄（带毫秒超时）。
