# 第 02 章 · 模块与第一个 `.cer` 程序：最小接口与编译闭环

> **本章源码**：`docs/tutorial/examples/ch02_modules_and_programs.cer`  
> **对标《Erlang 趣学指南》**：第 2 章（2.1–2.5）  
> **主线演进**：把 Shell 里的零散到期算式沉淀为职责清晰的函数模块，分清“写给人类看的标准输出”与“交给调用方判定的带类型返回值”。

## 1. 故事引入：离开 Shell 之后，代码靠什么维持秩序？

在 `cel shell` 里敲几行算式验证想法很痛快，但没人愿意每次重启机器都把两千行调度规则重敲一遍。一旦代码落入 `.cer` 源文件，我们就面临软件工程最古老的两个问题：

第一，**哪些函数允许外部调用，哪些属于随时可能重构的内部细节？**  
第二，**函数在控制台打印的日志，和它真正返回给上游调用方的结果，是一回事吗？**

许多初学者写第一个脚本时，习惯用 `println` 把结果打在屏幕上就算完事；等到下一章想把这套到期判断放进任务队列循环或单元测试时，才发现屏幕上的字符根本没法拿来做 `if` 判断。这一章我们把模块边界、函数签名与编译执行闭环一次立稳。

## 2. 核心机制循序推导

### 2.1 模块声明、`export [fn/arity]` 与最小暴露原则

在多文件 Cel 工程（如后续章节的 `scheduler-otp-project`）中，每个 `.cer` 文件构成一个模块：

```cer
module jobs.
export [Outcome, Task, decide/2, active/1, advance/2].
```

注意导出列表里的斜杠数字 `decide/2` 与 `active/1`——这叫**元数（Arity，即参数个数）**。在 Cel 与 Erlang 的世界里，函数名加上元数才唯一标识一个函数：`connect/1`、`connect/2` 和 `connect/3` 是三个可以并存的独立重载函数。

不在 `export [...]` 名单里的辅助函数（比如上一节内部的 `perform/2`）天然是模块私有的。遵循**最小接口暴露原则**：只导出稳定的业务契约，把内部状态辅助函数藏在模块内部，日后重构数据结构时才不会牵一发动全身。

### 2.2 函数体：逗号顺序求值与“最后一项即返回值”

观察 Cel 函数的标准形态：

```cer
deadline_after(now_ms: u64, delay_ms: u64): u64 ->
    now_ms + delay_ms.

remaining_ms(now_ms: u64, due_ms: u64): u64 ->
    if now_ms >= due_ms -> 0; _ -> due_ms - now_ms end.
```

- 箭头 `->` 把“带静态类型签名的函数头”与“函数体表达式序列”分开；
- 函数体内多个步骤用逗号 `,` 分隔，自上而下顺序求值；
- **最后一个表达式的值自动成为函数返回值**（无需到处堆砌 `return`，仅在提前短路退出时才显式使用 `return`）；
- 整个函数定义以句点 `.` 收尾。

留意 `remaining_ms` 里的无符号减法保护：因为 `now_ms` 和 `due_ms` 都是无符号 `u64`，如果当前时间已经越过截止时间（`now_ms >= due_ms`），直接做 `due_ms - now_ms` 会发生无符号下溢故障。先比较、再做减法，让“已逾期任务的剩余等待毫秒数为 `0`”在数学上严丝合缝。

### 2.3 `stdout` 与 `result`：给运维看 vs 给程序用

运行 `cel check` 与 `cel run --json` 时，工具链会把程序的两个输出通道严格分开：

| 输出通道 | 产生方式 | 面向对象 | 在 `--json` 报告中的字段 |
| :--- | :--- | :--- | :--- |
| **标准输出** | `io:println` / `io:println_u64` | 人类读者、终端调试观察 | `"stdout": "1250\n150\n"` |
| **入口返回值** | `main()` 最后一个表达式的值 | 上游调用者、自动化测试断言 | `"result": { "type": "bool", "value": true }` |

`cel check` 只走完词法、语法、类型推导、所有权借用检查与单态化校验，不执行一行运行时代码；`cel compile --deterministic` 则将模块编译为确定性字节码产物 `.ccm`（Cel Compiled Module），供后续打包为 `.cps` 脚本包或 `.cpl` 库包。

## 3. 保持冷静（Keep It Cool）：慎用无限定 `import` 与警惕环形依赖

《Erlang 趣学指南》第 2 章专门用一节警告读者：**少用甚至不用裸 `import` 把别的模块函数直接倒进当前命名空间**。我们在构建 `scheduler-otp-project` 时就亲手遇到过真实案例：当 `snapshot` 模块导出 `load/1`、而标准库模块也存在同名动作时，不带模块前缀的 `load(path)` 会立刻触发编译期歧义报错 `ambiguous imported function: load/1`；一旦写成显式的 `snapshot:load(path)` 和 `timer:unix_ms()`，不用翻文件开头就能一眼看清每一行调用归属哪个子系统。

另一条架构红线是**严禁模块间环形依赖**（`A` 依赖 `B` 的同时 `B` 又反向调用 `A`）。一旦出现环路，不仅意味着职责切分失控，更会让后续在线热升级与独立单元测试寸步难行。正确做法永远是把共享的数据类型与纯规则下沉到无依赖的底层模块（如 `jobs.cer`）。

## 4. 写给 Erlang/OTP 背景读者的升级对照

- **无需 `-include("foo.hrl")` 头文件宏污染**：Erlang 跨模块共享记录定义或宏时，不得不靠 C 预处理器风格的 `.hrl` 文本拼接，极易导致编译产物版本错位；Cel 直接通过 `export [Task, Outcome]` 在模块接口层按强类型符号导出结构体与枚举，无宏展开黑盒。
- **确定性单文件快跑**：单文件教学或脚本原型无需强制书写 `module` 头即可直接 `cel check` / `cel run`；进入多模块工程后，由 `cel.config` 统一声明 `{entry, main}.` 与 `{src_dirs, ["src"]}.`。

## 5. 完整可运行示例与 CLI 实验

`ch02_modules_and_programs.cer` 把任务到期规则拆解为三个只做一件事的小函数：`deadline_after` 负责算截止时刻，`remaining_ms` 负责安全计算距离到期还剩多少毫秒，`is_due` 则直接复用 `remaining_ms(...) == 0` 给出布尔判定。

```cer
deadline_after(now_ms: u64, delay_ms: u64): u64 ->
    now_ms + delay_ms.

remaining_ms(now_ms: u64, due_ms: u64): u64 ->
    if now_ms >= due_ms -> 0; _ -> due_ms - now_ms end.

is_due(now_ms: u64, due_ms: u64): bool ->
    remaining_ms(now_ms, due_ms) == 0.

main(): bool ->
    due_ms = deadline_after(1000, 250),
    io:println_u64(due_ms),
    io:println_u64(remaining_ms(1100, due_ms)),
    is_due(1250, due_ms).
```

依次执行类型检查与沙箱运行：

```bash
cel check docs/tutorial/examples/ch02_modules_and_programs.cer --json
cel run docs/tutorial/examples/ch02_modules_and_programs.cer --no-io --json
```

核对输出报告：程序先后打印截止时刻 `1250`、第 `1100` 毫秒时的剩余等待时长 `150`，并向调用方返回布尔值 `true`：

```json
{
  "ok": true,
  "exitCode": 0,
  "result": { "type": "bool", "value": true },
  "stdout": "1250\n150\n"
}
```

## 6. 动手推演挑战：打印值变了，返回值会跟着变吗？

试着做两轮独立修改，并在运行前分别预测 `stdout` 与 `result`：

1. 只把第二行打印调用 `remaining_ms(1100, due_ms)` 改成 `remaining_ms(1300, due_ms)`，其余不动；
2. 恢复上一处修改，把第一行 `deadline_after(1000, 250)` 的延迟改成 `300`，保持最后一行查询时刻仍为 `1250`。

<details>
<summary>核对推导</summary>

1. 第一轮修改只改变了中间观测打印：由于 `1300 >= 1250` 命中前置下溢保护，`remaining_ms(1300, 1250)` 打印 `0`（而不再是 `150`）；但 `due_ms` 仍是 `1250`，最后一行 `is_due(1250, 1250)` 依然返回 `true`。
2. 第二轮修改将 `due_ms` 推迟到了 `1300`：两行打印依次变为 `1300` 和 `200`，而第 `1250` 毫秒时尚剩 `50` 毫秒未到期，因此 `result` 翻转为 `false`。上游调度器永远只依赖 `result` 中的布尔返回值做派发决策。

</details>
