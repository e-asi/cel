"use strict";
/* One course builds a task scheduler. Both locales share runnable Cel sources. */
(() => {
    const tr = (zh, en) => ({ zh, en });
    const lessons = [
        {
            file: "clock.cer",
            previousDefault: "1mv7tbq",
            title: tr("用 Shell 算出到期时间", "Calculate a deadline in the shell"),
            intro: tr("任务在第 1000 毫秒提交，延迟 250 毫秒。怎样判断它已经到期？", "A task arrives at millisecond 1000 with a delay of 250 milliseconds. When should the scheduler run it?"),
            body: tr("把当前时刻和延迟相加，得到截止时刻 1250。比较 now_ms >= due_ms 的结果是布尔值，等号让截止时刻本身也算到期。在线程序用三次输出重现同一次 Shell 会话里的查询。", "Add the delay to the submission time to get a deadline of 1250. The comparison now_ms >= due_ms returns a boolean. Equality matters because the task is ready at the deadline itself. The online program prints the three observations from one shell session."),
            exercise: tr("先运行程序，然后把最后一次查询的 1250 改成 1249，再改成 1251。预测每次最后一行的值。", "Run the program once. Change 1250 in the final comparison to 1249, then to 1251. Predict the last line each time."),
            expected: tr("原程序依次打印 1250、false、true。改成 1249 后最后一行为 false，改成 1251 后为 true。", "The original prints 1250, false and true on separate lines. The last line becomes false at 1249 and true at 1251."),
            local: tr("运行 cel shell，再逐行输入以下会话。每次用点结束提交，变量会保留到退出。", "Start cel shell, then enter the following session one line at a time. A period completes each entry. Bindings survive until you quit."),
            commands: "now_ms = 1000.\ndelay_ms = 250.\ndue_ms = now_ms + delay_ms.\ndue_ms.\nnow_ms >= due_ms.\nnow_ms = 1250.\nnow_ms >= due_ms.\nquit().",
            source: `show_comparison(value: bool): void ->
    io:println(if value -> "true"; _ -> "false" end).

main(): void ->
    now_ms: u64 = 1000,
    delay_ms: u64 = 250,
    due_ms = now_ms + delay_ms,
    io:println_u64(due_ms),
    show_comparison(now_ms >= due_ms),
    show_comparison(1250 >= due_ms).`
        },
        {
            file: "deadline.cer",
            source: `deadline_after(now_ms: u64, delay_ms: u64): u64 ->
    now_ms + delay_ms.

is_due(now_ms: u64, due_ms: u64): bool ->
    now_ms >= due_ms.

main(): bool ->
    due_ms = deadline_after(1000, 250),
    io:println_u64(due_ms),
    is_due(1250, due_ms).`,
            title: tr("写第一个 .cer 程序", "Write your first .cer program"),
            intro: tr("把上节的到期规则写进函数。一次运行，同时看到程序打印了什么，以及 main() 返回了什么。", "Turn the deadline rule into two functions. One run shows both what your program prints and what main() returns."),
            body: tr("deadline_after 接收两个 u64，返回一个非负毫秒数。is_due 返回 bool。箭头后最后一个表达式就是函数的值。main() 先计算截止时刻，用 io:println_u64 打印，再返回这项任务在 1250 毫秒是否到期。", "deadline_after takes two u64 values and returns an unsigned millisecond count. is_due returns a bool. The last expression after the arrow supplies the function result. main() computes the deadline, prints it with io:println_u64, then checks whether the task is due at 1250."),
            exercise: tr("把 main() 中传入的延迟从 250 改成 300，查询时刻保持 1250，再运行一次。", "Change the delay in main() from 250 to 300. Keep the query time at 1250 and run again."),
            expected: tr("原程序打印 1250，返回 true。修改后打印 1300，返回 false。", "The original prints 1250 and returns true. After the edit it prints 1300 and returns false."),
            local: tr("下载练习源码后，先检查类型，再运行。JSON 报告中的 stdout 是程序打印的文本，result 是带类型的返回值。", "Download the exercise. Check its types, then run it. In the JSON report, stdout contains printed text and result contains the typed return value."),
            commands: "cel check deadline.cer --json\ncel run deadline.cer --json"
        },
        {
            file: "task_list.cer",
            source: `struct Task {
    id: u64,
    due_ms: u64
}

deadline_after(now_ms: u64, delay_ms: u64): u64 ->
    now_ms + delay_ms.

is_due(now_ms: u64, due_ms: u64): bool ->
    now_ms >= due_ms.

ready_ids(tasks: Vec<Task>, now_ms: u64): Vec<u64> ->
    ids: Vec<u64> = vec:new(),
    for task in tasks {
        if is_due(now_ms, task.due_ms) ->
            vec:push(ids, task.id)
        end
    },
    ids.

main(): Vec<u64> ->
    tasks: Vec<Task> = vec:new(),
    vec:push(tasks, Task { id: 1, due_ms: deadline_after(1000, 250) }),
    vec:push(tasks, Task { id: 2, due_ms: deadline_after(1000, 500) }),
    vec:push(tasks, Task { id: 3, due_ms: deadline_after(1100, 150) }),
    ready_ids(tasks, 1250).`,
            title: tr("找出任务列表中已到期的项", "Find due tasks in a list"),
            intro: tr("任务 1 和 3 同时在第 1250 毫秒到期。用一个结构体、一组任务和一次循环找出它们。", "Tasks 1 and 3 share a deadline at millisecond 1250. Find them using a record, a collection and one loop."),
            body: tr("Task 把 id 和 due_ms 放在一起。Vec<Task> 保存登记顺序。ready_ids 用 for 逐项比较当前时刻与截止时刻，把已经到期的编号追加到 Vec<u64>。任务 2 的截止时刻是 1500。", "Task keeps an id with its due_ms. A Vec<Task> preserves submission order. ready_ids iterates through it, compares each deadline against the query time and appends due IDs to a Vec<u64>. Task 2 is due at 1500."),
            exercise: tr("只改 main() 最后一行传给 ready_ids 的查询时刻。先用 1249，再用 1500。", "Change just the query time in the final call to ready_ids. Try 1249, then 1500."),
            expected: tr("在 1250 得到 [1, 3]。提前一毫秒得到 []，到 1500 得到 [1, 2, 3]。", "At 1250 you get [1, 3]. A millisecond earlier you get []. At 1500 you get [1, 2, 3]."),
            local: tr("下载源码并运行，查看 result.value 中编号的顺序。", "Download and run the source. Inspect the order of IDs in result.value."),
            commands: "cel run task_list.cer --json"
        },
        {
            file: "task_scheduler.cer",
            source: `struct Task {
    id: u64,
    due_ms: u64
}

deadline_after(now_ms: u64, delay_ms: u64): u64 ->
    now_ms + delay_ms.

is_due(now_ms: u64, due_ms: u64): bool ->
    now_ms >= due_ms.

ready_ids(tasks: Vec<Task>, now_ms: u64): Vec<u64> ->
    ids: Vec<u64> = vec:new(),
    for task in tasks {
        if is_due(now_ms, task.due_ms) ->
            vec:push(ids, task.id)
        end
    },
    ids.

actor Scheduler {
    state { tasks: Vec<Task> = vec:new() }

    Schedule(id: u64, now_ms: u64, delay_ms: u64): u64 ->
        due_ms = deadline_after(now_ms, delay_ms),
        vec:push(state.tasks, Task { id: id, due_ms: due_ms }),
        due_ms.

    Ready(now_ms: u64): Vec<u64> ->
        ready_ids(clone(state.tasks), now_ms).
}

main(): Vec<u64> ->
    scheduler = spawn(Scheduler),
    call(scheduler, Scheduler::Schedule(1, 1000, 250)),
    call(scheduler, Scheduler::Schedule(2, 1000, 500)),
    call(scheduler, Scheduler::Schedule(3, 1100, 150)),
    ids = call(scheduler, Scheduler::Ready(1250)),
    stop(scheduler, Scheduler),
    ids.`,
            title: tr("让第一个 Actor 管理任务", "Give an actor the task list"),
            intro: tr("登记和查询可以发生在不同时间。把任务列表交给一个 Scheduler 实例，在消息之间保留状态。", "Submissions and queries can arrive at different times. Give one Scheduler instance ownership of the list so it survives between messages."),
            body: tr("spawn 创建实例，Schedule 消息追加任务，Ready 消息读取状态。call 等待处理器回复，因此查询发生在登记之后。Ready 对任务列表使用 clone，让 Actor 继续持有原来的列表。stop 结束这次实例。", "spawn creates an instance. Schedule appends a task and Ready reads the state. Each call waits for a reply, so the query follows the submissions. Ready clones the list to leave the actor's own state intact. stop ends this instance."),
            exercise: tr("在查询前登记任务 4，提交时间 1250，延迟为 0。再运行 Ready(1250)。", "Register task 4 immediately before the query. Give it a submission time of 1250 and a delay of 0, then run Ready(1250)."),
            expected: tr("原查询返回 [1, 3]。新增登记后，同一个 Actor 返回 [1, 3, 4]。", "The original query returns [1, 3]. After the extra submission, the same actor returns [1, 3, 4]."),
            local: tr("在线程序一次执行完预先写好的消息。本地下载源码后启动常驻会话，在提示符中依次输入后六行，比较登记前后的两次 Ready 查询。", "The online program sends its messages in a single run. Download the source and start a resident session locally. Enter the six lines after the command and compare the two Ready replies."),
            commands: "cel serve task_scheduler.cer --actor Scheduler\nReady(1250)\nSchedule(1, 1000, 250)\nSchedule(2, 1000, 500)\nSchedule(3, 1100, 150)\nReady(1250)\n:stop"
        },
        {
            file: "alarm.cer",
            previousDefault: "10s9rp4",
            source: `actor Alarm {
    state { fired: Vec<u64> = vec:new() }

    Fire(id: u64) ->
        vec:push(state.fired, id).

    Schedule(id: u64, delay_ms: u64): u64 ->
        me = self(Alarm),
        send_after(delay_ms, me, Alarm::Fire(id)).

    Cancel(timer_id: u64): bool ->
        cancel_timer(timer_id).

    Fired(): Vec<u64> ->
        clone(state.fired).
}

wait_for_fire(alarm: ActorRef<Alarm>): Result<Vec<u64>, String> ->
    deadline = timer:deadline_ms(3000),
    while not timer:is_expired(deadline) {
        fired = call(alarm, Alarm::Fired()),
        if len(fired) > 0 -> return Ok(fired) end,
        timer:sleep(10)
    },
    Err("alarm did not fire before the deadline").

main(): Result<Vec<u64>, String> ->
    alarm = spawn(Alarm),
    call(alarm, Alarm::Schedule(1, 25)),
    timer_id = call(alarm, Alarm::Schedule(2, 60000)),
    cancelled = call(alarm, Alarm::Cancel(timer_id)),
    cancelled_again = call(alarm, Alarm::Cancel(timer_id)),
    assert(cancelled andalso not cancelled_again),
    fired = wait_for_fire(alarm),
    stop(alarm, Alarm),
    fired.`,
            title: tr("让任务自己到点", "Deliver a task on a timer"),
            intro: tr("给同一个 Alarm 安排两次投递，在第二项触发前取消它。", "Schedule two deliveries to one Alarm and cancel the second before it fires."),
            body: tr("send_after 返回定时器编号。要取消投递就传这个编号，任务本身的编号由 Fire 消息携带。第一次取消成功，重复取消返回 false。主程序用单调时钟设置 3 秒上限，在轮询间调用 timer:sleep 给运行时处理消息的机会。", "send_after returns the timer ID used for cancellation. The Fire message carries the separate task ID. The first cancellation succeeds and a repeated cancellation returns false. A monotonic deadline bounds the wait to three seconds. Between polls, timer:sleep gives the runtime time to deliver the message."),
            exercise: tr("把 Alarm::Schedule(1, 25) 的任务编号从 1 改成 7。保留另一次安排和取消，观察 Fired() 的结果。", "Change the task ID in Alarm::Schedule(1, 25) from 1 to 7. Keep the second timer and its cancellation, then inspect Fired()."),
            expected: tr("原程序返回 Ok([1])。改过后只有任务 7 触发，得到 Ok([7])。", "The original returns Ok([1]). With the change, only task 7 fires and the result is Ok([7])."),
            local: tr("下载源码后可以多次运行，观察任务 2 始终被及时取消。", "Download the source and repeat the run to see task 2 cancelled before delivery."),
            commands: "cel run alarm.cer --json"
        },
        {
            file: "task_outcome.cer",
            previousDefault: "xhdq01",
            source: `enum Outcome { Complete, Retry(i64), Failed(String) }

perform(id: u64, attempt: u64): Result<u64, String> ->
    if
        id == 2 andalso attempt == 1 -> Err("temporary failure");
        id == 3 -> Err("task failed");
        _ -> Ok(id)
    end.

decide(id: u64, attempt: u64): Outcome ->
    result = perform(id, attempt),
    case result of
        Ok(_) -> Outcome::Complete;
        Err(reason) -> if attempt < 2 -> Outcome::Retry(50); _ -> Outcome::Failed(reason) end
    end.

describe(outcome: Outcome): String ->
    case outcome of
        Outcome::Complete -> "done";
        Outcome::Retry(_) -> "retry";
        Outcome::Failed(reason) -> reason
    end.

main(): Vec<String> ->
    outcomes: Vec<String> = vec:new(),
    vec:push(outcomes, describe(decide(1, 1))),
    vec:push(outcomes, describe(decide(2, 1))),
    vec:push(outcomes, describe(decide(2, 2))),
    vec:push(outcomes, describe(decide(3, 2))),
    outcomes.`,
            title: tr("处理失败和重试", "Decide when to retry"),
            intro: tr("任务 2 第一次失败、第二次成功。用 Result 表达一次执行的结果，再决定调度器下一步做什么。", "Task 2 fails on its first attempt and succeeds on its second. Represent the execution result, then decide what the scheduler should do next."),
            body: tr("perform 返回 Ok(id) 或 Err(reason)。decide 用 case 匹配它，把成功映射为 Complete；第一次失败安排 Retry(50)，第二次失败保留原因并标记 Failed。完整项目会把这 50 毫秒加到下次截止时刻。", "perform returns either Ok(id) or Err(reason). decide uses case to turn success into Complete. A first failure schedules Retry(50), and a second failure keeps the reason in Failed. The full project uses the 50 milliseconds to set the next deadline."),
            exercise: tr("把 main() 最后记录的一次决定从 decide(3, 2) 改为 decide(3, 1)。任务 3 每次都失败，看看尝试次数如何影响决定。", "Change the last decision in main() from decide(3, 2) to decide(3, 1). Task 3 always fails. Inspect how the attempt count affects the decision."),
            expected: tr("四项依次是 done、retry、done、task failed。改成第一次尝试后，最后一项变为 retry。", "The four entries are done, retry, done and task failed. Using the first attempt changes the final entry to retry."),
            local: tr("下载并运行源码，通过 result.value 查看四次决定。", "Download and run the source. Find the four decisions in result.value."),
            commands: "cel run task_outcome.cer --json"
        },
        {
            file: "supervised_worker.cer",
            previousDefault: "8h7jmv",
            source: `actor Worker {
    state { completed: u64 = 0 }

    Run(id: u64): u64 ->
        state.completed += 1,
        id.

    Count(): u64 -> state.completed.
}

actor Owner {
    ReplaceWorker(): Vec<u64> ->
        slot = supervise(Worker, "transient", 3, 1000),
        first = child(slot, Worker),
        call(first, Worker::Run(1)),
        before = call(first, Worker::Count()),
        watch = monitor(first, Worker),
        exit(first, Worker, "demo worker failure"),
        down(watch, Worker),

        next = child(slot, Worker),
        after_restart = call(next, Worker::Count()),
        call(next, Worker::Run(2)),
        after_run = call(next, Worker::Count()),
        unsupervise(slot, Worker),

        counts: Vec<u64> = vec:new(),
        vec:push(counts, before),
        vec:push(counts, after_restart),
        vec:push(counts, after_run),
        counts.
}

main(): Vec<u64> ->
    owner = spawn(Owner),
    counts = call(owner, Owner::ReplaceWorker()),
    stop(owner, Owner),
    counts.`,
            title: tr("换掉退出的 Worker", "Replace an exited worker"),
            intro: tr("Worker 执行过一次任务后异常退出。监督者会启动一个替代实例，它的计数从哪里开始？", "A worker exits abnormally after completing one task. A supervisor starts a replacement. What count does the new worker see?"),
            body: tr("supervise 为 Worker 建立 transient 监督规格，允许 1000 毫秒内重启 3 次。Owner 先 monitor 旧实例，发出 exit，再用 down 等待退出通知。随后用 child 从原规格取得新引用，新实例的状态从默认值开始。", "supervise installs a transient child specification with a budget of three restarts per 1000 milliseconds. The owner monitors the old instance, sends exit and waits for its down notification. It then uses child on the same specification to find the replacement, whose state starts at its default."),
            exercise: tr("在读取 after_run 前，加一行 call(next, Worker::Run(3)), 再观察替代实例的计数。", "Before reading after_run, insert call(next, Worker::Run(3)), and inspect the replacement worker's count."),
            expected: tr("三个计数原为 [1, 0, 1]。多执行一次后得到 [1, 0, 2]。", "The original counts are [1, 0, 1]. One extra run changes them to [1, 0, 2]."),
            local: tr("下载并运行源码。Owner 在结束时移除监督规格，main() 随后关闭 Owner。", "Download and run the example. The owner removes the child specification before main() stops the owner."),
            commands: "cel run supervised_worker.cer --json"
        },
        {
            file: "snapshot_version.cer",
            projectArchive: true,
            previousDefault: "6a844y",
            title: tr("让任务跨进程恢复", "Restore tasks from a snapshot"),
            intro: tr("快照在进程之间传递任务状态。先判断版本是否兼容，再把已验证的任务交给 Actor。", "A snapshot carries task state across processes. Check the format version before handing restored tasks to an actor."),
            body: tr("完整快照包含 version 和 tasks，任务行记录编号、截止时刻、尝试次数和状态。恢复器先验证整份快照。在线练习在内存中解析快照文本，只实现版本检查。下面的本地实验会实际写文件、结束第一个进程，再由第二个进程恢复。", "A snapshot contains version and tasks. Each task records an ID, deadline, attempt count and status. Recovery validates the whole snapshot first. The online exercise parses a snapshot in memory and implements its version check. The local experiment writes the file, exits, then restores it from a second process."),
            exercise: tr("运行版本为 1 的快照，再把 JSON 中的版本改成 2。观察业务错误如何通过 Result 返回。", "Run the version 1 snapshot, then change the version in the JSON to 2. Inspect how the program returns the error in a Result."),
            expected: tr("版本 1 得到 Ok(true)。版本 2 得到 Err(\"unsupported snapshot version\")。", "Version 1 returns Ok(true). Version 2 returns Err(\"unsupported snapshot version\")."),
            local: tr("下载并解压课程项目包，在含有 project 文件夹的目录运行以下命令。seed 创建四项任务和快照，resume 由新进程读取并推进任务。结果中的状态依次为 done、done、failed、cancelled，尝试次数为 1、2、2、0。再运行一次 resume，核对终态保持一致。", "Download and extract the course project. Run the commands in the directory containing project. The seed process writes four tasks to a snapshot. A new resume process restores them and advances time. The final states are done, done, failed and cancelled, with attempt counts 1, 2, 2 and 0. Run resume again to check that terminal states persist."),
            commands: "cel run-project project main --io-root . --json -- seed schedule.json\ncel run-project project main --io-root . --json -- resume schedule.json",
            source: String.raw `check_version(snapshot: String): Result<bool, String> ->
    document = json:parse(snapshot)?,
    version = case json:get(document, "version") of
        Some(value) -> json:as_u64(value);
        None -> None
    end,
    case version of
        Some(1) -> Ok(true);
        _ -> Err("unsupported snapshot version")
    end.

main(): Result<bool, String> ->
    check_version("{\"version\":1,\"tasks\":[]}").`
        },
        {
            file: "request.cer",
            projectArchive: true,
            previousDefault: "1qc6d6w",
            title: tr("从另一个终端操作任务", "Send requests from a second terminal"),
            intro: tr("把 status 请求编码成一行 UTF-8 JSON，让服务从字节中读出操作名。", "Encode a status request as one line of UTF-8 JSON, then read the operation name back from its bytes."),
            body: tr("客户端和服务端在每条 JSON 消息后写入换行。TCP 可能分次送来数据，服务端要读到一整行再解析。在线练习从已收齐的消息正文开始，演示 UTF-8 解码和操作分派。本地服务还执行任务登记、取消、查询、停机与快照保存。", "Client and server delimit each JSON message with a newline. TCP may deliver it in pieces, so the service reads a complete line before parsing. The online exercise starts with the complete payload and decodes and dispatches its operation. The local service also handles submission, cancellation, queries, shutdown and snapshot persistence."),
            exercise: tr("把消息中的 status 改为 stop，再试一次 oops，观察已知操作和未知操作的结果。", "Change status in the message to stop, then to oops. Inspect the results for a known and an unknown operation."),
            expected: tr("依次得到 Ok(\"read tasks\")、Ok(\"save and stop\") 与 Err(\"unknown operation\")。", "The results are Ok(\"read tasks\"), Ok(\"save and stop\") and Err(\"unknown operation\")."),
            local: tr("先完成第 8 课以生成 schedule.json。保持终端 A 的服务运行，在同一目录打开终端 B 并依次运行客户端命令。status 应显示任务 6 已取消。stop 收到回复后，在终端 A 检查快照保存结果。", "Create schedule.json in lesson 8 first. Leave the service running in terminal A. Open terminal B in the same directory and run the client commands in order. The status reply should show task 6 as cancelled. After stop replies, check terminal A for the save result."),
            commands: "# A\ncel run-project project main --allow-io --io-root . --timeout-ms 120000 --json -- serve schedule.json 4078\n\n# B\ncel run scheduler_client.cer --allow-io --json -- 4078 schedule 5 0\ncel run scheduler_client.cer --allow-io --json -- 4078 schedule 6 60000\ncel run scheduler_client.cer --allow-io --json -- 4078 cancel 6\ncel run scheduler_client.cer --allow-io --json -- 4078 status\ncel run scheduler_client.cer --allow-io --json -- 4078 stop",
            source: String.raw `dispatch(packet: Binary): Result<String, String> ->
    document = json:parse(binary:to_utf8(packet)?)?,
    op = case json:get(document, "op") of
        Some(field) -> json:as_str(field);
        None -> None
    end,
    case op of
        Some("status") -> Ok("read tasks");
        Some("stop") -> Ok("save and stop");
        _ -> Err("unknown operation")
    end.

main(): Result<String, String> ->
    dispatch(binary:from_utf8("{\"op\":\"status\"}")).`
        },
        {
            file: "boundary_test.cer",
            projectArchive: true,
            previousDefault: "wb9snl",
            title: tr("给任务规则写测试", "Test the deadline boundary"),
            intro: tr("用 1249 和 1250 这两个固定输入，复现恰好到期前后的行为。", "Reproduce the instant before a deadline and the instant it arrives with two fixed inputs, 1249 and 1250."),
            body: tr("把时间作为请求参数，测试就可以直接检查边界。在线练习用标准库 test 的断言检查两个时刻，失败时通过 ? 传回具体原因。本地项目用 test_ 前缀标记测试，分别覆盖到期、重试等待、两次失败、取消与快照版本。", "Passing time as an argument makes the boundary directly testable. The online exercise uses the test module to check both instants and propagates a failed assertion with ?. In the local project, test_ functions cover deadlines, retry delays, exhausted retries, cancellation and snapshot versions."),
            exercise: tr("把 is_due 中的 >= 改成 >，运行，读出哪个断言首先失败。再恢复原条件。", "Change >= to > inside is_due. Run it and read which assertion fails first. Restore the original comparison."),
            expected: tr("原程序返回 Ok(true)。改动后返回 Err(\"ready at deadline\")。", "The original returns Ok(true). With the change it returns Err(\"ready at deadline\")."),
            local: tr("在解压后的课程目录运行整套测试和一个筛选测试。前者应 5 项通过，后者应 1 项通过、4 项被筛除。在 project/src/jobs.cer 中临时把 now_ms < task.due_ms 改成 <=，筛选测试应失败；恢复 < 后重跑。", "From the extracted course directory, run the full suite, then one filtered test. Expect five passes in the suite and one pass with four filtered out in the second run. In project/src/jobs.cer temporarily change now_ms < task.due_ms to <= to make the filtered test fail. Restore < and rerun."),
            commands: "cel test project --json\ncel test project --filter due_boundary --json",
            source: `is_due(now_ms: u64, due_ms: u64): bool ->
    now_ms >= due_ms.

main(): Result<bool, String> ->
    test:assert_false(is_due(1249, 1250), "early execution")?,
    test:assert_true(is_due(1250, 1250), "ready at deadline").`
        },
        {
            file: "package_entry.cer",
            projectArchive: true,
            previousDefault: "17z57v8",
            title: tr("打包并交付服务", "Package and run the service"),
            intro: tr("脚本包保存入口和模块。源码运行和从包启动，应该进入同一段 main() 逻辑。", "A script package carries an entry point and its modules. Running the source and running the package should reach the same main() logic."),
            body: tr("cel.config 声明入口模块，compile 生成 .ccm 模块，escriptize 将入口及依赖装进 .cps。在线练习用 application:args() 读取入口参数。seed 给出待执行状态，resume 根据当前时刻推进一个任务。本地项目还会打包模块，再从真实快照恢复任务。", "cel.config declares the entry module. compile builds .ccm modules and escriptize bundles them in a .cps file. The online exercise reads entry arguments through application:args(). The seed command starts a pending task. The resume command advances it according to the current time. Locally you will also package the modules and restore tasks from an actual snapshot."),
            exercise: tr("在线运行没有命令行参数，入口会取默认操作。把 main() 内的默认值 seed 改为 resume，然后把调用时刻从 1250 改为 1249。下载练习后，也可运行 cel run package_entry.cer --json -- resume 传入命令。", "An online run has no command-line arguments, so the entry uses its default. Change the default from seed to resume inside main(). Then move the query time from 1250 to 1249. After downloading the exercise you can pass the same command with cel run package_entry.cer --json -- resume."),
            expected: tr("seed 得到 Ok(\"pending\")。resume 在第 1250 毫秒得到 Ok(\"done\")，在 1249 毫秒得到 Ok(\"pending\")。", "Seed returns Ok(\"pending\"). Resume at millisecond 1250 returns Ok(\"done\"). At 1249 the task still returns Ok(\"pending\")."),
            local: tr("先恢复第 10 课的条件并跑通测试。在解压后的课程目录依次检查、编译、打包。从生成的包分别运行 seed 和 resume，核对状态仍为 done、done、failed、cancelled。将包复制到另一台装有兼容 Cel 的机器后可用相同命令启动。", "Restore the condition changed in lesson 10 and pass the tests. From the extracted course directory, check, compile and package the project. Run seed and resume from the resulting package. Verify the final states still read done, done, failed and cancelled. The package can run on another machine with a compatible Cel installation."),
            commands: "cel check project --json\ncel compile project --deterministic --json\ncel escriptize project --out tutorial_scheduler.cps --json\ncel run tutorial_scheduler.cps --allow-io --io-root . --json -- seed packaged.json\ncel run tutorial_scheduler.cps --allow-io --io-root . --json -- resume packaged.json",
            source: `entry(command: String, now_ms: u64): Result<String, String> ->
    case command of
        "seed" -> Ok("pending");
        "resume" -> if now_ms >= 1250 -> Ok("done"); _ -> Ok("pending") end;
        _ -> Err("expected seed or resume")
    end.

main(): Result<String, String> ->
    args = application:args(),
    command = if len(args) == 0 -> "seed"; _ -> clone(args[0]) end,
    entry(command, 1250).`
        }
    ];
    const independent = [
        {
            file: "latency_band.cer",
            title: tr("用守卫给延迟分档", "Classify latency with guards"),
            intro: tr("监控面板收到 0、99 和 100 毫秒，怎样分别显示无采样、快速和缓慢？", "A monitor receives 0, 99 and 100 milliseconds. Which readings mean no sample, a fast response or a slow one?"),
            body: tr("latency 的四个子句按从上到下的顺序尝试。字面量 0 先匹配无采样；when 守卫再筛掉负数，并选出小于 100 的正数。最后的 _ 接住剩余输入。子句之间用分号，整个定义以句点结束。", "Cel tries the four latency clauses in order. The literal 0 handles a missing sample. The first when guard catches negative values and the next accepts readings below 100. The final wildcard accepts what remains. A semicolon separates clauses and a period ends the definition."),
            exercise: tr("先预测 100 会落在哪一档，再把 ms < 100 改成 ms <= 100。保留这个修改，把 main 最后一个输入换成 -1，再看哪条守卫先命中。", "Predict where 100 lands, then change ms < 100 to ms <= 100. Keep that change and replace the final input in main with -1. Which guard gets it first?"),
            expected: tr("最初打印 no sample、fast，返回 slow。放宽上界后返回 fast。把最后的输入换成 -1 后返回 invalid，因为负数先被第二个子句接住。", "The original prints no sample and fast and returns slow. The inclusive upper bound changes the result to fast. With -1 the result is invalid because the negative guard matches first."),
            source: `latency(0: i64): String -> "no sample";
latency(ms: i64): String when ms < 0 -> "invalid";
latency(ms: i64): String when ms < 100 -> "fast";
latency(_: i64): String -> "slow".

main(): String ->
    io:println(latency(0)),
    io:println(latency(99)),
    latency(100).`
        },
        {
            file: "sampling_range.cer",
            title: tr("用范围和步长生成采样点", "Generate sampling times with a stepped range"),
            intro: tr("传感器每五分钟采样一次。用一个范围表达式决定第十分钟是否也会采样。", "A sensor takes a reading every five minutes. Choose a range that includes the reading at minute ten."),
            body: tr("0..=10 包含两端，by 5 指定步长。每次迭代把当前分钟打印出来，再用 += 加入总和。这里总和用于核对采样点，实际程序可以把循环体替换成读取传感器的调用。", "The range 0..=10 includes both endpoints and by 5 sets the step. Each iteration prints the minute and adds it to a running total with +=. The total lets you check the schedule without a sensor."),
            exercise: tr("把 0..=10 换成 0..10。试着根据返回值解释少了一次什么采样。恢复闭区间，再把步长改成 4。", "Change 0..=10 to 0..10. Use the returned total to identify the missing reading. Restore the inclusive range, then change the step to 4."),
            expected: tr("原程序打印 0、5、10，返回 15。半开区间只打印 0、5，返回 5。闭区间按 4 步进时打印 0、4、8，返回 12。", "The original prints 0, 5 and 10 and returns 15. The half-open range prints 0 and 5 and returns 5. With an inclusive range and step 4 it prints 0, 4 and 8 and returns 12."),
            source: `main(): i64 ->
    total: i64 = 0,
    for minute in 0..=10 by 5 {
        io:println_i64(minute),
        total += minute
    },
    total.`
        },
        {
            file: "stock_lookup.cer",
            title: tr("区分零库存与查无此货", "Distinguish zero stock from a missing item"),
            intro: tr("商店把有货、售罄和从未登记的商品显示为三种状态。一次 Map 查询就能区分它们。", "A shop displays three states for items in stock, sold out and never listed. Get all three from a single map lookup."),
            body: tr("Map<atom, i64> 用原子作为商品标识、整数作为数量。maps:find 返回 Option：Some(0) 表示有这条记录但数量为零，None 表示键不存在。函数按值接收 Map，前两次调用显式 clone，让最后一次调用仍可使用 stock。", "Map<atom, i64> associates an atom item ID with an integer quantity. maps:find returns an Option. Some(0) means a record exists with zero units, while None means the key is absent. The first two calls pass an explicit clone so the final call can use stock."),
            exercise: tr("把 coffee 的数量改成 0，观察第二行。然后在表中加入 'water' => 2，观察 main 的返回值。", "Set the quantity for coffee to 0 and inspect the second line. Then add 'water' => 2 to the map and inspect the return value."),
            expected: tr("原程序打印 sold out、in stock，返回 unknown item。coffee 清零后第二行变为 sold out。登记 water 后返回 in stock。", "The original prints sold out and in stock and returns unknown item. Setting coffee to zero changes the second line to sold out. Adding water changes the return value to in stock."),
            source: `describe(key: atom, stock: Map<atom, i64>): String ->
    case maps:find(key, stock) of
        Some(0) -> "sold out";
        Some(_) -> "in stock";
        None -> "unknown item"
    end.

main(): String ->
    stock: Map<atom, i64> = #{'tea' => 0, 'coffee' => 4},
    io:println(describe('tea', clone(stock))),
    io:println(describe('coffee', clone(stock))),
    describe('water', stock).`
        },
        {
            file: "unicode_label.cer",
            title: tr("分清文本字节数和显示字符数", "Measure text in bytes and graphemes"),
            intro: tr("消息要限制传输大小，界面还要限制用户可见的字符数。同一段标签文本可能给出两个不同数字。", "A message has a byte budget on the wire and a character limit on screen. Measure the same label both ways."),
            body: tr("string:length 计算 UTF-8 字节数。string:to_graphemes 把文本拆为字素簇，再对所得向量取 len，适合按用户看到的字符数量计数。A 占一个字节，猫占三个字节，它们分别构成一个字素簇。", "string:length counts UTF-8 bytes. string:to_graphemes splits text into grapheme clusters, which you can count with len for a user-facing limit. A takes one byte and 猫 takes three. Each is one grapheme cluster."),
            exercise: tr("把 A猫 中的猫换成 🐱。先猜标准输出与返回值哪一个会变，再把整个标签改成 AA。", "Replace 猫 in A猫 with 🐱. Predict whether the printed byte count or the returned grapheme count will change. Try AA as a third input."),
            expected: tr("A猫 打印 4、返回 2。A🐱 打印 5、返回 2。AA 打印 2、返回 2。", "A猫 prints 4 and returns 2. A🐱 prints 5 and returns 2. AA prints 2 and returns 2."),
            source: `main(): u64 ->
    label = "A猫",
    bytes = string:length(clone(label)),
    pieces = string:to_graphemes(label),
    io:println_u64(bytes),
    len(pieces).`
        },
        {
            file: "parse_quantity.cer",
            title: tr("把输入错误沿 Result 原样传回", "Propagate input errors through Result"),
            intro: tr("订单行的数量来自文本。要求整个输入都是正整数，才能继续乘以单价。", "An order quantity arrives as text. Accept a positive whole number before multiplying it by the unit price."),
            body: tr("string:to_integer 解析十进制前缀，并返回数值和剩余字符串。? 在 Ok 时取出这对值，在 Err 时让当前函数直接返回错误。quantity 再检查后缀和正数约束，cost 用同样的 ? 保留具体错误原因。", "string:to_integer parses a decimal prefix and returns both the integer and the unused text. The ? operator unwraps Ok or returns Err from the current function. quantity checks the suffix and the positive-value rule. cost uses ? again so callers get the original reason."),
            exercise: tr("依次用 \"3kg\"、\"0\" 和 \"x\" 替换 main 中的 \"3\"。哪两种错误由 quantity 创建，哪一种来自标准库？", "Replace \"3\" in main with \"3kg\", \"0\" and \"x\" in turn. Which two errors originate in quantity and which one comes from the standard library?"),
            expected: tr("原输入返回 Ok(21)。3kg 返回 Err(\"unexpected suffix\")，0 返回 Err(\"quantity must be positive\")。x 没有十进制数字，解析器返回 Err(\"missing decimal digits\")。", "The original returns Ok(21). The suffix in 3kg yields Err(\"unexpected suffix\") and 0 yields Err(\"quantity must be positive\"). The parser returns Err(\"missing decimal digits\") for x."),
            source: `quantity(text: String): Result<i64, String> ->
    {amount, rest} = string:to_integer(text)?,
    if
        not str:eq(rest, "") -> Err("unexpected suffix");
        amount <= 0 -> Err("quantity must be positive");
        _ -> Ok(amount)
    end.

cost(text: String, price: i64): Result<i64, String> ->
    amount = quantity(text)?,
    Ok(amount * price).

main(): Result<i64, String> ->
    cost("3", 7).`
        },
        {
            file: "area_trait.cer",
            title: tr("让两种类型共享一个泛型算法", "Use one generic algorithm for two types"),
            intro: tr("估算涂料用量时，长方形地块和方形瓷砖都要提供面积。怎样让涂层计算只写一次？", "A paint estimate needs the area of either a rectangular plot or a square tile. Keep the coat calculation in one place."),
            body: tr("Area 的 trait 声明要求实现者提供 area(value: Self)。两个 impl 分别计算宽乘高和边长的平方。paint<T: Area> 的约束允许它对 T 调用 Area::area，再统一乘以涂层数。", "The Area trait requires area(value: Self). The two implementations compute width times height and side squared. The bound on paint<T: Area> lets it call Area::area for either type and then multiply by the number of coats."),
            exercise: tr("将瓷砖的边长由 4 改为 3，保持两层涂料。运行前分别计算地块和瓷砖的用量，检查是否需要改动 paint。", "Change the tile side from 4 to 3 and keep two coats. Calculate both quantities before running. Do you need to change paint?"),
            expected: tr("原程序打印地块用量 12，返回瓷砖用量 32。改动边长后仍打印 12，返回 18。paint 的实现可直接复用。", "The original prints 12 for the plot and returns 32 for the tile. The smaller tile leaves the output at 12 and changes the result to 18. The same paint implementation handles it."),
            source: `struct Plot { width: i64, height: i64 }
struct Tile { side: i64 }

trait Area {
    area(value: Self): i64;
}

impl Area for Plot {
    area(value: Self): i64 -> value.width * value.height.
}
impl Area for Tile {
    area(value: Self): i64 -> value.side * value.side.
}

paint<T: Area>(surface: T, coats: i64): i64 ->
    Area::area(surface) * coats.

main(): i64 ->
    io:println_i64(paint(Plot { width: 2, height: 3 }, 2)),
    paint(Tile { side: 4 }, 2).`
        },
        {
            file: "calibrate_readings.cer",
            title: tr("把校准值捕获进闭包", "Capture a calibration offset in a closure"),
            intro: tr("三个温度读数都要加上同一偏移量。让 lists:map 接收一个记住偏移量的函数。", "Three sensor readings need the same correction. Pass lists:map a function that remembers its offset."),
            body: tr("Fn<i64, i64> 表示接收和返回 i64 的函数值。fn[...] 里的赋值在创建闭包时把 offset 的值保存为 bias。lists:seq(3, 5) 生成 3、4、5，map 逐项调用闭包，sum 把新向量求和。", "Fn<i64, i64> is a function value taking and returning an i64. The assignment inside fn[...] saves offset as bias when the closure is created. lists:seq(3, 5) produces 3, 4 and 5. map calls the closure for each reading and sum totals the new vector."),
            exercise: tr("在创建闭包之后、raw 赋值之前加入 offset = 8, 再运行。然后把最初的 offset 改成 8，比较两次结果。", "Insert offset = 8, after the closure and before the raw assignment. Run it, then change the initial offset to 8 and compare the results."),
            expected: tr("最初的校准值为 2，读数变成 5、6、7，返回 18。在闭包创建之后重新赋值，仍返回 18。最初就绑定 8 时，返回 36。", "The offset starts at 2, producing 5, 6 and 7 for a total of 18. Reassigning offset after the closure was created still gives 18. Capturing 8 from the start gives 36."),
            source: `main(): i64 ->
    offset: i64 = 2,
    calibrate: Fn<i64, i64> = fn[bias: i64 = offset](n: i64): i64 ->
        n + bias
    end,
    raw = lists:seq(3, 5),
    corrected = lists:map(calibrate, raw),
    lists:sum(corrected).`
        },
        {
            file: "batch_ownership.cer",
            title: tr("分两次遍历同一批数据", "Borrow a batch before consuming it"),
            intro: tr("先统计有多少读数达到阈值，再用原始整批读数求和。过滤后还需要原输入，最后一趟只需要总和。", "Count the readings above a threshold and then total the original batch. The first pass needs to preserve the input for the second."),
            body: tr("推导式里的 n <- &readings 显式借用输入，筛出达到阈值的元素，组成一个新向量。程序随后仍可读取原向量长度。最后一趟 for n in move readings 把输入交给遍历，循环后只使用累加值。", "The generator n <- &readings explicitly borrows the input and collects matching elements into a new vector. The program can still inspect the length of the original. The final loop uses move readings to hand the batch to the traversal, then returns its accumulator."),
            exercise: tr("把过滤条件从 n >= 4 改成 n >= 5。先判断筛出的数量、输入大小和总和里哪一个会变。", "Change the filter from n >= 4 to n >= 5. Predict which of the filtered count, original size and total will change."),
            expected: tr("原程序打印 2 和 3，返回 12。提高阈值后打印 1 和 3，仍返回 12，因为求和用的仍是 3、4、5。", "The original prints 2 and 3 and returns 12. The higher threshold prints 1 and 3 and still returns 12 because the final loop visits 3, 4 and 5."),
            source: `main(): i64 ->
    readings = lists:seq(3, 5),
    high = [n || n <- &readings, n >= 4],
    io:println_u64(len(high)),
    io:println_u64(len(readings)),
    total: i64 = 0,
    for n in move readings {
        total += n
    },
    total.`
        },
        {
            file: "decode_frame.cer",
            title: tr("按帧头拆出二进制载荷", "Decode a length-prefixed binary frame"),
            intro: tr("一条短消息依次保存版本、双字节长度和 UTF-8 载荷。用一个模式读取它，并区分长度错误与编码错误。", "A small frame carries a version, a two-byte length and a UTF-8 payload. Decode it and distinguish framing errors from text errors."),
            body: tr("模式开头的 1 检查版本。size:16/big 读取大端序的 16 位长度，body:size/binary 取指定字节数。模式在此结束，因此整个帧都应匹配。头部或长度不合要求时走 _ 分支，载荷匹配后才交给 string:from_binary 检查 UTF-8。", "The literal 1 checks the version. size:16/big reads a 16-bit big-endian length and body:size/binary takes that many bytes. The pattern ends there, so it must match the whole frame. A version or length mismatch takes the wildcard branch. Only a matching payload reaches string:from_binary for UTF-8 validation."),
            exercise: tr("保留 \"OK\"，把声明长度从 2 改成 3。然后恢复长度 2，将 \"OK\" 换成 255, 255 两个字节。比较两种 Err。", "Keep \"OK\" and change the declared length from 2 to 3. Restore length 2, then replace \"OK\" with the two bytes 255, 255. Compare the two errors."),
            expected: tr("有效帧返回 Ok(\"OK\")。长度不符返回 Err(\"invalid frame\")，无效 UTF-8 字节返回 Err(\"invalid UTF-8 byte sequence\")。", "The valid frame returns Ok(\"OK\"). The wrong length returns Err(\"invalid frame\") and the invalid text bytes return Err(\"invalid UTF-8 byte sequence\")."),
            source: `payload(frame: Binary): Result<String, String> ->
    case frame of
        <<1, size:16/big, body:size/binary>> -> string:from_binary(body);
        _ -> Err("invalid frame")
    end.

main(): Result<String, String> ->
    payload(<<1, 2:16/big, "OK">>).`
        },
        {
            file: "correlated_replies.cer",
            title: tr("按引用取回并发请求的回复", "Collect outstanding replies by reference"),
            intro: tr("向同一 Actor 连发两次请求，先等待第二个，再取第一个。回复的归属由请求引用决定。", "Send two requests to the same actor, await the second one first, then collect the first. Each reference identifies its own reply."),
            body: tr("request 返回引用，调用者可以保留多个尚未领取的回复。receive second of 只等待 second 对应的结果。随后用 first 领取另一条。两个 receive 都有错误分支和 1000 毫秒超时分支，最后显式停止这个示例创建的 Actor。", "request returns a reference, so the caller can keep more than one reply outstanding. receive second of waits for the second reference. The following receive collects the first one. Each receive handles an error and a 1000-millisecond timeout. The program stops the actor it created once both waits finish."),
            exercise: tr("把第二个请求参数从 8 改成 9，先写下预期的打印值和返回值。再试试只改第一个请求，看发生变化的是哪一个值。", "Change the second request argument from 8 to 9. Predict both the printed value and the return value. Then change only the first argument and see which result moves."),
            expected: tr("原程序先打印第二个回复 16，返回第一个回复 6。第二个参数改为 9 后打印 18，仍返回 6。只调整第一个请求时，返回值会变成那个参数的两倍。", "The original prints the second reply, 16, and returns the first reply, 6. Changing the second argument to 9 prints 18 and still returns 6. Changing only the first argument changes the return value to twice that argument."),
            source: `actor Scale {
    state {}
    Double(n: i64): i64 -> n * 2.
}

main(): i64 ->
    worker = spawn(Scale),
    first = request(worker, Scale::Double(3)),
    second = request(worker, Scale::Double(8)),
    b = receive second of
        value -> value;
        Err(_) -> -1
    after 1000 -> -2 end,
    a = receive first of
        value -> value;
        Err(_) -> -1
    after 1000 -> -2 end,
    stop(worker, Scale),
    io:println_i64(b),
    a.`
        }
    ];
    const local = tr("下载本课源码，在文件所在目录检查类型并运行。第二条命令的 JSON 报告分别给出 stdout 和 result，方便与在线结果逐项核对。", "Download this lesson’s source. From its directory, type-check the file and run it. The second command reports stdout and result separately so you can compare both with the online exercise.");
    window.CelGuideLessons = [
        ...lessons,
        ...independent.map(lesson => ({
            ...lesson, local,
            commands: "cel check " + lesson.file + " --json\ncel run " + lesson.file + " --no-io --json"
        }))
    ];
})();
