# Erlang / OTP 到 Cel 迁移指南

本文档面向熟悉 Erlang/OTP 的工程师，提供语法、标准库、并发模型、热升级与运维工具的直接对照与迁移路径。

## 1. 核心理念差异

| 维度 | Erlang / BEAM | Cel / UCell |
| --- | --- | --- |
| 类型系统 | 动态类型 + Dialyzer 可选检查 | 静态强类型 + 局部类型推导（编译期捕获字段/消息类型错误） |
| 内存管理 | Per-process GC | 无 GC / 确定性 RC + 写时复制（CoW）+ Cranelift JIT |
| 语法风格 | Erlang 风格 | Erlang 风格为主（默认），同时支持 Rust 风格块语法；可用 `cel fix --style erlang\|rust` 统一 |
| 分布式协议 | Erlang Distribution | 自定义轻量二进制协议 `CELACT06`（零开销热路径）+ `CELACT07`（按需 W3C Trace TLV） |

## 2. 语法与常用函数对照

- **模块与导出**：`module foo.` + `export [bar/1].`（或 `export_all.`）与 Erlang `-module` / `-export` 一一对应。
- **默认内置函数（自动导入）**：`std/cel.cer` 自动以最低优先级导入 `hd/1`、`tl/1`、`length/1`、`reverse/1`、`append/2`、`member/2`、`max/2`、`min/2`、`abs/1`；模块内同名定义自动覆盖。
- **布尔运算**：推荐 `andalso` / `orelse` / `not`（亦可使用 `cel fix --style erlang` 自动将 `&&`/`||` 转为 `andalso`/`orelse`）。
- **二进制位语法与推导式**：完整支持 Erlang 风格的整字节边界内 `1..=64` 位任意位宽位域构造与模式匹配（如 `<<Fin:1, Rsv:3, Op:4, Len:24/big, Delta:12/big-signed, Pad:4, Body:Len/binary>>`）、`big`/`little`/`native`、`/utf8`、`/utf16`、`/utf32` 以及分段二进制推导式 `<<Out || <<Pat>> <= Bin>>`（要求连续整数位域组总位数为 8 的倍数）。
- **交互式 Shell**：`cel shell` 启动时自动加载当前目录或 `$HOME/.cel/` 下的 `user_default.cer`，并提供 `h()`、`q()`、`l(Mod)`、`pwd()`、`ls()`、`cd(Dir)`、`memory()` 快捷别名。

## 3. OTP 行为模式对照

| Erlang / OTP | Cel 对应实现 | 说明 |
| --- | --- | --- |
| `gen_server` | `actor Name { state { ... } on Handle(...) -> ... }` | 强类型消息协议，同步 `await call(...)` / 异步 `cast(...)` |
| `supervisor` | `std/supervisor.cer` | 支持 `one_for_one` / `one_for_all` / `rest_for_one` 与重启强度限制 |
| `sys` | `std/sys.cer` | `get_status/1`、`suspend/1`、`resume/1`、`is_suspended/1`、`trace/2`、`get_state/1` |
| `ets` | `std/ets.cer` | 进程外并发 KV 表（`new`, `insert`, `lookup`, `delete`） |
| `pg` | `std/pg.cer` | 跨节点进程组同步与组播 |
| `rpc` | `std/rpc.cer` + `cel-distributed` | 自定义轻量二进制协议 RPC，支持背压与按需 `traceparent` 传播 |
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
2. 为消息和状态补齐显式类型（`record` / `type` / `actor`）。
3. 运行 `cel fix --style erlang` 统一代码风格，运行 `cel test` 验证单测与属性测试。
4. 使用 `cel get-deps` 生成含 SHA-256 摘要的 `cel.lock` 并提交版本控制。
