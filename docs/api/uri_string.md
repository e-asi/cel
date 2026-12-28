# 模块 `uri_string`

仿 Erlang `uri_string` 的 RFC 3986 URI 解析、重组与百分比编解码模块（直通 Rust `&[u8]` 切片与零拷贝 `CowText`）。

## 导出函数

### `uri_string:is_unreserved/1`

```cer
is_unreserved(b: u64): bool
```

检查字节是否为 URI 非保留字符，包括 ASCII 字母、数字、连字符、句点、下划线和波浪线。

### `uri_string:hex_byte/1`

```cer
hex_byte(v: u64): u64
```

将 0 到 15 的数值转换为对应的大写十六进制 ASCII 字节。

### `uri_string:from_hex_byte/1`

```cer
from_hex_byte(b: u64): Option<u64>
```

将大小写十六进制 ASCII 数字解码为 0 到 15 的数值，非法输入返回 None。

### `uri_string:percent_encode/1`

```cer
percent_encode(text: String): String
```

RFC 3986 百分比编码，保留 `A-Z a-z 0-9 - . _ ~`（直通 Rust 单趟缓冲）。

### `uri_string:percent_decode/1`

```cer
percent_decode(text: String): Result<String, String>
```

RFC 3986 百分比解码（同时支持 UTF-8 字节序列），非法转义返回 `Err`（直通 Rust 单趟缓冲）。

### `uri_string:parse/1`

```cer
parse(uri: String): Map<String, String>
```

解析 URI 为键值映射（含 `"scheme"`/`"userinfo"`/`"host"`/`"port"`/`"path"`/`"query"`/`"fragment"`），对应 Erlang `uri_string:parse/1`。

### `uri_string:recompose/1`

```cer
recompose(parts: Map<String, String>): String
```

从 URI 部件映射单趟重组完整 URI，对应 Erlang `uri_string:recompose/1`。

### `uri_string:compose_query/1`

```cer
compose_query(params: Vec<{String, String}>): String
```

将 `{Key, Value}` 列表编码为查询字符串，对应 Erlang `uri_string:compose_query/1`。

### `uri_string:dissect_query/1`

```cer
dissect_query(query: String): Result<Vec<{String, String}>, String>
```

将查询字符串解析为 `{Key, Value}` 列表，对应 Erlang `uri_string:dissect_query/1`。

### `uri_string:normalize/1`

```cer
normalize(uri: String): Result<String, String>
```

规范化绝对 ASCII URI 的大小写、转义和点路径段，非法 URI 返回 Err。

### `uri_string:resolve/2`

```cer
resolve(reference: String, base: String): Result<String, String>
```

按 RFC 3986 将相对引用解析到无 fragment 的绝对基址上。
