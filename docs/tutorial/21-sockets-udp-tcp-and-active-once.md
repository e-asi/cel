# 第 21 章 · 走出黑屋的套接字：向量写、UDP 与 TCP `{active, once}` 服务

> **本章源码**：`docs/tutorial/examples/ch21_sockets_and_active_once.cer` + 网络工程 `docs/tutorial/examples/projects/scheduler-otp-project/`  
> **对标《Erlang 趣学指南》**：第 23 章（23.1 IO 列表 + 23.2 UDP 与 TCP 套接字 + 23.3–23.5 三种流控模式与并发接收池）  
> **吸收现役课程**：全面升级原第 09 课 `network-service`（`request.cer`）

## 1. 故事引入：当你的服务打开公网端口，第一件事是防止被慢拼接和快洪水联手拖死！

到目前为止，我们所有的进程都在单机内部温文尔雅地互传强类型消息。一旦打开 UDP 或 TCP 套接字面向外部网络（比如允许运维或业务系统通过另一个终端向定时任务调度器远程提交任务、查询状态或触发安全停机），两个残酷的物理现实就会迎面撞上来：

1. **发包端的内存碎片噩梦**：拼装一条 HTTP 响应或 JSON 行协议 `"{\"status\":\"" + status + "\",\"detail\":\"" + detail + "\"}\n"` 时，如果用传统字符串 `+` 一步步拼接，每加一段就要在堆上重新分配一块更大的内存并把前面的字节重拷一遍！
2. **收包端的“阻塞 vs 爆箱”两难绝境**：如果同步调 `tcp:recv` 死等网络包，这个进程就废了——连父监督器的停机信号和内部定时消息都收不到；可如果让运行时一旦从网卡收到字节就无限制自动塞进进程信箱，外部攻击者只需拿一台千兆发包机狂灌流量，三秒钟就能把你的进程信箱撑到几十 GB 触发 OOM 崩溃！

《Erlang 趣学指南》第 23 章给出了电信级网络服务器流传三十年的两大镇山之宝：**零拷贝分段向量写（`iolist` / `write_vectored`）** 与 **单次主动流控阀门（`{active, once}` / `active_once`）**！

## 2. 核心机制循序推导

### 2.1 `tcp:write_vectored`：强类型零拼接版 `iolist`

在 Erlang 中，工程师从不用 `++` 拼接大字符串再发给网卡，而是直接传嵌套列表 `["{\"status\":\"", Status, "\"}\n"]`（即 `iolist`），交给底层通过操作系统的 `writev` 分散/聚集（Scatter/Gather I/O）系统调用一次性推给内核套接字缓冲区。

在静态类型的 Cel 中，这一思想进化为语义更加直白、零动态类型嵌套猜测的 **`Vec<Binary>` 向量写 `tcp:write_vectored(socket, chunks)`**：

```cer
encode_vectored_reply(status: String, detail: String): Vec<Binary> ->
    [
        <<"{\"status\":\""/utf8>>,
        string:to_binary(status),
        <<"\",\"detail\":\""/utf8>>,
        string:to_binary(detail),
        <<"\"}\n"/utf8>>
    ].
```

五段固定字面量与动态载荷只把各自的指针和长度排进 `Vec<Binary>`，**在用户态不做一字节的合并拷贝**，直接由 `tcp:write_vectored_timeout(socket, chunks, 3000)` 一次系统调用送出！（我们在 `scheduler-otp-project/src/protocol.cer` 中正是用它发送带换行符的 JSON 响应。）

### 2.2 UDP 无连接数据报 vs TCP 粘包流边界分帧

- **UDP（`stdlib/std/udp.cer`）**：天生保留报文边界。`udp:open(port, "127.0.0.1")` 打开端口后，每次 `udp:recv(sock, 4096, 2000)` 返回 `{peer_ip, peer_port, payload_bin}`——发一包就是收一包，不会粘包，但可能丢包或乱序；
- **TCP（`stdlib/std/tcp.cer`）**：可靠有序，但**它是毫无天然消息边界的字节流**！客户端分两次发出的两行 JSON，可能粘在一个 TCP 段里一起到，也可能一行 JSON 被切成两半先后到。

切勿手写脆弱的半包拼接状态机！`tcp.cer` 内置了硬件级干净的分帧器 `enum Packet` / `ActivePacket`：
- **`Line`**：按换行符 `\n` 切出完整一行（上限 `max_bytes` 防无换行超长恶意包攻击！）；
- **`Packet2` / `Packet4`**：按大端 2 字节或 4 字节长度头自动收齐整帧载荷（与第 09 章二进制帧协议天作之合）。

### 2.3 核心架构选型：三种 TCP 收包模式深度对决

这是整章最值得反复咀嚼的架构对照表：

| 模式 API | 驱动方式 | 优点 | 致命短板或适用场景 |
| :--- | :--- | :--- | :--- |
| **被动模式 `tcp:passive` + `recv_packet_timeout`** | 进程主动调函数阻塞拉取 | 天然利用 TCP 滑动窗口背压：你不调 `recv`，内核缓冲区满了就自动通知对端降速！ | 阻塞期间无法并行响应非套接字邮箱消息；仅适合纯粹一问一答的专用短连接 |
| **全主动模式 `tcp:active`** | 网卡来多少包，运行时无条件全塞进进程邮箱 | 纯事件消息驱动，吞吐上限高 | **严禁直接暴露公网！** 快发送方 + 慢消费进程 = 邮箱无限膨胀直至整机 OOM！ |
| **单次/定额主动 `tcp:active_once` / `active_n`** | **发一张令牌收一包（或 `N` 包），收完自动退回 `passive`！** | **鱼与熊掌兼得！** 既保持 `GenServer` 纯异步消息驱动不阻塞，又在忙不过来时自动锁死内核 TCP 接收窗口施加物理背压！ | **所有生产长连接网关的黄金标准**：处理完当前包后，显式再调一次 `tcp:active_once` 放行下一包！ |

## 3. 保持冷静（Keep It Cool）：别让单个串行 `accept` 成为新连接建立的咽喉

当突发一万个客户端同时在 1 秒内发起 TCP 三次握手连接你的任务调度服务时，如果只有**一个进程**在一个接一个地 `accept -> 处理请求 -> close`（像教学最简版那样），排在后面的客户端就会在内核全连接队列（`backlog`）里超时被拒！

生产级并发接入层（如原书第 23.5 节的并发 TCP 服务器骨架）遵循两条铁律：
1. **监听与会话彻底分离**：`Acceptor` 进程唯一的工作就是拿到新 `socket`，立刻派生独立的连接会话进程并通过 `tcp:controlling_process(socket, session_pid)` 移交套接字所有权，自己毫秒级转身继续 `accept` 下一个连接；
2. **预派生 Acceptor 池**：让多个工作进程同时在同一个 `listener` 句柄上等待 `accept`，彻底榨干多核并发建连吞吐。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **强制 `max_bytes` 帧上限**：Erlang `inet:setopts(Sock, [{packet, line}])` 若忘了额外配 `packet_size` 上限，恶意客户端发来 500 MB 不带换行符的字节流会撑爆缓冲；Cel 的 `tcp:active_once(socket, ActivePacket::Line, 4096)` 在函数签名上强制要求显式传入单帧最大字节预算 `max_bytes`，把防御写进 API 基因。

## 5. 完整可运行示例与本地双终端 TCP 联调实验

在线沙箱版 `ch21_sockets_and_active_once.cer` 演示了三层网络核心逻辑：① 用 `encode_vectored_reply` 组装 5 段零拼接响应缓冲；② 多层解码校验 UTF-8 与 JSON 操作名（`schedule` / `status` / `stop`）；③ 模拟 `window_budget = 1` 的 `{active, once}` 令牌流控循环——每次消费一帧先扣减令牌 `tokens -= 1`，业务处理完毕后显式重装填 `tokens += 1` 才允许接下一帧：

```cer
encode_vectored_reply(status: String, detail: String): Vec<Binary> ->
    [
        <<"{\"status\":\""/utf8>>,
        string:to_binary(status),
        <<"\",\"detail\":\""/utf8>>,
        string:to_binary(detail),
        <<"\"}\n"/utf8>>
    ].

dispatch_json_line(packet: Binary): Result<String, String> ->
    doc = json:parse(binary:to_utf8(packet)?)?,
    op = case json:get(doc, "op") of
        Some(field) -> json:as_str(field);
        None -> None
    end,
    case op of
        Some("status") -> Ok("read_tasks");
        Some("schedule") -> Ok("enqueue_task");
        Some("stop") -> Ok("save_and_stop");
        _ -> Err("unknown operation")
    end.

process_active_once_stream(frames: Vec<Binary>, window_budget: u64): Result<Vec<String>, String> ->
    handled: Vec<String> = vec:new(),
    tokens = window_budget,
    for frame in frames {
        if tokens == 0 ->
            return Ok(handled)
        end,
        tokens -= 1,
        action = dispatch_json_line(frame)?,
        vec:push(handled, action),
        tokens += 1
    },
    Ok(handled).

main(): Result<Vec<String>, String> ->
    chunks = encode_vectored_reply("ok", "active_once"),
    merged = binary:concat_parts(chunks)?,
    io:println(string:trim(binary:to_utf8(merged)?)),
    incoming = [
        binary:from_utf8("{\"op\":\"schedule\"}"),
        binary:from_utf8("{\"op\":\"status\"}"),
        binary:from_utf8("{\"op\":\"stop\"}")
    ],
    process_active_once_stream(incoming, 1).
```

运行在线沙箱验证：

```bash
cel run docs/tutorial/examples/ch21_sockets_and_active_once.cer --no-io --json
```

输出：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<Vec<String>,String>",
    "value": { "variant": "Ok", "value": ["enqueue_task", "read_tasks", "save_and_stop"] }
  },
  "stdout": "{\"status\":\"ok\",\"detail\":\"active_once\"}\n"
}
```

**本地双终端真实 TCP 联调实验**：打开两个终端窗口，在终端 A 启动监听 `4078` 端口的受监督持久化任务调度服务，在终端 B 用客户端脚本远程登记任务、取消任务、查询状态并优雅落盘停机：

```bash
# 终端 A：初始化快照并启动 TCP 4078 服务
cel run-project docs/tutorial/examples/projects/scheduler-otp-project main --allow-io --io-root /tmp --json -- seed net_sched.json
cel run-project docs/tutorial/examples/projects/scheduler-otp-project main --allow-io --io-root /tmp --timeout-ms 120000 --json -- serve net_sched.json 4078

# 终端 B：从另一个进程通过 TCP 操作并最终保存停机
cel run docs/tutorial/examples/scheduler_client.cer --allow-io --json -- 4078 schedule 5 0
cel run docs/tutorial/examples/scheduler_client.cer --allow-io --json -- 4078 schedule 6 60000
cel run docs/tutorial/examples/scheduler_client.cer --allow-io --json -- 4078 cancel 6
cel run docs/tutorial/examples/scheduler_client.cer --allow-io --json -- 4078 status
cel run docs/tutorial/examples/scheduler_client.cer --allow-io --json -- 4078 stop
```

## 6. 动手推演挑战：忘记重装填 `active_once` 令牌与三层解码拦截点

1. 在 `process_active_once_stream` 循环末尾注释掉 `tokens += 1`（模拟在处理完第一帧后忘记再次调用 `tcp:active_once` 重装填接收令牌），返回列表会变成什么？
2. 依次向 `dispatch_json_line` 传入 `binary:from_utf8("[")`（残缺 JSON）、`binary:from_utf8("{}")`（无 `op` 字段）和 `<<0xFF, 0xFE>>`（非法 UTF-8 字节），它们各自在哪一行被拦下？

<details>
<summary>核对推导</summary>

1. 注释掉 `tokens += 1` 后，第一帧 `"schedule"` 消耗完唯一的令牌 `1 -> 0`；处理第二帧时立即命中 `if tokens == 0 -> return Ok(handled) end`，只返回 `Ok(["enqueue_task"])`，后续报文全部留在内核套接字接收缓冲区等待——直观印证了 `active_once` 的单步阀门机制！
2. `<<0xFF, 0xFE>>` 在最内层 `binary:to_utf8(packet)?` 处即报错退出；`"[ "` 通过了 UTF-8 校验，但在外层 `json:parse(...)?` 处因语法未闭合提前返回解析错误；`"{}"` 成功解析为合法 JSON 对象，因缺少 `"op"` 落入最终分支返回 `Err("unknown operation")`。

</details>
