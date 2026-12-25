# `cel-website` 纯 Cel 原生双节点隔离部署指南（零 Nginx）

Cel 标准库本身已经原生内置了生产级 **HTTP/1.1（`std.http1`）、TLS 1.3 HTTP/2（`std.http2`）与 QUIC UDP HTTP/3（`std.http3`）** 服务端能力。因此无论是**主站节点**还是**独立在线代码执行节点**，都直接由 Cel 进程自身对外提供 HTTP/HTTPS/QUIC 服务，**全程无需部署 Nginx 或任何第三方反向代理**。

## 一、纯 Cel 双节点隔离拓扑

1. **主站节点（`src/main.cer` — 官网与文档节点，如 `cel-lang.org`）**：
   - 由 `cel run-project . main --service` 直接绑定 `:443`（同时提供 TCP/TLS 1.3 HTTP/2 与 UDP/QUIC HTTP/3，自动下发 `Alt-Svc`）和 `:80`（HTTP/1.1）。
   - 设置 `CEL_WEBSITE_RUNNER_URL=disabled`：完全关闭主站内置 `/api/run`，不启动任何执行器子进程，所有静态页面、双语文档与标准库索引均从 `std.table` 内存缓存 + Gzip + ETag 微秒级直出。
   - 在 `public/index.html` 中将执行接口指向独立执行节点：
     ```html
     <meta name="cel-runner-url" content="https://play.cel-lang.org/api/run">
     ```
     浏览器点“运行代码”时**直接向独立执行节点发起请求**，零数据包经过主站节点。

2. **独立在线代码执行节点（`src/runner_main.cer` + `runner.mjs` — 如 `play.cel-lang.org`）**：
   - **对外协议栈 100% 由 Cel 自身承载**：`node runner.mjs` 启动后会自动拉起 `cel run-project . runner_main --service` 作为公网入口，同样原生支持 **HTTP/1.1、TLS 1.3 HTTP/2 与 QUIC HTTP/3**，只暴露 `/api/run`（`POST` / `OPTIONS`）与 `/api/health`。
   - **在 `.cer` 接入层与沙箱调度层内置四道保护**：
     1. **CORS `Origin` 白名单**（`CEL_RUNNER_ALLOWED_ORIGINS`）：在 `runner_main.cer` 中原生拦截非白名单跨域调用（`403`）并处理 `OPTIONS` 预检（`204`）；
     2. **原子并发舱壁**（`std.table` `gate:runner_inflight`）与全局 Worker 上限（默认 `4` 并发）；
     3. **单 IP 并发锁与限流**：`runner_main.cer` 通过 `tcp:peername(socket)` 提取真实对端 IP，限制**单 IP 同时最多 `1` 个在途运行任务**、**每分钟最多 `20` 次**，超限微秒级返回 `429`；
     4. **无网络命名空间与资源硬沙箱**：每个实际执行用户代码的 `cel eval --batch` 子进程均启用 `--no-io`、墙钟 `3.5s` `SIGKILL`，并支持 **`CEL_RUNNER_SANDBOX=bwrap`**（`bwrap --unshare-all` 剥离 Network/PID/IPC/Mount 命名空间，执行子进程内连网卡都不存在）。

## 二、部署方式 A：两台独立服务器物理隔离（零 Nginx 直连 `:443`）

- **服务器 A（主站节点 `cel-lang.org`）**：
  1. 修改 `public/index.html` 中的 `<meta name="cel-runner-url" content="https://play.cel-lang.org/api/run">`；
  2. 执行 `cel compile /opt/cel-website` 预编译模块，启用 `deploy/systemd/cel-website.service`（通过 `AmbientCapabilities=CAP_NET_BIND_SERVICE` 让非特权用户直接监听 `443` TCP/UDP 与 `80`）。

- **服务器 B（独立代码执行节点 `play.cel-lang.org`）**：
  1. 安装 `bubblewrap`（`sudo apt-get install -y bubblewrap`），执行 `cel compile /opt/cel-runner`；
  2. 启用 `deploy/systemd/cel-runner.service`：
     - **CPU / 内存 / 进程数硬限制**：`CPUQuota=150%`、`MemoryMax=512M`、`MemorySwapMax=0`、`TasksMax=64`；
     - **子进程级禁外网**：`CEL_RUNNER_SANDBOX=bwrap`（`--unshare-all` 彻底隔离出无网卡的子进程网络命名空间）；
     - **宿主机级禁主动外联防火墙（保留入站 `:443` 被动回包，封死一切主动出站连接）**：
       ```sh
       # 仅允许已建立的入站 HTTP/2 (443/tcp) 与 HTTP/3 (443/udp) 连接回包，禁止服务器 B 主动向外网发起任何新连接（含 DNS）
       sudo nft add table inet runner_egress_guard
       sudo nft 'add chain inet runner_egress_guard output { type filter hook output priority 0; policy accept; }'
       sudo nft add rule inet runner_egress_guard output oifname "lo" accept
       sudo nft add rule inet runner_egress_guard output ct state established,related accept
       sudo nft add rule inet runner_egress_guard output meta skuid celrunner ct state new drop
       ```

## 三、部署方式 B：Docker Compose 纯 Cel 双容器隔离（零 Nginx）

```sh
cargo build --release --locked -p cel -j 2
CEL_RUNNER_ALLOWED_ORIGINS="http://localhost:4816,https://cel-lang.org" \
  docker compose -f examples/cel-website/deploy/docker-compose.isolated.yml up -d --build
```

- `cel-website`（`:4816` 或挂载证书后 `:443` TCP+UDP）与 `cel-runner`（`:4817` 或 `:8443` TCP+UDP）分属两个完全独立的桥接网络 `website_net` 与 `runner_net`，容器间网络互不可达；
- 如需在宿主机内核防火墙层进一步封死 `runner_net`（`172.31.250.0/24`）容器的一切主动外网 `NEW` 连接（同时保留浏览器直连 `:4817` 的响应回包）：
  ```sh
  sudo iptables -I DOCKER-USER -s 172.31.250.0/24 -m conntrack --ctstate NEW -j DROP
  ```
