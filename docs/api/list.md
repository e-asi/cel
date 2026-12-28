# 模块 `list`

不可变单向链表模块，配合 `[a, b | tail]` 字面量与模式匹配使用。

## 导出类型

### `enum List<T>`

```cer
enum List<T> {
    Empty,
    Cons(Link<T>)
}
```

递归单向链表：`Empty` 为空表，`Cons` 为表头与尾部链接。

### `struct Link<T>`

```cer
struct Link<T> { head: T, tail: Heap<List<T>> }
```

链表节点，尾部通过 `Heap<List<T>>` 托管存储。

## 导出函数

### `list:new/0`

```cer
new<T>(): List<T>
```

创建一个空链表。

### `list:cons/2`

```cer
cons<T>(head: T, tail: List<T>): Result<List<T>, String>
```

在表头前追加一个元素，返回新链表。

### `list:uncons/1`

```cer
uncons<T>(list: List<T>): Result<Option<{T, List<T>}>, String>
```

拆分表头与剩余尾部，空表返回 `Ok(None)`。

### `list:length/1`

```cer
length<T>(xs: List<T>): Result<u64, String>
```

计算链表长度，时间复杂度 O(n)。

### `list:keyfind/2`

```cer
keyfind<K, V>(xs: List<{K, V}>, key: K): Result<Option<{K, V}>, String>
```

在 `{K, V}` 键值链表中按首元查找匹配项，对齐 Erlang `lists:keyfind/3`。

### `list:keyreplace/3`

```cer
keyreplace<K, V>(xs: List<{K, V}>, key: K, new_value: V): Result<List<{K, V}>, String>
```

在 `{K, V}` 键值链表中替换首个键等于 `key` 的项为 `{key, new_value}`，未命中则原样返回。

### `list:keydelete/2`

```cer
keydelete<K, V>(xs: List<{K, V}>, key: K): Result<List<{K, V}>, String>
```

在 `{K, V}` 键值链表中删除首个键等于 `key` 的项，对齐 Erlang `lists:keydelete/3`。

### `list:from_vec/1`

```cer
from_vec<T>(xs: Vec<T>): Result<List<T>, String>
```

从向量末尾向前构造链表，保留输入顺序。

### `list:to_vec/1`

```cer
to_vec<T>(xs: List<T>): Result<Vec<T>, String>
```

按链接顺序生成向量，传播堆节点读取错误。

### `list:foldl/3`

```cer
foldl<T, A>(xs: List<T>, initial: A, f: Fn<A, T, A>): Result<A, String>
```

从表头开始累加，回调接收 `(acc, elem)`，保留空表的初值。

### `list:foldr/3`

```cer
foldr<T, A>(xs: List<T>, initial: A, f: Fn<A, T, A>): Result<A, String>
```

从尾部开始折叠，回调接收 `(acc, elem)`。

### `list:map/2`

```cer
map<T, U>(xs: List<T>, f: Fn<T, U>): Result<List<U>, String>
```

转换链表元素并按原顺序构造结果链表（单趟收集零双 `Vec` 物化）。

### `list:filter/2`

```cer
filter<T>(xs: List<T>, pred: Fn<T, bool>): Result<List<T>, String>
```

返回满足谓词的元素组成的链表（单趟过滤零双 `Vec` 物化）。
