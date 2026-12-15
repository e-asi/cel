//! On-demand WebSocket observation of the attached VM. All socket I/O runs off its scheduler.
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value as Json};
use std::{
    fmt::Write as _,
    io,
    net::{SocketAddr, TcpListener},
    sync::{Arc, OnceLock},
    thread,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::{oneshot, Semaphore},
    time::timeout,
};
use tokio_tungstenite::{
    tungstenite::{
        handshake::server::create_response,
        http,
        protocol::{frame::coding::CloseCode, CloseFrame, Role, WebSocketConfig},
        Message,
    },
    WebSocketStream,
};
use cel_nested_vm::scheduled_actor::{observer::Handle, Service};
use celc_parser::{Expr, Item, Statement};
#[path = "observer_host.rs"]
mod host;
pub(crate) fn host_sample() -> host::Host {
    host::sample()
}
#[path = "observer_views.rs"]
mod views;
#[path = "observer_shell.rs"]
mod shell;
pub(crate) struct Modules {
    pub(crate) app: Option<(String, String)>,
    linked: Arc<dyn Fn() -> Arc<[String]> + Send + Sync>,
    dynamic: std::sync::RwLock<Arc<[String]>>,
}
impl Modules {
    pub(crate) fn new(linked: Arc<dyn Fn() -> Arc<[String]> + Send + Sync>) -> Self {
        Self {
            app: None,
            linked,
            dynamic: Default::default(),
        }
    }
    pub(crate) fn update(&self, names: Vec<String>) {
        *self.dynamic.write().unwrap_or_else(|p| p.into_inner()) = names.into();
    }
}
impl Default for Modules {
    fn default() -> Self {
        Self::new(Arc::new(|| Arc::from([])))
    }
}
type Names = std::collections::HashMap<u128, String>;

#[cfg(test)]
#[path = "observer_tests.rs"]
mod tests;
const PAGE: usize = 48;
const SAMPLE_INTERVAL: Duration = Duration::from_millis(250);
/// Four immediately available samples let a user open a table and turn its page.
/// Sustained traffic is limited to one sample per interval and connection.
fn reserve_sample(
    next: &mut tokio::time::Instant,
    now: tokio::time::Instant,
) -> tokio::time::Instant {
    let start = next
        .checked_sub(SAMPLE_INTERVAL * 3)
        .unwrap_or(now)
        .max(now);
    *next = (*next).max(start) + SAMPLE_INTERVAL;
    start
}
type NetResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
struct Server {
    address: SocketAddr,
    url: String,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}
fn decode_page(source: &str) -> Result<Arc<str>, String> {
    if source.len() > 256 * 1024 {
        return Err("Observer asset module exceeds 256 KiB".into());
    }
    let ast = celc_parser::parse(source)
        .map_err(|e| format!("invalid Observer asset module: {e:?}"))?;
    let [Item::Function(page)] = ast.items.as_slice() else {
        return Err("expected Observer page export".into());
    };
    let [Statement::Return(Some(Expr::String(html)))] = page.body.as_slice() else {
        return Err("expected a literal Observer page".into());
    };
    if !page.public
        || page.name != "page"
        || !page.params.is_empty()
        || page.output.as_ref().is_none_or(|t| t.name != "String")
    {
        return Err("invalid Observer page signature".into());
    }
    Ok(html.as_str().into())
}
fn page(packaged: Option<&str>) -> Result<Arc<str>, String> {
    static PAGE: OnceLock<Result<Arc<str>, String>> = OnceLock::new();
    if let Some(source) = packaged {
        return decode_page(source);
    }
    PAGE.get_or_init(|| decode_page(celc_project::OBSERVER_ASSET_SOURCE))
        .clone()
}
/// The VM owner closes the listener synchronously, even if a host request
/// races shutdown. Actors only receive a weak reference to this registration.
pub(crate) struct Registration(Arc<Endpoint>);
struct Endpoint {
    modules: Arc<Modules>,
    vm: Handle,
    package: Option<Arc<std::collections::BTreeMap<String, String>>>,
    state: std::sync::Mutex<ListenerState>,
}
enum ListenerState {
    Idle,
    Listening(Server),
    Closed,
}
impl Registration {
    #[cfg(test)]
    pub(crate) fn new(
        service: &Service,
        package: Option<Arc<std::collections::BTreeMap<String, String>>>,
    ) -> Self {
        Self::with_modules(service, package, Default::default())
    }
    pub(crate) fn with_modules(
        service: &Service,
        package: Option<Arc<std::collections::BTreeMap<String, String>>>,
        modules: Arc<Modules>,
    ) -> Self {
        Self(Arc::new(Endpoint {
            modules,
            vm: service.observer(),
            package,
            state: std::sync::Mutex::new(ListenerState::Idle),
        }))
    }
    pub(crate) fn start_configured(&self, address: Option<SocketAddr>) -> crate::Result<()> {
        if let Some(addr) = address {
            self.0
                .start(addr)
                .map_err(|e| vec![crate::Diagnostic::new("observer", "E_OBSERVER", e)])?;
        }
        Ok(())
    }
    pub(crate) fn starter(&self) -> impl Fn(u16) -> Result<String, String> + Send + 'static {
        let endpoint = Arc::downgrade(&self.0);
        move |port| {
            endpoint
                .upgrade()
                .ok_or("VM stopped")?
                .start(SocketAddr::from(([127, 0, 0, 1], port)))
        }
    }
    pub(crate) fn stopper(&self) -> impl Fn() -> Result<bool, String> + Send + 'static {
        let endpoint = Arc::downgrade(&self.0);
        move || endpoint.upgrade().ok_or("VM stopped")?.stop()
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        let server = std::mem::replace(
            &mut *self.0.state.lock().unwrap_or_else(|p| p.into_inner()),
            ListenerState::Closed,
        );
        drop(server);
    }
}
impl Endpoint {
    fn stop(&self) -> Result<bool, String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &*state {
            ListenerState::Closed => Err("VM stopped".into()),
            ListenerState::Idle => Ok(false),
            ListenerState::Listening(_) => {
                // The listener and its clients must finish closing before a new start can bind.
                drop(std::mem::replace(&mut *state, ListenerState::Idle));
                Ok(true)
            }
        }
    }
    fn start(&self, addr: SocketAddr) -> Result<String, String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match &*state {
            ListenerState::Closed => return Err("VM stopped".into()),
            ListenerState::Listening(server)
                if addr.port() == 0 || addr.port() == server.address.port() =>
            {
                return Ok(server.url.clone())
            }
            ListenerState::Listening(server) => {
                return Err(format!("Observer already listening on {}", server.address))
            }
            ListenerState::Idle => {}
        }
        let asset = self
            .package
            .as_ref()
            .and_then(|p| p.get(celc_project::OBSERVER_ASSET_NAME))
            .map(String::as_str);
        let server = listen(
            addr,
            self.vm.clone(),
            Arc::new(self.vm.type_names()),
            asset,
            self.modules.clone(),
        )
        .map_err(|e| format!("cannot start Observer on {addr}: {e}"))?;
        let url = server.url.clone();
        *state = ListenerState::Listening(server);
        eprintln!("cel Observer  {url}");
        Ok(url)
    }
}
fn listen(
    addr: SocketAddr,
    handle: Handle,
    names: Arc<Names>,
    asset: Option<&str>,
    modules: Arc<Modules>,
) -> NetResult<Server> {
    let html = page(asset).map_err(io::Error::other)?;
    let tcp = TcpListener::bind(addr)?;
    tcp.set_nonblocking(true)?;
    let address = tcp.local_addr()?;
    let mut secret = [0; 24];
    getrandom::fill(&mut secret).map_err(|e| io::Error::other(e.to_string()))?;
    let token: Arc<str> = hex(&secret).into();
    let url = format!("http://{address}/#{token}");
    let (stop, mut stopped) = oneshot::channel();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let listener = {
        let _scope = rt.enter();
        tokio::net::TcpListener::from_std(tcp)?
    };
    let clients = Arc::new(ClientContext {
        html,
        token,
        handle,
        names,
        modules,
        metrics_gate: std::sync::Mutex::new(tokio::time::Instant::now()),
        eval_slots: Arc::new(Semaphore::new(2)),
    });
    let thread = thread::Builder::new().name("cel-observer".into()).spawn(move || {
        rt.block_on(async move {
            let slots = Arc::new(Semaphore::new(16));
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    result = listener.accept() => match result {
                        Ok((socket, _)) => {
                            let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                            let clients = clients.clone();
                            tokio::spawn(async move {
                                let _slot = slot;
                                let _ = client(socket, clients).await;
                            });
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                    }
                }
            }
        });
    })?;
    Ok(Server {
        address,
        url,
        stop: Some(stop),
        thread: Some(thread),
    })
}
fn ct_eq_str(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let mut diff = ab.len() ^ bb.len();
    for i in 0..ab.len().min(bb.len()) {
        diff |= usize::from(ab[i] ^ bb[i]);
    }
    diff == 0
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}
struct ClientContext {
    html: Arc<str>,
    token: Arc<str>,
    handle: Handle,
    names: Arc<Names>,
    modules: Arc<Modules>,
    metrics_gate: std::sync::Mutex<tokio::time::Instant>,
    eval_slots: Arc<Semaphore>,
}
async fn client(socket: TcpStream, context: Arc<ClientContext>) -> NetResult<()> {
    let ClientContext { html, token, handle, names, modules, metrics_gate, eval_slots } = context.as_ref();
    let local = socket.local_addr()?;
    let peer = socket.peer_addr()?;
    let mut trace = None;
    let mut io = BufReader::new(socket);
    let mut head = Vec::new();
    timeout(Duration::from_secs(5), async {
        let mut limited = (&mut io).take(8192);
        loop {
            let n = limited.read_until(b'\n', &mut head).await?;
            if n == 0 {
                return Err(io::Error::other("incomplete HTTP headers"));
            }
            if head.ends_with(b"\r\n\r\n") {
                return Ok(());
            }
        }
    })
    .await??;
    let mut headers = [httparse::EMPTY_HEADER; 40];
    let mut parsed = httparse::Request::new(&mut headers);
    if !parsed.parse(&head)?.is_complete() || parsed.method != Some("GET") {
        return Ok(());
    }
    let raw_path = parsed.path.unwrap_or("");
    let (route_path, query_str) = raw_path.split_once('?').unwrap_or((raw_path, ""));
    if route_path != "/stream" {
        let authorized = || -> bool {
            let bearer = parsed.headers.iter().find_map(|h| {
                if h.name.eq_ignore_ascii_case("authorization") {
                    std::str::from_utf8(h.value).ok()?.strip_prefix("Bearer ")
                } else {
                    None
                }
            });
            if bearer.is_some_and(|b| ct_eq_str(b, token)) {
                return true;
            }
            query_str.split('&').any(|pair| {
                pair.split_once('=')
                    .is_some_and(|(k, v)| k == "token" && ct_eq_str(v, token))
            })
        };
        let (status, content_type, body): (&str, &str, String) = match route_path {
            "/" => ("200 OK", "text/html; charset=utf-8", html.to_string()),
            "/metrics" => {
                if !authorized() {
                    ("401 Unauthorized", "text/plain; charset=utf-8", "Unauthorized
".to_owned())
                } else {
                    let now = tokio::time::Instant::now();
                    let at = {
                        let mut gate = metrics_gate.lock().unwrap_or_else(|p| p.into_inner());
                        reserve_sample(&mut gate, now)
                    };
                    if at > now {
                        tokio::time::sleep_until(at).await;
                    }
                    if let Some(snap) = collect_metrics(handle, names) {
                        ("200 OK", "text/plain; version=0.0.4; charset=utf-8", render_prometheus(&snap))
                    } else {
                        ("503 Service Unavailable", "text/plain; charset=utf-8", "VM unavailable
".to_owned())
                    }
                }
            }
            "/metrics.json" => {
                if !authorized() {
                    ("401 Unauthorized", "application/json; charset=utf-8", r#"{"error":"unauthorized"}"#.to_owned())
                } else {
                    let now = tokio::time::Instant::now();
                    let at = {
                        let mut gate = metrics_gate.lock().unwrap_or_else(|p| p.into_inner());
                        reserve_sample(&mut gate, now)
                    };
                    if at > now {
                        tokio::time::sleep_until(at).await;
                    }
                    if let Some(snap) = collect_metrics(handle, names) {
                        ("200 OK", "application/json; charset=utf-8", render_metrics_json(&snap).to_string())
                    } else {
                        ("503 Service Unavailable", "application/json; charset=utf-8", r#"{"error":"vm unavailable"}"#.to_owned())
                    }
                }
            }
            "/actors/top" => {
                if !authorized() {
                    ("401 Unauthorized", "application/json; charset=utf-8", r#"{"error":"unauthorized"}"#.to_owned())
                } else {
                    let now = tokio::time::Instant::now();
                    let at = {
                        let mut gate = metrics_gate.lock().unwrap_or_else(|p| p.into_inner());
                        reserve_sample(&mut gate, now)
                    };
                    if at > now {
                        tokio::time::sleep_until(at).await;
                    }
                    if let Some(payload) = render_top_actors_json(handle, names, query_str) {
                        ("200 OK", "application/json; charset=utf-8", payload.to_string())
                    } else {
                        ("503 Service Unavailable", "application/json; charset=utf-8", r#"{"error":"vm unavailable"}"#.to_owned())
                    }
                }
            }
            path if path.starts_with("/actors/") => {
                if !authorized() {
                    ("401 Unauthorized", "application/json; charset=utf-8", r#"{"error":"unauthorized"}"#.to_owned())
                } else if let Ok(actor_id) = path["/actors/".len()..].parse::<u64>() {
                    let now = tokio::time::Instant::now();
                    let at = {
                        let mut gate = metrics_gate.lock().unwrap_or_else(|p| p.into_inner());
                        reserve_sample(&mut gate, now)
                    };
                    if at > now {
                        tokio::time::sleep_until(at).await;
                    }
                    match render_actor_detail_json(handle, actor_id) {
                        None => ("503 Service Unavailable", "application/json; charset=utf-8", r#"{"error":"vm unavailable"}"#.to_owned()),
                        Some(None) => ("404 Not Found", "application/json; charset=utf-8", r#"{"error":"actor not found"}"#.to_owned()),
                        Some(Some(payload)) => ("200 OK", "application/json; charset=utf-8", payload.to_string()),
                    }
                } else {
                    ("400 Bad Request", "application/json; charset=utf-8", r#"{"error":"invalid actor id"}"#.to_owned())
                }
            }
            _ => ("404 Not Found", "text/html; charset=utf-8", "Not found".to_owned()),
        };
        let hdr=format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'\r\nConnection: close\r\n\r\n",body.len());
        timeout(Duration::from_secs(5), async {
            io.write_all(hdr.as_bytes()).await?;
            io.write_all(body.as_bytes()).await
        })
        .await??;
        return Ok(());
    }
    let mut request = http::Request::builder().method("GET").uri("/stream");
    for h in parsed.headers.iter() {
        request = request.header(h.name, h.value);
    }
    let request = request.body(())?;
    if let Some(origin) = request.headers().get("origin") {
        let host = request
            .headers()
            .get("host")
            .ok_or("missing Host")?
            .to_str()?;
        let origin = origin.to_str()?;
        if origin != format!("http://{host}") && origin != format!("https://{host}") {
            return Ok(());
        }
    }
    let response = create_response(&request)?;
    let mut hdr = String::from("HTTP/1.1 101 Switching Protocols\r\n");
    for (key, value) in response.headers() {
        write!(hdr, "{key}: {}\r\n", value.to_str()?)?;
    }
    hdr.push_str("\r\n");
    timeout(Duration::from_secs(5), io.write_all(hdr.as_bytes())).await??;
    // Leave room for JSON escaping around a 2 KiB UTF-8 Shell submission.
    let config = WebSocketConfig::default()
        .max_message_size(Some(16 * 1024))
        .max_frame_size(Some(16 * 1024));
    let mut ws = WebSocketStream::from_raw_socket(io, Role::Server, Some(config)).await;
    let auth = timeout(Duration::from_secs(5), ws.next()).await?;
    let authenticated = matches!(auth,Some(Ok(Message::Text(s))) if s.len() <= 2048 && serde_json::from_str::<Json>(&s).ok().is_some_and(|j|j["token"].as_str().is_some_and(|t| ct_eq_str(t, token))));
    if !authenticated {
        let _ = timeout(
            Duration::from_secs(5),
            ws.close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "invalid credential".into(),
            })),
        )
        .await;
        return Ok(());
    }
    timeout(Duration::from_secs(5), ws.send(Message::text("{\"auth\":true}"))).await??;
    let mut next_sample = tokio::time::Instant::now();
    let mut shell = None;
    loop {
        let idle = if shell.is_some() { 1800 } else { 180 };
        let Some(message) = timeout(Duration::from_secs(idle), ws.next()).await? else { break };
        let text = match message? {
            Message::Text(t) => t,
            Message::Close(_) => break,
            Message::Ping(_) => {
                timeout(Duration::from_secs(5), ws.flush()).await??;
                continue;
            }
            Message::Pong(_) => continue,
            _ => break,
        };
        let now = tokio::time::Instant::now();
        let at = reserve_sample(&mut next_sample, now);
        if at > now {
            tokio::time::sleep_until(at).await;
        }
        let result = match serde_json::from_str::<Json>(&text) {
            Ok(q) if q["v"] == 2 && q["view"] == "shell" => {
                trace = None;
                Ok(Some(shell_request(&q, &mut shell, eval_slots).await))
            }
            Ok(_) if text.len() > 2048 => Err("Observer request exceeds 2 KiB"),
            Ok(q) if q["v"] == 2 => {
                if q["view"] != "trace" || q["watch"] != true {
                    trace = None;
                }
                views::sample(handle, &q, names, modules, local, peer, &mut trace).await
            }
            Ok(q) => {
                trace = None;
                sample(handle, &q, names)
            }
            Err(_) => Err("Invalid JSON"),
        };
        let data = match result {
            Ok(Some(v)) => v,
            Ok(None) => json!({"error":"VM busy · 请稍后重试"}),
            Err(e) => json!({"error":e}),
        };
        timeout(
            Duration::from_secs(5),
            ws.send(Message::text(data.to_string())),
        )
        .await??;
    }
    Ok(())
}

async fn shell_request(
    q: &Json,
    session: &mut Option<shell::WebShell>,
    slots: &Arc<Semaphore>,
) -> Json {
    let reply = |ok: bool, output: &str| json!({"view": "shell", "ok": ok, "output": output});
    match q["op"].as_str() {
        Some("open") => reply(true, ""),
        Some("reset") => {
            *session = None;
            reply(true, "会话已重置")
        }
        Some("eval") => {
            let Some(source) = q["source"].as_str() else {
                return reply(false, "请输入 Cel 代码");
            };
            if source.trim().is_empty() || source.len() > shell::SOURCE_BYTES {
                return reply(false, "每次提交需要 1 到 2048 字节的 Cel 代码");
            }
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                return reply(false, "Shell 正忙，请稍后再次运行");
            };
            let source = source.to_owned();
            let mut state = session.take().unwrap_or_default();
            // The observer socket loop also serves live metrics and other clients.
            match tokio::task::spawn_blocking(move || {
                let _slot = slot;
                let result = state.submit(&source);
                (state, result)
            })
            .await
            {
                Ok((state, result)) => {
                    *session = Some(state);
                    result
                }
                Err(_) => reply(false, "Shell 执行中断，会话已重置"),
            }
        }
        _ => reply(false, "未知 Shell 操作"),
    }
}
fn cursor(q: &Json) -> Result<Option<u64>, &'static str> {
    Ok(match &q["cursor"] {
        Json::Null => None,
        Json::String(s) => Some(s.parse::<u64>().map_err(|_| "Invalid cursor")?),
        _ => return Err("Invalid cursor"),
    })
}
fn sample(handle: &Handle, q: &Json, names: &Names) -> Result<Option<Json>, &'static str> {
    let Some(mut data) = list_page(handle, q, names)? else {
        return Ok(None);
    };
    let Some(s) = handle.summary() else {
        return Ok(None);
    };
    let width = if q["view"] == "tables" { 5 } else { 4 };
    if let Some(rows) = data["rows"].as_array_mut() {
        for row in rows {
            if let Some(cells) = row["cells"].as_array_mut() {
                cells.truncate(width);
            }
        }
    }
    data["metrics"] = json!([s.actors, s.tables, s.waits.pending, s.waits.ready]);
    data["workers"] = s.workers.into();
    data["deadlines"] = s.waits.deadline_entries.into();
    data["replyBytes"] = s.waits.reply_bytes.into();
    Ok(Some(data))
}
fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn render_top_actors_json(handle: &Handle, names: &Names, query: &str) -> Option<Json> {
    use cel_nested_vm::scheduled_actor::observer::ActorSort;
    let sort_str = query_param(query, "sort").unwrap_or("pending");
    let sort = match sort_str {
        "mailbox" => ActorSort::Mailbox,
        "fuel" => ActorSort::Fuel,
        "memory" => ActorSort::Memory,
        "id" => ActorSort::Id,
        _ => ActorSort::Pending,
    };
    let desc = match query_param(query, "desc") {
        Some("false" | "0") => false,
        Some("true" | "1") => true,
        _ => sort != ActorSort::Id,
    };
    let limit = query_param(query, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 256);
    let (actors, truncated) = handle.actors_query(None, limit, sort, desc, None, None, names)?;
    let items: Vec<Json> = actors
        .into_iter()
        .map(|a| {
            let stats = a.stats.as_ref().filter(|s| !s.jit_unaccounted);
            let type_name = a
                .name
                .as_deref()
                .map(str::to_owned)
                .or_else(|| names.get(&a.actor_type).cloned())
                .unwrap_or_else(|| format!("{:032x}", a.actor_type));
            json!({
                "id": a.id,
                "registeredName": a.registered_name,
                "type": type_name,
                "status": a.status,
                "pending": a.pending,
                "mailboxCapacity": a.mailbox.map(|(cap, _)| cap),
                "mailboxBytes": a.mailbox.map(|(_, bytes)| bytes),
                "fuelUsed": stats.map(|s| s.fuel_used),
                "peakMemoryBytes": stats.map(|s| s.peak_memory_bytes),
                "codeVersion": a.version,
            })
        })
        .collect();
    Some(json!({
        "sort": sort_str,
        "desc": desc,
        "limit": limit,
        "truncated": truncated,
        "actors": items,
    }))
}

fn render_actor_detail_json(handle: &Handle, id: u64) -> Option<Option<Json>> {
    let full = match handle.detail_section(id, None) {
        Ok(Some(full)) => full,
        Ok(None) => return None,
        Err(_) => return Some(None),
    };
    let sup = handle.actor_supervision(id);
    let a = &full.diagnostic;
    let rel = &full.relations;
    let stats = (!full.stats.jit_unaccounted).then_some(full.stats);
    let supervision = sup.map(|s| {
        json!({
            "configured": s.configured,
            "strategy": s.strategy,
            "maxRestarts": s.max_restarts,
            "windowMs": s.window_ms,
            "recentRestarts": s.recent_restarts,
            "children": s.children,
            "running": s.running,
            "starting": s.starting,
            "backoff": s.backoff,
            "failures": s.failures,
            "nextRetryMs": s.next_retry_ms,
        })
    });
    Some(Some(json!({
        "id": id,
        "name": full.name.as_ref(),
        "status": a.status,
        "handler": a.handler,
        "turnId": a.turn_id,
        "pending": a.pending,
        "mailbox": {
            "capacity": full.mailbox.0,
            "bytes": full.mailbox.1,
        },
        "fuelUsed": stats.map(|s| s.fuel_used),
        "peakMemoryBytes": stats.map(|s| s.peak_memory_bytes),
        "codeVersion": a.code_version,
        "schemaVersion": a.schema_version,
        "deadlineMs": a.deadline_ms,
        "relations": {
            "registeredNames": rel.registered_names,
            "supervisor": rel.supervisor,
            "children": rel.children.iter().map(|(spec, cur, phase)| json!({
                "specId": spec,
                "actorId": cur,
                "phase": phase,
            })).collect::<Vec<_>>(),
            "links": rel.links,
            "monitorsOut": rel.monitors_out.iter().map(|(r, t)| json!([r, t])).collect::<Vec<_>>(),
            "monitoredBy": rel.monitored_by.iter().map(|(r, o)| json!([r, o])).collect::<Vec<_>>(),
            "trapExit": rel.trap_exit,
            "exitSignals": rel.exit_signals,
        },
        "supervision": supervision,
    })))
}

fn utf8_preview(bytes: &[u8], full_len: usize) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text
        .chars()
        .all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
    {
        let mut out = text.to_owned();
        if bytes.len() < full_len {
            out.push('…');
        }
        Some(out)
    } else {
        None
    }
}
fn list_page(handle: &Handle, q: &Json, names: &Names) -> Result<Option<Json>, &'static str> {
    let cursor = cursor(q)?;
    let v2 = q["v"] == 2;
    let mut rows = Vec::new();
    let mut total = None;
    let mut truncated = false;
    let id = |i: u64| i.to_string();
    let next = match q["view"].as_str() {
        Some("actors") => {
            use cel_nested_vm::scheduled_actor::observer::ActorSort;
            let sort = if v2 {
                match q["sort"].as_str() {
                    Some("pending") => ActorSort::Pending,
                    Some("fuel") => ActorSort::Fuel,
                    Some("memory") => ActorSort::Memory,
                    Some("mailbox") => ActorSort::Mailbox,
                    _ => ActorSort::Id,
                }
            } else {
                ActorSort::Id
            };
            let desc = v2 && q["dir"].as_str() == Some("desc");
            let filter = if v2 { q["q"].as_str() } else { None };
            let status_filter = if v2 { q["status"].as_str() } else { None };
            let custom_mode = v2
                && (sort != ActorSort::Id
                    || desc
                    || filter.is_some_and(|s| !s.trim().is_empty())
                    || status_filter.is_some_and(|s| !s.trim().is_empty()));
            let Some((mut page, scan_trunc)) =
                handle.actors_query(cursor, PAGE + 1, sort, desc, filter, status_filter, names)
            else {
                return Ok(None);
            };
            truncated = scan_trunc;
            let more = page.len() > PAGE;
            page.truncate(PAGE);
            let next = if !more {
                None
            } else if custom_mode {
                Some(cursor.unwrap_or(0).saturating_add(page.len() as u64))
            } else {
                page.last().map(|a| a.id)
            };
            for a in page {
                let stats = a.stats.as_ref().filter(|s| !s.jit_unaccounted);
                let type_name = a
                    .name
                    .as_deref()
                    .map(str::to_owned)
                    .or_else(|| names.get(&a.actor_type).cloned())
                    .unwrap_or_else(|| format!("{:032x}", a.actor_type));
                if v2 {
                    rows.push(json!({
                        "id": id(a.id),
                        "status": a.status,
                        "cells": [
                            id(a.id),
                            a.registered_name,
                            type_name,
                            a.status,
                            a.pending,
                            stats.map(|s| s.fuel_used),
                            stats.map(|s| s.peak_memory_bytes),
                            a.mailbox.map(|m| m.1),
                            a.version
                        ]
                    }));
                } else {
                    rows.push(json!({
                        "id": id(a.id),
                        "cells": [
                            id(a.id),
                            type_name,
                            a.status,
                            a.pending,
                            stats.map(|s| s.fuel_used),
                            stats.map(|s| s.peak_memory_bytes),
                            a.mailbox.map(|m| m.1),
                            a.version
                        ]
                    }));
                }
            }
            next
        }
        Some("tables") => {
            let filter = if v2 {
                q["q"].as_str().map(str::trim).filter(|s| !s.is_empty())
            } else {
                None
            };
            let sort = if v2 { q["sort"].as_str() } else { None };
            let desc = v2 && q["dir"].as_str() == Some("desc");
            let custom = filter.is_some() || matches!(sort, Some("rows" | "bytes")) || desc;
            let fetch_limit = if custom { 65 } else { PAGE + 1 };
            let Some((count, mut page)) = handle.tables_with_count(if custom { None } else { cursor }, fetch_limit) else {
                return Ok(None);
            };
            if let Some(needle) = filter {
                let low = needle.to_ascii_lowercase();
                page.retain(|t| {
                    t.name
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().contains(&low))
                        || t.id.to_string().contains(&low)
                        || t.owner.to_string().contains(&low)
                        || t.kind.to_ascii_lowercase().contains(&low)
                });
            }
            if custom {
                truncated = count > 65;
                match sort {
                    Some("rows") => page.sort_unstable_by(|a, b| {
                        let o = a.rows.cmp(&b.rows);
                        if desc { o.reverse() } else { o }.then_with(|| a.id.cmp(&b.id))
                    }),
                    Some("bytes") => page.sort_unstable_by(|a, b| {
                        let o = a.bytes.cmp(&b.bytes);
                        if desc { o.reverse() } else { o }.then_with(|| a.id.cmp(&b.id))
                    }),
                    _ if desc => page.sort_unstable_by_key(|a| std::cmp::Reverse(a.id)),
                    _ => {}
                }
            }
            let offset = if custom {
                cursor.unwrap_or(0).min(page.len() as u64) as usize
            } else {
                0
            };
            let slice: Vec<_> = page.into_iter().skip(offset).collect();
            let more = slice.len() > PAGE;
            let page: Vec<_> = slice.into_iter().take(PAGE).collect();
            total = Some(count);
            let next = if !more {
                None
            } else if custom {
                Some(cursor.unwrap_or(0).saturating_add(page.len() as u64))
            } else {
                page.last().map(|t| t.id)
            };
            for t in page {
                rows.push(json!({
                    "cells": [
                        t.name.unwrap_or_else(|| id(t.id)),
                        t.kind,
                        id(t.owner),
                        t.rows,
                        t.bytes,
                        t.access,
                        (t.limits.0 != usize::MAX).then_some(t.limits.0),
                        (t.limits.1 != usize::MAX).then_some(t.limits.1)
                    ],
                    "id": id(t.id),
                    "owner": id(t.owner),
                    "browse": t.browse
                }));
            }
            next
        }
        Some("rows") => {
            let table = q["table"]
                .as_str()
                .and_then(|v| v.parse().ok())
                .ok_or("Invalid table ID")?;
            let key_mode = q["keyMode"].as_str().unwrap_or("hex");
            let key = q["key"]
                .as_str()
                .map(|s| {
                    if key_mode == "utf8" {
                        if s.len() > 768 {
                            return Err("UTF-8 键最多 768 字节");
                        }
                        return Ok(s.as_bytes().to_vec());
                    }
                    if s.len() > 1536
                        || s.len() % 2 != 0
                        || !s.bytes().all(|c| c.is_ascii_hexdigit())
                    {
                        return Err("键必须是偶数位十六进制，最多 768 字节");
                    }
                    (0..s.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| "Invalid key"))
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?;
            let Some((next, page)) =
                handle.rows(table, cursor.unwrap_or(0), PAGE, key.as_deref())?
            else {
                return Ok(None);
            };
            for r in page {
                let preview = |b: &[u8], len| {
                    let mut v = hex(b);
                    if b.len() < len {
                        v.push('…');
                    }
                    v
                };
                rows.push(json!({
                    "cells": [
                        preview(&r.key, r.key_len),
                        r.key_len,
                        preview(&r.value, r.value_len),
                        r.value_len
                    ],
                    "keyText": utf8_preview(&r.key, r.key_len),
                    "valText": utf8_preview(&r.value, r.value_len)
                }));
            }
            next
        }
        _ => return Err("Unknown view"),
    };
    let mut response = json!({"rows": rows, "next": next.map(id)});
    if let Some(count) = total {
        response["total"] = json!(count);
    }
    if truncated {
        response["truncated"] = json!(true);
    }
    Ok(Some(response))
}

struct MailboxSample {
    actors_sampled: usize,
    pending_total: usize,
    pending_max: usize,
    bytes_total: usize,
    bytes_max: usize,
}

struct MetricsSnapshot {
    actors_total: usize,
    tables_total: usize,
    tables_rows_total: usize,
    tables_bytes_total: usize,
    scheduler_workers: usize,
    scheduler_awake_workers: usize,
    scheduler_injector_depth: usize,
    scheduler_run_queue_depth: usize,
    scheduler_run_queue_max: usize,
    scheduler_cpu_micros_total: u64,
    scheduler_sampled_at_ms: u64,
    mailbox: Option<MailboxSample>,
    waits_registered: usize,
    waits_pending: usize,
    waits_ready: usize,
    waits_deadlines: usize,
    waits_reply_bytes: usize,
    waits_reply_budget_bytes: usize,
    io_enabled: bool,
    io_workers: usize,
    io_inflight: usize,
    io_request_bytes: usize,
    io_sockets: usize,
    io_submitted_total: u64,
    io_delivered_total: u64,
    io_discarded_total: u64,
    lifecycle_restarts_total: u64,
    lifecycle_exits_total: u64,
    lifecycle_monitors: usize,
    lifecycle_links: usize,
    host_rss_bytes: Option<u64>,
}

fn collect_metrics(handle: &Handle, names: &Names) -> Option<MetricsSnapshot> {
    use cel_nested_vm::scheduled_actor::observer::ActorSort;
    let summary = handle.summary()?;
    let (injector, workers) = handle.scheduler()?;
    let (sampled_at_ms, cpu) = handle.scheduler_cpu()?;
    let life = handle.lifecycle_summary()?;
    let io = handle.io()?;
    let host = host::sample();
    let (tables_rows_total, tables_bytes_total) = handle
        .tables(None, 256)
        .map(|tables| {
            let mut rows = 0usize;
            let mut bytes = 0usize;
            for t in tables {
                rows = rows.saturating_add(t.rows);
                bytes = bytes.saturating_add(t.bytes);
            }
            (rows, bytes)
        })
        .unwrap_or((0, 0));
    let mailbox = handle
        .actors_query(None, 256, ActorSort::Pending, true, None, None, names)
        .and_then(|(actors, _)| {
            let mut sampled = 0usize;
            let mut pending_total = 0usize;
            let mut pending_max = 0usize;
            let mut bytes_total = 0usize;
            let mut bytes_max = 0usize;
            for a in &actors {
                let mut got_data = false;
                if let Some(p) = a.pending {
                    pending_total = pending_total.saturating_add(p);
                    pending_max = pending_max.max(p);
                    got_data = true;
                }
                if let Some((_, bytes)) = a.mailbox {
                    bytes_total = bytes_total.saturating_add(bytes);
                    bytes_max = bytes_max.max(bytes);
                    got_data = true;
                }
                if got_data {
                    sampled += 1;
                }
            }
            if !actors.is_empty() && sampled == 0 {
                return None;
            }
            Some(MailboxSample {
                actors_sampled: sampled,
                pending_total,
                pending_max,
                bytes_total,
                bytes_max,
            })
        });

    let scheduler_awake_workers = workers.iter().filter(|(_, idle)| !*idle).count();
    let scheduler_run_queue_max = workers.iter().map(|(q, _)| *q).max().unwrap_or(0);
    let scheduler_run_queue_depth = workers
        .iter()
        .map(|(q, _)| *q)
        .fold(injector, usize::saturating_add);
    let scheduler_cpu_micros_total: u64 = cpu
        .iter()
        .flatten()
        .copied()
        .fold(0u64, u64::saturating_add);

    let (
        io_enabled,
        io_workers,
        io_inflight,
        io_request_bytes,
        io_sockets,
        io_submitted_total,
        io_delivered_total,
        io_discarded_total,
    ) = match io {
        Some((s, w)) => (
            true,
            w,
            s.inflight,
            s.request_bytes,
            s.sockets,
            s.submitted,
            s.delivered,
            s.discarded,
        ),
        None => (false, 0, 0, 0, 0, 0, 0, 0),
    };

    Some(MetricsSnapshot {
        actors_total: summary.actors,
        tables_total: summary.tables,
        tables_rows_total,
        tables_bytes_total,
        scheduler_workers: summary.workers,
        scheduler_awake_workers,
        scheduler_injector_depth: injector,
        scheduler_run_queue_depth,
        scheduler_run_queue_max,
        scheduler_cpu_micros_total,
        scheduler_sampled_at_ms: sampled_at_ms,
        mailbox,
        waits_registered: summary.waits.registered,
        waits_pending: summary.waits.pending,
        waits_ready: summary.waits.ready,
        waits_deadlines: summary.waits.deadline_entries,
        waits_reply_bytes: summary.waits.reply_bytes,
        waits_reply_budget_bytes: summary.waits.reply_budget,
        io_enabled,
        io_workers,
        io_inflight,
        io_request_bytes,
        io_sockets,
        io_submitted_total,
        io_delivered_total,
        io_discarded_total,
        lifecycle_restarts_total: life.restarts,
        lifecycle_exits_total: life.exits,
        lifecycle_monitors: life.monitors,
        lifecycle_links: life.links,
        host_rss_bytes: host.rss,
    })
}

fn render_prometheus(m: &MetricsSnapshot) -> String {
    let mut out = String::with_capacity(2048);
    macro_rules! metric {
        ($name:expr, $kind:expr, $help:expr, $val:expr) => {
            let _ = writeln!(out, "# HELP {} {}", $name, $help);
            let _ = writeln!(out, "# TYPE {} {}", $name, $kind);
            let _ = writeln!(out, "{} {}", $name, $val);
        };
    }
    metric!("cel_actors_total", "gauge", "Current live actor count.", m.actors_total);
    metric!("cel_tables_total", "gauge", "Current live ETS and managed table count.", m.tables_total);
    metric!("cel_tables_rows_total", "gauge", "Total rows across sampled ETS and managed tables.", m.tables_rows_total);
    metric!("cel_tables_bytes_total", "gauge", "Total logical bytes across sampled ETS and managed tables.", m.tables_bytes_total);
    metric!("cel_mailbox_sample_available", "gauge", "Whether mailbox backlog sampling succeeded (1) or was unavailable (0).", u8::from(m.mailbox.is_some()));
    if let Some(mb) = &m.mailbox {
        metric!("cel_mailbox_actors_sampled", "gauge", "Actors sampled for mailbox backlog metrics.", mb.actors_sampled);
        metric!("cel_mailbox_pending_messages_total", "gauge", "Sum of pending mailbox messages across sampled actors.", mb.pending_total);
        metric!("cel_mailbox_pending_max", "gauge", "Maximum pending mailbox messages on a single actor.", mb.pending_max);
        metric!("cel_mailbox_bytes_total", "gauge", "Sum of mailbox bytes across sampled actors.", mb.bytes_total);
        metric!("cel_mailbox_bytes_max", "gauge", "Maximum mailbox bytes on a single actor.", mb.bytes_max);
    }
    metric!("cel_scheduler_workers", "gauge", "Configured scheduler worker threads.", m.scheduler_workers);
    metric!("cel_scheduler_awake_workers", "gauge", "Scheduler workers currently awake.", m.scheduler_awake_workers);
    metric!("cel_scheduler_injector_queue_depth", "gauge", "Global scheduler injector queue depth.", m.scheduler_injector_depth);
    metric!("cel_scheduler_run_queue_depth", "gauge", "Total runnable tasks queued across scheduler injector and workers.", m.scheduler_run_queue_depth);
    metric!("cel_scheduler_run_queue_max", "gauge", "Maximum local run queue depth on any worker.", m.scheduler_run_queue_max);
    metric!("cel_scheduler_cpu_micros_total", "counter", "Total scheduler worker CPU time in microseconds.", m.scheduler_cpu_micros_total);
    metric!("cel_scheduler_sampled_at_ms", "gauge", "Scheduler monotonic sample timestamp in milliseconds.", m.scheduler_sampled_at_ms);
    metric!("cel_waits_registered", "gauge", "Registered async wait handles.", m.waits_registered);
    metric!("cel_waits_pending", "gauge", "Pending async waits (timers, I/O, and replies).", m.waits_pending);
    metric!("cel_waits_ready", "gauge", "Ready async wait completions awaiting delivery.", m.waits_ready);
    metric!("cel_waits_deadlines", "gauge", "Active armed deadline/timer entries.", m.waits_deadlines);
    metric!("cel_waits_reply_bytes", "gauge", "Buffered async wait reply bytes.", m.waits_reply_bytes);
    metric!("cel_waits_reply_budget_bytes", "gauge", "Configured async wait reply byte budget.", m.waits_reply_budget_bytes);
    metric!("cel_io_enabled", "gauge", "Whether the standard I/O driver is enabled (1 or 0).", u8::from(m.io_enabled));
    metric!("cel_io_workers", "gauge", "File I/O thread pool workers.", m.io_workers);
    metric!("cel_io_inflight", "gauge", "In-flight I/O operations currently waiting.", m.io_inflight);
    metric!("cel_io_request_bytes", "gauge", "Bytes currently held by in-flight I/O requests.", m.io_request_bytes);
    metric!("cel_io_sockets", "gauge", "Active managed network sockets.", m.io_sockets);
    metric!("cel_io_submitted_total", "counter", "Total I/O operations submitted.", m.io_submitted_total);
    metric!("cel_io_delivered_total", "counter", "Total I/O completions delivered.", m.io_delivered_total);
    metric!("cel_io_discarded_total", "counter", "Total I/O completions discarded after caller exit.", m.io_discarded_total);
    metric!("cel_lifecycle_restarts_total", "counter", "Total supervised child restarts.", m.lifecycle_restarts_total);
    metric!("cel_lifecycle_exits_total", "counter", "Total actor exits observed.", m.lifecycle_exits_total);
    metric!("cel_lifecycle_monitors", "gauge", "Active actor monitors.", m.lifecycle_monitors);
    metric!("cel_lifecycle_links", "gauge", "Active actor links.", m.lifecycle_links);
    if let Some(rss) = m.host_rss_bytes {
        metric!("cel_host_rss_bytes", "gauge", "Process resident set size in bytes.", rss);
    }
    out
}

fn render_metrics_json(m: &MetricsSnapshot) -> Json {
    let mailbox_json = match &m.mailbox {
        Some(mb) => json!({
            "sampled": true,
            "actors_sampled": mb.actors_sampled,
            "pending_messages_total": mb.pending_total,
            "pending_max": mb.pending_max,
            "bytes_total": mb.bytes_total,
            "bytes_max": mb.bytes_max,
        }),
        None => json!({ "sampled": false }),
    };
    json!({
        "schema_version": 1,
        "actors": { "total": m.actors_total },
        "tables": {
            "total": m.tables_total,
            "rows_total": m.tables_rows_total,
            "bytes_total": m.tables_bytes_total,
        },
        "mailbox": mailbox_json,
        "scheduler": {
            "workers": m.scheduler_workers,
            "awake_workers": m.scheduler_awake_workers,
            "injector_queue_depth": m.scheduler_injector_depth,
            "run_queue_depth": m.scheduler_run_queue_depth,
            "run_queue_max": m.scheduler_run_queue_max,
            "cpu_micros_total": m.scheduler_cpu_micros_total,
            "sampled_at_ms": m.scheduler_sampled_at_ms,
        },
        "waits": {
            "registered": m.waits_registered,
            "pending": m.waits_pending,
            "ready": m.waits_ready,
            "deadlines": m.waits_deadlines,
            "reply_bytes": m.waits_reply_bytes,
            "reply_budget_bytes": m.waits_reply_budget_bytes,
        },
        "io": {
            "enabled": m.io_enabled,
            "workers": m.io_workers,
            "inflight": m.io_inflight,
            "request_bytes": m.io_request_bytes,
            "sockets": m.io_sockets,
            "submitted_total": m.io_submitted_total,
            "delivered_total": m.io_delivered_total,
            "discarded_total": m.io_discarded_total,
        },
        "lifecycle": {
            "restarts_total": m.lifecycle_restarts_total,
            "exits_total": m.lifecycle_exits_total,
            "monitors": m.lifecycle_monitors,
            "links": m.lifecycle_links,
        },
        "host": {
            "rss_bytes": m.host_rss_bytes,
        },
    })
}
