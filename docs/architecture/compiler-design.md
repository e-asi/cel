# 编译与制品设计

## 流水线

```mermaid
flowchart LR
    Source["源码和配置 (*.cer / cel.config)"] --> Frontend["词法、解析与宏"]
    Frontend --> Link["链接模块和内嵌标准库"]
    Link --> Check["单态化、类型、效果与所有权检查"]
    Check --> MIR["类型化 MIR / 异步状态机 MIR"]
    MIR --> Sync["同步计算计划"]
    Sync --> NativeStack["Cranelift 原生栈 JIT (native-stack)"]
    MIR --> Plan["Actor 与可挂起续延计划"]
    Plan --> Resumable["Cranelift 可恢复帧 JIT (resumable) + 受管调度"]
```

> **后端收敛说明**：早期实验性的外部 LLVM IR AOT 链路（`cel build`、`emit-llvm`）及动态 LLVM 检查点段（`--native-segments`）已正式退役。全栈统一收敛至内置 Cranelift JIT（原生调用栈 `native-stack` 与可恢复帧 `resumable`）及语义对照解释引擎，确保跨平台零外部 `clang` 依赖且消除双后端语义漂移。

| 阶段 | 检查与输出 | 实现入口 |
| --- | --- | --- |
| 源码输入与词法 | UTF-8、Token、源字节范围。格式化复用词法边界。 | [Lexer](../../src/celc-lexer/src/lib.rs) |
| 解析与宏 | 源级 AST，条件编译、宏、表达式优先级和声明。尾表达式、管道、模式、可选链等语法在前端规整或降级；递归深度与左结合链式表达式均在建树期按 `MAX_AST_DEPTH` 拦截并返回诊断。 | [Parser](../../src/celc-parser/src/lib.rs) |
| 模块发现和链接 | 文件名／模块名、导出名和元数、命名类型、宏依赖。选择入口可达代码和内嵌标准库。 | [项目加载器](../../src/celc-project/src/lib.rs) |
| 类型、效果、所有权 | 解析名义类型实例、校验计算类型与目标剖面、推导挂起、检查移动和借用。链接和降级过程按需重新检查特化产物。 | [受管准备](../../src/cel-eval/src/lib.rs) · [HIR](../../src/celc-hir/) · [效果](../../src/celc-effects/) · [所有权](../../src/celc-ownership/) |
| MIR | 类型化的值形状、寄存器、基本块和控制转移。把不同表面语法收敛到可被解释器与 JIT 编译器消费的表示。 | [MIR](../../src/celc-mir/) |
| Actor 与续延计划 | 分配消息和状态身份。把可挂起运算变成带类型的请求、继续位置与活跃值。验证跨等待帧的表示和恢复条件。 | [Actor 编译](../../src/celc-actor/) · [异步 MIR](../../src/celc-async-mir/) · [异步准备](../../src/cel-eval/src/asynchronous.rs) |
| 受管执行后端 | Cranelift 原生栈 JIT、Cranelift 可恢复 JIT 与 MIR/字节码对照引擎。 | [Cranelift](../../src/cel-nested-vm/src/cranelift_jit.rs) · [受管执行器](../../src/cel-nested-vm/src/eval.rs) |

同步和异步走不同准备路径，但共享前端值、函数签名和语言规则。同步片段的尾类型先推导，再确定执行报告的结果形状。Actor 入口需要在形成执行计划时固定类型身份、Handler 参数与返回值、初始状态以及效果约束。编译器在降低 `?`、复杂赋值和挂起表达式时仍须保留源码的副作用顺序。

## 链接、类型身份和导出

项目发现阶段递归搜集源码模块，检查路径和模块重名。链接从所选入口或库模块开始，按导入、限定名和宏引用加载必要模块。标准库内嵌源码走同一链接和特化管线，别名最终解析到对应模块，避免重复定义类型。显式导出限制可链接符号，公开函数或类型的签名也需要可访问的类型。跨模块宏展开要纳入依赖识别，否则修改宏提供方后消费者可能沿用旧语义。

多子句函数的源顺序、模式守卫和兜底构成语义。编译器可按适用条件把常量分支转成直接查表，把可排序分支组织成搜索结构。接受优化的条件是保持匹配优先级、缺失键处理、守卫行为和求值次数。[多子句回归](../../tests/stdlib/multi_clause_test.cer) · [模式实现](../../src/celc-parser/src/list_patterns.rs)

单态化把泛型函数、名义类型、关联类型的实际参数落实到具体类型与调用。聚合形状约束布局，借用与所有权检查分别覆盖普通调用、字段路径、闭包捕获和挂起边界。类型名称相似、字段数相同和 ABI 兼容是不同条件。远程和热更新另用明确的 Schema 或代码契约。

## 缓存及交付制品

各构建制品的现状边界与演进二进制格式（`CCM2` / `CPL2` / `CELX1` / `.cpr`）详见 [打包、分发与构建产物系统设计](../system-design/packaging-and-distribution-architecture.md)。

| 产物 | 生产与读取 | 兼容与安全边界 |
| --- | --- | --- |
| `.ccm` | `cel compile` 生成在 `cbin/` 下。当前 `CCM1` v2 记录模块身份、已验证源码、导出元数据与 FNV-1a 校验（目标架构演进为 `CCM2` 预编译二进制 Typed MIR，不再默认携带明文源码）。 | 源内容与编译选项参与缓存命中；读取器向下识别历史 `UCM1` 魔数。 |
| 项目检查缓存 | `cel check DIR` 在 `cbin/.check-cache.json` 记录已通过模块的传递依赖指纹。 | 传递闭包未变化时直接跳过重复类型检查；要求全量独立重验时加 `--force`。 |
| `.cpl`、`.cps` | `cel pack` 与 `cel escriptize` 打包入口清单与项目模块归档（`.cps` 带 `#!/usr/bin/env cel` 头与平台启动器）。目标 VM 在读包时校验完整性并链接 JIT 执行。 | 内部格式带魔数、版本和完整性校验，兼容读取历史 `.ucp`。完整性校验仅防传输损坏，跨信任域发布须走 `.cpr` 签名包。 |
| `.cpr` 签名发布包 | `cel release`（或 `cel upgrade`、`cel bundle sign`）输出 Ed25519 签名的 `cel-arb` 发布包。 | 宿主核验信任公钥签名、内容摘要、目标类型、单调反重放计数器与 `spawn-entries.txt` / Actor `code_change` 契约后才允许装入或切换。 |

详细的当前打包实现见 [模块与包实现](../../src/celc-project/src/bundle.rs) 和 [部署手册](../deployment/README.md)。相同源码在不同帧执行方式下的共同语义见 [后端契约](执行器共同约束与后端契约.md)。

## 诊断和排错

遇到错误时首先区分词法／解析、链接、类型、效果、所有权、MIR 降级以及运行期故障。用 `cel run FILE --check --json` 取得单文件入口精确行列诊断，用 `cel check DIR --force --json` 排查全项目库根和依赖，用 `cel check FILE --explain-jit` 或 `cel emit-mir FILE.cer` 核查 JIT 分层原因与同步 MIR 结构。需要确认实际运行后端时配置 `CEL_BACKEND_OBSERVABILITY=1` 配合 `--json`，核对报告中的 `backend`、`jitFrames` 等字段。项目检查和单文件执行的诊断结构详见 [CLI](../guide/cli.md#check)。
