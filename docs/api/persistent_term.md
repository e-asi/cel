# 模块 `persistent_term`

当前运行域共享的只读多、更新少的键值。原始键和值为 Binary，多个 Actor 可见同一次更新。

## 导出函数

### `persistent_term:get/0`

```cer
get(): Result<Vec<{Binary, Binary}>, String>
```

列出当前运行域内全部 `{键, 值}` 常量项，对应 Erlang `persistent_term:get/0`。

### `persistent_term:get/1`

```cer
get(key: Binary): Result<Option<Binary>, String>
```

查找当前值，缺键时返回 None。运行域退出时释放全部常量。

### `persistent_term:get/2`

```cer
get(key: Binary, fallback: Binary): Result<Binary, String>
```

缺键时返回调用方给出的缺省值。

### `persistent_term:put/2`

```cer
put(key: Binary, value: Binary): Result<bool, String>
```

整体替换键值，预算不足时保留原值，可通过 term:term_to_binary 写入结构化值。

### `persistent_term:erase/1`

```cer
erase(key: Binary): Result<bool, String>
```

原子地移除键，原先存在时返回 true。

### `persistent_term:info/0`

```cer
info(): Result<{u64, u64}, String>
```

返回 `{条目总数, 已占用字节数}`，对应 Erlang `persistent_term:info/0`。
