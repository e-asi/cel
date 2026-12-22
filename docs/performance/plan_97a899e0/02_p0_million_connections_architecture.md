# 专题 02：P0 高并发百万长连接底盘重构与 `http-service` 彻底改造方案

* **对应原路线图条目**：`P0 — 高并发连接模型改造（彻底解除 2048 长连接瓶颈）` + `同步修复 examples/http-service/main.cer`
* **架构目标**：在 128 核 256 GB 物理机上单机稳定承载 **100,000 – 1,000,000（10 万–100 万）并发长连接**，单连接总内存控制在 **2.0 – 3.5 KiB**（含 Actor `~1.3 KiB` + Socket/Slab 元数据，总 RSS `~2–4 GiB`），彻底消除 `MAX_IO_FIBERS = 2048` 断层，同时确保 `tcp-steady` 64 并发吞吐不回退（保持 `≥ 222K req/s`），`http-tls-soak` 在任意高并发下 100% 稳定通过。

---

## 一、`97a899e0` 现状评估：哪些已改、哪些核心瓶颈仍未解决

### 1.1 `97a899e0` 已完成的局部改进
1. **`std_io/active.rs` 投递去通道化**：非 scoped socket 的事件投递绕过了每次事件分配 `Call` / `mpsc::channel` 及全局 `256` 在途上限，改走无锁 `actor.try_send_direct`（`src/cel-nested-vm/src/std_io/active.rs:317-343`）。
2. **`http-tls-soak` 8 并发临时放行**：将 `examples/http-service/main.cer:215` 的 `service.workers` 配置上限从 `8` 提高到 `256`，并在 `tests/performance/http_tls_soak.cjs:145` 中配置 `workers = concurrency + 4`，使 8 并发 `http-tls-soak` 通过（`66,752 ok / 0 errors`）。

### 1.2 尚未解决的 4 大架构瓶颈（未修改核心项）
1. **被动模式有栈 Fiber 名额硬上限（`MAX_IO_FIBERS = 2048`）**：
   * 位置：`src/cel-nested-vm/src/cranelift_jit/fiber.rs:72`
   * 现状：任何使用 `while { await tcp_read(...) }` 的长连接在等待网络数据时，都会挂起在 `FiberYieldKind::AwaitDirectTcp` 上，长期霸占一个 `PooledStack`（16–64 KiB 虚拟/物理栈页）和 1 个 `IoFiberPermit`。前 2,048 条空闲连接就会耗尽全部 JIT Fiber 名额，导致第 2,049 条连接无法使用原生 JIT Fiber，且百万连接光栈内存就高达数十 GiB。
2. **`active` 事件模式仍退回旧 Mio `Reactor` 且存在 $O(N)$ 全表扫描**：
   * 位置：`src/cel-nested-vm/src/std_io/active.rs:234` & `src/cel-nested-vm/src/std_io.rs:1593`
   * 现状：一旦对连接启用 `active: once / true`，socket 被迫从高性能分片 `DirectTcp` 物化迁移进旧的单点 Mio `Reactor`；更严重的是，Reactor 每次轮询都会调用 `active.check_all_scopes(now)` 对**所有已订阅连接做 $O(N)$ 线性遍历**，在 10 万–100 万连接下会直接拖垮 IO 线程。
3. **全局连接表 `RwLock<HashMap<u64, ...>>` 锁竞争与扩容抖动**：
   * 位置：`DirectSockets` 与 `src/cel-nested-vm/src/std_io/protocols.rs:49` (`ProtocolTable`)
   * 现状：句柄查找依赖 `RwLock<HashMap<u64, Arc<...>>>`，百万级 FD 建连/断连高峰期会产生写锁争用以及 HashMap 扩容 rehash 引起的几十毫秒级尾延迟尖峰。
4. **`examples/http-service/main.cer` 仍是“1 连接霸占 1 阻塞 Worker”模型**：
   * 位置：`examples/http-service/main.cer:150-160, 169-172`
   * 现状：虽然上限调到了 256，但 `Worker::Run` 依然在 `while open { serve_one(socket, ...) }` 循环内独占该 Keep-Alive 连接直到客户端主动断开。只要并发 Keep-Alive 连接数（或慢连接数）达到 `workers`，新连接仍会卡死在内核 `accept` 队列直至客户端超时。

---

## 二、四步彻底重构实施方案

### Step A：100 万 FD 的 64 分片固定块 Slab 直接寻址 + $O(k)$ 精确回收

1. **句柄编码升级（无哈希、无扩容抖动）**：
   * 将 64-bit Socket / Protocol Handle 编码为：
     $$\text{Handle} = (\text{generation}: \texttt{u16}) \ll 48 \mid (\text{shard\_id}: \texttt{u16}) \ll 32 \mid (\text{slot\_idx}: \texttt{u32})$$
   * `DirectSockets` 与 `ProtocolTable` 按 64 分片组织，每个分片采用**分段固定块数组（Paged Slab，每页 4,096 槽位，按需追加页指针，永不搬迁已有页）**。
   * **读路径无锁化**：页表指针使用原子指针数组 `[AtomicPtr<Page>; 64]`（单分片最多 $64 \times 4096 = 262,144$ 连接，64 分片支持 **1,677 万** 连接），通过 `slot_idx` 在 $O(1)$ 两次指针解引用 + `generation` 校验即可拿到 `Arc<DirectTcp>`，**零哈希计算、零 `RwLock` 读锁、零 rehash STW**。
2. **彻底删除 `check_all_scopes` 的 $O(N)$ 扫描**：
   * 将连接与所属 Actor / SharedBudget 超时域通过反向索引 `owner_sockets: DashMap/ShardedSlab<ActorId, SmallVec<[u64; 4]>>` 关联，超时则直接挂载到现有的高扩展性**分片时间轮（`Suite 7` 已验证 100 万定时器仅 64.4 B/timer、8 核 47M ops/s）**，Actor 退出或预算取消时仅按反向列表做 $O(k)$ 精确关闭。

### Step B：`DirectPoller` 原生 `active: once / count(N)` 直投 Actor 邮箱（百万连接主模型）

1. **`DirectTcp` 原生挂载 `ActiveBinding`（永不退回旧 Mio `Reactor`）**：
   * 在 `DirectTcp` 结构内新增紧凑绑定槽（~32 Bytes）：
     ```rust
     pub struct ActiveBinding {
         pub owner: Weak<ScheduledActor>,
         pub handler_id: AtomicU32,
         /// 0 = passive, u32::MAX = active:true, 1..MAX-1 = active:once / active:count(N)
         pub credit: AtomicU32,
         pub armed: AtomicBool,
     }
     ```
   * 调用 `tcp_set_active(sock, Once | Count(N) | True)` 时，直接在分片 `DirectPoller`（Linux `epoll` `EPOLLET | EPOLLONESHOT` / Windows IOCP 零字节读投递）上就地注册可读事件，**禁止将 socket 迁移到旧 `Reactor`**。
2. **零预分配每连接读缓冲（TLS 共享缓冲 + 池化切片）**：
   * 空闲连接**持有 0 字节接收缓冲区**（内核 socket buffer 之外在用户态零预分配）。
   * 当 `DirectPoller` 线程（或调度器 `IdlePollHook` 内联轮询线程）收到某 FD 可读事件且 `credit > 0` 时：
     1) 使用 Worker 线程本地（TLS）的 `64 KiB` 栈/静态读缓冲执行 `nonblocking read()`；
     2) 按实际读到的 `n` 字节调用 `SharedBytes::from_slice_pooled(&tls_buf[..n])` 切出紧凑引用计数块；
     3) 直接调用 `actor.try_send_direct(handler_id, DirectArgs::TcpData { socket, bytes }, None)` 推入目标 Actor 的无锁 `direct_inbox`；
     4) 原子递减 `credit`：若递减后 `credit > 0` 且本次未读到 `WouldBlock`（或邮箱未触发高水位背压），重新 arm `EPOLLONESHOT`；若 `credit == 0`（如 `active: once` 触发完毕）或目标 Actor 邮箱满，则**自动停止重注册可读事件**，由 TCP 协议栈接收窗口提供零成本天然背压！
3. **100% Cranelift 原生机器码执行 + 0 Fiber 栈驻留**：
   * 目标连接 Actor 收到 `TcpData(sock, packet)` 消息后被调度器唤醒，其消息 Handler 作为单段无挂起函数 **100% 运行在 Cranelift JIT 原生代码上**，回包调用内联 `DirectTcp::try_write`（若遇 `EAGAIN` 则挂入 `write_reactor` 异步排空），Handler 返回后 Actor 立即回到 `~1.3 KiB` 纯堆状态，**全程占用 0 个 IO Fiber 栈**！
   * **内存账本核算（100 万连接）**：
     * 单连接 Actor：`~1,316 B`（已由 `p0_million_actors` 实测验证）
     * `DirectTcp` + Slab 槽位 + `ActiveBinding`：`~320 B`
     * 用户态总开销：**`~1.64 KiB / 连接`**（100 万连接用户态仅 **`~1.64 GiB`**，加上 Linux 内核紧凑 socket 元数据总内存稳定在 3–4 KiB/连接量级）。

### Step C：被动 `tcp_read` 的水位感知栈卸载与 Stackless Cranelift Segment

为兼容业务侧习惯编写命令式 `while open { data = tcp_read(sock)?, ... }` 的代码，消除第 2,049 条连接的断层：
1. **短等待快路径保留，长等待自动卸栈**：
   * `tcp_read` 首选非阻塞直读（命中率最高，如 `tcp-steady` 64 并发跑在零挂起快路径上，吞吐零损失）；
   * 若返回 `WouldBlock`：当全局活跃 `IoFiber` 数 `< HIGH_WATERMARK (1024)` 时可短暂保留栈帧以换取最低唤醒延迟；当活跃挂起数 `≥ HIGH_WATERMARK` 时，不申请长期驻留的 `NativeFiberSession` 栈，而是走到 **Stackless Cranelift Segment** 挂起路径。
2. **多段异步函数的 Stackless Cranelift 编译**：
   * 当前分段状态机已将 `await` 切分为多个无栈恢复段（`Segment 0 -> AwaitDirectTcp -> Segment 1`），仅在堆上 `Frame` 保存几百字节的活跃跨段寄存器（`carry slots`）。补齐多段 `Executable` 的逐段 Cranelift 函数指针直调表（`segment_jit_fns[seg_idx]`），使得即使不分配 64 KiB `NativeFiberSession` 有栈协程，第 100 万条被动 `tcp_read` 连接每次唤醒也直接跳转到对应 Segment 的 Cranelift 机器码执行！

### Step D：重构 `examples/http-service/main.cer`（移除固定 Worker 阻塞槽位假设）

1. **架构改造**：
   * 将 `examples/http-service/main.cer` 从“固定 `N` 个 `Worker` 阻塞在 Keep-Alive 循环上”重构为 **Acceptor 池 + 每连接动态轻量 `Conn` Actor（基于 `active: once` 事件驱动）**：
     * `Acceptor` Actor（按 CPU 核数启动 2–8 个）仅负责 `tcp_accept_or_shutdown(listener)`，一旦接受新连接 `socket`，立即 `conn = spawn_link(HttpConn)` 并将 `socket` 绑定为 `tcp_set_active(socket, Once)`（配备空闲超时 `request_ms` 定时器）；
     * `HttpConn` Actor 在 `on TcpData(sock, chunk)` 中流式喂给 HTTP 请求解析器，解析出完整请求后访问 `Records` 并写出响应，若 `keep_alive == true` 则再次执行 `tcp_set_active(sock, Once)` 并重置空闲定时器，否则 `tcp_close(sock)` 并正常退出；
     * 通过 `max_connections` 配置项（默认如 `65,536`）做优雅过载拒绝（`503 Service Unavailable` 或限流），而非卡死在内核 backlog。
2. **更新 `http_tls_soak.cjs` 压测覆盖**：
   * 在 `tests/performance/http_tls_soak.cjs` 中增加 `concurrency = 64` 与 `concurrency = 256`（远超后台 CPU worker 数）以及含慢空闲连接干扰的混合长稳压测场景。

---

## 三、验证清单与验收门禁

1. **功能与回归门禁**：
   * `tcp-steady` 1 连接 ≥ `125K req/s`、64 并发 ≥ `222K req/s`（零回退）；
   * `http-tls-soak` 在 `workers = 2`、客户端 `concurrency = 64 / 256` 下 100% 零超时通过（`0 errors`）。
2. **大规模连接门禁（新增 `tests/performance/scale/c100k_c1m_bench.rs`）**：
   * 单机回环多 IP 建立 **100,000 条**（及高配 Linux 物理机 **1,000,000 条**）并发长连接（95% 空闲心跳 + 5% 活跃收发）：
     * 活跃 `IoFiber` 占用数始终 **`≤ 1024`**（彻底脱离 `MAX_IO_FIBERS = 2048` 限制）；
     * 单连接平均新增用户态 RSS **`≤ 2.5 KiB`**；
     * 活跃连接 P99 消息往返延迟 **`≤ 250 us`**，断连回收后 `Slab` 与 Actor 内存无泄漏。
