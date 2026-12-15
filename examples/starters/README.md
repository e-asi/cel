# Cel 生产级 Starter 模板矩阵（`examples/starters/`）

每个目录都是一个完整的标准 Cel 工程（`cel.config` + `src/` + `tests/` + `verify.cjs`），均由 CI 门禁脚本 `tests/integration/starters.py` 自动发现并强制执行**四重门禁**：

1. **Stdlib-only 规范**：`.cer` 源码只能调用 `stdlib/std/` 下的标准库模块，禁止直调底层 `std::*` 内建函数。
2. **`cel check <dir>`**：静态检查零报错。
3. **`cel test <dir> --json`**：单元测试全部通过且 `passed >= 1`。
4. **`node <dir>/verify.cjs --cel <cel>`**：端到端真实运行/协议冒烟验证通过。

## 目录约定

```
examples/starters/<starter-name>/
  cel.config           # 标准工程配置（{app, ...}, {entry, ...}, {src_dirs, ["src"]}）
  src/<module>.cer     # 核心实现（仅调用 std/* 标准库模块）
  tests/main_test.cer  # 可独立通过 `cel test` 运行的确定性验收测试
  verify.cjs           # 真实启动、协议交互与输出校验脚本
```

## 模板清单（22 个）

| 模板 | 对应场景 / 路线图 | 核心能力 |
|---|---|---|
| `cli-tool` | CLI 运维工具（S7-#60） | `std/os` 命令行参数解析、`os:getenv` 环境读取、`--json` 输出与 `--fail` 错误码 |
| `actor-supervisor` | 有状态 Actor 监督（S7-#60） | `actor` / `spawn` / `call` 与状态管理 |
| `otp-dual-style` | OTP 双风格对照（S7-#60） | Erlang 箭头风格与 Rust 块风格 Actor 在 `std/supervisor` 下统一监督互操作 |
| `http-service` | Web API 服务（S7-#54） | 真实 `std/tcp` + `std/http` 监听、`/healthz`、`/readyz`、`/metrics`、W3C Trace 中间件与优雅停机 |
| `tcp-binary-gateway` | TCP 二进制网关（S7-#54） | 真实 `std/tcp` 监听 + 4 字节大端长度前缀帧 + 心跳 + 令牌桶限流 Actor |
| `websocket-chat-gateway` | WebSocket 实时聊天网关（S7-#55） | 真实 `std/ws` 监听/回环 + `std/pg` 房间成员管理 + 慢消费者背压丢弃保护 |
| `quic-stream-server` | QUIC / HTTP/3 流式服务（S7-#55） | `gen-cert.sh` CA/叶子 TLS 证书 + 真实 `std/http3` QUIC 客户端/服务端流式回环 |
| `game-leaderboard` | 游戏排行榜（S7-#56） | `std/zset_table` + `std/cache_table` 热点缓存 + `std/dets` 磁盘快照落盘 + 200 玩家压测 |
| `game-room-server` | 游戏房间服（S7-#56） | 真实 `std/supervisor`（OneForOne + Permanent）房间崩溃隔离 + 断线重连令牌恢复 |
| `game-mmo-zone` | MMO 大世界分片地图服（S7-#56） | Zone 分片 Actor + `std/ets` 实体表 + AOI 视距广播过滤 |
| `server-config-patterns` | 多环境配置叠加（S7-#57） | `std/config` 多层配置合并、必填校验与类型读取 |
| `config-as-code-rules` | 规则表热切换与回滚（S7-#57） | 编译期常量规则表 + Actor 零停机版本切换/回滚 |
| `cache-and-ratelimiter` | TTL 缓存与限流（S7-#58） | `std/cache_table` 毫秒 TTL、LRU 淘汰与命中率统计 |
| `async-job-queue` | 异步任务队列（S7-#58） | 重试配额控制、死信（DLQ）统计 Actor |
| `distributed-cluster-starter` | 分布式集群节点（S7-#58） | `std/distributed` 拓扑快照 + `std/crypto` HMAC-SHA256 发现令牌 + 主备故障切换 |
| `port-external-worker` | Port 外部进程隔离池（S7-#59） | 真实 `std/port` 子进程交互（`--allow-port /bin/cat`）+ 崩溃补位/熔断监督 Actor |
| `port-watch-rebuild` | 文件监听自动重建（S7-#59） | 真实 `std/port` 拉起 `cel watch --once --json` + 防抖去重调度 Actor |
| `file-upload-starter` | 分块文件上传（S7-#60） | 上传配额检查 + `std/fs` 落盘写入 + `std/crypto` 流式 SHA-256 摘要校验 |
| `rolling-upgrade-starter` | 滚动升级与回滚（S7-#60） | 有状态 Actor v1→v2 在线 schema 迁移 + 回滚快照恢复 |
| `auth-session-starter` | 认证会话签名（S7-#60） | `std/crypto` HMAC-SHA256 签名与常量时间验签 |
| `audit-log-event-log` | 防篡改审计日志（S7-#60） | `std/crypto` SHA-256 只追加哈希链与篡改检测 |
| `scheduled-cron-starter` | 周期定时调度器（S7-#60） | 时间桶幂等防重入调度 Actor |

## 运行与验证

```bash
# 运行全部 22 个 starter 的四重门禁与 TextMate 语法同步检查
python3 tests/integration/starters.py --cel target/debug/cel --check-grammar

# 单独运行某个 starter 的单元测试或端到端冒烟
cel test examples/starters/http-service
node examples/starters/http-service/verify.cjs --cel target/debug/cel
```
