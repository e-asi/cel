# Cel Community Forum (`examples/cel-forum`)

参照 [Erlang Forums](https://erlangforums.com/) 社区治理范式构建的 **Cel 官方开发者论坛示例工程**。后端 **100% 由纯 Cel OTP 代码**实现（零外部数据库依赖），前端采用与 `examples/cel-website` 同源的 **零运行时第三方依赖 TypeScript + 原生 DOM/WebSocket**，支持在任意帖子内对 ```` ```cer ```` 代码块点击 **「▶ 在沙箱中运行」** 呼出 `--no-io` Cranelift JIT 隔离沙箱实时验证并一键引用回帖。

详细的系统架构、存储键编码、协议契约与安全边界见 [`docs/system-design/cel-forum-architecture.md`](../../docs/system-design/cel-forum-architecture.md)。

## 核心特性

1. **纯 Cel OTP 监督树与双层混合存储（零外部 DB）**
   - **`ForumSup` (`OneForOne`) + `LedgerServer` 单写者错误内核**：串行把关信任等级、幂等去重、追加 `std::disk_log` 事件日志（WAL）并同步落盘 `std::dets` 主表（全部存储 `{id, json_binary}` 二进制载荷，**零动态自定义 Atom 膨胀**）。
   - **9 张高并发内存共享表**：`std::ordered_set_table` 大端序翻转时间戳索引（`Latest` / 版块流 / `Unsolved` 问答流零排序 `O(log N + K)` 分页）、`std::bag_table` 标签与中英双语（ASCII 符号 + 中文二元词）倒排检索、`std::zset_table` 时间重力衰减热榜（`Hot` / `Top` / 解题贡献榜）、`std::ets` 原子浏览计数与 `std::cache_table` TTL 会话及滑动窗口限流。
2. **Erlang Forums 风格开发者工作流**
   - **六大专属版块**：官方公告与版本发布、问答与排障（支持 **✓ 采纳最佳答案**）、语言与标准库提案（`Idea -> DraftRfc -> FinalComment -> Implemented`）、生态库与作品展示、趣学指南与协作 Wiki、性能基准与站点反馈。
   - **信任等级自动晋升（`TL0 -> TL1 -> TL2 -> Admin`）**：新注册账号默认 `TL0`；阅读满 5 个话题、20 个楼层与 10 分钟后自动晋升 `TL1`，解锁社区协作 Wiki 编辑（附完整历史版本查看）与 RFC 提案发布。
3. **帖内 `.cer` 代码块一键沙箱验证**
   - 帖内所有 ```` ```cer ```` 代码块自动完成 Cel 语法着色并挂载 **「▶ 在沙箱中运行」** 按钮，由独立 `--no-io`、16 MiB 内存上限、2.8s Fuel 限额的 `runner.mjs` 进程池执行，支持修改复现并一键将跑通的代码引用到回复框。
4. **原生 WebSocket 实时推送 + 增量轮询无缝降级**
   - 基于 `std::ws` 与 `std::pg`（`'forum_bus'`）实现话题房间实时在场人数、正在输入状态与新帖/新楼层/点赞/采纳事件增量同步。

## 目录结构

```text
examples/cel-forum/
├── cel.config                      # 纯 Cel OTP 工程配置 (entry: main)
├── package.json                    # 前端编译、服务启动与 check-forum 门禁脚本
├── tsconfig.json                   # ES2022 + DOM 严格模式配置
├── serve.mjs                       # 联合启动纯 Cel 论坛节点与回环隔离沙箱进程池
├── runner.mjs                      # 严格 --no-io 帖内代码隔离沙箱执行器
├── scripts/
│   ├── build-frontend.mjs          # TS -> public/*.js 构建脚本 (兼容 tsc 与离线 Babel)
│   ├── playground-options.mjs      # 沙箱资源配额常量
│   └── check-forum.mjs             # 端到端全链路自动化验证门禁
├── src/
│   ├── domain.cer                  # codec 领域模型与事件协议定义
│   ├── key_codec.cer               # 大端序复合键编解码、热度衰减与双语分词器
│   ├── auth.cer                    # PBKDF2-HMAC-SHA256、恒定时间校验、会话与限流器
│   ├── table_owner.cer             # 9 张并发共享内存表生命周期管理
│   ├── seed_data.cer               # 六大版块预置可运行 .cer 种子帖
│   ├── ledger_server.cer           # 单写者持久化与内存索引同步内核
│   ├── query_engine.cer            # 无锁并发读路径查询与倒排检索引擎
│   ├── web_reply.cer               # HTTP/1.1 安全响应头、Cookie、ETag 与 Gzip 封装
│   ├── sandbox_proxy.cer           # 帖内沙箱限流与回环代理
│   ├── ws_gateway.cer              # std::ws + std::pg 实时房间推送网关
│   ├── routes.cer                  # 正面白名单静态资源服务与 18 个 /api/v1/* 控制器
│   ├── forum_sup.cer               # OneForOne OTP 监督者
│   └── main.cer                    # ForumNode、24 路 HttpAcceptor 与 12 路 WsWorker 入口
├── tests/
│   └── forum_core_test.cer         # 键序、鉴权限流、Wiki 晋升与冷重启恢复单测
├── frontend/                       # 零依赖 TypeScript 源码
└── public/                         # 静态 HTML/CSS 与编译产物 JS
```

## 快速启动与验证

```bash
# 1. 编译前端 TypeScript 到 public/*.js
node examples/cel-forum/scripts/build-frontend.mjs

# 2. 运行端到端全链路自动化门禁（编译 + 单测 + 沙箱 + REST/CSRF/限流/穿透拦截 + WebSocket）
CEL_BIN=./target/release/cel node examples/cel-forum/scripts/check-forum.mjs

# 3. 本地启动论坛（默认访问 http://127.0.0.1:4820）
CEL_BIN=./target/release/cel node examples/cel-forum/serve.mjs
```

本地首次启动会自动在 `examples/cel-forum/data/` 初始化创世数据与 6 篇带可运行 `.cer` 代码的精选话题；你既可以直接注册新账号体验 `TL0 -> TL1` 晋升与发帖互动，也可以在登录框点击 `@fred_otp (TL2)` 快捷填入本地演示账号体验完整协作能力。
