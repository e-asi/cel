# 模块 `fs_watch`

跨平台非阻塞文件系统监听标准库（内置内核级目录剪枝过滤、滑动防抖合并与 Docker/NFS 轮询回退）。

底层基于操作系统原生事件后端（Linux `inotify`、macOS `FSEvents`、Windows `ReadDirectoryChangesW`、
BSD `kqueue`）与跨挂载卷 `PollWatcher` 回退驱动：
- **零调度器阻塞**：`recv` 等待期间挂起当前无栈协程帧并让出 C1M Worker，空闲 `0%` CPU；
- **内核级噪声目录剪枝**：默认在向操作系统注册监听句柄前直接跳过 `.git`、`.svn`、`.hg`、`.idea`、
  `.vscode`、`node_modules`、隐藏目录以及临时交换文件（`*.swp`、`*~`、`.#*`、`#*#`、`4913` 等），
  不占用内核 `inotify` watch 配额且零无效唤醒；支持按后缀、目录名、相对子树与 Glob 规则精细定制；
- **平台与容器自适应诊断**：支持启动前查询平台原生支持度，`'native'` 模式在不支持平台或受限容器下
  返回明确修复提示，`'auto'` 模式自动无缝回退至 `PollWatcher` 并通过 `backend/1` 暴露降级原因；
- **生命周期绑定**：持有句柄的 Actor 或 C1M 进程退出时自动关闭监听器并释放底层系统句柄。

## 导出类型

### `struct FilterOpts`

```cer
struct FilterOpts { ignore_hidden: bool, ignore_temp: bool, case_insensitive_ext: bool, exclude_dirs: Vec<String>, include_exts: Vec<String>, exclude_exts: Vec<String>, include_globs: Vec<String>, exclude_globs: Vec<String>, allow_hidden: Vec<String> }
```

内核级目录剪枝与文件事件过滤配置：
- `ignore_hidden`: 忽略 `.` 开头的隐藏目录与隐藏文件（可通过 `allow_hidden` 单独放行特定项）
- `ignore_temp`: 忽略编辑器临时/备份/交换锁文件（`*.swp`、`*.swo`、`*~`、`*.tmp`、`*.bak`、`.#*`、`#*#`、`4913`）
- `case_insensitive_ext`: 后缀名与 Glob 匹配是否忽略大小写（默认 `true`）
- `exclude_dirs`: 底层直接剪枝跳过监听的目录名（如 `".git"`、`".svn"`、`".idea"`）或相对子树前缀（如 `"src/generated"`）
- `include_exts`: 仅放行指定后缀文件（如 `[".cer", ".ccm"]` 或 `["cer", "ccm"]`；为空且 `include_globs` 为空时放行全部非排除文件）
- `exclude_exts`: 排除指定后缀文件（如 `["log", "lock"]`）
- `include_globs`: 额外放行的文件名或相对路径 Glob 模式（如 `["cel.config", "*.cer"]`；与 `include_exts` 取并集）
- `exclude_globs`: 排除的文件或目录 Glob 模式（以 `"/"` 结尾如 `"build_*/"` 时在底层目录遍历层直接剪枝）
- `allow_hidden`: 开启 `ignore_hidden` 时显式允许穿透的隐藏文件或目录（如 `[".env"]`）

### `struct WatchOpts`

```cer
struct WatchOpts { mode: atom, debounce_ms: u64, poll_interval_ms: u64, filter: FilterOpts }
```

监听器启动与运行配置：
- `mode`: `'auto'`（默认，优先内核事件，受限环境自动降级 `PollWatcher`）、`'native'`（强制原生，不支持时返回诊断错误）或 `'poll'`（强制轮询）
- `debounce_ms`: 防抖滑动合并时间窗（默认 `100 ms`，设为 `0` 则微批直通）
- `poll_interval_ms`: `'poll'` 模式或自动降级轮询时的元数据扫描间隔（默认 `500 ms`）
- `filter`: 底层目录剪枝与文件过滤规则

### `struct WatchEvent`

```cer
struct WatchEvent { kind: atom, path: String }
```

单条归一化文件变更事件：
- `kind`: `'create' | 'modify' | 'remove' | 'rename' | 'overflow'`
- `path`: 相对沙箱根目录的规范化正斜杠路径（`'overflow'` 时为空字符串 `""`，提示调用方执行一次增量 `rescan`）

## 导出函数

### `fs_watch:default_exclude_dirs/0`

```cer
default_exclude_dirs(): Vec<String>
```

返回默认在底层直接跳过监听的版本控制、IDE 与缓存目录列表。

### `fs_watch:default_filter/0`

```cer
default_filter(): FilterOpts
```

返回推荐的默认过滤配置（跳过 `.git`/`.svn`/`.idea`/`node_modules`、隐藏项与编辑器临时文件）。

### `fs_watch:raw_filter/0`

```cer
raw_filter(): FilterOpts
```

返回完全不过滤任何隐藏目录、`.git` 或临时文件的原始全通配置。

### `fs_watch:ext_filter/1`

```cer
ext_filter(exts: Vec<String>): FilterOpts
```

基于默认目录剪枝规则创建仅监听指定文件后缀集合的过滤配置。

### `fs_watch:default_opts/0`

```cer
default_opts(): WatchOpts
```

返回默认监听选项（`mode: 'auto'`，`debounce_ms: 100`，`poll_interval_ms: 500`，启用默认内核剪枝过滤）。

### `fs_watch:poll_opts/2`

```cer
poll_opts(debounce_ms: u64, poll_interval_ms: u64): WatchOpts
```

返回显式轮询模式监听选项（适用于跨内核挂载的 Docker 卷、NFS、SMB 或 FUSE 网络盘）。

### `fs_watch:platform_info/0`

```cer
platform_info(): Result<String, String>
```

查询当前宿主平台的文件监听能力摘要，形如 `"os=linux,arch=x86_64,native=inotify,poll=supported"`。

### `fs_watch:is_native_supported/0`

```cer
is_native_supported(): bool
```

判断当前运行平台是否编译并支持操作系统原生内核文件事件后端。

### `fs_watch:open/0`

```cer
open(): Result<u64, String>
```

使用默认参数（`'auto'`、`100 ms` 防抖、`500 ms` 轮询回退与默认 `.git`/`.svn`/`.idea` 剪枝）打开监听器。

### `fs_watch:open_debounce/1`

```cer
open_debounce(debounce_ms: u64): Result<u64, String>
```

使用指定防抖窗口（毫秒）与默认 `'auto'` 模式及默认剪枝规则打开监听器。

### `fs_watch:open_with/1`

```cer
open_with(opts: WatchOpts): Result<u64, String>
```

使用完整自定义 `WatchOpts`（含模式、防抖、轮询间隔与过滤规则）打开监听器。

### `fs_watch:set_filter/2`

```cer
set_filter(handle: u64, filter: FilterOpts): Result<bool, String>
```

动态更新监听器的底层目录剪枝与文件过滤规则；若已注册监听目录，底层会自动对新增排除目录解除内核监听。

### `fs_watch:watch/3`

```cer
watch(handle: u64, path: String, recursive: bool): Result<bool, String>
```

添加目录或单文件监听路径；`recursive` 为 `true` 时按过滤规则剪枝递归监听子目录，为 `false` 时仅监听单层。

### `fs_watch:watch_recursive/2`

```cer
watch_recursive(handle: u64, path: String): Result<bool, String>
```

递归监听目录树（底层自动剪枝跳过 `exclude_dirs` 与隐藏目录，不为其分配内核 watch 句柄）。

### `fs_watch:watch_non_recursive/2`

```cer
watch_non_recursive(handle: u64, path: String): Result<bool, String>
```

单层非递归监听目录（仅监听该目录下的直接子文件，不深入任何子目录）。

### `fs_watch:unwatch/2`

```cer
unwatch(handle: u64, path: String): Result<bool, String>
```

取消对指定路径的监听。

### `fs_watch:recv/1`

```cer
recv(handle: u64): Result<Vec<WatchEvent>, String>
```

挂起等待下一批防抖合并后的文件变更事件（无空闲超时限制，零 C1M 调度器阻塞）。

### `fs_watch:recv_timeout/2`

```cer
recv_timeout(handle: u64, timeout_ms: u64): Result<Vec<WatchEvent>, String>
```

带毫秒超时的文件变更事件等待；超时未产生匹配事件时返回 `Err`。

### `fs_watch:backend/1`

```cer
backend(handle: u64): Result<String, String>
```

查询监听器当前实际生效的底层后端标识：
原生后端返回 `"inotify"` / `"fsevents"` / `"windows"` / `"kqueue"`；
轮询或自动回退时返回 `"poll"` / `"poll(env:CEL_FS_WATCH_POLL_MS)"` / `"poll(fallback:<reason>)"`。

### `fs_watch:is_fallback_poll/1`

```cer
is_fallback_poll(handle: u64): Result<bool, String>
```

判断当前监听器是否因环境变量或原生后端受限而处于 `PollWatcher` 降级轮询模式。

### `fs_watch:watched_count/1`

```cer
watched_count(handle: u64): Result<u64, String>
```

返回当前在操作系统内核或轮询器中实际挂载的底层目录/文件 watch 描述符数量（用于核验噪声目录剪枝与配额占用）。

### `fs_watch:inject_overflow/1`

```cer
inject_overflow(handle: u64): Result<bool, String>
```

向监听器注入一条合成 `'overflow'` 溢出事件（用于验证上层热更引擎的增量 `rescan` 自愈链路）。

### `fs_watch:close/1`

```cer
close(handle: u64): Result<bool, String>
```

立即关闭监听器并释放全部操作系统内核监听句柄，同时唤醒任何挂起中的 `recv`。
