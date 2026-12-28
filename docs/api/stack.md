# 模块 `stack`

后进先出（LIFO）栈模块。

## 导出类型

### `struct Stack<T>`

```cer
struct Stack<T> { values: Vec<T> }
```

基于动态向量实现的后进先出栈。

## 导出函数

### `stack:new/0`

```cer
new<T>(): Stack<T>
```

创建一个空栈。

### `stack:size/1`

```cer
size<T>(stack: Stack<T>): u64
```

返回栈内当前元素个数。

### `stack:is_empty/1`

```cer
is_empty<T>(stack: Stack<T>): bool
```

判断栈是否为空。

### `stack:peek/1`

```cer
peek<T>(stack: Stack<T>): Option<T>
```

读取栈顶元素但不弹出，空栈返回 `None`。

### `stack:push/2`

```cer
push<T>(stack: Stack<T>, value: T): Stack<T>
```

将元素压入栈顶，返回更新后的栈。

### `stack:pop/1`

```cer
pop<T>(stack: Stack<T>): {Stack<T>, Option<T>}
```

弹出栈顶元素，返回 `{更新后的栈, Option<T>}`。

### `stack:to_list/1`

```cer
to_list<T>(stack: Stack<T>): Vec<T>
```

按从栈顶到栈底（LIFO）顺序导出元素列表。
