# 分布式 Wire 协议、Reactor 向量写与信用流控

## 1. 概述

Cel 的跨节点 Actor 通信在设计上将**三层协议**与**数据面/控制面**清晰分层：

```mermaid
flowchart LR
    Val["逻辑值编码 (value_wire)\nCELVAL01 / CELVAL02\n架构无关逻辑描述符 + 128 位摘要"]
    --> Rpc["Actor 业务帧 (rpc_wire)\nCELACT06 (139B 固定头 + 名称 + 载荷)\n支持回复缓冲原地复用"]
    --> Trans["传输帧与握手 (transport)\nCELPHL03 握手 + CELPFR01 48B 封装"]
    --> React["共享非阻塞 Reactor (transport_reactor)\nmio + 空闲连接小帧直写 + BufferPermit"]
    --> Credit["双向累积信用流控 (rpc_credit)\n帧数 + 字节窗口 + 混合大小防饥饿发布"]
```

---

## 2. 跨边界逻辑值编码：`value_wire`（[value_wire.rs](../../src/celc-mir/src/value_wire.rs)）

与面向动态 `term::Term` 的 UCT v1（[Term二进制格式.md](../language/Term二进制格式.md)）不同，`value_wire` 面向强类型 Actor 消息、状态与检查点：

- **严格便携与无 ABI 污染**：不写入任何原生指针、内存偏移、结构体对齐填充、容量或 LLVM 聚合字节。
- **两代帧头**：
  - `CELVAL01`：携带完整逻辑描述符字符串（包含名义结构体/枚举名和字段顺序，不含指针宽度与对齐）；
  - `CELVAL02`：用 128 位描述符摘要替换内联完整描述符（`magic(8) + payload_len(4) + digest(16)`），大幅缩减每次消息传输的头部体积。
- **四重防 DoS 预算**：解码与编码受 `max_wire_bytes()`、`max_descriptor_bytes()`、`max_wire_nodes()` 和 `max_wire_depth()` 约束，且内部通过 `try_reserve` 防 OOM panic。

---

## 3. Actor 业务帧协议：`CELACT06`（[rpc_wire.rs](../../src/cel-distributed/src/rpc_wire.rs)）

### 3.1 帧结构与 28 种消息类型

`CELACT06` 固定头部 `HEADER = 139` 字节，随后紧跟 `name`（上限 `MAX_NAME_BYTES = u16::MAX`）和 `body`（上限 `MAX_BODY = 16 MiB`）：

| 字段 | 大小 | 作用 |
| --- | --- | --- |
| `MAGIC` | 8 B | 固定 `b"CELACT06"` |
| `kind` | 1 B | 28 种消息类型（`Lookup`/`Found`/`Call`/`CallContinuation`/`Reply`/`Error`/`Ping`/`Pong`/`Credit`/`Watch`/`Down`/`Link`/`LinkExit`/`Spawn`/`Stop`/`Group*`/`Release*`） |
| `reference` | 24 B | 3 × `u64`（`Reference::parts()` 请求关联 ID） |
| `actor` + `version` + `directory` | 16 + 4 + 32 B | 目标 Actor 类型标识、Schema 版本、目录哈希（控制面使用 `CONTROL_TYPE = u128::MAX`） |
| `handler` + `ttl` | 4 + 4 B | Handler 编号与相对 TTL（业务调用 `1..=60_000` ms，回复/通知必须为 `0`） |
| `route`（`RemoteActor`） | 16 + 8 + 8 + 8 B | `owner: NodeId`、`slot`、`generation`、`owner_epoch`（防止旧连接/旧代次消息误路由） |
| `name_len` + `name` + `body_len` + `body` | 2 + N + 4 + M B | 变长名称与载荷，严格拒绝尾部多余字节 |

### 3.2 零新分配编解码复用

- **解码原地复用（`decode_owned`）**：从接收帧 `Vec<u8>` 解析头部后，直接 `frame.copy_within(start..start+len, 0)` + `truncate(len)` 将载荷原地移至头部，复用原有堆分配。
- **回复原地编码（`encode_reusing_validated`）**：若回复载荷 `body` 原本来自接收帧且已有足够 `capacity >= HEADER + name.len() + body.len()`，在栈缓冲 `STACK_HEADER_CAP = 139 + 256` 拼好头部后 `copy_within` 右移载荷并写入头部，**零额外堆分配**。

---

## 4. 传输层安全策略与握手（[transport.rs](../../src/cel-distributed/src/transport.rs)）

握手协议 `CELPHL03`（`HELLO_VERSION = 3`，固定头 100 字节）与帧封装 `CELPFR01`（`FRAME_PREFIX(4) + ENVELOPE(44) = 48` 字节）独立演进；握手在管理线程/阻塞池完成，**绝不阻塞 Actor 调度器 Worker**。

| `TransportPolicy` | 行为与安全边界 |
| --- | --- |
| `Disabled`（默认） | 禁用明文节点会话 |
| `LocalDev` | 仅允许本机 loopback 双端，无共享密钥 |
| `Cookie` | 握手阶段对双方节点身份与随机 nonce 计算 32 字节 HMAC 认证（允许非 loopback），但业务流仍为明文 TCP（仅授权不加密） |
| `TlsRequired` | 生产强制 TLS/mTLS 配置（`PeerOptions::production_tls`），拒绝任何非 loopback 明文 TCP |

连接建立时双方对 `TransportLimits`（默认 `max_frame_bytes = 16 MiB`、`max_session_frames = 65_536`、`max_session_bytes = 256 MiB`）取交集生效。

---

## 5. 共享非阻塞 Reactor 与空闲连接直写（[transport_reactor.rs](../../src/cel-distributed/src/transport_reactor.rs)）

已建立的 TCP 连接通过 `Handle::adopt` 单向移交给共享 `mio` 非阻塞数据面 Reactor：

- **全局内存背压门禁（`BufferPermit`）**：Reactor 维护全局 `MEMORY = 128 MiB` 收发缓冲总预算，读/写缓冲分配和扩容必须持有 `BufferPermit`（Drop 时自动原子归还），超限立即返回 `Backpressure::Allocation`。
- **单轮公平限额**：单次事件轮询对每条连接限制 `TURN_BYTES = 512 KiB`、`TURN_CALLS = 32` 次系统调用，批量向量写单次最多 `WRITE_SLICE_CAP = 64` 个 `IoSlice`。
- **空闲连接小帧直写（`WriteFlight` 飞行栅栏）**：
  - 每条连接维护 `pending: Arc<AtomicUsize>` 写队列计数。
  - 当连接空闲（无待写队列）且单帧尺寸满足小帧上限（`<= 16 KiB`）时，提交线程在 `WriteFlight` 保护下直接将帧头和载荷作为两个 `IoSlice` 发起一次非阻塞向量写：
    - 若一次写完，直接记入 `idle_completions` 并生成本地发送回执，省去跨线程入队与 Reactor 唤醒；
    - 若发生部分写入或 `WouldBlock`，记录已写出字节偏移并将剩余部分交由 Reactor 续写，绝不破坏同连接帧顺序。

---

## 6. 双向累积信用流控（[rpc_credit.rs](../../src/cel-distributed/src/rpc_credit.rs)）

为避免慢消费者被快速发送方打爆内存，同时防止混合大小包场景下的流控死锁，每条连接运行会话级**双向累积信用窗口（`Credit`）**：

```rust
pub struct CreditConfig { pub frames: u64, pub bytes: u64 } // 默认 64 帧, 4 MiB（最小 1 MiB）
struct Credit {
    window: Grant,                                         // 本地配置的初始窗口
    tx_window: Option<Grant>, tx_grant: Grant, tx_spent: Grant,
    rx_spent: Grant, rx_released: Grant, rx_announced: Grant,
}
```

### 6.1 核心不变量与防死锁策略

1. **先授信后发数据**：首条双向 `Kind::Credit`（32 字节载荷）到达前（`tx_window.is_none()`），任何业务数据帧都会被 `take_rx` 以 `Error::Protocol` 拒绝。
2. **累积单调、幂等防伪造**：`accept_grant` 拒绝任何回退的 grant，也拒绝超出 `window + tx_spent` 上界的非法授信；重复收到同一份 grant 完全幂等，不会错误放大窗口。
3. **基于释放归属权（Custody Release）的授信**：只有当接收方真正消费并释放某条消息（`release_rx`）时，才会推进 `rx_released`；新授信额度恒为 `window + rx_released`。
4. **低水位与大包防饥饿触发（`needs_announce`）**：正常情况下小额释放会合并（coalesce）减少控制帧开销；但只要满足以下任一条件立即发布 `Kind::Credit`：
   - 累积待通告帧数 `>= window.frames / 2` 或字节数 `>= window.bytes / 2`；
   - 对端剩余可用帧数 `<= window.frames / 2`；
   - 对端剩余可用字节数 `<= min(MAX_BODY + 272, window.bytes / 2)`——**即使只释放了一条 100 字节的小消息，只要剩余空间已不足以容纳最大帧，也会立即发布授信，彻底消除大小包混跑时的窗口饥饿死锁**。

---

## 7. 源码索引

| 模块 | 源码位置 | 职责 |
| --- | --- | --- |
| 类型化逻辑值编码 | [value_wire.rs](../../src/celc-mir/src/value_wire.rs) | `CELVAL01`/`CELVAL02` 描述符、128 位摘要与四重解码预算 |
| Actor 业务帧编解码 | [rpc_wire.rs](../../src/cel-distributed/src/rpc_wire.rs) | `CELACT06` 28 种消息校验、`decode_owned` 与 `encode_reusing` |
| 传输策略与握手封装 | [transport.rs](../../src/cel-distributed/src/transport.rs) | `CELPHL03` 握手、`CELPFR01` 封装与 `LocalDev`/`Cookie`/`TlsRequired` |
| 共享非阻塞 Reactor | [transport_reactor.rs](../../src/cel-distributed/src/transport_reactor.rs) | `mio` 数据面、`BufferPermit` 128 MiB 预算、`WriteFlight` 空闲直写 |
| 双向累积信用流控 | [rpc_credit.rs](../../src/cel-distributed/src/rpc_credit.rs) | `Credit` 帧数/字节累积授信、幂等防伪造与混合包防饥饿策略 |
