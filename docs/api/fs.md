# 模块 `fs`

受控异步文件 I/O 模块。CLI 默认启用 I/O，可用 `--io-root DIR` 限定文件根目录。

## 导出类型

### `struct FileInfo`

```cer
struct FileInfo { kind: String, size: u64 }
```

文件类型为 file、directory 或 other。size 为宿主报告的字节数。

## 导出函数

### `fs:read/1`

```cer
read(path: String): Result<Binary, String>
```

使用 512 KiB 读取上限。宿主限额更低时用 read_limited。返回 `Binary`。

### `fs:read_text/1`

```cer
read_text(path: String): Result<String, String>
```

使用 512 KiB 读取上限。宿主限额更低时用 read_text_limited。返回 `String`。

### `fs:write/2`

```cer
write(path: String, data: Binary): Result<u64, String>
```

将 `Binary` 字节内容写入文件，返回写入字节数。

### `fs:write_text/2`

```cer
write_text(path: String, text: String): Result<u64, String>
```

将 UTF-8 文本写入文件，返回写入字节数。

### `fs:read_timeout/3`

```cer
read_timeout(path: String, max_bytes: u64, timeout_ms: u64): Result<Binary, String>
```

限量读取文件。使用毫秒超时。

### `fs:read_text_timeout/3`

```cer
read_text_timeout(path: String, max_bytes: u64, timeout_ms: u64): Result<String, String>
```

限量读取 UTF-8 文本。使用毫秒超时。

### `fs:write_timeout/3`

```cer
write_timeout(path: String, bytes: Binary, timeout_ms: u64): Result<u64, String>
```

写入原始字节。使用毫秒超时。

### `fs:write_text_timeout/3`

```cer
write_text_timeout(path: String, text: String, timeout_ms: u64): Result<u64, String>
```

写入 UTF-8 文本。使用毫秒超时。

### `fs:append/2`

```cer
append(path: String, bytes: Binary): Result<u64, String>
```

追加字节并返回本次写入的字节数，文件不存在时创建。

### `fs:append_timeout/3`

```cer
append_timeout(path: String, bytes: Binary, timeout_ms: u64): Result<u64, String>
```

追加字节并返回本次写入的字节数，文件不存在时创建。使用毫秒超时。

### `fs:append_text/2`

```cer
append_text(path: String, text: String): Result<u64, String>
```

追加 UTF-8 文本并返回本次写入的字节数，文件不存在时创建。

### `fs:append_text_timeout/3`

```cer
append_text_timeout(path: String, text: String, timeout_ms: u64): Result<u64, String>
```

追加 UTF-8 文本并返回本次写入的字节数，文件不存在时创建。使用毫秒超时。

### `fs:size/1`

```cer
size(path: String): Result<u64, String>
```

返回普通文件当前的字节数。

### `fs:size_timeout/2`

```cer
size_timeout(path: String, timeout_ms: u64): Result<u64, String>
```

返回普通文件当前的字节数。使用毫秒超时。

### `fs:read_range/3`

```cer
read_range(path: String, offset: u64, max_bytes: u64): Result<Binary, String>
```

从字节偏移开始读至多 max_bytes 个字节，EOF 返回空 Binary。

### `fs:read_range_timeout/4`

```cer
read_range_timeout(path: String, offset: u64, max_bytes: u64, timeout_ms: u64): Result<Binary, String>
```

从字节偏移开始读至多 max_bytes 个字节，EOF 返回空 Binary。使用毫秒超时。

### `fs:read_limited/2`

```cer
read_limited(path: String, max_bytes: u64): Result<Binary, String>
```

按调用者指定的字节上限读取。

### `fs:read_text_limited/2`

```cer
read_text_limited(path: String, max_bytes: u64): Result<String, String>
```

按调用者指定的字节上限读取。

### `fs:read_file_info/1`

```cer
read_file_info(path: String): Result<FileInfo, String>
```

返回配置根目录内文件或目录的元数据。

### `fs:list_dir/1`

```cer
list_dir(path: String): Result<Vec<String>, String>
```

列出目录中的 UTF-8 名称，结果按名称排序。

### `fs:make_dir/1`

```cer
make_dir(path: String): Result<bool, String>
```

创建一个目录，父目录须存在。

### `fs:del_dir/1`

```cer
del_dir(path: String): Result<bool, String>
```

删除空目录。

### `fs:delete/1`

```cer
delete(path: String): Result<bool, String>
```

删除普通文件。

### `fs:rename/2`

```cer
rename(path: String, destination: String): Result<bool, String>
```

在配置根目录内移动或重命名条目。

### `fs:ensure_dir/1`

```cer
ensure_dir(path: String): Result<bool, String>
```

为给定文件名递归创建所有父目录。

### `fs:is_regular/1`

```cer
is_regular(path: String): Result<bool, String>
```

判断是否为普通文件，路径不存在时返回 false。

### `fs:is_dir/1`

```cer
is_dir(path: String): Result<bool, String>
```

判断是否为目录，路径不存在时返回 false。

### `fs:exists/1`

```cer
exists(path: String): Result<bool, String>
```

判断路径（文件或目录）是否存在。

### `fs:remove_dir_all/1`

```cer
remove_dir_all(path: String): Result<bool, String>
```

递归删除文件或目录树（受 `--io-root` 沙箱约束）。路径不存在时返回 `Ok(false)`。
