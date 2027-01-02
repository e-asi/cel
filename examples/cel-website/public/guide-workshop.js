"use strict";
(() => {
    const tr = (zh, en) => ({ zh, en });
    const workshops = {
        "ch01_starting_out.cer": {
            title: tr("零延迟与 4 字节 RGBA 像素会发生什么？", "What happens with zero delay and a 4-byte RGBA pixel?"),
            challenge: tr("保持 now_ms = 1000，把 delay_ms 改成 0，同时把 coral 改成 <<240:8, 128:8, 64:8, 255:8>>。先预测三行打印与返回值，再运行核对。", "Keep now_ms = 1000, set delay_ms to 0, and change coral to <<240:8, 128:8, 64:8, 255:8>>. Predict all three printed lines and the return value before running."),
            explanation: tr("打印变为 1000、true、true，返回值变为 0。等号让零延迟任务在提交当刻即到期；而 <<r:8, g:8, b:8>> 要求精确匹配 3 字节整块二进制，多出 alpha 通道会落入兜底分支 _ -> 0。", "The output becomes 1000, true, true and the return value becomes 0. Equality makes a zero-delay task ready immediately, while <<r:8, g:8, b:8>> requires an exact 3-byte binary, sending a 4-byte RGBA value to the wildcard branch."),
            reading: "shell",
            link: tr("在 Shell 文档中查看更多会话技巧", "Explore interactive shell sessions")
        },
        "ch02_modules_and_programs.cer": {
            title: tr("打印的值和返回的值分别交给谁？", "Who consumes printed text versus the return value?"),
            challenge: tr("只把 remaining_ms(1100, due_ms) 改成 remaining_ms(1300, due_ms)。预测 stdout 和 result 是否都会改变？为什么 remaining_ms 要先判断 now_ms >= due_ms？", "Change only remaining_ms(1100, due_ms) to remaining_ms(1300, due_ms). Predict whether both stdout and result change, and why remaining_ms checks now_ms >= due_ms first."),
            explanation: tr("第二行打印从 150 变为 0，但 main() 依然返回 true。前置比较防止了无符号 u64 在逾期时刻发生减法下溢，而 --json 报告将面向人类的 stdout 与面向调用方的带类型 result 严格分离。", "The second printed line changes from 150 to 0 while main() still returns true. The guard prevents unsigned u64 underflow once time passes due_ms, and --json separates human-facing stdout from caller-facing result."),
            reading: "cli",
            link: tr("查阅 CLI 类型检查与 JSON 执行报告", "Read about CLI type checks and JSON reports")
        },
        "ch03_pattern_matching.cer": {
            title: tr("如果把通配子句移到最前面，编译器会放行吗？", "Will the compiler allow a wildcard clause above specific ones?"),
            challenge: tr("先试着把 latency(_: i64) 移到 latency(0: i64) 之前观察编译诊断；恢复顺序后，把 verify_tagged('probe', {'probe', 99}) 的第一个参数改成 'metric'。", "Try moving latency(_: i64) above latency(0: i64) and inspect the diagnostic. Restore it, then change the first argument of verify_tagged('probe', {'probe', 99}) to 'metric'."),
            explanation: tr("无条件通配子句前置会被编译器直接报 unreachable clause 错误拦下，杜绝死分支静默上线。改为 'metric' 后，钉住模式 ^expected_tag 比较 'metric' != 'probe'，安全走兜底分支打印 foreign tag。", "Placing an unconditional wildcard first is rejected at compile time as an unreachable clause. Passing 'metric' makes the pinned pattern ^expected_tag fail equality against 'probe', printing foreign tag."),
            reading: "sd-pattern-matching",
            link: tr("深入阅读模式匹配与穷尽性编译器原理", "Dive into pattern matching and exhaustiveness checking")
        },
        "ch04_types_and_traits.cer": {
            title: tr("到期任务会自动排序吗？新增枚举变体漏处理会怎样？", "Are due tasks sorted, and what if an enum variant is missed?"),
            challenge: tr("把压入任务 3 的整行移到任务 1 之前并预测返回顺序；再试着给 enum Food 增加 Krill 变体但不改 food_calories，观察编译器的反应。", "Move the push for task 3 above task 1 and predict the returned IDs. Then add Krill to enum Food without updating food_calories and run a check."),
            explanation: tr("返回顺序变为 [3, 1]：截止时刻决定是否入选，Vec<Task> 的登记顺序决定输出位置。给 Food 增加 Krill 后编译器立即报非穷尽匹配错误，比运行时崩溃或乐观成功类型化早一步锁死遗漏。", "The returned IDs become [3, 1]: deadlines decide membership while vector order decides position. Adding Krill triggers a compile-time exhaustiveness error before any code can run."),
            reading: "sd-generics-traits-and-tail-calls",
            link: tr("阅读泛型 Trait 单态化设计", "Read about generic trait monomorphization")
        },
        "ch05_ownership_and_borrowing.cer": {
            title: tr("如果第一趟推导式不用借用 &readings 会发生什么？", "What happens if the first comprehension moves readings instead of borrowing?"),
            challenge: tr("先把 0..=limit 改成半开区间 0..limit 预测第一行输出；再试着把推导式里的 n <- &readings 改成 n <- move readings，看哪一行首先触发所有权诊断。", "Change 0..=limit to the half-open range 0..limit and predict the first line. Then replace n <- &readings with n <- move readings and see which line fails ownership checking."),
            explanation: tr("半开区间 0..10 by 5 不含终点 10，第一行打印变为 5。若第一趟用 move readings 消费掉向量，紧接着的 len(readings) 会立刻触发 use of moved value 编译错误，证明前借用、尾移动才是零拷贝最优解。", "The half-open range 0..10 by 5 excludes 10, printing 5. Moving readings in the comprehension makes len(readings) fail compile-time ownership checking immediately."),
            reading: "ownership",
            link: tr("阅读所有权、只读借用与跨进程零拷贝规则", "Read about ownership, borrowing, and zero-copy transfers")
        },
        "ch06_recursion_and_closures.cer": {
            title: tr("闭包捕获的是变量名引用，还是创建那一刻的值快照？", "Does a closure capture a mutable variable alias or a creation-time value?"),
            challenge: tr("把 offset = 99 移到 calibrate 闭包创建之前（替换最初的 2），重新推演三项校准值、偶数计数打印值与尾递归总和。", "Move offset = 99 above the creation of calibrate (replacing 2). Trace the three calibrated readings, the printed even count, and the tail-recursive sum."),
            explanation: tr("fn[bias: i64 = offset] 在闭包创建瞬间按值锁定 bias = 99，读数变为 [102, 103, 104]；其中 102 和 104 为偶数（打印 2），总和返回 309。创建之后的外部重绑定绝不会篡改闭包内部环境。", "fn[bias: i64 = offset] captures 99 at creation time, yielding [102, 103, 104]. Two readings are even (printing 2) and the sum returns 309."),
            reading: "sd-generics-traits-and-tail-calls",
            link: tr("查阅闭包环境捕获与尾调用消除机制", "Inspect closure capture and tail-call elimination")
        },
        "ch07_errors_and_defer.cer": {
            title: tr("交换 defer 栈序与在 try ... of 分支里抛错会发生什么？", "What happens when swapping defer order or faulting inside try ... of?"),
            challenge: tr("先交换 order_cost_with_audit 开头两行 defer（先写 2、后写 1）预测 cleanup_flag；再思考：若把 safe_unit_share 的 of 分支 {'capped', 100} 改成 {'capped', 100 / 0}，底下的 catch 'error':'badarith' 会抓住它吗？", "First swap the two defer lines in order_cost_with_audit (store 2 first, then 1) and predict cleanup_flag; next, if {'capped', 100} in safe_unit_share's of arm becomes {'capped', 100 / 0}, will sibling catch 'error':'badarith' catch it?"),
            explanation: tr("cleanup_flag 打印变为 2（? 早退时 defer 仍按 LIFO 逆序执行：1 先跑、2 最后覆盖）。而 of 分支内的 100 / 0 不会被同级 catch 捕获——of 享有尾安全隔离，直接跳过同级 catch 跑完 after 后向外层冒泡！", "cleanup_flag prints 2 (defers run LIFO even on ? early return). And 100 / 0 inside the of arm is NOT caught by sibling catch: of arms are tail-isolated from try's catch clauses, running sibling after before propagating outward!"),
            reading: "semantics",
            link: tr("查阅四段式 try/catch/after、? 传播与 defer 契约", "Read the 4-part try/catch/after, ? propagation, and defer contract")
        },
        "ch08_modern_syntax_and_pipes.cer": {
            title: tr("把尾参管道 |>> 换成首参管道 |>，结果为什么正负翻转？", "Why does replacing pipe-last |>> with pipe-first |> flip the sign?"),
            challenge: tr("把 5 |> sub_args(2) |>> sub_args(10) 里的 |>> 改成 |>；再在 lookup_raw_quota 中把 tier >= 1 放宽为 tier != 0 并测试 quota_to_u8(-1)，观察它落入 else 的哪一条分支。", "Replace |>> with |> in 5 |> sub_args(2) |>> sub_args(10); then relax lookup_raw_quota to tier != 0 and call quota_to_u8(-1) to see which else branch runs."),
            explanation: tr("管道结果从 7 变为 -7：3 |> sub_args(10) 展开为 sub_args(3, 10) = -7，而尾参 3 |>> sub_args(10) 展开为 sub_args(10, 3) = 7。传入 -1 时 lookup_raw_quota 返回 Some(-40)，随后 scale_checked 返回 Err，在 maybe 中精准分流进 Err(_) -> -2！", "The pipe result flips from 7 to -7 because 3 |> sub_args(10) means sub_args(3, 10), whereas 3 |>> sub_args(10) means sub_args(10, 3). For -1, scale_checked returns Err, routing cleanly to Err(_) -> -2 in maybe."),
            reading: "language-reference",
            link: tr("查阅完整语法糖、双管道与受检转型参考", "Explore ergonomic syntax, dual pipes, and checked casts")
        },
        "ch09_functional_algorithms.cer": {
            title: tr("第一条横向联络道施工涨价后，最优路线会怎样改道？", "How does roadwork on the first crossover reroute Heathrow-to-London?"),
            challenge: tr("把第一个街区 Section { a: 50, b: 10, x: 30 } 的横向耗时 x: 30 改成 x: 60。不动其余街区，先手算新的最短总耗时和路线串，再运行验证。", "In the first Section { a: 50, b: 10, x: 30 }, raise x from 30 to 60. Hand-calculate the new optimal cost and path string before running."),
            explanation: tr("走 B(10)+X(60)=70 反超直接走北线 A(50)，因此前两段改为连走北线 A(50)+A(5)=55，在第二条联络道 X(20) 切回南线（75），再走 B(2)+B(8)，返回 {85, \"AAXBB\"}。", "Taking B(10)+X(60)=70 now loses to A(50), so the optimal route stays on A for two blocks (50+5=55), crosses on the second X(20) to 75, and finishes B(2)+B(8) for {85, \"AAXBB\"}."),
            reading: "language-reference",
            link: tr("查阅列表折叠与函数式控制流参考", "Review functional folds and control flow")
        },
        "ch10_sequences_strings_and_binaries.cer": {
            title: tr("如果漏写 /signed 位段修饰符，零下 12 度会变成多少度？", "What happens to -12°C if you omit the /signed bit-segment modifier?"),
            challenge: tr("把 decode_packet 中的 temp:16/signed-big 改成默认无符号的 temp:16/big 运行一次；恢复后，试着删掉末尾的 , rest/binary 观察粘包帧会发生什么。", "Change temp:16/signed-big in decode_packet to unsigned temp:16/big and run; restore it, then delete , rest/binary to see how coalesced trailing bytes behave."),
            explanation: tr("-12 的 16 位补码 0xFFF4 按无符号解读会瞬间变成 65524！而删掉 rest/binary 后，因末尾还粘着 4 字节 \"TAIL\"，精确帧长度不匹配，安全落入兜底分支返回 Err(\"malformed packet\")。", "In 16-bit two's complement, -12 (0xFFF4) reads as 65524 when unsigned! Removing rest/binary causes the exact-length frame match to fail against the 4-byte \"TAIL\" trailer, returning Err(\"malformed packet\")."),
            reading: "sd-sequences-and-bytes",
            link: tr("深入了解 Vec、CowBinary 零拷贝切片与 UTF-8 布局", "Explore Vec, CowBinary zero-copy slicing, and UTF-8 layout")
        },
        "ch11_maps_sets_trees_and_queues.cer": {
            title: tr("双端队列插队 in_r vs 排队 in_back，以及严格删除 gb_trees:delete", "Deque front-insertion in_r vs. in_back and strict gb_trees:delete"),
            challenge: tr("把 queue:in_r(..., 10) 改成普通队尾入队 queue:in_back(..., 10) 预测返回的 q= 区间；再把幂等删除 gb_trees:delete_any(t1, 99) 换成严格删除 gb_trees:delete(t1, 99)?。", "Change queue:in_r(..., 10) to queue:in_back(..., 10) and predict q=; then replace idempotent gb_trees:delete_any(t1, 99) with strict gb_trees:delete(t1, 99)?."),
            explanation: tr("改为 in_back 后入队次序为 [20, 30, 10]，弹出队首 20 后队尾为 10，返回 q=20..10。而 gb_trees:delete 要求键必须存在，面对缺失键 99 立即返回 Err 并经 ? 提前报错退出。", "With in_back, the queue holds [20, 30, 10], so popping front yields 20 and rear peek yields 10 (q=20..10). Strict gb_trees:delete requires an existing key and returns Err on missing key 99."),
            reading: "sd-ordered-map",
            link: tr("深入了解有序映射、复合键与持久化树容器实现", "Dive into ordered maps, composite keys, and persistent trees")
        },
        "ch12_combinators_codecs_and_values.cer": {
            title: tr("为什么默认 binary_to_term 拦住了 'invoice_total' 却放行 'ok'？", "Why does default binary_to_term block 'invoice_total' yet allow 'ok'?"),
            challenge: tr("把 opt_port = Some(90) 改成 Some(60000) 观察端口校验回退；再把 term:put 里的键 'invoice_total' 换成 'ok'，观察返回值末尾的 whitelist_blocked 变成什么。", "Change opt_port = Some(90) to Some(60000) to test port fallback; then replace 'invoice_total' in term:put with 'ok' and inspect whitelist_blocked."),
            explanation: tr("60000 + 8000 超出 65535，经 option:and_then 过滤为 None 后回退至 8080。'ok' 属于 binary_to_term 默认内置的 6 个基础原子白名单之一，因此无需额外传 allowed 也能直接解码（whitelist_blocked=false）。", "60000 + 8000 exceeds 65535, so option:and_then filters it to None and unwrap_or falls back to 8080. 'ok' is one of the 6 built-in safe atoms allowed by binary_to_term, flipping whitelist_blocked to false."),
            reading: "term-wire",
            link: tr("阅读 UCT 二进制 Term 电线格式与原子白名单机制", "Read about the UCT binary Term wire format and atom whitelists")
        },
        "ch13_concurrency_dolphins.cer": {
            title: tr("海豚吃完鱼退场后，再向它的 Pid 发消息会炸死调用方吗？", "Does messaging a terminated dolphin Pid crash the caller?"),
            challenge: tr("在 main() 收到 'fish' 回复之后，再调用一次 ask_dolphin(dolphin, 'do_a_flip') 作为返回值。预测程序会报错崩溃还是返回特定文本？", "After ask_dolphin(dolphin, 'fish'), call ask_dolphin(dolphin, 'do_a_flip') once more and return its result. Will it crash or return a fallback string?"),
            explanation: tr("不会崩溃，1000 毫秒后平滑返回 \"dolphin swam away\"。海豚处理 'fish' 后未尾递归已正常退出；向已死 Pid 执行 ! 异步发信会被运行时安全丢弃，由调用方的 after 1000 超时兜底接管。", "It never crashes; after 1000 ms it cleanly returns \"dolphin swam away\". Sending ! to an exited Pid is a safe no-op, and the caller's after 1000 timeout branch handles the silence."),
            reading: "scheduler",
            link: tr("阅读 C1M 进程邮箱与 4000 Reductions 公平抢占", "Read about C1M mailboxes and fair preemption")
        },
        "ch14_fridge_and_timeouts.cer": {
            title: tr("并发连取两次同一块豆腐，谁能拿到唯一的那一块？", "If two concurrent requests ask for the only tofu, which Ref gets it?"),
            challenge: tr("把 second_req = send_take(fridge, \"milk\") 也改成取 \"tofu\"，保持先 await_take(second_req)、后 await_take(first_req) 的乱序领取不变。猜猜打印值和返回值分别是谁拿到 tofu？", "Change second_req to also request \"tofu\", keeping await_take(second_req) before await_take(first_req). Which wait gets \"tofu\" and which gets \"missing\"?"),
            explanation: tr("依然打印 missing、返回 tofu！结果归属由请求进入冰箱邮箱的先后顺序决定：first_req 先被冰箱消费拿走唯一豆腐并寄出回信，即使调用方先拆 second_req 的信封，里面装的仍是 NotFound。", "It still prints missing and returns tofu! Ownership of the item is decided by arrival order at the fridge's mailbox: first_req arrived first and won the tofu, even though the caller awaited second_req first."),
            reading: "selective-receive",
            link: tr("深入阅读 Ref 书签与选择性接收性能机制", "Read how Ref bookmarks optimize selective receive")
        },
        "ch15_links_monitors_and_critic.cer": {
            title: tr("如果不用 'kill' 而用普通退出原因，能杀掉 trap_exit 的死循环进程吗？", "Can a non-'kill' exit signal stop a process trapping exits?"),
            challenge: tr("把 process:exit(stubborn, 'kill') 中的 'kill' 改成 'please_stop'。观察 stubborn 是否还会退出，以及第一行打印变成了什么？", "Replace 'kill' in process:exit(stubborn, 'kill') with 'please_stop'. Does stubborn exit, and what happens to the first printed line?"),
            explanation: tr("stubborn 不会退出，第一行等待 1000ms 超时后打印 unexpected。普通退出信号会被开启 trap_exit(true) 的进程转成邮箱消息忽略掉；只有 'kill' 不可被拦截，并在向邻居传播时一步降级为 'killed'。", "stubborn stays alive and the caller times out after 1000 ms, printing unexpected. Trapping exits converts ordinary signals into mailbox messages; only 'kill' is untrappable, downgrading to 'killed' across links."),
            reading: "sd-actor-messaging",
            link: tr("阅读链接传播、'kill' 降级与监控器排空契约", "Study link propagation, 'kill' downgrade, and monitor flushing")
        },
        "ch16_concurrent_scheduler_v1.cer": {
            title: tr("重复用同一个任务 ID 登记两次，只取消一次会怎样？", "What if the same task ID is scheduled twice before cancelling once?"),
            challenge: tr("在取消前连续调用两次 rpc_schedule(srv, 2, 30) 和 rpc_schedule(srv, 2, 60000)，再调一次 rpc_cancel(srv, 2)。为什么旧定时器可能漏网？应当在 maps:put 前补什么动作？", "Schedule ID 2 twice (with 30 ms and 60000 ms) before calling rpc_cancel(srv, 2) once. Why can the first timer still fire, and what should precede maps:put?"),
            explanation: tr("直接 maps:put(timers, uid, tref) 会覆盖掉第一次的 TimerRef 句柄而不取消时间轮里的旧槽！在覆盖前先检查 maps:remove(timers, uid) 并对旧句柄调 timer:cancel，即可彻底杜绝幽灵定时投递。", "Overwriting the map key loses the first TimerRef without cancelling its wheel entry. Removing any existing TimerRef and calling timer:cancel before inserting the replacement closes the leak."),
            reading: "sd-wait-registry-and-timers",
            link: tr("查阅 64 位单调分层时间轮与 O(1) 取消原理", "Read about the hierarchical timer wheel and O(1) cancellation")
        },
        "ch17_otp_gen_server.cer": {
            title: tr("异步 cast 不等回复，为什么随后的同步 Ready 一定能看到取消已生效？", "Why is Ready guaranteed to observe the preceding asynchronous Cancel cast?"),
            challenge: tr("先注释掉 gen_server:cast(srv, Cast::Cancel(0)) 观察返回值多出了哪个任务；再思考为什么恢复 cast 后绝不会出现 Ready 抢在 Cancel 前执行的乱序？", "Comment out gen_server:cast(srv, Cast::Cancel(0)) to see which ID reappears. Then explain why Ready can never overtake Cancel when sent from the same caller."),
            explanation: tr("注释后返回 [0, 1, 3]，证明 init_continue 种下的 0 号任务先于一切外部请求完成初始化。恢复后，同一发送方发往同一接收方的消息严格保持点对点 FIFO 顺序，Cancel 必先于随后的 Ready 被消费。", "Without Cancel, [0, 1, 3] returns, proving init_continue ran before external calls. With Cancel restored, point-to-point FIFO ordering guarantees the server processes the cast before the subsequent call from the same sender."),
            reading: "actor-guide",
            link: tr("查阅 OTP 行为契约与延迟回复转交", "Review OTP behaviour contracts and deferred replies")
        },
        "ch18_statem_and_trade.cer": {
            title: tr("阶段没变时，被 postpone 推迟的事件会提前重放吗？", "Are postponed events replayed before the phase actually changes?"),
            challenge: tr("把开启谈判的 step_trade(m1, items, 10) 改成再塞一件装备 step_trade(m1, items, 105)（仍停留在阶段 0）。预测紧接着的 next_event 会弹出 101 吗？超时世代检查会输出什么？", "Replace step_trade(m1, items, 10) with step_trade(m1, items, 105) so the machine stays in phase 0. Does next_event replay 101, and what does accepts_timeout print?"),
            explanation: tr("next_event 返回 None，超时检查打印 stale-accepted！被 postpone 的事件只有在 next_state 切换到不同阶段时才会转入 ready 重放队列，避免在原阶段原地无限重放死循环。", "next_event returns None and accepts_timeout prints stale-accepted. Postponed events move to the ready queue only when next_state transitions to a different phase."),
            reading: "actor-guide",
            link: tr("阅读状态机事件推迟与幽灵超时防御", "Read about state machine postponement and timeout generations")
        },
        "ch19_event_pg_and_logger.cer": {
            title: tr("为什么动态调日志级别用 persistent_term，而记比分不能用它？", "Why store log thresholds in persistent_term, but never live scores?"),
            challenge: tr("把开头的 <<\"info\">> 改成 <<\"warning\">> 观察日志过滤效果；再思考如果每得一分都调 persistent_term:put 存比分会带来什么性能隐患？", "Change <<\"info\">> to <<\"warning\">> and observe the filtered stdout. Why would calling persistent_term:put on every curling point hurt performance?"),
            explanation: tr("改为 warning 后 INFO 日志在格式化前即被零锁跳过。persistent_term 专为极少修改、百万并发零锁读取的全局开关优化，高频写入会触发昂贵的全局发布同步；高频状态应留在进程或 ETS 表中。", "Raising the threshold to warning skips formatting at zero lock cost. persistent_term optimizes rare writes and massive lock-free reads; frequent writes belong in process state or ETS tables."),
            reading: "observer",
            link: tr("查阅分级结构化日志与运行时可观测性", "Explore structured logging and runtime observability")
        },
        "ch20_band_supervisors.cer": {
            title: tr("Worker 崩溃重启后，拿着崩溃前的旧引用还能发消息吗？", "Does an old worker reference reach the newly restarted replacement?"),
            challenge: tr("对比 CalmBandSup 返回的 [2, 0] 与 AngryBandSup 返回的 [0, 0]。如果重启后不调 child(state.members[1], Musician) 而继续用旧 drummer 变量调 Count() 会发生什么？", "Compare [2, 0] from CalmBandSup with [0, 0] from AngryBandSup. What happens if you call Count() on the pre-crash drummer variable instead of resolving child(state.members[1], Musician)?"),
            explanation: tr("对旧 drummer 引用的调用会直接报错失败。每个新启动的替补实例都分配全新的唯一身份标识且状态重置为默认值 0；必须通过监督槽位 ChildRef 动态解析当前在岗实例，并把不可丢的核心账本保存在上层。", "Calling the old reference fails because it still points to the dead instance. Supervision creates a fresh identity at default state 0; resolve the active worker from its ChildRef slot and keep critical ledgers above the worker."),
            reading: "observer-incident",
            link: tr("实战：排查监督树 Worker 故障与重启熔断", "Investigate worker crashes and restart intensity")
        },
        "ch21_onion_and_ppool.cer": {
            title: tr("如果池里的工人中途崩溃没发 WorkerFinished，怎样防止配额泄漏？", "How do you prevent quota leaks if a pooled worker crashes mid-job?"),
            challenge: tr("先把 start_link(1) 改为 start_link(2) 观察 job_b 不再报 noalloc；再思考：若后台工人在完成前异常崩溃，生产级进程池靠什么原语确保 in_flight 配额 100% 归还？", "Change start_link(1) to start_link(2) so job_b is accepted immediately. Then reason: if a worker crashes before sending WorkerFinished, how does a production pool guarantee quota recovery?"),
            explanation: tr("扩容到 2 后 job_a 与 job_b 并行受理，job_c 排队接棒。生产级进程池由协调进程对工人挂 spawn_monitor，在 handle_info 收到 {'DOWN', mref, pid, reason} 时统一归还配额并唤醒队列，无论正常退出还是崩溃都滴水不漏。", "With limit 2, job_a and job_b run concurrently while job_c queues. Production pools track workers via spawn_monitor and reclaim slots on {'DOWN', mref, pid, reason} so crashes never leak capacity."),
            reading: "supervised-pool",
            link: tr("阅读受监督有界资源池与租约排空设计", "Read about bounded supervised pools and draining")
        },
        "ch22_otp_app_and_snapshots.cer": {
            title: tr("JSON 里的数字 1 与字符串 \"1\"，以及颠倒停机顺序会怎样？", "Can \"1\" stand in for version 1, and can you stop a dependency first?"),
            challenge: tr("先将快照中的 \"version\":1 改为 \"version\":\"1\" 观察版本门禁；恢复后，交换末尾两行 stop_application 的先后顺序（先停 storage_core），看控制器如何保护依赖图。", "Change \"version\":1 to \"version\":\"1\" and check the error. Restore it, then swap the two stop_application calls at the bottom to stop storage_core while scheduler_app is still running."),
            explanation: tr("字符串 \"1\" 令 json:as_u64 返回 None，在碰触业务进程前即被拒绝为 unsupported snapshot version。先停底层 storage_core 会被 application 控制器直接返回依赖冲突 Err，强制自顶向下逆序安全关停。", "A string version fails json:as_u64 and returns Err(\"unsupported snapshot version\"). Stopping storage_core while scheduler_app depends on it is blocked by the application controller."),
            reading: "stdlib-conventions",
            link: tr("查阅快照持久性与标准库资源约定", "Review durability and standard library conventions")
        },
        "ch23_packaging_and_hot_upgrade.cer": {
            title: tr("如果在线迁移函数收到了未知源版本号，应该放行还是立刻中止？", "What must code_change do when given an unexpected source schema version?"),
            challenge: tr("把 StateV1 { schema: 1, ... } 中的 schema 改成 2，同时把 main() 里的默认命令 \"resume\" 改成 \"pause\" 分两次运行，对比两处防御分支。", "Change schema: 1 in StateV1 to 2 and run, then restore it and change the default command in main() to \"pause\". Compare both defensive errors."),
            explanation: tr("schema 为 2 时立即命中 old_vsn != 1 守卫返回 Err(\"unsupported source schema\")，防止在已升级过的内存上重复叠加转换；未知命令 \"pause\" 则返回 Err(\"expected seed or resume\")。", "An unexpected source schema returns Err(\"unsupported source schema\") before touching job records, while an unknown CLI subcommand returns Err(\"expected seed or resume\")."),
            reading: "hot-update",
            link: tr("深入阅读签名发布包、版本计数器与热迁移协议", "Read about signed releases, counters, and live state migration")
        },
        "ch24_sockets_and_active_once.cer": {
            title: tr("如果处理完一包后忘了重装填 active_once 令牌，后续报文去哪了？", "Where do subsequent packets wait if you don't re-arm active_once?"),
            challenge: tr("注释掉 process_active_once_stream 循环末尾的 tokens += 1，观察返回列表剩下几项；这对应真实 TCP 套接字中怎样的内核背压行为？", "Comment out tokens += 1 at the end of process_active_once_stream and inspect the returned list. What happens to the remaining bytes on a real TCP socket?"),
            explanation: tr("只返回 [\"enqueue_task\"]。不重调 tcp:active_once 时套接字自动保持在 passive 状态，后续字节安全滞留在操作系统内核 TCP 接收缓冲区中，填满后通过 TCP 滑动窗口零窗口自然通知对端降速，保护进程邮箱绝不 OOM。", "Only [\"enqueue_task\"] is processed. On a real socket, omitting tcp:active_once leaves the socket passive so unread frames stay in the OS TCP receive buffer, applying natural TCP window backpressure instead of flooding the mailbox."),
            reading: "network-guide",
            link: tr("阅读网络分帧、向量写与流控背压指南", "Read the network framing, vectored I/O, and backpressure guide")
        },
        "ch25_testing_and_race_hunting.cer": {
            title: tr("为什么只测 1249 和 1250 抓不住把 >= 写成 == 的致命漏洞？", "Why do two tests at 1249 and 1250 miss replacing >= with =="),
            challenge: tr("把 is_due 中的 >= 改成 == 并运行：哪一条断言一击抓住了这个 bug？如果删掉 1251 那行断言，错写成 == 的代码还能被抓出来吗？", "Replace >= with == in is_due and run. Which assertion catches the bug? Would a suite testing only 1249 and 1250 notice anything wrong?"),
            explanation: tr("1249（未到期 false）与 1250（恰好相等 true）在 == 下全能蒙混过关，正是第三点 1251（\"1ms after deadline\"）精准揪出了逾期任务永远不执行的漏洞！界限前、界限上、界限后三点缺一不可。", "Both 1249 (false) and 1250 (true) pass under ==! Only the third point at 1251 (\"1ms after deadline\") exposes that overdue tasks would never run."),
            reading: "project-test-drive",
            link: tr("实战：构建确定性边界测试与并发压测套件", "Build deterministic boundary and concurrency test suites")
        },
        "ch26_ets_shared_tables.cer": {
            title: tr("在有序表里存十进制文本时间戳，为什么 1250 会排在 950 前面？", "Why does \"due:1250\" sort before \"due:950\" in a byte-ordered table?"),
            challenge: tr("往 ordered_set_table 里多插一行 put(idx_tbl, <<\"due:950\">>, <<\"job_0\">>)?，然后查 range <<\"due:0000\">> 到 <<\"due:1600\">>。观察 job_0 出现在谁后面，怎样编码键才能让字节序严格等于时间序？", "Insert <<\"due:950\">> => <<\"job_0\">> and query range <<\"due:0000\">> to <<\"due:1600\">>. Why does job_0 sort after four-digit keys, and how should timestamp keys be encoded?"),
            explanation: tr("字节字典序逐字节比较 ASCII 码：'1' (49) < '9' (57)，导致 4 位数 \"due:1250\" 排在 3 位数 \"due:950\" 之前！生产中应使用定长前导零（\"due:0950\"）或直接用大端 64 位整数二进制键 <<\"due:\", ts:64/big>>。", "Lexicographical byte order compares '1' (49) before '9' (57), placing \"due:1250\" ahead of \"due:950\". Use zero-padded fixed widths or big-endian binary integers <<\"due:\", ts:64/big>> so byte order matches numeric order."),
            reading: "data-services",
            link: tr("深入阅读分片共享内存表、乐观锁 CAS 与继承人机制", "Explore sharded tables, versioned CAS, and table heirs")
        },
        "ch27_distributed_cap_and_erpc.cer": {
            title: tr("网络断成两半时，只剩自己的孤岛节点为什么必须主动拒写？", "Why must an isolated minority node refuse writes during a partition?"),
            challenge: tr("把 camp_reachability 改成 [true, false, false]（两座友邻营地同时失联）。观察返回三元组的最后一个布尔值，解释为什么此时继续写入会酿成脑裂灾难。", "Change camp_reachability to [true, false, false]. Inspect the final boolean in the returned tuple and explain why accepting writes with 1 of 3 votes causes split-brain corruption."),
            explanation: tr("实得票数 acks 降为 1，低于法定多数派门槛 2，返回 false。孤岛节点无法区分“对面两台都挂了”还是“对面两台凑够 2 票正作为合法主集群运行”，主动拒写才能保证全网最多只有一个合法多数派分区。", "With acks = 1 (< quorum 2), the check returns false. The isolated node cannot tell whether the other two crashed or formed a healthy 2-node majority on the other side of the partition, so refusing writes prevents split-brain divergence."),
            reading: "sd-distributed-wire-and-flow-control",
            link: tr("阅读分布式节点纪元、原子白名单与流控协议", "Read about node incarnations, atom whitelists, and distributed wire safety")
        },
        "ch28_failover_and_takeover.cer": {
            title: tr("如果故障切换在 1500 毫秒才完成，主节点回切还会重跑旧任务吗？", "If failover happens at 1500 ms, does takeover re-run completed jobs?"),
            challenge: tr("把 Failover 调用的时间参数从 1250 推迟到 1500，保持随后的 Takeover 仍在 1500。预测最终返回的 run_failover 与 run_takeover 两个数组。", "Delay the Failover timestamp from 1250 to 1500 while keeping Takeover at 1500. Predict both run_failover and run_takeover in the final tuple."),
            explanation: tr("run_failover 变为 [2, 3]，run_takeover 变为 []！备节点 node_b 在 1500ms 接管时一口气补发了已到期的 2 和 3 并标为 completed；随后 node_a 发起 Takeover 推进纪元至 3，账本幂等跳过全部已完成项，零重复执行。", "run_failover becomes [2, 3] and run_takeover becomes []! Standby node_b dispatches both overdue tasks at 1500 ms and marks them completed; when node_a takes back leadership at epoch 3, completed entries are idempotently skipped."),
            reading: "why-cel",
            link: tr("回顾全书：为什么用 Cel 构建高可靠有状态后端", "Reflect on why Cel was built for reliable stateful systems")
        }
    };
    window.CelGuideWorkshop = (lang, file, article) => {
        const item = workshops[file];
        if (!item)
            return;
        const section = document.createElement("section");
        section.className = "guide-workshop";
        const heading = document.createElement("h2");
        heading.textContent = item.title[lang];
        const challenge = document.createElement("p");
        challenge.className = "guide-prose";
        challenge.textContent = item.challenge[lang];
        const solution = document.createElement("details");
        solution.className = "guide-expected";
        const summary = document.createElement("summary");
        summary.textContent = lang === "zh" ? "核对推导" : "Check your reasoning";
        const explanation = document.createElement("p");
        explanation.className = "guide-prose";
        explanation.textContent = item.explanation[lang];
        solution.append(summary, explanation);
        const reading = document.createElement("a");
        reading.className = "text-link";
        reading.href = "#/" + lang + "/docs/read/" + item.reading;
        reading.textContent = item.link[lang] + " →";
        section.append(heading, challenge, solution, reading);
        article.append(section);
    };
})();
