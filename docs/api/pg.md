# 模块 `pg`

可见节点共享的进程组。成员身份为 {节点名, 节点实例号, Actor ID}，本地加入和退出接受 Actor ID。
跨节点在读取或轮询时异步同步。节点断连后移除其成员，重连时重新获取快照。

## 导出函数

### `pg:start/1`

```cer
start(scope: atom): Result<bool, String>
```

启动命名作用域，可重复调用。默认作用域 'pg' 按需建立。

### `pg:self_pid/0`

```cer
self_pid(): Result<{String, u64, u64}, String>
```

返回当前 Actor 在进程组中的身份，包括节点实例号。

### `pg:join/2`

```cer
join<T: Members>(group: String, pid: T): Result<bool, String>
```

在默认作用域加入一次。

### `pg:join/3`

```cer
join<T: Members>(scope: atom, group: String, pid: T): Result<bool, String>
```

将存活的本地 Actor 加入组。重复加入会产生多个成员记录。

### `pg:leave/2`

```cer
leave<T: Members>(group: String, pid: T): Result<bool, String>
```

从默认组退出一次。

### `pg:leave/3`

```cer
leave<T: Members>(scope: atom, group: String, pid: T): Result<bool, String>
```

仅撤销一次加入，未加入时返回 Ok(false)。最后一个成员退出后组消失。

### `pg:get_members/1`

```cer
get_members(group: String): Result<Vec<{String, u64, u64}>, String>
```

查询默认作用域的成员。

### `pg:get_members/2`

```cer
get_members(scope: atom, group: String): Result<Vec<{String, u64, u64}>, String>
```

查询命名作用域成员，结果保留重复项，缺组返回空向量。

### `pg:which_groups/0`

```cer
which_groups(): Result<Vec<String>, String>
```

列出默认作用域的现有组。

### `pg:which_groups/1`

```cer
which_groups(scope: atom): Result<Vec<String>, String>
```

列出非空组名。

### `pg:member_count/2`

```cer
member_count(scope: atom, group: String): Result<u64, String>
```

成员次数包含重复加入。

### `pg:has_member/3`

```cer
has_member(scope: atom, group: String, pid: u64): Result<bool, String>
```

检查指定本地 Actor 是否至少加入一次。

### `pg:monitor/2`

```cer
monitor(scope: atom, group: String): Result<{u64, Vec<{String, u64, u64}>}, String>
```

在获取成员快照的同时订阅后续变更，返回监视句柄和快照。

### `pg:monitor_scope/1`

```cer
monitor_scope(scope: atom): Result<{u64, Vec<{String, Vec<{String, u64, u64}>}>}, String>
```

获取整作用域的组快照，后续通知通过 poll/1 按顺序读取。

### `pg:poll/1`

```cer
poll(reference: u64): Result<Option<{String, String, {String, u64, u64}, u64}>, String>
```

取一条通知 {join 或 leave, 组名, 成员身份, 次数}。无变更返回 None。
监视者落后超过日志容量时返回 Err，此时应重新订阅并取新快照。

### `pg:demonitor/1`

```cer
demonitor(reference: u64): Result<bool, String>
```

取消当前 Actor 的订阅，监视者退出时自动取消。

### `pg:get_local_members/1`

```cer
get_local_members(group: String): Result<Vec<u64>, String>
```

查询默认作用域中本节点的组成员。

### `pg:get_local_members/2`

```cer
get_local_members(scope: atom, group: String): Result<Vec<u64>, String>
```

查询指定作用域中本节点的组成员。

### `pg:which_local_groups/0`

```cer
which_local_groups(): Result<Vec<String>, String>
```

列出默认作用域中有本地成员的组。

### `pg:which_local_groups/1`

```cer
which_local_groups(scope: atom): Result<Vec<String>, String>
```

列出指定作用域中有本地成员的组。

### `pg:monitor/1`

```cer
monitor(group: String): Result<{u64, Vec<{String, u64, u64}>}, String>
```

订阅默认作用域的一个组，同时取得成员快照。

### `pg:monitor_scope/0`

```cer
monitor_scope(): Result<{u64, Vec<{String, Vec<{String, u64, u64}>}>}, String>
```

订阅默认作用域，返回组快照和后续通知的句柄。

### `pg:get_local_pids/1`

```cer
get_local_pids(group: String): Result<Vec<Pid>, String>
```

查询默认作用域中本节点的组成员并还原为 `Vec<Pid>`。

### `pg:get_local_pids/2`

```cer
get_local_pids(scope: atom, group: String): Result<Vec<Pid>, String>
```

查询指定作用域中本节点的组成员并还原为 `Vec<Pid>`。
