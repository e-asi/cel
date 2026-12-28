# 模块 `yaml`

轻量级纯 `.cer` YAML 键值配置解析与序列化模块（`byte_at` 零分配扫描 + 单趟构建器）。

## 导出函数

### `yaml:parse_flat/1`

```cer
parse_flat(text: String): Result<Map<String, String>, String>
```

解析 YAML 映射为扁平 `Map<String, String>`（缩进嵌套 `a:\n  b: 1` 映射为 `a.b => "1"`）。

### `yaml:stringify_flat/1`

```cer
stringify_flat(doc: Map<String, String>): String
```

将扁平键值对单趟序列化为 YAML 文本。
