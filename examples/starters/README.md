# Cel 生产级 Starter 模板矩阵（`examples/starters/`）

每个目录都是一个完整的标准 Cel 工程（`cel.config` + `src/` + `tests/`），均由 CI 门禁脚本 `tests/integration/starters.py` 自动发现并执行 `cel test <dir> --json` 回归验证。

## 目录约定

```
examples/starters/<starter-name>/
  cel.config           # 标准工程配置（{app, ...}, {entry, ...}, {src_dirs, ["src"]}）
  src/<module>.cer     # 核心实现（支持 Erlang 箭头风格与 Rust fn/actor 风格）
  tests/main_test.cer  # 可独立通过 `cel test` 运行的确定性验收测试
```

## 模板清单（15 个）

| 模板 | 对应场景 / 路线图 | 核心能力 |
|---|---|---|
| `cli-tool` | 基础 CLI / 运维工具（S7-#60） | 自动导入 `cel` 常用函数与纯函数计算 |
| `actor-supervisor` | 有状态 Actor / 双风格（S7-#60） | `actor` / `spawn` / `call` 与状态管理 |
| `http-service` | Web API / 健康探针（S7-#54） | 路由分发、W3C Trace Context 日志注入 |
| `tcp-binary-gateway` | TCP 二进制网关（S7-#54） | `std/binary` 帧编解码、心跳帧、令牌桶限流 Actor |
| `websocket-chat-gateway` | 实时通信 / 聊天网关（S7-#55） | 每连接会话 Actor、有界队列与慢消费者背压丢弃 |
| `game-leaderboard` | 游戏排行榜（S7-#56） | `std/zset_table` O(log N) 增删改与 Top-N 区间查询 |
| `game-room-server` | 游戏房间服（S7-#56） | 一房间一 Actor 故障隔离与独立状态步进 |
| `server-config-patterns` | 多环境配置叠加（S7-#57） | `std/config` 多层配置合并、必填校验与类型读取 |
| `config-as-code-rules` | 规则表热切换与回滚（S7-#57） | 编译期常量规则表 + Actor 零停机版本切换/回滚 |
| `cache-and-ratelimiter` | TTL 缓存与限流（S7-#58） | `std/cache_table` 毫秒 TTL、LRU 淘汰与命中率统计 |
| `async-job-queue` | 异步任务队列（S7-#58） | 重试配额控制、死信（DLQ）统计 Actor |
| `port-external-worker` | Port 外部进程隔离池（S7-#59） | `std/port` 子进程交互入口 + 崩溃补位/熔断监督 Actor |
| `auth-session-starter` | 认证会话签名（S7-#60） | `std/crypto` HMAC-SHA256 签名与常量时间验签 |
| `audit-log-event-log` | 防篡改审计日志（S7-#60） | `std/crypto` SHA-256 只追加哈希链与篡改检测 |
| `scheduled-cron-starter` | 周期定时调度器（S7-#60） | 时间桶幂等防重入调度 Actor |

## 运行与验证

```bash
# 运行全部 starter 冒烟与 TextMate 语法同步检查
python3 tests/integration/starters.py --cel target/debug/cel --check-grammar

# 单独运行某个 starter 的测试
cel test examples/starters/game-leaderboard
```
