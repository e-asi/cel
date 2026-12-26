# 让任务跨进程恢复

服务关闭后，内存里的任务会随实例一起消失。现在把任务状态写成带版本的 JSON 快照。第一个进程登记四项任务并退出，第二个进程从文件恢复任务，继续处理未完成的项。

## 项目文件

把示例复制到工作目录，保持以下布局。网络和测试在下一课起使用，也一起准备好。

| 文件 | 职责 |
| --- | --- |
| [cel.config](examples/scheduler-project/cel.config) | 声明应用名、版本、入口模块和源码目录。 |
| [src/main.cer](examples/scheduler-project/src/main.cer) | 读取命令行参数，启动和停止 Actor，加载或保存快照。 |
| [src/jobs.cer](examples/scheduler-project/src/jobs.cer) | 定义任务类型、执行结果和状态转换。 |
| [src/scheduler.cer](examples/scheduler-project/src/scheduler.cer) | 用 `Scheduler` 持有任务，用 `Clock` 周期性发送到期检查。 |
| [src/snapshot.cer](examples/scheduler-project/src/snapshot.cer) | 在任务与 JSON 之间转换，检查版本和数据，读写文件。 |
| [src/protocol.cer](examples/scheduler-project/src/protocol.cer) | 把来自 TCP 连接的命令翻译成 Actor 消息。 |
| [tests/scheduler_test.cer](examples/scheduler-project/tests/scheduler_test.cer) | 用固定的时间和数据验证规则。 |

文件头的 `module jobs.` 给模块命名，`export [...].` 声明其他模块可调用的接口。`advance/2` 中的 2 是参数个数。`import jobs.` 让 `scheduler` 使用导出的任务类型和转换函数。运行时选择 `main` 模块的 `main/0` 作为入口。

以下命令在仓库根目录执行。操作系统命令用 Windows PowerShell，后续的 `cel` 命令也从仓库根目录执行。

```powershell
New-Item -ItemType Directory -Force target/tutorial-state | Out-Null
Copy-Item -Recurse docs/tutorial/examples/scheduler-project target/tutorial-state/project
```

第二条命令首次运行时会创建 `project`。如果已做过这一步，继续使用复制出的目录。单独的工作目录也方便后面改测试或生成构建产物。

## 运行服务时的状态变化

`Clock` 每轮检查后用 `send_after` 安排下一轮。它从 `time:unix_ms()` 读取 Unix 毫秒时刻，把时刻交给 `Scheduler::Tick`。检查间隔约为 25 毫秒，实际执行还要等该轮消息被处理。

| 原状态 | 事件 | 下一步 |
| --- | --- | --- |
| `pending` | 查询时刻早于 `due_ms` | 保留原任务。 |
| `pending` | 已到期，执行成功 | 增加尝试次数，标记 `done`。 |
| `pending` | 已到期，第一次执行失败 | 增加尝试次数，将 `due_ms` 改为本轮时刻加 50 毫秒。 |
| `pending` | 已到期，第二次执行失败 | 增加尝试次数，标记 `failed`。 |
| `pending` | 取消请求先被处理 | 标记 `cancelled`，后续检查跳过。 |
| `done`、`failed`、`cancelled` | 再次检查或请求取消 | 保留原任务。 |

`Task { attempts: attempt, status: "done", ..task }` 会生成带更新字段的任务值，其余字段来自 `task`。任务表只由 `Scheduler` 修改。定时和取消同时发生时，以 Actor 处理的顺序为准。已完成任务保留在表中供查询，整个教学项目最多保留 64 条记录。

处理一个任务时，`Tick` 用 `clone(state.tasks[index])` 读出一个值交给 `advance`，再用返回值更新该位置。`Tasks()` 也返回独立的向量，调用方可以用它生成 JSON，Actor 继续保有自己的状态。[所有权和回收](../language/Actor数据所有权与回收.md)

## 保存一次，再启动一次

```text
cel run-project target/tutorial-state/project main --io-root target/tutorial-state --json -- seed schedule.json
cel run-project target/tutorial-state/project main --io-root target/tutorial-state --json -- resume schedule.json
```

文件和网络 I/O 默认启用。这里 `--io-root` 把文件操作范围设到练习目录，两个命令都使用该目录里的 `schedule.json`。`--` 后面的参数由 `application:args()` 读到。再次运行 `seed` 会覆盖这份练习快照。

`seed` 返回前三项为 `pending`、第四项为 `cancelled`，尝试次数全是 0。`resume` 从文件重建任务，等它们进入终态后再保存一次。检查报告中 `result.value.value` 的任务列表。

| id | status | attempts |
| ---: | --- | ---: |
| 1 | `done` | 1 |
| 2 | `done` | 2 |
| 3 | `failed` | 2 |
| 4 | `cancelled` | 0 |

`due_ms` 使用可跨进程解释的 Unix 时间戳，实际数字取决于你何时执行命令。系统校时可能改变到期判断。进程内的等待上限继续用单调时钟控制。

## 文件里的状态和恢复边界

快照顶层有 `version` 和 `tasks`，任务行记录 `id`、`due_ms`、`attempts` 和 `status`。读取器会拒绝不支持的版本、重复编号和非法状态。对返回 `Result` 的读取和转换调用使用 `?`，出错时将 `Err` 提前返回。在完整快照通过检查后，才启动 Actor 并恢复状态。

这个项目在 `seed`、`resume` 完成和网络服务正常停机时写文件。异常终止期间只保留上一次成功保存的状态，直接覆盖文件时中断还可能留下不完整文件。例子的模拟任务适合重复计算。真实任务如果发送邮件或写外部系统，恢复时可能重复副作用，需要为任务编号设计幂等处理和适当的持久化协议。[持久化设计与恢复](../architecture/release-durability.md)

## 练习

对已经处理完的 `schedule.json` 再运行一次 `resume`。四项任务的状态和尝试次数应与上表相同。把快照复制为 `bad-version.json`，仅将副本的 `version` 改为 2，再用同一条 `resume` 命令读取副本。`result.value` 应为 `{"variant":"Err","value":"unsupported snapshot version"}`。

[上一课 · 换掉退出的 Worker](07-supervision.md) · [课程目录](README.md) · [下一课 · 从另一个终端操作任务](09-network-service.md)
