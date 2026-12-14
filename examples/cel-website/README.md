# Cel 语言官网

这是一个独立的 Cel 项目，按 `cel new cel_website` 的模板组织。首页介绍 Cel 的静态类型、Actor 消息模型及构建工具。主导航提供快速开始、语言文档、标准库参考、代码示例和趣学指南。每个页面都支持中英文切换，并保留当前章节或标准库模块。

## 本地启动

需要当前分支的 Cel 可执行文件及 Node.js 20 或更高版本。已编译的网页资源位于 `public/`，首次预览可直接使用。以下命令在仓库根目录执行。

```sh
cargo build --release --locked -p cel
node examples/cel-website/serve.mjs
```

打开[中文官网](http://127.0.0.1:4816/#/zh/)或[英文官网](http://127.0.0.1:4816/#/en/)。启动器优先使用 `CEL_BIN` 指定的可执行文件，其次优先选用 `target/release/cel`，再回退到 `target/debug/cel` 与 PATH 中的 `cel`。使用 Ctrl+C 停止。

## 后端工程

| 文件 | 用途 |
| --- | --- |
| [cel.config](cel.config) | 标准项目配置，声明应用 `cel_website`、入口 `main`、源码与产物目录。 |
| [src/main.cer](src/main.cer) | 启动 HTTP 监听器和连接处理 Actor，管理服务生命周期。 |
| [src/routes.cer](src/routes.cer) | 提供站点资源、健康检查和 API 路由。 |
| [src/playground.cer](src/playground.cer) | 校验提交的程序，使用标准库 HTTP 客户端请求执行并传回报告。 |
| [src/web_reply.cer](src/web_reply.cer) | 构造 HTTP 响应和 JSON 诊断。 |

后端通过 `stdlib/std/` 的公开模块接口读文件、收发 HTTP 及处理 JSON。在已将 `cel` 加入 PATH 的终端中，进入本目录后运行以下命令。

```sh
cel check .
cel compile .
cel pack .
```

标准 Cel 工具链将模块写入 `cbin/`，将后端便携包写入 `dist/cel_website.cpl`。分发站点时还需要 `public/` 里的静态资源。

## 前端开发

`frontend/` 保存 TypeScript 源码。`site.ts` 处理双语导航和官网页面，`guide.ts` 与 `guide-data.ts` 提供课程，`editor.ts` 管理右侧编辑器。标准库索引来自本分支的 `docs/api/`，可按模块名或导出名称搜索。

前端开发使用 Node.js 20.19.0 或更高版本。在本目录执行以下命令。项目锁定了 TypeScript 编译器版本，构建后的 JavaScript 写入 `public/`，由 Cel 提供给浏览器。

```sh
npm ci
npm run check
npm run build
npm start
```

浏览器按例子保存草稿。进入下一页、切换语言或收起面板时可继续使用当前草稿，刷新后恢复上次的代码和运行结果。在编辑器中按 Ctrl+Enter 运行，macOS 使用 ⌘+Enter。

## 标准库参考与试用

在[标准库参考](http://127.0.0.1:4816/#/zh/stdlib)中搜索模块或函数名。每个公开函数重载都有中英文说明、调用签名和完整的默认程序。以 [math:clamp/3](http://127.0.0.1:4816/#/zh/stdlib/math?symbol=math%3Aclamp%2F3) 为例，点击函数卡片上的编辑器按钮，或在卡片获得焦点时按 Alt+Enter，即可载入示例。默认程序将 108 限制在 0 到 100 之间，运行得到 100。把上限改为 120 再运行，就能看到结果变为 108。再次打开同一重载会恢复自己的草稿。

“可在线运行”的示例可直接在右侧提交。标有“需本机环境”的示例同样可以打开编辑，点击“下载 main.cer”即可保存当前修改，然后按该示例的环境说明在本机运行。

标准库源码中的 `///` 注释是中文说明的来源。更新接口或说明后，先从仓库根目录执行 `cel doc stdlib/std --out docs/api`。英文说明与按重载编写的默认程序位于本项目的 `scripts/` 下。在本项目目录更新站点并验证示例：

```sh
npm run api:sync
npm run build
npm run api:check
```

`api:check` 使用与编辑器相同的执行参数运行在线示例，并编译检查本地示例。开发时可通过 `npm run api:check -- math ets` 指定模块。

## 文档中心

打开[中文文档中心](http://127.0.0.1:4816/#/zh/docs)或[英文文档中心](http://127.0.0.1:4816/#/en/docs)，可以按标题、章节或主题查找资料。31 篇文章均提供双语导读和正文，包括请求预算的项目测试、Observer 故障诊断、服务停机、有界连接池、UCT 编码和工具链发行。阅读页切换语言时会定位到同一小节。页首链接提供中文原文。

在 `frontend/reading.ts` 和 `frontend/performance-reading.ts` 维护双语导读。`scripts/sync-docs.mjs` 列出收录的源文件，`docs/en/<文章键>.md` 保存官网英文正文，官网原创教程的中文源文件位于 `docs/zh/`。英文标题的层级和顺序应与原文一致，文档内相对链接按中文源文件所在目录解析。更新后，在本项目目录运行 `npm run docs:sync` 和 `npm run build`。同步命令验证两版章节和站内锚点，在 `public/articles/<语言>/` 中按篇生成正文和搜索目录。仓库文档的原文入口记录对应 Git 提交，官网原创教程另附本地中文 Markdown。本地预览和阅读无需连接 GitHub。

## 在线执行

`POST /api/run` 接收 JSON 对象，字段为 `mode` 和 `source`。模式可选 `program` 或 `snippet`，源码上限为 32 KiB。响应包含 Cel CLI 的 `ok`、`stdout`、`result` 和 `diagnostics`。例如下面的请求返回布尔值 `true` 并输出一行 `1250`。

```json
{"mode":"program","source":"main(): bool -> io:println_u64(1250), true."}
```

本地启动器另外在随机回环端口提供一个私有进程适配器。每次运行都使用新的临时工作目录，把源码通过标准输入交给 `cel run -` 或 `cel eval --stdin`。CLI 使用 `--no-io`、时间、输出及逻辑内存预算。适配器最多同时处理两个作业，并为编译和执行设置整体时限。

本地适配器面向本机预览，CLI 的逻辑内存预算不能限制整个编译器进程的内存。面向公网运行时，配置 `CEL_WEBSITE_RUNNER_URL` 指向部署方提供的隔离执行服务，用操作系统的进程、文件、网络和资源限制承载访客代码。站点以 HTTP POST 向该固定地址发送同一份 JSON，执行服务通过 HTTP 返回同一格式的报告。`CEL_WEBSITE_ADDRESS` 指定站点监听地址，默认值为 `127.0.0.1:4816`。

使用已有执行服务时，后端也可以直接由 Cel 启动。在本目录设置上述环境变量后执行如下命令。

```sh
cel run-project . main --service --allow-io --io-root public --allow-env CEL_WEBSITE_ADDRESS --allow-env CEL_WEBSITE_RUNNER_URL
```

趣学指南共 21 课。前 11 课完成一个任务调度服务，每课提供可运行练习、推演题和关联阅读。后 10 课可独立选学，覆盖常用语法、数据处理和 Actor 消息。快照恢复、TCP 服务、项目测试及打包的完整流程见对应章节中的本地命令和项目下载。
