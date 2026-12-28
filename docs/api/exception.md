# 模块 `exception`

进程内非局部控制流、显式三元组异常抛出与堆栈获取模块。

配合 Erlang 四段式 `try Exprs [of ...] [catch Class:Reason[:Stack] -> ...] [after ...] end` 与 `defer` 使用：
- 异常类别固定为三元闭集 `'error'`（运行时故障）、`'exit'`（本地进程退出，如 `process:exit_self/1`）与 `'throw'`（业务非局部返回）。
- `throw/1` 与 `raise/2` 既可通过 `exception:throw('tag')` / `exception:raise('error', 'badarg')` 限定调用，也可直接写未限定内建形式 `throw('tag')` / `raise('error', 'badarg')`。
- 所有由本模块抛出的异常均会按严格 LIFO 顺序触发沿途已注册的 `defer` 与 `try ... after` 清理块。

## 导出函数

### `exception:throw/1`

```cer
throw(reason: atom): void
```

抛出 `'throw':reason` 非局部返回异常；未捕获到达进程或程序顶层时自动归一为 `'error':'nocatch'`。

### `exception:raise/2`

```cer
raise(class: atom, reason: atom): void
```

显式按类别（`'error' | 'exit' | 'throw'`）与原子原因抛出或重抛异常；字面量非法类别在编译期报 `InvalidExceptionClass`，动态非法原子在运行期触发 `'error':'badarg'`。

### `exception:stacktrace/0`

```cer
stacktrace(): String
```

返回当前调用链（含异步 `await` 链、同步调用栈与源码位置）的格式化堆栈文本。
