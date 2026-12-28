# 模块 `port`

外部进程隔离 Port 标准库模块（类似 Erlang `port`）。
支持 `line`、`packet4`/`p4`、`packet2`/`p2`、`packet1`/`p1` 与 `raw` 分帧，
以及一次性命令执行 `run/2`、`run/3`、`run_input/4`（捕获 stdout/stderr/退出码）。
需通过 `--allow-port CMD` 显式授权，Actor 退出或超时时自动终止子进程树。

## 导出类型

### `struct RunResult`

```cer
struct RunResult { exit_code: i64, stdout: String, stderr: String }
```

一次性外部命令执行结果，包含退出码、标准输出与标准错误。

## 导出函数

### `port:open/3`

```cer
open(command: String, args: Vec<String>, framing: String): Result<u64, String>
```

打开受隔离的外部子进程，返回 Port 句柄。
`framing` 可选 `"line"`、`"packet4"`/`"p4"`、`"packet2"`/`"p2"`、`"packet1"`/`"p1"` 或 `"raw"`。

### `port:open_line/2`

```cer
open_line(command: String, args: Vec<String>): Result<u64, String>
```

以按行分帧（`line`）打开外部子进程。

### `port:open_packet4/2`

```cer
open_packet4(command: String, args: Vec<String>): Result<u64, String>
```

以 4 字节大端长度前缀（`packet4`）打开外部子进程。

### `port:send/2`

```cer
send(handle: u64, data: Binary): Result<bool, String>
```

向 Port 的标准输入发送一帧数据（受有界队列背压保护）。

### `port:close_stdin/1`

```cer
close_stdin(handle: u64): Result<bool, String>
```

关闭 Port 的标准输入管道（向交互式子进程发送 EOF，同时继续读取其输出）。

### `port:recv/1`

```cer
recv(handle: u64): Result<Binary, String>
```

从 Port 的标准输出读取下一帧数据；子进程退出时返回 `Err("port_closed:...")`。

### `port:recv_timeout/2`

```cer
recv_timeout(handle: u64, timeout_ms: u64): Result<Binary, String>
```

带毫秒超时的 Port 读取。

### `port:exit_status/1`

```cer
exit_status(handle: u64): Result<String, String>
```

查询子进程状态：`"running"`、`"exit:<code>"` 或 `"signal"`。

### `port:os_pid/1`

```cer
os_pid(handle: u64): Result<u64, String>
```

获取子进程 OS PID。

### `port:close/1`

```cer
close(handle: u64): Result<bool, String>
```

关闭 Port 并终止对应外部子进程。

### `port:run/2`

```cer
run(command: String, args: Vec<String>): Result<RunResult, String>
```

一次性运行外部命令（无标准输入，默认 30s 超时），返回退出码、stdout 与 stderr。

### `port:run_timeout/3`

```cer
run_timeout(command: String, args: Vec<String>, timeout_ms: u64): Result<RunResult, String>
```

一次性运行外部命令（指定毫秒超时），返回退出码、stdout 与 stderr。

### `port:run_input/4`

```cer
run_input(command: String, args: Vec<String>, stdin_text: String, timeout_ms: u64): Result<RunResult, String>
```

一次性运行外部命令，写入 `stdin_text` 后关闭 stdin 并等待退出（带毫秒超时）。
