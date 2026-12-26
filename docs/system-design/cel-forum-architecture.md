# Cel 官方社区论坛（`examples/cel-forum`）全栈自举系统架构设计 `[目标架构规范]`

> **代码与运行时基线**：`next_perf` @ `bae3ebaf`（零编译器 `.rs` 与 `stdlib/std/*.cer` 侵入，100% 基于现役标准库与 `examples/cel-website` 同源工具链构建）  
> **对标与超越蓝本**：[Erlang Forums](https://erlangforums.com/)（信息架构、信任等级、问答闭环、提案/发布规范） $\times$ `examples/cel-website`（纯 Cel HTTP/1.1+2+3 网关、零依赖 TypeScript 前端、`CelCode` 着色与 `CelEditor` 在线 JIT 沙箱）  
> **目标落盘路径**：`examples/cel-forum/`  
> **核心工程目标**：不依赖任何外部数据库或缓存中间件（零 PostgreSQL、零 Redis、零 Ruby/Python/Node 业务层），仅凭单一 `cel` 运行时（`http1`/`http2`/`http3`、`ws`、`GenServer`、`supervisor`、`pg`、`ets`/`ordered_set_table`/`bag_table`/`zset_table`/`cache_table`、`disk_log`、`dets`、`codec`、`crypto`）与零运行时依赖的 TypeScript 单页前端，构建一座亚毫秒级响应、支持**帖内 `.cer` 代码块一键沙箱试跑**与**实时在线在场感知**的编程语言官方社区论坛。

## 一、设计背景、Erlang Forums 取舍矩阵与总体定位

### 1.1 为什么用 Cel 自举官方社区论坛？

对编程语言生态而言，官方论坛既是开发者问答、RFC 演进提案、版本发布公告与第三方库展示的中枢，也是检验语言标准库成色的终极试金石。[Erlang Forums](https://erlangforums.com/) 自 2021 年替代 `erlang-questions` 邮件列表以来，凭借清晰的话题分类与社区信任机制成为 BEAM 生态最活跃的枢纽，但其底层运行在通用 Ruby/PostgreSQL/Redis 论坛引擎 Discourse 上，既无法展示语言自身的并发运行时实力，也受限于通用 Highlight.js 对语言语法着色不准、无法在帖内直接运行复现代码等短板。

与此同时，`examples/cel-website` 已经在生产结构下验证了：**Cel 原生网络层可直接承载 HTTP/1.1、HTTP/2 与 HTTP/3 (QUIC) 并发流量，并在进程内通过共享内存表实现静态资源 ETag + Gzip 零锁缓存**。将这一范式从“静态文档与单人课程站”推进到“多用户强一致读写、实时推送、全文检索、防刷鉴权的在线社区论坛 `examples/cel-forum`”，能够一次性达成三大目标：

1. **全标准库真实负载自举检验（Dogfooding）**：在单一真实应用中把 C1M 进程、单态化 `behaviour(gen_server).`、声明式 `supervisor`、`pg` 进程组广播、五大并发共享内存表、`redb` 支撑的 `disk_log` + `dets` 持久化、`struct/enum ... codec` 协议演进及 `crypto` 密码学原语全部串联闭环；
2. **降维打击级技术讨论体验**：与官网共享 `CelCode` 词法着色器与隔离沙箱 `CelEditor` 抽屉——任何求助帖、Bug 复现帖或 RFC 提案帖中的 ```` ```cer ```` 代码块均可一键在右侧抽屉经 Cranelift JIT 编译运行，甚至将修改跑通后的代码一键引用回帖；
3. **单二进制极简交付与透明运行时遥测**：整站无需额外部署数据库或消息队列容器，顶栏内建 **Cel Runtime Pulse（运行时实时脉冲）**，实时向访客透明展示当前节点的 C1M 进程数、共享表内存占用、WAL 事务序号与服务端微秒级处理耗时。

### 1.2 对标 `erlangforums.com` 的功能取舍矩阵（20% 核心复杂度兑现 90% 社区价值）

| 社区能力维度 | `erlangforums.com` 现役做法 | `examples/cel-forum` v1 架构决策 | 取舍依据 |
| :--- | :--- | :--- | :--- |
| **版块分类体系** | 18+ 顶层分类及 30+ 子版块（含 20 余个 BEAM 子语言专版与 14 个基金会工作组子版） | **收敛为 6 个高信噪比核心版块 + 正交扁平标签（Tags）** | 避免早期空版块稀释人气；把“正式提案/发布”与“日常求助/展示”清晰分流即可 |
| **版本发布与提案分流** | `Erlang News` 标准化 OTP 发布头；`Official Proposals` 与 `Proposals: RFC / Ideas` 分离 | **完全继承并结构化**：内置发布帖元信息头（版本号、Git Tag、PR）与 `idea` $\rightarrow$ `rfc` $\rightarrow$ `accepted` 提案状态徽章 | 防止早期发散讨论淹没正式语言演进决议 |
| **问答闭环（Solved）** | `Questions / Help` 支持标记已解决答案 | **一等公民支持**：楼主或版主可一键标记某楼层为 `Accepted Solution`，支持 `/unsolved` 待解答专项过滤 | 编程语言社区最高频刚需，显著提升搜索引擎与新人检索效率 |
| **协作 Wiki 与信任等级** | 阅读满 5 话题 / 30 帖 / 10 分钟升至 TL1，解锁编辑 Wiki 首帖 | **完整实现 `TL0 -> TL1 -> TL2 -> Admin` 自动晋升状态机** 与带版本历史（`WikiRevision`）的可回滚 Wiki 首帖 | 无需人工审批即可兼顾新人防垃圾灌水与社区共建教程/FAQ |
| **实时动态与在场感知** | MessageBus 长轮询提示新回复与“正在输入” | **原生 `std::ws` + `pg` 进程组毫秒级直推**：话题在线阅读人数、正在回复指示、新楼层/点赞实时上屏（附 HTTP 增量轮询回退） | 正面展示 Cel 轻量进程与 `pg` 多消费者广播的并发优势 |
| **代码高亮与在线复现** | Highlight.js 静态高亮，无在线运行能力 | **原生 `CelCode` 精准词法高亮 + 帖内 ```` ```cer ```` 一键唤起 `CelEditor` 沙箱运行** | 语言官方论坛的核心差异化王牌 |
| **双向邮件列表网关与跨站同步** | Discourse Mailing List Mode（SMTP/POP3）+ Devtalk 自动跨站发帖 | **v1 明确不纳入**（仅预留标准 Atom/JSON Feed 订阅源 `/feed.json`） | 双向邮件解析（DKIM/退信/防环）运维极重且与核心 Web 社区体验无关 |

### 1.3 首版 6 大高密度核心版块与保留标签规范

1. **`announcements`（官方公告与发布 / Announcements & Releases）**：仅限 `Admin` 发主题帖、全员可回复；承载版本发布（`v1.x`）、安全通告与路线图更新。
2. **`help`（问答与排障 / Q&A & Help）**：默认开启 `Question` 模式，支持标记 `solution_post_id`，首页提供“待解答（Unsolved）”一键过滤。
3. **`proposals`（语言与标准库提案 / Proposals & RFCs）**：强制携带阶段标签（`idea`、`draft-rfc`、`final-comment`、`implemented`），专用于语法、编译器优化、OTP 行为与标准库 API 演进讨论。
4. **`showcases`（生态库与作品展示 / Libraries & Showcases）**：通过标签区分 `library`（新库首发）、`release-update`（库版本更新）与 `seeking-review`（求代码/架构评审）。
5. **`learning`（趣学指南与协作 Wiki / Learning & Wikis）**：与《Cel 趣学指南》28 章一一联动（支持从教程页带 `#chapter-XX` 标签一键跳转讨论），首帖可设为 `is_wiki: true` 供 `TL1+` 成员协同增补。
6. **`meta`（性能基准与站点反馈 / Meta & Benchmarks）**：讨论基准测试、运行时调优技巧及 `cel-forum` 自身的功能建议与线上运行指标。

## 二、目录组织与沙箱 I/O 物理隔离规范

`examples/cel-forum/` 严格对齐 `examples/cel-website/` 的工程组织约定，保持前端零运行时 npm 依赖、后端标准 `cel.config` 多模块结构：

```text
examples/cel-forum/
  cel.config                       # {app, cel_forum}, {entry, main}, {src_dirs, ["src"]}, {out_dir, "cbin"}
  package.json                     # 零 dependencies；devDependencies 仅含 typescript，提供 build / check / start / test
  tsconfig.json                    # ES2022 + DOM, strict: true, rootDir: "frontend", outDir: "public"
  serve.mjs                        # 本地与生产进程启动器（拉起隔离 runner.mjs 与 cel run-project --service）
  runner.mjs                       # 环回隔离的 --no-io 代码沙箱执行子服务（与 cel-website 同构）
  src/
    main.cer                       # 应用入口：解析环境变量、启动 ForumApp 监督树、阻塞于 application:wait_shutdown()
    forum_sup.cer                  # 顶层 RestForOne 监督树与子监督器组装
    domain.cer                     # 纯数据结构体/枚举（全部标注 codec）与 allowed_atoms() 白名单唯一定点
    key_codec.cer                  # 大端序二进制复合键编解码、热度分值纯函数与中英双语分词纯函数
    table_owner.cer                # 共享内存表创建、persistent_term 句柄发布与 heir 托孤守护进程
    ledger_server.cer              # 单写者错误内核 GenServer：WAL 追加、DETS 落盘、启动重放、索引同步与 pg 广播
    auth.cer                       # PBKDF2-HMAC-SHA256 密码哈希、会话 Token 签发校验、CSRF 与 cache_table 限流器
    query_engine.cer               # 零锁多核并发读引擎：最新/热门/未解决分页、标签交集、倒排搜索与详情拼装
    routes.cer                     # HTTP/1.1/2/3 路由分发、public/ 静态白名单 ETag/Gzip 缓存与 /api/v1/* JSON 控制器
    ws_gateway.cer                 # 独立端口 WebSocket 实时网关：握手鉴权、pg 话题群进出、在场统计与双向心跳
    web_reply.cer                  # 统一 HTTP 状态头、CORS/CSP/Cookie 安全头与向量写响应封装
    seed_data.cer                  # 首次空库启动时自动注入的 6 大版块与精选可运行 .cer 欢迎示例帖
  frontend/
    globals.d.ts                   # 全局窗口接口与共享类型声明
    forum-types.ts                 # 与后端 domain.cer 1:1 对应的前端 TypeScript DTO 接口
    forum-api.ts                   # 类型化 REST 客户端、CSRF 头自动注入与错误信封处理
    forum-ws.ts                    # 自动指数退避重连的 WebSocket 订阅总线（含 HTTP 增量轮询透明降级）
    cel-code.ts                    # 精确匹配 Cel 关键字/类型/原子/位语法 <<...>>/双管道 |> |>> 的词法高亮器
    forum-markdown.ts              # 零 XSS 安全 Markdown 渲染器（为所有 ```cer 代码块注入 Copy + ▶ Run 工具栏）
    cel-sandbox-drawer.ts          # 帖内沙箱试跑右侧抽屉（支持修改代码即时运行及“复制跑通代码到回复框”）
    forum-composer.ts              # 发帖/回帖/Wiki 编辑抽屉（支持实时预览、插入 .cer 模板与 typing 状态广播）
    forum-telemetry.ts             # 顶栏 Cel Runtime Pulse 实时运行时指标条
    forum-views.ts                 # 首页四维流（最新/热门/高赞/待解答）、版块页、话题详情楼层流、Wiki 历史对比页与个人主页
    forum-app.ts                   # Hash/History 路由控制、乐观 UI 更新与快捷键绑定
  public/                          # tsc 编译输出与静态资源（严格限定为唯一对外可访问的静态子目录）
    index.html
    site.css                       # 继承 cel-website 暗色宇宙设计令牌（--paper: #100b19, --accent: #77e9f4）
    forum.css                      # 论坛列表、楼层时间轴、Solved 绿标、Wiki 徽章与在场头像条样式
    editor.css                     # 右侧沙箱抽屉与撰写器样式
  data/                            # 运行时事务持久化目录（受 routes.cer 静态白名单硬隔离，外部 HTTP 绝对不可达）
    events.log                     # disk_log 仅追加事件溯源 WAL（redb 引擎）
    users.dets                     # 用户档案、密码哈希盐与信任等级计数表
    topics.dets                    # 话题主记录表
    posts.dets                     # 楼层正文与 Wiki 历史修订表
  tests/
    key_codec_test.cer             # 大端键字节序单调性、热度衰减与双语分词单元测试
    auth_rate_limit_test.cer       # PBKDF2 恒定时间校验、会话过期与滑动限流边界单测
    ledger_recovery_test.cer       # 写入 -> 关闭 -> 重新打开 WAL/DETS 回放一致性与并发读测试
  scripts/
    check-forum.mjs                # 前后端 DTO 对齐、静态白名单防目录穿越测试与 API 端到端冒烟门禁
```

### `--io-root` 静态资源与数据库文件硬隔离铁律

由于 `fs`、`dets` 与 `disk_log` 均受限于启动参数 `--io-root <project_dir>`，为彻底阻断任何通过静态文件路由偷读 `data/*.dets` 或 `data/events.log` 的可能，`src/routes.cer` 必须执行**双层正面清单（Positive Allowlist）守卫**：
1. 路由入口仅将明确列入 `find_asset(target)` 正面清单的静态路径（如 `"/" -> "public/index.html"`、`"/forum.css" -> "public/forum.css"`、`"/forum.js" -> "public/forum.js"`）映射到 `"public/"` 前缀下读取；
2. 任何包含 `".."`、`"%2e"`、`"\0"`、反斜杠 `"\\"` 或不以 `"public/"` 开头的路径在进入 `fs:read` 之前一律直接返回 `404 Not Found`，并在 `scripts/check-forum.mjs` 中内置 `/data/users.dets`、` /../data/events.log` 穿透攻击断言确保 100% 拦截。

## 三、OTP 洋葱架构与完整监督树设计

遵循《Cel 趣学指南》第 21 章的**洋葱理论（Onion Theory）**与第 26 章的**“单写者守护不变量 + 全并发开放原子读”**原则，后端按状态关键度由内向外划分为三层：最内层是持有内存表句柄的 `TableOwner` 与串行落盘记账的 `LedgerServer`（错误内核），中间层是无持久化状态但维护实时订阅组的 `RealtimeSup`，最外层是随时可崩溃重启且完全无状态的 HTTP/WebSocket 网络连接 Worker。

```mermaid
graph TD
    App["application: cel_forum"] --> RootSup["ForumRootSup (RestForOne, 5 / 10s)"]
    RootSup --> TblOwner["1. TableOwner (Permanent GenServer)<br/>创建 8 张共享表 + persistent_term 注册句柄"]
    RootSup --> LedgerSup["2. LedgerSup (OneForOne, 3 / 10s)"]
    RootSup --> RtSup["3. RealtimeSup (OneForOne, 10 / 10s)"]
    RootSup --> HttpSup["4. HttpGatewaySup (OneForOne, 10 / 10s)"]

    LedgerSup --> LedgerSrv["LedgerServer (Permanent GenServer)<br/>init_continue 回放 disk_log/dets 灌热索引<br/>串行校验写入 -> WAL -> DETS -> ETS/ZSet -> pg"]
    LedgerSup --> Ranker["RankRefresher (Permanent Worker)<br/>每 60s 批量重算活跃帖时间衰减热度分"]

    RtSup --> PgScope["pg:start('forum_bus')"]
    RtSup --> WsPool["WsAcceptor Pool (16 Workers @ :4821)<br/>ws:accept 独占会话 + pg 话题群实时推送"]

    HttpSup --> H1Pool["HTTP/1.1 Acceptor Pool (64 Workers @ :4820)<br/>读请求零锁直查共享表 / 写请求 call LedgerServer"]
    HttpSup --> H2H3Pool["Optional TLS H2/H3 Acceptor & StreamWorkers"]
```

### 关键并发与容错机制决策

1. **为什么顶层 `ForumRootSup` 选用 `RestForOne`？**  
   因为右侧的 `LedgerSup`、`RealtimeSup`、`HttpGatewaySup` 均依赖 `TableOwner` 初始化好的共享内存表句柄，而外部网关接收写请求又依赖 `LedgerServer` 就绪。一旦最底层的 `TableOwner` 因极端故障重启，`RestForOne` 会按逆序干净关停上游网关与账本，再按 `1 -> 2 -> 3 -> 4` 顺序重新建表、回放 `dets`/`disk_log` 恢复热索引、最后重新开门接客，绝不出现网关拿着失效表槽 ID 报错的半残状态。
2. **`LedgerServer` 的 `init_continue` 快速启动与崩溃零丢数**：  
   `LedgerServer::init` 仅打开文件句柄并立即返回 `gen_server:init_continue(state, 'hydrate_indexes')` 不阻塞父监督器；随后在 `handle_continue`（**编译器与运行时保证先于邮箱第一条外部请求执行**）中扫描 `dets` 主记录与尾部 `disk_log` 事件，100% 重建全部内存索引表。
3. **读写路径彻底分流（打破单进程信箱瓶颈）**：  
   社区论坛 95% 以上的流量是浏览列表、读帖、按标签筛选和搜索。这些只读请求在 `HttpAcceptor` 进程内直接读取 `ordered_set_table`、`zset_table`、`bag_table`、`ets` 与 `cache_table`，**完全不经过 `LedgerServer` 信箱**，吞吐随 CPU 核心数线性扩展；唯有 5% 的状态变更（注册、发帖、回帖、点赞、标记已解决、Wiki 编辑）才通过强类型 `gen_server:call(ledger_pid, Call::CreatePost(req))` 进入错误内核串行校验不变量并原子落盘。
4. **规避 `std::ws` 会话移交与超时断连陷阱**：  
   经运行时源码核实（`src/cel-eval/tests/ws_std.rs`），`std::ws` 会话严格绑定在调用 `ws:accept` 的拥有者 Actor 上（无 `controlling_process`），且 `ws:recv_timeout` 超时会直接退役底层连接。因此设计 **16~64 个预派生 `WsAcceptor` Worker**（开发态监听 `:4821` 明文 `ws://`，生产态可配 TLS `wss://`）：
   - Worker 调 `ws:accept` 拿到 `session` 后即就地升级为该连接的专属会话循环；
   - 解析 `ws:handshake_info(session)` 中的订阅参数后调用 `pg:join('forum_bus', group_name, self())`；
   - 客户端每 25 秒发送轻量 JSON `{"op":"ping"}` 帧驱动服务端 `ws:recv` 唤醒，唤醒间隙批量排空自身邮箱中收到的 `pg` 实时广播事件并调用 `ws:send_message(session, 1, json_bytes)` 推回浏览器；同时前端 `forum-ws.ts` 内置 `GET /api/v1/events/poll?since=<seq>` 透明降级通道，保证任何受限网络环境下均 100% 实时可用。

## 四、领域数据模型（`codec`）与持久化 + 内存共享表精确键编码

### 4.1 强类型可演进领域模型（`src/domain.cer`）

所有持久化实体与前后端传输 DTO 统一使用 `struct / enum ... codec`，兼顾 JSON API 序列化（`.to_json()` / `::from_json()`）与 `disk_log` / `dets` 二进制 `Term` 存储（`.to_term()` / `::from_term()`），未来新增 `Option<T>` 字段时无需停机迁移老数据：

```cer
enum TrustLevel codec {
    TL0Newcomer,
    TL1Member,
    TL2Regular,
    Admin,
}

enum TopicKind codec {
    Discussion,
    Question,
    ProposalRfc,
    ReleaseNote,
    Showcase,
    Wiki,
}

enum ProposalStage codec {
    Idea,
    DraftRfc,
    FinalComment,
    Implemented,
}

struct ReleaseMeta codec {
    version: String,
    git_tag: String,
    release_date: String,
    tracking_ids: Vec<String>,
}

struct User codec {
    id: u64,
    username: String,
    display_name: String,
    bio: String = "",
    avatar_hue: u64,
    pwd_salt_hex: String,
    pwd_hash_hex: String,
    trust_level: TrustLevel,
    topics_entered: u64 = 0,
    posts_read: u64 = 0,
    read_seconds: u64 = 0,
    likes_received: u64 = 0,
    solutions_count: u64 = 0,
    created_ms: u64,
}

struct Topic codec {
    id: u64,
    category_slug: String,
    kind: TopicKind,
    title: String,
    author_id: u64,
    author_username: String,
    tags: Vec<String>,
    is_pinned: bool = false,
    is_locked: bool = false,
    is_wiki: bool = false,
    proposal_stage: Option<ProposalStage>,
    release_meta: Option<ReleaseMeta>,
    solution_post_id: Option<u64>,
    first_post_id: u64,
    reply_count: u64 = 0,
    like_count: u64 = 0,
    view_count: u64 = 0,
    created_ms: u64,
    bumped_ms: u64,
}

struct WikiRevision codec {
    rev: u64,
    editor_id: u64,
    editor_username: String,
    summary: String,
    body_md: String,
    edited_ms: u64,
}

struct Post codec {
    id: u64,
    topic_id: u64,
    floor_no: u64,
    author_id: u64,
    author_username: String,
    reply_to_floor: Option<u64>,
    body_md: String,
    has_runnable_cer: bool = false,
    like_count: u64 = 0,
    is_wiki_post: bool = false,
    wiki_rev: u64 = 1,
    created_ms: u64,
    updated_ms: u64,
}

enum ForumEvent codec {
    UserRegistered(User),
    UserTrustUpdated({u64, TrustLevel, u64, u64, u64}),
    TopicCreated({Topic, Post}),
    PostCreated({Post, u64}),
    PostEdited({u64, u64, String, u64, Option<WikiRevision>}),
    PostLiked({u64, u64, u64, bool}),
    TopicSolved({u64, Option<u64>, u64}),
    TopicStageChanged({u64, Option<ProposalStage>, bool, bool}),
}
```

### 4.2 落盘持久化表与原子白名单契约（`disk_log` + `dets`）

| 落盘文件路径 | 标准库模块与键位置 | 记录结构（`Term`） | 职责与恢复策略 |
| :--- | :--- | :--- | :--- |
| `data/events.log` | `disk_log:open("data/events.log")` | `{seq: u64, ts_ms: u64, event_term: Term}` | 全量状态变更顺序追加预写日志（WAL），单调递增 `seq` 同时作为前端增量事件拉取游标 |
| `data/users.dets` | `dets:open_file("data/users.dets", 1)` | `{user_id: u64, user_json_bin: Binary}` | 用户主档案持久化表（值直接存 `user.to_json()` 的 UTF-8 `Binary`，彻底规避深层自定义原子膨胀！） |
| `data/topics.dets` | `dets:open_file("data/topics.dets", 1)` | `{topic_id: u64, topic_json_bin: Binary}` | 话题元数据主表 |
| `data/posts.dets` | `dets:open_file("data/posts.dets", 1)` | `{post_id: u64, post_json_bin: Binary}` | 楼层正文主表（含首帖与所有回帖） |
| `data/wiki_revs.dets` | `dets:open_file("data/wiki_revs.dets", 1)` | `{post_id: u64, revs_json_bin: Binary}` | Wiki 帖历次修订快照链 `Vec<WikiRevision>`，支持历史版本查看与一键回滚 |

> **关键安全巧思（为什么 `dets` 值列存 `codec` JSON `Binary`）**：`dets:lookup/2` 默认仅允许 6 个内置基础原子。将主键设为纯 `u64`、记录载荷设为 `entity.to_json()` 转换出的 `Binary`，不仅让 `dets` 元组内**零自定义原子**（无需维护庞大的跨版本原子白名单，100% 免疫原子表耗尽风险），而且在启动恢复与 HTTP GET 读取时甚至可以直接把该 JSON `Binary` 片段零重新序列化拼入响应流！

### 4.3 8 张并发共享内存表与大端序二进制键编码（`src/key_codec.cer`）

为了在 `ordered_set_table` 的原始字节字典序下实现 $O(\log N + K)$ 零排序范围分页，所有时间戳与 ID 统一采用 **64 位无符号大端序位语法编码**。需要**按最新时间降序**排列的索引统一存储翻转时间戳 `inv_ms = 18446744073709551615 - bumped_ms`（即 `u64::MAX - bumped_ms`），从而让最新活跃的话题在字节序中天然排在最前面！

| 表名（`persistent_term` 键） | 表引擎类型 | 二进制键编码（Key Layout） | 值编码（Value Layout） | 支撑的高频零锁读查询 |
| :--- | :--- | :--- | :--- | :--- |
| **`'forum_entities_tbl'`** | `ordered_set_table` | 用户：`<<"u:id:", uid:64/big>>` 及用户名唯一索引 `<<"u:name:", lower_name/binary>>`<br/>话题：`<<"t:", tid:64/big>>`<br/>楼层：`<<"p:", tid:64/big, floor:32/big>>` 及 `<<"p:id:", pid:64/big>>` | 实体紧凑 JSON `Binary`（用户名索引存 `<<uid:64/big>>`） | $O(\log N)$ 按话题 ID 拉取主题与按 `prefix(<<"p:", tid:64/big>>, limit)` 一次拉齐整页连续楼层！ |
| **`'forum_feed_order_tbl'`** | `ordered_set_table` | 全站最新流：`<<"all:", inv_ms:64/big, tid:64/big>>`<br/>分版块最新流：`<<"cat:", slug/binary, ":", inv_ms:64/big, tid:64/big>>`<br/>待解答问答流：`<<"unsolved:", inv_ms:64/big, tid:64/big>>` | `<<tid:64/big>>` | `/latest`、`/c/:slug`、`/unsolved` 游标分页（置顶帖单独走 `'pin:'` 前缀置顶合并） |
| **`'forum_tag_search_bag'`** | `bag_table` | 标签索引：`<<"tag:", tag_name/binary>>`<br/>用户发帖索引：`<<"author:", uid:64/big>>`<br/>倒排词项索引：`<<"kw:", token/binary>>`<br/>点赞去重关系：`<<"like:", post_id:64/big>>` | `<<tid:64/big>>`（点赞关系存 `<<uid:64/big>>`） | 按标签筛选 `/tag/:name`、个人主页动态、多关键词交集全文检索、$O(1)$ 判定当前用户是否已赞某楼层 |
| **`'forum_hot_zset'`** | `zset_table` | 热门榜：`<<"hot:", tid:64/big>>`<br/>高赞总榜：`<<"top:", tid:64/big>>` | `f64` 分值（见下方热度衰减公式） | `zrevrange` 毫秒级拉取 `/hot` 趋势榜与 `/top` 精华榜 |
| **`'forum_leaders_zset'`** | `zset_table` | `<<uid:64/big>>` | `f64` 社区贡献分（`solutions * 10 + likes * 2 + posts * 0.5`） | 侧边栏与 `Meta` 页活跃解答榜（致敬 Erlang Forums MOTM 月度贡献榜） |
| **`'forum_counters_ets'`** | `ets`（`u64,u64,u64,u64` 定宽快路径） | `topic_id: u64`（主键列 0） | `{tid, views, replies, likes}` | 读帖时由 `HttpAcceptor` 直接原子执行 `ets:update_counter_u64(tbl, tid, 1, 1)` 累加浏览量，零信箱争用！ |
| **`'forum_sessions_cache'`** | `cache_table`（最大 65,536 条 / 32 MiB） | 会话：`<<"sess:", token_sha256:32/binary>>`<br/>限流桶：`<<"rl:", scope/binary, ":", window_id:64/big>>` | 会话：`<<uid:64/big, tl:8, csrf:16/binary>>`（TTL 7 天）<br/>限流：计数编码（TTL 60s） | 每次 API 请求零锁校验登录态、提取 `user_id` 与 CSRF 秘密，以及滑动窗口防刷限流 |
| **`'forum_static_cache'`** | `table`（64 MiB） | `<<"etag:", path>>` / `<<"raw:", path>>` / `<<"gz:", path>>` | SHA-256 ETag 与预压缩 Gzip `Binary` | 与 `cel-website` 完全同构的静态前端资源 304 协商缓存 |

### 4.4 热度榜分值算法与零外部依赖双语倒排分词（`src/key_codec.cer`）

1. **时间重力热度公式（写入 `forum_hot_zset`）**：  
   借鉴 Discourse 与 Hacker News 的工程经验，给采纳最佳答案的话题与可运行 `.cer` 示例帖赋予高信噪比权重，按小时平滑衰减：
   $$\text{Score} = \frac{1.0 + 2.5 \times \text{Likes} + 1.8 \times \text{Replies} + 6.0 \times \mathbb{I}(\text{Solved}) + 2.0 \times \mathbb{I}(\text{HasCerCode})}{\left(\max(0, t_{\text{now}} - t_{\text{created}}) / 3600000 + 2.0\right)^{1.45}}$$
2. **中英双语轻量分词（写入 `forum_tag_search_bag`）**：  
   发帖或编辑标题/首帖/标签时，纯函数 `tokenize_for_search(text)` 执行两步规范化（单帖最多提取前 128 个不重复词项防膨胀）：
   - **ASCII 标识符与英文词项**：转小写后按连续字母数字及下划线切词（完整保留 `gen_server`、`ordered_set_table`、`init_continue`、`u64` 等代码符号！长度 `2..=32`）；
   - **CJK 中文字符流**：利用 `string:to_graphemes` 提取连续汉字序列，同时产出相邻**二元词（Bigram，如 `"监督树"` $\rightarrow$ `"监督"`, `"督树"`）**与长度为 2 的高频词，查询时对用户输入同样切分并在内存中求话题 ID 命中频次排序——无需外挂 Elasticsearch，十万帖规模内检索延迟稳定在 `< 2ms`。

## 五、认证鉴权、信任等级状态机与防刷限流规范（`src/auth.cer`）

### 5.1 密码学安全与会话双校验

1. **密码哈希**：绝不明文或单次 SHA-256 存密码。注册时调用 `salt = crypto:strong_rand_bytes(16)?`，再计算 `dk = crypto:pbkdf2_hmac('sha256', pwd_bin, salt, 120000, 32)?`；登录验证时重新派生密钥并强制调用 **`crypto:hash_equals(expected_dk, actual_dk)`** 做恒定时间比对，彻底免疫时序侧信道攻击。
2. **会话签发与 CSRF 双提交防护**：
   - 登录成功后生成 32 字节随机高熵会话令牌 `raw_sid` 与 16 字节随机 `csrf_token`；
   - 服务端仅在 `forum_sessions_cache` 中存储 `crypto:sha256(raw_sid)` 作为键（TTL = `604,800,000` ms 即 7 天），即使内存转储也不会泄露原始 Cookie 令牌；
   - 响应头下发 `Set-Cookie: cel_forum_sid=<hex(raw_sid)>; Path=/; HttpOnly; SameSite=Lax; Max-Age=604800`（启用 TLS 时自动追加 `Secure`），并在登录/会话查询 JSON 中将 `csrf_token` 返回前端；
   - 所有状态变更接口（`POST` / `PUT` / `PATCH` / `DELETE`）强制校验请求头 `X-CSRF-Token` 与会话内记录的 `csrf_token` 恒定时间相等。

### 5.2 信任等级自动晋升状态机与多维限流配额

客户端阅读话题满 15 秒上报一次阅读心跳，由 `LedgerServer` 去重累加用户的 `topics_entered`、`posts_read` 与 `read_seconds`，达标即自动升级并推送徽章解锁事件：

| 信任等级 | 自动晋升条件 | 解锁权限 | 写操作滑动限流配额 |
| :--- | :--- | :--- | :--- |
| **`TL0Newcomer`（初来乍到）** | 注册即获得 | 发求助/讨论帖、回帖、点赞、帖内沙箱试跑 | 发主题帖：1 帖 / 60s；回帖：3 帖 / 60s；单帖最多 2 个外部链接 |
| **`TL1Member`（正式成员）** | 进入 $\ge 5$ 个话题、读完 $\ge 20$ 楼层、累计阅读 $\ge 600$ 秒（10 分钟） | **解锁协同编辑全部 `Wiki` 帖**、发起 `ProposalRfc` 提案、解除外链数量限制 | 发主题帖：3 帖 / 60s；回帖：10 帖 / 60s |
| **`TL2Regular`（核心常客）** | 累计获赞 $\ge 15$ 或被采纳最佳答案 $\ge 3$ 次 | 解锁补充修饰话题标签、将普通问答首帖提议转为社区 Wiki | 发主题帖：6 帖 / 60s；回帖：20 帖 / 60s |
| **`Admin`（站点管理员）** | 首个创世注册账号或环境变量 `CEL_FORUM_ADMIN_USER` 指定 | 发布 `announcements` 官方版本公告、置顶/锁定话题、变更 RFC 阶段徽章、回滚恶意 Wiki 修订 | 免发帖冷却（仍受单请求 256 KiB 正文上限约束） |

此外，针对未登录匿名流量施加两道全局 IP 级防线：登录接口 `5 次 / 60s / IP` 防撞库爆破；沙箱代码试跑代理接口 `12 次 / 60s / IP`（单次源码上限 `32 KiB`，透传至隔离 `--no-io` `runner.mjs` 执行）。

## 六、REST JSON API 与 WebSocket 实时协议契约

### 6.1 REST API 路由总表（统一前缀 `/api/v1`）

所有响应统一携带 `Content-Type: application/json; charset=utf-8`；业务错误统一返回结构化信封 `{"ok":false,"error":{"code":"RATE_LIMITED","message":"...","retry_after_ms":12000}}`。

| 方法与路径 | 最低权限 | 请求体 / 查询参数 | 返回数据与核心动作 |
| :--- | :--- | :--- | :--- |
| `GET /api/v1/bootstrap` | 匿名可读 | 无 | 一次往返返回：6 大版块列表及帖子计数、当前登录用户与 `csrf_token`、热门标签 Top 20、顶栏 `RuntimePulse` 快照 |
| `POST /api/v1/auth/register` | 匿名（限流） | `{username, display_name, password}` | 校验用户名 `^[a-z0-9_]{3,24}$` 唯一性，首个用户自动授 `Admin`，写 WAL/DETS 并种下会话 Cookie |
| `POST /api/v1/auth/login` | 匿名（限流） | `{username, password}` | PBKDF2 校验通过后签发 7 天 `cache_table` 会话与 `csrf_token` |
| `POST /api/v1/auth/logout` | 已登录 + CSRF | 无 | 从 `cache_table` 立即移除会话并清除 Cookie |
| `GET /api/v1/topics` | 匿名可读 | `?feed=latest\|hot\|top\|unsolved&cat=<slug>&tag=<t>&cursor=<hex>&limit=25` | 零锁查 `ordered_set_table` / `zset_table` / `bag_table`，返回话题摘要卡片列表与下一页 `next_cursor` |
| `GET /api/v1/search` | 匿名可读 | `?q=<keywords>&cat=<slug>&limit=20` | 执行双语分词倒排 `bag_table` 交集评分，返回匹配话题与高亮摘要片段 |
| `GET /api/v1/topics/:id` | 匿名可读 | `?from_floor=1&limit=50` | 原子自增 `ets` 浏览量计数器，返回 `Topic` 详情、连续楼层 `Vec<Post>`、当前用户已赞楼层集合及实时在场人数 `pg:member_count` |
| `POST /api/v1/topics` | `TL0+` + CSRF | `{category_slug, kind, title, body_md, tags, is_wiki, proposal_stage, release_meta}` | 自动检测是否含 ```` ```cer ```` 设置 `has_runnable_cer`，由 `LedgerServer` 原子落盘并向 `'forum_bus'` 的 `"feed:global"` 广播新话题 |
| `POST /api/v1/topics/:id/posts` | `TL0+` + CSRF | `{body_md, reply_to_floor}` | 分配递增 `floor_no`，推进话题 `bumped_ms` 与热度分，向 `"topic:<id>"` 实时推送新楼层 |
| `PUT /api/v1/posts/:id` | 作者本人或 `TL1+`（当 `is_wiki_post` 时） | `{body_md, edit_summary}` | 若为 Wiki 帖则自动压入 `WikiRevision` 历史链并递增 `wiki_rev`，广播楼层更新事件 |
| `GET /api/v1/posts/:id/revisions` | 匿名可读 | 无 | 从 `wiki_revs.dets` 读取 Wiki 帖完整修订历史供前端对比与回滚 |
| `POST /api/v1/posts/:id/like` | `TL0+` + CSRF | 无（幂等切换赞/取消赞） | 更新 `bag_table` 点赞集合、重算话题热度与作者获赞数，遇作者满赞阈值自动晋升 `TL2` |
| `POST /api/v1/topics/:id/solve` | 话题作者或 `Admin` | `{post_id: Option<u64>}` | 标记或取消最佳答案，从 `'unsolved:'` 有序索引摘除，给解答者增加贡献分并实时广播绿标 |
| `POST /api/v1/telemetry/read` | `TL0+` + CSRF | `{topic_id, read_floors: u64, delta_sec: u64}` | 驱动 `TL0 -> TL1` 阅读时长与话题计数自动晋升，达标立即返回 `promoted_to: "TL1Member"` |
| `GET /api/v1/runtime/pulse` | 匿名可读 | 无 | 返回 C1M 进程计数、8 张共享表总条目与 `used_bytes`、最新 WAL 序号及 `ws_port` |
| `GET /api/v1/events/poll` | 匿名可读 | `?since=<wal_seq>&topic_id=<opt>` | 供受限网络环境无 WebSocket 时增量拉取最新事件流 |
| `POST /api/v1/sandbox/run` | 匿名可读（限流） | `{source: String}` | 校验 `<= 32 KiB` 后转发给环回隔离的 `runner.mjs`（`--no-io --json`），返回编译诊断、`stdout`、`result` 与 Cranelift JIT `stats` |

### 6.2 WebSocket 实时信道协议（默认端口 `:4821`）

客户端连接 `ws://<host>:4821/ws` 后，通过轻量 JSON 文本帧（opcode `1`）通信：

- **客户端上行帧**：
  - 订阅话题房间：`{"op":"sub","topic_id":42}`（自动退出上一个话题组并 `pg:join('forum_bus', "topic:42", self())`，同时默认留在 `"feed:global"`）
  - 正在输入提示：`{"op":"typing","topic_id":42,"username":"alice"}`（服务端节流转发给同房间其他成员，5 秒自动消退）
  - 保活心跳（每 25 秒）：`{"op":"ping"}`
- **服务端下行推送帧**：
  - `{"ev":"pong","ts":1766779200000}`
  - `{"ev":"presence","topic_id":42,"viewers":7}`
  - `{"ev":"typing","topic_id":42,"username":"alice"}`
  - `{"ev":"topic.created","seq":108,"topic":{...}}`（首页顶部优雅浮现“有 1 条新话题，点击加载”横幅，避免阅读中列表乱跳）
  - `{"ev":"post.created","seq":109,"topic_id":42,"post":{...}}`（话题详情页底部直接平滑插入新楼层并重新高亮 ```` ```cer ```` 代码块！）
  - `{"ev":"topic.solved","seq":110,"topic_id":42,"solution_post_id":315}`

## 七、TypeScript 前端架构与 `CelCode` / `CelEditor` 深度融合

前端严格沿用 `examples/cel-website` 的**“原生 DOM 构造 + 严格 TypeScript `ES2022` + 零第三方运行时包”**传统，整站 JS 编译体积控制在 `< 65 KiB`（Gzip 后 `< 20 KiB`），首屏渲染零框架水合延迟。

### 7.1 视觉规范与双栏高密度工程排版

- **共享品牌基因**：直接复用 `cel-website/public/site.css` 的色彩与字体令牌（底色 `--paper: #100b19`、卡片 `--panel: #191329`、青色主强调 `--accent: #77e9f4`、柔和紫 `--violet: #c4b5fd`、已解决绿 `--good: #91e5b9`、告警橙 `--warning: #ffd49c`）。
- **三区信息布局**：
  1. **顶栏（Header + Cel Runtime Pulse）**：左侧品牌 Logo 与前往官网/28 章趣学指南快捷入口；中部全局即时搜索框（输入即触发 150ms 防抖倒排检索）；右侧实时滚动的 `C1M Procs · ETS Memory · WAL #seq` 脉冲徽章与用户信任等级胶囊；
  2. **左侧紧凑导航轨（220px）**：四维动态切换（`最新 Latest`、`热门 Hot`、`高赞 Top`、`待解答 Unsolved`）、6 大核心版块彩色圆点导航、常用标签云与活跃解答贡献榜；
  3. **主内容舞台 + 右侧按需滑出的 `CelEditor` 沙箱抽屉**：阅读普通帖子时主舞台舒展居中；点击任意楼层代码块右上角的 **`▶ 在沙箱中运行`** 时，右侧平滑滑出与官网交互课程同款的实时编辑器抽屉。

### 7.2 安全 Markdown 渲染与“代码试跑 $\rightarrow$ 一键回帖”闭环（`forum-markdown.ts` + `cel-sandbox-drawer.ts`）

1. **零 XSS 确定性渲染**：绝不将用户输入的原始 Markdown 拼接后直接赋给 `innerHTML`。`forum-markdown.ts` 先将段落、标题、列表、行内代码、链接（强制校验 `https://`、`http://` 或站内 `#/` 协议前缀，彻底阻断 `javascript:` 伪协议）拆分为安全的 DOM 节点树。
2. **帖内可交互 `.cer` 代码卡片**：当解析器遇到 ```` ```cer ```` 或 ```` ```cel ```` 围栏代码块时：
   - 调用升级版 `CelCode(source)` 对关键字（`behaviour`、`actor`、`receive`、`maybe`、`codec`、`defer`）、全位宽类型、单引号 `'atom'`、位模式 `<<...>>` 及双管道 `|>` / `|>>` 精准着色；
   - 在卡片右上角挂载双按钮：**`复制源码`** 与 **`▶ 在沙箱中运行`**；
   - 若该代码块只是函数片段（不含 `main()`），点击运行时抽屉自动提供“智能包裹 `main()` 试跑”开关；
   - **问答神器交互**：解答者在右侧沙箱抽屉里把楼主的报错代码改好并点亮绿灯 `ok: true` 后，点击抽屉底部的 **`引用跑通代码到回复框`**，自动在撰写器中插入格式化好的 ```` ```cer ```` 修复代码与实测 JSON 输出摘要！

## 八、分阶段落地计划与自动化验收门禁

为确保每一步都可独立编译、独立测试且零回归，按 **4 个递进里程碑** 在 `examples/cel-forum/` 中实施：

| 阶段 | 核心交付模块 | 自动化验收标准 |
| :--- | :--- | :--- |
| **Milestone 1 · 存储与纯函数内核** | `cel.config`、`domain.cer`（全套 `codec` 模型）、`key_codec.cer`（大端序键、热度公式、双语分词）、`auth.cer`（PBKDF2、会话与限流）、`table_owner.cer`、`ledger_server.cer`、`query_engine.cer`、`seed_data.cer` | `cel check examples/cel-forum --json` 与 `cel test examples/cel-forum --json` 100% 绿灯；验证写入话题/回帖/点赞/采纳/Wiki 修订后关闭并重开 `dets` + `disk_log`，内存索引与排行榜 100% 分毫不差恢复 |
| **Milestone 2 · HTTP/1.1+2+3 与 WS 实时网关** | `web_reply.cer`、`routes.cer`（`public/` 正面清单静态缓存 + `/api/v1/*` 全部 17 个端点 + `/api/v1/sandbox/run` 代理）、`ws_gateway.cer`（`pg` 在场与实时广播）、`forum_sup.cer`、`main.cer`、`serve.mjs`、`runner.mjs` | 启动后台服务后，通过脚本并发验证注册、登录、CSRF 拦截、限流 429、发帖、搜索、WS 实时收帧以及 `/data/users.dets` 路径穿透 404 拦截 |
| **Milestone 3 · 零依赖 TS 前端与帖内沙箱抽屉** | `frontend/*.ts` 全部 11 个模块、`public/{index.html, site.css, forum.css, editor.css}`，内置 6 大版块与 6 篇带可运行 `.cer` 代码的精选创世种子帖（涵盖位语法拆包、`GenServer`、`ETS` 范围查询、提案 RFC 范例等） | `tsc --noEmit` 零类型错误，编译产物 Gzip `< 20 KiB`；DOM 冒烟测试覆盖全部视图、Markdown XSS 防御断言与帖内一键沙箱试跑闭环 |
| **Milestone 4 · 端到端门禁与文档联动** | `scripts/check-forum.mjs` 一键集成回归脚本、`examples/cel-forum/README.md` 部署指南，以及与 `examples/cel-website` 顶部导航的互跳链接 | `node examples/cel-forum/scripts/check-forum.mjs` 全自动完成编译、单测、拉起双服务、跑完 REST + WebSocket + 沙箱试跑全链路断言并干净优雅停机（退出码 `0`） |
