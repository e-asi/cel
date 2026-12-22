# 签名热发布

此示例将常驻 Counter 从 Add(value) 升级到 Add(value+100)，保留已有 total 和 label，新增 added 字段采用默认值。升级在请求之间完成，不重新执行初始化 Handler。

本地 serve 现可追加 `--native-segments target/counter-native`，`:upgrade` 验签并预编译新原生模块后迁移状态，继续原生执行。原生节点附着仍属于后续 F4；长驻 HTTP 服务另见 [在线更新说明](../http-service/README.md)。

生产包使用部署者自己的密钥签名：

```powershell
cel bundle sign examples/signed-hot-update/package cel-bytecode-v2 E:/keys/publisher.seed publisher 7 E:/releases/counter-7.arb
cel serve examples/signed-hot-update/v1.cer --actor Counter --upgrade-bundle E:/releases/counter-7.arb --upgrade-trust publisher=E:/keys/publisher.pub --upgrade-entry counter --upgrade-min-counter 7
```

随后输入 session.txt 中的各行。Add(5) 返回 5；`:upgrade` 发布成功，counter 为 7、Schema 为 2；Add(7) 返回 112，Label() 仍为 kept；重复升级同一包被拒绝，Total() 仍为 112。

也可生成公开固定测试密钥签名的临时样例。此密钥只能用于本例：

```powershell
cargo run -p cel-eval --example signed_publication_fixture -- target/signed-update-demo
Get-Content examples/signed-hot-update/session.txt -Raw | target/debug/cel.exe serve examples/signed-hot-update/v1.cer --actor Counter --upgrade-bundle target/signed-update-demo/counter-7.arb --upgrade-trust fixture-only=target/signed-update-demo/fixture.pub --upgrade-entry counter
```

生成器不覆盖已有产物；再次运行时选择一个新输出目录。生产密钥不要使用此固定测试密钥。

远程服务采用相同参数，并显式配置公开 Handler：

```powershell
cel serve-node examples/signed-hot-update/v1.cer --actor Counter --export counter --export-handler Add --export-handler Total --export-handler Label --node beta@host-b --accept alpha@host-a --cookie-env CEL_CLUSTER_COOKIE --upgrade-bundle E:/releases/counter-next.arb --upgrade-trust publisher=E:/keys/publisher.pub --upgrade-entry counter --upgrade-min-counter 7 --check
```

`--check` 验签、编译、检查兼容性及公开集合，不读取 Cookie、不启动 VM/节点。运行时移除 `--check`，使用原有发现服务和节点部署流程；服务监视指定本地文件，内容改变后在请求间隙尝试一次。包可在启动后放入路径；缺失/损坏会输出失败回执并保留原服务，修正文件内容后再次尝试。部署时宜先写完整临时文件，再替换指定路径。

成功更新保持 Actor 地址、代际、owner、唤醒上下文和组成员关系，切换版本及目录。旧目录查找/请求被拒绝，接收线程已排队的旧请求在业务分派前也被拒绝，客户端应使用新契约重新查询。CER 常驻客户端可用新源码加 `serve --schema-version 2` 编译匹配的契约；Rust 客户端使用发布回执中的版本和目录。未实现客户端引用自动刷新。

后续已扩展到[多 Actor 与 factory 实例池](../group-hot-update/README.md)，并提供 --upgrade-spawn；本例继续展示单根入口。公开 Handler 集合仍须与签名描述一致。跨 VM/多入口/跨节点共同提交、持久防回滚日志、完整自动回退及跨版本挂起 PC 迁移仍待开发。旧请求先完成，升级不抢占等待中的业务回合。详见[发布接口与边界](../../docs/deployment/hot-update.md)。
