# 模块 `sets`

仿 Erlang `sets` 的纯 `.cer` 集合模块（基于 `Map<T, bool>`，零中间 `Vec` 物化集合运算）。

## 导出类型

### `struct Set<T>`

```cer
struct Set<T> { entries: Map<T, bool> }
```

基于 Map 实现的无重复集合。

## 导出函数

### `sets:new/0`

```cer
new<T>(): Set<T>
```

创建空集合，对应 Erlang `sets:new/0`。

### `sets:is_empty/1`

```cer
is_empty<T>(s: Set<T>): bool
```

判断集合是否为空，对应 Erlang `sets:is_empty/1`。

### `sets:size/1`

```cer
size<T>(s: Set<T>): u64
```

返回集合元素数量，对应 Erlang `sets:size/1`。

### `sets:is_element/2`

```cer
is_element<T>(s: Set<T>, elem: T): bool
```

判断元素是否在集合中，对应 Erlang `sets:is_element/2`。

### `sets:add_element/2`

```cer
add_element<T>(s: Set<T>, elem: T): Set<T>
```

添加元素并返回新集合，对应 Erlang `sets:add_element/2`。

### `sets:del_element/2`

```cer
del_element<T>(s: Set<T>, elem: T): Set<T>
```

删除元素并返回新集合，对应 Erlang `sets:del_element/2`。

### `sets:to_list/1`

```cer
to_list<T>(s: Set<T>): Vec<T>
```

转为列表，对应 Erlang `sets:to_list/1`。

### `sets:from_list/1`

```cer
from_list<T>(xs: Vec<T>): Set<T>
```

从列表构造集合，对应 Erlang `sets:from_list/1`。

### `sets:union/2`

```cer
union<T>(a: Set<T>, b: Set<T>): Set<T>
```

并集（零中间 `Vec` 物化），对应 Erlang `sets:union/2`。

### `sets:intersection/2`

```cer
intersection<T>(a: Set<T>, b: Set<T>): Set<T>
```

交集（零中间 `Vec` 物化），对应 Erlang `sets:intersection/2`。

### `sets:subtract/2`

```cer
subtract<T>(a: Set<T>, b: Set<T>): Set<T>
```

差集（`a \ b`，零中间 `Vec` 物化），对应 Erlang `sets:subtract/2`。

### `sets:is_subset/2`

```cer
is_subset<T>(a: Set<T>, b: Set<T>): bool
```

判断 `a` 是否为 `b` 的子集（零中间 `Vec` 物化），对应 Erlang `sets:is_subset/2`。

### `sets:is_disjoint/2`

```cer
is_disjoint<T>(a: Set<T>, b: Set<T>): bool
```

判断两个集合是否不相交（零中间 `Vec` 物化），对应 Erlang `sets:is_disjoint/2`。

### `sets:fold/3`

```cer
fold<T, A>(items: Set<T>, initial: A, f: Fn<A, T, A>): A
```

按集合的遍历顺序累加（零中间 `Vec` 物化）；空集合返回 initial。

### `sets:filter/2`

```cer
filter<T>(items: Set<T>, pred: Fn<T, bool>): Set<T>
```

保留满足谓词的元素（零中间 `Vec` 物化）。
