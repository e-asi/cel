# Erlang / OTP 标准库对齐与模块别名定论

本文档明确 Cel 标准库与 Erlang / OTP 常用模块的对应关系、重名模块的 **Canonical（推荐主名）与 Alias（兼容别名）**，以及逐项「补 / 已有替代 / 不做」的最终定论（路线图任务 #62）。

## 1. 重名模块：Canonical（主名）与 Alias（别名）

| 领域 | Canonical 主名（推荐） | Alias 别名（保留） | 说明 |
|---|---|---|---|
| 核心转换 | `cel`（`stdlib/std/cel.cer`） | — | 对标 Erlang `erlang` 模块，提供 `atom_to_string`、`string_to_atom`、`string_to_existing_atom`、`atom_count`、数值字符串互转 |
| 异常与堆栈 | `exception`（`stdlib/std/exception.cer`） | 内建 `throw/1`、`raise/2` | 对标 Erlang `erlang:throw/1`、`erlang:raise/3`、`erlang:error/1` 与 `:Stacktrace`，提供 `throw/1`、`raise/2`、`stacktrace/0` |
| 列表/序列 | `lists` | `list` | Erlang 习惯用 `lists`；`list` 保留用于链式 `List<T>` 专用辅助 |
| 集合 | `sets` | `set` | Erlang 习惯用 `sets`；`set` 保留兼容 |
| 内存表 | `ets`（通用入口） | `table`、`ordered_set_table`、`bag_table`、`duplicate_bag_table`、`cache_table`、`zset_table` | `ets` 对标 Erlang OTP 习惯；细分表模块提供特定数据结构特化 API |

## 2. Erlang 常用模块逐项定论

| Erlang 模块 | Cel 状态 | 替代方案 / 定论 |
|---|---|---|
| `erlang`（基础转换） | ✅ **已补** | `cel`（`cel:atom_to_string`、`cel:string_to_atom`、`cel:string_to_existing_atom`、`cel:string_to_integer` 等） |
| `erlang`（异常 `throw` / `error` / `exit` / `raise`） | ✅ **已补** | 四段式 `try ... of ... catch Class:Reason[:Stack] -> ... after ... end` + `defer` 词法逆序清理 + [`exception`](exception.md)（`throw/1`、`raise/2`、`stacktrace/0`）+ `process:exit_self/1`（本地可捕 `'exit'`）与 `process:exit(pid, 'kill')`（外部不可捕强杀） |
| `array` | ❌ **不做独立模块** | Cel 原生提供定长栈数组 `[T; N]` 与动态连续向量 `Vec<T>`（已支持 `v.push`/`v.pop`/`v.len`/`v[i]`），性能与类型安全均优于 Erlang `array` |
| `dict` | ❌ **不做独立模块** | 已被 Erlang 自身弃用；Cel 原生提供 `Map<K, V>`（支持 `m.get`/`m.put`/`m.has`/`m.remove`）与 `maps` 模块 |
| `error_logger` | ❌ **不做独立模块** | 已被 OTP 21+ 弃用并替换为 `logger`；Cel 已提供 `logger` 模块（含 `CEL_LOG_LEVEL` 全局阈值、`set_level`、KV 与 JSON 行输出） |
| `gen_event` | ❌ **暂不做独立行为** | 事件广播与多订阅者分发在 Cel 中统一用 `pg`（进程组）+ 具名 Actor handler 实现，类型更安全 |
| `proc_lib` | ❌ **不做独立模块** | 同步启动握手与初始化门控已内置在 `supervise_start` + `supervisor` 中，无需额外 `proc_lib` 封装 |
| `digraph` | ❌ **不做核心内置** | 属于专用图论算法库，后续以社区/第三方包形式提供，不进入语言核心标准库 |
| `qlc` | ❌ **不做** | 依赖 Erlang parse_transform 动态查询重写；Cel 采用 `ets:match_object` / `ets:select` 与推导式 `[x || x <- xs, cond]` |
