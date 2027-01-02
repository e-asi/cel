# 模块 `udp`

被动 UDP 数据报。端口 0 由系统分配，地址接受 IPv4 和 IPv6 数字文本。

## 导出函数

### `udp:open/2`

```cer
open(port: u64, ip: String): Result<u64, String>
```

在本地地址绑定端口，返回受当前运行域管理的套接字。

### `udp:sockname/1`

```cer
sockname(socket: u64): Result<{String, u64}, String>
```

获取实际绑定的本地地址和端口。

### `udp:send/4`

```cer
send(socket: u64, ip: String, port: u64, data: Binary): Result<u64, String>
```

发送单个数据报，返回字节数。空 Binary 发送一个空数据报。

### `udp:recv/2`

```cer
recv(socket: u64, limit: u64): Result<{String, u64, Binary}, String>
```

等待一个数据报（无超时），返回发送者地址、端口和内容。limit 为 0 使用运行时上限。

### `udp:recv/3`

```cer
recv(socket: u64, limit: u64, timeout_ms: u64): Result<{String, u64, Binary}, String>
```

等待一个数据报，返回发送者地址、端口和内容。limit 为 0 使用运行时上限。
数据报超过 limit 时丢弃该报并返回 Err。超时单位为毫秒。

### `udp:close/1`

```cer
close(socket: u64): Result<bool, String>
```

由持有者关闭套接字，重复关闭返回 Ok(false)。

### `udp:controlling_process/2`

```cer
controlling_process<P>(socket: u64, new_owner: P): Result<bool, String>
```

将 UDP 套接字的控制权（所有权及 `recv` 读取权限）原子移交给另一个 C1M 进程 `Pid`。
