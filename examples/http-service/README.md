# 1.0 参考 HTTP/JSON 服务

这是一份持续收口的固定参考服务。使用函数和 Actor 消息处理函数、request/receive 和隐式挂起；范围按 [1.0 冻结清单](../../docs/deployment/发布打包指南.md)，不继续扩展语法。

从解压的 Windows x64 候选包启动时，使用[候选包部署说明](../../docs/deployment/Windows候选包.md)。

    cargo build -p cel -p celc --locked --offline
    target/debug/cel.exe run examples/http-service/main.cer --allow-io --service --control-handler Server::Run --control-handler Worker::Run --request-timeout-ms 2000
    target/debug/cel.exe run examples/http-service/main.cer --allow-io --service --control-handler Server::Run --control-handler Worker::Run --request-timeout-ms 2000 --native-segments target/http-native

可在末尾加 -- target/my-service.conf 指定配置；默认读取本目录 service.conf。CLI 输出仍是执行结果中的捕获输出，就绪以 /health 确认。

服务模式可以持续运行。`main`、`Server::Run` 和 `Worker::Run` 管理监听和连接。`Records::Handle` 是独立业务请求，使用 `--request-timeout-ms` 设置期限，排队时间计入期限，子调用共享同一期限。HTTP 读头和正文使用 `service.request_ms` 的整请求期限，写回使用 `service.write_ms`。

如需限定整个进程的运行时长，可显式添加 `--timeout-ms`。未知或重复的控制 Handler 会在启动前报错。

Worker 池由 Server 按 transient / one_for_one 监督。运行时异常后，先关闭旧 Worker 的连接并排空 I/O 持有，再替换实例、恢复 Run；不重放旧连接或业务请求，Records 状态保留。每个 Worker 最多 10 秒内重启 8 次，整个组为 16 次；两秒内不能恢复或监督升级为 Server 失败时，服务进入停机。正常停机先 drain 监督，避免重建 Worker。Records 使用 Server::Run 的 scoped 生命周期，异常退出也能释放状态。

独立业务请求完成、失败、取消或到期后，运行时会清理未完成的同组子调用、仅属于该请求的 Ref 和请求中新建的 socket。长驻连接池应由控制流程创建并管理，转移 socket 控制权不会延长原请求的资源期。跨请求保留的业务数据放在 Records 的 Actor 状态中，只在单次请求中使用的值放在局部变量中。`receive` 等待超时后，调用方仍需用 `cancel_request` 取消未完成的请求。已经提交的业务副作用仍然生效。

捕获输出仍受整个服务的 --output-bytes 上限约束，不因请求重新补充，避免日志缓存在长期服务中无限增长。服务拥有的监督关系使用稳定的控制上下文，初始化有独立有限预算；在初始化中安装的监督子树在 ready 后继续存活，短请求中创建的监督关系则随请求终止清理。初始化成功后，提交的 Actor 状态与其 socket 不随初始化预算退休而被丢弃。

本地业务在线更新现已接通，见下节；持续日志、长期资源验收仍待收口。[预算记录](../../docs/services/actor.md)、[监督/重启/升级资源记录](../../docs/deployment/hot-update.md)。

## 长驻服务签名在线更新

沿用已有的 source bundle 和发布参数，没有新增 HTTP 管理接口。替换包目录包含：

    cel.toml                  name/version 清单
    metadata/spawn-entries.txt  签名源条目描述
    src/main.cer                本服务完整的新版本源码

条目描述内容：

    CEL-SOURCE-SPAWN-1
    http|src/main.cer|Server|1|Run|io|-

使用部署者自己的密钥与递增 counter 签名，再启动监听该包的服务：

    cel bundle sign PATH_TO_PACKAGE cel-bytecode-v2 E:/keys/publisher.seed publisher 2 E:/releases/http-next.arb
    cel run examples/http-service/main.cer --allow-io --service --control-handler Server::Run --control-handler Worker::Run --request-timeout-ms 2000 --upgrade-bundle E:/releases/http-next.arb --upgrade-trust publisher=E:/keys/publisher.pub --upgrade-entry http --upgrade-min-counter 2

追加 --native-segments target/http-native 即使用 LLVM 原生执行与在线更新。原有配置参数仍放在命令末尾的 -- 之后。发布包可在启动后放入；先写完整临时包，再替换监听路径。内容改变时尝试一次，验签、兼容性或编译失败保留当前服务，不对同一失败内容反复编译。单文件 run --service 支持此监听；run-project 暂不接该监听。初始化与启动配置不会重新执行。

本批安全切换边界是：main、Server::Run、Worker::Run 等控制执行计划必须完全一致且无 Actor 状态，运行时在其外部等待点暂停；Records 等业务 Actor 排空有限请求后迁移状态、统一换代码与原生模块，再恢复原等待。连接、半包、关联 Ref、预算和截止时间继续保留，不重放 I/O。控制流程本身或其依赖执行计划变动需要先排空/重启，检查阶段会明确拒绝，不能借此迁移任意变化的挂起 PC。业务签名与状态布局仍遵守现有兼容规则。

准备和原生编译发生在切换围栏之前。排空期限沿用 --grace-ms（默认 5000ms）；请求预算建议短于此期限。失败不切换，期限和预算不因更新重置；停机时撤销尚未提交的监听更新。旧等待只更换等价代码持有，保留关联身份，后续等待使用新代码；旧原生模块能卸载。

成功/失败回执是 stderr 上的 publication JSON 事件；--json 的最终执行结果仍在 stdout。--check 会验签、校验控制计划及原生能力，但不读服务配置、不监听、不生成原生产物。源码执行、签名更新仍按显式 --allow-io 的权限与文件根运行；包不会提高宿主权限。

有限检查可运行：

    node examples/http-service/online-update-check.cjs
    node examples/http-service/online-update-check.cjs --native
    node examples/http-service/online-update-check.cjs --native --tls

脚本在 target 创建临时包、配置与固定公开测试密钥，只用于检查，生产不要使用其密钥。验证记录保留、counter 重放拒绝、check-only、退出/端口释放；原生还检查旧 DLL 卸载与无回退，TLS 使用已有 CA 严格验证。[F3 开发记录](../../docs/deployment/hot-update.md)。

## 实时日志、等待与失败回合定位（F5）

在前述 run --service 命令加 `--service-status-ms 1000`，可在 stderr 查看 JSON 事件。默认关闭，范围 100..60000ms；--check 只验证配置、不输出事件。stdout 保留原有最终执行 JSON，原生工具链的普通诊断行仍可能出现在 stderr，按 JSON event 字段筛选即可。

事件包括 service_started / service_status / service_stopping / service_stopped，started 表示入口已提交，就绪检查使用 /health。状态显示 Actor/Handler、等待位置和逻辑调用栈、剩余期限、I/O、socket 和监督计数、等待与回复容量及当前代码 version/schema/release。诊断逐组件采样，遇到忙帧会直接标记为 busy。快照省略请求正文、捕获、状态值和 cookie，逻辑栈最多保留末尾 64 层。

同一开关还会实时转出显式 print：执行片退出/挂起后产生 service_log，含 actorId、actor、handlerId/handler、turnId、version/schema/release、sequence、offset、text。即使快照间隔为 60000ms，日志也在宿主循环转出，不等待该回合结束。offset 是同一回合原始 UTF-8 输出的字节偏移，单块最多 8192 字节，顺序拼接 text 可还原原始输出；不自动补换行。最终执行 JSON 的 stdout 继续保留原捕获内容，实时转出不再次扣输出额度，也不重置 --output-bytes 的有限上限。

运行失败产生 service_turn_failed，带同一回合身份、运行时错误、phase 和清理前的逻辑栈。phase=execute 表示执行失败，commit 表示状态提交失败，retire 表示取消/退出清理；admission 表示帧尚未创建，此时 turnId=null、栈为空。快照中的 turnId 可与日志/失败事件对应。栈包含同步 helper 和隐式挂起父函数，block/operation 定位到 MIR；原生 precision=native-checkpoint 表示 checkpoint 起点，continuation 是父调用续接位置，segment 是挂起段。它们不是精确源码表达式行列。

这些事件不改变 Result::Err 的业务含义；正常返回 Err 不自动当作 VM 崩溃。快照/失败栈不额外转储正文、状态或捕获；显式 print 的内容按应用意图输出。发布序号表示队列入队顺序，不声称跨 Actor 指令时钟一致。

事件队列最多 256 条，估算载荷预算 256KiB，日志计数上限 192，为失败保留空间。容量不足时优先保留失败，service_events_lost 报告丢失日志和失败数。事件只保存有界的文字和数字。在线更新后日志与失败事件携带实际执行版本，旧 DLL 可卸载。持续消费 stderr 以避免管道背压，写入失败后停用事件流，业务执行不因诊断写入失败而重试。

```powershell
node examples/http-service/status-check.cjs target/http-status-managed
node examples/http-service/status-check.cjs target/http-status-native --native
node examples/http-service/online-update-check.cjs --native --status
node examples/http-service/events-check.cjs target/http-events-managed
node examples/http-service/events-check.cjs target/http-events-native --native
node examples/http-service/online-update-check.cjs --native --status --events
```

[F5 首批记录](../../docs/guide/模块加载与Observer.md)、[实时输出与失败定位记录](../../docs/guide/模块加载与Observer.md)。后续已接通 serve-node 的同一诊断入口和下述部署闭环；原有远程请求回执保留，没有增加远程管理协议。

| 接口 | 行为 |
| --- | --- |
| GET / | 200 文本 |
| GET /health | 200 JSON，服务可接请求 |
| PUT /record | 保存一个 JSON 值并返回；坏 JSON/UTF-8 返回 400，保留旧值 |
| GET /record | 200 当前值；未保存时 404 |
| DELETE /record | 清空当前值 |
| GET /stats | 已处理业务请求数和有无记录 |
| POST /echo | 回显 Binary，支持 Content-Length 和 chunked |
| POST /shutdown | 响应写回后请求停机，停止接入并排空 |
| 方法不匹配 / 未知路径 | 405 / 404 |

示例：

    curl.exe --noproxy '*' -i http://127.0.0.1:4050/health
    curl.exe --noproxy '*' -i -X PUT -H 'Content-Type: application/json' --data-binary '{"name":"demo","count":3}' http://127.0.0.1:4050/record
    curl.exe --noproxy '*' -i http://127.0.0.1:4050/record
    curl.exe --noproxy '*' -i -X POST http://127.0.0.1:4050/shutdown

## 明确的容量与期限

配置 [service] 中 workers 默认 2，范围 1..8；request_ms 默认 5000，范围 1..60000；write_ms 默认 1000，范围 1..5000。非法配置在监听前给出诊断并非零退出。

每个 Worker 一次处理一个连接。每个请求共用截止时间，读取后续块不会重置期限；空闲连接到期后释放 Worker。请求头、分块正文与 trailer 受配置化的 HTTP 元数据与正文预算约束。业务只保留一个有界 JSON 记录。

正常连接可复用、可流水线请求。坏帧、超额、禁止的 trailer、显式 Connection:close 和默认 HTTP/1.0 会关闭连接，响应给出明确的 close。Expect 暂不支持，立即 417 并关闭。操作超时会关闭流，可能只有 EOF/Reset，不伪造一个可安全复用的 408 响应。超时或断连不能撤销已经提交的业务副作用。

## TLS 与停机

server.tls=true 时使用 server.cert/server.key 指定的 PEM 文件，句柄和服务代码相同。tls/ 是已有的本地测试 CA/证书。停机感知读取包括请求头、块和固定长度正文；写回有短期限，停机不会强行截断正在写回的响应。

固定参考服务的有限检查：

    node examples/http-service/freeze-check.cjs
    node examples/http-service/service-lifetime-check.cjs target/frozen-service-f2-check

脚本使用临时配置和动态端口，不改默认配置；覆盖服务模式下受管/原生明文、受管/原生 TLS、非法配置、check-only。TLS 严格验证现有 CA，原生检查 executions>0、fallback=false。lifetime 脚本只检查两后端空闲超过默认 30 秒后仍可接入并正常停机。不是性能基准、长时间稳定性验收或全量测试。[F1 记录](../../docs/services/network.md)。

原有 smoke.cjs、smoke-tls.cjs 保留作历史兼容检查，其中 TLS 旧脚本会临时修改默认配置。HTTP/2/3、通用 Web 框架、持久化恢复不在冻结范围。F3 本地更新与下述 F4 原生节点组合已接通，长期/跨机验收仍归 F6。

## TCP 节点与原生服务拆分（F4）

继续使用同一份 main.cer。records.node 为空时运行本地 Records；配置为节点名时，每个 HTTP 请求先 remote 查询，再 remote_request/receive。Worker 池、HTTP 分帧和监督模型保持一致。节点依然使用现有 TCP、握手 cookie、credit 和重连，不增加语法或 HTTP 管理协议。

三个终端使用同一个 cookie 环境变量（由部署者设置，不写入配置文件）：

```powershell
# 发现进程
target/debug/cel-noded.exe --listen 127.0.0.1:45369

# Records 后端；main.cer 的 main 不会在 serve-node 中执行
target/debug/cel.exe serve-node examples/http-service/main.cer --actor Records --export records --export-handler Handle --node beta@127.0.0.1 --accept alpha@127.0.0.1 --cookie-env CEL_NODE_COOKIE --native-segments target/http-records-native

# HTTP 前端；target/http-remote.conf 使用下述配置
target/debug/cel.exe run examples/http-service/main.cer --allow-io --service --control-handler Server::Run --control-handler Worker::Run --request-timeout-ms 2000 --node alpha@127.0.0.1 --connect beta@127.0.0.1 --cookie-env CEL_NODE_COOKIE --native-segments target/http-front-native -- target/http-remote.conf
```

前端配置：

```ini
[server]
host=127.0.0.1
port=4050
[service]
workers=2
request_ms=5000
write_ms=1000
[records]
node=beta@127.0.0.1
export=records
```

移除两端 --native-segments 即为受管路径。--service 或 --allow-io 允许编译可选远程分支，但只有显式 --node 会读取 cookie、登记和建立节点连接。未配置节点却启用远程 Records 时返回 503，不会自动打开传输。

断连、查询失败、契约不匹配、远程执行失败/到期返回 503 并关闭该 HTTP 连接，Worker 和监听继续存活。重连后重新查询 RemoteRef，保留仍在运行的后端状态；旧连接的 Ref、monitor 和回执不转移到新连接，不重放业务请求。503/超时不表示已提交的业务副作用回滚，业务重试需自行考虑幂等。POST /shutdown 在本地写回并停机，后端不可达/契约不匹配也可用。

控制帧发起的远程请求有 --request-timeout-ms 的有限业务预算，普通业务子调用保留父预算和绝对期限。查询也受该上限约束；HTTP 的 receive 使用剩余请求期限，失败/超时显式取消。查询本身隐式挂起，其上限单独受节点业务预算限制，因此极晚才发起的查询可能越过 HTTP 读体期限；不会重置后续 receive 的期限。

原生 serve-node 沿用现有签名发布监听。包描述选择 `records|src/main.cer|Records|1|Handle|no-io|-`，按前文签名命令生成包，将 --upgrade-bundle/--upgrade-trust/--upgrade-entry records 加到后端命令。验签、兼容性、权限、原生编译、状态迁移全部准备完成后才切换导出目录。失败保留旧版本，counter 重放拒绝，旧模块能卸载。

客户端采用精确版本/目录匹配。后端升到 schema 2 后，旧前端返回 503；使用匹配的新源码与 `run --schema-version 2` 启动前端后恢复访问，Records 状态保留。这个流程允许明确的版本不匹配窗口，不声称滚动部署全程无中断。节点前端不能使用本地 run --service 的签名监听来绕过导出协调，CLI 会明确拒绝；本批没有扩展集群发布平台。

Fn/闭包、ActorRef/Ref 等本地能力（包括嵌套值与 Heap 内的值）不能跨节点。远程 JSON 服务传输 String/Binary，后端解析并保存 Json。定向检查复用 remote-ref 示例核对 Vec/Map/struct 的原生传输。

有限功能检查（动态回环端口，公开固定测试 cookie/签名密钥，只用于检查）：

```powershell
cargo build -p cel -p cel-noded --locked --offline
node examples/http-service/node-check.cjs
node examples/http-service/node-check.cjs --managed
```

覆盖同一 HTTP 服务、断连/重连、credit=2、原生导出更新/旧契约拒绝/匹配版本重新导入、超时错误发布、取消回复隔离、monitor DOWN、旧 RemoteRef 拒绝和 check-only 无凭据/产物；保留日志到 target/http-node-*。原生检查 executions>0/fallback=false 与旧 DLL 卸载。不包含性能、全量、Linux 或跨机器验收。详见 [F4 记录](../../docs/architecture/io-distribution.md)。

## 部署与节点排错闭环（F5）

本节沿用上面的回环配置和三个进程：发现进程、Records 后端、HTTP 前端。两端由部署者配置同一个 CEL_NODE_COOKIE 环境变量，不把值写入参数或服务配置。先启动发现，再启动后端与前端；后端可能等待前端握手，成功登记不等于服务已就绪。

先静态检查后端，再启动。--check 会报告所选 Actor 的 contract.actorType / schemaVersion / directory；不读取 cookie、不监听、不启动标准输入线程或信号回调，也不生成原生产物：

```powershell
target/debug/cel.exe serve-node examples/http-service/main.cer --actor Records --export records --export-handler Handle --node beta@127.0.0.1 --accept alpha@127.0.0.1 --cookie-env CEL_NODE_COOKIE --service-status-ms 1000 --control-stdin --grace-ms 3000 --native-segments target/http-records-native --check

# 后端：同一命令移除 --check
target/debug/cel.exe serve-node examples/http-service/main.cer --actor Records --export records --export-handler Handle --node beta@127.0.0.1 --accept alpha@127.0.0.1 --cookie-env CEL_NODE_COOKIE --service-status-ms 1000 --control-stdin --grace-ms 3000 --native-segments target/http-records-native

# 前端：配置文件内容见上一节
target/debug/cel.exe run examples/http-service/main.cer --allow-io --service --control-handler Server::Run --control-handler Worker::Run --request-timeout-ms 2000 --node alpha@127.0.0.1 --connect beta@127.0.0.1 --cookie-env CEL_NODE_COOKIE --service-status-ms 1000 --native-segments target/http-front-native -- target/http-remote.conf
```

后端 stdout 的 ready 表示握手、导出与 Actor 附着完成；前端仍以 GET /health 的 200 为就绪条件。stderr 的 service_started 只表示 VM/入口已提交。静态 checked 不执行服务配置读取或业务初始化。

两端 --service-status-ms 都可输出 node_status：发现登记/恢复、实际监听与公布地址、对端实例代际与连接 ID、断开原因、重连计数/下次重试、请求/回复 credit、reactor 占用与导出契约目录。Actor 快照同时包含 directory，便于比较前端 Records 预期与后端 exports 的指纹。version 是代码版本/发布 counter，schemaVersion 是契约版本；directory 是类型契约指纹，不是业务代码摘要。未签名源码的 release 为零值，不代表代码内容一致。

发现记录可以用已有命令独立确认：

```powershell
target/debug/cel.exe node names 127.0.0.1:45369
target/debug/cel.exe node lookup 127.0.0.1:45369 beta@127.0.0.1
```

启用 --control-stdin 的后端终端可输入 :info，stdout 返回一份 service_status 和 node_status；它只读状态，不执行 CER。:info 在宿主下一次处理控制队列时响应；查看长请求中的实时状态应启用周期诊断。输入 :stop（或 :quit）会直接通知共享停机上下文，忙请求也能看到；同名命令也可由管理该进程的父程序写入 stdin。该通道默认关闭，最多排队 16 条命令，溢出报告 control_commands_lost；未知命令不回显原文。过长/非法 UTF-8 输入会停用控制读取，EOF 只结束读取，不退出服务。

正常停机先拒绝后续新请求/发布，让已接入工作在 --grace-ms 内完成，再退役 Actor、撤销导出、刷出终态通知、关闭节点与发现租约。stdout 输出 draining / closed，正常排空退出码为 0。超期会取消请求组，回执明确失败，closed.reason=shutdown_timeout，退出码为 1；不重放旧请求，不把取消伪装成成功。来不及写回的请求不承诺副作用回滚。

Windows 就绪后的 Ctrl+C / Ctrl+Break 也接入同一共享停机上下文。排空期限是协作式边界；握手遵循 --node-timeout-ms，外部编译与不可取消系统调用遵循各自界限。Stop-Process、控制台关闭等强制终止不提供排空保证。普通 run 的语法和 request/receive 模型没有变化。

前端用 POST /shutdown 停机；这是本地控制，后端不可达时也可用。后端关闭后可重新 lookup 确认登记已撤销。进程重启使用新的 incarnation，前端重连后重新解析导出；普通断连可保留仍在运行的后端状态，进程重启不承诺业务持久化恢复。

| 现象/字段 | 排查方向 |
| --- | --- |
| E_NODE_START 指出缺失环境变量 | 按错误中的节点、对端、发现地址和变量名核对部署环境；不需要打印 cookie 值 |
| Unauthorized / authentication_failed | 核对两端握手 cookie 与节点身份；该错误不表示业务已执行 |
| registration.registered=false，peer.connected=true | 发现租约故障；现有业务连接可以继续，观察登记 recoveries 和 lastError |
| peer.connected=false | 看 reason / retryError / retryInMs / reconnects，区分传输丢失、心跳或身份问题 |
| 已连接但 sendFrames/replyFrames 为 0 | 先看流控与 Handler 等待栈；零 credit 可以是正常背压 |
| schema 相同但 directory 不同 | 类型布局/契约不同，比较前端 Actor 指纹和后端 exports；使用匹配源码重新部署 |
| shutdown_timeout / 非零退出 | 在途工作未在期限内结束；结合 service_turn_failed 的回合 ID、逻辑栈与 closed 原因定位 |

诊断使用只读观测，采样不发请求、不重连、不消费节点事件，也不保留节点租约/连接资源；关闭后可继续读取元数据，不会阻止端点释放。stderr 仍需持续消费，原生编译诊断可能混入普通文本行，按 JSON 的 event 字段筛选。

定向部署检查：

```powershell
node examples/http-service/deployment-check.cjs
node examples/http-service/deployment-check.cjs --native
```

脚本只在 target 生成固定服务夹具、公开测试 cookie 和动态回环端口，覆盖发现重启/连接重建、契约指纹、忙请求正常/超时排空、节点重启重新导入、EOF、登记撤销及端口释放。错误 cookie 握手负例只在受管场景执行，协议层相同；原生不重复该负例。没有性能基准、全量或跨机/Linux 验收。[F5 部署与节点排错记录](../../docs/deployment/README.md)。


## F6 Windows 集中验收

先构建宿主，然后执行固定服务的完整组合（不是性能基准）：

```powershell
cargo build -p cel -p cel-noded --locked --offline
node examples/http-service/acceptance-check.cjs target/f6-service-debug
cargo build -p cel -p cel-noded --release --locked --offline
$env:CEL_TEST_BINARY=(Resolve-Path target/release/cel.exe).Path
$env:CEL_TEST_NODED=(Resolve-Path target/release/cel-noded.exe).Path
node examples/http-service/acceptance-check.cjs target/f6-service-release
```

脚本串行运行 15 组场景，包括 TCP/TLS、空闲后接入、日志/失败定位、连续 4 次签名更新、双节点重连/契约切换、发现恢复和停机。每组保存 stdout/stderr，汇总保留退出码和耗时；失败不会省略后续场景。原生段仍使用现有构建器的运行库配置，release 宿主不意味着所有生成段都使用独立 release ABI。

`resource-check.cjs` 让 Records 为每次请求创建一张有界的 `std::table`，写入并读回 HTTP 方法，再关闭表并确认旧句柄读取失败。只有这些检查通过，请求计数才加一。脚本用 `/stats` 对照实际发送的请求数，比较空闲时的 Actor、Ref、socket 和到期索引，并验证停机后端口可重新绑定。每个后端默认运行 60 秒，环境变量 `CEL_RESOURCE_SECONDS` 可设为 10 到 3600。

```powershell
node examples/http-service/resource-check.cjs target/http-resource-managed
node examples/http-service/resource-check.cjs target/http-resource-native --native
```

所有脚本支持 CEL_TEST_BINARY / CEL_TEST_NODED 覆盖宿主路径，未设置时保持 target/debug 默认值。单独复现连续更新可运行 online-update-check.cjs --native --status --events --revisions 4。工作区回归和严格 Clippy 仍须单独运行并记录；服务矩阵通过不代表整个发布门禁通过。


## Windows 长驻资源与连续更新

`soak-check.cjs` 在第一次请求时把版本标记写入 Records 的 `String` 字段，并为每次请求创建一个局部字符串。在签名热更新前后，`/health` 同时返回当前代码版本、首次写入的标记和本次请求的字符串。脚本使用两个 HTTP Worker 和两个 VM 调度线程，按固定间隔发送请求，穿插坏 JSON、半包断连、断言失败和请求超时，并分别记录服务状态和 Windows 进程采样。

```powershell
cargo build -p cel -p cel-value-runtime --release --locked --offline
$env:CEL_TEST_BINARY=(Resolve-Path target/release/cel.exe).Path
$env:CEL_VALUE_RUNTIME_LIBRARY=(Resolve-Path target/release/cel_value_runtime.lib).Path
node examples/http-service/soak-check.cjs --seconds 1800 --warmup-seconds 120 --sample-seconds 30 --updates 8
node examples/http-service/soak-check.cjs --native --seconds 1800 --warmup-seconds 120 --sample-seconds 30 --updates 8
```

两种后端使用独立目录和动态端口。快速检查可使用 `--seconds 60 --warmup-seconds 5 --sample-seconds 10 --updates 2`。短探针也执行私有内存、句柄和线程的基线检查。持续内存趋势需要至少 10 分钟和足够的尾段样本。每次采样使用独立的 PowerShell 进程读取目标 PID 的 PrivateMemorySize64、WorkingSet64、HandleCount、Threads 和 native 目录中已加载的模块，随后释放进程对象。

判定阈值在运行前写入 run.json：预热后私有提交内存增长不超过 32 MiB、句柄不超过基线 +8、线程不超过基线 +2；后 40% 样本前后段中位数增长不超过 8 MiB，线性斜率不超过 512 KiB/分钟。工作集只记录，不以其波动判断泄漏。半小时结果仅适用于该工作量、后端和时长，不替代小时/天级验收。

本次 Windows 发布版复验中，LLVM 原生服务在第一次签名更新后有两次超过私有内存门槛。预热 5 秒和 120 秒的两次运行分别比基线高 32.16 MiB 和 32.35 MiB。另一次预热 120 秒、开启 `--observe-memory` 的运行完成了两次更新和停机，全部 18 个样本均在阈值内。复现时可以用 `samples.jsonl` 对照同一进程在更新前后的空闲样本。

每次采样先等业务请求结束，再检查空闲时的 Actor、Ref、socket 和监听 I/O 预留量。每次签名更新后，脚本核对 Records 的 Actor ID、首次写入的标记、先前保存的记录和迁移字段。原生模式还检查旧模块是否卸载。最后验证重放的包被拒绝，停机后等待与到期索引清空，端口可重新绑定。`samples.jsonl` 保存进程与服务状态，`stderr.log` 保存事件，结果写入 `summary.json`，中途失败写入 `failure.json`。

原生小时级更新/不更新对照可在两个终端分别运行：

```powershell
node examples/http-service/soak-check.cjs --native --seconds 3600 --warmup-seconds 120 --sample-seconds 30 --updates 0 --stable-schema --prime-watch --observe-memory
node examples/http-service/soak-check.cjs --native --seconds 3600 --warmup-seconds 120 --sample-seconds 30 --updates 16 --stable-schema --prime-watch --observe-memory
```

两组使用相同 CEL_TEST_BINARY。--stable-schema 从初始版本就加入迁移字段，使两组初始源码及状态布局相同；--prime-watch 让零更新组也持续读取同样大小的签名包。--observe-memory 保留超界样本直至结束，但不改变阈值：有内存违规时 summary.ok=false，脚本仍以非零退出；functionalOk 只表示业务、更新和清理检查完成。硬内存上限、句柄、线程和资源身份异常仍立即失败。时长从服务就绪后开始，原生编译准备时间另计。

区分活对象与分配器保留页时，可单独构建 cargo build -p cel-eval --example memory_watch --release --locked --offline，将 CEL_TEST_BINARY 指向该诊断宿主，并用 CEL_TEST_SIGNER 指向正常 cel.exe。它沿用正式 RuntimeAllocator，额外输出 host-rust-layouts 存活布局字节和块数，检查点在业务静止后等待新分配快照。统计不覆盖原生 DLL 内部的 C 分配、模块映射或分配器缓存，不能作为进程总堆字节。诊断宿主有计数开销，不用于性能比较；正式小时级对照使用正常宿主。

诊断宿主还可通过 CEL_MEMORY_RECLAIM_FILE 指向独立实验标记文件，写入 windows 后请求 Windows LFH 空闲资源回收，写入 mimalloc 后请求编译主线程执行一次 mi_collect(true)。仅当文件内容改变时触发；这是定位空闲页保留的实验开关，不属于正式宿主的回收策略，也不应在正在记录基线的对照进程中启用。

继续追踪 DLL 内部分配时，使用默认关闭的 native-memory-audit feature 和独立静态运行库：

```powershell
cargo build -p cel-value-audit --locked --offline --target-dir target/native-audit-runtime
cargo build -p cel-eval --example memory_watch --features native-memory-audit --release --locked --offline --target-dir target/native-audit-host
$env:CEL_VALUE_RUNTIME_LIBRARY=(Resolve-Path target/native-audit-runtime/debug/cel_value_audit.lib).Path
$env:CEL_TEST_BINARY=(Resolve-Path target/native-audit-host/release/examples/memory_watch.exe).Path
$env:CEL_TEST_SIGNER=(Resolve-Path target/release/cel.exe).Path
node examples/http-service/soak-check.cjs --native --seconds 900 --warmup-seconds 60 --sample-seconds 30 --updates 16 --stable-schema --prime-watch --observe-memory --audit-native
```

cel-value-audit 仅用来链接诊断 DLL：它为 DLL 内部 Rust 分配沿用 System 分配器，额外追踪布局；宿主仍用原来的 RuntimeAllocator。共享观察回调同时追踪原生 C 缓冲区的创建与跨 DLL/宿主释放，按分配来源版本归账，旧 DLL 卸载后仍未释放的块不会从记录中消失。--audit-native 要求实际观测到 C 与 DLL Rust 分配，空闲时 C 缓冲归零、卸载版本存活字节归零、分配/释放和调用作用域配对；停机还要求最后版本卸载、所有追踪块归零。--observe-memory 下旧 DLL 泄漏会继续记录直至结束，最终仍返回失败。

native_allocation_stopped 是诊断宿主在 cli::run 返回后的最后账本；正式宿主不输出此事件。64 字节 DLL Rust 分配附带有限数量的栈地址用于本轮 TLS 定位，可设置 CEL_NATIVE_AUDIT_PDB=1 生成诊断符号，再结合 samples.jsonl 的 nativeModuleMappings 离线解析。它不属于正式发布配置。CEL_MEMORY_WINDOWS_HEAP=1 可只读统计本进程及 CRT 的永久堆，堆锁期间不分配内存，不遍历可能被第三方销毁的私有堆；该调试操作会短暂阻塞分配，不用于性能比较。所有上述追踪均不改变正式默认构建，也不覆盖 OS 加载器及 CRT 自身未经过这些分配入口的内部对象。
