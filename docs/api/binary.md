# 模块 `binary`

二进制字节串的边界检查、拼接与编码。

## 导出函数

### `binary:length/1`

```cer
length(bytes: Binary): u64
```

返回字节数。

### `binary:is_empty/1`

```cer
is_empty(bytes: Binary): bool
```

判断是否为空。

### `binary:at/2`

```cer
at(bytes: Binary, index: u64): Option<u64>
```

按从零开始的偏移读取字节，越界返回 None。

### `binary:slice/3`

```cer
slice(bytes: Binary, start: u64, stop: u64): Option<Binary>
```

返回半开字节区间 [start, stop)，越界或倒序返回 None。

### `binary:concat/2`

```cer
concat(left: Binary, right: Binary): Result<Binary, String>
```

拼接两个 Binary，超出 codec 长度限额时报执行错误。

### `binary:concat_parts/1`

```cer
concat_parts(parts: Vec<Binary>): Result<Binary, String>
```

依次拼接多个 Binary。

### `binary:to_hex/1`

```cer
to_hex(bytes: Binary): String
```

编码为小写十六进制。

### `binary:from_hex/1`

```cer
from_hex(text: String): Result<Binary, String>
```

解码偶数个十六进制字符。

### `binary:to_utf8/1`

```cer
to_utf8(bytes: Binary): Result<String, String>
```

将 UTF-8 字节串解码为字符串。

### `binary:from_utf8/1`

```cer
from_utf8(text: String): Binary
```

获取字符串的 UTF-8 字节串。

### `binary:base64_encode/1`

```cer
base64_encode(bytes: Binary): String
```

使用标准字母表编码 Base64，末尾按需添加填充。

### `binary:base64_decode/1`

```cer
base64_decode(text: String): Result<Binary, String>
```

解码带标准填充的 Base64。非法字符、空白或错误的填充返回 Err。

### `binary:base64url_encode/1`

```cer
base64url_encode(bytes: Binary): String
```

使用 URL 安全字母表编码 Base64，省略填充。

### `binary:base64url_decode/1`

```cer
base64url_decode(text: String): Result<Binary, String>
```

解码无填充的 URL 安全 Base64。非法输入返回 Err。

### `binary:find/2`

```cer
find(bytes: Binary, pattern: Binary): Option<u64>
```

返回首次匹配的字节偏移。空模式匹配偏移 0。

### `binary:starts_with/2`

```cer
starts_with(bytes: Binary, prefix: Binary): bool
```

按原始字节比较前缀。

### `binary:ends_with/2`

```cer
ends_with(bytes: Binary, suffix: Binary): bool
```

按原始字节比较后缀。

### `binary:matches/2`

```cer
matches(subject: Binary, pattern: Binary): Vec<{u64, u64}>
```

查找所有不重叠匹配的 `{偏移, 长度}`，对应 Erlang `binary:matches/2`。

### `binary:split/2`

```cer
split(subject: Binary, pattern: Binary): Vec<Binary>
```

按首个匹配切分二进制，对应 Erlang `binary:split/2`。

### `binary:split_all/2`

```cer
split_all(subject: Binary, pattern: Binary): Vec<Binary>
```

按所有匹配切分二进制，对应 Erlang `binary:split/3`（`global`）。

### `binary:replace/3`

```cer
replace(subject: Binary, pattern: Binary, replacement: Binary): Result<Binary, String>
```

替换首个匹配片段，对应 Erlang `binary:replace/3`。

### `binary:replace_all/3`

```cer
replace_all(subject: Binary, pattern: Binary, replacement: Binary): Result<Binary, String>
```

全局替换所有匹配片段，对应 Erlang `binary:replace/4`（`global`）。

### `binary:copy/2`

```cer
copy(subject: Binary, count: u64): Result<Binary, String>
```

重复拼接 `count` 份二进制（受配置化的 codec 字节预算约束），对应 Erlang `binary:copy/2`。

### `binary:part/3`

```cer
part(subject: Binary, pos: u64, length: u64): Option<Binary>
```

按 `{Pos, Len}` 切片（对应 Erlang `binary:part/3`），越界返回 `None`。

### `binary:first/1`

```cer
first(subject: Binary): Option<u64>
```

返回首字节，空字节串返回 `None`，对应 Erlang `binary:first/1`。

### `binary:last/1`

```cer
last(subject: Binary): Option<u64>
```

返回末字节，空字节串返回 `None`，对应 Erlang `binary:last/1`。

### `binary:longest_common_prefix/2`

```cer
longest_common_prefix(a: Binary, b: Binary): u64
```

返回两个二进制的最长公共前缀字节数，对应 Erlang `binary:longest_common_prefix/1`。

### `binary:longest_common_suffix/2`

```cer
longest_common_suffix(a: Binary, b: Binary): u64
```

返回两个二进制的最长公共后缀字节数，对应 Erlang `binary:longest_common_suffix/1`。

### `binary:integer_to_binary/1`

```cer
integer_to_binary(value: i64): Result<Binary, String>
```

将 i64 转为指定进制的 ASCII 数字，支持 2–36。 默认使用 10。

### `binary:integer_to_binary/2`

```cer
integer_to_binary(value: i64, base: u64): Result<Binary, String>
```

将 i64 转为指定进制的 ASCII 数字，支持 2–36。

### `binary:binary_to_integer/1`

```cer
binary_to_integer(value: Binary): Result<i64, String>
```

严格解析整个 ASCII 数字串，溢出或非法数字返回 Err。 默认使用 10。

### `binary:binary_to_integer/2`

```cer
binary_to_integer(value: Binary, base: u64): Result<i64, String>
```

严格解析整个 ASCII 数字串，溢出或非法数字返回 Err。

### `binary:encode_unsigned/1`

```cer
encode_unsigned(value: u64): Result<Binary, String>
```

以最短字节序列编码无符号整数，零编码为单字节零。 默认使用 'big'。

### `binary:encode_unsigned/2`

```cer
encode_unsigned(value: u64, order: atom): Result<Binary, String>
```

以最短字节序列编码无符号整数，零编码为单字节零。

### `binary:decode_unsigned/1`

```cer
decode_unsigned(value: Binary): Result<u64, String>
```

按字节序解析无符号整数，超出 u64 时返回 Err。 默认使用 'big'。

### `binary:decode_unsigned/2`

```cer
decode_unsigned(value: Binary, order: atom): Result<u64, String>
```

按字节序解析无符号整数，超出 u64 时返回 Err。

### `binary:match/2`

```cer
match(subject: Binary, pattern: Binary): Option<{u64, u64}>
```

返回首个非空模式的字节偏移和长度。空模式或未命中均返回 None。

### `binary:read_i64/4`

```cer
read_i64(bytes: Binary, offset: u64, bits: u64, little_endian: bool): i64
```

按字节偏移、位宽（8/16/32/64）和字节序读取有符号整数。
