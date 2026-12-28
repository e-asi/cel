# 模块 `base64`

仿 Erlang `base64` 的 Base64 / Base64URL 编解码模块（直通 Rust `&[u8]` 零中间 `String` 转码）。

## 导出函数

### `base64:encode/1`

```cer
encode(data: Binary): Binary
```

将 `Binary` 编码为标准 Base64 字节串，对应 Erlang `base64:encode/1`。

### `base64:encode_to_string/1`

```cer
encode_to_string(data: Binary): String
```

将 `Binary` 编码为标准 Base64 字符串，对应 Erlang `base64:encode_to_string/1`。

### `base64:decode/1`

```cer
decode(data: Binary): Result<Binary, String>
```

解码标准 Base64 字节串，对应 Erlang `base64:decode/1`。

### `base64:decode_to_string/1`

```cer
decode_to_string(text: String): Result<Binary, String>
```

解码标准 Base64 字符串，对应 Erlang `base64:decode_to_string/1`。

### `base64:encode_url/1`

```cer
encode_url(data: Binary): String
```

编码为无填充 URL 安全 Base64 字符串。

### `base64:decode_url/1`

```cer
decode_url(text: String): Result<Binary, String>
```

解码无填充 URL 安全 Base64 字符串。
