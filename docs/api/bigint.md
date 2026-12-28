# 模块 `bigint`

任意精度十进制有符号大整数模块（低位在前的 base-10^9 紧凑数位肢数组表示）。

## 导出类型

### `struct BigInt`

```cer
struct BigInt { negative: bool, digits: Vec<u64> }
```

任意精度大整数。零值满足 `digits` 为空且 `negative` 为 `false`；
每个 `digits[i]` 存储一个 `0..999_999_999` 的 base-10^9 肢（`digits[0] % 2` 仍精确反映奇偶性）。

## 导出函数

### `bigint:from_u64/1`

```cer
from_u64(value: u64): BigInt
```

从无符号 64 位整数构造 `BigInt`。

### `bigint:parse_bytes/1`

```cer
parse_bytes(bytes: Binary): Result<BigInt, String>
```

直接从 ASCII 数字字节流解析可选 `+`/`-` 号的十进制整数（零额外 UTF-8 往返）。

### `bigint:parse/1`

```cer
parse(text: String): Result<BigInt, String>
```

解析可选 `+`/`-` 号的十进制整数字符串。

### `bigint:format_scaled/2`

```cer
format_scaled(value: BigInt, scale: u64): Result<String, String>
```

单趟将 `BigInt` 按小数刻度 `scale` 格式化为十进制字符串（`scale == 0` 即整数格式化，消除双重 UTF-8 往返）。

### `bigint:format/1`

```cer
format(value: BigInt): Result<String, String>
```

将 `BigInt` 格式化为十进制字符串。

### `bigint:compare/2`

```cer
compare(left: BigInt, right: BigInt): i64
```

比较两个 `BigInt`，返回 `-1`（小于）、`0`（相等）或 `1`（大于）。

### `bigint:add/2`

```cer
add(left: BigInt, right: BigInt): BigInt
```

计算两个 `BigInt` 之和。

### `bigint:subtract/2`

```cer
subtract(left: BigInt, right: BigInt): BigInt
```

计算 `left - right`。

### `bigint:multiply/2`

```cer
multiply(left: BigInt, right: BigInt): BigInt
```

计算两个 `BigInt` 之积（base-10^9 肢乘法，基本运算次数降低 81 倍）。

### `bigint:shift_decimal/2`

```cer
shift_decimal(value: BigInt, places: u64): BigInt
```

十进制左移 `places` 位（等价于乘以 `10^places`）。

### `bigint:divmod/2`

```cer
divmod(numerator: BigInt, denominator: BigInt): Result<{BigInt, BigInt}, String>
```

带余除法（归一化 Knuth Algorithm D 试商），返回 `Ok({商, 余数})`。
