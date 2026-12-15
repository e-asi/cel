# Cel 安全威胁模型与权限边界

本文档定义 Cel 运行时、分布式节点、发布包与工具链的信任边界、默认安全约束与 CLI 权限矩阵。

## 1. 信任边界与设计原则

1. **进程内无 GC 隔离**：每个 Actor 拥有独立邮箱、预算配额（`--memory-bytes`、`--max-depth`、`--mailbox-capacity`）与 RC 引用计数堆，单个 Actor 崩溃或超出预算不会破坏同一 VM 内的其他 Actor。
2. **默认显式能力授权**：环境变量默认不暴露给业务代码（需 `--allow-env NAME`）；文件 I/O 受 `--io-root DIR` 沙箱约束（可通过 `--no-io` 全局关闭）；签名发布包加载与热升级必须显式配置 `--spawn-trust` / `--upgrade-trust` Ed25519 公钥与单调递增版本号下限。
3. **内网分布式信任模型**：分布式节点默认面向可信内网部署，采用共享 Cookie 准入（`--cookie-env VAR`；`--local-dev` 仅允许 `127.0.0.1` 回环开发）。热路径采用自定义轻量二进制协议 `CELACT06`（零额外哈希开销），仅在显式携带分布式追踪上下文时升级为 `CELACT07` TLV + 4 字节 CRC32 校验。
4. **外部进程隔离（Port）**：原生不安全代码或外部工具（如编译器、数据库客户端、FFI 适配）应通过外部子进程隔离运行，防止崩溃或内存损坏扩散到 Cel VM。
5. **供应链完整性**：`cel get-deps` 将本地路径依赖与 Git 依赖的目录内容计算确定性 SHA-256 摘要写入 `cel.lock`；后续构建若检测到依赖树摘要不匹配，将拒绝继续构建。

## 2. CLI 权限与资源边界对照表

| 能力 / 边界 | CLI 选项 | 默认值 | 适用命令 | 说明 |
| --- | --- | --- | --- | --- |
| 文件与网络 I/O | `--no-io` / `--io-root DIR` | 启用，根目录 `.` | `run`, `eval`, `run-project`, `serve`, `serve-node`, `test` | `--io-root` 限制文件访问根目录；`--no-io` 彻底禁用 I/O |
| 环境变量暴露 | `--allow-env NAME` | 全部禁止 | `run`, `eval`, `run-project`, `serve`, `serve-node` | 可重复指定；未列出的变量 `os:getenv` 返回 `None` |
| Actor 内存上限 | `--memory-bytes N` | 运行时默认上限 | 全部执行命令 | 超限时触发 `MemoryExceeded` 故障，不发生 OOM 崩进程 |
| 调用栈深度上限 | `--max-depth N` | 运行时默认上限 | 全部执行命令 | 防止无限递归导致宿主栈溢出 |
| 输出字节上限 | `--output-bytes N` | 运行时默认上限 | 全部执行命令 | 限制单次执行 stdout/JSON 序列化体积 |
| 全局 Atom 表上限 | `--max-atoms N` | `1048576` | 全部执行命令 | 防止动态 Atom 注入耗尽进程内存 |
| 局部 Actor 数量上限 | `--max-actors N` | `1048576` | 全部执行命令 | 防止 fork-bomb 型 Actor 泄漏 |
| 单 Actor 邮箱上限 | `--mailbox-capacity N` | 无界（可设上限） | 全部执行命令 | 防止慢消费者导致邮箱无限堆积 |
| 节点准入凭证 | `--cookie-env VAR` / `--local-dev` | 必须显式二选一 | `run`, `serve-node`, `shell`（带 `--node`） | 生产环境使用 `--cookie-env` 读取共享密钥 |
| 远程流量信用窗口 | `--node-credit-frames N` / `--node-credit-bytes N` | `64` 帧 / `4 MiB` | `run`, `serve-node`, `shell` | 帧级与字节级背压，防止对端洪泛 |
| 签名发布包信任根 | `--spawn-trust ID=PUB` / `--spawn-min-counter N` | 禁止未签名包 | `serve-node` | Ed25519 验签 + 防回滚计数器 |
| 热升级信任根 | `--upgrade-trust ID=PUB` / `--upgrade-min-counter N` | 禁止未签名升级 | `serve`, `serve-node`, `run --service` | 仅允许受信任发布者且版本号单调递增的 `.cpr` 包 |
| 服务控制白名单 | `--control-handler Actor::Handler` | 空 | `run --service`, `run-project --service` | 仅允许白名单 Handler 接收控制面指令 |
| 外部 Port 隔离 | `--allow-port CMD` / `--max-ports N` | 禁止未授权外部进程 | `run`, `serve`, `serve-node` | 外部子进程白名单与并发数量上限 |

## 3. 已知非目标与部署建议

- **公网裸奔不是目标**：Cel 分布式节点协议（`CELACT06`/`CELACT07`）设计用于内网低延迟通信；如需跨公网或跨不可信机房互联，建议部署在 WireGuard / IPsec / 网格 VPN 隧道之上。
- **NIF（原生共享库）与宿主同进程**：加载自定义 C/Rust NIF 拥有与 VM 进程相同的操作系统权限；不可信第三方原生逻辑应改用 `std::port` 外部子进程隔离。
- **Crash Dump 敏感数据**：发生不可恢复异常时生成的 crash dump 不应直接暴露到公网监控端点，应仅限于运维内网收集。
