# 签名远程创建

[接口、权限及生命周期](../../docs/architecture/io-distribution.md)。CELRPC05；节点继续 Cookie 明文 TCP。下面 CER 多进程命令供后续集中调试，本批做了等价入口静态检查和进程内定向执行，没有启动这些服务。

package 是可签名资源目录；worker 有 Init，plain 使用相同 Actor 的初始状态。Init 不对业务公开。controller 提供 Launch、Plain、Discover 和 StopAll，保存 RemoteRef 并使用进程组。两端 Worker 完整契约必须相同。

使用部署者自己的 Ed25519 私钥/公钥；不要把私钥放进待签名 package。工具接受 raw32 或 hex64 key 文件。输出路径必须尚不存在：

```powershell
cel bundle sign examples/remote-spawn/package cel-bytecode-v2 E:/keys/release.seed release-2026 7 E:/releases/workers-7.arb
cel bundle verify E:/releases/workers-7.arb release-2026 E:/keys/release.pub 7
```

记录 verify 输出的 content root；下文将 RELEASE 替换成该 64 位十六进制字符串。签名 counter 下限由部署配置维护。

先做无网络静态检查，Cookie 环境变量可保持未设置：

```powershell
cel serve-node examples/remote-spawn/factory.cer --actor Factory --export factory --export-handler Health --node beta@host-b --accept alpha@host-a --cookie-env CEL_CLUSTER_COOKIE --spawn-bundle E:/releases/workers-7.arb --spawn-trust release-2026=E:/keys/release.pub --spawn-allow worker --spawn-allow plain --spawn-min-counter 7 --spawn-capacity 48 --check
cel serve examples/remote-spawn/controller.cer --actor Controller --node alpha@host-a --connect beta@host-b --cookie-env CEL_CLUSTER_COOKIE --check --request 'Launch("beta@host-b","RELEASE",10)' --request 'Plain("beta@host-b","RELEASE")' --request 'Discover("beta@host-b")' --request 'StopAll()'
```

同机三个终端调试；在两个业务终端各自预先配置相同的 CEL_CLUSTER_COOKIE：

```powershell
# 终端 1
cel-noded --listen 127.0.0.1:45369
# 终端 2：移除上面 factory 检查命令末尾的 --check 即可
# 终端 3
cel serve examples/remote-spawn/controller.cer --actor Controller --node alpha@host-a --connect beta@host-b --cookie-env CEL_CLUSTER_COOKIE
Launch("beta@host-b","RELEASE",10)
Plain("beta@host-b","RELEASE")
Discover("beta@host-b")
StopAll()
```

预期 Launch 得到 Ok(Some(17))。Discover 查询只读默认组 `$spawn:worker` 和 `$spawn:plain`，恢复两个入口的活实例并替换本地保存的引用集合。新客户端或重连后应重新查组取得当前 session 的引用。创建方断开不会自动停止实例，StopAll 只停止当前保存集合，factory/节点关闭会停止全部实例。

跨机监听/通告/发现配置沿用 [LAN 示例](../remote-ref/lan.md)。这里的组是单个成员所属节点的注册表，不能当作已实现 Erlang pg gossip；签名包在接收端预安装，网络不上传代码。

rejected 中分别演示错误初始化返回类型、本地引用误作远程引用，以及把 ActorRef 当初始化 wire 参数。
