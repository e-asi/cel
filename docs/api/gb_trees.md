# 模块 `gb_trees`

> **复杂度提示**：`gb_trees` 底层使用排序 `Vec<{K, V}>`，**查找为 O(log n)，但单次 `insert` / `enter` / `delete` / `take` 为 O(n)**（与 Erlang 平衡树同名模块不同）。批量构建请使用 `gb_trees:from_list/1`（O(n log n)）；需要高频增量有序更新时请优先使用 ETS `ordered_set`（B+ 树，O(log n)）。

## 导出类型

### `struct Tree<K, V>`

```cer
struct Tree<K, V> { entries: Vec<{K, V}> }
```

同一个键最多对应一个值。

### `struct Iterator<K, V>`

```cer
struct Iterator<K, V> { entries: Vec<{K, V}>, index: u64 }
```

按键升序消费的快照。

## 导出函数

### `gb_trees:empty/0`

```cer
empty<K, V>(): Tree<K, V>
```

创建空字典。

### `gb_trees:is_empty/1`

```cer
is_empty<K, V>(tree: Tree<K, V>): bool
```

查询是否为空。

### `gb_trees:size/1`

```cer
size<K, V>(tree: Tree<K, V>): u64
```

返回键的数量。

### `gb_trees:lookup/2`

```cer
lookup<K, V>(key: K, tree: Tree<K, V>): Option<V>
```

查找键，缺失返回 None。

### `gb_trees:enter/3`

```cer
enter<K, V>(key: K, value: V, tree: Tree<K, V>): Tree<K, V>
```

插入新键或覆盖已有键，返回更新后的字典。

### `gb_trees:delete/2`

```cer
delete<K, V>(key: K, tree: Tree<K, V>): Result<Tree<K, V>, String>
```

删除已有键，缺键时返回 Err。

### `gb_trees:iterator/1`

```cer
iterator<K, V>(tree: Tree<K, V>): Iterator<K, V>
```

从最小键开始遍历当前快照。

### `gb_trees:next/1`

```cer
next<K, V>(it: Iterator<K, V>): Option<{K, V, Iterator<K, V>}>
```

返回下一项和更新后的游标，耗尽时返回 None。
