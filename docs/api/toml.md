# 模块 `toml`

轻量级纯 `.cer` TOML 配置解析与序列化模块（`byte_at` 零分配扫描 + 单趟构建器）。

## 导出函数

### `toml:parse/1`

```cer
parse(text: String): Result<Map<String, String>, String>
```

解析 TOML 文档为扁平 `Map<String, String>`（`[section]` 下的 `k` 存为 `section.k`）。

### `toml:get/2`

```cer
get(doc: Map<String, String>, key: String): Option<String>
```

按键查询 TOML 值。

### `toml:stringify/1`

```cer
stringify(doc: Map<String, String>): String
```

将扁平键值对单趟序列化为 TOML 文本。
