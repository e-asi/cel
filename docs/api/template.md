# 模块 `template`

轻量级纯 `.cer` Mustache 风格模板引擎（`CowText` 零拷贝切片 + 单趟构建器，消除循环 `string:concat` O(N^2)）。

## 导出函数

### `template:render/2`

```cer
render(tpl: String, vars: Map<String, String>): String
```

渲染模板：将 `{{key}}` 替换为 `vars` 中对应值（缺键替换为空串），忽略 `{{! ... }}` 注释。

### `template:render_strict/2`

```cer
render_strict(tpl: String, vars: Map<String, String>): Result<String, String>
```

严格模式渲染：遇到 `vars` 中未定义的 `{{key}}` 返回 `Err`。
