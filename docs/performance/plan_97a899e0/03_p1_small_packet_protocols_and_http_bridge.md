# 专题 03：P1 小包多协议栈与外部 HTTP 宿主桥接瘦身方案（冲刺 70%+ Native）

* **对应原路线图条目**：`P1 — 小包多协议栈与外部 HTTP 桥接瘦身（将小包 QPS 从 35%–47% native 提升至 70%+ native）`
* **现状基线（`97a899e0` 实测）**：
  `97a899e0` 已将 `UDP/WS/HTTP2/HTTP3/DNS` 接入 Cranelift JIT 内联宿主调用（消除 `SegmentExit::Await` ~8.3 µs 切换税），使 UDP/WS/HTTP Client 获得 2.5x–3.8x 大幅提速；但除 `in-VM HTTP/1.1`（88%–98.9% Native）与 `HTTP Client short`（95.4% Native）外，**HTTP/2、HTTP/3、UDP、WS 小包、DNS 字面量解析以及外部 32 并发 HTTP 桥接** 距离 **70%+ Native** 目标仍有显著优化空间。

---

## 一、最新实测差距拆解表（Suite 14 `cel-self`）

| 协议 / 场景 | `batch2` 基线 | `97a899e0` 实测 | 同机 Rust Native | 当前占比 (`Cel/Native`) | 下一阶段目标 |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **HTTP/2 `get_1conn_500req`** | 7,720 QPS | **11,762 QPS** | 49,867 QPS | **23.6%** | **≥ 35,000 QPS (70%+)** |
| **HTTP/3 (QUIC) `get_1conn_300req`** | 6,656 QPS | **6,695 QPS** | 29,753 QPS | **22.5%** | **≥ 20,000 QPS (68%+)** |
| **UDP `pingpong_64b_x2000`** | 18,267 QPS | **70,176 QPS** | 191,805 QPS | **36.6%** | **≥ 138,000 QPS (72%+)** |
| **UDP `pingpong_8kb_x2000`** | 270.3 MB/s | **772.0 MB/s** | 2,545.5 MB/s | **30.3%** | **≥ 1,800 MB/s (70%+)** |
| **WebSocket `echo_64b_x1000`** | 11,793 QPS | **30,085 QPS** | 58,278 QPS | **51.6%** | **≥ 44,000 QPS (75%+)** |
| **DNS `resolve_ip`** | 119.4K ops/s | **727.4K ops/s** | 33.38M ops/s | **2.2%** | **≥ 5.0M ops/s (7x+)** |
| **外部桥接 `http_keepalive_32conn`** | 33,361 QPS | **32,392 QPS** (p99 `2.82 ms`) | 116,110 QPS (`invm` 114.9K) | **27.9%** | **≥ 85,000 QPS (p99 < 350 us)** |
| **短连接 `http_short_conn_invm`** | 11,536 QPS | **11,430 QPS** | 33,385 QPS | **34.2%** | **≥ 24,000 QPS (72%+)** |

---

## 二、逐协议瓶颈根因与具体修改方案

### 2.1 HTTP/2 (`23.6%` Native) 与 HTTP/3 (`22.5%` Native) 瘦身

#### 根因诊断（`src/cel-nested-vm/src/std_io/protocols.rs` & `cranelift_jit/host_call.rs`）
1. **跨线程 Command Channel 与 Tokio Shard 往返延迟**：
   * 尽管 JIT 端已走 `Target::DirectProtocol`，但 `HTTP2_REQUEST` / `HTTP2_ACCEPT_REQUEST` / `HTTP2_RESPOND`（及 `HTTP3_*`）在协议表中仍通过异步通道向后台 Tokio 任务发送命令并挂起在 `DirectWaiterSlot` 上，单连接串行请求下每次请求-响应经历 **4 次跨任务唤醒与上下文切换**（~50–70 µs/req）。
2. **每请求 Header `Vec<(String, String)>` 与 `JitVec` 堆分配风暴**：
   * 每次收发 HTTP/2 或 HTTP/3 小包都要构造完整的 `String` 方法、路径、状态文本以及 Header 键值对 `Vec`，并逐个拷入 `ctx.texts` 与 `ctx.vecs`（小包有效载荷仅几十字节，但每次分配 6–10 个堆对象）。

#### 优化方案
1. **同核 Tokio Shard 原地直驱（Co-located Local Poll Fast-Path）**：
   * 利用 `64305c80` 已引入的每 Worker 内联 Tokio Shard（`IdlePollHook`）：将 HTTP/2 `SendRequest` 与服务端 `Connection` stream 句柄绑定到所属 Actor 所在的本地 Worker Shard，在 `DirectProtocol` 内联调用中**直接调用 `poll_ready` / `send_request` / `send_response` 非阻塞尝试**；若底层 socket 写缓冲就绪且读帧已在 `h2`/`quinn` 缓冲中，当场同步返回，**0 次跨线程 channel 发送、0 次 Fiber 挂起**！
2. **Header 静态原子表与 `scratch_vec` 槽位复用**：
   * 对常见 HTTP 伪首部与标准头（`:status`, `content-type`, `content-length`, `accept`, `user-agent` 等）采用静态字符串切片零拷贝匹配；
   * 在 `JitContext` 中为 `DirectProtocol` 接收的 headers 复用 `scratch_vec_handle` 及 `TextArena` 连续紧凑缓冲区（一次 `reserve` 写入全部 header 字节，消除逐项 `String` 独立堆分配）。

---

### 2.2 UDP 64B / 8KB (`36.6%` / `30.3%` Native) 零分配快路径

#### 根因诊断（`src/cel-nested-vm/src/cranelift_jit/host_call.rs:3360-3471`）
查看 `fast_direct_udp_recv` 与 `fast_direct_udp_send` 源码：
1. **每包 IP 字符串双向格式化与重解析**：
   * `udp_recv_or_arm_inline`（`host_call.rs:3431`）每次收到 64B UDP 包，都会把内核 `sockaddr_in` 调用 `ip.to_string()` 堆分配一个新 `String`（如 `"127.0.0.1"`）并 `ctx.texts.push(from_ip)`；
   * 紧接着回包调用 `fast_direct_udp_send`（`host_call.rs:3376`）时，又把 `"127.0.0.1"` 重新执行 `ip_str.parse::<IpAddr>()` 转回 `SocketAddr`！2,000 次 ping-pong 做了 **4,000 次冗余 IP 字符串堆分配与文本解析**。
2. **读二进制槽位未像 `DirectTcpRead` 一样原地复用**：
   * `DirectTcpRead` 已有 `reuse_slot`（`io_read_bin_slots`）原地覆写缓冲，而 `finish_result_udp_recv` 每次都向 `ctx.binaries` 追加新 `CowBinary` 槽位并在 8KB 场景下产生池拷贝。

#### 优化方案
1. **Socket 级单槽 `LastPeerCache`（消除 99%+ IP 字符串分配与解析）**：
   * 在 `DirectUdpSocket`（或 `JitContext`）中缓存最近一次通信对端：
     ```rust
     struct LastPeerCache {
         addr: IpAddr,
         port: u16,
         text_handle_or_inline: InlineIpStr, // 栈上最多 45 字节 ASCII + 长度 u8
     }
     ```
   * `udp_recv` 时若来源 `IpAddr` 与上次相同（或写入 `TextArena` 紧凑字节而非 `String::new`），零堆分配直出；`udp_send` 时先对比 `(ip_str.as_bytes() == cached.as_bytes())`，命中则直接使用缓存的原生 `sockaddr_storage` 直调 `sendto()`，完全跳过 `IpAddr::from_str`！
2. **为 `UDP_RECV` 启用 `reuse_slot` 与 8KB 页直读**：
   * 复用 `can_reuse_tcp_read_slot` 静态逃逸分析，当接收的 `Binary` 在下一次循环迭代前不逃逸时，直接在固定的 `CowBinary::Shared` 槽位内调用 `recv_from` 原地填充字节，消除 8KB 缓冲池借还与 `memcpy`。

---

### 2.3 WebSocket 64B (`51.6%` Native) 与 DNS `resolve_ip` (`2.2%` Native)

1. **WebSocket 64B 帧头原地组装与读槽复用**：
   * 客户端 `ws_send` 64B 小包 masking 目前先分配临时带掩码 `Vec<u8>` 再写入 socket；改为在 `DirectWs` 内部写缓冲区（`BytesMut` 预留 14B 帧头空间）上直接用 64-bit 字异或（`u64` SIMD/SWAR mask）一步写入并发射；
   * `ws_recv` 同样接入 `io_read_bin_slots` 槽位复用。
2. **DNS `resolve_ip` 字面量栈上零分配直解（`src/cel-nested-vm/src/std_io.rs:674-685`）**：
   * 现状：`try_dns_resolve_inline_raw` 先做全字节迭代校验，再 `host.parse::<IpAddr>()`，再 `SocketAddr::new(...).to_string()`（走 `std::fmt` 分配 `String`），最后在 `host_call.rs` 中还要构造 `JitVec` + 推入 `ctx.texts`。
   * 优化：在 `host_call.rs` 的 `Target::DirectDnsResolve` 中直接提供**栈上 `[u8; 64]` 缓冲快路径**：手工/快速解析 IPv4 字面量，直接将 `host` 原切片 + `':'` + `itoa(port)` 一次性拷入 `ctx.text_arena`（0 `String` 堆分配），并复用 `ctx.scratch_vec_handle` 返回单元素 `Vec<String>`，可将吞吐从 `727K ops/s` 推升至 **`5M–10M ops/s`**。

---

### 2.4 外部 HTTP 宿主桥接（32 并发 QPS 翻 2.6 倍）与短连接内联化

#### 根因诊断
1. **外部桥接 32 并发瓶颈（`tests/performance/cel-self/cel_http_qps_bench.rs:512-547`）**：
   * `in-VM` 32 并发高达 **`114,864 QPS`（98.9% Native）**，而外部宿主 32 线程通过 `cli.try_call(...)` 驱动时骤降至 **`32,392 QPS`（p99 `2.82 ms`）**！
   * 原因有二：
     1) 当 Actor 在 `tcp_read` 等待期间或并发下走异步入队路径时，**每次 `try_call` 都新建一对 `std::sync::mpsc::channel()` + `Arc<Mutex<CallReport>>`**（2–3 次独立堆分配 + 原子引用计数），且把返回值编码成 `WireValue` 后又由宿主调用 `decode_typed` 解码；
     2) 32 个外部 OS 线程在 2-vCPU 上同时阻塞于 `mpsc::Receiver::recv_timeout`，引发密集的内核 `futex` 睡眠/唤醒风暴。
2. **短连接 `http_short_conn_invm` (`34.2%` Native, `11.4K` vs `33.4K`)**：
   * `TCP_ACCEPT` 目前尚未像 `TCP_READ` / `TCP_WRITE` / `TCP_CONNECT` 那样拥有完整的零 `Await` JIT 内联非阻塞直取路径，每次 `accept` 仍经历完整的 `SegmentExit::Await` 状态机切出与句柄表写锁注册。

#### 优化方案
1. **引入轻量可复用 `CompletionSlot<T>` 替代 `std::sync::mpsc::channel`（`scheduled_actor.rs`）**：
   * 设计单块内存（支持线程本地 TLS 池化复用！）的 `Arc<CompletionSlot>`：
     ```rust
     pub struct CompletionSlot {
         state: AtomicU8, // EMPTY | WAITING | READY | CANCELLED
         waiter_thread: UnsafeCell<Option<Thread>>,
         reply: UnsafeCell<Option<Result<WireOrTypedReply, Fault>>>,
         stats: UnsafeCell<CallReport>,
     }
     ```
   * TLS 缓存每个宿主调用线程的 `Arc<CompletionSlot>`（当 `Arc::strong_count == 1` 时重置 `state = EMPTY` 零分配复用！），短自旋 16 次后再 `std::thread::park_timeout`，完成时 `unpark()`，**每次跨宿主 RPC 降为 0 堆分配、0 `Mutex<CallReport>` 锁**。
2. **新增同进程免 Wire 编解码宿主接口 `ScheduledActor::try_call_typed`**：
   * 对同进程 Rust 嵌入宿主（非跨节点分布式调用），跳过 `encode_typed_with_digest` → `WireValue` → `decode_typed` 往返，直接在 `CompletionSlot` 中移交已校验的 `celc_mir::sum_layout::Value`（标量 `i64`/`u64` 零拷贝直传）。
3. **将 `TCP_ACCEPT` 接入 `Target::DirectTcpAccept` JIT 内联快路径**：
   * 服务端循环调用 `tcp_accept` 时，直接在 JIT 内联宿主调用中对 `DirectListener` 执行非阻塞 `accept4(SOCK_NONBLOCK | SOCK_CLOEXEC)`；当 backlog 已有排队新连接（短连接压测常态）时，当场注册分片 Slab 并同步返回新 `socket` 句柄，消除 `SegmentExit::Await` 切换，将 `http_short_conn_invm` 推升至 `24K+ QPS`（72%+ Native）。

---

## 三、验证清单与验收门禁

1. 运行 `cargo run --release -p cel-nested-vm --example cel_protocols_bench` 与 `cel_dns_http_client_bench`：
   * HTTP/2 `get_1conn_500req` **`≥ 35,000 QPS`（≥ 70% Native）**
   * HTTP/3 `get_1conn_300req` **`≥ 20,000 QPS`（≥ 68% Native）**
   * UDP `pingpong_64b_x2000` **`≥ 138,000 QPS`（≥ 72% Native）**，`8kb` **`≥ 1,800 MB/s`**
   * WebSocket `echo_64b_x1000` **`≥ 44,000 QPS`（≥ 75% Native）**
   * DNS `resolve_ip` **`≥ 5,000,000 ops/s`**
2. 运行 `cel_http_qps_bench`：
   * `http_keepalive_32conn`（外部桥接）**`≥ 85,000 QPS`**，p99 从 `2.82 ms` 压降至 **`< 350 us`**；
   * `http_short_conn_invm` **`≥ 24,000 QPS`（≥ 72% Native）**。
