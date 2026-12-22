# 测试与性能验收

## 验证哪个层次

| 范围 | 仓库入口 | 关键验收 |
| --- | --- | --- |
| Rust 单元及集成 | `cargo test --workspace --all-features --locked --no-fail-fast -- --test-threads=1` | 前端、值语义、邮箱、调度、资源、升级和协议组件。 |
| [.cer 标准库](../../tests/stdlib/) | `cel test tests/stdlib --json` | 可运行语法、集合、编解码、共享资源、OTP 封装。 |
| [系统原语](../../src/celc-project/tests/system_api_docs.rs) | `cargo test --locked -p celc-project --test system_api_docs` | 参考签名与注册表一致，宿主值 ABI 符号可查。 |
| Windows 语言动态执行 | `pwsh -File tests/integration/dynamic-checks-windows.ps1` | 源程序、Shell、异步、Ref、常驻 Actor 和输出。 |
| 打包与标准输出 | Windows 用 `tests/integration/stdout-checks-windows.ps1`，Linux 使用对应 `*-linux.sh`；交付物用 `cel compile` / `cel pack` / `cel escriptize` / `cel release`。 | Cranelift JIT 执行、便携包/脚本包/签名包校验、退出码、stdout 和故障（LLVM AOT 已退役）。 |
| 升级和契约 | [Windows 总门禁](../../tests/gate-windows.ps1)及 [CI](../../.github/workflows/runtime-s0.yml) | 受管 Actor 入口、签名状态迁移、异步恢复和检查点。 |
| 网络服务 | [TCP 服务](../../examples/tcp-service/README.md) · [HTTP 服务](../../examples/http-service/README.md) · [协调版本场景](../../examples/publish-batch/README.md) | 实际连接、TLS、请求失败、进程关闭与协议兼容。 |

测试运行在真实的平台工具链上（无需安装外部 `clang`）。构建任务导致本机页面文件或磁盘紧张时，可用 `-j 2` 降低 Cargo 构建并行度。测试的 `--test-threads=1` 控制测试进程内线程，与编译并行度不同。

## 核对文档中的例子

1. 从该文档指定的目录运行命令，模块例子的文件名和模块声明匹配。
2. 用 `--check` 验证前端，在实际运行时同时核对语言结果、stdout 和退出码。Actor 常驻例子还要验证第二次调用看到先前已提交的状态。
3. 涉及不同 JIT 帧执行方式的例子设置 `CEL_BACKEND_OBSERVABILITY=1`，配合 `--json` 确认 `backend` 与 `jitFrames`（`native-stack` / `resumable`）。
4. 网络和发布分别验证预检与真实运行。未执行真实 I/O 的结果只能作为配置或前端证据。
5. 收集当前源码的提交、平台、工具链、命令和结果。固定输出的跨平台示例需区分 LF、CRLF 和平台退出状态。

## 性能与复现

从[性能目录](../../tests/performance/README.md)选择具体负载。着重报告工作发生在哪一条路径，以及计时是否包含编译、排队、网络、业务处理和观测开销。

| 常用入口 | 建议记录 |
| --- | --- |
| [多发送者→单邮箱](../../tests/performance/actor-hot-room.py) | Worker、发送速率、处理完成吞吐、Probe 采样数、P50/P99、排队和窗口。 |
| [共享表与定时器](../../tests/performance/run-table-timer.ps1) | 表类型、数据规模、热点比例、读写组合、取消或到期负载、内存增量。 |
| [Web Observer](../../tests/performance/README.md#web-observer) | 观测开关、采样窗口、Actor 和表规模，以及观测开启时业务负载。 |
| [CRUD 历史配对](../../tests/performance/measure/README.md) | 版本、实际后端、预热、各操作口径和原始样本。使用历史 `--fuel` 的脚本要在对应旧基线复现，或先按当前 CLI 调整参数。 |

CI 的 Actor 性能冒烟用于发现功能和粗粒度回归。判断吞吐与尾延迟的变化应在固定机器、相同目标和实际并发下对照并保存原始样本。逻辑内存和 OS 工作集各自记录，`fuelUsed` 仅来自执行报告的工作量计数。不同版本的历史结果在发布时标明各自适用范围。[CI 性能门禁](../../.github/workflows/actor-runtime-perf-smoke.yml)

## 1.0 发布范围与验收入口

1.0 的业务参考场景为 [HTTP/JSON 服务](../../examples/http-service/README.md)。用同一份源程序验证受管 VM/JIT 执行、业务请求、连接生命周期、打包交付和优雅停机。

| 交付项 | 验收入口 |
| --- | --- |
| 服务入口和 I/O | 健康检查、请求头及正文界限、TCP/TLS。[HTTP 验收脚本与配置](../../examples/http-service/README.md) |
| 请求预算、监督与资源 | 请求期限和失败清理、连接关闭、Worker 重启。[资源检查](../../examples/http-service/resource-check.cjs) |
| 热更新 | HTTP 业务状态、版本兼容和旧代码回收。[在线更新检查](../../examples/http-service/online-update-check.cjs) |
| 分布式节点 | 发现、认证、远程消息、监视及跨节点更新预检。[节点检查](../../examples/http-service/node-check.cjs) · [协调发布示例](../../examples/publish-batch/README.md) |
| 部署诊断 | 状态输出、解压后的运行、退出时端口释放。[部署检查](../../examples/http-service/deployment-check.cjs) |
| 发行包复验 | 跨平台发行归档、`BUILD-INFO.json`、`SHA256SUMS.txt` 与参考服务冒烟测试。[发布打包指南](../deployment/发布打包指南.md) · [Windows 候选包](../deployment/Windows候选包.md) |

具体支持范围以[后端契约](../architecture/执行器共同约束与后端契约.md)、[打包架构设计](../system-design/packaging-and-distribution-architecture.md)与[完整 CLI](../guide/cli.md)为准。
