# 语言参考

| 查询主题 | 入口 |
| --- | --- |
| 模块、注释、字面量、运算符、循环、模式、集合、函数、异常（`try / catch / after`）、`defer`、Actor 与形式化 EBNF 语法 | [.cer 语言参考](语言参考.md) |
| 优先级、绑定、泛型/trait/where、闭包、所有权、挂起、`?` 传播、可捕获局部异常 vs 不可捕获系统强杀与值布局预算 | [语义契约](语义契约.md) |
| 进程内非局部返回与显式异常抛出（`throw/1`、`raise/2`、`stacktrace/0`） | [异常语法与清理契约](语言参考.md#defer-清理) · [`exception` 模块 API](../api/exception.md) |
| Actor 创建、状态与 Handler | [Actor 语法](语言参考.md#actor消息与回复) · [本地 Actor 与服务开发](../services/actor.md) |
| Actor 消息、复制、资源与回收 | [Actor 数据所有权](Actor数据所有权与回收.md) |
| 请求、选择性接收、取消与迟到回复 | [Ref 规则](Ref与选择性接收.md) |
| Term 的稳定数据编码 | [UCT v1](Term二进制格式.md) |
| Shell 行协议及模块重载 | [Shell 手册](../guide/Shell.md) |

以 [源级回归](../../tests/stdlib/) 和 [动态执行门禁](../../tests/integration/dynamic-checks-windows.ps1)核对语言示例。后端专属能力、平台和构建限制见[执行器契约](../architecture/执行器共同约束与后端契约.md)。
