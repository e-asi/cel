# 模块 `string`

UTF-8 字符串常用工具模块。

## 导出函数

### `string:length/1`

```cer
length(s: String): u64
```

返回字符串的 UTF-8 字节长度（`string:len/1` 的别名）。

### `string:byte_at/2`

```cer
byte_at(s: String, index: u64): u64
```

按 0 基字节偏移读取单个 UTF-8 字节（0..=255），零切片分配。

### `string:repeat/2`

```cer
repeat(s: String, count: u64): String
```

将字符串重复拼接 `count` 次。

### `string:join/2`

```cer
join(parts: Vec<String>, sep: String): String
```

使用分隔符 `sep` 单趟连接字符串向量中的所有元素（零 `Vec<Binary>` 绕转、零重复 UTF-8 校验）。

### `string:to_bytes/1`

```cer
to_bytes(s: String): Binary
```

将字符串编码为 UTF-8 `Binary` 字节串。

### `string:to_binary/1`

```cer
to_binary(s: String): Binary
```

`to_bytes/1` 的别名，将字符串转为 UTF-8 `Binary`（便于配合二进制推导使用）。

### `string:from_bytes/1`

```cer
from_bytes(bytes: Binary): Result<String, String>
```

将 UTF-8 `Binary` 字节串解码为 `String`。

### `string:from_binary/1`

```cer
from_binary(bytes: Binary): Result<String, String>
```

`from_bytes/1` 的别名，将 UTF-8 `Binary` 解码为 `String`。

### `string:trim/1`

```cer
trim(text: String): String
```

去掉两端的 Unicode 空白。

### `string:lower_ascii/1`

```cer
lower_ascii(text: String): String
```

将 ASCII 大写字母转为小写，保留其他字符。

### `string:upper_ascii/1`

```cer
upper_ascii(text: String): String
```

将 ASCII 小写字母转为大写，保留其他字符。

### `string:split/2`

```cer
split(s: String, separator: String): Vec<String>
```

按字面分隔符在首处切分。空分隔符保留原字符串。

### `string:split/3`

```cer
split(s: String, separator: String, direction: atom): Vec<String>
```

direction 可取 'leading'、'trailing' 或 'all'，保留边界处的空片段。

### `string:replace/3`

```cer
replace(s: String, pattern: String, replacement: String): String
```

替换首次出现的字面文本。

### `string:replace/4`

```cer
replace(s: String, pattern: String, replacement: String, direction: atom): String
```

替换首处、末处或全部匹配。空模式保留输入。

### `string:lexemes/2`

```cer
lexemes(s: String, separators: Vec<String>): Vec<String>
```

按给定字素簇集合切分，忽略连续分隔符产生的空词。

### `string:to_integer/1`

```cer
to_integer(s: String): Result<{i64, String}, String>
```

解析带可选正负号的十进制 i64 前缀，并返回剩余文本。

### `string:to_float/1`

```cer
to_float(s: String): Result<{f64, String}, String>
```

解析含小数点的浮点数前缀。失败或溢出时返回 Err。

### `string:grapheme_length/1`

```cer
grapheme_length(s: String): u64
```

以扩展字素簇为单位计数。

### `string:to_graphemes/1`

```cer
to_graphemes(s: String): Vec<String>
```

返回全部扩展字素簇，每项均为有效 UTF-8。

### `string:next_grapheme/1`

```cer
next_grapheme(s: String): Option<{String, String}>
```

返回首个字素簇和剩余文本，空串返回 None。

### `string:casefold/1`

```cer
casefold(s: String): String
```

使用 Unicode 完整大小写折叠进行无大小写比较。

### `string:lowercase/1`

```cer
lowercase(s: String): String
```

执行 Unicode 小写转换。

### `string:uppercase/1`

```cer
uppercase(s: String): String
```

执行 Unicode 大写转换，一个字符可能扩展为多个字符。
