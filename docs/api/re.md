# 模块 `re`

仿 Erlang `re` 的线性时间正则表达式模块（Thompson NFA，免疫 ReDoS）。

## 导出类型

### `struct Pattern`

```cer
struct Pattern { source: String, cache_id: u64 }
```

捕获模式可跨调用复用。语法采用 Rust regex 的 Unicode 正则子集，支持命名组。
反向引用与前后查找会返回编译错误。

## 导出函数

### `re:run/2`

```cer
run(subject: String, pattern: String): Result<Option<{u64, u64}>, String>
```

查找首次匹配的 `{字节偏移, 字节长度}`，未匹配返回 `Ok(None)`，对应 Erlang `re:run/2`。

### `re:is_match/2`

```cer
is_match(subject: String, pattern: String): Result<bool, String>
```

判断字符串是否匹配正则。

### `re:find_all/2`

```cer
find_all(subject: String, pattern: String): Result<Vec<String>, String>
```

返回所有不重叠匹配的子串。

### `re:replace/3`

```cer
replace(subject: String, pattern: String, replacement: String): Result<String, String>
```

替换首次匹配的子串，对应 Erlang `re:replace/3`。

### `re:replace_all/3`

```cer
replace_all(subject: String, pattern: String, replacement: String): Result<String, String>
```

全局替换所有匹配子串，对应 Erlang `re:replace/4`（`global`）。

### `re:split/2`

```cer
split(subject: String, pattern: String): Result<Vec<String>, String>
```

按正则切分字符串，对应 Erlang `re:split/2`。

### `re:compile/1`

```cer
compile(pattern: String): Result<Pattern, String>
```

验证并缓存捕获模式（携带 O(1) 预编译槽 `cache_id`）。模式最长 4096 字节。

### `re:run/3`

```cer
run(subject: String, pattern: Pattern, offset: u64): Result<Option<Vec<Option<{u64, u64}>>>, String>
```

从 UTF-8 字节边界 offset 查找。第零组是整段匹配，未参与匹配的组为 None。
