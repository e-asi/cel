# 模块加载与 Web Observer

## 模块从哪里加载

`cel run FILE.cer` 和 `cel serve FILE.cer` 默认搜索入口文件的目录。`run-project` 使用项目根目录。`shell` 使用 `--module-root DIR`，默认为当前目录。模块名 `domain.math` 对应目录中的 `domain/math.cer`。

```powershell
$env:CEL_CODE_PATH = 'lib;vendor'
cel run main.cer
cel shell --module-root src
```

命令行可通过 `CEL_CODE_PATH` 或兼容的 `UCELL_CODE_PATH` 在入口目录之后追加搜索目录。Windows 用分号分隔，Linux 用冒号。命中候选后校验其声明和依赖。随包标准库使用保留名称，`.cpl` 的包内模块优先解析。当前帮助中的 `-pa`、`-pz` 未被实际参数分支识别，详见 [CLI 说明](cli.md#通用运行选项)。Rust 宿主和运行中的代码服务可以通过代码路径接口调整优先级。

源码中的 `peer:calc(3)` 或 `domain::math::identity(8)` 会自动查找相应模块。程序启动时链接静态引用，Shell 在提交时解析首次引用。Shell 也支持 `load("peer").`、`reload().` 和 `modules().`。

## 部署编译模块与查询编译信息

`cel compile` 默认把每个模块写入项目的 `cbin` 目录。模块搜索可加载 `.ccm`。点分模块 `domain.math` 的产物是 `domain.math.ccm`。搜索一个目录时先查 `domain/math.cer`，再查 `domain.math.ccm`。部署时还要提供所有运行入口所需的模块及依赖。

```console
cel compile . --out-dir cbin --debug-info --deterministic
cel shell --module-root cbin
```

每个编译模块自动导出 `module_info/0` 和 `module_info/1`。`module_info/0` 直接返回以 `atom` 为键的原生 `Term` 键值列表（`[{key, value}, ...]`），`module_info/1` 按 `atom` 键返回对应 `Term` 值，无需经过 JSON 解析。在 Shell 中可以逐项查询。

```erlang
domain::math::module_info().
domain::math::module_info('exports').
domain::math::module_info('compile').
domain::math::module_info('debug_info').
```

| 键 | 内容 |
| --- | --- |
| `module` | 模块名 |
| `exports` | 对外可调用的函数，以 `[名称, 参数个数]` 表示，包含编译器导出的两个查询函数以及可用的位置默认参数简写 |
| `functions` | 编译时的函数签名，包含模块内私有函数 |
| `actors` | 本模块声明的 Actor 类型名 |
| `compile` | 模块编译组件和版本、格式版本、源码 FNV-1a 校验值、调试和确定性设置。普通构建另含源码位置。 |
| `debug_info` | 开启 `--debug-info` 后，按 `名称/参数个数` 查询函数声明的行列 |

查询不存在的键返回 `Term::Nil`。显式定义占用的 `module_info/0` 或 `module_info/1` 会收到编译错误。旧版 UCM 可以加载，其反射由当前链接器从模块内容生成。直接运行源码或源码包时，`compile.input` 为 `cer`。

| 编译选项 | 行为 |
| --- | --- |
| `-o DIR`、`--out-dir DIR` | 指定产物目录，相对路径从项目根目录解析 |
| `--debug-info` | 写入函数声明行列，供调试工具查询 |
| `--deterministic` | 省略构建源码路径。相同源码和编译设置在不同项目根目录可生成字节相同的 CCM |
| `--force` | 重编命中缓存的模块 |
| `-v`、`--verbose` | 在标准错误中逐模块列出产物路径，可与 `--json` 同用 |

`cel compile --help` 可查看用法。切换调试或确定性选项会使命中条件变化。CCM 包含源码以便 VM 重新链接。关闭调试信息时省略行列索引。

## 在运行中的 VM 加载模块

`code` 的操作均返回 `Result<成功类型,String>`。可以直接调用 `code:ensure_loaded("peer")`，也可以显式导入 `import code.`。每个 VM 独立保存搜索路径和加载版本，首次运行代码管理操作时才启动工作线程。

| 操作 | 行为 |
| --- | --- |
| `get_path()` | 返回有序的文件系统搜索目录 |
| `add_patha(dir)`、`add_pathz(dir)`、`del_path(dir)` | 将目录移至最前、最后或从搜索序列移除。支持启动时配置的根目录及其子目录 |
| `which(name)` | 返回当前找到的路径、`builtin:` 或 `package:` 来源 |
| `is_loaded(name)`、`all_loaded()` | 查询入口已链接的模块以及动态加载的模块和依赖 |
| `ensure_loaded(name)` | 已加载时直接返回，否则查找并校验模块 |
| `load_file(name)` | 重新读取并校验完整依赖图。成功后发布新版本，失败后旧版本仍可调用 |
| `apply(module, function, arguments)` | 同步动态调用公开、具体导出函数（无需 `await`）。`module` 与 `function` 为 `atom`，`arguments` 为 `Vec<Term>`（也支持字面量列表语法糖如 `[20, 22]`），返回 `Result<Term, String>`；首次命中未加载模块时自动加载 |

```cer
import term.

main(): Result<Term, String> ->
    std::code::apply('peer', 'calc', [3]).
```

已加载模块的 `apply` 可把目标函数加入当前执行帧，共用当前 Actor 的时间片。首次加载时会挂起等待代码服务。新版本热重载用于后续动态调用，先前已链接的调用继续持有原代码映像。运行中 Actor 的代码和状态升级见[发布与热更新](../deployment/hot-update.md)。

## 启动浏览器监控

运行中的 VM 可以随时开启监控。在 `cel shell` 输入以下任一调用，末尾的句点提交命令。

```erlang
observer:start().
observer:start(9090).
observer:start(0).
```

无参数时监听 `127.0.0.1:8080`。传入端口号可以选择其他本机端口，`0` 由操作系统分配。调用返回 `Ok("http://127.0.0.1:端口/#凭据")`。同一 VM 再次请求当前端口或 `0` 会取得原链接。请求另一个端口、传入超范围的端口号或端口已被占用时返回 `Err`。首次绑定失败后可以在原 VM 换端口重试。应用源码和 Actor 处理函数中也可以直接调用 `observer:start(Port)`，包内网页沿用同一份资源模块。

用 `observer:stop().` 关闭当前 VM 的 Observer，包括通过 `--observer` 启动的监听。返回 `Ok(true)` 时浏览器连接已经断开，端口可以重新绑定。没有正在监听的 Observer 时返回 `Ok(false)`。Shell 和业务 Actor 可以继续运行。再次调用 `observer:start(Port).` 会开启新的监听并生成新的访问凭据。

也可以在启动时指定监听地址。

```console
cel serve service.cer --actor Counter --observer 127.0.0.1:0
cel pack . --out dist/app.cpl
cel run dist/app.cpl --observer 127.0.0.1:8080
```

打开 stderr 打印的完整链接。端口 `0` 会选择空闲端口。页面通过同一端口的 HTTP 加载并连接 WebSocket。访问凭据位于 URL 的 `#` 后，浏览器在建立连接后用它鉴权。进程退出时监控随之关闭。跨机器访问可使用受控网络，或通过支持 WebSocket 的 HTTPS 反向代理访问。

构建 Cel 时，Observer 前端资源被编入 `std.observer_assets`。`pack` 与 `escriptize` 把该模块保存进各自的便携包。服务读取包内资源时复用页面字节，源码运行或缺少该模块的旧包使用 VM 内置资源。

## 监控指标与分页

| 页签 | 可以查看的信息 |
| --- | --- |
| System | VM 版本与编译目标、CPU 与调度线程、进程内存、运行时间、就绪队列、I/O、Actor、Atom、表及资源限额。 |
| Load Charts | 进程 CPU、就绪队列、常驻内存、读写速率及等待项趋势，以及本页调度线程的 CPU、停放状态和本地队列。CPU 百分比从两次采样间的线程或进程 CPU 时间计算。 |
| Memory Allocators | 分配器、常驻与峰值、原子名称和回复载荷、I/O 内存预留、各表行数和载荷字节。展开可查看当前构建的分配器报告。 |
| Applications | 应用和版本、入口、静态链接和动态加载的模块、监督者与子 Actor、重启策略和累计重启、退出次数。 |
| Processes | Actor 类型、状态、队列、调用燃料、调用内存峰值与代码版本。点“详情”看处理器、截止时间、调用栈、状态字段名和普通邮箱预览。 |
| Ports | VM 的协议驱动句柄、所属 Actor、父句柄、I/O 驱动容量与请求统计，以及当前 Observer 连接。 |
| Sockets | VM 的 TCP/TLS 监听与连接、系统描述符、地址族、本地和远端地址、等待读写、握手和缓冲区。 |
| Table Viewer | 表类型、所有者、权限、条目、载荷字节与配置限额。点“查看行”打开该表的分页预览。 |
| Trace Overview | 手动开始后可查看创建、投递、接收、调度、完成、失败及退出事件，可按 Actor ID 筛选。每台 VM 共用最近 512 个事件的环形缓冲区，显示覆盖及竞争丢弃数。退出追踪页会取消当前连接的订阅。 |
| Crash Dump | 用“采集实时快照”记录当前 VM 的 Actor、表和内存概况，也可以加载本地 `.dump` 文件查看崩溃位置和调用回溯。用“下载当前 .dump”保存正在查看的记录。 |
| Shell | 在当前浏览器连接中运行纯 Cel 表达式、函数和闭包。每次提交都能使用这条连接先前建立的绑定。 |

网页 Shell 使用独立的求值会话。可以调用本会话里定义的函数，以及 `lists`、`maps`、`math` 和 `string` 中支持的纯函数。每次最多提交 2048 字节的源码。

在 Shell 中逐行输入下面三段代码，每输入一段就按 `Ctrl+Enter`（macOS 用 `⌘+Enter`）或点击“执行”。第二段在创建闭包时捕获 `base` 的值，第三段调用它，结果是 `42`。点击“重置会话绑定”可重新开始。连接断开后重新进入也会得到新的会话。

```cel
base = 2.
adjust = fn[base: i64](n: i64): i64 -> n + base end.
adjust(40).
```

「Processes → 详情 → 调用栈」显示采样时仍在执行的调用，最内层的当前帧排在第一行。处理器挂起时，可在「等待操作」列查看它正在等的函数。Actor 处理完消息、回到空闲状态后，实时栈就会清空。

在 Processes 中按 `/` 聚焦搜索框，输入 Actor ID、注册名或类型，再按需选择状态。点击“消息队列”列名，能把积压较多的 Actor 排到前面。点击“重置筛选/排序”会回到第一页，恢复默认的 ID 升序，并把焦点放回搜索框。在采样页，焦点位于输入框之外时，按 `R` 刷新，按空格可切换暂停和继续。

浏览器通过同源 WebSocket 请求当前页，同时最多有一条在途查询。采样间隔可设为 1、3、5 或 10 秒，暂停后可以手动刷新；隐藏页面会断开采样连接。趋势图最多保留 90 个点。单个连接可连续取 4 页，此后持续请求每 250 毫秒放行一次。服务支持 16 个同时连接的客户端。

每页最多显示 48 条。Actor 和表目录默认按 ID 定位下一页。Set 和 Cache 按分片位置翻页，OrderedSet 按分区，ZSet 按排名。Bag 和 DuplicateBag 按完整键查看同键对象。文本键可直接输入 UTF-8 字符串，二进制键选择 Hex 并为每个字节输入两位十六进制数，两种输入方式最多均为 768 字节。私有表只显示元数据。每个键和值各显示前 32 字节及原始长度。Cache 预览跳过过期项，保留命中计数与淘汰顺序。

分页读取实时数据。并发增删时，相邻页之间可能出现位置变化。扫描稀疏或过期分区时，即使本页为空也可能还有下一页。遇到竞争会提示稍后重试。表的载荷字节只计键值数据，进程总内存看常驻内存；平台或执行后端没有提供的计数显示为 `—`。
