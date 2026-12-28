# 模块 `atomic`

跨 Actor 共享的顺序一致（SeqCst）原子量与连续原子数组，支持 bool、i64、u64。

多个 Actor 需要竞争同一个计数器、开关或大批量固定宽度计数器槽位时，可创建单值原子量（`new_bool`、`new_i64`、`new_u64`）
或单句柄连续原子数组（`new_u64_array`、`new_i64_array`，对齐 Erlang `atomics:new/2`），把返回的 `u64` 句柄放进消息。
接收方操作同一份存储，无需为每个槽位分别分配句柄，也不会受单域句柄数上限约束。

| 调用 | 参数 | 成功结果 |
| --- | --- | --- |
| `new_bool`、`new_i64`、`new_u64` | 初值 | 新单值句柄 |
| `new_i64_array`、`new_u64_array` | 槽位数量 `size`（初值全 `0`） | 新原子数组句柄 |
| `array_len` | 数组句柄 | 数组槽位总数 |
| `load_bool`、`load_i64`、`load_u64` | 句柄 | 读到的值 |
| `array_load_i64`、`array_load_u64` | 数组句柄、零基下标 | 读到的槽位值 |
| `store_bool`、`store_i64`、`store_u64` | 句柄、新值 | `true` |
| `array_store_i64`、`array_store_u64` | 数组句柄、零基下标、新值 | `true` |
| `exchange_bool`、`exchange_i64`、`exchange_u64` | 句柄、新值 | 替换前的值 |
| `array_exchange_i64`、`array_exchange_u64` | 数组句柄、零基下标、新值 | 替换前的槽位值 |
| `compare_exchange_*` / `array_compare_exchange_*` | 句柄、（零基下标、）期望值、新值 | 相等并完成写入时为 `true`，失配时为 `false` |
| `fetch_add_*` / `array_fetch_add_*` | 句柄、（零基下标、）加数 | 加法之前的值 |
| `fetch_sub_*` / `array_fetch_sub_*` | 句柄、（零基下标、）减数 | 减法之前的值 |
| `close` | 句柄 | 创建者关闭资源 |

## 导出函数

### `atomic:new_bool/1`

```cer
new_bool(initial: bool): Result<u64, String>
```

创建初值为 initial 的 bool 原子量，返回本运行域的句柄。

### `atomic:load_bool/1`

```cer
load_bool(handle: u64): Result<bool, String>
```

返回当前 bool 值。

### `atomic:store_bool/2`

```cer
store_bool(handle: u64, value: bool): Result<bool, String>
```

写入 bool 值，成功返回 true。

### `atomic:exchange_bool/2`

```cer
exchange_bool(handle: u64, value: bool): Result<bool, String>
```

写入 bool 值并返回写入前的值。

### `atomic:compare_exchange_bool/3`

```cer
compare_exchange_bool(handle: u64, expected: bool, value: bool): Result<bool, String>
```

当前值等于 expected 时写入 value 并返回 true。条件不成立时返回 false。

### `atomic:new_i64/1`

```cer
new_i64(initial: i64): Result<u64, String>
```

创建初值为 initial 的 i64 原子量，返回本运行域的句柄。

### `atomic:load_i64/1`

```cer
load_i64(handle: u64): Result<i64, String>
```

返回当前 i64 值。

### `atomic:store_i64/2`

```cer
store_i64(handle: u64, value: i64): Result<bool, String>
```

写入 i64 值，成功返回 true。

### `atomic:exchange_i64/2`

```cer
exchange_i64(handle: u64, value: i64): Result<i64, String>
```

写入 i64 值并返回写入前的值。

### `atomic:compare_exchange_i64/3`

```cer
compare_exchange_i64(handle: u64, expected: i64, value: i64): Result<bool, String>
```

当前值等于 expected 时写入 value 并返回 true。条件不成立时返回 false。

### `atomic:fetch_add_i64/2`

```cer
fetch_add_i64(handle: u64, delta: i64): Result<i64, String>
```

加上 delta 并返回旧值。超出 i64 范围返回 Err，此次调用不写入。

### `atomic:fetch_sub_i64/2`

```cer
fetch_sub_i64(handle: u64, delta: i64): Result<i64, String>
```

减去 delta 并返回旧值。超出 i64 范围返回 Err，此次调用不写入。

### `atomic:new_u64/1`

```cer
new_u64(initial: u64): Result<u64, String>
```

创建初值为 initial 的 u64 原子量，返回本运行域的句柄。

### `atomic:load_u64/1`

```cer
load_u64(handle: u64): Result<u64, String>
```

返回当前 u64 值。

### `atomic:store_u64/2`

```cer
store_u64(handle: u64, value: u64): Result<bool, String>
```

写入 u64 值，成功返回 true。

### `atomic:exchange_u64/2`

```cer
exchange_u64(handle: u64, value: u64): Result<u64, String>
```

写入 u64 值并返回写入前的值。

### `atomic:compare_exchange_u64/3`

```cer
compare_exchange_u64(handle: u64, expected: u64, value: u64): Result<bool, String>
```

当前值等于 expected 时写入 value 并返回 true。条件不成立时返回 false。

### `atomic:fetch_add_u64/2`

```cer
fetch_add_u64(handle: u64, delta: u64): Result<u64, String>
```

加上 delta 并返回旧值。超出 u64 范围返回 Err，此次调用不写入。

### `atomic:fetch_sub_u64/2`

```cer
fetch_sub_u64(handle: u64, delta: u64): Result<u64, String>
```

减去 delta 并返回旧值。超出 u64 范围返回 Err，此次调用不写入。

### `atomic:new_u64_array/1`

```cer
new_u64_array(size: u64): Result<u64, String>
```

创建长度为 size、初值全 0 的连续 u64 原子数组，返回单句柄（对应 Erlang `atomics:new/2` 无符号模式）。

### `atomic:new_i64_array/1`

```cer
new_i64_array(size: u64): Result<u64, String>
```

创建长度为 size、初值全 0 的连续 i64 原子数组，返回单句柄（对应 Erlang `atomics:new/2` 有符号模式）。

### `atomic:array_len/1`

```cer
array_len(handle: u64): Result<u64, String>
```

返回原子数组长度。

### `atomic:array_load_u64/2`

```cer
array_load_u64(handle: u64, index: u64): Result<u64, String>
```

读取 u64 原子数组零基下标 index 处的值。

### `atomic:array_store_u64/3`

```cer
array_store_u64(handle: u64, index: u64, value: u64): Result<bool, String>
```

向 u64 原子数组零基下标 index 写入 value。

### `atomic:array_exchange_u64/3`

```cer
array_exchange_u64(handle: u64, index: u64, value: u64): Result<u64, String>
```

原子替换 u64 原子数组零基下标 index 处的值并返回旧值。

### `atomic:array_compare_exchange_u64/4`

```cer
array_compare_exchange_u64(handle: u64, index: u64, expected: u64, value: u64): Result<bool, String>
```

比较并交换 u64 原子数组零基下标 index 处的值。

### `atomic:array_fetch_add_u64/3`

```cer
array_fetch_add_u64(handle: u64, index: u64, delta: u64): Result<u64, String>
```

对 u64 原子数组零基下标 index 加上 delta 并返回旧值（溢出返回 Err）。

### `atomic:array_fetch_sub_u64/3`

```cer
array_fetch_sub_u64(handle: u64, index: u64, delta: u64): Result<u64, String>
```

对 u64 原子数组零基下标 index 减去 delta 并返回旧值（下溢返回 Err）。

### `atomic:array_load_i64/2`

```cer
array_load_i64(handle: u64, index: u64): Result<i64, String>
```

读取 i64 原子数组零基下标 index 处的值。

### `atomic:array_store_i64/3`

```cer
array_store_i64(handle: u64, index: u64, value: i64): Result<bool, String>
```

向 i64 原子数组零基下标 index 写入 value。

### `atomic:array_exchange_i64/3`

```cer
array_exchange_i64(handle: u64, index: u64, value: i64): Result<i64, String>
```

原子替换 i64 原子数组零基下标 index 处的值并返回旧值。

### `atomic:array_compare_exchange_i64/4`

```cer
array_compare_exchange_i64(handle: u64, index: u64, expected: i64, value: i64): Result<bool, String>
```

比较并交换 i64 原子数组零基下标 index 处的值。

### `atomic:array_fetch_add_i64/3`

```cer
array_fetch_add_i64(handle: u64, index: u64, delta: i64): Result<i64, String>
```

对 i64 原子数组零基下标 index 加上 delta 并返回旧值（溢出返回 Err）。

### `atomic:array_fetch_sub_i64/3`

```cer
array_fetch_sub_i64(handle: u64, index: u64, delta: i64): Result<i64, String>
```

对 i64 原子数组零基下标 index 减去 delta 并返回旧值（溢出返回 Err）。

### `atomic:close/1`

```cer
close(handle: u64): Result<bool, String>
```

创建者关闭原子量或原子数组，所有别名同时失效。
