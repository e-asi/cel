# 运行时容量与高并发硬限制审计指南

本文沉淀 UCell 在高并发多核场景下排查“非本质硬编码上限与性能天花板”的静态审计方法、误报排除规则、典型盲区以及可复用的 AI 审计提示词。

## 一、边界划分：哪些该放开，哪些必须保留

### 必须保留的本质约束
- **基础资源配额**：原子表上限（atom table）、Actor 数量上限（`--max-actors`）、可配置表/资源槽位上限（如 `slot_dir` 代际位宽约束）。
- **协议规范与安全护栏**：RFC 协议默认帧大小（如 HTTP/2 `16 KiB` 帧载荷、TLS `16 KiB` 记录明文）、递归/嵌套深度防栈溢出保护、输入解压炸弹配额（可配置 `max_codec_bytes()`）。
- **调度公平性批大小**：单轮批处理上限（如 `ACTIVE_CALL_BATCH = 256`、`BLOCKING_DRAIN_BATCH = 256`、`dirty.len().min(128)`）——这类常数仅用于防止单队列饥饿，**不会拒绝请求**。
- **惰性 GC / 压缩触发阈值**：例如 `remote_ref.rs` 中 `imports.len() + bindings.len() > 4096` 触发清理死绑定，并非拒收上限。
- **编译器 ABI / 代码生成约束**：如寄存器/参数槽位（`MAX_PARAM_SLOTS`）、标量 JIT 块阈值等属于编译后端设计边界，不应与运行时并发配额混为一谈。

### 必须清理或自适应的非本质限制
- **写死固定线程数**：如 `.worker_threads(2)`、`EffectExecutor::unbounded(2)`、`file_workers: 2`，应按 `available_parallelism()` 自适应，且进程级共享重型运行时（如 Tokio Runtime），避免按「VM 数 × 核数」放大线程数。
- **无命名裸魔数上限**：直接写在 `if` 比较或链式 Builder 中的硬编码数字（如 `groups.len() >= 128`、`links.len() >= 1024`、`signals.len() >= 64`、`.max_incoming(32)`、`.read_buffer_size(limit.clamp(128, 8192))`、`.set_cache_size(2 * 1024 * 1024)`）。
- **全局单桶配额满额即拒收 / 杀 Actor**：如全局 `max_inflight` 满额直接报错导致监听 Acceptor 退出，或 `trap_exit` 信号队列满额直接杀死正在捕获退出信号的 Actor。
- **跨文件 / 跨 crate 上限脱节**：例如放开 HTTP/2 / HTTP/3 接收端 header 到 `256 KiB` 后，发送端准入校验（`protocols.rs`）仍停留在 `16 KiB`；或放开本地 `pg` 成员数后，分布式 `rpc_pg` 仍卡在 `65536`。

## 二、静态审计的 5 类核心模式

1. **线程池与并发度硬编码**
   - 搜索：`worker_threads`、`new_multi_thread`、`EffectExecutor::`、`thread::spawn`、`file_workers`、`available_parallelism`。
   - 同时核查线程池/Runtime 的生命周期：是进程级共享（`OnceLock`），还是 per-VM 创建导致多 VM 场景线程爆炸。
2. **网络协议栈 Builder 参数与流控窗口**
   - 通读 `http2` / `http3` / `ws` / `udp` / `tcp` / `tls` / `wire` 的服务端与客户端构造及准入校验代码。
   - 重点检查：`max_send_buffer_size`、`max_incoming`、`incoming_buffer`、`receive_window`、`send_window`、`max_concurrent_streams`、`max_header`、`read_buffer_size`、`DEFAULT_MAX_QUEUED_WRITES`。
   - 警惕**语义误用**：把 RFC 帧大小常量（如 `MAX_FRAME = 16 KiB`）误传给整个连接的发送/接收缓冲参数。
3. **非 `MAX_` 命名的隐性配额与缓冲**
   - 搜索：`BUDGET`、`CAPACITY`、`CAP`、`LIMIT`、`QUOTA`、`WINDOW`、`CACHE`、`set_cache_size`、`sync_channel`、`try_send`、`clamp(`。
4. **裸数字比较与异常退出路径**
   - 搜索：`.len() >= `、`.len() > `、`capacity reached`、`budget exceeded`、`stop_with_reason`、`Error::Limit`、`Error::Full`。
5. **跨 crate 上下游联动校验**
   - 修改任意入口/本地上限后，沿调用链追踪所有关联模块：
     - `cel-protocol` / `http2.rs` / `http3.rs` ↔ `std_io/protocols.rs` `admission()`
     - `scheduled_actor/pg.rs` ↔ `cel-distributed/src/rpc_pg.rs`
     - `cel-distributed/src/rpc_groups.rs` ↔ `cel-distributed/src/rpc_pg.rs` `REPLY_LIMIT`
     - `scheduled_actor.rs` `max_actors` ↔ `wait_registry.rs` `MAX_CAPACITY`
     - `cel-eval` `MAX_SOURCE_BYTES` ↔ `celc-lexer` `MAX_SOURCE_BYTES`

## 三、扫描器常见踩坑

- **遇到 `#[cfg(test)]` 就提前截断文件**：部分核心文件（如 `actor_lifecycle.rs`）在文件顶部声明 `#[cfg(test)] mod xxx_tests;`，如果脚本在第一处 `#[cfg(test)]` 就 `break`，会直接跳过整份生产代码。
- **把分片数误读为对端数**：阅读分片配额代码（如 `rpc.rs` `WaitingTable`）时，必须核实除数来源（CPU 自适应分片数 vs. 实际 peer 数）及是否存在 `steal_quota` 跨分片借用机制。
- **未核实告警规则或单测假设**：声称“删除指标破坏 Prometheus 告警”前必须先在仓库内 `git grep` 确认实际引用。

## 四、可复用 AI 审计提示词

> 请对 `src/` 下所有 crate 做一次面向现代多核高并发场景的硬编码限制与性能天花板审计。不要只搜 `MAX_` 常量，必须按以下 5 类模式逐一排查并阅读上下文代码（注意不要在文件顶部的 `#[cfg(test)] mod ...;` 处截断扫描），给出文件路径、行号、当前值、是否真正拒绝/限流、以及修改建议：
>
> 1. **线程池与并发度**：搜索 `worker_threads`、`new_multi_thread`、`EffectExecutor::`、`thread::spawn`、`file_workers`、`available_parallelism`，检查是否存在固定小线程数或 per-VM 重复创建重型 Runtime。
> 2. **网络协议栈与流控**：通读 `http2` / `http3` / `ws` / `udp` / `tcp` / `tls` / `protocols.rs` 的构造和准入代码，检查窗口、并发流、缓冲区、证书/Header 准入上限，以及客户端/服务端对称性。
> 3. **非 `MAX_` 命名配额与通道**：搜索 `BUDGET`、`CAPACITY`、`LIMIT`、`QUOTA`、`WINDOW`、`set_cache_size`、`sync_channel`、`clamp(`。
> 4. **裸数字比较与杀 Actor 路径**：搜索 `.len() >=`、`.len() >`、`capacity reached`、`budget exceeded`、`stop_with_reason`、`Error::Limit`。
> 5. **跨 crate 一致性**：核对本地与分布式、入站与出站、Lexer 与 Eval、Actor 上限与 WaitRegistry 上限是否对齐。
>
> 明确区分：需要移除/放开的“非本质硬限制” vs. 应保留的“调度公平性批大小 / 惰性 GC 触发阈值 / RFC 协议规范 / ABI 约束”。
