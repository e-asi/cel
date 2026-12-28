# 模块 `distributed`

OTP 分布式节点状态查询与集群视图封装模块。

## 导出类型

### `struct ClusterSnapshot`

```cer
struct ClusterSnapshot { local_node: String, peers: Vec<String>, peer_count: u64 }
```

集群节点快照：本机节点名、已连接对端列表与对端数量。

## 导出函数

### `distributed:self_node/0`

```cer
self_node(): String
```

返回当前节点的完整节点名（如 `alpha@127.0.0.1`）。

### `distributed:peers/0`

```cer
peers(): Vec<String>
```

返回当前已连接的远程节点名称列表。

### `distributed:peer_count/0`

```cer
peer_count(): u64
```

返回当前已连接的远程节点数量。

### `distributed:is_connected/1`

```cer
is_connected(target: String): bool
```

判断指定目标节点名当前是否处于已连接状态。

### `distributed:snapshot/0`

```cer
snapshot(): ClusterSnapshot
```

获取当前节点的集群连接快照。

### `distributed:connect/1`

```cer
connect(target: String): Result<bool, String>
```

主动连接指定远程节点（如 `"beta@127.0.0.1"`）；若已连接则直接返回 `Ok(true)`。

### `distributed:disconnect/1`

```cer
disconnect(target: String): Result<bool, String>
```

主动断开与指定远程节点的连接；若当前未连接返回 `Ok(false)`。

### `distributed:watch/1`

```cer
watch(target: String): NodeMonitorRef
```

监视指定远程节点的存活状态，返回可用于等待 `nodedown` 的监视句柄（对应内建原语 `monitor_node`）。

### `distributed:await_down/2`

```cer
await_down(mon: NodeMonitorRef, timeout_ms: u64): Option<NodeDown>
```

等待被监视节点掉线事件，超时（毫秒）返回 `None`（对应内建原语 `node_down`）。

### `distributed:unwatch/1`

```cer
unwatch(mon: NodeMonitorRef): bool
```

取消节点监视；若句柄有效返回 `true`（对应内建原语 `demonitor_node`）。
