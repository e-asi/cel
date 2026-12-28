# 模块 `term`

动态纯数据模块，可在容器中混放数值、字符、atom、字符串、Binary 和嵌套 Term。
[UCT v1 二进制格式](../language/Term二进制格式.md)

## 导出类型

### `enum Term`

```cer
enum Term {
    Nil,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Atom(atom),
    Str(String),
    Bin(Binary),
    List(Vec<Heap<Term>>),
    Tuple(Vec<Heap<Term>>),
    Map(Map<atom, Heap<Term>>),
    I8(i8),
    U8(u8),
    I16(i16),
    U16(u16),
    I32(i32),
    U32(u32),
    I128(i128),
    U128(u128),
    F32(f32),
    Char(char)
}
```

通用动态值枚举，递归容器通过 `Heap<Term>` 托管存储。

## 导出函数

### `term:nil/0`

```cer
nil(): Term
```

构造空值 `Term::Nil`。

### `term:bool/1`

```cer
bool(value: bool): Term
```

构造布尔动态值。

### `term:int/1`

```cer
int(value: i64): Term
```

构造 `i64` 整数动态值。

### `term:uint/1`

```cer
uint(value: u64): Term
```

构造 `u64` 无符号整数动态值。

### `term:float/1`

```cer
float(value: f64): Term
```

构造 `f64` 浮点动态值。

### `term:atom/1`

```cer
atom(value: atom): Term
```

构造原子动态值。

### `term:str/1`

```cer
str(value: String): Term
```

构造字符串动态值。

### `term:bin/1`

```cer
bin(value: Binary): Term
```

构造二进制字节动态值。

### `term:empty_list/0`

```cer
empty_list(): Term
```

构造空的动态列表 `Term::List`。

### `term:empty_tuple/0`

```cer
empty_tuple(): Term
```

构造空的动态元组 `Term::Tuple`。

### `term:empty_map/0`

```cer
empty_map(): Term
```

构造空的动态键值表 `Term::Map`。

### `term:box_term/1`

```cer
box_term(value: Term): Result<Heap<Term>, String>
```

将 `Term` 装箱为托管堆句柄 `Heap<Term>`。

### `term:unbox_term/1`

```cer
unbox_term(boxed: Heap<Term>): Result<Term, String>
```

将 `Heap<Term>` 解箱还原为 `Term`。

### `term:push/2`

```cer
push(term: Term, item: Term): Result<Term, String>
```

向 `Term::List` 末尾追加一个动态值。

### `term:tuple_push/2`

```cer
tuple_push(term: Term, item: Term): Result<Term, String>
```

向 `Term::Tuple` 末尾追加一个动态值。

### `term:at/2`

```cer
at(term: Term, index: u64): Result<Option<Term>, String>
```

按零基下标读取列表或元组，越界返回 Ok(None)，传入其他类型返回 Err。

### `term:size/1`

```cer
size(term: Term): Option<u64>
```

返回列表、元组或 Map 的元素数，标量返回 None。

### `term:put/3`

```cer
put(term: Term, key: atom, value: Term): Result<Term, String>
```

向 `Term::Map` 写入指定原子键对应的动态值。

### `term:get/2`

```cer
get(term: Term, key: atom): Result<Option<Term>, String>
```

按原子键从 `Term::Map` 读取并解箱动态值。

### `term:tag/1`

```cer
tag(term: Term): atom
```

返回动态值的运行时类型标签原子（如 `'int'`、`'str'`、`'map'`）。

### `term:is_nil/1`

```cer
is_nil(term: Term): bool
```

判断是否为 `Term::Nil`。

### `term:as_bool/1`

```cer
as_bool(term: Term): Option<bool>
```

若为 `Term::Bool` 则提取 `bool`，否则返回 `None`。

### `term:as_int/1`

```cer
as_int(term: Term): Option<i64>
```

若为 `Term::Int` 则提取 `i64`，否则返回 `None`。

### `term:as_uint/1`

```cer
as_uint(term: Term): Option<u64>
```

若为 `Term::UInt` 则提取 `u64`，否则返回 `None`。

### `term:as_float/1`

```cer
as_float(term: Term): Option<f64>
```

若为 `Term::Float` 则提取 `f64`，否则返回 `None`。

### `term:as_atom/1`

```cer
as_atom(term: Term): Option<atom>
```

若为 `Term::Atom` 则提取 `atom`，否则返回 `None`。

### `term:as_str/1`

```cer
as_str(term: Term): Option<String>
```

若为 `Term::Str` 则提取 `String`，否则返回 `None`。

### `term:as_bin/1`

```cer
as_bin(term: Term): Option<Binary>
```

若为 `Term::Bin` 则提取 `Binary`，否则返回 `None`。

### `term:i8/1`

```cer
i8(value: i8): Term
```

构造保留 i8 类型的动态值。

### `term:as_i8/1`

```cer
as_i8(term: Term): Option<i8>
```

提取 i8，其他变体返回 None。

### `term:u8/1`

```cer
u8(value: u8): Term
```

构造保留 u8 类型的动态值。

### `term:as_u8/1`

```cer
as_u8(term: Term): Option<u8>
```

提取 u8，其他变体返回 None。

### `term:i16/1`

```cer
i16(value: i16): Term
```

构造保留 i16 类型的动态值。

### `term:as_i16/1`

```cer
as_i16(term: Term): Option<i16>
```

提取 i16，其他变体返回 None。

### `term:u16/1`

```cer
u16(value: u16): Term
```

构造保留 u16 类型的动态值。

### `term:as_u16/1`

```cer
as_u16(term: Term): Option<u16>
```

提取 u16，其他变体返回 None。

### `term:i32/1`

```cer
i32(value: i32): Term
```

构造保留 i32 类型的动态值。

### `term:as_i32/1`

```cer
as_i32(term: Term): Option<i32>
```

提取 i32，其他变体返回 None。

### `term:u32/1`

```cer
u32(value: u32): Term
```

构造保留 u32 类型的动态值。

### `term:as_u32/1`

```cer
as_u32(term: Term): Option<u32>
```

提取 u32，其他变体返回 None。

### `term:i128/1`

```cer
i128(value: i128): Term
```

构造保留 i128 类型的动态值。

### `term:as_i128/1`

```cer
as_i128(term: Term): Option<i128>
```

提取 i128，其他变体返回 None。

### `term:u128/1`

```cer
u128(value: u128): Term
```

构造保留 u128 类型的动态值。

### `term:as_u128/1`

```cer
as_u128(term: Term): Option<u128>
```

提取 u128，其他变体返回 None。

### `term:f32/1`

```cer
f32(value: f32): Term
```

构造保留 f32 类型的动态值。

### `term:as_f32/1`

```cer
as_f32(term: Term): Option<f32>
```

提取 f32，其他变体返回 None。

### `term:char/1`

```cer
char(value: char): Term
```

构造保留 char 类型的动态值。

### `term:as_char/1`

```cer
as_char(term: Term): Option<char>
```

提取 char，其他变体返回 None。

### `term:eq/2`

```cer
eq(left: Term, right: Term): bool
```

在竞技场槽位上直接递归结构判等，零序列化开销。

### `term:term_to_binary/1`

```cer
term_to_binary(value: Term): Result<Binary, String>
```

将纯数据 Term 编码成 UCT v1（受配置化的 codec 字节、节点与深度预算约束）。

### `term:binary_to_term/1`

```cer
binary_to_term(bytes: Binary): Result<Term, String>
```

解码 UCT v1。默认允许 nil、true、false、ok、error 和 undefined 六个 atom。

### `term:binary_to_term_with_atoms/2`

```cer
binary_to_term_with_atoms(bytes: Binary, allowed: Vec<atom>): Result<Term, String>
```

额外允许最多 256 个调用方已有的 atom，适用于自定义标签和 Map 键。

### `term:tuple_to_list/1`

```cer
tuple_to_list(value: Term): Result<Term, String>
```

保留元素次序和堆节点，将动态元组转换为动态列表。

### `term:list_to_tuple/1`

```cer
list_to_tuple(value: Term): Result<Term, String>
```

保留元素次序和堆节点，将动态列表转换为动态元组。

### `term:atom_to_binary/1`

```cer
atom_to_binary(value: atom): Binary
```

将 atom 名称编码为 UTF-8。

### `term:binary_to_existing_atom/1`

```cer
binary_to_existing_atom(value: Binary): Result<atom, String>
```

查找已经存在的 atom，不创建新 atom。名字未知或编码无效则返回 Err。

### `term:iolist_size/1`

```cer
iolist_size(value: Term): Result<u64, String>
```

计算嵌套动态列表中 Binary 和整数字节的总长度。合法整数字节为 0 到 255。

### `term:iolist_to_binary/1`

```cer
iolist_to_binary(value: Term): Result<Binary, String>
```

按出现顺序将嵌套 iodata 合并为一个 Binary，超出运行时的字节预算返回 Err。
