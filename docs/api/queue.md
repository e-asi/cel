# 模块 `queue`

双栈实现的先进先出（FIFO）双端队列模块（兼容既有 `push`/`pop` 与 Erlang `queue` 接口）。

## 导出类型

### `struct Queue<T>`

```cer
struct Queue<T> { incoming: Vec<T>, outgoing: Vec<T> }
```

基于入队/出队双向量实现的先进先出双端队列。

## 导出函数

### `queue:new/0`

```cer
new<T>(): Queue<T>
```

创建一个空队列，对应 Erlang `queue:new/0`。

### `queue:size/1`

```cer
size<T>(queue: Queue<T>): u64
```

返回队列当前的元素个数，对应 Erlang `queue:len/1`。

### `queue:is_empty/1`

```cer
is_empty<T>(queue: Queue<T>): bool
```

判断队列是否为空，对应 Erlang `queue:is_empty/1`。

### `queue:push/2`

```cer
push<T>(queue: Queue<T>, value: T): Queue<T>
```

将元素压入队尾，返回更新后的队列。

### `queue:pop/1`

```cer
pop<T>(queue: Queue<T>): {Queue<T>, Option<T>}
```

弹出队首元素，返回 `{更新后的队列, Option<T>}`。

### `queue:in_back/2`

```cer
in_back<T>(q: Queue<T>, item: T): Queue<T>
```

将元素插入队尾（参数顺序对齐 Erlang `queue:in/2`，因 `in` 为循环保留字命名为 `in_back`）。

### `queue:in_r/2`

```cer
in_r<T>(q: Queue<T>, item: T): Queue<T>
```

将元素插入队首（参数顺序对齐 Erlang `queue:in_r/2`）。

### `queue:out/1`

```cer
out<T>(q: Queue<T>): {Option<T>, Queue<T>}
```

弹出队首元素，返回 `{Option<T>, 更新后的队列}`（对齐 Erlang `queue:out/1`）。

### `queue:out_r/1`

```cer
out_r<T>(q: Queue<T>): {Option<T>, Queue<T>}
```

弹出队尾元素，返回 `{Option<T>, 更新后的队列}`（对齐 Erlang `queue:out_r/1`）。

### `queue:peek/1`

```cer
peek<T>(q: Queue<T>): Option<T>
```

查看队首元素但不弹出，对应 Erlang `queue:peek/1`。

### `queue:peek_r/1`

```cer
peek_r<T>(q: Queue<T>): Option<T>
```

查看队尾元素但不弹出，对应 Erlang `queue:peek_r/1`。

### `queue:reverse/1`

```cer
reverse<T>(q: Queue<T>): Queue<T>
```

反转队列，对应 Erlang `queue:reverse/1`。

### `queue:to_list/1`

```cer
to_list<T>(q: Queue<T>): Vec<T>
```

按队首到队尾顺序转为列表，对应 Erlang `queue:to_list/1`。

### `queue:from_list/1`

```cer
from_list<T>(xs: Vec<T>): Queue<T>
```

从列表构造队列（表头在队首），对应 Erlang `queue:from_list/1`。

### `queue:join/2`

```cer
join<T>(q1: Queue<T>, q2: Queue<T>): Queue<T>
```

拼接两个队列（`q2` 接在 `q1` 之后），对应 Erlang `queue:join/2`。

### `queue:member/2`

```cer
member<T>(q: Queue<T>, item: T): bool
```

判断元素是否在队列中，对应 Erlang `queue:member/2`。

### `queue:fold/3`

```cer
fold<T, A>(q: Queue<T>, initial: A, f: Fn<A, T, A>): A
```

按出队顺序累加（双栈直接遍历，零 `to_list` 临时 `Vec` 物化），空队列返回 initial。

### `queue:split/2`

```cer
split<T>(q: Queue<T>, n: u64): Result<{Queue<T>, Queue<T>}, String>
```

按出队顺序拆成两队，n 大于长度时返回 Err。
