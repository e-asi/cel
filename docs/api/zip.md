# 模块 `zip`

仿 Erlang `zip` 的内存 ZIP 归档读写模块（Store/Deflate + CRC-32 校验 + 压缩炸弹限额）。

## 导出函数

### `zip:create/1`

```cer
create(file_list: Vec<{String, Binary}>): Result<Binary, String>
```

将 `{文件名, 内容}` 列表打包为 ZIP 二进制归档，对应 Erlang `zip:create/2`。

### `zip:zip/1`

```cer
zip(file_list: Vec<{String, Binary}>): Result<Binary, String>
```

`create/1` 的别名，对应 Erlang `zip:zip/2`（内存模式）。

### `zip:extract/1`

```cer
extract(archive: Binary): Result<Vec<{String, Binary}>, String>
```

解压 ZIP 归档为 `{文件名, 内容}` 列表，对应 Erlang `zip:extract/1`。

### `zip:unzip/1`

```cer
unzip(archive: Binary): Result<Vec<{String, Binary}>, String>
```

`extract/1` 的别名，对应 Erlang `zip:unzip/1`（内存模式）。

### `zip:list_dir/1`

```cer
list_dir(archive: Binary): Result<Vec<{String, u64, u64, u64}>, String>
```

列出 ZIP 归档条目：`{文件名, 原始字节数, 压缩字节数, CRC32}`，对应 Erlang `zip:list_dir/1`。

### `zip:table/1`

```cer
table(archive: Binary): Result<Vec<{String, u64, u64, u64}>, String>
```

`list_dir/1` 的别名，对应 Erlang `zip:table/1`。

### `zip:entry_names/1`

```cer
entry_names(archive: Binary): Result<Vec<String>, String>
```

返回 ZIP 归档中所有条目的文件名列表。

### `zip:contains/2`

```cer
contains(archive: Binary, name: String): Result<bool, String>
```

判断 ZIP 归档是否包含指定文件名。

### `zip:extract_file/2`

```cer
extract_file(archive: Binary, name: String): Result<Option<Binary>, String>
```

从 ZIP 归档中央目录按文件名直接解压单个目标条目，不存在返回 `Ok(None)`（零整包解压浪费）。

### `zip:extract_text/2`

```cer
extract_text(archive: Binary, name: String): Result<Option<String>, String>
```

从 ZIP 归档中按文件名提取单个条目并按 UTF-8 解码为 `String`。
