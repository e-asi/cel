# 模块 `xml`

轻量级纯 `.cer` XML 转义、元素构建与标签提取模块（单趟属性构建器）。

## 导出函数

### `xml:escape/1`

```cer
escape(text: String): String
```

转义 XML 特殊字符（`&`, `<`, `>`, `"`, `'`）。

### `xml:unescape/1`

```cer
unescape(text: String): String
```

反转义常见 XML 实体。

### `xml:element/2`

```cer
element(tag: String, body: String): String
```

构建 `<tag>body</tag>` 元素（自动转义文本内容）。

### `xml:element_with_attrs/3`

```cer
element_with_attrs(tag: String, attrs: Vec<{String, String}>, body: String): String
```

构建带属性的 XML 元素（属性值和正文均自动转义，单趟缓冲拼接）。

### `xml:extract_tag/2`

```cer
extract_tag(doc: String, tag: String): Option<String>
```

提取首个 `<tag>...</tag>` 内部的反转义文本内容。
