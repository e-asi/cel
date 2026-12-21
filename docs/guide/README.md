# 快速开始与工程工具

## 从源码构建工具

在仓库根目录执行。Windows 使用 Rust 的 MSVC 工具链和可用的 MSVC 链接环境。Linux 使用 Rust 和系统链接器。Cel 默认使用内置 Cranelift JIT 执行（原 LLVM AOT 命令 `build`/`build-project`/`emit-llvm` 已退役，交付请使用 `cel compile`、`cel pack` 或 `cel escriptize`）。

```powershell
cargo build --locked -p cel -p cel-noded
$cel = (Resolve-Path target/debug/cel.exe).Path
& $cel --version
& $cel run examples/hello-stdout/main.cer
```

Linux 在同一目录执行 `target/debug/cel --version` 和 `target/debug/cel run examples/hello-stdout/main.cer`。用 `cargo build --release --locked -p cel -p cel-noded` 生成 Release 工具，产物位于 `target/release`。日常 JIT 执行使用程序内的 Cranelift。部署现成构建可参考[候选包说明](../deployment/Windows候选包.md)。

## 第一个项目

在可写目录里使用一个尚未存在的项目名。以下示例使用仓库根目录和 Windows PowerShell，前一步已将 `$cel` 设为绝对路径。

```powershell
& $cel new my_app
& $cel get-deps my_app --json
& $cel check my_app --json
& $cel run-project my_app main --json
& $cel compile my_app --json
& $cel pack my_app --json
& $cel run my_app/dist/my_app.cpl --json
& $cel escriptize my_app --json
& $cel run my_app/dist/my_app.cps --json
```

模板包含 `cel.config`、`src/main.cer` 和 `src/math.cer`。后者导出 `twice/1`，入口返回 42。受管运行把 42 放在语言结果中，进程成功时退出码为 0。打包交付（`.cpl` 便携包 / `.cps` 脚本包）详见[构建与部署](../deployment/README.md)。

## 项目布局与配置

| 项目 | 默认位置或值 | 行为 |
| --- | --- | --- |
| 配置 | `cel.config` | Erlang 风格的配置项，每个顶层项以点结尾。依次查找 `cel.config`、`ucell.config`、`rebar.config`，随后查找 `uMakefile`、`Emakefile`。新旧 Cel 配置同时存在会报冲突。 |
| 应用名、版本与入口 | `app`、`vsn`、`entry` | 默认应用名来自目录，版本为 `0.1.0`，入口模块为 `main`。模块名与入口函数 `main/0` 是两层概念。 |
| 源码 | `src_dirs` | 默认优先使用 `src/`，无该目录时使用根目录。跨模块调用由加载器链接。 |
| 模块输出 | `out_dir`，默认为 `cbin/` | `compile` 写可校验的 `.ccm`。项目 `check` 也使用此目录保存成功检查缓存。 |
| 交付输出 | `dist_dir`，默认为 `dist/` | 项目便携包（`.cpl`）和脚本包（`.cps`）的默认目录。 |
| 脚本名 | `escript_name` | 控制 `escriptize` 的默认产物名。省略时使用应用名。 |
| 依赖 | `deps` | 支持本地路径和 Git。Git 检出位于项目根的 `_build/deps/`，`cel.lock` 记录 URL 和提交。 |
| 原生扩展 | `nifs` | 声明受信任的原生库及本地工程目录，由项目运行路径处理。 |

```erlang
{app, demo}.
{vsn, "0.1.0"}.
{entry, main}.
{src_dirs, ["src"]}.
{out_dir, "cbin"}.
{dist_dir, "dist"}.
{escript_name, "demo"}.
{deps, [{local_lib, {path, "../local_lib"}}]}.
```

Git 依赖支持默认引用和指定 `branch`、`tag`、`rev`。日常构建应提交 `cel.lock` 并按锁定提交获取。用 `cel get-deps DIR --update` 显式刷新引用。路径依赖直接使用对应工作目录。项目检查、编译和打包会准备依赖，CI 需要为未缓存的 Git 依赖提供访问条件。完整字段和解析行为见[项目加载器](../../src/celc-project/src/config.rs)和[依赖获取](../../src/celc-project/src/deps.rs)。

## 日常操作

| 目的 | 命令 | 如何判断结果 |
| --- | --- | --- |
| 单独核对模块 | `cel check FILE.cer --json` | 看 `ok` 和 `diagnostics`。项目依赖走目录检查。 |
| 跑项目检查 | `cel check DIR --json` | 看 `checked`、`cached` 和模块诊断。可用 `--force` 重新检查。 |
| 运行并检查语言结果 | `cel run FILE.cer --json` | `result` 是语言返回值，`stdout` 是程序输出，`diagnostics` 是诊断。 |
| 快速试表达式 | `cel eval "21 * 2" --json` | 结果是最后一个表达式。 |
| 保留交互状态 | `cel shell` | 用 `help().` 查看会话指令，用 `quit().` 退出。 |
| 检查格式 | `cel fmt FILE.cer --check` | 内容有差异时返回非零。普通格式化把结果写到 stdout。 |
| 跑语言测试 | `cel test tests/stdlib --json` | 看 `passed`、`failed`、`filtered` 以及每项测试的后端与耗时；支持 `--no-io`、`--mailbox-capacity N` 及文件头内嵌 `//! test-args:` / `//! test-env:` 指令。 |

用 [CLI 全量手册](cli.md) 查询每个子命令的参数、输出和适用范围。需要运行网络服务时，从 [Actor 与服务开发](../services/README.md) 继续。
