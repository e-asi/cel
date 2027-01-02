# 模块 `logger`

仿 Erlang `logger` 的分级与结构化日志模块，支持按级别分流到输出设备。

## 导出函数

### `logger:level_debug/0`

```cer
level_debug(): u64
```

DEBUG 级别（10）。

### `logger:level_info/0`

```cer
level_info(): u64
```

INFO 级别（20）。

### `logger:level_notice/0`

```cer
level_notice(): u64
```

NOTICE 级别（30）。

### `logger:level_warning/0`

```cer
level_warning(): u64
```

WARNING 级别（40）。

### `logger:level_error/0`

```cer
level_error(): u64
```

ERROR 级别（50）。

### `logger:level_name/1`

```cer
level_name(level: u64): String
```

返回日志级别的可读标签。

### `logger:should_log/2`

```cer
should_log(min_level: u64, level: u64): bool
```

判断当前级别是否达到最小输出阈值。

### `logger:parse_level/1`

```cer
parse_level(name: String): u64
```

将级别名字符串（`debug`/`info`/`notice`/`warn`/`warning`/`error`/`off`）解析为数字阈值，未知时默认 `INFO (20)`。

### `logger:set_level/1`

```cer
set_level(level: u64): Result<bool, String>
```

设置当前运行域的全局默认日志阈值（写入 `persistent_term`，影响不带 `min_level` 的日志入口）。

### `logger:reset_level/0`

```cer
reset_level(): Result<bool, String>
```

清除通过 `set_level` 设置的全局日志阈值，恢复读取 `CEL_LOG_LEVEL` 或默认 `INFO (20)`。

### `logger:global_level/0`

```cer
global_level(): u64
```

返回当前生效的全局最小日志阈值：优先 `set_level` 设定，其次环境变量 `CEL_LOG_LEVEL`，默认 `INFO (20)`。

### `logger:build_json_obj/4`

```cer
build_json_obj(level: u64, tag: String, msg: String, fields: Vec<{String, String}>): Map<String, Json>
```

构造包含级别、标签、消息与附加键值字段的结构化 JSON 映射对象。

### `logger:format_json/4`

```cer
format_json(level: u64, tag: String, msg: String, fields: Vec<{String, String}>): String
```

格式化单行结构化 JSON 日志：`{"level":"...","tag":"...","msg":"...","fields":{...}}`。

### `logger:log_json/4`

```cer
log_json(level: u64, tag: String, msg: String, fields: Vec<{String, String}>): bool
```

按全局阈值输出单行 JSON 日志（若 `level < global_level()` 则静默返回 `false`）。

### `logger:format/3`

```cer
format(level: u64, tag: String, msg: String): String
```

格式化单行分级日志：`[LEVEL] [tag] msg`。

### `logger:format_kv/4`

```cer
format_kv(level: u64, tag: String, msg: String, fields: Vec<{String, String}>): String
```

格式化带结构化 `key=value` 字段的日志行（单趟缓冲拼接，消除循环 4 层 `string:concat` O(N^2)）。

### `logger:log/4`

```cer
log(min_level: u64, level: u64, tag: String, msg: String): bool
```

若 `level >= min_level` 则输出日志并返回 `true`，否则静默返回 `false`。

### `logger:debug/3`

```cer
debug(min_level: u64, tag: String, msg: String): bool
```

DEBUG 便捷输出。

### `logger:info/3`

```cer
info(min_level: u64, tag: String, msg: String): bool
```

INFO 便捷输出。

### `logger:warning/3`

```cer
warning(min_level: u64, tag: String, msg: String): bool
```

WARNING 便捷输出。

### `logger:error/3`

```cer
error(min_level: u64, tag: String, msg: String): bool
```

ERROR 便捷输出。

### `logger:debug/2`

```cer
debug<A>(pattern: String, args: A): bool
```

以 debug 级别记录格式化消息，受全局阈值（`set_level` / `CEL_LOG_LEVEL`）过滤，自动追加换行。

### `logger:info/2`

```cer
info<A>(pattern: String, args: A): bool
```

以 info 级别记录格式化消息，受全局阈值过滤，自动追加换行。

### `logger:notice/2`

```cer
notice<A>(pattern: String, args: A): bool
```

以 notice 级别记录格式化消息，受全局阈值过滤，自动追加换行。

### `logger:warning/2`

```cer
warning<A>(pattern: String, args: A): bool
```

以 warning 级别记录格式化消息，受全局阈值过滤，自动追加换行。

### `logger:error/2`

```cer
error<A>(pattern: String, args: A): bool
```

以 error 级别记录格式化消息，受全局阈值过滤，自动追加换行。

### `logger:debug/1`

```cer
debug(pattern: String): bool
```

记录不带数据参数的 DEBUG 格式串，受全局阈值过滤，仍解释 ~~ 和 ~n。

### `logger:info/1`

```cer
info(pattern: String): bool
```

记录不带数据参数的 INFO 格式串，受全局阈值过滤，仍解释 ~~ 和 ~n。

### `logger:notice/1`

```cer
notice(pattern: String): bool
```

记录不带数据参数的 NOTICE 格式串，受全局阈值过滤，仍解释 ~~ 和 ~n。

### `logger:warning/1`

```cer
warning(pattern: String): bool
```

记录不带数据参数的 WARNING 格式串，受全局阈值过滤，仍解释 ~~ 和 ~n。

### `logger:error/1`

```cer
error(pattern: String): bool
```

记录不带数据参数的 ERROR 格式串，受全局阈值过滤，仍解释 ~~ 和 ~n。

### `logger:set_process_metadata/1`

```cer
set_process_metadata(fields: Json): Result<bool, String>
```

替换当前 Actor 的日志元数据，字段以 JSON 对象保存，随 Actor 退出释放。

### `logger:get_process_metadata/0`

```cer
get_process_metadata(): Result<Json, String>
```

读取当前 Actor 的日志元数据，首次设置前返回空对象。

### `logger:add_handler/3`

```cer
add_handler(id: String, minimum: u64, device: io::Device): Result<bool, String>
```

注册当前运行域共享的日志输出。每个名称只能登记一次，级别达到 minimum 时投递。
默认输出始终保留；文件由调用方打开并在注销处理器后关闭。

### `logger:remove_handler/1`

```cer
remove_handler(id: String): Result<bool, String>
```

注销一个日志设备，返回是否存在该名称。

### `logger:emit_raw/2`

```cer
emit_raw(level: u64, line: String): Result<bool, String>
```

将单行日志文本输出到标准输出并投递至满足级别阈值的已注册日志设备。

### `logger:emit/2`

```cer
emit(level: u64, line: String): Result<bool, String>
```

将同一条日志连同当前 Actor 已缓存规范化 JSON 元数据写给各个已登记的设备（零每条重解析/重序列化）。

### `logger:is_hex_range_nonzero/3`

```cer
is_hex_range_nonzero(s: String, start: u64, count: u64): bool
```

校验字符串指定字节区间是否全为合法十六进制字符且不全为 `'0'`。

### `logger:is_valid_hex_id/2`

```cer
is_valid_hex_id(value: String, expected_len: u64): bool
```

校验字符串是否为指定长度的十六进制串且不全为 0。

### `logger:traceparent_format/3`

```cer
traceparent_format(trace_id: String, span_id: String, sampled: bool): Result<String, String>
```

构造 W3C `traceparent` 头（`00-<32hex>-<16hex>-<01|00>`）。

### `logger:traceparent_parse/1`

```cer
traceparent_parse(header: String): Result<{String, String, bool}, String>
```

解析 W3C `traceparent` 头，基于 `byte_at` 原地校验并仅在末尾切取 `trace_id/span_id` 2 段切片。

### `logger:set_trace_context/4`

```cer
set_trace_context(req_id: String, trace_id: String, parent_span: String, sampled: bool): Result<bool, String>
```

将跨节点请求关联上下文写入当前 Actor 日志元数据，后续 `emit` 自动携带。
