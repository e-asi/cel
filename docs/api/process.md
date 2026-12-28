# 模块 `process`

C1M Erlang-on-Cel 轻量进程原语与生命周期控制模块。

每个进程拥有独立的 320B 缓存行隔离 `ProcessSlot`（PCB）、单一无锁 MPSC 邮箱与
`ProcessCold` 局部双槽有序锁关联表，支持 `spawn` / `spawn_link` / `spawn_monitor`、
`target ! msg`、`receive ... after ('infinity' | 0 | ms)`、`trap_exit` 与 `'kill'` -> `'killed'` 一步降级。

## 导出函数

### `process:reason_to_atom/1`

```cer
reason_to_atom(reason: ExitReason): atom
```

将 `ExitReason` 归一化为标准 `atom` 表示。

### `process:self/0`

```cer
self(): Pid
```

返回当前执行进程的 64-bit `Pid`。

### `process:as_any/1`

```cer
as_any(pid: Pid): Pid
```

将静态类型或通用 `Pid` 零开销擦除为通用 `Pid`。

### `process:spawn/1`

```cer
spawn(entry: Fn<void>): Pid
```

创建独立无关联轻量进程，立即返回新进程 `Pid`。

### `process:spawn_link/1`

```cer
spawn_link(entry: Fn<void>): Pid
```

创建与当前进程原子建立双向 `link` 的轻量进程（保证在子进程被调度前完成建边）。

### `process:spawn_monitor/1`

```cer
spawn_monitor(entry: Fn<void>): {Pid, MonitorRef}
```

创建由当前进程单向 `monitor` 监视的轻量进程（保证在子进程被调度前完成建边）。

### `process:send/2`

```cer
send<M>(target: Pid, msg: M): void
```

向目标 `Pid` 异步非阻塞发送消息（目标不存在或已退出时静默丢弃；自动按队列深度施加发送背压）。

### `process:link/1`

```cer
link(target: Pid): bool
```

与目标进程建立双向异常传播关联（目标已退出时按 Erlang 语义投递 `'noproc'` 信号）。

### `process:unlink/1`

```cer
unlink(target: Pid): void
```

解除与目标进程的双向异常传播关联。

### `process:trap_exit/1`

```cer
trap_exit(enable: bool): bool
```

开启或关闭当前进程的外部退出信号捕获（返回修改前的旧状态）。
开启后，非 `'kill'` 的外部退出信号将转化为邮箱消息而非直接连带终止当前进程。

### `process:exit/2`

```cer
exit<R: IntoExitReason>(target: Pid, reason: R): bool
```

向目标进程发送退出信号。若 `reason` 为 `'kill'` / `ExitReason::Kill`，目标不可捕获立即终止，
且向下游关联进程广播时原因自动一步降级为 `'killed'`。

### `process:exit_self/1`

```cer
exit_self<R: IntoExitReason>(reason: R): void
```

立即以指定原因主动终止当前进程（自杀不受自身 `trap_exit` 拦截）。

### `process:monitor/1`

```cer
monitor(target: Pid): MonitorRef
```

单向监视目标进程；若目标已死或不存在，立即向当前进程邮箱投递 `Down(..., 'noproc')`。

### `process:demonitor/1`

```cer
demonitor(mref: MonitorRef): bool
```

取消单向存活监视（不主动清理邮箱中可能已到达的残留 `Down` 消息）。

### `process:demonitor/2`

```cer
demonitor(mref: MonitorRef, flush: bool): bool
```

取消单向存活监视；当 `flush == true` 时同步排空邮箱中同 `mref` 的残留 `Down` 消息。

### `process:register/2`

```cer
register(name: atom, pid: Pid): bool
```

在全局 O(1) `AtomPidTable` 中为存活进程注册唯一原子名。

### `process:unregister/1`

```cer
unregister(name: atom): bool
```

注销全局原子注册名。

### `process:whereis/1`

```cer
whereis(name: atom): Option<Pid>
```

按原子名 O(1) 无锁查询当前存活进程 `Pid`。

### `process:is_alive/1`

```cer
is_alive(pid: Pid): bool
```

判断本地 `Pid` 当前是否存活。

### `process:hibernate/0`

```cer
hibernate(): void
```

触发当前进程深度休眠压缩（释放溢出帧与临时缓冲容量，压降至 `<= 320 B` 常驻态）。

### `process:info/1`

```cer
info(pid: Pid): Option<ProcessInfo>
```

无锁读取目标进程的实时自省快照（存活位、近似邮箱深度、累计 Reductions、`trap_exit` 与驻留字节）。

### `process:make_ref/0`

```cer
make_ref(): Ref
```

分配唯一请求关联 `Ref`，并在当前进程双槽 `recv_marks` 书签环登记当前邮箱尾位置，
使后续带 `^ref` 的选择性 `receive` 可 $O(1)$ 跳过旧积压消息。

### `process:pid_to_u64/1`

```cer
pid_to_u64(pid: Pid): u64
```

提取 `Pid` 的底层 64-bit 原始编码 `[node:12 | gen:28 | slot:24]`。

### `process:u64_to_pid/1`

```cer
u64_to_pid(raw: u64): Pid
```

从 64-bit 原始编码还原 `Pid` 值对象。
