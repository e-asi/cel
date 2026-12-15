# 优雅停机与线上排障运维契约

本文档定义 Cel 常驻服务在收到停机信号时的标准收尾顺序（停机契约），以及生产环境通过 Observer 进行零热路径开销排障的查询接口。

---

## 1. 服务优雅停机顺序（Shutdown Contract）

当运行中的 Cel 服务（`cel run` / `cel run-project` / `cel serve-node`）收到 `SIGTERM` 或 `SIGINT`（`Ctrl+C`）时，运行时按以下顺序执行优雅停机：

1. **标记停机请求**：进程上下文将 `std::process::shutdown_requested()` 置为 `true`，并唤醒正在 `wait_any_or_shutdown(...)` 上等待的服务主循环。
2. **拒绝新请求 / 停止接入**：业务入口（例如 HTTP/TCP listener）关闭监听端口或停止接受新请求，不再向工作池派发新任务。
3. **在途请求 Drain（受 `--grace-ms` 控制）**：
   - CLI 参数 `--grace-ms` 默认为 `5000` 毫秒（合法范围 `1..=600000`）。
   - 服务等待当前已在途的请求在宽限期内自然完成。
4. **监督树按创建逆序优雅停子 Actor（受 `ChildSpec.shutdown_ms` 控制）**：
   - 调用 `supervisor:stop(SelfActor)` 或父监督器自身退出时，监督器进入 draining（不再触发重启），并按**创建逆序**停掉所有受托管子 Actor：
     - 先封口子 Actor 邮箱（拒绝新消息，返回取消）；
     - 若子 Actor 当前空闲则立即关闭；若正在执行在途 handler，则等待其跑完自动退出；
     - 若超过该子项的 `ChildSpec.shutdown_ms`（默认 `5000` 毫秒）仍未退出，则强制终止；
     - `shutdown_ms == 0`（`supervisor:brutal_kill()`）表示不等待，立即强杀。
5. **持久化存储事务提交与句柄关闭（`dets` / `disk_log`）**：
   - `dets` 与 `disk_log` 底层基于 `redb` 事务存储，每次写入均原子提交并落盘；
   - 运行时退出阶段在所有 I/O 工作线程 join 完成后，自动调用 `Stores::close_all()` 显式关闭全部打开的数据库句柄并释放文件锁。
6. **宽限期超时强停**：
   - 若整个服务在 `--grace-ms` 内未能完成收尾，运行时返回 `ShutdownTimeout` 并强制终止残留任务，避免进程永久挂死。

### 推荐业务服务停机模板

```cer
// 1. 主循环监听停机信号：
case wait_any_or_shutdown(requests, 60000) of
    ...
end,
// 2. 关闭监听口，不再接新连接：
std::net::tcp_close(listener),
// 3. 优雅停止监督树（按创建逆序 + 尊重每个子项的 shutdown_ms）：
supervisor:stop(Server),
```

---

## 2. 线上排障接口（Observer HTTP API）

所有排障接口均为**按需拉取（pull-only）**，且走非阻塞 `try_read` 采样和全局限流门控，**正常业务热路径零额外开销**。

所有接口均要求鉴权（请求头 `Authorization: Bearer <token>` 或查询参数 `?token=<token>`），未鉴权统一返回 `401 Unauthorized`。

### 2.1 Prometheus 与 JSON 汇总指标

- `GET /metrics`：Prometheus 文本格式（Actor 数、邮箱待处理总数与最大值、调度器 worker/队列深度、等待数、I/O 在途与 socket 数）。
- `GET /metrics.json`：结构化 JSON（`schema_version: 1`）。

### 2.2 Top-N Actor 排查：`GET /actors/top`

快速找出邮箱堆积最严重、CPU 燃料最高或内存峰值最大的 Actor：

```text
GET /actors/top?sort=mailbox&limit=20&desc=true
```

查询参数：
- `sort`：`pending`（默认）| `mailbox` | `fuel` | `memory` | `id`
- `limit`：`1..=256`，默认 `20`
- `desc`：`true` / `false`（除 `id` 外默认 `true`）

返回字段：`sort`、`desc`、`limit`、`truncated`、`actors[]`（每项含 `id`、`registeredName`、`type`、`status`、`pending`、`mailboxCapacity`、`mailboxBytes`、`fuelUsed`、`peakMemoryBytes`、`codeVersion`）。

### 2.3 单 Actor 与监督树详情：`GET /actors/<id>`

查看单个 Actor 的实时状态、关系拓扑与监督统计：

```text
GET /actors/42
```

返回字段：
- 基本状态：`id`、`name`、`status`、`handler`、`turnId`、`pending`、`mailbox`（`capacity`/`bytes`）、`fuelUsed`、`peakMemoryBytes`、`codeVersion`、`schemaVersion`、`deadlineMs`
- 关系拓扑 `relations`：`registeredNames`、`supervisor`、`children`（`specId`/`actorId`/`phase`）、`links`、`monitorsOut`、`monitoredBy`、`trapExit`、`exitSignals`
- 监督快照 `supervision`（11 字段，与 `.cer` 中 `supervisor:info(SelfActor)` 一致）：`configured`、`strategy`、`maxRestarts`、`windowMs`、`recentRestarts`、`children`、`running`、`starting`、`backoff`、`failures`、`nextRetryMs`

若 Actor 不存在返回 `404 Not Found`，ID 非法返回 `400 Bad Request`。
