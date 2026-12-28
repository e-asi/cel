# 模块 `ordsets`

仿 Erlang `ordsets` 的有序无重复集合模块（升序 `Vec<T>` + 二分查找 + 线性归并）。

## 导出函数

### `ordsets:new/0`

```cer
new<T>(): Vec<T>
```

创建空有序集合，对应 Erlang `ordsets:new/0`。

### `ordsets:is_empty/1`

```cer
is_empty<T>(s: Vec<T>): bool
```

判断是否为空，对应 Erlang `ordsets:is_empty/1`。

### `ordsets:size/1`

```cer
size<T>(s: Vec<T>): u64
```

返回元素数量，对应 Erlang `ordsets:size/1`。

### `ordsets:is_element/2`

```cer
is_element<T>(s: Vec<T>, elem: T): bool
```

二分查找判断元素是否在有序集合中，对应 Erlang `ordsets:is_element/2`。

### `ordsets:add_element/2`

```cer
add_element<T>(s: Vec<T>, elem: T): Vec<T>
```

有序插入元素（已存在则不重复），对应 Erlang `ordsets:add_element/2`。

### `ordsets:del_element/2`

```cer
del_element<T>(s: Vec<T>, elem: T): Vec<T>
```

删除指定元素，对应 Erlang `ordsets:del_element/2`。

### `ordsets:from_list/1`

```cer
from_list<T>(xs: Vec<T>): Vec<T>
```

从无序列表构造有序集合，对应 Erlang `ordsets:from_list/1`。
已升序输入走 O(N) 线性去重；乱序/降序输入走 O(N log N) 自底向上归并排序后一次去重。

### `ordsets:to_list/1`

```cer
to_list<T>(s: Vec<T>): Vec<T>
```

返回底层有序列表，对应 Erlang `ordsets:to_list/1`。

### `ordsets:union/2`

```cer
union<T>(a: Vec<T>, b: Vec<T>): Vec<T>
```

线性归并求并集，对应 Erlang `ordsets:union/2`。

### `ordsets:intersection/2`

```cer
intersection<T>(a: Vec<T>, b: Vec<T>): Vec<T>
```

线性归并求交集，对应 Erlang `ordsets:intersection/2`。

### `ordsets:subtract/2`

```cer
subtract<T>(a: Vec<T>, b: Vec<T>): Vec<T>
```

线性归并求差集（`a \ b`），对应 Erlang `ordsets:subtract/2`。

### `ordsets:is_subset/2`

```cer
is_subset<T>(a: Vec<T>, b: Vec<T>): bool
```

判断 `a` 是否为 `b` 的子集，对应 Erlang `ordsets:is_subset/2`。

### `ordsets:is_disjoint/2`

```cer
is_disjoint<T>(a: Vec<T>, b: Vec<T>): bool
```

判断两个有序集合是否不相交，对应 Erlang `ordsets:is_disjoint/2`。

### `ordsets:fold/3`

```cer
fold<T, A>(xs: Vec<T>, initial: A, f: Fn<A, T, A>): A
```

按升序逐项调用回调。

### `ordsets:filter/2`

```cer
filter<T>(xs: Vec<T>, pred: Fn<T, bool>): Vec<T>
```

筛选元素，保留升序与唯一性。
