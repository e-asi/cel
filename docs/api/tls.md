# 模块 `tls`

TLS 监听、连接、ALPN 协商与代理隧道原地升级。返回的句柄使用 `tcp` 接口收发与关闭。

## 导出函数

### `tls:listen/3`

```cer
listen(address: String, certificate: String, key: String): Result<u64, String>
```

使用 PEM 证书链和私钥开启 TLS 监听。连接通过 `tcp:accept` 获取。

### `tls:listen_alpn/4`

```cer
listen_alpn(address: String, certificate: String, key: String, alpn_csv: String): Result<u64, String>
```

使用 PEM 证书链、私钥与逗号分隔 ALPN 列表（如 `"h2,http/1.1"`）开启 TLS 监听。

### `tls:listen_timeout/4`

```cer
listen_timeout(address: String, certificate: String, key: String, timeout_ms: u64): Result<u64, String>
```

使用 PEM 证书链和私钥开启 TLS 监听。连接通过 `tcp:accept` 获取。 使用毫秒超时。

### `tls:connect/2`

```cer
connect(address: String, server_name: String): Result<u64, String>
```

用内置公共信任根连接服务，按 server_name 验证证书。

### `tls:connect_timeout/3`

```cer
connect_timeout(address: String, server_name: String, timeout_ms: u64): Result<u64, String>
```

用内置公共信任根连接服务，按 server_name 验证证书。 使用毫秒超时。

### `tls:connect_with_ca/3`

```cer
connect_with_ca(address: String, server_name: String, ca: String): Result<u64, String>
```

用指定的 PEM CA 验证 TLS 服务。

### `tls:connect_with_ca_timeout/4`

```cer
connect_with_ca_timeout(address: String, server_name: String, ca: String, timeout_ms: u64): Result<u64, String>
```

用指定的 PEM CA 验证 TLS 服务。 使用毫秒超时。

### `tls:connect_opts/5`

```cer
connect_opts(address: String, server_name: String, ca: String, verify_none: bool, alpn_csv: String): Result<u64, String>
```

带可选 CA、`verify_none` 开关与 ALPN 协议列表（如 `"h2,http/1.1"`）连接 TLS 服务。

### `tls:connect_opts_timeout/6`

```cer
connect_opts_timeout(address: String, server_name: String, ca: String, verify_none: bool, alpn_csv: String, timeout_ms: u64): Result<u64, String>
```

带可选 CA、`verify_none` 开关、ALPN 协议列表与毫秒超时连接 TLS 服务。

### `tls:upgrade_client/5`

```cer
upgrade_client(socket: u64, server_name: String, ca: String, verify_none: bool, alpn_csv: String): Result<Binary, String>
```

将已连接的明文 TCP 套接字原地升级为客户端 TLS 会话（用于 HTTP CONNECT / SOCKS5 代理隧道），返回协商后的 ALPN 字节串。

### `tls:upgrade_client_timeout/6`

```cer
upgrade_client_timeout(socket: u64, server_name: String, ca: String, verify_none: bool, alpn_csv: String, timeout_ms: u64): Result<Binary, String>
```

将已连接的明文 TCP 套接字原地升级为客户端 TLS 会话（带毫秒超时），返回协商后的 ALPN 字节串。

### `tls:handshake/1`

```cer
handshake(socket: u64): Result<Binary, String>
```

主动完成服务端或升级态 TLS 握手并返回协商后的 ALPN 字节串（如 `<<"h2">>`、`<<"http/1.1">>` 或 `<<>>`）。

### `tls:handshake_timeout/2`

```cer
handshake_timeout(socket: u64, timeout_ms: u64): Result<Binary, String>
```

主动完成服务端或升级态 TLS 握手（带毫秒超时）并返回协商后的 ALPN 字节串。

### `tls:alpn_protocol/1`

```cer
alpn_protocol(socket: u64): Result<String, String>
```

查询已连接套接字协商的 ALPN 协议字符串（未协商或明文 TCP 返回 `""`）。
