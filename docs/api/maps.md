# 模块 `maps`

持久化有序映射 `Map<K, V>` 标准库模块（纯 `.cer`，100% 走 Cranelift JIT，零中间 `Vec` 物化迭代）。

## 导出类型

### `struct Iterator<K, V>`

```cer
struct Iterator<K, V> { source: Map<K, V>, index: u64, total: u64 }
```

迭代器持有创建时的 O(1) CoW Map 快照与当前游标。

## 导出函数

### `maps:size/1`

```cer
size<K, V>(m: Map<K, V>): u64
```

返回 Map 键数量（等价于 `maps:len(m)` / `len(m)`）。

### `maps:get_or/3`

```cer
get_or<K, V>(m: Map<K, V>, key: K, default_val: V): V
```

查找键值，不存在时返回 `default_val`。

### `maps:fetch/2`

```cer
fetch<K, V>(m: Map<K, V>, key: K): Result<V, String>
```

查找必需键，缺键时返回 `Err`。可选读取请直接使用 `maps:get(m, key)`。

### `maps:keys/1`

```cer
keys<K, V>(m: Map<K, V>): Vec<K>
```

返回所有键列表（按插入顺序）。

### `maps:values/1`

```cer
values<K, V>(m: Map<K, V>): Vec<V>
```

返回所有值列表（按插入顺序）。

### `maps:to_list/1`

```cer
to_list<K, V>(m: Map<K, V>): Vec<{K, V}>
```

转换为 `{K, V}` 列表（按插入顺序）。

### `maps:from_list/1`

```cer
from_list<K, V>(pairs: Vec<{K, V}>): Map<K, V>
```

从 `{K, V}` 列表构造 Map。

### `maps:merge/2`

```cer
merge<K, V>(m: Map<K, V>, other: Map<K, V>): Map<K, V>
```

将 `other` 原地合并进 `m`（同名键由 `other` 覆盖，零中间 `Vec` 物化）并返回 `m`。

### `maps:with/2`

```cer
with<K, V>(m: Map<K, V>, ks: Vec<K>): Map<K, V>
```

构造仅保留 `ks` 中出现键的新 Map。

### `maps:without/2`

```cer
without<K, V>(m: Map<K, V>, ks: Vec<K>): Map<K, V>
```

从 `m` 中原地排除 `ks` 中出现的键并返回 `m`。

### `maps:update/3`

```cer
update<K, V>(m: Map<K, V>, key: K, value: V): Result<Map<K, V>, String>
```

只更新已有键，缺键时返回 `Err`。

### `maps:update_with/3`

```cer
update_with<K, V>(m: Map<K, V>, key: K, f: Fn<V, V>): Result<Map<K, V>, String>
```

对已有值原地应用回调，缺键时返回 `Err`。

### `maps:update_with/4`

```cer
update_with<K, V>(m: Map<K, V>, key: K, f: Fn<V, V>, initial: V): Map<K, V>
```

缺键时直接插入 `initial`，命中时调用 `f(old)` 原地更新并返回 `m`。

### `maps:merge_with/3`

```cer
merge_with<K, V>(left: Map<K, V>, right: Map<K, V>, f: Fn<K, V, V, V>): Map<K, V>
```

原地合并两张表到 `left`，仅在键冲突时调用 `f(key, left_val, right_val)`（零中间 `Vec` 物化）。

### `maps:map/2`

```cer
map<K, V, U>(m: Map<K, V>, f: Fn<K, V, U>): Map<K, U>
```

用 `f(key, value)` 转换值并构造新 Map，保留所有键（零中间 `Vec` 物化）。

### `maps:filter/2`

```cer
filter<K, V>(m: Map<K, V>, f: Fn<K, V, bool>): Map<K, V>
```

保留 `f(key, value)` 为真的条目并构造新 Map（零中间 `Vec` 物化）。

### `maps:fold/3`

```cer
fold<K, V, A>(m: Map<K, V>, initial: A, f: Fn<A, K, V, A>): A
```

按插入顺序折叠，回调签名为 `f(acc, key, value) -> next_acc`（零中间 `Vec` 物化）。

### `maps:iterator/1`

```cer
iterator<K, V>(m: Map<K, V>): Iterator<K, V>
```

创建一个可逐项消费的惰性快照迭代器（O(1) 初始化，零 `Vec` 预物化）。

### `maps:next/1`

```cer
next<K, V>(it: Iterator<K, V>): Option<{K, V, Iterator<K, V>}>
```

取下一项和后续迭代器，耗尽后返回 None。
