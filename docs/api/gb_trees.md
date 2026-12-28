# 模块 `gb_trees`

按键升序的平衡二叉搜索树（AVL），采用 16B 双字位打包拓扑 SoA（`topo + keys + vals`），查找、插入、原地更新与删除均为 O(log n)。

## 导出类型

### `struct Node<K, V>`

```cer
struct Node<K, V> { key: K, value: V, left: u64, right: u64, height: i64 }
```

公开兼容逻辑节点声明；实际树存储采用 16B 位打包 SoA（`topo: Vec<{u64, u64}>` + `keys: Vec<K>` + `vals: Vec<V>`）。

### `struct Tree<K, V>`

```cer
struct Tree<K, V> { topo: Vec<{u64, u64}>, keys: Vec<K>, vals: Vec<V>, root: u64, count: u64, free_head: u64, scratch: Vec<u64> }
```

同一个键最多对应一个值，使用 16B 位打包拓扑数组（单缓存行 4 节点）+ 独立键值列 + 空闲链表 + 复用路径栈承载的 AVL 平衡树。
`topo[idx] = {left_idx, (height_u64 bsl 48) bor (right_idx band 0xFFFF_FFFF_FFFF)}`。

### `struct Iterator<K, V>`

```cer
struct Iterator<K, V> { topo: Vec<{u64, u64}>, keys: Vec<K>, vals: Vec<V>, stack: Vec<u64> }
```

按键升序消费的惰性中序迭代器快照。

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
lookup<K, V>(tree: Tree<K, V>, key: K): Option<V>
```

查找键，缺失返回 None，仅命中时读取 `vals` 列，时间复杂度 O(log n)。

### `gb_trees:update/3`

```cer
update<K, V>(tree: Tree<K, V>, key: K, value: V): Tree<K, V>
```

原地更新已有键对应的值（零路径分配、零重平衡、零触碰 `keys/topo` 写），若键不存在则自动插入，时间复杂度 O(log n)。

### `gb_trees:enter/3`

```cer
enter<K, V>(tree: Tree<K, V>, key: K, value: V): Tree<K, V>
```

插入新键或覆盖已有键，返回更新后的 AVL 树，时间复杂度 O(log n)。

### `gb_trees:delete/2`

```cer
delete<K, V>(tree: Tree<K, V>, key: K): Result<Tree<K, V>, String>
```

删除已有键，缺键时返回 Err，时间复杂度 O(log n)。

### `gb_trees:delete_any/2`

```cer
delete_any<K, V>(tree: Tree<K, V>, key: K): Tree<K, V>
```

删除键（若不存在则保持原树不变，对齐 Erlang `gb_trees:delete_any/2`），时间复杂度 O(log n)。

### `gb_trees:to_list/1`

```cer
to_list<K, V>(tree: Tree<K, V>): Vec<{K, V}>
```

按键升序导出全部 `{K, V}` 列表（单次预分配，无节点池克隆），时间复杂度 O(n)。

### `gb_trees:keys/1`

```cer
keys<K, V>(tree: Tree<K, V>): Vec<K>
```

按键升序导出全部键列表（0 次触碰 `vals` 列），时间复杂度 O(n)。

### `gb_trees:values/1`

```cer
values<K, V>(tree: Tree<K, V>): Vec<V>
```

按键升序导出全部值列表（0 次触碰 `keys` 列），时间复杂度 O(n)。

### `gb_trees:iterator/1`

```cer
iterator<K, V>(tree: Tree<K, V>): Iterator<K, V>
```

从最小键开始遍历当前快照，初始化为 O(log n)。

### `gb_trees:next/1`

```cer
next<K, V>(it: Iterator<K, V>): Option<{K, V, Iterator<K, V>}>
```

返回下一项和更新后的游标，耗尽时返回 None，摊还 O(1)。
