# 模块 `cel`

Cel 核心基础转换与运行时辅助模块（对标 Erlang 的 `erlang` 模块）。
导出函数支持在项目中免前缀直接调用（本地同名定义自动遮蔽，亦可用 `cel:fun(...)` 显式调用）。

## 导出函数

### `cel:atom_to_string/1`

```cer
atom_to_string(a: atom): String
```

将 `atom` 转换为其 UTF-8 字符串名称。

### `cel:string_to_atom/1`

```cer
string_to_atom(s: String): Result<atom, String>
```

将字符串转为 `atom`（受全局 atom 表容量上限保护，超限返回 `Err`）。
处理不可信外部输入时请优先使用 `string_to_existing_atom`。

### `cel:string_to_existing_atom/1`

```cer
string_to_existing_atom(s: String): Result<atom, String>
```

仅查找已存在的 `atom`，不会分配新表项；不存在时返回 `Err`。

### `cel:atom_count/0`

```cer
atom_count(): u64
```

返回当前进程全局 atom 表中已登记的 atom 数量。

### `cel:schedulers/0`

```cer
schedulers(): u64
```

返回当前 VM 运行域配置的活跃调度器工作线程数（`--workers` / `--schedulers`，默认等于宿主可用逻辑核数，至少为 `1`）。

### `cel:integer_to_string/1`

```cer
integer_to_string(n: i64): String
```

将 `i64` 转为十进制字符串。

### `cel:u64_to_string/1`

```cer
u64_to_string(n: u64): String
```

将 `u64` 转为十进制字符串。

### `cel:float_to_string/1`

```cer
float_to_string(x: f64): String
```

将 `f64` 转为字符串。

### `cel:bool_to_string/1`

```cer
bool_to_string(b: bool): String
```

将 `bool` 转为 `"true"` 或 `"false"`。

### `cel:string_to_integer/1`

```cer
string_to_integer(s: String): Result<i64, String>
```

将完整整数字符串解析为 `i64`（若存在尾部非数字字符则返回 `Err`）。

### `cel:string_to_float/1`

```cer
string_to_float(s: String): Result<f64, String>
```

将完整浮点数字符串解析为 `f64`（若存在尾部非数字字符则返回 `Err`）。

### `cel:max/2`

```cer
max(a: i64, b: i64): i64
```

返回两个 `i64` 中的较大值。

### `cel:min/2`

```cer
min(a: i64, b: i64): i64
```

返回两个 `i64` 中的较小值。

### `cel:abs/1`

```cer
abs(n: i64): i64
```

返回 `i64` 的绝对值。

### `cel:hd/1`

```cer
hd<T>(xs: Vec<T>): Result<T, String>
```

返回序列 `Vec<T>` 的首元素；空表返回 `Err("empty list")`。

### `cel:tl/1`

```cer
tl<T>(xs: Vec<T>): Result<Vec<T>, String>
```

返回序列 `Vec<T>` 除去首元素后的尾序列；空表返回 `Err("empty list")`。

### `cel:length/1`

```cer
length<T>(xs: Vec<T>): u64
```

返回序列 `Vec<T>` 的元素个数。

### `cel:reverse/1`

```cer
reverse<T>(xs: Vec<T>): Vec<T>
```

反转序列 `Vec<T>`。

### `cel:append/2`

```cer
append<T>(a: Vec<T>, b: Vec<T>): Vec<T>
```

拼接两个序列 `Vec<T>`。

### `cel:member/2`

```cer
member<T>(xs: Vec<T>, item: T): bool
```

判断元素是否存在于序列 `Vec<T>` 中。
