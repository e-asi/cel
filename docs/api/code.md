# 模块 `code`

Per-VM module discovery and versioned loading.

## 导出函数

### `code:add_patha/1`

```cer
add_patha(directory: String): Result<bool, String>
```

将配置的代码根下的目录移至当前 VM 模块搜索路径的开头。

### `code:add_pathz/1`

```cer
add_pathz(directory: String): Result<bool, String>
```

将配置的代码根下的目录移至当前 VM 模块搜索路径的末尾。

### `code:del_path/1`

```cer
del_path(directory: String): Result<bool, String>
```

从当前 VM 的模块搜索路径中移除指定目录。

### `code:get_path/0`

```cer
get_path(): Result<Vec<String>, String>
```

按查找顺序返回当前 VM 的模块搜索目录。

### `code:which/1`

```cer
which(module_name: String): Result<String, String>
```

查找模块来源，返回文件路径、内置标准库标识或包内来源标识。

### `code:is_loaded/1`

```cer
is_loaded(module_name: String): Result<bool, String>
```

检查模块是否已链接到当前入口或已由当前 VM 动态加载。

### `code:all_loaded/0`

```cer
all_loaded(): Result<Vec<String>, String>
```

列出当前入口已链接及动态加载的模块和依赖。

### `code:ensure_loaded/1`

```cer
ensure_loaded(module_name: String): Result<String, String>
```

确保命名模块已加载，尚未加载时查找源码并校验依赖。

### `code:load_file/1`

```cer
load_file(module_name: String): Result<String, String>
```

重新读取模块和依赖，通过校验后发布新版本供后续动态调用。

### `code:apply/3`

```cer
apply(module_name: atom, function_name: atom, arguments: Vec<Term>): Result<Term, String>
```

按模块 atom、函数 atom 和 Term 参数向量动态调用公开函数，返回其 Term 结果。

### `code:function_exported/3`

```cer
function_exported(module_name: String, function_name: String, arity: u64): Result<bool, String>
```

检查模块是否导出指定名称且参数个数为 arity 的函数。

### `code:exports/1`

```cer
exports(module_name: String): Result<Vec<String>, String>
```

列出模块公开的函数标识，每个标识含函数名与参数个数。

### `code:load_source/2`

```cer
load_source(module_name: String, source: String): Result<String, String>
```

用给定的模块名编译内存中的源码，成功后将该版本发布到当前 VM。

### `code:load_binary/3`

```cer
load_binary(module_name: String, filename: String, ccm_bytes: Binary): Result<String, String>
```

直接加载内存中的预编译 `CCM2` (`.ccm`) 字节码二进制并记录来源标识，校验通过后发布新版本到当前 VM（对标 Erlang `code:load_binary/3`）。

### `code:atomic_load/1`

```cer
atomic_load(modules: Vec<{String, String, Binary}>): Result<Vec<String>, String>
```

批量依次准备并原子切换多个模块的 `{module_name, filename, ccm_bytes}` 字节码映像（对标 Erlang `code:atomic_load/1`）。
后台单线程逐个完成联合链接校验与 JIT 编译，任一模块失败则整批回滚，全部就绪后在单次写锁内同时切换所有模块指针。

### `code:atomic_load_files/1`

```cer
atomic_load_files(module_names: Vec<String>): Result<Vec<String>, String>
```

按模块名列表从代码路径依次准备全部模块，全部校验通过后单次原子切换全部模块映像（对标 Erlang `code:atomic_load/1` 模块名列表模式）。

### `code:soft_purge/1`

```cer
soft_purge(module_name: String): Result<bool, String>
```

尝试清理模块的旧代码映像，仍有活动引用时返回 false。

### `code:eval/1`

```cer
eval(source: String): Result<String, String>
```

在限额内执行纯同步表达式并返回序列化结果文本，Actor 和异步程序不受此入口支持。
