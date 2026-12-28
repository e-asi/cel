# Erlang / OTP 到 Cel 迁移指南

本文档面向熟悉 Erlang/OTP 的工程师，提供语法、标准库、并发模型、热升级与运维工具的直接对照与迁移路径。

## 1. 核心理念差异

| 维度 | Erlang / BEAM | Cel / UCell |
| --- | --- | --- |
| 类型系统 | 动态类型 + Dialyzer 可选检查 | 静态强类型 + 局部类型推导（编译期捕获字段/消息类型错误） |
| 内存管理 | Per-process GC | 无 GC / 确定性 RC + 写时复制（CoW）+ Cranelift JIT |
| 错误与异常 | `{ok, V}` / `{error, R}` + `try ... of ... catch ... after ... end` | 常态业务错误用 `Result<T, E>` / `Option<T>` + `?`；局部容错与收尾用 100% 对齐 Erlang 的四段式 `try ... of ... catch ... after ... end` + 词法 `defer` |
| 语法风格 | Erlang 风格 | Erlang 风格为主（默认），同时支持 Rust 风格块语法；可用 `cel fix --style erlang\|rust` 统一 |
| 分布式协议 | Erlang Distribution | 自定义轻量二进制协议 `CELACT06`（零开销热路径）+ `CELACT07`（按需 W3C Trace TLV） |

## 2. 语法与常用函数对照

- **模块与导出**：`module foo.` + `export [bar/1].`（或 `export_all.`）与 Erlang `-module` / `-export` 一一对应。
- **默认内置函数（自动导入）**：`std/cel.cer` 自动以最低优先级导入 `hd/1`、`tl/1`、`length/1`、`reverse/1`、`append/2`、`member/2`、`max/2`、`min/2`、`abs/1`；模块内同名定义自动覆盖。
- **布尔运算**：推荐 `andalso` / `orelse` / `not`（亦可使用 `cel fix --style erlang` 自动将 `&&`/`||` 转为 `andalso`/`orelse`）。
- **异常捕获与资源收尾（`try ... of ... catch ... after ... end`、`exception` 与 `defer`）**：
  - **四段式语法一致**：支持完整的 `try Exprs [of Pat [when Guard] -> Body; ...] [catch Class:Reason[:Stack] [when Guard] -> Handler; ...] [after Cleanup] end`（至少包含 `catch` 或 `after` 之一；`of` 失配抛 `'error':'try_clause'` 且跳过同级 `catch` 直达同级 `after`）。
  - **强制显式类别（修复 Erlang 裸 `catch` 漏捕陷阱）**：Erlang 中省略类别写 `catch Reason ->` 只捕获 `'throw':Reason` 而静默漏掉 `'error'`/`'exit'`；Cel 规定 `catch` 子句必须写 `ClassPat:ReasonPat[:StackVar]`（`ClassPat` 取 `'error' | 'exit' | 'throw'`，可选 `:StackVar` 按需绑定 `String` 堆栈，未绑定时零堆分配），唯一简写为全通配 `catch _ -> ...`（裸写 `catch 'badarith' ->` 直接报 `E_PARSE`）。
  - **抛出与退出对齐**：`erlang:throw(Tag)` $\rightarrow$ `exception:throw(Tag)`（或 `throw(Tag)`，顶层未捕获自动转为 `'error':'nocatch'`）；`erlang:raise(Class, Reason, _)` / `erlang:error(Reason)` $\rightarrow$ `exception:raise(Class, Reason)`；单参本地退出 `exit(Reason)` $\rightarrow$ `process:exit_self(Reason)`（可被同进程 `catch 'exit':Reason` 拦截并运行 `after`/`defer`）；双参外部强杀 `exit(Pid, kill)` $\rightarrow$ `process:exit(pid, 'kill')`（不可被任何 `catch`/`after`/`defer` 拦截，投递 `'DOWN'` `'killed'`）。
  - **`defer` 词法收尾**：在资源获取处直接写 `defer close(fd)` 或 `defer { step1(), step2() }`，编译器将其从右向左唯一折叠为嵌套 `try ... after ... end`，在正常返回、`return`、`?`、`break`/`continue` 及一切可捕获运行时故障下严格按 LIFO 逆序执行（且编译期禁止 `after`/`defer` 内向外 `return`、`?` 或跳出外层循环）。
- **二进制位语法与推导式**：完整支持 Erlang 风格的整字节边界内 `1..=64` 位任意位宽位域构造与模式匹配（如 `<<Fin:1, Rsv:3, Op:4, Len:24/big, Delta:12/big-signed, Pad:4, Body:Len/binary>>`）、`big`/`little`/`native`、`/utf8`、`/utf16`、`/utf32` 以及分段二进制推导式 `<<Out || <<Pat>> <= Bin>>`（要求连续整数位域组总位数为 8 的倍数）。
- **交互式 Shell**：`cel shell` 启动时自动加载当前目录或 `$HOME/.cel/` 下的 `user_default.cer`，并提供 `h()`、`q()`、`l(Mod)`、`pwd()`、`ls()`、`cd(Dir)`、`memory()` 快捷别名。

## 3. OTP 行为模式对照

| Erlang / OTP | Cel 对应实现 | 说明 |
| --- | --- | --- |
| `gen_server` | `behaviour(gen_server).` 或 `actor Name { ... }` | 支持 C1M 编译期零开销单态化 `gen_server` 与传统强类型 `actor` |
| `supervisor` | `std/supervisor.cer` | 支持 `one_for_one` / `one_for_all` / `rest_for_one` 与重启强度限制 |
| `erlang`（异常与堆栈） | `std/exception.cer` + `process:exit_self/1` | `exception:throw/1`、`exception:raise/2`、`exception:stacktrace/0` |
| `sys` | `std/sys.cer` | `get_status/1`、`suspend/1`、`resume/1`、`is_suspended/1`、`trace/2`、`get_state/1` |
| `ets` | `std/ets.cer` | 进程外并发 KV 表（`new`, `insert`, `lookup`, `delete`） |
| `pg` | `std/pg.cer` | 跨节点进程组同步与组播 |
| `rpc` / `erpc` | `std/erpc.cer` + `cel-distributed` | 自定义轻量二进制协议 RPC，支持背压与按需 `traceparent` 传播 |
| `logger` | `std/logger.cer` | 结构化日志 + W3C `traceparent_format/3` / `traceparent_parse/1` |
| `observer` | `--observer IP:PORT` | 内置 HTTP/WebSocket 实时 VM Observer |
| `eunit` / `ct` | `cel test` + `std/test.cer` | 断言失败自动输出结构化 diff 与调用栈，内置 `for_all_i64` 属性测试 |
| `rebar3` | `cel new / get-deps / compile / pack / release / upgrade` | 单一工具链，`cel.lock` 内置 SHA-256 目录树校验 |

## 4. 热升级与状态 Schema 演化

在 Erlang 中通过 `code_change/3` 手工迁移状态；在 Cel 中：
1. 使用 `cel release` 打包并 Ed25519 签名 `.cpr` 发布包。
2. 对跨版本状态与跨节点载荷使用 `cel-schema` 定义稳定 `field id` 与默认值，通过 `Schema::adapt` / `schema_bridge::decode_and_adapt` 自动完成前向加字段（填默认值）与回滚裁剪，类型不兼容时在切换前直接拒绝。
3. 使用 `cel upgrade --from OLD --check` 预检通过后再执行滚动切换。

## 5. 迁移检查清单

1. 用 `cel new <app>` 初始化项目，将 `.erl` 按模块迁为 `.cer`。
2. 为消息和状态补齐显式类型（`struct` / `enum` / `actor`），将裸 `catch Reason ->` 补全显式类别（如 `catch 'throw':Reason ->` 或 `catch 'error':Reason ->`）。
3. 运行 `cel fix --style erlang` 统一代码风格，运行 `cel test` 验证单测与属性测试。
4. 使用 `cel get-deps` 生成含 SHA-256 摘要的 `cel.lock` 并提交版本控制。
