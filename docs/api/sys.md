# 模块 `sys`

查询与控制当前运行域中的 Actor 状态（类似 Erlang `sys`）。

## 导出函数

### `sys:schedulers/0`

```cer
schedulers(): u64
```

返回当前 VM 运行域配置的活跃调度器工作线程数（至少为 `1`）。

### `sys:self_id/0`

```cer
self_id(): Result<u64, String>
```

获取当前 Actor 的数字标识。

### `sys:get_status/1`

```cer
get_status(id: u64): Result<String, String>
```

返回 busy、starting、waiting、runnable、idle、stopping 或 closed。
Actor 已退出或运行域目录暂时繁忙时返回 Err。

### `sys:suspend/1`

```cer
suspend(id: u64): Result<bool, String>
```

挂起指定 Actor（仅挂起其后续调度，不影响系统消息与状态观测；禁止自挂起）。

### `sys:resume/1`

```cer
resume(id: u64): Result<bool, String>
```

恢复已挂起的 Actor，使其继续处理邮箱中的待处理消息。

### `sys:is_suspended/1`

```cer
is_suspended(id: u64): Result<bool, String>
```

查询指定 Actor 当前是否处于挂起状态。

### `sys:trace/2`

```cer
trace(id: u64, enabled: bool): Result<bool, String>
```

开关指定 Actor 的运行时追踪标记。

### `sys:get_state/1`

```cer
get_state(id: u64): Result<String, String>
```

非阻塞获取指定 Actor 的只读状态摘要（含状态、邮箱深度、挂起/追踪标志与调度计数）。
