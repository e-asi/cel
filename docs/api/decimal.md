# 模块 `decimal`

精确十进制小数模块（支持 0～4096 位小数刻度与银行家舍入）。

## 导出类型

### `struct Decimal`

```cer
struct Decimal { coefficient: bigint::BigInt, scale: u64 }
```

精确十进制小数：由 `BigInt` 系数与小数刻度 `scale` 组成。

## 导出函数

### `decimal:parse/1`

```cer
parse(text: String): Result<Decimal, String>
```

解析十进制小数文本（如 `"-0.1500"`），直接通过字节流进入 `bigint:parse_bytes` 免除二次 UTF-8 往返。

### `decimal:format/1`

```cer
format(value: Decimal): Result<String, String>
```

单趟将 `Decimal` 格式化为保留末尾零的小数字符串（零二次 UTF-8 转码）。

### `decimal:add/2`

```cer
add(left: Decimal, right: Decimal): Decimal
```

精确加法，结果保留两者中较大的刻度。

### `decimal:subtract/2`

```cer
subtract(left: Decimal, right: Decimal): Decimal
```

精确减法，结果保留两者中较大的刻度。

### `decimal:multiply/2`

```cer
multiply(left: Decimal, right: Decimal): Result<Decimal, String>
```

精确乘法，结果刻度为两者刻度之和（超过 4096 返回 `Err`）。

### `decimal:compare/2`

```cer
compare(left: Decimal, right: Decimal): i64
```

比较两个 `Decimal`，返回 `-1`、`0` 或 `1`。

### `decimal:divide/3`

```cer
divide(left: Decimal, right: Decimal, scale: u64): Result<Decimal, String>
```

按指定刻度做除法并执行银行家舍入（四舍六入五成双）。

### `decimal:round/2`

```cer
round(value: Decimal, scale: u64): Result<Decimal, String>
```

按指定小数刻度执行银行家舍入。
