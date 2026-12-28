# 模块 `vec`

连续内存动态数组 `Vec<T>` 标准库模块（纯 `.cer`，100% 走 Cranelift JIT）。

基础原语 `vec:new()`、`vec:from([...])`、`vec:push(v, x)`、`vec:pop(v)`、`vec:len(v)`
由编译器直接内建支持；本模块补齐高频 0 基索引查询、切片、组合与高阶变换接口，
所有函数统一以 `xs: Vec<T>` 为第一参数。

## 导出函数

### `vec:get/2`

```cer
get<T>(xs: Vec<T>, index: u64): Option<T>
```

按 0 基下标安全读取元素，越界返回 `None`。

### `vec:first/1`

```cer
first<T>(xs: Vec<T>): Option<T>
```

返回第一个元素，空 `Vec` 返回 `None`。

### `vec:last/1`

```cer
last<T>(xs: Vec<T>): Option<T>
```

返回最后一个元素，空 `Vec` 返回 `None`。

### `vec:contains/2`

```cer
contains<T>(xs: Vec<T>, target: T): bool
```

判断 `xs` 是否包含等于 `target` 的元素。

### `vec:index_of/2`

```cer
index_of<T>(xs: Vec<T>, target: T): Option<u64>
```

查找等于 `target` 的首个元素 0 基下标，未找到返回 `None`。

### `vec:slice/3`

```cer
slice<T>(xs: Vec<T>, start: u64, stop: u64): Vec<T>
```

按 0 基半开区间 `[start, stop)` 截取共享切片 `Vec<T>`（O(1) `VecStorage::Shared`，自动钳制越界边界）。

### `vec:take/2`

```cer
take<T>(xs: Vec<T>, count: u64): Vec<T>
```

取前 `count` 个元素组成新 `Vec<T>`。

### `vec:drop/2`

```cer
drop<T>(xs: Vec<T>, count: u64): Vec<T>
```

跳过前 `count` 个元素，返回剩余元素组成的新 `Vec<T>`。

### `vec:repeat/2`

```cer
repeat<T>(value: T, count: u64): Vec<T>
```

重复 `value` 共 `count` 次生成 `Vec<T>`。

### `vec:concat/2`

```cer
concat<T>(a: Vec<T>, b: Vec<T>): Vec<T>
```

连接两个 `Vec<T>`，返回合并后的新 `Vec<T>`。

### `vec:flatten/1`

```cer
flatten<T>(xss: Vec<Vec<T>>): Vec<T>
```

展平一层 `Vec<Vec<T>>`。

### `vec:dedup_hash/1`

```cer
dedup_hash<T>(xs: Vec<T>): Vec<T>
```

O(N) 哈希去重特化入口（由单态化器对所有合法 Map 键类型自动路由至此）。

### `vec:dedup/1`

```cer
dedup<T>(xs: Vec<T>): Vec<T>
```

保序去重，保留每个元素首次出现的位置（合法哈希键走 O(N) `dedup_hash`，非哈希键回退无预克隆扫描）。

### `vec:zip/2`

```cer
zip<A, B>(a: Vec<A>, b: Vec<B>): Vec<{A, B}>
```

将两个 `Vec` 按较短长度逐位配对为 `Vec<{A, B}>`。

### `vec:enumerate/1`

```cer
enumerate<T>(xs: Vec<T>): Vec<{u64, T}>
```

为每个元素附带 0 基下标，返回 `Vec<{u64, T}>`。

### `vec:map/2`

```cer
map<T, U>(xs: Vec<T>, f: Fn<T, U>): Vec<U>
```

映射每个元素并构造新 `Vec<U>`。

### `vec:filter/2`

```cer
filter<T>(xs: Vec<T>, pred: Fn<T, bool>): Vec<T>
```

保留满足谓词 `pred` 的元素并构造新 `Vec<T>`（先借用执行 `pred`，仅命中项克隆）。

### `vec:fold/3`

```cer
fold<T, A>(xs: Vec<T>, initial: A, f: Fn<A, T, A>): A
```

从左到右折叠，回调签名为 `f(acc, item) -> next_acc`。

### `vec:find/2`

```cer
find<T>(xs: Vec<T>, pred: Fn<T, bool>): Option<T>
```

查找首个满足谓词 `pred` 的元素，未找到返回 `None`（未命中项零克隆）。

### `vec:any/2`

```cer
any<T>(xs: Vec<T>, pred: Fn<T, bool>): bool
```

判断是否存在至少一个元素满足谓词 `pred`。

### `vec:all/2`

```cer
all<T>(xs: Vec<T>, pred: Fn<T, bool>): bool
```

判断是否所有元素都满足谓词 `pred`（空 `Vec` 返回 `true`）。
