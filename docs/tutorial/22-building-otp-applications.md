# 第 22 章 · 组装完整 OTP 应用：`application` 控制器与持久化调度器

> **本章源码**：`docs/tutorial/examples/ch22_otp_app_and_snapshots.cer` + 完整工程 `docs/tutorial/examples/projects/scheduler-otp-project/`  
> **对标《Erlang 趣学指南》**：第 19 章（以 OTP 方式构建应用）+ 第 20 章（应用之统计计数与依赖编排）  
> **吸收现役课程**：全面升级原第 08 课 `snapshot_version.cer` 与 `scheduler-project`

## 1. 故事引入：监督树已经长齐了，怎么把七八个子系统像乐高一样按依赖顺序一键拉起？

到目前为止，我们已经有了任务状态规则 `jobs`、受监督的调度核心 `SchedulerSup`、还有上一章的有界进程池 `ppool`。但在真实的商业服务端软件里，你的任务调度系统 `scheduler_app` 启动前，必须先确保底层的存储引擎应用 `storage_core` 和日志总线已经就绪；万一中间某个依赖应用启动失败了，前面已经启动的一半应用必须按相反顺序干净回滚；停机时，如果你不小心想直接关掉底层的 `storage_core`，而上层的 `scheduler_app` 还在往里写快照，系统必须立刻拦住你！

在 OTP 术语里，把“一棵完整的监督树 + 它的环境配置参数 + 它所依赖的其他组件清单 + 标准启动与停机钩子”打包在一起的标准单元，就叫做一个 **OTP Application（应用）**！

本章作为第三卷的压轴大戏，我们将同时攻克两大核心工程命题：
1. 用 `stdlib/std/application.cer` 的依赖图（DAG）控制器编排多应用拓扑启动与逆序保护停机；
2. 为我们的主线**定时任务调度器 v2（`scheduler-otp-project`）**补上跨进程崩溃与机器重启的**版本化 JSON 快照落盘与全量前置校验恢复**！

## 2. 核心机制循序推导

### 2.1 `application` 控制器：拓扑排序启动、失败自动回滚与被依赖防误停

在多模块工程根目录下，`cel.config` 用简洁的元组声明应用的元信息与源码目录：

```erlang
{app, scheduler_otp}.
{vsn, "1.0.0"}.
{entry, main}.
{src_dirs, ["src"]}.
```

而在运行时层，`stdlib/std/application.cer` 提供了完整的有向无环图（DAG）应用生命周期管理：
- **注册应用定义 `application:load(Definition)`**：声明应用规格 `AppSpec`（可通过 `with_env` / `get_env` 携带环境配置）、前置依赖列表 `dependencies: ["storage_core"]` 以及 `launch` 和 `shutdown` 闭包；
- **一键拉起整条依赖链 `application:ensure_all_started("scheduler_app")`**：
  1. 自动做拓扑排序，计算出正确启动序列 `["storage_core", "scheduler_app"]`；
  2. 若已启动过则幂等跳过（返回本次新启动的应用列表）；
  3. 若中途某个应用 `launch` 返回 `Ok(false)` 或 `Err(...)`，控制器**自动将本轮刚刚拉起的前置依赖逆序全部关停回滚**，绝不留半死不活的残局！
- **防拆地基保护 `application:stop_application("storage_core")`**：只要上层依赖它的 `"scheduler_app"` 仍在运行，直接停底层 `"storage_core"` 会立即返回 `Err`，必须先停上层、再停底层。

### 2.2 版本化快照（Versioned Snapshot）：先全量验毒，再交给监督树！

要让未完成的定时任务在进程重启甚至机器断电后无缝接续，我们需要把任务账本序列化为版本化 JSON 快照文件（如 `schedule.json`）：

```json
{
  "version": 1,
  "tasks": [
    { "id": 1, "due_ms": 1250, "attempts": 1, "status": "done" },
    { "id": 2, "due_ms": 1300, "attempts": 1, "status": "retry" },
    { "id": 3, "due_ms": 1500, "attempts": 0, "status": "pending" }
  ]
}
```

看看 `scheduler-otp-project/src/snapshot.cer` 在恢复快照时遵守的三条铁律（这也是第 21 章洋葱理论的直接落地！）：
1. **第一眼先验 `version` 数字版本号**：注意 JSON 中的数字 `1` 与字符串 `"1"` 是截然不同的类型！`json:as_u64` 对缺失字段或字符串 `"1"` 均返回 `None`，任何非 `Some(1)` 的快照都会在碰触业务进程前被拒之门外（`Err("unsupported snapshot version")`），为未来第 23 章升级 v2 格式留好清晰闸门；
2. **在纯函数外层做完全量一致性校验，再一次性注入 `SchedulerSup`**：检查任务总数不超过配额（`<= 64`）、无重复任务 `id`、且状态与尝试次数自洽（例如 `"done"` 必须尝试过 1 或 2 次，`"failed"` 必须耗尽 2 次尝试）。**绝不允许一边解析损坏了一半的 JSON 一边往运行中的调度器里塞脏数据**！
3. **只重装未终结的活跃任务**：`"done"`、`"failed"`、`"cancelled"` 属于不可逆终态（Terminal States），无论重启恢复多少次都保持原样，只推进仍处于待执行/待重试状态的活跃任务。

## 3. 保持冷静（Keep It Cool）：快照能恢复内部账本，但救不了非幂等的外部扣款！

这是所有做任务调度系统的架构师迟早要交的一笔昂贵学费：假设任务 2 的动作是“调用银行接口给客户扣款 100 元”。调度器刚刚调完银行接口扣款成功，还没来得及把内存里的 `"done"` 状态刷进磁盘快照 `schedule.json`，服务器突然断电了！

五分钟后机器重启，新进程读取旧快照，看到任务 2 还写着 `"pending"`，于是忠诚地又调了一次银行接口——客户被重复扣了 200 元！

**保持冷静**：任何跨进程的定时任务执行语义本质上都是**至少一次（At-Least-Once）投递**。要想达到业务上的“恰好一次”效果，**外部副作用动作必须携带确定性的幂等键（Idempotency Key，例如 `"{task_id}:{attempt}"` 或业务流水号）**，由下游存储或支付接口保证相同幂等键重复提交不会重复扣款！

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **无需手写繁琐的 `.app.src` Erlang Term 元文件与全局可变 `application:set_env` 竞态**：Cel 将编译期静态工程配置 `cel.config` 与运行时类型安全的 `application::Definition` 分离，依赖环检测与启动失败逆序回滚均由标准库 `application.cer` 统一托管。

## 5. 完整可运行示例与本地双进程快照恢复实验

在线沙箱版 `ch22_otp_app_and_snapshots.cer` 在纯内存中完整跑通了 `application` 拓扑依赖启动（自动先启 `"storage_core"`、再启 `"scheduler_app"`）以及版本化 JSON 快照解析筛选未完成任务（跳过已完成的任务 `1`，准确恢复待重试的任务 `2` 与待执行的任务 `3`）：

```cer
app_def(name: String, deps: Vec<String>): application::Definition ->
    application::Definition {
        app: application:with_env(application:spec(name, "1.0.0"), "snapshot_schema", "1"),
        dependencies: deps,
        launch: fn(): Result<bool, String> -> Ok(true) end,
        shutdown: fn(): Result<bool, String> -> Ok(true) end
    }.

restore_pending_ids(snapshot_json: String): Result<Vec<u64>, String> ->
    doc = json:parse(snapshot_json)?,
    version = case json:get(clone(doc), "version") of
        Some(v) -> json:as_u64(v);
        None -> None
    end,
    case version of
        Some(1) -> _ = 1;
        _ -> return Err("unsupported snapshot version")
    end,
    tasks_arr = case json:get(doc, "tasks") of
        Some(arr) -> arr;
        None -> return Err("missing tasks array")
    end,
    total = option:unwrap_or(json:size(clone(tasks_arr)), 0),
    pending: Vec<u64> = vec:new(),
    for idx in 0..total {
        case json:at(clone(tasks_arr), idx) of
            Some(item) ->
                id_opt = case json:get(clone(item), "id") of Some(x) -> json:as_u64(x); None -> None end,
                st_opt = case json:get(item, "status") of Some(s) -> json:as_str(s); None -> None end,
                case {id_opt, st_opt} of
                    {Some(id), Some("pending")} -> vec:push(pending, id);
                    {Some(id), Some("retry")} -> vec:push(pending, id);
                    _ -> _ = 0
                end;
            None -> _ = 0
        end
    },
    Ok(pending).

main(): Result<Vec<u64>, String> ->
    _ = application:load(app_def("storage_core", vec:new()))?,
    deps: Vec<String> = vec:new(),
    vec:push(deps, "storage_core"),
    _ = application:load(app_def("scheduler_app", deps))?,
    boot_order = application:ensure_all_started("scheduler_app")?,
    io:println(string:join(boot_order, " -> ")),
    snap = "{\"version\":1,\"tasks\":[{\"id\":1,\"status\":\"done\"},{\"id\":2,\"status\":\"retry\"},{\"id\":3,\"status\":\"pending\"}]}",
    restored = restore_pending_ids(snap)?,
    _ = application:stop_application("scheduler_app")?,
    _ = application:stop_application("storage_core")?,
    Ok(restored).
```

运行在线沙箱示例：

```bash
cel run docs/tutorial/examples/ch22_otp_app_and_snapshots.cer --no-io --json
```

输出：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": {
    "type": "Result<Vec<u64>,String>",
    "value": { "variant": "Ok", "value": ["2", "3"] }
  },
  "stdout": "storage_core -> scheduler_app\n"
}
```

**本地真机跨进程快照实验（读写磁盘 `schedule.json`）**：使用升级后的完整工程 `docs/tutorial/examples/projects/scheduler-otp-project`，第一个操作系统进程 `seed` 创建 4 项任务（取消第 4 项）落盘后彻底退出；第二个全新的操作系统进程 `resume` 从磁盘恢复快照并推进所有任务抵达终态（`done`、`done`、`failed`、`cancelled`）：

```bash
cel run-project docs/tutorial/examples/projects/scheduler-otp-project main --allow-io --io-root /tmp --json -- seed schedule.json
cel run-project docs/tutorial/examples/projects/scheduler-otp-project main --allow-io --io-root /tmp --json -- resume schedule.json
```

你可以连续跑两次第二条 `resume` 命令，亲眼验证终态任务绝不会被二次重复执行！

## 6. 动手推演挑战：字符串版本号 `"1"` 与颠倒停机顺序

1. 把 `ch22_otp_app_and_snapshots.cer` 快照字符串里的 `"version":1` 改成 JSON 字符串 `"version":"1"`，程序还能返回 `Ok(["2", "3"])` 吗？
2. 把 `main()` 末尾最后两行 `stop_application` 的顺序反过来（先停 `"storage_core"`，再停 `"scheduler_app"`），会发生什么？

<details>
<summary>核对推导</summary>

1. 不能，会立即返回 `Err("unsupported snapshot version")`！`json:as_u64` 严格校验 JSON 节点必须是无符号整数，拒绝把字符串 `"1"` 隐式糊弄成数字 `1`。
2. 颠倒停机顺序后，第一句 `application:stop_application("storage_core")?` 会因为上层依赖者 `"scheduler_app"` 仍在运行而被 `application` 控制器直接拦截，通过 `?` 提前返回依赖冲突 `Err`，保护底层存储不会在上层业务停稳前被强行拔电源。

</details>
