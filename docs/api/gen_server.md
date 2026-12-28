# 模块 `gen_server`

OTP `GenServer` 通用有状态服务契约与编译期单态化辅助模块。

支持两种模式：
1. **C1M `behaviour(gen_server).` 编译期零开销单态化服务**：
   声明 `struct State`、`enum Call { Variant(...) -> ReplyTy }`、`enum Cast` 及标准回调
   `init` / `handle_continue` / `handle_call` / `handle_cast` / `handle_info` / `terminate`，
   由编译器展开为 1-Byte `EnvelopeKind` 静态分发循环与 Cache Line 0 四态 `call_epoch` 直通回复槽。
2. **传统 `actor Name { on Handler() }` 兼容调用**：
   保留 `gen_server:call(actor, Actor::Handler(...))`、`cast`、`send_request` 与 `receive_response`。

## 导出类型

### `enum CallReply<R, S>`

```cer
enum CallReply<R, S> {
    Reply({R, S}),
    NoReply(S),
    Stop({atom, R, S})
}
```

传统 `actor` 同步调用返回值（向后兼容保留）。

### `enum CastReply<S>`

```cer
enum CastReply<S> {
    NoReply(S),
    Stop({atom, S})
}
```

传统 `actor` 异步投递返回值（向后兼容保留）。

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

### `struct FromAny`

```cer
struct FromAny { caller: Pid, reply_token: u64 }
```

类型擦除同步调用回复凭据（`handle_call` 第 2 参数，16B `Copy`）。

### `struct From<R>`

```cer
struct From<R> { caller: Pid, reply_token: u64 }
```

静态强类型同步调用回复凭据（可安全跨进程移交子 Worker 异步调用 `gen_server:reply_to`，16B `Copy`）。

### `enum Init<S>`

```cer
enum Init<S> {
    Ok(S),
    OkTimeout({S, u64}),
    Continue({S, atom}),
    Hibernate(S),
    Ignore,
    Stop(ExitReason)
}
```

`init(...)` 回调标准返回枚举。

### `enum NextAction`

```cer
enum NextAction {
    KeepInfinite,
    Timeout(u64),
    Continue(atom),
    Hibernate,
    Stop(ExitReason)
}
```

单轮回调完成后的下一步调度指令。

### `struct CallResult<S>`

```cer
struct CallResult<S> { state: S, action: NextAction, replied: bool }
```

`handle_call` / `handle_cast` / `handle_info` / `handle_continue` 统一单态化步进结果。

### `enum InfoPayload`

```cer
enum InfoPayload {
    Atom(atom),
    Int(i64),
    UInt(u64),
    Bool(bool),
    Text(String),
    Bytes(Binary),
    PidVal(Pid),
    Raw(Binary)
}
```

非结构化 `Info::User` 消息载荷摘要。

### `enum Info`

```cer
enum Info {
    Exit({Pid, ExitReason}),
    Down({MonitorRef, Pid, ExitReason}),
    Timeout,
    User(InfoPayload)
}
```

`handle_info` 统一系统信号、空闲超时与非结构化消息枚举。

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

### `gen_server:init_ok/1`

```cer
init_ok<S>(state: S): Init<S>
```

初始化成功并进入 `'infinity'` 零定时器等待态。

### `gen_server:init_timeout/2`

```cer
init_timeout<S>(state: S, timeout_ms: u64): Init<S>
```

初始化成功并挂载 `timeout_ms` 空闲超时。

### `gen_server:init_continue/2`

```cer
init_continue<S>(state: S, tag: atom): Init<S>
```

初始化立即向调用方/Supervisor 返回 `Ok(pid)`，并在消费任何外部邮箱消息前优先执行 `handle_continue(tag, state)`。

### `gen_server:init_hibernate/1`

```cer
init_hibernate<S>(state: S): Init<S>
```

初始化成功并立即收缩进入 `hibernate` 休眠等待态。

### `gen_server:init_ignore/0`

```cer
init_ignore<S>(): Init<S>
```

忽略本次启动请求（进程正常退出，启动方收到 `Err(ExitReason::Normal)`）。

### `gen_server:init_stop/1`

```cer
init_stop<S, R: process::IntoExitReason>(reason: R): Init<S>
```

初始化中止并以 `reason` 失败返回。

### `gen_server:legacy_reply/2`

```cer
legacy_reply<R, S>(reply_val: R, new_state: S): CallReply<R, S>
```

传统 `actor` 同步回复构造器（非 `behaviour(gen_server)` 模块调用 `gen_server:reply` 时自动路由至此）。

### `gen_server:reply/2`

```cer
reply<R, S>(resp: R, next_state: S): CallResult<S>
```

在 `handle_call` 中回复 `resp` 并提交新状态 `next_state`（无空闲超时，零时间轮开销）。

### `gen_server:reply_timeout/3`

```cer
reply_timeout<R, S>(resp: R, next_state: S, timeout_ms: u64): CallResult<S>
```

在 `handle_call` 中回复 `resp`、提交 `next_state` 并设置 `timeout_ms` 空闲超时。

### `gen_server:reply_continue/3`

```cer
reply_continue<R, S>(resp: R, next_state: S, tag: atom): CallResult<S>
```

在 `handle_call` 中回复 `resp`、提交 `next_state` 并排入下一顺位 `handle_continue(tag, state)`。

### `gen_server:reply_hibernate/2`

```cer
reply_hibernate<R, S>(resp: R, next_state: S): CallResult<S>
```

在 `handle_call` 中回复 `resp`、提交 `next_state` 并进入 `hibernate` 内存压缩等待。

### `gen_server:noreply/1`

```cer
noreply<S>(next_state: S): CallResult<S>
```

不立即回复（或用于 `handle_cast` / `handle_info` / `handle_continue`），提交 `next_state` 继续运行。

### `gen_server:noreply_timeout/2`

```cer
noreply_timeout<S>(next_state: S, timeout_ms: u64): CallResult<S>
```

不立即回复，提交 `next_state` 并设置 `timeout_ms` 空闲超时。

### `gen_server:noreply_continue/2`

```cer
noreply_continue<S>(next_state: S, tag: atom): CallResult<S>
```

不立即回复，提交 `next_state` 并在读取下一条外部消息前优先执行 `handle_continue(tag, state)`。

### `gen_server:noreply_hibernate/1`

```cer
noreply_hibernate<S>(next_state: S): CallResult<S>
```

不立即回复，提交 `next_state` 并触发 `hibernate` 收缩内存。

### `gen_server:stop/2`

```cer
stop<S, R: process::IntoExitReason>(reason: R, next_state: S): CallResult<S>
```

以 `reason` 触发 `terminate(reason, next_state)` 后优雅停止服务。

### `gen_server:stop_reply/3`

```cer
stop_reply<Resp, S, R: process::IntoExitReason>(reason: R, resp: Resp, next_state: S): CallResult<S>
```

在 `handle_call` 中先执行 `terminate(reason, next_state)`，再向调用方提交 `resp` 并以 `reason` 停止服务。

### `gen_server:bind_from/2`

```cer
bind_from<Req, R>(req: Req, from: FromAny): From<R>
```

将 `FromAny` 与当前 `Call` 请求分支绑定为静态强类型的 `From<R>`（编译期校验 `R` 与变体声明 `-> ReplyTy` 一致）。

### `gen_server:reply_to/2`

```cer
reply_to<R>(from: From<R>, resp: R): bool
```

通过强类型 `From<R>` 直接向调用方四态直通槽（`<= 24B` 零分配同缓存行）或回退信封投递回复。
若调用方已超时或退出，自动在发送侧静默释放丢弃并返回 `false`。

### `gen_server:noreply_call/1`

```cer
noreply_call<R, S>(next_state: S): CallReply<R, S>
```

传统 `CallReply::NoReply` 辅助构造器（向后兼容保留）。

### `gen_server:stop_call/3`

```cer
stop_call<R, S>(reason: atom, resp: R, next_state: S): CallReply<R, S>
```

传统 `CallReply::Stop` 辅助构造器（向后兼容保留）。

### `gen_server:stop_cast/2`

```cer
stop_cast<S>(reason: atom, next_state: S): CastReply<S>
```

传统 `CastReply::Stop` 辅助构造器（向后兼容保留）。

### `gen_server:unwrap_call_result/1`

```cer
unwrap_call_result<R>(raw: Result<Option<R>, String>): Result<R, CallError>
```

将 `receive(ref, ..., timeout)` 的原始结果归一化为 `Result<R, CallError>`。

### `gen_server:finish_call/2`

```cer
finish_call<R>(pending: Ref, raw: Result<Option<R>, String>): Result<R, CallError>
```

完成一次传统 `ActorRef` 调用，超时后取消等待中的请求。
