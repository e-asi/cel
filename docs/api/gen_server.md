# 模块 `gen_server`

OTP `GenServer` 通用有状态服务契约与辅助模块。
使用 `gen_server:call(actor, Actor::Handler(args))` 发起类型化请求，返回 `Result<R, CallError>`。
可传入第三个参数指定超时毫秒数，默认 5000 毫秒。编译器根据消息构造器推导回复类型。
`cast(actor, Actor::Message(...))` 投递后返回，`send_request(actor, message)` 返回供 receive 等待的 Ref。
receive_response(ref, timeout_ms) 从原请求推导回复类型，超时保留 Ref 以供再次等待。
这些入口由编译器根据 Actor 消息的实际类型展开。

## 定位与生命周期契约

Cel 中的 `gen_server` 是**建立在静态类型 `actor` 之上的调用约定与返回值辅助模块**，而非 Erlang 那种依赖运行时动态回调表（`handle_call/3`、`handle_cast/2`、`terminate/2`）的行为进程：

- **强类型消息分发**：`gen_server:call` / `cast` / `send_request` / `receive_response` 在编译期直接展开为对应 `Actor::Handler(...)` 的强类型请求与接收，不存在未类型化的 `handle_call` / `handle_cast` 兜底分发。
- **初始化（`init`）**：简单状态直接在 `actor { state { ... } }` 中声明初值；需要带超时门控的异步初始化时，使用 `supervise_start(MyActor::Init(...), ...)`（初始化 handler 返回 `Result<bool, String>`）。
- **收尾与停机（无隐式 `terminate/2` 钩子）**：Cel 不提供隐式的 `terminate/2` 回调。局部资源清理由 `defer` 负责；需要显式收尾逻辑时，提供具名 `Shutdown` handler，并在监督器侧通过 `ChildSpec.shutdown_ms` 预留优雅 drain 时间，让在途消息自然完成。
- **异步通知与系统事件（`handle_info` 等价物）**：单向消息（`send` / `gen_server:cast`）和定时消息（`send_after`）统一由 `actor` 中具名的普通 handler 处理；链接退出信号通过 `trap_exit` + `receive_exit` 接收，监视下线事件通过 `monitor` + `down` 接收。

## 导出类型

### `enum CallReply<R, S>`

```cer
enum CallReply<R, S> {
    Reply({R, S}),
    NoReply(S),
    Stop({atom, R, S})
}
```

同步调用（`handle_call`）标准返回值。

### `enum CastReply<S>`

```cer
enum CastReply<S> {
    NoReply(S),
    Stop({atom, S})
}
```

异步投递（`handle_cast` / `handle_info`）标准返回值。

### `enum CallError`

```cer
enum CallError {
    Timeout,
    Exit(String),
    Cancelled
}
```

同步调用超时与错误分类。

### `struct CallOptions`

```cer
struct CallOptions { timeout_ms: u64 }
```

`GenServer` 同步请求选项。

## 导出函数

### `gen_server:default_timeout_ms/0`

```cer
default_timeout_ms(): u64
```

返回 OTP 默认同步调用超时（5000 毫秒）。

### `gen_server:options/1`

```cer
options(timeout_ms: u64): CallOptions
```

构造指定超时毫秒数的 `CallOptions`。

### `gen_server:reply/2`

```cer
reply<R, S>(resp: R, next_state: S): CallReply<R, S>
```

构造 `CallReply::Reply`，向调用方回复 `resp` 并提交新状态 `next_state`。

### `gen_server:noreply_call/1`

```cer
noreply_call<R, S>(next_state: S): CallReply<R, S>
```

构造 `CallReply::NoReply`，延迟回复并提交新状态 `next_state`。

### `gen_server:stop_call/3`

```cer
stop_call<R, S>(reason: atom, resp: R, next_state: S): CallReply<R, S>
```

构造 `CallReply::Stop`，回复 `resp` 后以 `reason` 优雅停止服务。

### `gen_server:noreply/1`

```cer
noreply<S>(next_state: S): CastReply<S>
```

构造 `CastReply::NoReply`，提交新状态 `next_state` 继续运行。

### `gen_server:stop_cast/2`

```cer
stop_cast<S>(reason: atom, next_state: S): CastReply<S>
```

构造 `CastReply::Stop`，以 `reason` 优雅停止服务。

### `gen_server:unwrap_call_result/1`

```cer
unwrap_call_result<R>(raw: Result<Option<R>, String>): Result<R, CallError>
```

将 `receive(ref, ..., timeout)` 的原始结果归一化为 `Result<R, CallError>`。

### `gen_server:finish_call/2`

```cer
finish_call<R>(pending: Ref, raw: Result<Option<R>, String>): Result<R, CallError>
```

完成一次调用，超时后取消等待中的请求。需要保留 Ref 以接收迟到回复时可使用 unwrap_call_result。
