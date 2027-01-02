# 模块 `test`

单元测试断言与属性测试辅助模块。

## 导出函数

### `test:format_failure/2`

```cer
format_failure(msg: String, detail: String): String
```

将断言说明、差异详情与当前调用栈拼接为失败报告文本。

### `test:assert_true/2`

```cer
assert_true(cond: bool, msg: String): Result<bool, String>
```

断言条件为 `true`，失败时返回含调用栈的 `Err`。

### `test:assert_false/2`

```cer
assert_false(cond: bool, msg: String): Result<bool, String>
```

断言条件为 `false`，失败时返回含调用栈的 `Err`。

### `test:assert_eq_i64/3`

```cer
assert_eq_i64(actual: i64, expected: i64, msg: String): Result<bool, String>
```

断言两个 `i64` 值相等，失败时返回结构化 diff 与调用栈（防 `actual - expected` 溢出）。

### `test:assert_eq_u64/3`

```cer
assert_eq_u64(actual: u64, expected: u64, msg: String): Result<bool, String>
```

断言两个 `u64` 值相等，失败时返回结构化 diff 与调用栈。

### `test:assert_eq_bool/3`

```cer
assert_eq_bool(actual: bool, expected: bool, msg: String): Result<bool, String>
```

断言两个 `bool` 值相等，失败时返回结构化 diff 与调用栈。

### `test:assert_eq_str/3`

```cer
assert_eq_str(actual: String, expected: String, msg: String): Result<bool, String>
```

断言两个 `String` 值相等，失败时返回结构化 diff 与调用栈。

### `test:assert_eq/3`

```cer
assert_eq<T>(actual: T, expected: T, msg: String): Result<bool, String>
```

比较两个同型值（断言通过快路径零克隆借用比对）。失败消息包含实际值、期望值的结构化表示与调用栈。

### `test:assert_ne/3`

```cer
assert_ne<T>(actual: T, unexpected: T, msg: String): Result<bool, String>
```

断言两个同型值不相等（重复模式绑定已消除内部二次克隆），相等时返回结构化 diff 与调用栈。

### `test:assert_ok/2`

```cer
assert_ok<T, E>(res: Result<T, E>, msg: String): Result<bool, String>
```

断言 `Result` 为 `Ok(_)`。

### `test:assert_err/2`

```cer
assert_err<T, E>(res: Result<T, E>, msg: String): Result<bool, String>
```

断言 `Result` 为 `Err(_)`。

### `test:for_all_i64/6`

```cer
for_all_i64(seed: i64, trials: i64, min_val: i64, max_val: i64, prop: Fn<i64, bool>, msg: String): Result<bool, String>
```

确定性属性测试辅助：基于线性同余生成器在 `[min_val, max_val]` 内生成 `trials` 个 `i64` 样本验证谓词。
失败时返回包含种子与反例值的结构化 `Err`（种子预先取模防止乘法溢出，大跨度区间防减法溢出）。

### `test:shrink_i64/3`

```cer
shrink_i64(failing: i64, min_val: i64, prop: Fn<i64, bool>): i64
```

二分收缩器：将失败的 `i64` 反例向 `target`（默认 0 或 `min_val`）收缩到最小失败样本。

### `test:for_all_i64_shrink/6`

```cer
for_all_i64_shrink(seed: i64, trials: i64, min_val: i64, max_val: i64, prop: Fn<i64, bool>, msg: String): Result<bool, String>
```

带自动收缩的属性测试：发现反例后先调用 `shrink_i64` 收缩到最小反例再报告。

### `test:assert_snapshot/3`

```cer
assert_snapshot(actual: String, expected: String, name: String): Result<bool, String>
```

快照比对断言：逐行对比文本并在首个差异行给出结构化 diff。
