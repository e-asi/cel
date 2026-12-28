# 模块 `csv`

RFC 4180 风格纯 `.cer` CSV 解析与序列化模块（`byte_at` 零分配扫描 + `CowText` 子切片 + 单趟构建器）。

## 导出函数

### `csv:parse_line/1`

```cer
parse_line(line: String): Vec<String>
```

解析单行 CSV，支持双引号包裹字段与 `""` 转义。

### `csv:parse/1`

```cer
parse(text: String): Vec<Vec<String>>
```

解析多行 CSV 文本（自动处理 CRLF/LF，跳过末尾空行）。

### `csv:stringify_row/1`

```cer
stringify_row(row: Vec<String>): String
```

序列化单行 CSV 字段（单趟缓冲构建）。

### `csv:stringify/1`

```cer
stringify(rows: Vec<Vec<String>>): String
```

序列化多行 CSV 表格（单趟缓冲构建，消除行内+行间双重 O(N^2) 拼接）。
