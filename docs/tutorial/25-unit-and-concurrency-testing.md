# 第 25 章 · 从确定性单测到并发竞态猎杀：`test` 框架与系统测试套件

> **本章源码**：`docs/tutorial/examples/ch25_testing_and_race_hunting.cer`  
> **对标《Erlang 趣学指南》**：第 24 章（EUnit 单元测试与夹具）+ 第 28 章（Common Test 系统集成测试与 `meeting` 竞态猎杀）  
> **吸收现役课程**：全面升级原第 10 课 `boundary_test.cer`

## 1. 故事引入：两条绿灯测试都没拦住线上 Bug，还有个神秘的“阿猫阿狗抢会议室”幽灵！

每个团队都经历过下面这两种抓狂时刻：

第一种：**假安全感单元测试**。某位同事不小心把到期判断 `now_ms >= due_ms` 改成了 `now_ms == due_ms`。他跑了一遍测试套件：测试一查 `1249`（未到期，`false`）通过！测试二查 `1250`（恰好到期，`true`）也通过！全绿上线！结果到了生产环境，所有在第 `1251` 毫秒才轮到检查的逾期任务全部卡死永远不跑了！

第二种：**单线程怎么测都对、一上并发就精神分裂的竞态漏洞**。《Erlang 趣学指南》第 28.5 节设计了一个传世经典案例——**会议室三件套抢订（`meeting`）**：开一场会需要同时订下房间（`room`）、投影仪（`projector`）和椅子（`chairs`）。如果登记处提供的是三条独立异步消息 `book_room(who)`、`book_projector(who)`、`book_chairs(who)`，当女老板 Carla、员工 Mark 和一只路过的小狗 Dog 在同一毫秒并发发起预订时，最后查账本竟然发现：**房间归 Carla、投影仪归 Mark、椅子归那只狗——三个人谁也没法开成会！**

这一章我们将原书的 EUnit（第 24 章）与 Common Test（第 28 章）融会贯通，利用 `stdlib/std/test.cer` 建立从**三点边界单测、属性缩减测试（Property Shrinking）、`defer` 测试夹具**到**多进程并发竞态猎杀**的完整验证金字塔！

## 2. 核心机制循序推导

### 2.1 第一层：把时钟当参数注入，用“三点边界 + 属性缩减”锁死纯规则

为什么第 22 章我们要把 `jobs:advance(task, now_ms)` 设计成不自己调 `timer:unix_ms()`、而是把 `now_ms` 作为普通整数参数传进来的纯函数？**因为一旦把真实时间抽离成参数，原本需要干等几分钟且极易受机器负载抖动影响的定时测试，瞬间变成 0.01 毫秒跑完的纯算术断言！**

针对任何有序阈值边界 `due_ms = 1250`，永远遵循**三点边界法则**：
- **界限前 1 单位（`1249`）**：`test:assert_false(is_due(1249, 1250), "1ms before deadline")?`；
- **界限本身（`1250`）**：`test:assert_true(is_due(1250, 1250), "exact deadline")?`（拦截把 `>=` 写成 `>` 的离一错误！）；
- **界限后 1 单位（`1251`）**：`test:assert_true(is_due(1251, 1250), "1ms after deadline")?`（拦截把 `>=` 写成 `==` 的错误！）。

更进一步，`test.cer` 还直接内置了**带自动最小反例缩减的属性测试器 `test:for_all_i64_shrink(seed, trials, min, max, prop_fn, msg)`**：在给定区间内随机撒点验证代数不变量（例如对任意非负延迟 $d$，`is_due(1000 + d, 1000 + d)` 恒为真），一旦某组大随机数撞出失败，它会自动二分收缩找出能触发 bug 的**最小整数反例**喂给你！

### 2.2 第二层：有状态进程夹具（Fixtures）的两条铁律

测试有状态进程（如 `Scheduler` 或 `room_registry`）时，对应原书 EUnit 的 `setup` / `cleanup` 夹具，在 Cel 中写法更加直观且抗失败：
1. **创建即挂载 `defer` 清理**：`reg = spawn(...)` 的下一行立刻写 `defer { reg ! 'stop' }`（或 `stop(sup, SchedulerSup)`）。就算测试中间某条 `test:assert_eq(...)?` 失败提前返回，进程和临时表也会 100% 被干净销毁，绝不污染下一条测试；
2. **禁止在并行测试中硬编码同一个全局 `register` 原子名**：直接把新派生的局部 `Pid` 传给被测调用方，让上百个测试用例可以安全并发飞奔！

### 2.3 第三层：并发竞态猎杀（复刻 `meeting` 三方抢订与原子化修复）

回到开篇的会议室惨案。为什么“连发三条独立消息分别订房间、投影仪、椅子”一定存在竞态漏洞？因为并发调度器完全合法地按 `[Carla 订房间] -> [Mark 订投影仪] -> [Dog 订椅子]` 交错塞进登记处信箱！

怎么用测试主动揪出这种幽灵，又怎么从架构上根治它？
- **猎杀手法**：在测试中同时 `spawn` 三个竞争进程（`"carla"`、`"mark"`、`"dog"`）在无锁起跑线上同时朝登记处猛扑，等三方全部发完（收齐 3 条 `'contender_done'` 汇合信号）后拉取快照，断言不变量 `consistent_owners(snap)`：**无论最终谁赢了，房间、投影仪和椅子的拥有者必须是同一个人**！
- **根治之道**：**把需要保持原子一致性的状态变更收敛进单个进程的单条原子消息 `'book_all_atomic'` 中处理**！在单个 C1M 进程的一次 `receive` 分支执行期间，没有任何其他进程能插手打断状态更新——无需任何外部互斥锁，天然具备串行化事务原子性！

## 3. 保持冷静（Keep It Cool）：在并发测试里靠 `timer:sleep(50)` 碰运气是慢性自杀

很多人在写多进程测试时，派生完后台工人后不知道怎么等工人干完活，就随手拍脑袋写一句 `timer:sleep(50)` 再去查结果。

**保持冷静**：`sleep` 猜时间在本地空闲笔记本上跑十次全绿，一放到高负载 CI 构建机上就会因为线程繁忙变成间歇性随机红灯（Flaky Test）；反过来为了保险把每个测试都设成 `sleep(1000)`，两百个测试跑下来就要傻等三分钟！**正确做法永远是用显式同步栅栏消息（如示例中的 `me ! 'contender_done'` + 收齐 N 次确认）或 `monitor` `'DOWN'` 事件做精确汇合**——既零等待浪费，又 100% 确定性收敛。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **一套 `cel test` 取代 EUnit 宏黑魔法与重量级 Common Test 配置目录**：无需记忆 `?_assertEqual` 下划线宏生成器或搭建繁琐的 `*_SUITE.erl` 回调套件；任何 `tests/*.cer` 中以 `test_` 开头（或 `_test` 结尾）的函数均由 `cel test [DIR] [--filter PAT] --json` 自动发现并生成结构化计时报告，同时在 `test.cer` 中原生附带属性测试缩减器 `for_all_i64_shrink` 与快照比对 `assert_snapshot`。

## 5. 完整可运行示例与 CLI 实验

`ch25_testing_and_race_hunting.cer` 在一个程序里完整跑通了三层验证金字塔：① `1249 / 1250 / 1251` 三点到期边界断言；② 30 轮带缩减器的随机自反属性验证；③ 派生 `"carla"`、`"mark"`、`"dog"` 三个并发进程同时抢订会议室三件套，并通过同步栅栏汇合校验无论谁抢赢都绝不出现资产分裂：

```cer
is_due(now_ms: u64, due_ms: u64): bool ->
    now_ms >= due_ms.

struct Booking {
    room_owner: String,
    projector_owner: String,
    chairs_owner: String
}

as_ref(r: Ref): Ref -> r.

room_registry_loop(state: Booking): void ->
    receive
        {'book_all_atomic', who} ->
            next = if string:eq(clone(state.room_owner), "") ->
                Booking {
                    room_owner: clone(who),
                    projector_owner: clone(who),
                    chairs_owner: who
                }
            ; _ ->
                state
            end,
            room_registry_loop(next);
        {from, req_ref, 'snapshot'} ->
            from ! {as_ref(req_ref), clone(state)},
            room_registry_loop(state);
        'stop' ->
            true
    end.

consistent_owners(b: Booking): bool ->
    (not string:eq(clone(b.room_owner), ""))
        andalso string:eq(clone(b.room_owner), clone(b.projector_owner))
        andalso string:eq(b.projector_owner, b.chairs_owner).

main(): Result<bool, String> ->
    _ = test:assert_false(is_due(1249, 1250), "1ms before deadline")?,
    _ = test:assert_true(is_due(1250, 1250), "exact deadline")?,
    _ = test:assert_true(is_due(1251, 1250), "1ms after deadline")?,
    _ = test:for_all_i64_shrink(
        42, 30, 0, 5000,
        fn(delay: i64): bool ->
            d: u64 = if delay < 0 -> 0; _ -> (delay as? u64) ?? 0 end,
            is_due(1000 + d, 1000 + d)
        end,
        "reflexive deadline property"
    )?,
    reg = spawn(fn() ->
        room_registry_loop(Booking { room_owner: "", projector_owner: "", chairs_owner: "" })
    end),
    defer { reg ! 'stop' },
    me = self(),
    for who in ["carla", "mark", "dog"] {
        _ = spawn(fn[reg: Pid, me: Pid, who: String]() ->
            reg ! {'book_all_atomic', who},
            me ! 'contender_done'
        end)
    },
    for _ in 0..3 {
        _ = receive 'contender_done' -> true after 1000 -> false end
    },
    qref = process:make_ref(),
    reg ! {me, qref, 'snapshot'},
    is_consistent = receive
        {^qref, b} -> consistent_owners(b)
    after 1000 ->
        false
    end,
    io:println(if is_consistent -> "consistent-winner"; _ -> "race-corrupted" end),
    test:assert_true(is_consistent, "atomic booking prevents split ownership").
```

同时体验单文件沙箱运行与本地多模块工程的精确过滤测试命令：

```bash
cel run docs/tutorial/examples/ch25_testing_and_race_hunting.cer --no-io --json
cel test docs/tutorial/examples/projects/scheduler-otp-project --json
cel test docs/tutorial/examples/projects/scheduler-otp-project --filter due_three_point --json
```

实测输出：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<bool,String>",
    "value": { "variant": "Ok", "value": true }
  },
  "stdout": "consistent-winner\n"
}
```

## 6. 动手推演挑战：制造两个经典缺陷看哪条断言精准狙击！

1. 把 `is_due` 中的 `now_ms >= due_ms` 先改成 `now_ms > due_ms`，再改成 `now_ms == due_ms`——每次分别是三点边界断言中的哪一条最先跳出来报错？
2. 如果你故意把 `'book_all_atomic'` 拆坏成三条独立消息 `'book_room'`、`'book_projector'`、`'book_chairs'`，并在每个竞争进程发每条消息之间插一句 `timer:sleep(1)` 放大调度交错窗口，`consistent_owners(snap)` 会抓到什么现象？

<details>
<summary>核对推导</summary>

1. 改成 `>` 时，第一条 `1249` 仍为 `false` 蒙混过关，**第二条 `1250`（`"exact deadline"`）立即失败**，而且随后的 `for_all_i64_shrink` 也会反驳自反性；改成 `==` 时，前两条 `1249` 和 `1250` 全部蒙混通过，**第三条 `1251`（`"1ms after deadline"`）一击命中漏掉逾期任务的致命 bug**！
2. 拆成三条独立消息后，三个竞争进程的消息在登记处信箱发生交错，导致 `room_owner`、`projector_owner`、`chairs_owner` 分别被不同竞争者抢走，`consistent_owners` 立即变为 `false`，打印 `"race-corrupted"` 并返回断言失败 `Err`——复现了原书第 28.5 节经典的并发竞态抓捕现场！

</details>
