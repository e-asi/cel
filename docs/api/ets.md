# 模块 `ets`

对齐 Erlang ETS 的四类进程共享行表（`set` / `ordered_set` / `bag` / `duplicate_bag`）。

整行存储完整的 `struct` 或 `tuple` 对象（主键位于行内），支持复合元组主键、动态 `Term` 列、
编译期字段下标 `#StructType.field`、同键无写锁原子计数与标量列更新，以及分片内就地过滤下推。

## 导出类型

### `struct VersionedRow`

```cer
struct VersionedRow { version: u64, row: Term }
```

`lookup_versioned_row/2` 的类型化返回行：显式拆出单调版本号与整行 `Term`。

### `struct SelectPage`

```cer
struct SelectPage { rows: Vec<Term>, continuation: Option<u64> }
```

`select_page/4` 的分页返回结果：`continuation` 为 `None` 表示已扫描完表。

### `struct Info`

```cer
struct Info { size: u64, used_bytes: u64, owner: u64 }
```

行数、负载字节和表主。三个读数分别读取，并发写入时可能来自不同瞬间。

### `struct Continuation`

```cer
struct Continuation { table: u64, filter: String, limit: u64, position: u64 }
```

公开的 ets:select 调用与 select_rows 同义，select 在 Cel 表达式中也用于异步等待。
当前查询的过滤条件、每页上限和下一页位置。游标属于原表。

### `struct Page`

```cer
struct Page { rows: Vec<Term>, next: Option<Continuation> }
```

匹配行和可选后续查询。

## 导出函数

### `ets:new/3`

```cer
new(kind: String, schema: String, keypos: u64): Result<u64, String>
```

按类型（`set`/`ordered_set`/`bag`/`duplicate_bag`）、列模式和 0-based 主键列下标建表。

### `ets:new_set/2`

```cer
new_set(schema: String, keypos: u64): Result<u64, String>
```

创建无界 `EtsSet` 分片哈希行表。

### `ets:new_ordered_set/2`

```cer
new_ordered_set(schema: String, keypos: u64): Result<u64, String>
```

创建无界 `EtsOrderedSet` 分区有序行表。

### `ets:new_bag/2`

```cer
new_bag(schema: String, keypos: u64): Result<u64, String>
```

创建无界 `EtsBag` 同键去重行表。

### `ets:new_duplicate_bag/2`

```cer
new_duplicate_bag(schema: String, keypos: u64): Result<u64, String>
```

创建无界 `EtsDuplicateBag` 允许重复行表。

### `ets:new_tuple_key/3`

```cer
new_tuple_key(kind: String, schema: String, key_cols: Vec<u64>): Result<u64, String>
```

创建支持复合元组主键的 ETS 行表。

### `ets:close/1`

```cer
close(table: u64): Result<bool, String>
```

由所有者关闭表，使原句柄和已登记的名称失效。

### `ets:len/1`

```cer
len(table: u64): Result<u64, String>
```

返回表中的记录条数。

### `ets:used_bytes/1`

```cer
used_bytes(table: u64): Result<u64, String>
```

返回表为数据负载记账的逻辑字节数。

### `ets:clear/1`

```cer
clear(table: u64): Result<u64, String>
```

删除表内所有条目，返回实际删除的数量，表句柄仍然有效。

### `ets:delete_all_objects/1`

```cer
delete_all_objects(table: u64): Result<u64, String>
```

删除表中全部记录并返回删除条数，保留表本身。

### `ets:set_access/2`

```cer
set_access(table: u64, mode: String): Result<bool, String>
```

由所有者设置表的访问模式，可取 public、protected 或 private。

### `ets:register_name/2`

```cer
register_name(table: u64, name: String): Result<bool, String>
```

为表登记域内名称。名称已被占用时返回 false。

### `ets:whereis/1`

```cer
whereis(name: String): Result<Option<u64>, String>
```

按名称查找当前运行域的 ETS 表，未登记时返回 None。

### `ets:self_id/0`

```cer
self_id(): Result<u64, String>
```

返回当前 Actor 的域内所有者 ID，可用于表的继承与移交。

### `ets:owner_id/1`

```cer
owner_id(table: u64): Result<u64, String>
```

返回当前拥有此表的 Actor ID。

### `ets:set_heir/2`

```cer
set_heir(table: u64, heir: u64): Result<bool, String>
```

指定所有者退出时接管表的 Actor，传入 0 可清除继承者。

### `ets:give_away/2`

```cer
give_away(table: u64, new_owner: u64): Result<bool, String>
```

将所有权立即移交给同一运行域内的另一活跃 Actor。

### `ets:safe_fixtable/2`

```cer
safe_fixtable(table: u64, fix: bool): Result<bool, String>
```

传入 true 固定表以便遍历，传入 false 解除固定。固定期间仍可发生并发更新。

### `ets:insert/2`

```cer
insert(table: u64, object: Term): Result<bool, String>
```

按建表时的行模式插入完整记录。相同主键的覆盖、去重或重复保留行为取决于表种类。

### `ets:insert_new/2`

```cer
insert_new(table: u64, object: Term): Result<bool, String>
```

只在主键尚不存在时插入完整记录，键已存在时返回 false。

### `ets:insert_many/2`

```cer
insert_many(table: u64, objects: Vec<Term>): Result<u64, String>
```

按输入顺序插入一组符合行模式的记录，返回底层计入的插入条数。

### `ets:lookup/2`

```cer
lookup(table: u64, key: Term): Result<Option<Term>, String>
```

按主键读取行。单值表返回一行，多值表返回同键记录组成的动态列表。

### `ets:lookup_versioned/2`

```cer
lookup_versioned(table: u64, key: Term): Result<Option<Term>, String>
```

按主键读取版本号和记录，包装为动态 Term，未找到时返回 None。

### `ets:lookup_versioned_row/2`

```cer
lookup_versioned_row(table: u64, key: Term): Result<Option<VersionedRow>, String>
```

按主键读取带版本号的 VersionedRow，在字段 version 和 row 中分别取得版本与完整行。

### `ets:lookup_element/3`

```cer
lookup_element(table: u64, key: Term, col: u64): Result<Option<Term>, String>
```

读取指定主键行的第 col 列，列下标从零开始。

### `ets:member/2`

```cer
member(table: u64, key: Term): Result<bool, String>
```

判断表中是否存在指定主键。

### `ets:count/2`

```cer
count(table: u64, key: Term): Result<u64, String>
```

统计指定主键对应的记录条数。

### `ets:update_element/4`

```cer
update_element(table: u64, key: Term, col: u64, value: Term): Result<bool, String>
```

按主键更新指定的非主键列，列下标从零开始，值须符合该列的类型。

### `ets:update_counter/4`

```cer
update_counter(table: u64, key: Term, col: u64, delta: i64): Result<i64, String>
```

对整型计数列原子加上有符号增量 delta，返回更新后的值。

### `ets:update_counter_capped/6`

```cer
update_counter_capped(table: u64, key: Term, col: u64, delta: i64, threshold: i64, set_value: i64): Result<i64, String>
```

原子更新计数列，沿增量方向越过 threshold 时写入 set_value，返回最终值。

### `ets:update_counter_default/5`

```cer
update_counter_default(table: u64, key: Term, col: u64, delta: i64, default_row: Term): Result<i64, String>
```

更新整型计数列，主键不存在时先用 default_row 建立记录，再累加 delta。

### `ets:compare_exchange/3`

```cer
compare_exchange(table: u64, version: u64, object: Term): Result<bool, String>
```

仅当主键对应行的版本匹配时替换整行，返回是否替换成功。

### `ets:take/2`

```cer
take(table: u64, key: Term): Result<Option<Term>, String>
```

按主键原子取出并删除记录，返回被取出的行或同键行集合。

### `ets:delete/2`

```cer
delete(table: u64, key: Term): Result<bool, String>
```

按主键删除记录，返回是否有记录被删除。

### `ets:delete_object/2`

```cer
delete_object(table: u64, object: Term): Result<bool, String>
```

仅删除与所给完整行相等的记录，返回是否匹配并删除。

### `ets:first/1`

```cer
first(table: u64): Result<Option<Term>, String>
```

返回有序表中主键最小的完整行，空表返回 None。

### `ets:last/1`

```cer
last(table: u64): Result<Option<Term>, String>
```

返回有序表中主键最大的完整行，空表返回 None。

### `ets:next/2`

```cer
next(table: u64, key: Term): Result<Option<Term>, String>
```

在有序表中返回主键严格大于 key 的下一行，已无后继时返回 None。

### `ets:prev/2`

```cer
prev(table: u64, key: Term): Result<Option<Term>, String>
```

在有序表中返回主键严格小于 key 的上一行，已无前驱时返回 None。

### `ets:range/4`

```cer
range(table: u64, from: Term, to: Term, limit: u64): Result<Vec<Term>, String>
```

按主键升序读取闭区间 [from, to] 内的完整行，最多返回 limit 行。

### `ets:remove_range/3`

```cer
remove_range(table: u64, from: Term, to: Term): Result<u64, String>
```

删除有序表中主键落在闭区间 [from, to] 的行，返回删除数。

### `ets:tab2list/1`

```cer
tab2list(table: u64): Result<Vec<Term>, String>
```

将表中全部记录收集为 Term 向量。

### `ets:insert_u64_4/5`

```cer
insert_u64_4(table: u64, c0: u64, c1: u64, c2: u64, c3: u64): Result<bool, String>
```

JIT 寄存器直通快速路径（`u64` 主键，零 `Term` 装箱）。

### `ets:lookup_element_u64/3`

```cer
lookup_element_u64(table: u64, key: u64, col: u64): Result<Option<u64>, String>
```

用 u64 主键读取零基下标 col 指定的 u64 标量列，缺键返回 None。

### `ets:update_counter_u64/4`

```cer
update_counter_u64(table: u64, key: u64, col: u64, delta: i64): Result<i64, String>
```

用 u64 主键定位计数列，原子加上有符号 delta 并返回更新值。

### `ets:update_element_u64/4`

```cer
update_element_u64(table: u64, key: u64, col: u64, value: u64): Result<bool, String>
```

用 u64 主键定位非主键标量列，直接写入 u64 值。

### `ets:member_u64/2`

```cer
member_u64(table: u64, key: u64): Result<bool, String>
```

通过 u64 主键直接查询记录是否存在。

### `ets:delete_u64/2`

```cer
delete_u64(table: u64, key: u64): Result<bool, String>
```

按 u64 主键删除记录，返回是否发生删除。

### `ets:select_filter/3`

```cer
select_filter(table: u64, filter: String, limit: u64): Result<Vec<Term>, String>
```

下推过滤表达式在分片读锁内就地匹配。

### `ets:select_page/4`

```cer
select_page(table: u64, filter: String, limit: u64, cursor: u64): Result<SelectPage, String>
```

从 cursor 开始按过滤表达式取至多 limit 行，返回匹配行和可选的后续游标。

### `ets:select_count_filter/2`

```cer
select_count_filter(table: u64, filter: String): Result<u64, String>
```

统计完整行中满足过滤表达式的记录数。

### `ets:select_delete_filter/2`

```cer
select_delete_filter(table: u64, filter: String): Result<u64, String>
```

删除满足过滤表达式的行并返回删除条数。

### `ets:foldl/3`

```cer
foldl<A>(table: u64, initial: A, f: Fn<A, Term, A>): Result<A, String>
```

按分片游标流式累加全部行，免除 tab2list 全表一次性物化。表关闭或无权读取时返回 Err。

### `ets:foldr/3`

```cer
foldr<A>(table: u64, initial: A, f: Fn<A, Term, A>): Result<A, String>
```

反向遍历表中全部行，空表返回 initial。小表走单页流式，大表按分页逆序归约。

### `ets:info/1`

```cer
info(table: u64): Result<Info, String>
```

获取表的基本信息，遵循现有表访问权限。

### `ets:info/2`

```cer
info(table: u64, item: atom): Result<u64, String>
```

单独读取 size、used_bytes 或 owner，未知项目返回 Err。字节数使用 Cel 的统计单位。

### `ets:select_rows/2`

```cer
select_rows(table: u64, filter: String): Result<Vec<Term>, String>
```

按 Cel 行过滤表达式返回所有匹配行。* 匹配任意行，列条件使用已有 select_filter 语法。

### `ets:select_rows/3`

```cer
select_rows(table: u64, filter: String, limit: u64): Result<Page, String>
```

读取第一页。limit 为零返回 Err。

### `ets:select_rows/1`

```cer
select_rows(cursor: Continuation): Result<Page, String>
```

继续读取同一查询。扫描期间的并发更新采用底层 select_page 的可见性。

### `ets:match_object/2`

```cer
match_object(table: u64, pattern: Term): Result<Vec<Term>, String>
```

在动态元组、列表与 Map 中递归匹配。'_' 匹配任意值，'$0'、'$1' 等变量的重复出现要求值相同。
Map 模式只要求列出的键存在。按分片游标流式扫描，仅收集匹配行。

### `ets:matches_object/2`

```cer
matches_object(pattern: Term, value: Term): Result<bool, String>
```

判断一个动态值是否满足 match_object 的模式。

### `ets:is_match_variable/1`

```cer
is_match_variable(name: atom): bool
```

OTP 的变量名是 $ 加规范十进制数字。$0 是变量，$01 是普通 atom。

### `ets:bind_object/3`

```cer
bind_object(pattern: Term, value: Term, bindings: Map<atom, Term>): Result<Option<Map<atom, Term>>, String>
```

递归匹配动态值并直接在竞技场槽上以 term:eq 判等，零序列化开销。

### `ets:bind_sequence/3`

```cer
bind_sequence(items: Vec<Heap<Term>>, value: Term, bindings: Map<atom, Term>): Result<Option<Map<atom, Term>>, String>
```

按字段顺序传递同一组变量绑定，遇到不匹配立即停止。
