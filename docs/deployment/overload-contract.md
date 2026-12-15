# 过载保护与退化契约（Overload Contract）

本文档定义 Cel 运行时在**邮箱堆积**、**内存逼近上限**、**Actor 数量触顶**三类过载场景下的确定性退化行为，以及生产部署的推荐参数配置。

---

## 1. 三项核心限流参数

| CLI 参数 | 默认值 | 作用范围 | 生产建议 |
|---|---|---|---|
| `--mailbox-capacity N` | `0`（无界） | 每个 Actor 的收件箱与 `Ref` 回复箱 | **生产必配**（例如 `256`～`4096`），防止慢消费者无限积压撑爆内存 |
| `--memory-bytes N` | 默认安全上限 | 单次执行 / 单个 Actor 逻辑内存峰值 | 按单请求或单 Actor 合理峰值设置（如 `8MB`～`64MB`） |
| `--max-actors N` | 默认上限 | 单个运行域同时存活的 Actor 总数 | 按业务并发连接/会话上限设置 |

> [!IMPORTANT]
> `--mailbox-capacity` 默认值为 `0`（不限长度），是为了兼容本地脚本和短时批处理任务；**对外提供常驻服务时请务必显式传入正数**（如 `--mailbox-capacity 1024`），并配合 `try_request` 做背压/限流拒绝。

---

## 2. 过载触发后的确定性行为

### 2.1 邮箱打满（`--mailbox-capacity N > 0`）
当目标 Actor 邮箱中待处理消息数（普通消息 + direct 消息合并计数）达到 `N` 时：
- **`try_request(actor, Actor::Handler(...))`（推荐用于入口限流）**：**不崩溃调用方**，立即返回 `Err(reason)`。业务入口可据此返回 HTTP `429 Too Many Requests` / `503 Service Unavailable`，或做降级/重试。
- **`request` / `call` / `send`**：立即以准入拒绝错误失败，不会阻塞调用方，也不会破坏目标 Actor 的已有状态。
- 目标 Actor 处理完积压消息、邮箱水位下降后，后续新消息立即恢复正常接收。

### 2.2 单回合触及资源预算（`--memory-bytes` / `--timeout-ms` / `--output-bytes`）
- 当某个 Actor 在处理单条消息时触发 `MemoryExceeded`、`DeadlineExceeded`、`DepthExceeded` 或 `OutputExceeded`：
  - 虚拟机立即中止该回合、释放本次分配的临时内存，并**回滚本回合未提交的状态修改**；
  - 调用方通过 `receive` 收到 `Err(reason)`（不会导致调用方无故崩溃）；
  - **防重启风暴**：此类单请求资源超限不会把健康的 Actor 杀掉（保留上一回合已提交状态继续服务），避免单个恶意大请求反复打崩有状态 Actor；
  - 只有真正的逻辑执行错误（如除零、断言失败等）才会触发 `fail_stop` 并交由监督树按 `SupFlags` 策略重启。

### 2.3 Actor 数量触顶（`--max-actors`）
- 达到上限后，新的 `spawn` / `supervise` 直接返回准入拒绝错误（不会 OOM 拖垮已有 Actor）。
- 若监督树在重启替换期间触发容量上限，监督器按异常退出处理并通知上层。

---

## 3. 线上观测配合

结合 [graceful-shutdown.md](./graceful-shutdown.md) 中的 Observer 接口，可在过载告警时第一时间定位源头：
- `GET /metrics`：监控 `cel_mailbox_pending_max` 和 `cel_actors_total`；
- `GET /actors/top?sort=mailbox&limit=10`：直接拉出邮箱堆积最严重的 Top 10 Actor；
- `GET /actors/top?sort=memory&limit=10`：直接拉出内存占用最高的 Top 10 Actor。
