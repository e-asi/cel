# 模块 `glock`

基于 eGLock（AICells，MIT）的同域分槽键锁。

## 导出类型

### `struct LockPool`

```cer
struct LockPool { slots: Vec<u64> }
```

分槽键锁池，保存所有参与者共享的一组互斥锁句柄。

### `struct LockKey`

```cer
struct LockKey { table: Option<u64>, bytes: Binary }
```

由可选表句柄和二进制键组成的锁定目标，相同目标映射到同一锁槽。

### `struct LockRead`

```cer
struct LockRead { target: LockKey, fallback: Option<Binary> }
```

带缺省值的读取请求，从目标表读取二进制值，缺键时选用 fallback。

### `struct LockWrite`

```cer
struct LockWrite { target: LockKey, value: Option<Binary> }
```

针对锁定键的写入请求，Some 指定新值，None 请求删除。

### `enum Txn<T>`

```cer
enum Txn<T> {
    Keep(T),
    Write({T, Vec<LockWrite>})
}
```

事务回调的决定。Keep 只返回结果，Write 同时给出结果和待执行的键写入列表。

## 导出函数

### `glock:new/1`

```cer
new(stripes: u64): Result<LockPool, String>
```

由长期存活的 Actor 创建，再把同一个锁池传给所有参与者。

### `glock:close/1`

```cer
close(pool: LockPool): Result<bool, String>
```

依次关闭池中的锁槽，返回是否至少关闭了一个锁槽。

### `glock:slot/2`

```cer
slot(pool: LockPool, bytes: Binary): Result<u64, String>
```

哈希碰撞使不同键共用锁槽。相同字节串总是映射到同一槽。

### `glock:key/1`

```cer
key(bytes: Binary): LockKey
```

用二进制键创建不关联表的锁定目标。

### `glock:table_key/2`

```cer
table_key(table: u64, bytes: Binary): LockKey
```

组合表句柄和二进制键，创建关联该表的锁定目标。

### `glock:try_lock/2`

```cer
try_lock(pool: LockPool, bytes: Binary): Result<bool, String>
```

立即尝试获得二进制键对应的锁槽，被其他持有者占用时返回 false。

### `glock:lock/2`

```cer
lock(pool: LockPool, bytes: Binary): Result<bool, String>
```

等待获取键对应的锁槽，默认最多等待 5000 毫秒。

### `glock:lock_timeout/3`

```cer
lock_timeout(pool: LockPool, bytes: Binary, timeout_ms: u64): Result<bool, String>
```

在 timeout_ms 毫秒内获取键对应的锁槽，超时返回 false。

### `glock:release/2`

```cer
release(pool: LockPool, bytes: Binary): Result<bool, String>
```

释放当前持有者在指定键对应槽上的锁。

### `glock:holder/2`

```cer
holder(pool: LockPool, bytes: Binary): Result<Option<u64>, String>
```

查询键对应锁槽的持有者 ID，空闲时返回 None。

### `glock:holders/2`

```cer
holders(pool: LockPool, keys: Vec<Binary>): Result<Vec<Option<u64>>, String>
```

按输入键的顺序查询各自锁槽的持有者，空闲槽对应 None（JIT 编译期自动消去只读克隆）。

### `glock:try_lock_many/2`

```cer
try_lock_many(pool: LockPool, keys: Vec<Binary>): Result<bool, String>
```

尝试立即获得整组键的锁槽。获取不全时释放本次已取得的槽并返回 false。

### `glock:lock_many/3`

```cer
lock_many(pool: LockPool, keys: Vec<Binary>, timeout_ms: u64): Result<bool, String>
```

在共同的毫秒期限内获取全部键的锁槽，超时返回 false。

### `glock:lock_many/2`

```cer
lock_many(pool: LockPool, keys: Vec<Binary>): Result<bool, String>
```

在默认的 5000 毫秒内获取全部键的锁槽，重复槽只申请一次。

### `glock:release_many/2`

```cer
release_many(pool: LockPool, keys: Vec<Binary>): Result<bool, String>
```

对键映射的锁槽去重，按获取顺序的逆序释放。

### `glock:lock_apply/3`

```cer
lock_apply<T>(pool: LockPool, bytes: Binary, action: Fn<Result<T, String>>): Result<T, String>
```

在持有键锁时运行回调，默认等锁 5000 毫秒，正常退出时释放槽。

### `glock:lock_apply/4`

```cer
lock_apply<T>(pool: LockPool, bytes: Binary, action: Fn<Result<T, String>>, timeout_ms: u64): Result<T, String>
```

在给定毫秒期限内获取键锁后调用回调，等锁超时返回 Err。

### `glock:lock_apply_many/4`

```cer
lock_apply_many<T>(pool: LockPool, keys: Vec<Binary>, action: Fn<Result<T, String>>, timeout_ms: u64): Result<T, String>
```

在共同的毫秒期限内获取全部锁槽后执行回调，等锁超时返回 Err。

### `glock:lock_apply_many/3`

```cer
lock_apply_many<T>(pool: LockPool, keys: Vec<Binary>, action: Fn<Result<T, String>>): Result<T, String>
```

获得全部键的锁槽后运行回调，默认等锁 5000 毫秒。

### `glock:lock_get/3`

```cer
lock_get(pool: LockPool, reads: Vec<LockRead>, timeout_ms: u64): Result<Vec<Option<Binary>>, String>
```

在给定毫秒期限内获得读取所需的锁槽，按请求顺序返回各键的可选值。

### `glock:lock_get/2`

```cer
lock_get(pool: LockPool, reads: Vec<LockRead>): Result<Vec<Option<Binary>>, String>
```

在锁保护下按请求顺序读取可选值，缺键时使用对应的 fallback，默认等锁 5000 毫秒。

### `glock:txn/4`

```cer
txn<T>(pool: LockPool, reads: Vec<LockRead>, action: Fn<Vec<Option<Binary>>, Result<Txn<T>, String>>, timeout_ms: u64): Result<T, String>
```

在给定毫秒期限内获得锁，按回调的 Keep 或 Write 决定返回或依次更新已锁定的表键。

### `glock:txn/3`

```cer
txn<T>(pool: LockPool, reads: Vec<LockRead>, action: Fn<Vec<Option<Binary>>, Result<Txn<T>, String>>): Result<T, String>
```

在键锁下将读取快照交给回调，默认等锁 5000 毫秒。写入目标须已列入读取集合。
