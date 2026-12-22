# cel Windows x64 发行包与候选包使用说明

解压 `cel-<version>-windows-x64.zip` 后进入包含 `cel.exe` 的目录。包内提供统一工具链与受管 VM 运行时 `cel.exe`（已内嵌标准库）、本地分布式节点发现守护进程 `cel-noded.exe`、供 IDE/LSP 跳转查阅的 `stdlib/` 源码副本以及 `examples/http-service` 参考服务。

- `BUILD-INFO.json`：记录版本、Target Triple、Rust 编译器版本及 `Cargo.lock` SHA-256 摘要。
- `SHA256SUMS.txt`：记录包内全部文件的 SHA-256 校验值。
- `THIRD-PARTY-NOTICES.txt` 与 `licenses/`：第三方开源依赖及工具链许可证声明。

> **历史残留提示**：若旧候选包或过渡构建脚本产出的 `lib/` 目录中仍含 `cel_value_runtime.lib`，该文件属于已退役 LLVM AOT（`cel build`）的历史遗留静态库，运行时 `cel.exe` 完全不依赖它，部署生产服务时无需携带。详见 [打包、分发与构建产物系统设计](../system-design/packaging-and-distribution-architecture.md)。

## 一、Windows 目标机运行依赖

`cel.exe` 与 `cel-noded.exe` 仅依赖 Windows x64 系统库与 Microsoft Visual C++ 运行库（无需安装 Rust、LLVM Clang 或 Windows SDK）。若裸机缺少 `VCRUNTIME140.dll` 或 `VCRUNTIME140_1.dll`，请安装 Microsoft 官方 x64 Visual C++ Redistributable：[Microsoft 下载说明](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist)。

## 二、快速验证内置参考 HTTP 服务

在解压目录打开 PowerShell 启动受管长驻服务：

```powershell
.\cel.exe run examples/http-service/main.cer --service --control-handler Server::Run --control-handler Worker::Run --request-timeout-ms 2000 --service-status-ms 1000
```

在另一个终端检查健康状态并请求优雅停机：

```powershell
Invoke-RestMethod http://127.0.0.1:4050/health
Invoke-RestMethod -Method Post http://127.0.0.1:4050/shutdown
```

默认监听 `127.0.0.1:4050`；端口冲突时可修改 `examples/http-service/service.conf` 中的 `server.port`。服务以 `/health` 返回成功作为就绪标志。

## 三、打包与交付业务项目

原依赖外部 `clang` 与 MSVC 链接器的 `cel.exe build` / `build-project` 同步 AOT 命令及 `--native-segments` 选项已退役；Windows 业务项目统一通过内置 Cranelift JIT 受管运行与打包交付：

```powershell
# 1. 全项目类型检查与增量模块构建（产出 cbin/*.ccm）
.\cel.exe check MY_PROJECT --force --json
.\cel.exe compile MY_PROJECT --deterministic

# 2. 打包为单文件便携包（dist/<app>.cpl）或带 .cmd 启动器的可执行脚本包（dist/<app>.cps）
.\cel.exe pack MY_PROJECT
.\cel.exe escriptize MY_PROJECT

# 3. 在目标机使用 cel.exe 直接运行单文件包
.\cel.exe run MY_PROJECT\dist\my_app.cpl
```

若服务需要防篡改准入或在线不停机保留内存状态热更新，使用 `.\cel.exe release MY_PROJECT --key KEY_FILE` 生成 Ed25519 签名的 `.cpr` 发布包，配合 `--upgrade-bundle` 或 `cel.exe publish` 提交升级，详见 [签名发布与热更新](hot-update.md)。

## 四、工具链版本升级与回滚

升级 `cel.exe` 本身时，将新版本 ZIP 解压到新版本独立目录，迁入业务配置、数据目录路径与签名信任公钥，排空旧进程流量并优雅停机后从新目录启动进程，通过 `/health` 确认服务恢复；若新进程启动检查失败，直接切回原目录启动旧版二进制即可。
