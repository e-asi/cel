# Cel 文档

Cel 是一门静态类型的 Actor 语言。源码使用 `.cer`，工具链的主入口是 `cel`，节点发现由 `cel-noded` 提供。

核心导读三部曲：
- **设计初衷**：[《为什么设计 Cel：打破高并发服务端开发的“不可能三角”》](architecture/为什么设计Cel语言.md)——对比 Erlang、Go 与 Rust 的工程取舍，阐述 Cel 如何兼顾敏捷语法与长期可维护性、毫秒级编译与极低磁盘占用，并以高 CPU 与内存效率显著降低研发与物理服务器成本。
- **语言全景**：[《认识 Cel 语言：核心特性与编程模型导览》](architecture/Cel语言全景导览.md)——十分钟建立对模块语法、位域匹配、免生命周期确定性所有权、C1M 轻量并发与在线热升级工具链的完整心智模型。
- **库与生态**：[《Cel 标准库与官方生态全景：三层服务端组件矩阵》](architecture/Cel标准库与生态全景.md)——系统梳理 90 个内置标准库模块、`eWSrv` / `eWCli` / `eNet` / `eLog` / `gTimer` / `eSync` 六大零回退生产库以及 `e-asi` 官方纯 `.cer` 工程组件矩阵。

第一次使用 Cel？从[《Cel 趣学指南》](tutorial/README.md)开始，一步步做一个定时任务服务。

| 想做什么 | 从哪里读 |
| --- | --- |
| 了解语言初衷、跨语言取舍与服务器成本账 | [为什么设计 Cel：打破高并发服务端开发的“不可能三角”](architecture/为什么设计Cel语言.md) |
| 快速看懂语言核心特性与整体编程模型 | [认识 Cel 语言：核心特性与编程模型导览](architecture/Cel语言全景导览.md) |
| 了解三层标准库与 `e-asi` 官方组件选型 | [Cel 标准库与官方生态全景：三层服务端组件矩阵](architecture/Cel标准库与生态全景.md) |
| 安装、创建项目、检查和调试代码 | [快速开始与工程工具](guide/README.md) · [完整命令行参考](guide/cli.md) · [Shell](guide/Shell.md) |
| 核对语法和程序行为 | [语言参考索引](language/README.md) · [.cer 语言参考](language/语言参考.md) · [类型、所有权与挂起](language/语义契约.md) |
| 写 Actor、网络服务或多节点程序 | [Actor 与服务开发](services/README.md) · [Actor、监督与请求](services/actor.md) · [网络、服务与节点](services/network.md) |
| 查标准库签名和资源语义 | [标准库 API](api/README.md) · [标准库使用约定](api/使用约定.md) · [系统原语](runtime-api/system-primitives.md) |
| 选择构建产物、部署或热更新 | [构建与部署](deployment/README.md) · [签名发布与热更新](deployment/hot-update.md) |
| 嵌入 Rust、对接 C ABI 或编写 NIF | [宿主集成与原生扩展](embedding/README.md) |
| 理解编译器和运行时的设计 | [系统设计索引](architecture/README.md) · [底层实现原理（System Design）](system-design/README.md) |
| 跑回归、验证发布或复现基准 | [测试与性能验收](validation/README.md) |

调用签名、语法规则和运行时契约分别在对应入口集中维护。教程式步骤链接到这些参考页。各执行目标的能力差异见[后端契约](architecture/执行器共同约束与后端契约.md)。源代码位置、测试入口及配置含义随正文列出。
