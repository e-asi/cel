# 系统源码

每个目录是一个 Cargo package，包名和 crate 依赖关系由各自的 `Cargo.toml` 定义。

| 职责 | 入口 |
| --- | --- |
| 命令行与源码执行 | [cel-cli](cel-cli/)（统一主入口）、[cel-eval](cel-eval/)、[celc-cli](celc-cli/)（底层调试兼容） |
| 编译器 | [lexer](celc-lexer/)、[parser](celc-parser/)、[HIR](celc-hir/)、[MIR](celc-mir/)、[多文件项目与打包](celc-project/) |
| VM、JIT、Actor 和调度 | [cel-nested-vm](cel-nested-vm/)（Tier 0 + Tier 1 Cranelift JIT）、[cel-runtime](cel-runtime/)、[cel-scheduler](cel-scheduler/)、[cel-mailbox](cel-mailbox/)、[cel-supervisor](cel-supervisor/) |
| 系统能力与节点通信 | [cel-io](cel-io/)、[cel-net](cel-net/)、[cel-tls](cel-tls/)、[cel-distributed](cel-distributed/)、[cel-noded](cel-noded/) |
| 原生 ABI、NIF、加载和热更新 | [cel-abi](cel-abi/)、[cel-nif](cel-nif/)、[cel-value-runtime](cel-value-runtime/)、[cel-loader](cel-loader/)、[cel-upgrade](cel-upgrade/)、[cel-release](cel-release/) |

系统层提供文件、网络、计时、消息、资源管理和需要原生实现的原语。接口入口见 [Rust 运行时与 C ABI](../docs/runtime-api/README.md) 和 [.cer 系统原语 API](../docs/runtime-api/system-primitives.md)。使用这些能力组合出来的新公共 API 默认用 [`.cer` 标准库](../stdlib/README.md)实现。组件关系见[架构文档](../docs/architecture/README.md)，同包的 Rust 单元测试和跨层验证见[测试入口](../tests/README.md)。
