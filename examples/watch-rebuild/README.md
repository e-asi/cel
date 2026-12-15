# watch-rebuild 示例

演示如何通过 `std/port`（外部进程隔离）启动 `cel watch` 监视源码目录变化，并以行分帧（NDJSON）接收变更事件，用于自动化增量编译与热重载闭环。

## 运行方式

```bash
cel run-project examples/watch-rebuild main --allow-port cel
```

说明：
- `--allow-port cel` 显式授权运行 `cel` 作为受隔离的 Port 外部进程。
- 若关闭 Port 或宿主 Actor 退出，运行时会自动终止对应子进程，避免孤儿进程泄漏。
