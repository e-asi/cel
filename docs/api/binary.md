# 模块 `binary`

二进制字节串的边界检查、拼接、编码与预编译模式匹配（`Cp`）。

## 导出类型

### `struct Cp`

```cer
struct Cp { patterns: Vec<Binary>, cache_id: u64 }
```

预编译二进制匹配模式（对应 Erlang `binary:cp()`），可存入 Actor 状态、`persistent_term` 或跨进程消息零重编译复用。

### 底层机制
- **单模式（1 个非空子串）**：预构建 Two-Way + SIMD 稀有字节对向量搜索器（1 字节模式退化为纯 SIMD `memchr`），通过线程本地无锁 `cache_id` O(1) 直取，省去每次调用重建跳跃表的初始化成本。
- **多模式（2..=256 个非空子串）**：预构建稠密 DFA Aho-Corasick 自动机（带 1..3 首字节 SIMD 预过滤），一次前向扫描同时匹配全部候选模式，严格遵循 Erlang **最左起始优先、同起点最长匹配优先** 规则。

### 适用场景（推荐使用 `Cp`）
1. **大包体分界搜索**（>= 512 B ~ 数十 MB）：如 Multipart 文件流定位 `--boundary`、长文本/大块流中定位块尾标记、二进制协议帧同步字检索。
2. **多分隔符单趟扫描 / 切分 / 脱敏**：如同时按 `[<<"\r\n">>, <<"\n">>]` 切分跨平台日志/NDJSON/SSE 行、同时检索或批量替换多个敏感词/HTML/SQL 转义字节序列（单趟 $O(N)$，避免对同一大 Buffer 扫多遍）。
3. **高频重复固定模式搜索**：在连接循环或常驻 Worker 初始化时 `compile_pattern` 一次（或放入 `persistent_term`），后续成千上万次 `match_cp` / `split_all_cp` 复用同一个 `Cp`，消除每次调用构建搜索器的固定开销。

### 不适用场景（无需使用 `Cp`）
1. **短结构化协议头的单趟全字段解析**（如 <= 512 B 的 HTTP/1.x 请求行+首部解析）：直接用 `.cer` 原生 `while` + `buf[i]` 单趟寄存器状态机同时提取多个字段偏移更快，无需先 `match_cp` 找尾部再扫第二遍。
2. **每次模式动态变化且仅匹配一次**（如一次性临时子串查找）：直接调 `binary:find(subject, pattern)` 即可，避免一次性编译并注册自动机的额外成本。

## 导出函数

### `binary:length/1`

```cer
length(bytes: Binary): u64
```

返回字节数。

### `binary:is_empty/1`

```cer
is_empty(bytes: Binary): bool
```

判断是否为空。

### `binary:at/2`

```cer
at(bytes: Binary, index: u64): Option<u64>
```

按从零开始的偏移读取字节，越界返回 None。

### `binary:slice/3`

```cer
slice(bytes: Binary, start: u64, stop: u64): Option<Binary>
```

返回半开字节区间 [start, stop)，越界或倒序返回 None。

### `binary:concat/2`

```cer
concat(left: Binary, right: Binary): Result<Binary, String>
```

拼接两个 Binary，超出 codec 长度限额时报执行错误。

### `binary:concat_parts/1`

```cer
concat_parts(parts: Vec<Binary>): Result<Binary, String>
```

依次拼接多个 Binary。

### `binary:to_hex/1`

```cer
to_hex(bytes: Binary): String
```

编码为小写十六进制。

### `binary:from_hex/1`

```cer
from_hex(text: String): Result<Binary, String>
```

解码偶数个十六进制字符。

### `binary:to_utf8/1`

```cer
to_utf8(bytes: Binary): Result<String, String>
```

将 UTF-8 字节串解码为字符串。

### `binary:from_utf8/1`

```cer
from_utf8(text: String): Binary
```

获取字符串的 UTF-8 字节串。

### `binary:base64_encode/1`

```cer
base64_encode(bytes: Binary): String
```

使用标准字母表编码 Base64，末尾按需添加填充。

### `binary:base64_decode/1`

```cer
base64_decode(text: String): Result<Binary, String>
```

解码带标准填充的 Base64。非法字符、空白或错误的填充返回 Err。

### `binary:base64url_encode/1`

```cer
base64url_encode(bytes: Binary): String
```

使用 URL 安全字母表编码 Base64，省略填充。

### `binary:base64url_decode/1`

```cer
base64url_decode(text: String): Result<Binary, String>
```

解码无填充的 URL 安全 Base64。非法输入返回 Err。

### `binary:find/2`

```cer
find(bytes: Binary, pattern: Binary): Option<u64>
```

返回首次匹配的字节偏移。空模式匹配偏移 0。
若同一固定非空模式需在循环/请求处理中高频重复匹配，或需在大包体中同时匹配多个分隔符，请优先使用预编译 `Cp`（`compile_pattern` / `compile_patterns`）。

### `binary:starts_with/2`

```cer
starts_with(bytes: Binary, prefix: Binary): bool
```

按原始字节比较前缀。

### `binary:ends_with/2`

```cer
ends_with(bytes: Binary, suffix: Binary): bool
```

按原始字节比较后缀。

### `binary:matches/2`

```cer
matches(subject: Binary, pattern: Binary): Vec<{u64, u64}>
```

查找所有不重叠匹配的 `{偏移, 长度}`，对应 Erlang `binary:matches/2`。

### `binary:split/2`

```cer
split(subject: Binary, pattern: Binary): Vec<Binary>
```

按首个匹配切分二进制，对应 Erlang `binary:split/2`。

### `binary:split_all/2`

```cer
split_all(subject: Binary, pattern: Binary): Vec<Binary>
```

按所有匹配切分二进制，对应 Erlang `binary:split/3`（`global`）。

### `binary:replace/3`

```cer
replace(subject: Binary, pattern: Binary, replacement: Binary): Result<Binary, String>
```

替换首个匹配片段，对应 Erlang `binary:replace/3`。

### `binary:replace_all/3`

```cer
replace_all(subject: Binary, pattern: Binary, replacement: Binary): Result<Binary, String>
```

全局替换所有匹配片段，对应 Erlang `binary:replace/4`（`global`）。

### `binary:copy/2`

```cer
copy(subject: Binary, count: u64): Result<Binary, String>
```

重复拼接 `count` 份二进制（受配置化的 codec 字节预算约束），对应 Erlang `binary:copy/2`。

### `binary:part/3`

```cer
part(subject: Binary, pos: u64, length: u64): Option<Binary>
```

按 `{Pos, Len}` 切片（对应 Erlang `binary:part/3`），越界返回 `None`。

### `binary:first/1`

```cer
first(subject: Binary): Option<u64>
```

返回首字节，空字节串返回 `None`，对应 Erlang `binary:first/1`。

### `binary:last/1`

```cer
last(subject: Binary): Option<u64>
```

返回末字节，空字节串返回 `None`，对应 Erlang `binary:last/1`。

### `binary:longest_common_prefix/2`

```cer
longest_common_prefix(a: Binary, b: Binary): u64
```

返回两个二进制的最长公共前缀字节数，对应 Erlang `binary:longest_common_prefix/1`。

### `binary:longest_common_suffix/2`

```cer
longest_common_suffix(a: Binary, b: Binary): u64
```

返回两个二进制的最长公共后缀字节数，对应 Erlang `binary:longest_common_suffix/1`。

### `binary:integer_to_binary/1`

```cer
integer_to_binary(value: i64): Result<Binary, String>
```

将 i64 转为指定进制的 ASCII 数字，支持 2–36。 默认使用 10。

### `binary:integer_to_binary/2`

```cer
integer_to_binary(value: i64, base: u64): Result<Binary, String>
```

将 i64 转为指定进制的 ASCII 数字，支持 2–36。

### `binary:binary_to_integer/1`

```cer
binary_to_integer(value: Binary): Result<i64, String>
```

严格解析整个 ASCII 数字串，溢出或非法数字返回 Err。 默认使用 10。

### `binary:binary_to_integer/2`

```cer
binary_to_integer(value: Binary, base: u64): Result<i64, String>
```

严格解析整个 ASCII 数字串，溢出或非法数字返回 Err。

### `binary:encode_unsigned/1`

```cer
encode_unsigned(value: u64): Result<Binary, String>
```

以最短字节序列编码无符号整数，零编码为单字节零。 默认使用 'big'。

### `binary:encode_unsigned/2`

```cer
encode_unsigned(value: u64, order: atom): Result<Binary, String>
```

以最短字节序列编码无符号整数，零编码为单字节零。

### `binary:decode_unsigned/1`

```cer
decode_unsigned(value: Binary): Result<u64, String>
```

按字节序解析无符号整数，超出 u64 时返回 Err。 默认使用 'big'。

### `binary:decode_unsigned/2`

```cer
decode_unsigned(value: Binary, order: atom): Result<u64, String>
```

按字节序解析无符号整数，超出 u64 时返回 Err。

### `binary:match/2`

```cer
match(subject: Binary, pattern: Binary): Option<{u64, u64}>
```

返回首个非空模式的字节偏移和长度。空模式或未命中均返回 None。

### `binary:read_i64/4`

```cer
read_i64(bytes: Binary, offset: u64, bits: u64, little_endian: bool): i64
```

按字节偏移、位宽（8/16/32/64）和字节序读取有符号整数。

### `binary:compile_pattern/1`

```cer
compile_pattern(pattern: Binary): Result<Cp, String>
```

预编译单个非空二进制模式（对应 Erlang `binary:compile_pattern(Bin)`）。
空模式或超过 4096 字节上限时返回 `Err`。适合在初始化阶段或 `persistent_term` 中构建后跨请求高频复用。

### `binary:compile_patterns/1`

```cer
compile_patterns(patterns: Vec<Binary>): Result<Cp, String>
```

预编译多个非空二进制模式为单个稠密 Aho-Corasick 自动机（对应 Erlang `binary:compile_pattern([Bin1, Bin2, ...])`）。
支持 1..=256 个非空模式（总字节数 <= 4096），任一模式为空或列表为空返回 `Err`。
适合同时按 `[<<"\r\n">>, <<"\n">>]` 切分流文本、多关键字嗅探或单趟多词脱敏替换。

### `binary:match_cp/2`

```cer
match_cp(subject: Binary, cp: Cp): Option<{u64, u64}>
```

使用预编译模式 `cp` 查找首个匹配的 `{起始字节偏移, 匹配字节长度}`（对应 Erlang `binary:match(Subject, CP)`）。
多模式下保证返回最左起始匹配；同一起始偏移命中多个模式时返回最长匹配。

### `binary:match_cp/4`

```cer
match_cp(subject: Binary, cp: Cp, pos: u64, length: u64): Option<{u64, u64}>
```

在 `subject[pos .. pos + length]` 指定区间内原地查找首个匹配的全局 `{起始偏移, 匹配长度}`（零子切片分配，对应 Erlang `binary:match(Subject, CP, [{scope, {Pos, Len}}])`）。
若 `pos` 或 `length` 越界则返回 `None`，适合在大缓冲区上按游标增量推进扫描而不产生中间切片。

### `binary:find_cp/2`

```cer
find_cp(subject: Binary, cp: Cp): Option<u64>
```

使用预编译模式 `cp` 查找首个匹配的起始字节偏移（`find/2` 的预编译加速版本）。

### `binary:matches_cp/2`

```cer
matches_cp(subject: Binary, cp: Cp): Vec<{u64, u64}>
```

使用预编译模式 `cp` 查找所有不重叠匹配的 `{起始偏移, 匹配长度}`（对应 Erlang `binary:matches(Subject, CP)`）。

### `binary:matches_cp/4`

```cer
matches_cp(subject: Binary, cp: Cp, pos: u64, length: u64): Vec<{u64, u64}>
```

在 `subject[pos .. pos + length]` 区间内查找所有不重叠匹配的全局 `{起始偏移, 匹配长度}`（对应 Erlang `binary:matches(Subject, CP, [{scope, {Pos, Len}}])`）。

### `binary:split_cp/2`

```cer
split_cp(subject: Binary, cp: Cp): Vec<Binary>
```

使用预编译模式 `cp` 按首个匹配将 `subject` 切分为零拷贝子切片（对应 Erlang `binary:split(Subject, CP)`）。

### `binary:split_all_cp/2`

```cer
split_all_cp(subject: Binary, cp: Cp): Vec<Binary>
```

使用预编译模式 `cp` 按所有不重叠匹配将 `subject` 全局切分为零拷贝子切片（对应 Erlang `binary:split(Subject, CP, [global])`）。
典型场景：传入 `compile_patterns([<<"\r\n">>, <<"\n">>])` 单趟切分混合换行符大文件或日志块。

### `binary:replace_cp/3`

```cer
replace_cp(subject: Binary, cp: Cp, replacement: Binary): Result<Binary, String>
```

使用预编译模式 `cp` 替换首个匹配片段（对应 Erlang `binary:replace(Subject, CP, Replacement)`）。

### `binary:replace_all_cp/3`

```cer
replace_all_cp(subject: Binary, cp: Cp, replacement: Binary): Result<Binary, String>
```

使用预编译模式 `cp` 单趟全局替换所有不重叠匹配片段（对应 Erlang `binary:replace(Subject, CP, Replacement, [global])`）。

### `binary:find_from/3`

```cer
find_from(bytes: Binary, pattern: Binary, start: u64): Option<u64>
```

从字节偏移 `start` 起在 `bytes[start..]` 中原地执行 SIMD 子串搜索，返回命中处的全局字节偏移（零子切片分配）。
若 `start > len(bytes)` 返回 `None`；空模式且 `start <= len(bytes)` 时返回 `Some(start)`。

### `binary:xor_mask4/2`

```cer
xor_mask4(bytes: Binary, mask_be32: u64): Result<Binary, String>
```

按网络字节序 32-bit 周期掩码（`mask_be32` 低 32 位对应 `[m0, m1, m2, m3]`）对整个 `bytes` 执行 64-bit / SIMD 批量异或（如 RFC 6455 WebSocket 帧掩码与解掩码）。
当 `mask_be32` 低 32 位为 `0` 或 `bytes` 为空时直接零拷贝返回视图；否则仅执行单次连续缓冲分配。

### `binary:hpack_huffman_encode/1`

```cer
hpack_huffman_encode(raw: Binary): Result<Binary, String>
```

使用 RFC 7541 / RFC 9204（HTTP/2 HPACK 与 HTTP/3 QPACK 通用静态表）规范 Huffman 编码字节串，自动填充高位全 1 EOS 补齐位。

### `binary:hpack_huffman_decode/1`

```cer
hpack_huffman_decode(wire: Binary): Result<Binary, String>
```

使用 4-bit 半字节状态表高速解码 RFC 7541 / RFC 9204 规范 Huffman 字节串，严格校验 Section 5.2 EOS 与 `<= 7` 位全 1 补齐规则。
