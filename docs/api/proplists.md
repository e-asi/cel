# 模块 `proplists`

仿 Erlang `proplists` 的属性列表（`Vec<{K, V}>`）查询与维护模块。

## 导出函数

### `proplists:get_value/3`

```cer
get_value<K, V>(list: Vec<{K, V}>, key: K, default_val: V): V
```

返回首个匹配键的值，不存在返回 `default_val`，对应 Erlang `proplists:get_value/3`。

### `proplists:lookup/2`

```cer
lookup<K, V>(list: Vec<{K, V}>, key: K): Option<{K, V}>
```

返回首个匹配键的 `{K, V}` 条目，对应 Erlang `proplists:lookup/2`。

### `proplists:lookup_all/2`

```cer
lookup_all<K, V>(list: Vec<{K, V}>, key: K): Vec<{K, V}>
```

返回所有匹配键的 `{K, V}` 条目，对应 Erlang `proplists:lookup_all/2`。

### `proplists:get_all_values/2`

```cer
get_all_values<K, V>(list: Vec<{K, V}>, key: K): Vec<V>
```

返回所有匹配键的值列表，对应 Erlang `proplists:get_all_values/2`。

### `proplists:get_keys_hash/1`

```cer
get_keys_hash<K, V>(list: Vec<{K, V}>): Vec<K>
```

O(N) 哈希键去重特化入口（由单态化器对所有合法 Map 键类型自动路由至此）。

### `proplists:get_keys/1`

```cer
get_keys<K, V>(list: Vec<{K, V}>): Vec<K>
```

返回去重后的所有键列表，对应 Erlang `proplists:get_keys/1`。

### `proplists:is_defined/2`

```cer
is_defined<K, V>(list: Vec<{K, V}>, key: K): bool
```

判断属性列表中是否定义了指定键，对应 Erlang `proplists:is_defined/2`。

### `proplists:delete/2`

```cer
delete<K, V>(list: Vec<{K, V}>, key: K): Vec<{K, V}>
```

删除属性列表中所有匹配 `key` 的条目，对应 Erlang `proplists:delete/2`。

### `proplists:get_value/2`

```cer
get_value<K, V>(xs: Vec<{K, V}>, key: K): Option<V>
```

返回第一个匹配键的值，缺键返回 None。

### `proplists:to_map/1`

```cer
to_map<K, V>(xs: Vec<{K, V}>): Map<K, V>
```

转换为 Map，重复键沿用属性表中第一次出现的值。
