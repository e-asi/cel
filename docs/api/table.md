# 模块 `table`

[DEPRECATED 通用别名] 当前运行域的分片共享表。支持版本化条件更新、独立读取快照和批量操作。
通用内存表请优先使用规范模块 `ets`（见 `docs/api/erlang-stdlib-alignment.md`）；本模块保留用于底层版本化 CAS 与批量二进制表特化场景。

多个本地 Actor 可以使用同一个表句柄读写缓存、路由或配置。表的分片允许并发读，更新按键定位到对应分片。新增、删除或改变记录长度还会更新全表配额。等长覆盖和已有计数器的加减使用分片内修改。表及其记录由宿主管理。

## 键和值

底层键和值都是 `Binary`，按字节比较键。固定键可写成 `<<1, 2>>`，文本键可用 `binary:from_utf8("routes")` 构造。`key(term)` 将任意 Term 变体编码成带类型标签的键，编码结果限 4,096 字节。例如，`U8(1)`、`UInt(1)` 和 `Int(1)` 对应三个不同的键。Map 用作键时，键值对的插入顺序也参与字节比较。频繁查询同一个复合键时，可以保留编码结果。原始字节键与编码键共用命名空间。

`put_term(table,key,value)` 在写入前编码 Term。`get_term(table,key)` 返回 `Result<Option<term::Term>,String>`。有业务 atom 或 atom Map 键时，使用 `get_term_with_atoms(table,key,allowed)`。字节行可存放应用自定义的结构体编码。一次读取先在分片读锁内取得记录的不可变引用，再在锁外复制返回的字节。修改返回的值后可用版本号决定是否写回。[Term 编解码](term.md)

## 操作

所有函数返回 `Result<…, String>`。下表列出成功值。

| 调用 | 成功值及原子范围 |
| --- | --- |
| `new(max_entries,max_bytes)`、`close(table)` | 创建者获得本域 `u64` 句柄。创建者关闭返回 true，重复关闭返回 false，其他 Actor 关闭有效表返回 Err。创建 Actor 退出也会使别名失效。 |
| `get(table,key)`、`get_versioned(table,key)` | 缺失返回 None。命中返回 Some(bytes) 或 Some({version,bytes})，版本和值来自同一次读取。空 Binary 是合法值。 |
| `put(table,key,value)`、`put_if_absent(table,key,value)` | 单键插入或替换，成功返回 true。条件插入在键已存在时返回 false。单键配额错误会保留旧记录。 |
| `compare_exchange(table,key,version,value)` | 单键版本匹配时替换并返回 true。缺失或版本不匹配返回 false。版本用于同一张表的同一个键，删除再插入会产生新版本。 |
| `remove(table,key)`、`remove_if_version(table,key,version)` | 返回是否实际删除。 |
| `init_counter(table,key,initial)`、`get_counter(table,key)` | 键缺失时初始化为大端 8 字节 i64，已存在返回 false。读取返回 Option<i64>。 |
| `update_counter(table,key,delta)` | 对已有的 8 字节大端 i64 做单键原子加法，返回新值。键缺失、长度不符或溢出时返回 Err。 |
| `get_many(table,keys)` | 按输入顺序返回 Vec<Option<Binary>>。重复键逐次读取，其他 Actor 可以在两次读取之间写入。 |
| `put_many(table,keys,values)` | 两个向量必须等长。先校验整批输入，再按顺序逐键写入。遇到表配额时返回已写入的前缀长度，调用者可从该位置续写。 |

```cer
fn main() -> Result<i64, String> {
    table = table:new(1024, 1048576)?;
    key = binary:from_utf8("requests");
    table:init_counter(table, clone(key), 0)?;
    total = table:update_counter(table, key, 3)?;
    table:close(table)?;
    return Ok(total);
}
```

## 限额和生命周期

无参数 new() 创建按需增长的表。需要显式配额时使用 new(max_entries,max_bytes)。各表分别配置容量，无参数建表按实际用量计入统计。字节配额计算键和值的长度，哈希桶、版本和分配器开销另计。资源槽及可表示值受运行域和运行条件约束。批量读取返回输入位置对应的快照，批量写入可在触及表配额时部分完成。

持有句柄的最后一个变量离开作用域时，表仍归创建 Actor 所有。表行只保存字节，不会为编码进去的整数句柄维持任何资源的生命期。当前接口供同一运行域使用，表由创建者负责关闭。单键接口提供独立的原子操作，批量操作不提供整表快照或跨键事务。[Actor 数据所有权与回收](../language/Actor数据所有权与回收.md)

关闭或创建者退出时，宿主先使句柄失效。小表可直接释放，大表交给同域的后台线程释放，Actor 可以先处理后续消息。已分配的桶也计入大小，因此一张曾经很大、后来删空的表仍可在后台释放。创建者一次退出时，如果遗留超过 64 张表、已分配桶的容量总和超过 1,024，或键值合计超过 1 MiB，整批会交给后台线程。表占用的域配额在存储交还分配器后归还。如果同域的资源句柄均已占满，申请新句柄需等待回收。服务关闭会等待后台释放完成。

## 导出函数

### `table:new/0`

```cer
new(): Result<u64, String>
```

创建按需增长的表，容量由可用内存决定。

### `table:new/2`

```cer
new(max_entries: u64, max_bytes: u64): Result<u64, String>
```

创建当前 Actor 拥有的分片表。容量按调用者显式指定的条数和键值字节数执行。

### `table:close/1`

```cer
close(table: u64): Result<bool, String>
```

创建者关闭表并使别名失效。大表在后台释放存储后归还配额，重复关闭返回 false。

### `table:get/2`

```cer
get(table: u64, key: Binary): Result<Option<Binary>, String>
```

读取独立字节快照。缺少该键返回 None。

### `table:get_versioned/2`

```cer
get_versioned(table: u64, key: Binary): Result<Option<{u64, Binary}>, String>
```

一次读取同一条目的版本号和字节快照。

### `table:put/3`

```cer
put(table: u64, key: Binary, value: Binary): Result<bool, String>
```

插入或替换一个键，成功返回 true。

### `table:put_if_absent/3`

```cer
put_if_absent(table: u64, key: Binary, value: Binary): Result<bool, String>
```

仅在键不存在时插入，已存在返回 false。

### `table:compare_exchange/4`

```cer
compare_exchange(table: u64, key: Binary, version: u64, value: Binary): Result<bool, String>
```

版本匹配时替换。键不存在或版本已变返回 false。

### `table:remove/2`

```cer
remove(table: u64, key: Binary): Result<bool, String>
```

删除一个键，返回是否删除了记录。

### `table:remove_if_version/3`

```cer
remove_if_version(table: u64, key: Binary, version: u64): Result<bool, String>
```

仅删除该版本的记录。

### `table:init_counter/3`

```cer
init_counter(table: u64, key: Binary, initial: i64): Result<bool, String>
```

若键不存在则创建 i64 计数器并返回 true，已有的记录保持原样。

### `table:get_counter/2`

```cer
get_counter(table: u64, key: Binary): Result<Option<i64>, String>
```

读取有符号计数值，键缺失时返回 None。

### `table:update_counter/3`

```cer
update_counter(table: u64, key: Binary, delta: i64): Result<i64, String>
```

原子累加已有的 8 字节大端 i64，返回新值。缺失、长度错误和溢出返回 Err。

### `table:get_many/2`

```cer
get_many(table: u64, keys: Vec<Binary>): Result<Vec<Option<Binary>>, String>
```

按输入顺序返回各键的独立快照。

### `table:put_many/3`

```cer
put_many(table: u64, keys: Vec<Binary>, values: Vec<Binary>): Result<u64, String>
```

按顺序写入，返回已写入的前缀长度。触及表配额时停止。

### `table:key/1`

```cer
key(value: term::Term): Result<Binary, String>
```

将任意 Term 变体编码为二进制键。键比较按 UCT 字节，包括类型标签和 Map 插入顺序。

### `table:put_term/3`

```cer
put_term(table: u64, key: Binary, value: term::Term): Result<bool, String>
```

编码完整 Term，成功后一次替换目标条目。

### `table:get_term/2`

```cer
get_term(table: u64, key: Binary): Result<Option<term::Term>, String>
```

读取并还原 Term，使用标准解码器的默认 atom 集合。

### `table:get_term_with_atoms/3`

```cer
get_term_with_atoms(table: u64, key: Binary, allowed: Vec<atom>): Result<Option<term::Term>, String>
```

读取包含业务 atom 的 Term。allowed 列出额外允许的 atom。

### `table:size/1`

```cer
size(table: u64): Result<u64, String>
```

返回当前表内条目数量。

### `table:used_bytes/1`

```cer
used_bytes(table: u64): Result<u64, String>
```

返回当前表已占用的逻辑键值字节数。

### `table:clear/1`

```cer
clear(table: u64): Result<u64, String>
```

清空全表并返回删除的条目数量。

### `table:scan/3`

```cer
scan(table: u64, cursor: u64, limit: u64): Result<{u64, Vec<{Binary, Binary}>}, String>
```

有界分片游标扫描。cursor=0 表示从头开始；返回的新 cursor=0 表示扫描结束。

### `table:set_access/2`

```cer
set_access(table: u64, mode: String): Result<bool, String>
```

设置访问权限："public"、"protected" 或 "private"（仅创建者可修改）。

### `table:register_name/2`

```cer
register_name(table: u64, name: String): Result<bool, String>
```

为表注册域内唯一名称（1..=128 字节）。名称已被占用返回 false。

### `table:lookup_name/1`

```cer
lookup_name(name: String): Result<Option<u64>, String>
```

按名称查找同域已注册的 set 表句柄。

### `table:self_id/0`

```cer
self_id(): Result<u64, String>
```

返回当前 Actor 的域内所有者 ID（同时登记为可接收表移交/继承的活跃 Actor）。

### `table:owner_id/1`

```cer
owner_id(table: u64): Result<u64, String>
```

返回当前表的所有者 Actor ID。

### `table:set_heir/2`

```cer
set_heir(table: u64, heir: u64): Result<bool, String>
```

设置继承 Actor（ETS `heir`）。创建者退出时表将自动移交给该继承者；传入 0 可清除继承者。

### `table:give_away/2`

```cer
give_away(table: u64, new_owner: u64): Result<bool, String>
```

立即将表的所有权移交给同域另一活跃 Actor（ETS `give_away`）。

### `table:memory_stats/0`

```cer
memory_stats(): Result<{u64, u64, u64, u64}, String>
```

MEM-16: 返回当前运行域共享表内存归因 `{table_count, live_entries, live_bytes, reserved_bytes}`。

### `table:put_str/3`

```cer
put_str(table: u64, key: String, value: String): Result<bool, String>
```

类型化便捷接口：按 String 键写入 String 值（UTF-8 自动编解码）。

### `table:get_str/2`

```cer
get_str(table: u64, key: String): Result<Option<String>, String>
```

类型化便捷接口：按 String 键读取 String 值。

### `table:remove_str/2`

```cer
remove_str(table: u64, key: String): Result<bool, String>
```

类型化便捷接口：按 String 键删除条目。

### `table:put_u64/3`

```cer
put_u64(table: u64, key: String, value: u64): Result<bool, String>
```

类型化便捷接口：按 String 键写入大端 8 字节 u64 值。

### `table:get_u64/2`

```cer
get_u64(table: u64, key: String): Result<Option<u64>, String>
```

类型化便捷接口：按 String 键读取大端 8 字节 u64 值。

### `table:put_i64/3`

```cer
put_i64(table: u64, key: String, value: i64): Result<bool, String>
```

类型化便捷接口：按 String 键写入大端 8 字节 i64 值。

### `table:get_i64/2`

```cer
get_i64(table: u64, key: String): Result<Option<i64>, String>
```

类型化便捷接口：按 String 键读取大端 8 字节 i64 值。

### `table:put_bool/3`

```cer
put_bool(table: u64, key: String, value: bool): Result<bool, String>
```

类型化便捷接口：按 String 键写入 1 字节 bool 值。

### `table:get_bool/2`

```cer
get_bool(table: u64, key: String): Result<Option<bool>, String>
```

类型化便捷接口：按 String 键读取 1 字节 bool 值。

### `table:put_u64_by_u64/3`

```cer
put_u64_by_u64(table: u64, key: u64, value: u64): Result<bool, String>
```

类型化便捷接口：按大端 8 字节 u64 键写入 u64 值（走 JIT 融合快路径）。

### `table:get_u64_by_u64/2`

```cer
get_u64_by_u64(table: u64, key: u64): Result<Option<u64>, String>
```

类型化便捷接口：按大端 8 字节 u64 键读取 u64 值（走 JIT 融合快路径）。

### `table:put_str_by_u64/3`

```cer
put_str_by_u64(table: u64, key: u64, value: String): Result<bool, String>
```

类型化便捷接口：按大端 8 字节 u64 键写入 String 值。

### `table:get_str_by_u64/2`

```cer
get_str_by_u64(table: u64, key: u64): Result<Option<String>, String>
```

类型化便捷接口：按大端 8 字节 u64 键读取 String 值。

### `table:remove_u64/2`

```cer
remove_u64(table: u64, key: u64): Result<bool, String>
```

类型化便捷接口：按大端 8 字节 u64 键删除条目。
