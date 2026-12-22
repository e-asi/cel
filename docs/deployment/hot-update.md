# 签名发布与热更新

## 选择发布路径

| 场景 | 命令和入口 |
| --- | --- |
| 建立源码工程的签名发布 | `cel release DIR --key PRIVATE_KEY --key-id ID`，`upgrade` 是同实现的兼容入口。 |
| 预检项目或对照旧声明 | `cel release DIR --from OLD --check --json`。先检查依赖、编译、Actor 契约和计数器，随后停止在签名前。 |
| 手工签名一个已准备的目录 | `cel bundle sign DIR TARGET PRIVATE_KEY ID COUNTER OUTPUT.cpr`。目录需要 `cel.toml`。 |
| 离线核对签名与内容 | `cel bundle verify FILE.cpr ID PUBLIC_KEY MIN_COUNTER`。 |
| 测试一个正在运行的本地实例 | `cel serve ... --upgrade-bundle ... --upgrade-trust ... --upgrade-entry ...`，在 stdin 输入 `:upgrade`。 |
| 单文件长驻服务监听候选 | `cel run FILE --service ...` 加签名候选参数，按文件变化检查和提交。条件见 [CLI](../guide/cli.md#节点准入与签名扩展选项)。 |
| 发布到多入口和多个节点 | `cel publish serve NODE.conf` 与 `cel publish apply BATCH.conf`。用 `publish request` 发已知契约的测试请求。 |

标准预编译发布目标是 `cel-bytecode-v2`（`abi_major = 2`，携带剥离源码与擦除私有符号的 `modules/*.ccm` 二进制模块）。将信任公钥分发给运行端，私钥由发布端保管。生产包的入口描述通常来自 `metadata/spawn-entries.txt`。每个入口明确源码路径、Actor、可导出 Handler、实例容量及 I/O 许可。不同宿主入口对 initializer、I/O 及实例数有附加约束。[签名源码模板](../../examples/signed-hot-update/package/metadata/spawn-entries.txt) · [低层签名参数](../guide/cli.md#bundle-sign-与-bundle-verify)

## 状态兼容和提交

1. 记录当前运行版本的 Schema、已有状态字段与公开 Handler。确认客户端契约和新模式能一起工作。
2. 如果用于原生 Actor 的独立版本编译，删除字段可在原位置放 `reserved` 以保护其后的编号，新字段追加。需要迁移时增加声明版本并提供匹配的 `code_change(OLD, old)` 分支。
3. 对照上一份源码快照运行 `release --check`。测试迁移成功、迁移失败、已有请求完成、新请求进入和失败候选回退。
4. 生成递增计数器的签名包。验证目标、内容和公钥。运行端核对签名、计数器及契约，在可用边界提交候选。
5. 检查新旧客户端能否完成预期请求，并从发布事件、观察器与业务结果核对切换。

项目签名存放历史源快照和计数器于 `_build/releases/`。同一项目的本地发布锁避免两个发布操作同时推进计数器。旧包的计数器保留，业务回退要将兼容版本以更高计数器重新发布。持续挂起、队列和状态格式变化可能要求排空并重启。[状态迁移语法](../guide/Shell.md#迁移-actor-状态) · [切换设计](../architecture/release-durability.md)

## 协调配置

配置第一行为对应头部，其余是 `key=value`。空行及以 `#` 开头的整行是注释。文件路径相对于配置文件目录。标量字段分配一个值，多条 `trust`、`entry`、`participant` 各写一行。

| 位置 | 字段 | 含义 |
| --- | --- | --- |
| 两种配置 | `node`、`cookie_env`、`bundle`、`trust` | 节点身份、共享凭据环境变量名、签名包及信任项 `ID\|PUBLIC_KEY_FILE`。 |
| 两种配置 | `discovery`、`listen`、`advertise` | 本地发现、业务监听与可达发布地址。 |
| 两种配置 | `setup_ms`、`minimum_counter` | 准备期限与本机最低发布计数器，默认 30000 毫秒和 1。 |
| 节点 `CEL-PUBLISH-NODE-1` | `coordinator`、`coordinator_discovery` | 指定可以协调该节点的管理端及它的发现地址。 |
| 节点设置 | `scope`、`candidate`、`entry` | 更新范围、候选路径与固定入口实例组。入口格式为 `ENTRY\|EXPORT\|INSTANCES`。多实例导出用 `EXPORT.1` 等派生名。 |
| 节点设置 | `exit_after_releases` | 完成规定次数发布后退出，用于可控验收。 |
| 批次 `CEL-PUBLISH-BATCH-1` | `participant` | `NODE\|SCOPE\|DISCOVERY`。参与名称、范围和发现地址必须匹配对端设置。 |
| 批次设置 | `drain_ms`、`request_ms`、`total_ms` | 排空、单次请求与整个事务期限。默认分别为 30000、1000、60000 毫秒，总期限须覆盖前两项。 |

```powershell
cel publish serve NODE.conf --check
cel publish apply BATCH.conf --check
```

检查模式用已存在的配置、签名包及信任材料验证，成功后可分别启动节点和管理端。运行态还需要发现服务、可达地址和共享凭据。发生失败时先看逐行事件中准备、排空和提交各自的结果。应用测试请求指定确切的入口、导出名、`--bundle` 和 `--schema-version`。[批次示例](../../examples/publish-batch/README.md) · [配置实现](../../src/cel-eval/src/publish_config.rs)
