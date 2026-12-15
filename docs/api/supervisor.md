# 模块 `supervisor`

OTP 声明式监督树（`Supervisor`）策略与子进程规格模块。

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

子进程声明规格（`ChildSpec`）。`shutdown_ms` 默认 `5000` 毫秒，`0` 表示立即强杀（brutal kill）。

## 声明式监督入口（编译器展开）

以下入口由编译器根据静态 `Actor` 类型展开为受监督原语，可直接替代手写 `supervision` + `supervise` + 逆序 `unsupervise` 循环：

### `supervisor:configure/2`

```cer
supervisor:configure(SelfActor, flags: SupFlags)
```

按 `SupFlags` 配置当前监督器的重启策略与熔断窗口。

### `supervisor:start_child/2`

```cer
supervisor:start_child(ChildActor, spec: ChildSpec): ChildRef<ChildActor>
```

按 `ChildSpec`（含 `restart`、`max_restarts`、`window_ms`、`shutdown_ms`）启动单个子 Actor。适合一个监督器下挂多种不同类型子 Actor 的异构监督树。

### `supervisor:start/4`

```cer
supervisor:start(SelfActor, flags: SupFlags, ChildActor, specs): Vec<ChildRef<ChildActor>>
```

先按 `flags` 配置监督组，再按 `specs`（可直接传 `[spec1, spec2, ...]` 或 `Vec<ChildSpec>`）的声明顺序依次启动全部子 Actor。任一子项崩溃时按 `flags.strategy` 重启；超过 `max_restarts / max_seconds` 熔断阈值时，监督器自身异常退出并向上层抛错。

### `supervisor:stop/1`

```cer
supervisor:stop(SelfActor): u64
```

将监督器置为 draining（不再触发重启），并按**创建逆序**优雅停止并解除托管所有子 Actor（先封邮箱拦新消息，等待当前在途消息完成，超过各自 `shutdown_ms` 则强杀；`shutdown_ms == 0` 立即强杀）。返回停止的子项数量。

### `supervisor:info/1`

```cer
supervisor:info(SelfActor): SupervisionInfo
```

返回当前监督器的运行时快照 `SupervisionInfo`，包含 11 个字段：
- `configured: bool`：是否已配置监督组
- `strategy: String`：`"one_for_one"` / `"one_for_all"` / `"rest_for_one"`
- `max_restarts: u64`、`window_ms: u64`、`recent_restarts: u64`：熔断上限、窗口与窗口内已重启次数
- `children: u64`、`running: u64`、`starting: u64`、`backoff: u64`：子项总数及各阶段数量
- `failures: u64`、`next_retry_ms: u64`：累计失败次数与下一次退避重试剩余毫秒数

## 重要运行时约定

1. **监督组配置终身不可变，且必须先于添加子项**：必须在添加第一个子 Actor 之前调用 `supervisor:configure` / `supervision`（使用 `supervisor:start` 会自动保证顺序）。配置后不可修改策略或熔断参数——重复传入完全相同的参数是幂等的，传入不同参数会报错。
2. **`RestForOne` 的“后继子项”按实际创建顺序判定**：运行时按子项注册时的单调递增序号决定先后，而非代码中的文本顺序。使用 `supervisor:start` 按列表顺序启动时两者一致；动态增删子项后，崩溃影响的“后继”仍以实际创建顺序为准。
3. **优雅停机与父退出清理**：无论是主动调用 `supervisor:stop` / `terminate_child` / `unsupervise`，还是父监督器自身退出，运行时都会按创建逆序先封口拦新消息、等在途消息收尾、超时再强杀（受 `ChildSpec.shutdown_ms` 控制）。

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

构造自定义子进程规格（默认 5 秒窗口内最多重启 3 次，优雅停机超时 `5000` 毫秒）。

### `supervisor:with_shutdown/2`

```cer
with_shutdown(spec: ChildSpec, shutdown_ms: u64): ChildSpec
```

设置子进程优雅停机超时毫秒数（`0` 表示立即强杀）。

### `supervisor:brutal_kill/0`

```cer
brutal_kill(): u64
```

返回立即强杀（brutal kill）对应的 `shutdown_ms` 常量 `0`。

### `supervisor:with_intensity/3`

```cer
with_intensity(spec: ChildSpec, max_restarts: u64, window_ms: u64): ChildSpec
```

设置单个子进程的重启熔断阈值（`window_ms` 毫秒内最多重启 `max_restarts` 次）。

### `supervisor:worker_pool/6`

```cer
worker_pool(prefix: String, count: u64, restart: Restart, max_restarts: u64, window_ms: u64, shutdown_ms: u64): Vec<ChildSpec>
```

批量构造 `count` 个同规格 Worker 子进程列表（ID 为 `prefix + 0..count-1`），可直接传入 `supervisor:start`。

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
