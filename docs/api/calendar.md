# 模块 `calendar`

仿 Erlang `calendar` 的纯 `.cer` 格里高利历法与时间戳换算模块（100% 走 Cranelift JIT）。

## 导出函数

### `calendar:is_leap_year/1`

```cer
is_leap_year(year: i64): bool
```

判断是否为闰年，对应 Erlang `calendar:is_leap_year/1`。

### `calendar:last_day_of_the_month/2`

```cer
last_day_of_the_month(year: i64, month: i64): i64
```

返回指定年月的最后一天（1..=31），月份非法返回 0，对应 Erlang `calendar:last_day_of_the_month/2`。

### `calendar:valid_date/3`

```cer
valid_date(year: i64, month: i64, day: i64): bool
```

校验日期是否合法，对应 Erlang `calendar:valid_date/3`。

### `calendar:date_to_gregorian_days/3`

```cer
date_to_gregorian_days(year: i64, month: i64, day: i64): i64
```

将公历日期换算为自 `0-01-01` 起的格里高利天数，对应 Erlang `calendar:date_to_gregorian_days/3`。
例如 `date_to_gregorian_days(1970, 1, 1) == 719528`。

### `calendar:gregorian_days_to_date/1`

```cer
gregorian_days_to_date(days: i64): {i64, i64, i64}
```

将格里高利天数还原为 `{Year, Month, Day}`，对应 Erlang `calendar:gregorian_days_to_date/1`。

### `calendar:day_of_the_week/3`

```cer
day_of_the_week(year: i64, month: i64, day: i64): i64
```

返回星期几（1 = 周一 .. 7 = 周日），对应 Erlang `calendar:day_of_the_week/3`。

### `calendar:time_to_seconds/3`

```cer
time_to_seconds(hour: i64, minute: i64, second: i64): i64
```

将 `{Hour, Minute, Second}` 换算为当日秒数，对应 Erlang `calendar:time_to_seconds/1`。

### `calendar:seconds_to_time/1`

```cer
seconds_to_time(secs: i64): {i64, i64, i64}
```

将当日秒数换算为 `{Hour, Minute, Second}`，对应 Erlang `calendar:seconds_to_time/1`。

### `calendar:datetime_to_gregorian_seconds/6`

```cer
datetime_to_gregorian_seconds(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64): i64
```

将日期时间换算为格里高利秒数，对应 Erlang `calendar:datetime_to_gregorian_seconds/1`。

### `calendar:gregorian_seconds_to_datetime/1`

```cer
gregorian_seconds_to_datetime(secs: i64): {{i64, i64, i64}, {i64, i64, i64}}
```

将格里高利秒数还原为 `{{Year, Month, Day}, {Hour, Minute, Second}}`，对应 Erlang `calendar:gregorian_seconds_to_datetime/1`。

### `calendar:unix_seconds_to_datetime/1`

```cer
unix_seconds_to_datetime(secs: i64): {{i64, i64, i64}, {i64, i64, i64}}
```

将 Unix 秒级时间戳转换为 UTC `{{Year, Month, Day}, {Hour, Minute, Second}}`。

### `calendar:datetime_to_unix_seconds/6`

```cer
datetime_to_unix_seconds(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64): i64
```

将 UTC 日期时间转换为 Unix 秒级时间戳。

### `calendar:digit_str/1`

```cer
digit_str(d: i64): String
```

将十进制数字 0 到 9 转为对应的单字符字符串（对负值先取绝对值防误输出 `"9"`）。

### `calendar:pad2/1`

```cer
pad2(v: i64): String
```

将整数的末两位写成两位十进制数，不足两位时在左侧补零。

### `calendar:pad4/1`

```cer
pad4(v: i64): String
```

将整数的末四位写成四位十进制数，不足四位时在左侧补零。

### `calendar:rfc3339_format/6`

```cer
rfc3339_format(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64): String
```

格式化为 UTC RFC 3339 字符串（`YYYY-MM-DDTHH:MM:SSZ`，20–21B 落入 `CowText::Inline` 单趟构建零堆重分配）。

### `calendar:unix_seconds_to_rfc3339/1`

```cer
unix_seconds_to_rfc3339(secs: i64): String
```

将 Unix 秒级时间戳格式化为 UTC RFC 3339 字符串，对应 Erlang `calendar:system_time_to_rfc3339/1`。

### `calendar:rfc3339_to_system_time/1`

```cer
rfc3339_to_system_time(text: String): Result<i64, String>
```

解析带时区的 RFC 3339 时间，返回 Unix 秒数。

### `calendar:rfc3339_to_system_time/2`

```cer
rfc3339_to_system_time(text: String, unit: atom): Result<i64, String>
```

返回指定单位的时间戳，支持 second、millisecond、microsecond 和 nanosecond。

### `calendar:system_time_to_rfc3339/2`

```cer
system_time_to_rfc3339(ticks: i64, unit: atom): Result<String, String>
```

以 UTC 格式化指定单位的 Unix 时间戳，小数位数随单位确定。
