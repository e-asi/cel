# 第 10 章 · 并发编程漫游指南：海豚进程、邮箱与公平抢占

> **本章源码**：`docs/tutorial/examples/ch10_concurrency_dolphins.cer`  
> **对标《Erlang 趣学指南》**：第 10 章（10.1–10.4 并发编程漫游指南）  
> **第二卷揭幕**：正式进入 C1M（单机百万级轻量进程）并发运行时！

## 1. 故事引入：并发不是并行，更不是靠硬扛锁竞争换来的

开启第二卷之前，我们先对齐《Erlang 趣学指南》第 10 章开篇那个被无数面试搞混的概念：**并发（Concurrency）与并行（Parallelism）根本不是同一件事**。

- **并发是架构结构**：哪怕收银台只有一位店员（单核 CPU），只要他能交替接待排成两队的顾客而不会因为某位顾客翻钱包找零钱就让整家店停摆，这套系统就是并发的——它的核心诉求是**故障隔离与低延迟响应**；
- **并行是物理同时执行**：店里开了八个收银窗口（多核 CPU），八位店员在同一纳秒各自扫码收款——它的核心诉求是**吞吐加速**。

为什么传统操作系统线程做不到“每个网络连接、每笔会话、每个定时任务都独占一个独立执行体”？因为一个 OS 线程动辄预留 2 MiB 线程栈，创建一万个线程光栈内存就要吃掉 20 GiB，内核上下文切换更是沉重不堪。而在异步 `async/await` 回调模型里，一旦某个协程陷入纯 CPU 密集死循环而不主动 `await`，它就会把所在的工作线程彻底卡死，同线程上的成千上万个正常请求全部跟着超时陪葬！

Cel 的 C1M 进程运行时给出了与 BEAM 一脉相承、但兼具原生编译性能的答案：
1. **320 字节超轻量进程槽（`320B ProcessSlot`）**：休眠中的 C1M 进程不占用任何独立 OS 线程或臃肿协程栈，单机轻松承载百万级独立进程；
2. **4000 Reductions（归约步预算）公平抢占**：编译器在函数调用和循环回边自动织入轻量级步数扣减。任何进程连续消耗完约 `4000` 步预算就会被调度器公平挂起排回就绪队尾，搭配多核工作窃取（Work-Stealing），哪怕系统里混入几个恶意死循环进程，其余正常会话的尾延迟依然稳如磐石！

## 2. 核心机制循序推导

### 2.1 并发世界的三原色：`spawn`、`!` 与 `receive`

整个 C1M 并发大厦只建立在三个正交原语之上：

1. **创建新进程 `spawn(fn[...] () -> ... end)`**：派生一个全新进程在后台并发执行闭包逻辑，并立即向父进程返回新进程的唯一标识符 **`Pid`**（耗时仅微秒级，绝不阻塞父进程）；
2. **异步发信 `target_pid ! message`**：把消息投递进目标进程的信箱并立即返回（非阻塞！哪怕 `target_pid` 已经退出了，向死进程发消息也只是安静地丢弃，绝不会炸死发送方）；
3. **从自己的信箱收信 `receive ... after ms -> ... end`**：按模式匹配从当前进程自己的信箱中取出第一条吻合的消息处理；若信箱里暂时没有匹配消息，进程就零 CPU 消耗地挂起等待，直到新消息抵达或超时触发。

### 2.2 海豚三部曲：从“表演一次就退场”到“尾递归常驻服务”

复刻原书最经典的海豚训练场案例。如果你只写一个普通的 `receive` 函数：

```cer
// 第一代海豚：接完一条消息，函数走到底就正常退出了（'normal'）！
dolphin1(): void ->
    receive
        'do_a_flip' -> io:println("How about no?")
    end.
```

你会发现两个致命缺陷：第一，海豚只是自己在黑屋子里喊了一嗓子，站在屋外的调用者根本拿不到它的回复；第二，再给它发第二条指令时，这只海豚早就下班消失了！

怎么让海豚既能回信、又能一直活着接待下一条指令？把我们在第 01 章学的**元组打包回信地址 `{self(), trick}`** 和第 06 章学的**尾递归常驻循环**合体，就诞生了标准的第三代海豚 `dolphin_loop`：

```cer
dolphin_loop(): void ->
    receive
        {from, 'do_a_flip'} ->
            from ! "How about no?",
            dolphin_loop();
        {from, 'fish'} ->
            from ! "So long and thanks for all the fish!";
        _ ->
            dolphin_loop()
    end.
```

仔细看这三个分支的精妙分工：
- 收到 `{from, 'do_a_flip'}`：顺着信封上附带的发送者地址 `from` 把吐槽字符串寄回去，然后**尾递归调用 `dolphin_loop()`**（借助 TCO 零栈增长，继续守着信箱等下一封信）；
- 收到 `{from, 'fish'}`：心满意足地寄出《银河系漫游指南》的名台词 `"So long and thanks for all the fish!"`，并且**不再递归调用自己**——进程优雅地自然终止！
- 收到未知杂音 `_`：直接丢弃并递归回到下一轮等待，防止垃圾消息在信箱里越积越多。

## 3. 保持冷静（Keep It Cool）：阿姆达尔定律与“别给每颗子弹开进程”

刚见识到单机能开一百万个进程时，最容易让人热血上头，恨不得写个弹幕游戏把屏幕上的每一颗像素子弹、计算矩阵里的每一个浮点数都开成一个独立进程。**请立刻踩下刹车！**

首先重温**阿姆达尔定律（Amdahl's Law）**：如果一个程序中仍有 $P_s$ 比例的逻辑必须串行协调（比如所有子进程算完后都要挤进同一个汇总进程合并结果），那么就算给你一万颗 CPU 核心，理论最大加速比也永远跨不过 $\frac{1}{P_s}$ 的天花板——**50% 的串行度意味着哪怕在 64 核机器上最多也只能快 2 倍**！

其次，**进程是用来建模“拥有独立生命周期、需要故障隔离或异步等待外部事件的并发实体”的**（如一条玩家会话、一个独立定时任务协调器、一条数据库连接），而纯粹的数据密集型算术（如粒子坐标矩阵变换、图像像素过滤）应当放在单个进程内用紧凑的 `Vec<T>` 或 `Binary` 连续内存循环完成。另外，网上常见的“创建十万个进程围成一圈传令牌（Process Ring）”跑分只能测调度器空转，绝不能代表真实业务架构的好坏。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **零拷贝消息移交 vs BEAM 进程堆复制**：当你执行 `from ! reply_string` 且后续不再使用 `reply_string` 时，Cel 编译器基于第 05 章的所有权分析直接将消息所有权移交给目标信箱，避免了大负载跨进程深拷贝；
- **进程自省 `process:info(pid)`**：随时可以查询进程的存活状态、信箱深度、累计归约步数与精确内存占用（如 `inf.memory_bytes >= 320`）。

## 5. 完整可运行示例与 CLI 实验

`ch10_concurrency_dolphins.cer` 派生一只常驻海豚进程，先让它翻跟头（收到傲娇拒绝并继续存活），顺带用 `process:info(self())` 校验当前 C1M 进程槽状态，最后喂它一条鱼让它留下临别赠言并优雅退出：

```cer
dolphin_loop(): void ->
    receive
        {from, 'do_a_flip'} ->
            from ! "How about no?",
            dolphin_loop();
        {from, 'fish'} ->
            from ! "So long and thanks for all the fish!";
        _ ->
            dolphin_loop()
    end.

ask_dolphin(dolphin: Pid, trick: atom): String ->
    dolphin ! {self(), trick},
    receive
        reply: String -> reply
    after 1000 ->
        "dolphin swam away"
    end.

main(): String ->
    dolphin = spawn(fn() -> dolphin_loop() end),
    first = ask_dolphin(dolphin, 'do_a_flip'),
    io:println(first),
    slot_ok = case process:info(self()) of
        Some(inf) -> inf.memory_bytes >= 320;
        None -> false
    end,
    io:println(if slot_ok -> "c1m-slot-ok"; _ -> "missing-info" end),
    ask_dolphin(dolphin, 'fish').
```

运行验证：

```bash
cel check docs/tutorial/examples/ch10_concurrency_dolphins.cer --json
cel run docs/tutorial/examples/ch10_concurrency_dolphins.cer --no-io --json
```

实测输出（注意统计信息里的 `"jitFrames": "c1m-proc"`，表明已切入原生 C1M 轻量进程调度引擎！）：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "String",
    "value": "So long and thanks for all the fish!"
  },
  "stdout": "How about no?\nc1m-slot-ok\n"
}
```

## 6. 动手推演挑战：喂完鱼之后再叫它翻跟头会怎样？

在 `main()` 末尾收到 `'fish'` 的回复之后，如果再追加一次 `ask_dolphin(dolphin, 'do_a_flip')` 作为最终返回值，程序会崩溃报错、永久卡死，还是体面地返回某个字符串？为什么？

<details>
<summary>核对推导</summary>

程序既不会崩溃，也不会永久卡死，而是在等待 1000 毫秒后体面地返回 `"dolphin swam away"`！原因有二：① 海豚进程在处理完 `'fish'` 分支后没有递归调用 `dolphin_loop()`，已经正常终止；② 在 Cel 与 Erlang 模型中，用 `!` 向一个已经死掉的 `Pid` 发信是完全合法的无操作（消息被静默丢弃），随后调用方的 `receive ... after 1000` 超时保护准时触发，将异常转化为可控返回值。到了第 12 章加上 `monitor` 后，我们甚至连这 1000 毫秒都不用傻等，海豚退出的同一微秒就能立刻收到通知！

</details>
