# 模块 `os`

宿主环境。CLI 通过可重复的 --allow-env NAME 选择程序可见的环境变量；`args/0` 返回 `--` 之后传入的命令行参数。

## 导出函数

### `os:getenv/1`

```cer
getenv(name: String): Result<Option<String>, String>
```

读取启动时的环境快照。未提供的键返回 None。

### `os:getenv/2`

```cer
getenv(name: String, fallback: String): Result<String, String>
```

使用调用方提供的缺省值，保留已设置的空字符串。

### `os:args/0`

```cer
args(): Vec<String>
```

返回启动时传递给程序的命令行参数列表（`--` 之后的参数）。
