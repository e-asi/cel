# 编译与制品设计

## 流水线

```mermaid
flowchart LR
    Source[源码和配置] --> Frontend[词法、解析与宏]
    Frontend --> Link[链接模块和标准库]
    Link --> Check[类型、效果与所有权检查]
    Check --> MIR[类型化 MIR]
    MIR --> Sync[同步计算]
    Sync --> Cranelift[内嵌 Cranelift]
    Sync --> LLVM[LLVM IR 与独立链接]
    MIR --> Plan[Actor 与续延计划]
    Plan --> Managed[受管调度、等待与恢复]
    Plan --> Segments[可选 LLVM 检查点段]
    Segments --> Managed
```

| 阶段 | 检查与输出 | 实现入口 |
| --- | --- | --- |
| 源码输入与词法 | UTF-8、Token、源字节范围。格式化复用词法边界。 | [Lexer](../../src/celc-lexer/src/lib.rs) |
| 解析与宏 | 源级 AST，条件编译、宏、表达式优先级和声明。尾表达式、管道、模式、可选链等语法在前端规整或降级；递归深度与左结合链式表达式均在建树期按 `MAX_AST_DEPTH` 拦截并返回诊断。 | [Parser](../../src/celc-parser/src/lib.rs) |
| 模块发现和链接 | 文件名／模块名、导出名和元数、命名类型、宏依赖。选择入口可达代码和内嵌标准库。 | [项目加载器](../../src/celc-project/src/lib.rs) |
| 类型、效果、所有权 | 解析名义类型实例、校验计算类型与目标剖面、推导挂起、检查移动和借用。链接和降级过程按需重新检查特化产物。 | [受管准备](../../src/cel-eval/src/lib.rs) · [HIR](../../src/celc-hir/) · [效果](../../src/celc-effects/) · [所有权](../../src/celc-ownership/) |
| MIR | 类型化的值形状、寄存器、基本块和控制转移。把不同表面语法收敛到可被解释器与编译器消费的表示。 | [MIR](../../src/celc-mir/) |
| Actor 与续延计划 | 分配消息和状态身份。把可挂起运算变成带类型的请求、继续位置与活跃值。验证跨等待帧的表示和恢复条件。 | [Actor 编译](../../src/celc-actor/) · [异步 MIR](../../src/celc-async-mir/) · [异步准备](../../src/cel-eval/src/asynchronous.rs) |
| 后端 | Cranelift 原生栈 JIT、Cranelift 可恢复 JIT 与 MIR/字节码对照引擎。 | [Cranelift](../../src/cel-nested-vm/src/cranelift_jit.rs) · [受管执行器](../../src/cel-nested-vm/src/eval.rs) |

同步和异步走不同准备路径，但共享前端值、函数签名和语言规则。同步片段的尾类型先推导，再确定执行报告的结果形状。Actor 入口需要在形成执行计划时固定类型身份、Handler 参数与返回值、初始状态以及效果约束。编译器在降低 `?`、复杂赋值和挂起表达式时仍须保留源码的副作用顺序。

## 链接、类型身份和导出

项目发现阶段递归搜集源码模块，检查路径和模块重名。链接从所选入口或库模块开始，按导入、限定名和宏引用加载必要模块。标准库内嵌源码走同一链接和特化管线，别名最终解析到对应模块，避免重复定义类型。显式导出限制可链接符号，公开函数或类型的签名也需要可访问的类型。跨模块宏展开要纳入依赖识别，否则修改宏提供方后消费者可能沿用旧语义。

多子句函数的源顺序、模式守卫和兜底构成语义。编译器可按适用条件把常量分支转成直接查表，把可排序分支组织成搜索结构。接受优化的条件是保持匹配优先级、缺失键处理、守卫行为和求值次数。[多子句回归](../../tests/stdlib/multi_clause_test.cer) · [模式实现](../../src/celc-parser/src/list_patterns.rs)

单态化，把泛型函数、名义类型、关联类型的实际参数落实到具体类型与调用。聚合形状约束布局，借用与所有权检查分别覆盖普通调用、字段路径、闭包捕获和挂起边界。类型名称相似、字段数相同和 ABI 兼容是不同条件。远程和热更新另用明确的 Schema 或代码契约。

## 缓存及制品

| 产物 | 生产与读取 | 兼容边界 |
| --- | --- | --- |
| `.ccm` | `cel compile` 生成，包含模块身份、源码内容、版本与缓存元数据和校验字段。 | 源内容与编译选项参与命中。入口和库根仍重新链接校验，`cached` 不能直接换算为跳过的语义工作。读取器仍能识别旧 UCM 魔数。 |
| 项目检查缓存 | `cel check DIR` 在输出目录记录已通过模块的传递指纹。 | 当前流程先建立链接结果后查指纹。要求独立重验时用 `--force`。 |
| `.cpl`、`.cps` | `pack` 与 `escriptize` 打包入口、源码模块和元数据。目标 VM 在读包时验证结构、链接和编译。 | 内部格式带魔数、版本、边界和完整性校验。脚本包可带 shebang，读取器也识别历史 UCP。该校验负责识别损坏，发布授权使用签名发布契约。 |
| 原生 AOT | `build` / `build-project` 发射 LLVM IR 并连接目标平台的程序（文本与数值输出使用基于 `@putchar` 的内部 IR 辅助函数，跨 Windows MSVC UCRT 与 POSIX 统一链接）。 | 依赖 ABI、链接环境和对应值运行时。由独立同步入口承载。 |
| 原生段缓存 | 显式启用原生段时，为计划生成可加载映像及检查点入口。 | 按生成输入和目标查缓存，并核对实际映像和契约。启用优先方式时可在准备期选择 Cranelift。 |
| 签名发布包 | `release` 和 `bundle sign` 输出 `.cpr`。 | 宿主核验签名、内容、目标、计数器与入口契约后才能启用。 |

详细的格式与检查顺序见[模块与包实现](../../src/celc-project/src/bundle.rs)和[部署手册](../deployment/README.md)。相同源码在借用、挂起和平台 IO 支持上的差异见[后端契约](执行器共同约束与后端契约.md)。

## 诊断和排错

遇到错误时首先区分词法／解析、链接、类型、效果、所有权、降级／后端以及执行。用 `run FILE --check --json` 取得入口诊断，用 `check DIR --force --json` 排查库根和依赖。同步原生问题可以先发射 `emit-llvm`，再通过实际 `cel build` 验链接。需要确认执行器时配置 `CEL_BACKEND_OBSERVABILITY=1`，核对 JSON 的 `backend`、`jitFrames` 等字段。错误位置按入口与阶段提供，项目检查和单文件执行的诊断结构详见 [CLI](../guide/cli.md#check)。
