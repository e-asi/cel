# 第 20 章 · 打包交付与在线热升级：从便携包到不停机状态迁移

> **本章源码**：`docs/tutorial/examples/ch20_packaging_and_hot_upgrade.cer`  
> **对标《Erlang 趣学指南》**：第 21 章（发布包 Release）+ 第 22 章（Process Quest 在线升级与 `relup` 地狱复盘）  
> **吸收现役课程**：全面升级原第 11 课 `package_entry.cer`

## 1. 故事引入：原书让人抓狂的 25 步手工 `relup`，怎么进化成现代签名交付？

读过《Erlang 趣学指南》第 22.5 节的读者，大概一辈子都忘不了作者为网游 *Process Quest* 做一次从 `1.0.0` 到 `1.1.0` 的在线热升级时那段欲哭无泪的吐槽：你得手写 `.appup`、生成 `reltool.config`、调用 `systools:make_relup`、打包 `tar.gz`、按精确目录层级挪包、再进远程控制台敲 `release_handler:unpack_release` 和 `install_release`……整整二十多步手工仪式，错一个标点符号就前功尽弃！

为什么部署和升级在工程界这么重要？因为代码在开发机上用 `cel run-project` 跑通只走了万里长征一半——在生产环境里，你需要：
1. **可复现的单文件交付制品**（无需把一堆散装 `.cer` 源码和目录结构拷到目标服务器）；
2. **防篡改的密码学发布签名**（拒绝未授权字节码注入）；
3. **有状态服务的不停机 Schema 在线迁移（`code_change`）**——当 v1 调度器内存里正揣着两千个待执行任务 `{id, due_ms}` 时，怎么在不丢一笔任务、不断一条连接的前提下，把内存状态平滑扩充成带重试上限与队列优先级的 v2 结构体 `JobV2`？

## 2. 核心机制循序推导

### 2.1 Cel 一体化四级构建交付链路

对比 Erlang 历史上碎片化的 `erlc` / `escript` / `systools` / `reltool` / `rebar3`，`cel` CLI 内置了从单模块字节码到独立二进制的完整确定性打包阶梯：

| 交付命令 | 产物后缀与形态 | 核心适用场景 |
| :--- | :--- | :--- |
| **`cel compile DIR --deterministic`** | `.ccm`（Cel Compiled Module） | 剥离时间戳噪声、哈希 100% 可复现的编译字节码模块 |
| **`cel pack DIR --out app.cpl`** | `.cpl`（Library Package） | 供下游项目复用的单文件虚拟机库包 |
| **`cel escriptize DIR --out tool.cps`** | `.cps`（Script Package） | 内封入口模块与全部依赖的单文件便携可执行包，拷到任何装有兼容 `cel` 的机器直接 `cel run tool.cps` |
| **`cel bundle-exe DIR` / `cel bundle sign`** | 独立原生可执行文件 / `.cpr` 签名发布包 | 零外部依赖独立分发，或带 Ed25519 密钥签名与单调防重放计数器的安全热发布包（`cel release` / `cel upgrade`） |

无论是源码直接运行 `cel run-project`，还是从打包后的 `.cps` 启动，程序都会进入同一段 `main()` 入口，并通过 `application:args()` 读取 `--` 之后传入的业务命令行参数。

### 2.2 在线热升级的物理本质：冻结时刻与 `code_change` 状态迁移

很多外行以为“热代码升级”像魔法一样随时随地把运行到一半的函数指令换掉。其实它的底层机制非常清晰严谨：

1. **本地调用 vs 模块限定调用**：进程在同一个模块内部做无前缀尾递归 `loop(state)` 时，运行的是**当前旧版本代码**；只有当它发起**跨模块限定调用 `mod:loop(state)`**（或由 OTP `GenServer` 主循环托管）时，才会切入最新加载的新版模块代码（节点内存同时最多保留新旧两代版本，加载第三代前会清理仍滞留在第一代古董代码上的进程）；
2. **三步冻结迁移协议（`sys:suspend -> code_change -> sys:resume`）**：
   - 发布协调器先向目标 `GenServer` 发送系统级 **`sys:suspend`** 指令：服务暂停从邮箱消费新业务请求（新请求安全排队在信箱里不丢失），稳稳停在事件循环安全点；
   - 调用新版模块的 **`code_change(old_vsn, old_state, extra)`** 转换函数，将旧版内存结构 `StateV1` 无损映射为新版结构 `StateV2`（例如为每项历史任务补齐默认字段 `max_retries: 3, queue_tag: "critical"`）；
   - 切换代码指针并执行 **`sys:resume`**，服务带着升级后的 `StateV2` 立刻恢复消费信箱里刚才排队的业务请求！

## 3. 保持冷静（Keep It Cool）：阻塞在无限 `accept` 里的子进程是热升级杀手！

在《Erlang 趣学指南》第 22.5 节第 298 页，作者记录过一个价值千金的真实翻车现场：当发布协调器升级一个网络应用时，如果某个工作进程正**死死阻塞在没有超时的底层同步调用（例如无限阻塞的 `tcp:accept(listener)`）上，根本不回主消息循环检查系统控制信箱**，会发生什么？

发布协调器发出 `sys:suspend` 后左等右等得不到该进程响应，一旦耗尽升级挂起超时预算，**运行时为了防止整个升级事务永久死锁，会直接强杀掉那个卡死的工作进程！**

从中我们提炼出两条生产铁律：
1. **绝不在需要参与热升级的受管进程里执行无限期阻塞 I/O**：网络接收循环应当使用带超时的 `tcp:accept_timeout` / `accept_or_shutdown_timeout` 或下一章的 `{active, once}` 消息驱动模式，确保进程随时能回到事件循环响应系统挂起与优雅关停信号；
2. **非必要不滥用有状态热更**：对于无状态或已具备跨节点主备切换（第 25 章）的服务，滚动重启往往比编写复杂的双向状态迁移脚本更简单稳妥；把在线签名热升级留给真正不能断开长连接的有状态核心节点。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **编译期结构化状态迁移校验 vs 运行时元组下标盲改**：在 Erlang 中，因为 `#state{}` 记录只是元组，一旦给记录中间插了一个新字段而忘了写 `code_change` 把旧 4 元组扩成新 5 元组，升级完下一秒所有模式匹配直接集体崩溃（`badrecord`）！在 Cel 中，`StateV1` 到 `StateV2` 的字段映射由编译器做 100% 静态类型核验，漏填任何一个新字段根本无法通过 `cel check`，并且 `cel bundle sign` / `verify` 原生内置了防降级重放计数器校验。

## 5. 完整可运行示例与本地打包交付实验

在线沙箱版 `ch20_packaging_and_hot_upgrade.cer` 将 `application:args()` 入口命令解析与 `StateV1 -> StateV2` 在线状态迁移融合在一起：当命令为 `"resume"`（无命令行参数时的默认值）时，程序将内存中搭载两项旧格式二元组任务 `[{101, 1250}, {102, 1800}]` 的 `StateV1` 在线迁移为补齐了 `max_retries: 3` 和 `queue_tag: "critical"` 的 `StateV2`，并判定第 `1250` 毫秒首项任务已升级就绪：

```cer
struct StateV1 {
    schema: u64,
    jobs: Vec<{u64, u64}>
}

struct JobV2 {
    id: u64,
    due_ms: u64,
    max_retries: u64,
    queue_tag: String
}

struct StateV2 {
    schema: u64,
    jobs: Vec<JobV2>
}

code_change_v1_to_v2(old_vsn: u64, old: StateV1, default_retries: u64): Result<StateV2, String> ->
    if old_vsn != 1 -> return Err("unsupported source schema") end,
    upgraded: Vec<JobV2> = vec:new(),
    for pair in old.jobs {
        {id, due_ms} = pair,
        vec:push(upgraded, JobV2 {
            id: id,
            due_ms: due_ms,
            max_retries: default_retries,
            queue_tag: "critical"
        })
    },
    Ok(StateV2 { schema: 2, jobs: upgraded }).

entry_dispatch(command: String, now_ms: u64): Result<String, String> ->
    case command of
        "seed" -> Ok("seeded-v2");
        "resume" ->
            v1 = StateV1 { schema: 1, jobs: [{101, 1250}, {102, 1800}] },
            v2 = code_change_v1_to_v2(v1.schema, v1, 3)?,
            first = clone(v2.jobs[0]),
            if now_ms >= first.due_ms ->
                Ok(string:join([first.queue_tag, ":ready"], ""))
            ; _ ->
                Ok(string:join([first.queue_tag, ":pending"], ""))
            end;
        _ -> Err("expected seed or resume")
    end.

main(): Result<String, String> ->
    args = application:args(),
    command = if len(args) == 0 -> "resume"; _ -> clone(args[0]) end,
    io:println(command),
    entry_dispatch(command, 1250).
```

运行在线沙箱验证：

```bash
cel run docs/tutorial/examples/ch20_packaging_and_hot_upgrade.cer --no-io --json
cel run docs/tutorial/examples/ch20_packaging_and_hot_upgrade.cer --no-io --json -- seed
```

默认无参运行输出 `"resume\n"` 并返回 `Ok("critical:ready")`；带上 `-- seed` 参数运行则输出 `"seed\n"` 并返回 `Ok("seeded-v2")`。

**本地打包 `.cps` 便携交付包实战**：把上一章的完整工程 `scheduler-otp-project` 编译为确定性 `.ccm` 并打包成单文件可执行包 `/tmp/scheduler_otp.cps`，直接从生成的单文件包跑通 `seed` 与 `resume`：

```bash
cel check docs/tutorial/examples/projects/scheduler-otp-project --json
cel compile docs/tutorial/examples/projects/scheduler-otp-project --deterministic --json
cel escriptize docs/tutorial/examples/projects/scheduler-otp-project --out /tmp/scheduler_otp.cps --json
cel run /tmp/scheduler_otp.cps --allow-io --io-root /tmp --json -- seed packaged.json
cel run /tmp/scheduler_otp.cps --allow-io --io-root /tmp --json -- resume packaged.json
```

## 6. 动手推演挑战：未知命令行参数与源版本失配

1. 在本地终端运行 `cel run docs/tutorial/examples/ch20_packaging_and_hot_upgrade.cer --no-io --json -- pause`（传入陌生子命令 `pause`），`stdout` 与 `result` 分别是什么？
2. 如果在在线编辑器中把 `StateV1 { schema: 1, ... }` 里的 `schema` 改成 `99`（模拟不小心在已经是新版的内存上重复跑了 v1 迁移函数），`code_change_v1_to_v2` 的哪一道防线会生效？

<details>
<summary>核对推导</summary>

1. 传入 `-- pause` 时，`len(args)` 为 `1`，`command` 取到 `args[0]` 即 `"pause"` 并打印出来；随后 `entry_dispatch` 落入兜底分支返回 `Err("expected seed or resume")`。
2. `schema: 99` 会立即命中 `code_change_v1_to_v2` 首行的源版本守卫 `if old_vsn != 1 -> return Err("unsupported source schema") end`，通过 `?` 中止错误迁移——编写热升级状态转换函数时，永远要先核对源 Schema 版本号，拒绝盲目转换未知版本的状态！

</details>
