# 模块 `timer`

仿 Erlang `timer` 的异步定时消息投递（Per-Worker `biz_wheel` 96B 节点）、时间单位换算与截止时间工具模块。

## 导出函数

### `timer:send_after/3`

```cer
send_after<M>(ms: u64, target: Pid, msg: M): TimerRef
```

在 `ms` 毫秒后向目标进程 `target: Pid` 异步投递消息 `msg`（挂载于当前 Worker 的 96B `biz_wheel` 分片），
返回可跨任意核 $O(1)$ 取消与查询的 `TimerRef`。

### `timer:cancel/1`

```cer
cancel(tref: TimerRef): bool
```

通过 `TimerRef` 位域 $O(1)$ 定位所属分片摘除未触发的业务定时器；
精确返回是否赶在到期投递前取消成功。

### `timer:read_timer/1`

```cer
read_timer(tref: TimerRef): Option<u64>
```

通过 `TimerRef` 位域 $O(1)$ 无副作用读取尚未触发业务定时器的剩余毫秒数（对应 Erlang `erlang:read_timer/1`）；
若已到期投递或已被取消则返回 `None`。

### `timer:tref_to_u64/1`

```cer
tref_to_u64(tref: TimerRef): u64
```

提取 `TimerRef` 的底层 64-bit 原始编码 `[worker:10 | odd_gen:30 | slot:24]`（便于存入 ETS `u64` 槽位）。

### `timer:u64_to_tref/1`

```cer
u64_to_tref(raw: u64): TimerRef
```

从 64-bit 原始编码零开销还原 `TimerRef` 值对象。

### `timer:sleep/1`

```cer
sleep(ms: u64): void
```

挂起当前任务/Actor 至少 `ms` 毫秒（不阻塞调度器线程），对应 Erlang `timer:sleep/1`。

### `timer:seconds/1`

```cer
seconds(n: u64): u64
```

将秒换算为毫秒，对应 Erlang `timer:seconds/1`。

### `timer:minutes/1`

```cer
minutes(n: u64): u64
```

将分钟换算为毫秒，对应 Erlang `timer:minutes/1`。

### `timer:hours/1`

```cer
hours(n: u64): u64
```

将小时换算为毫秒，对应 Erlang `timer:hours/1`。

### `timer:hms/3`

```cer
hms(h: u64, m: u64, s: u64): u64
```

将 `{时, 分, 秒}` 换算为毫秒，对应 Erlang `timer:hms/3`。

### `timer:monotonic_ms/0`

```cer
monotonic_ms(): u64
```

读取单调递增毫秒时钟。

### `timer:monotonic_us/0`

```cer
monotonic_us(): u64
```

读取单调递增微秒时钟。

### `timer:unix_ms/0`

```cer
unix_ms(): i64
```

读取 Unix 纪元毫秒时间戳。

### `timer:elapsed_ms/1`

```cer
elapsed_ms(start_ms: u64): u64
```

计算自 `start_ms` 以来经过的毫秒数。

### `timer:elapsed_us/1`

```cer
elapsed_us(start_us: u64): u64
```

计算自 `start_us` 以来经过的微秒数。

### `timer:deadline_ms/1`

```cer
deadline_ms(timeout_ms: u64): u64
```

计算从当前时刻起 `timeout_ms` 毫秒后的单调截止时间戳。

### `timer:remaining_ms/1`

```cer
remaining_ms(deadline: u64): u64
```

计算距离单调截止时间 `deadline` 的剩余毫秒数（已过期返回 0）。

### `timer:is_expired/1`

```cer
is_expired(deadline: u64): bool
```

判断单调截止时间 `deadline` 是否已过期。
