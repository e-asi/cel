# 模块 `lists`

仿 Erlang `lists` 的纯 `.cer` 序列操作模块（100% 走 Cranelift JIT）。

## 导出函数

### `lists:reverse/1`

```cer
reverse<T>(xs: Vec<T>): Vec<T>
```

反转序列，对应 Erlang `lists:reverse/1`。

### `lists:append/2`

```cer
append<T>(a: Vec<T>, b: Vec<T>): Vec<T>
```

拼接两个序列，对应 Erlang `lists:append/2`。

### `lists:concat/1`

```cer
concat<T>(xss: Vec<Vec<T>>): Vec<T>
```

展平一层嵌套序列，对应 Erlang `lists:concat/1` / `lists:append/1`。

### `lists:member/2`

```cer
member<T>(xs: Vec<T>, elem: T): bool
```

判断元素是否存在于序列中，对应 Erlang `lists:member/2`。

### `lists:nth/2`

```cer
nth<T>(xs: Vec<T>, n: u64): Option<T>
```

按 1 基下标读取元素，越界返回 `None`，对应 Erlang `lists:nth/2`。

### `lists:nthtail/2`

```cer
nthtail<T>(xs: Vec<T>, n: u64): Vec<T>
```

跳过前 `n` 个元素返回剩余尾部（O(1) `VecStorage::Shared` 切片），对应 Erlang `lists:nthtail/2`。

### `lists:sublist/3`

```cer
sublist<T>(xs: Vec<T>, start: u64, count: u64): Vec<T>
```

从 1 基偏移 `start` 开始截取最多 `count` 个元素（O(1) `VecStorage::Shared` 切片），对应 Erlang `lists:sublist/3`。

### `lists:last/1`

```cer
last<T>(xs: Vec<T>): Option<T>
```

返回最后一个元素，空序列返回 `None`，对应 Erlang `lists:last/1`。

### `lists:droplast/1`

```cer
droplast<T>(xs: Vec<T>): Vec<T>
```

去掉最后一个元素，对应 Erlang `lists:droplast/1`。

### `lists:duplicate/2`

```cer
duplicate<T>(n: u64, elem: T): Vec<T>
```

重复生成 `n` 个相同元素，对应 Erlang `lists:duplicate/2`。

### `lists:seq/2`

```cer
seq(from: i64, to: i64): Vec<i64>
```

生成闭区间 `[from, to]` 的递增整数序列，对应 Erlang `lists:seq/2`。

### `lists:seq_step/3`

```cer
seq_step(from: i64, to: i64, incr: i64): Vec<i64>
```

按步长 `incr` 生成整数序列，对应 Erlang `lists:seq/3`。

### `lists:sum/1`

```cer
sum(xs: Vec<i64>): i64
```

对整数序列求和，对应 Erlang `lists:sum/1`。

### `lists:max/1`

```cer
max<T>(xs: Vec<T>): Option<T>
```

返回序列中的最大值，空序列返回 `None`，对应 Erlang `lists:max/1`。

### `lists:min/1`

```cer
min<T>(xs: Vec<T>): Option<T>
```

返回序列中的最小值，空序列返回 `None`，对应 Erlang `lists:min/1`。

### `lists:delete/2`

```cer
delete<T>(xs: Vec<T>, elem: T): Vec<T>
```

删除首次出现的匹配元素，对应 Erlang `lists:delete/2`。

### `lists:zip/2`

```cer
zip<A, B>(a: Vec<A>, b: Vec<B>): Vec<{A, B}>
```

将两个等长序列压缩为二元组序列，对应 Erlang `lists:zip/2`。

### `lists:unzip/1`

```cer
unzip<A, B>(pairs: Vec<{A, B}>): {Vec<A>, Vec<B>}
```

将二元组序列拆分为两个序列，对应 Erlang `lists:unzip/1`。

### `lists:sort/1`

```cer
sort<T>(xs: Vec<T>): Vec<T>
```

升序排序（稳定排序），对应 Erlang `lists:sort/1`。

### `lists:usort/1`

```cer
usort<T>(xs: Vec<T>): Vec<T>
```

升序排序并去重，对应 Erlang `lists:usort/1`。

### `lists:uniq_hash/1`

```cer
uniq_hash<T>(xs: Vec<T>): Vec<T>
```

O(N) 哈希去重特化入口（由单态化器对所有合法 Map 键类型自动路由至此）。

### `lists:uniq/1`

```cer
uniq<T>(xs: Vec<T>): Vec<T>
```

保持首次出现顺序去重，对应 Erlang `lists:uniq/1`。

### `lists:enumerate/1`

```cer
enumerate<T>(xs: Vec<T>): Vec<{u64, T}>
```

为每个元素附带 1 基序号，对应 Erlang `lists:enumerate/1`。

### `lists:join/2`

```cer
join<T>(xs: Vec<T>, sep: T): Vec<T>
```

在相邻元素之间插入分隔元素 `sep`，对应 Erlang `lists:join/2`。

### `lists:split/2`

```cer
split<T>(xs: Vec<T>, n: u64): {Vec<T>, Vec<T>}
```

在位置 `n` 切分序列为 `{前n个, 剩余}`（O(1) `VecStorage::Shared` 共享切片），对应 Erlang `lists:split/2`。

### `lists:prefix/2`

```cer
prefix<T>(xs: Vec<T>, pref: Vec<T>): bool
```

判断 `pref` 是否为 `xs` 的前缀，对应 Erlang `lists:prefix/2`。

### `lists:suffix/2`

```cer
suffix<T>(xs: Vec<T>, suff: Vec<T>): bool
```

判断 `suff` 是否为 `xs` 的后缀，对应 Erlang `lists:suffix/2`。

### `lists:keyfind/2`

```cer
keyfind<K, V>(list: Vec<{K, V}>, key: K): Option<{K, V}>
```

按键查找二元组列表中首个匹配条目，对应 Erlang `lists:keyfind/3`（键在第 1 位）。

### `lists:keymember/2`

```cer
keymember<K, V>(list: Vec<{K, V}>, key: K): bool
```

判断按键是否存在于二元组列表中，对应 Erlang `lists:keymember/3`（0 次值克隆）。

### `lists:keydelete/2`

```cer
keydelete<K, V>(list: Vec<{K, V}>, key: K): Vec<{K, V}>
```

删除二元组列表中首个匹配键的条目，对应 Erlang `lists:keydelete/3`。

### `lists:keyreplace/3`

```cer
keyreplace<K, V>(list: Vec<{K, V}>, key: K, replacement: {K, V}): Vec<{K, V}>
```

替换二元组列表中首个匹配键的条目，对应 Erlang `lists:keyreplace/4`。

### `lists:map/2`

```cer
map<A, B>(xs: Vec<A>, f: Fn<A, B>): Vec<B>
```

从左到右转换向量元素，结果保持输入顺序。

### `lists:filter/2`

```cer
filter<T>(xs: Vec<T>, pred: Fn<T, bool>): Vec<T>
```

保留使谓词为真的元素（未命中项零克隆）。

### `lists:foldl/3`

```cer
foldl<T, A>(xs: Vec<T>, initial: A, f: Fn<A, T, A>): A
```

从左到右折叠，回调接收元素和累加值。空输入返回初值。

### `lists:foldr/3`

```cer
foldr<T, A>(xs: Vec<T>, initial: A, f: Fn<A, T, A>): A
```

从右到左折叠，回调接收 `(acc, elem)`（与 `vec:fold` 一致）。

### `lists:foreach/2`

```cer
foreach<T>(xs: Vec<T>, f: Fn<T, void>): void
```

按输入顺序调用副作用回调。

### `lists:any/2`

```cer
any<T>(xs: Vec<T>, pred: Fn<T, bool>): bool
```

遇到首个满足谓词的元素就返回 true，空输入返回 false。

### `lists:all/2`

```cer
all<T>(xs: Vec<T>, pred: Fn<T, bool>): bool
```

遇到首个不满足谓词的元素就返回 false，空输入返回 true。

### `lists:partition/2`

```cer
partition<T>(xs: Vec<T>, pred: Fn<T, bool>): {Vec<T>, Vec<T>}
```

返回满足和不满足谓词的两个向量，各自保留原顺序。

### `lists:flatmap/2`

```cer
flatmap<A, B>(xs: Vec<A>, f: Fn<A, Vec<B>>): Vec<B>
```

拼接每个输入经回调产生的向量。

### `lists:filtermap/2`

```cer
filtermap<A, B>(xs: Vec<A>, f: Fn<A, Option<B>>): Vec<B>
```

回调返回 Some(y) 时保留 y，返回 None 时跳过该项。

### `lists:search/2`

```cer
search<T>(xs: Vec<T>, pred: Fn<T, bool>): Option<T>
```

返回首个匹配元素，空向量或全部失配返回 None。

### `lists:takewhile/2`

```cer
takewhile<T>(xs: Vec<T>, pred: Fn<T, bool>): Vec<T>
```

取连续满足谓词的前缀，首个失配处停止（O(1) 共享切片）。

### `lists:dropwhile/2`

```cer
dropwhile<T>(xs: Vec<T>, pred: Fn<T, bool>): Vec<T>
```

跳过满足谓词的前缀，保留从首个失配处开始的所有元素。

### `lists:sort/2`

```cer
sort<T>(xs: Vec<T>, before: Fn<T, T, bool>): Vec<T>
```

按比较函数稳定排序。before(a,b) 在 a 应排在 b 前面或两者相等时返回 true（只读比较器零预克隆）。

### `lists:keysort_first/1`

```cer
keysort_first<K, V>(xs: Vec<{K, V}>): Vec<{K, V}>
```

按类型化二元组的第 1 个字段稳定排序（仅要求 K 可比较，V 可为任意载荷）。

### `lists:keysort_second/1`

```cer
keysort_second<K, V>(xs: Vec<{K, V}>): Vec<{K, V}>
```

按类型化二元组的第 2 个字段稳定排序（仅要求 V 可比较，K 可为任意载荷）。

### `lists:keysort_first_result/1`

```cer
keysort_first_result<K, V>(xs: Vec<{K, V}>): Result<Vec<{K, V}>, String>
```

内部包装：返回 Result 供单态化常量下标特化复用，避免无类型标注的 case 缺少 Result 期望类型。

### `lists:keysort_second_result/1`

```cer
keysort_second_result<K, V>(xs: Vec<{K, V}>): Result<Vec<{K, V}>, String>
```

按二元组第 2 个字段稳定排序并包装为 `Ok` 返回。

### `lists:keysort_invalid_pos/1`

```cer
keysort_invalid_pos<K, V>(_xs: Vec<{K, V}>): Result<Vec<{K, V}>, String>
```

返回非法二元组字段下标错误（合法下标为 `1` 或 `2`）。

### `lists:keysort/2`

```cer
keysort<K, V>(xs: Vec<{K, V}>, position: u64): Result<Vec<{K, V}>, String>
```

按类型化二元组的第 1 或第 2 个字段稳定排序，其他下标返回 Err。

### `lists:length/1`

```cer
length<T>(items: Vec<T>): u64
```

返回 Vec 中的元素数量，为常量时间。
