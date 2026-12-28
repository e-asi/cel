# 模块 `debug`

运行时调试、执行堆栈与 Actor 观测模块。

## 导出函数

### `debug:stacktrace/0`

```cer
stacktrace(): String
```

返回当前调用点（含异步 await 链、同步调用链与源码行号）的执行堆栈文本。

### `debug:print_stacktrace/0`

```cer
print_stacktrace(): void
```

向标准输出打印当前执行堆栈并换行。

### `debug:trace_actor/2`

```cer
trace_actor(id: u64, enabled: bool): Result<bool, String>
```

开关指定 Actor 的运行时追踪标记（等价于 `sys:trace/2`）。

### `debug:actor_state/1`

```cer
actor_state(id: u64): Result<String, String>
```

非阻塞读取指定 Actor 的只读状态摘要（等价于 `sys:get_state/1`）。
