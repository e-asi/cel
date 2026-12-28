# 模块 `supervisor`

OTP 声明式监督树（`Supervisor`）策略、子进程规格与声明式启动/停机入口。

编译器展开的声明式监督入口（与 `gen_server:call` 同机制，保留静态 Actor 类型）：
- `supervisor:configure(SelfActor, flags)`：按 `SupFlags` 配置当前监督器的策略与熔断窗口。
- `supervisor:start_child(ChildActor, spec)`：按 `ChildSpec`（含 `shutdown_ms`）启动单个子进程并返回 `ChildRef<ChildActor>`。
- `supervisor:start(SelfActor, flags, ChildActor, specs)`：先配置 `flags`，再按 `specs` 声明顺序启动全部同类型子进程，返回 `Vec<ChildRef<ChildActor>>`。
- `supervisor:stop(SelfActor)`：进入 drain 状态并按创建逆序优雅停止全部子进程（遵循各自 `shutdown_ms`），返回停止数量 `u64`。
- `supervisor:info(SelfActor)`：返回当前监督器的运行时 `SupervisionInfo` 快照（11 字段：`configured`/`strategy`/`max_restarts`/`window_ms`/`recent_restarts`/`children`/`running`/`starting`/`backoff`/`failures`/`next_retry_ms`）。

## 导出类型

### `enum Strategy`

```cer
enum Strategy {
    OneForOne,
    OneForAll,
    RestForOne
}
```

监督树重启策略（对应 Erlang OTP 三大标准策略）。

### `enum Restart`

```cer
enum Restart {
    Permanent,
    Transient,
    Temporary
}
```

子进程重启模式。

### `struct SupFlags`

```cer
struct SupFlags { strategy: Strategy, max_restarts: u64, max_seconds: u64 }
```

监督器全局配置：重启策略与熔断窗口（`max_seconds` 秒内最多重启 `max_restarts` 次）。

### `struct ChildSpec`

```cer
struct ChildSpec { id: String, restart: Restart, max_restarts: u64, window_ms: u64, shutdown_ms: u64 }
```

子进程声明规格（`ChildSpec`）。`shutdown_ms` 默认 5000ms，`0` 表示立即强杀（brutal kill）。

## 导出函数

### `supervisor:strategy_name/1`

```cer
strategy_name(strategy: Strategy): String
```

将 `Strategy` 枚举转换为运行时 `supervision(...)` 所需的策略名字符串。

### `supervisor:restart_name/1`

```cer
restart_name(restart: Restart): String
```

将 `Restart` 枚举转换为运行时 `supervise(...)` 所需的重启策略字符串。

### `supervisor:flags/3`

```cer
flags(strategy: Strategy, max_restarts: u64, max_seconds: u64): SupFlags
```

构造监督器配置。

### `supervisor:default_flags/0`

```cer
default_flags(): SupFlags
```

返回 OTP 默认监督器配置（`OneForOne`，5 秒内最多重启 3 次）。

### `supervisor:window_ms/1`

```cer
window_ms(sup: SupFlags): u64
```

将监督器熔断窗口转换为毫秒数。

### `supervisor:child_spec/2`

```cer
child_spec(id: String, restart: Restart): ChildSpec
```

构造自定义子进程规格（默认 5 秒窗口内最多重启 3 次，优雅停机超时 5000ms）。

### `supervisor:with_shutdown/2`

```cer
with_shutdown(spec: ChildSpec, shutdown_ms: u64): ChildSpec
```

设置子进程优雅停机超时毫秒数（`0` 表示立即强杀）。

### `supervisor:with_intensity/3`

```cer
with_intensity(spec: ChildSpec, max_restarts: u64, window_ms: u64): ChildSpec
```

设置子进程单点重启熔断阈值（`window_ms` 毫秒内最多重启 `max_restarts` 次）。

### `supervisor:worker_pool/6`

```cer
worker_pool(prefix: String, count: u64, restart: Restart, max_restarts: u64, window_ms: u64, shutdown_ms: u64): Vec<ChildSpec>
```

批量构造 `count` 个同规格 Worker 子进程列表（供 `supervisor:start` 使用）。

### `supervisor:brutal_kill/0`

```cer
brutal_kill(): u64
```

立即强杀（brutal kill）对应的 `shutdown_ms` 常量。

### `supervisor:permanent_child/1`

```cer
permanent_child(id: String): ChildSpec
```

构造常驻子进程规格（任何退出均重启）。

### `supervisor:transient_child/1`

```cer
transient_child(id: String): ChildSpec
```

构造异常重启子进程规格（仅异常崩溃时重启，正常退出不重启）。

### `supervisor:temporary_child/1`

```cer
temporary_child(id: String): ChildSpec
```

构造临时子进程规格（退出后不重启）。

### `supervisor:which_children/1`

```cer
which_children(parent: u64): Result<Vec<{u64, u64, String}>, String>
```

返回子项 ID、当前 Actor ID 和阶段。重启等待期间当前 Actor ID 为零。

### `supervisor:count_children/1`

```cer
count_children(parent: u64): Result<{u64, u64}, String>
```

返回同一时刻已登记的子项总数和处于 ready 阶段的数量。
