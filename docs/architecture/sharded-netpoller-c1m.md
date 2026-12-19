# Cel 高性能高并发全协议网络架构设计（1 ～ 1,000,000 连接）

> 本文档是 Cel 网络与 Actor I/O 子系统的统一架构设计文档，覆盖：
> - **第一部分（已落地，`next_perf（Phase 1–7 + P2-1~P2-7 已落地）`）**：明文 TCP / HTTP/1.1 的统一无锁单路径 `SocketIo`、分片 `DirectPoller`、双独立时间轮与内联热路径。
> - **第二部分（待实施，Phase 5–7）**：全协议高性能高并发升级方案——一次性补齐 **TLS（加密 HTTP/1.1）**、**HTTP/2**、**HTTP/3（QUIC）**、**WebSocket**、**UDP** 的架构瓶颈与高并发改造。

---

## 第一部分：核心设计原则与已落地架构（明文 TCP / HTTP/1.1）

### 1.1 设计原则与硬性不变量

Cel 采用 **Actor 1-to-1 所有权模型**：每条连接/流在任意时刻由且仅由一个 Actor 拥有控制权（可通过 `controlling_process` 原子移交），Actor 退出时必须确定性回收其名下所有网络资源。

为了在 **1 连接低延迟** 与 **100K ～ 1M 连接高并发** 之间不存在性能悬崖，所有热路径与生命周期操作必须满足与总连接数 $N$ 无关的渐近复杂度：

| 操作 | 目标复杂度 | 架构硬性约束 |
| --- | --- | --- |
| 句柄查表（Lookup） | $O(1)$ wait-free | 分片两级分页数组（`ArcSwapOption`），零全局 `RwLock<HashMap>` |
| 句柄分配与回收 | $O(1)$ lock-free | 每分片无锁 ABA-safe 分页 freelist（`HandleAllocator`），零互斥锁、零 `getrandom` |
| 就绪挂载（`EAGAIN`） | $O(1)$，零堆分配 | 内联原子状态机（Go `pollDesc` 3 态）+ 复用唤醒 Hook |
| 就绪唤醒（`epoll_wait`） | $O(\text{ready})$，多核并行 | 每分片独立 `epfd`；轮询器只唤醒 Actor，业务读写与加解密在 Actor 自己的 Worker 核并行执行 |
| 超时注册 / 取消 / 触发 | $O(1)$ 插入/取消，$O(\text{expired})$ 触发 | **双独立时间轮**：I/O 时间轮与业务时间轮物理隔离，零全表扫描 |
| Actor 退出 / `adopt` | $O(\text{actor\_handles})$ | Actor 侧反向归属表（通常 1～2 个句柄），零全表扫描 |
| 高负载 I/O 公平性 | 有界尾延迟 | 周期性非阻塞轮询（每 32 个 slice）+ 空闲阻塞 `epoll_wait` |

### 1.2 参考架构与 Cel 融合

- **Go (`runtime/netpoll` + `fdMutex`)**：调度器 Worker 内嵌非阻塞/阻塞 `epoll_wait`；轮询器只负责把就绪 Actor 放入运行队列，绝不在轮询器里串行执行业务读写；`io_refs` + `IO_CLOSED_BIT` 无锁保护 `RawFd` 生命周期，防止 close 与 syscall 竞态。
- **Rust (`Tokio` + `mio`)**：原子就绪位图 + 代数句柄直编码进 `epoll_event.u64`；按需 `EPOLLOUT` 开关避免可写事件空转。
- **Erlang/BEAM (`erts_poll` + `prim_inet`)**：多分片 pollset 线性扩展多核；1-to-1 Actor 归属与 `controlling_process` 移交；独立后台线程池只处理真正阻塞的 OS 调用（文件/DNS），绝不阻塞非阻塞网络流量。

### 1.3 已落地核心能力（Phases 1–4 & Stages 1–4 & `c9d8cfe`）

```text
Cel 调度器 Workers (0..W-1)
  ├── 内联热路径 (owned_async):
  │     ├── TCP_READ  -> DirectTcp::try_read_or_arm_with  (即时命中: 零锁、零 Instant::now()、零堆分配)
  │     └── TCP_WRITE -> DirectTcp::try_write_or_arm      (即时命中: 零锁、零克隆; EAGAIN: 按需开 EPOLLOUT)
  ├── Worker 直连路径 (scheduled_actor):
  │     └── TCP_ACCEPT / TCP_CONNECT / TCP_CLOSE / TCP_READ_{EXACT,LINE,UNTIL}
  │         TCP_SET_NODELAY / TCP_NODELAY / TCP_LOCAL_ADDR / TCP_PEER_ADDR / controlling_process
  ├── 周期轮询 (每 32 slices): poll_shard_nonblocking(home_shard)
  └── 空闲阻塞 (StealOutcome::Empty): poll_shard_blocking(home_shard, next_io_deadline)

分片 DirectPoller (S = workers.next_power_of_two().clamp(1, 16) 个分片)
  └── DirectPollerShard[s] (#[repr(align(64))])
        ├── epfd: RawFd                   (EPOLLET，默认仅 EPOLLIN|EPOLLRDHUP，写背压时按需开 EPOLLOUT)
        ├── wake_fd: RawFd                (eventfd 精准唤醒阻塞中的 Worker)
        ├── io_wheel: HierarchicalWheel   (独立 I/O 时间轮，与业务 WaitRegistry 时间轮完全物理隔离)
        ├── DirectSocketTable             (两级分页 wait-free 数组，ArcSwapOption 零 Arc::clone 唤醒)
        └── HandleAllocator               (44-bit 版本号 + 20-bit 槽位无锁 ABA-safe 分页 freelist)
```

- **已验证成果（`c9d8cfe`，同机 2 vCPU）**：
  - `tcp_rtt_1conn`：**0.98x 原生 Rust**（与原生 Rust 持平），**0.75x Erlang**。
  - `tcp_conc_64conn`：**2.08x Erlang 吞吐**，距离原生 Rust 缩窄至 `2.50x`。
  - `http_short_conn`（明文 HTTP/1.1 短连接）：**~7,507 QPS**（优化前的 2.5x+）。

---

## 第二部分：全协议现状诊断（TLS / HTTP/2 / HTTP/3-QUIC / WebSocket / UDP）

通过代码审计，当前**除明文 TCP / HTTP/1.1 以外的所有协议**均未享受到上述架构红利，且存在明确的 C100K/C1M 级性能瓶颈：

| 协议 | 当前实现位置 | 当前瓶颈（精确到代码） | 高并发后果 |
| --- | --- | --- | --- |
| **TLS（加密 HTTP/1.1）** | `cel-net/src/sockets.rs` (`Socket::Tls`) + `cel-tls` | 1. 强制走 `Reactor` 线程，未接入 `DirectPoller`；每次 `tcp_read`/`tcp_write` 跨线程往返。<br>2. `sockets.rs:2716` 常驻注册 `READABLE \| WRITABLE`（无按需 `EPOLLOUT`）。<br>3. TLS 加解密（AES-GCM/ChaCha20）串行在少数 Reactor 线程，无法利用多核 Worker。 | 加密 HTTP/1.1 吞吐与延迟显著落后于明文 HTTP/1.1，多核扩展性差 |
| **HTTP/2** | `std_io/protocols.rs` + `protocols/http2.rs` (`h2` + `tokio`) | 1. **全局单线程漏斗**：`std_io.rs:1136` 仅在 `shard_idx == 0` 创建唯一 `protocols::Driver`，所有核请求全部汇入 Shard 0 单线程！<br>2. **$O(N^2)$ 轮询风暴**：`protocols.rs:488` 对 `Vec<Pending>` 做全量线性 `try_recv()` + `Instant::now()` 扫描。<br>3. **双跳中转**：`Actor -> Shard 0 -> tokio::spawn + oneshot -> Shard 0 O(N) 扫 -> Actor`。<br>4. **全表扫描与泄漏**：每 100ms 全表扫过期；Actor 退出/单句柄取消调 `retire_entries` 扫全部 shard；每次建流调 `getrandom::u64()` 且 `parent.children: Vec<u64>` 只增不减。 | 万级并发连接下 Shard 0 CPU 直接打满；长连接跑百万请求后 `children` 内存泄漏；小请求延迟高 |
| **HTTP/3 / QUIC** | `std_io/protocols.rs` + `protocols/http3.rs` (`h3` + `quinn`) | 与 HTTP/2 共享 `protocols.rs` 的全部 4 个架构瓶颈（Shard 0 漏斗、$O(N)$ `pending` 轮询、每请求 `getrandom` + 双写锁、`children` 泄漏）+ `Incoming` 双重 `tokio::sync::Mutex`。 | 同上，QUIC 多路复用优势被单线程桥接层完全抵消 |
| **WebSocket** | `std_io/protocols.rs` + `protocols/ws.rs` (`tokio-tungstenite`) | 与 HTTP/2 共享 `protocols.rs` 全部瓶颈；高频小帧 `ws::send` / `ws::recv` 每条消息都要 `Shard 0 -> tokio::spawn -> oneshot -> Shard 0 O(N) 扫 -> Actor`。 | 高频推送 / IM / 行情场景下消息延迟与 CPU 开销极高 |
| **UDP** | `std_io/protocols.rs` + `protocols/udp.rs` (`tokio::net::UdpSocket`) | 经过 Shard 0 漏斗 + `tokio::spawn`；且 `udp.rs:52` 每次 `recv` 强制 `vec![0; limit + 1]` 分配最多 64KB 堆内存。 | 高频 UDP 收发分配开销与调度开销极大 |

---

## 第三部分：逼近原生 Rust 的全协议高并发、大数据架构方案（Phase 5 – Phase 7）

核心目标：**全协议（明文 TCP/HTTP1、TLS/HTTPS、HTTP/2、HTTP/3-QUIC、WebSocket、UDP）在“高并发 + 大数据”真实生产场景下逼近原生 Rust 性能，绝不为跑分做特化作弊。**

核心选型原则：
1. **能统一进 `DirectPoller` 的全部进 `DirectPoller`（零双调度器、零 `tokio::spawn`）**：
   - `DirectTcp`（明文 TCP / HTTP/1.1，已落地）
   - `DirectTls`（加密 HTTP/1.1 / TLS，基于 `rustls 0.23.46` 纯状态机）
   - `DirectWs`（WebSocket / WSS，基于 `tungstenite 0.28.0` 同步非阻塞状态机直接驱动 `TcpStream`/`TlsStream`，彻底脱离 Tokio 与每帧 `spawn`）
   - `DirectUdp`（非阻塞 `recvfrom`/`sendto` + `MSG_DONTWAIT`，彻底脱离 Tokio 与每次 64KB 堆分配）
2. **必须复用 Tokio 异步状态机的多路复用协议（HTTP/2 `h2 0.4.21`、HTTP/3/QUIC `quinn 0.11.12` + `h3 0.0.8`）**：
   - 用无单点、零 $O(N)$ 扫描的 `ProtocolHub` 彻底取代 Shard 0 漏斗与 `Vec<Pending>` 轮询。
   - **大数据零拷贝**：利用仓库已有 `bytes 1.12.2` 的 **`Bytes::from_owner(SharedBytes)`**，发送 1MB/10MB 大包时 **0 字节 `memcpy`**；接收端结合 `Content-Length` 有界预分配与单 chunk 直通，消除反复扩容拷贝。
   - **高并发 + 大数据流控调优**：配置合理的 `h2` 初始流/连接流控窗口（避免 RFC 7540 默认 64KiB 小窗口拖死大数据吞吐）与 `quinn` QUIC 传输窗口（`stream_receive_window` / `receive_window` / `send_window` / 并发双向流上限），避免大流量被默认小窗口卡死。

---

### 3.1 方案 A：重写 `protocols.rs` 为无中转、零 $O(N)$ 扫描的 `ProtocolHub`（Phase 5）

**一次性覆盖：HTTP/2、HTTP/3（QUIC）、WebSocket、UDP、Port。**

#### A1. 彻底移除 Shard 0 Reactor 中转与 `Vec<Pending>` $O(N)$ 轮询

旧链路（4 次跨线程跳转 + $O(N)$ 轮询）：
```text
Cel Actor -> Shard 0 mpsc -> Shard 0 线程 -> tokio::spawn + oneshot
          -> Tokio Worker 执行 -> oneshot::send + waker.wake()
          -> Shard 0 线程 O(N) 遍历 pending -> 唤醒 Cel Actor
```

新链路（`ProtocolHub` 直通，1 次异步提交 + 严格 $O(1)$ 回调唤醒）：
```text
Cel Actor (submit_effect)
  ├── 若为同步/即时操作 (close / local_addr / 非阻塞快路径命中):
  │     直接原地 O(1) 完成并立即 resume Actor（零 tokio::spawn、零跨线程！）
  └── 若需异步等待:
        直接提交到 ProtocolHub (shared_protocol_runtime.spawn)
          ├── 超时: tokio::time::timeout_at(deadline, ...)  [Tokio 原生 O(1) 时间轮]
          ├── 取消: 监听 handle closed 信号 + Actor/Effect 取消信号 (Notify)
          └── 完成: 直接在回调内 publish + complete Effect -> 立即唤醒目标 Cel Actor！
```

- **彻底删除**：`protocols::Driver` 中与 `Shard 0` 绑定的 `pending: Vec<Pending>`、`oneshot::channel`、以及 `std_io.rs:1486` 的 `protocols.poll(&mut replies)`。
- **彻底打破单核瓶颈**：`ProtocolHub` 挂载在 `std_io::Shared` 上（`Arc<ProtocolHub>`），所有 Worker 核并发直连提交，扩展性随 CPU 核数线性增长。

#### A2. 无锁句柄分配 + 共享关闭信号（根治 `getrandom`、双写锁与 `children` 泄漏）

1. **无锁分片句柄分配**：
   - 复用与 `DirectTcp` 同构的无锁 `HandleAllocator`（最高位 bit 63 置 `1` 区分协议句柄与 TCP 句柄），彻底替换 `protocols.rs:159` 的 `getrandom::u64()` + 碰撞循环。
   - `ProtocolTable` 升级为分片 `DashMap` 或分片两级分页 `ArcSwapOption` 槽位表（与 `DirectSocketTable` 同构），读操作 wait-free，零 `RwLock` 读者计数器缓存行抖动。
2. **用 `parent_closed: watch::Sender<bool>` 取代 `parent.children: Vec<u64>`**：
   - 每个会话（HTTP/2 `Server`/`Client`、HTTP/3 `Server`/`Client`）持有一个 `session_closed: watch::Sender<bool>`。
   - 该会话派生的所有子请求流（`Incoming`）直接共享同一个 `session_closed.subscribe()`（或 `Arc<AtomicBool>` + `Notify`）。
   - 关闭父会话时只需 `session_closed.send_replace(true)`（**$O(1)$ 广播**），所有在途子流瞬间感知关闭并中止；**完全不需要 `parent.children: Vec<u64>`**——既消除了每次 `accept_request` 时对父分片的第二次写锁，又根治了长连接百万请求下的 `children` 内存泄漏。
3. **Actor 1-to-1 反向归属索引（消灭所有 `retire_entries` 全表扫描）**：
   - 与 `owned_direct_sockets` 一致，每个 Actor（或在 `ProtocolHub` 按 `actor_id` 分片的反向表 `actor_handles`）维护自己拥有的协议句柄集合。
   - **彻底删除** `RETIRE_SWEEP_INTERVAL = 100ms` 的后台全表扫描。
   - Actor 退出（`retire`）、`adopt`、单句柄取消（`cancel_handle`）全部改为按 `id` 或 `actor_id` 精准定位，复杂度严格降为 **$O(1)$ / $O(\text{actor\_handles})$**。

#### A3. 协议内部热路径减锁、大数据零拷贝与流控调优

- **大数据零拷贝桥接（`SharedBytes` ↔ `bytes::Bytes`，`bytes 1.12.2`）**：
  - **发送路径（0 次 `memcpy`）**：在 `SharedBytes` 上实现零拷贝转换 `Bytes::from_owner(shared_bytes)`，HTTP/2 `SendStream`、HTTP/3 `SendStream`、WebSocket 帧发送 1MB/10MB 大包时直接移交引用计数，零字节拷贝。
  - **接收路径（单次分配 / 零扩容）**：HTTP/2 与 HTTP/3 读请求/响应体时，单 chunk 到达直接转出；多 chunk 聚合时优先按合法 `Content-Length`（受 `max_bytes` 约束）一次预分配，彻底消除大包流式接收时的多次 `Vec` 倍增重分配。
- **HTTP/2 (`http2.rs`) 与 HTTP/3/QUIC (`http3.rs`)**：
  - `Incoming` 改为轻量 `std::sync::Mutex<Option<...>>` 一次性取出所有权（绝不跨 `.await` 持锁）；`accept_request` 优先 `try_recv()` 同步快路径，有待处理请求时零 `tokio::spawn`。
  - `h2` 调优：`initial_window_size`（1–2 MiB）、`initial_connection_window_size`（8–16 MiB）、`max_concurrent_streams`、`max_frame_size`，消除默认 64 KiB 窗口对大数据吞吐的限速。
  - `quinn`（QUIC / HTTP/3）调优：`TransportConfig` 设置合理的 `stream_receive_window`、`receive_window`、`send_window` 与 `max_concurrent_bidi_streams`，充分发挥 QUIC 多流并发与大包带宽优势。
  - `close` / `local_addr` 等元数据与控制操作在 Actor 线程原地 $O(1)$ 同步完成，不再 `tokio::spawn`。
- **UDP (`udp.rs`)（Phase 5 先行同步快路径，Phase 7 下沉 `DirectUdp`）**：
  - `udp::send` 优先 `try_send_to` 原地直发（99% 场景零 `tokio::spawn`）；`udp::recv` 优先 `try_recv_from` + 线程局部 64KB scratch buffer，消除每次 `vec![0; limit + 1]` 堆分配。

---

### 3.2 方案 B：TLS（加密 HTTP/1.1）统一并入 `DirectPoller` + 独立 I/O 时间轮（Phase 6）

#### B1. 为什么 TLS 必须走 `DirectPoller` 而不是留在 `Reactor`？

`cel_tls::TlsStream<TcpStream>` 本质是纯内存的 `rustls::StreamOwned<ServerConnection/ClientConnection, TcpStream>` 状态机：
- TLS 的核心 CPU 开销是 **AEAD 对称加解密（AES-GCM / ChaCha20-Poly1305）** 与 **握手非对称运算（ECDHE/RSA/Ed25519）**。
- 留在 `Reactor` 线程意味着所有连接的加解密和握手全被串行在少量 Reactor 线程上，且每次读写多一次跨线程消息传递。
- 接入 `DirectPoller` 后：**每个 Actor 在自己所在的 Worker 核上并行执行 TLS 握手与加解密**，天然利用全部 CPU 核心，且与明文 `DirectTcp` 共享同一套无锁 `DirectPoller`、按需 `EPOLLOUT`、独立 I/O 时间轮和 `owned_async` 内联快路径！

#### B2. `DirectTls` 关键状态机设计（正确处理 `rustls` 双向就绪）

TLS 与明文 TCP 最大的本质区别在于**读写双向耦合**（尤其在握手阶段、TLS 1.3 KeyUpdate、或发送密文缓冲区未刷空时）：
- 调 `tls.read()` 可能因为需要回发握手/alert 密文而遇到底层 `send` 返回 `EAGAIN`（需要等 `EPOLLOUT`）；
- 调 `tls.write()` / `tls.flush()` 可能因为握手未完成而遇到底层 `recv` 返回 `EAGAIN`（需要等 `EPOLLIN`）。

因此 `DirectTls` 的就绪挂载必须遵循严格的 **rustls 双向意愿规则**：

1. **数据结构**：
   - 在 `DirectSocketTable` 中将槽位升级为 `enum DirectEntry { Tcp(Arc<DirectTcp>), Tls(Arc<DirectTls>) }`（或统一 `DirectStream`），保持 wait-free 两级分页查表和零 `Arc::clone` 唤醒。
   - `DirectTls` 内部持有：
     - `raw_fd: RawFd` + `fdMutex`（`io_refs` / `IO_CLOSED_BIT`，保护同步关闭）；
     - `session: Mutex<Option<TlsStream<TcpStream>>>`（因 Actor 1-to-1 独占读写，正常路径 100% 无竞争，`try_lock` 瞬时命中；**绝不在 `DirectPoller` 轮询线程里加此锁**）；
     - 与 `DirectTcp` 完全同构的原子 `armed_state`（`IDLE / READY / ARMED`）、`write_armed_state`、`poller: Arc<DirectPoller>`、`hook: ArcSwapOption<DirectHookBinding>`。
2. **非阻塞执行与按需 `EPOLLOUT`**：
   - **读路径（`try_read_or_arm`）**：
     - Actor 线程获取 `session` 锁，尝试 `tls.read(scratch)`。
     - 若返回 `Ok(n)`：立即把明文切片交给 `SharedBytes::from_slice_pooled` 返回，零挂起。
     - 若返回 `WouldBlock`：检查 `tls.wants_write()`：
       - 若 `wants_write() == true`：通过 `poller.set_write_interest(handle, true)` **按需开启 `EPOLLOUT`**；
       - 挂载 `READ_ARMED` + 独立 I/O 时间轮超时（握手阶段同时受 `handshake_deadline` 约束）。
   - **写路径（`try_write_or_arm`）**：
     - Actor 线程获取 `session` 锁，执行 `tls.write(slice)` + `tls.flush()`。
     - 若全部刷完且 `!tls.wants_write()`：若之前开过 `EPOLLOUT` 则立即关闭，返回 `Complete(written)`。
     - 若返回 `WouldBlock`：保留未写入偏移 `offset`；若 `tls.wants_write()` 则按需开启 `EPOLLOUT`，若 `tls.wants_read()`（握手未完成）则依赖默认常驻的 `EPOLLIN`，挂载 `WRITE_ARMED` + 独立 I/O 时间轮。
   - **轮询器唤醒（`DirectPoller`）**：
     - 收到 `EPOLLIN` 或 `EPOLLOUT` 时，**只做原子 CAS 置位 `READY` 并调度 Actor**，完全不碰 `DirectTls.session` 锁，加解密 100% 在 Actor 所在 Worker 核并行执行。
3. **建连与接入**：
   - `TLS_ACCEPT`（由 `TLS_LISTEN` 接受连接后）与 `TLS_CONNECT` / `TLS_CONNECT_CA` 建连后直接注册到 `DirectPoller` + `DirectSocketTable`，并由 Actor 自己并行驱动非阻塞 TLS 握手（握手超时挂入独立 I/O 时间轮）。
   - `tcp_read` / `tcp_write` 的 `owned_async` 内联快速路径无缝兼容 `DirectTls`，**加密 HTTP/1.1 同样享受零 `submit_effect`、零 `Vec<Value>` 分配的内联热路径**。

---

### 3.3 方案 C：UDP 完整直连架构（`DirectUdp` + `DirectPoller` + 内联热路径）

UDP（`std::udp::{open, local_addr, send, recv, close}`）当前存在三大浪费：走 Shard 0 单线程漏斗、每次收发 `tokio::spawn` 跨线程、以及 `udp.rs:52` 每次 `recv` 分配 `vec![0; limit + 1]`（最高 64KB 堆内存）。升级分两步彻底打平原生 Rust：

1. **Phase 5（随 `ProtocolHub` 立即止血）**：
   - `udp::send` 优先 `try_send_to` 原地非阻塞直发（99% 场景零 `tokio::spawn`、零跨线程）；
   - `udp::recv` 优先 `try_recv_from` + 线程局部 65536B scratch 缓冲（命中后按实际字节数写入 `SharedBytes::from_slice_pooled`，彻底消灭每次 64KB 堆分配）；
   - `udp::local_addr` / `udp::close` 原地 $O(1)$ 同步完成。
2. **Phase 7（`DirectUdp` 彻底下沉 `DirectPoller` + `owned_async` 内联）**：
   - Linux 下使用 `SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC` 直接注册到分片 `DirectPoller`（`EPOLLET`，默认 `EPOLLIN`，写背压时按需 `EPOLLOUT`）+ `fdMutex` + 无锁 `HandleAllocator` + 独立 I/O 时间轮，完全脱离 Tokio runtime。
   - `std::udp::recv` 使用 `libc::recvfrom(..., MSG_DONTWAIT | MSG_TRUNC)` + 线程局部 64KB scratch：利用内核 `MSG_TRUNC` 直接检测截断错误（无需 `limit + 1` 拷贝），命中后零挂起直接返回 `{ip, port, bytes}`。
   - `std::udp::send` 使用 `libc::sendto(..., MSG_DONTWAIT | MSG_NOSIGNAL)` 直接发送 `SharedBytes::as_slice()`，零拷贝、零堆分配。
   - 将 `std::udp::recv` / `std::udp::send` 接入 `owned_async::direct_inline_effect`（与 `TCP_READ` / `TCP_WRITE` 完全同构），即时收发不退出执行循环，高 PPS（64B DNS/游戏包）与大包（1KB–60KB 数据报）均逼近原生 Rust。

---

### 3.4 方案 D：WebSocket (`DirectWs`) 下沉 `DirectPoller` + 文本原语内联（Phase 7）

- **WebSocket (`DirectWs`，基于 `tungstenite 0.28.0` 同步非阻塞状态机)**：
  - 将明文 WS 与 WSS 直接构建在 `DirectPoller` + `TcpStream`/`TlsStream` 之上（与 `DirectTcp`/`DirectTls` 共用同一套无锁 `DirectPoller`、按需 `EPOLLOUT`、独立 I/O 时间轮、Actor 1-to-1 所有权）。
  - 彻底摆脱 Tokio runtime 与每帧 `tokio::spawn`，Actor 线程原地完成 RFC 6455 掩码/分帧与 TLS 加解密，小帧延迟与大帧吞吐直接逼近原生 Rust。
- **`TCP_READ_LINE` / `TCP_READ_UNTIL` / `TCP_READ_EXACT` 内联**：
  - 将这 3 个高频协议解析原语（HTTP 头解析、Redis RESP 等）同步接到 `owned_async::direct_inline_effect`，消除即时命中时的 `submit_effect` 往返。

---

## 第四部分：分阶段实施路线与验收标准

### 实施顺序（按收益 / 风险比排序）

| 阶段 | 核心交付 | 受益协议 | 预期收益 |
| --- | --- | --- | --- |
| **Phase 5** | 重构 `protocols.rs` 为无中转 `ProtocolHub`：移除 Shard 0 漏斗与 `Vec<Pending>` $O(N)$ 轮询、无锁 `HandleAllocator`、共享 `parent_closed` 消除 `children` 泄漏、Actor 反向索引消除 100ms 全表扫描、UDP/WS 同步非阻塞快路径、H2/H3 减锁与窗口调优 | **HTTP/2、HTTP/3 (QUIC)、WebSocket、UDP** | 消除 $O(N^2)$ 扩展悬崖与 Shard 0 单核瓶颈；单请求跨线程跳转从 4 跳降为 1 跳（同步快路径 0 跳）；大幅提升 QPS 与降低 p99 尾延迟 |
| **Phase 6** | 实现 `DirectTls` 并接入 `DirectPoller` + 独立 I/O 时间轮 + 按需 `EPOLLOUT` + `owned_async` 内联读写路径 | **TLS（加密 HTTP/1.1）** | 多核并行 TLS 握手与加解密，消除每包 Reactor 线程往返，加密 HTTP/1.1 延迟与吞吐逼近明文 TCP + 原生 `rustls` 理论上限 |
| **Phase 7** | 补齐 `TCP_READ_{EXACT,LINE,UNTIL}` 内联快路径；按需下沉 `DirectUdp` 到 `DirectPoller`；全协议 100K 规模压力与内存回归测试 | **HTTP/1.1 解析、文本协议、高 PPS UDP** | 全协议栈统一无锁高并发标准 |

### 强制验收门槛（每阶段提交前必须全部通过）

1. **正确性与零警告**：
   - `cargo test --release --locked -p cel-timer -p cel-scheduler -p cel-net -p cel-nested-vm --lib --tests` 全绿、0 warnings。
   - `cargo test --release --locked -p cel-eval --test tcp_active --test http2_std --test http3_std --test review_regressions` 全绿。
2. **新增专项单元测试**：
   - **Phase 5**：10K 并发空闲协议句柄下的 $O(1)$ 完成/取消/退出压测（验证无 $O(N)$ 退化）；HTTP/2 & HTTP/3 长连接连续处理 10K 请求无 `children` 内存增长；父会话关闭立即终止所有在途子流；UDP 同步快路径与截断报错测试。
   - **Phase 6**：TLS 握手超时走独立 I/O 时间轮测试；TLS 大包背压部分写（`wants_write` 按需 `EPOLLOUT` 与双向重协商/KeyUpdate）测试；TLS `controlling_process` 移交与 Actor 退出同步回收测试。
3. **性能对比基准（全部校验 exact checksum）**：
   - 保留现有 `tcp_steady_bench`（四语言：Rust / Go / Erlang / Cel）与 `cel_http_qps_bench` 无回退。
   - **Phase 5 新增基准**：HTTP/2（小包高并发多路复用 + 1MB 大数据体）、HTTP/3/QUIC（小包高并发 + 1MB 大数据体）、WebSocket（高频小帧 + 大帧 + 10K 空闲连接尾延迟）对比基准（含同机原生 Rust 参照组）。
   - **Phase 6 新增基准**：HTTPS（TLS 加密 HTTP/1.1）长连接 1conn / 32conn、短连接握手、以及 1MB 大响应体吞吐基准（含同机原生 Rust `rustls` 参照组）。
   - **Phase 7 新增基准**：UDP 高 PPS（64B 小包并发回环）与大数据报（16KB/60KB）吞吐基准、`DirectWs` 高频小帧 & 1MB 大帧基准（均含同机原生 Rust 参照组）。
   - **反作弊硬原则**：所有基准必须同时覆盖“单连接延迟 + 高并发多连接/多流 + 小包 & 1MB 大数据 + 10K 空闲连接长尾 p99”，绝不允许针对单一基准模式打特化补丁。
