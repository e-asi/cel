use super::*;
use cel_code_lifetime::CodeImage;
use cel_nested_vm::{async_actor::Plan, scheduled_actor::Config};
use cel_runtime::Vm;
fn observer_result(run: crate::Execution) -> Result<celc_mir::sum_layout::Value, String> {
    use celc_mir::sum_layout::Value;
    assert_eq!(run.outcome.error, None);
    match run.outcome.reply.unwrap() {
        Value::Ok(v) => Ok(*v),
        Value::Err(v) => match *v {
            Value::Text(error) => Err(error),
            v => panic!("unexpected error {v:?}"),
        },
        v => panic!("unexpected Observer reply {v:?}"),
    }
}
fn observer_reply(run: crate::Execution) -> Result<String, String> {
    observer_result(run).map(|value| match value {
        celc_mir::sum_layout::Value::Text(url) => url,
        value => panic!("unexpected Observer URL {value:?}"),
    })
}
fn parts(url: &str) -> (SocketAddr, &str) {
    let (addr, token) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/#")
        .unwrap();
    assert_eq!(token.len(), 48);
    (addr.parse().unwrap(), token)
}
#[test]
fn shell_start_retries_and_keeps_the_listener_until_vm_shutdown() {
    let reserved = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = reserved.local_addr().unwrap();
    let call = format!("observer:start({}).", addr.port());
    let mut shell = crate::shell::Session::new(Default::default()).unwrap();
    let error = observer_reply(shell.submit(&call).unwrap()).unwrap_err();
    assert!(error.contains(&addr.to_string()));
    drop(reserved);
    let url = observer_reply(shell.submit(&call).unwrap()).unwrap();
    assert_eq!(parts(&url).0, addr);
    assert_eq!(observer_reply(shell.submit(&call).unwrap()).unwrap(), url);
    assert_eq!(
        observer_reply(shell.submit("observer:start(0).").unwrap()).unwrap(),
        url
    );
    assert!(observer_reply(shell.submit("observer:start(65536).").unwrap()).is_err());
    let other = if addr.port() == 9001 { 9002 } else { 9001 };
    let error =
        observer_reply(shell.submit(&format!("observer:start({other}).")).unwrap()).unwrap_err();
    assert!(error.contains("already listening"));
    assert!(std::net::TcpStream::connect(addr).is_ok());
    drop(shell);
    assert!(
        TcpListener::bind(addr).is_ok(),
        "Shell shutdown must release the port"
    );
}
#[test]
fn default_start_uses_8080_in_an_expression() {
    let res =
        crate::evaluate("observer:start()", crate::Mode::Snippet, Default::default()).unwrap();
    match observer_reply(res) {
        Ok(url) => assert_eq!(parts(&url).0, SocketAddr::from(([127, 0, 0, 1], 8080))),
        // Test hosts can already have a service on the documented default port.
        Err(error) => {
            assert!(error.contains("127.0.0.1:8080"));
            assert!(TcpListener::bind(("127.0.0.1", 8080)).is_err());
        }
    }
}
#[test]
fn shell_stop_releases_the_port_and_allows_restart() {
    use celc_mir::sum_layout::Value;
    let mut shell = crate::shell::Session::new(Default::default()).unwrap();
    assert_eq!(
        observer_result(shell.submit("observer:stop().").unwrap()),
        Ok(Value::Bool(false))
    );
    let first = observer_reply(shell.submit("observer:start(0).").unwrap()).unwrap();
    let (addr, first_token) = parts(&first);
    assert_eq!(
        observer_result(shell.submit("observer:stop().").unwrap()),
        Ok(Value::Bool(true))
    );
    assert!(TcpListener::bind(addr).is_ok(), "stop must release the port");
    assert_eq!(
        observer_result(shell.submit("observer:stop().").unwrap()),
        Ok(Value::Bool(false))
    );
    let second =
        observer_reply(shell.submit(&format!("observer:start({}).", addr.port())).unwrap()).unwrap();
    assert_eq!(parts(&second).0, addr);
    assert_ne!(parts(&second).1, first_token);
}
#[tokio::test(flavor = "current_thread")]
async fn resident_observer_shares_the_cli_listener_and_observes_its_own_vm() {
    let configured = TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap();
    let config = crate::resident::Config {
        runtime: crate::Runtime {
            observer: Some(configured),
            io: Some(Default::default()),
            ..Default::default()
        },
        ..Default::default()
    };
    let plan = crate::resident::Plan::compile(
        r#"actor Probe{
           on Open()->Result<String,String>{return observer:start(0);}
           on Close()->Result<bool,String>{return observer:stop();}
           on Ping()->u64{return 42;}
           async on Listen()->Result<u64,String>{return await std::net::tcp_listen("127.0.0.1:0");}
           async on Protocol()->Result<u64,String>{return await std::ws::listen("127.0.0.1:0","","");}
        }"#,
        "Probe",
        config,
    )
    .unwrap();
    let mut session = plan.start().unwrap();
    let url = observer_reply(session.request("Open()").unwrap()).unwrap();
    let (addr, token) = parts(&url);
    assert_eq!(addr, configured);
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/stream"))
        .await
        .unwrap();
    ws.send(Message::text(json!({"token":token}).to_string()))
        .await
        .unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap().to_text().unwrap(),
        r#"{"auth":true}"#
    );
    ws.send(Message::text(r#"{"view":"actors"}"#))
        .await
        .unwrap();
    let page = ws.next().await.unwrap().unwrap();
    let page: Json = serde_json::from_str(page.to_text().unwrap()).unwrap();
    assert_eq!(page["metrics"][0], 1);
    assert_eq!(page["rows"][0]["cells"][1], "Probe");
    assert_eq!(page["rows"][0]["cells"].as_array().unwrap().len(), 4);
    let actor = page["rows"][0]["cells"][0].clone();
    let mut trace = json!({"v":2,"view":"trace","watch":true,"actor":actor});
    assert!(request_view(&mut ws, &trace).await["rows"]
        .as_array()
        .unwrap()
        .is_empty());
    for (call, view) in [("Listen()", "sockets"), ("Protocol()", "ports")] {
        use celc_mir::sum_layout::Value;
        let run = session.request(call).unwrap();
        assert_eq!(run.outcome.error, None);
        let Some(Value::Ok(handle)) = run.outcome.reply else {
            panic!("failed to open {view}")
        };
        let Value::U64(id) = *handle else {
            panic!("unexpected handle")
        };
        let events = request_view(&mut ws, &trace).await;
        let events = events["rows"].as_array().unwrap();
        assert!(
            events
                .iter()
                .any(|r| r["cells"][2] == actor && r["cells"][3] == "admit"),
            "{events:?}"
        );
        let resources = request_view(&mut ws, &json!({"v":2,"view":view})).await;
        let id_text = id.to_string();
        let cells = &resources["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["cells"][0] == id_text)
            .expect("live handle")["cells"];
        if view == "sockets" {
            assert_eq!(cells[1], actor);
            assert_eq!(cells[3], "listener");
            assert!(cells[4].as_str().unwrap().starts_with("127.0.0.1:"));
            assert_eq!(cells[10], "IPv4");
        } else {
            assert_eq!(cells[2], actor);
        }
        // Changing tabs releases this connection's capture; starting again sees a fresh ring.
        assert!(request_view(&mut ws, &trace).await["rows"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    trace["watch"] = false.into();
    assert!(request_view(&mut ws, &trace).await["rows"]
        .as_array()
        .unwrap()
        .is_empty());
    let actors = request_view(&mut ws, &json!({"v":2,"view":"actors"})).await;
    assert!(actors.get("metrics").is_none());
    assert_eq!(actors["rows"][0]["id"], actor);
    use celc_mir::sum_layout::Value;
    assert_eq!(
        observer_result(session.request("Close()").unwrap()),
        Ok(Value::Bool(true))
    );
    let closed = timeout(Duration::from_secs(3), ws.next()).await.unwrap();
    assert!(matches!(closed, None | Some(Err(_)) | Some(Ok(Message::Close(_)))));
    let ping = session.request("Ping()").unwrap();
    assert_eq!(ping.outcome.error, None);
    assert_eq!(ping.outcome.reply, Some(Value::U64(42)));
    let restarted = observer_reply(session.request("Open()").unwrap()).unwrap();
    session.shutdown();
    assert!(
        TcpListener::bind(parts(&restarted).0).is_ok(),
        "resident shutdown must release the port"
    );
}
async fn request_view(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    query: &Json,
) -> Json {
    for _ in 0..8 {
        ws.send(Message::text(query.to_string())).await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let page: Json = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        if page.get("error").is_none() {
            return page;
        }
        assert!(page["error"].as_str().unwrap().contains("busy"), "{page}");
    }
    panic!("busy for eight consecutive samples of {}", query["view"])
}

#[tokio::test(flavor = "current_thread")]
async fn web_shell_keeps_definitions_on_one_authenticated_connection() {
    let mut vm = Vm::new(1, 128).unwrap();
    let service = Service::attach(&vm, Default::default()).unwrap();
    let owner = Registration::new(&service, None);
    let url = owner.starter()(0).unwrap();
    let (addr, token) = parts(&url);
    let connect = || async {
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/stream"))
            .await.unwrap();
        socket.send(Message::text(json!({"token": token}).to_string())).await.unwrap();
        assert_eq!(socket.next().await.unwrap().unwrap().to_text().unwrap(), r#"{"auth":true}"#);
        socket
    };
    let eval = |source: &str| json!({"v": 2, "view": "shell", "op": "eval", "source": source});
    let mut first = connect().await;
    let mut second = connect().await;
    let definition = eval("double(n: i64): i64 -> n * 2.");
    assert_eq!(request_view(&mut first, &definition).await["ok"], true);
    let call = eval("double(21).");
    assert_eq!(request_view(&mut second, &call).await["ok"], false);

    // A normal sample or an over-length input must not lose successful definitions.
    assert!(request_view(&mut first, &json!({"v":2,"view":"system"})).await["groups"].is_array());
    assert_eq!(request_view(&mut first, &eval(&"长".repeat(683))).await["ok"], false);
    let result = request_view(&mut first, &call).await;
    assert_eq!(result["ok"], true, "{result}");
    assert!(result["output"].as_str().unwrap().contains("42"));
    assert_eq!(request_view(&mut first, &json!({"v":2,"view":"shell","op":"reset"})).await["ok"], true);
    assert_eq!(request_view(&mut first, &call).await["ok"], false);
    drop(owner);
    service.shutdown();
    vm.shutdown();
}
#[test]
fn concurrent_start_shares_one_listener_and_cannot_restart_a_stopped_vm() {
    let mut vm = Vm::new(1, 128).unwrap();
    let service = Service::attach(&vm, Default::default()).unwrap();
    let owner = Registration::new(&service, None);
    let urls = std::thread::scope(|scope| {
        let handles = (0..8)
            .map(|_| {
                let start = owner.starter();
                scope.spawn(move || start(0).unwrap())
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<std::collections::HashSet<_>>()
    });
    assert_eq!(urls.len(), 1);
    let late = owner.starter();
    drop(owner);
    assert!(late(0).is_err());
    service.shutdown();
    vm.shutdown();
}
#[test]
fn pagination_bursts_remain_bounded_after_idle() {
    let now = tokio::time::Instant::now();
    let mut next = now;
    for _ in 0..4 {
        assert_eq!(reserve_sample(&mut next, now), now);
    }
    for i in 1..12 {
        assert_eq!(reserve_sample(&mut next, now), now + SAMPLE_INTERVAL * i);
    }
    let idle = now + Duration::from_secs(60);
    for _ in 0..4 {
        assert_eq!(reserve_sample(&mut next, idle), idle);
    }
    assert_eq!(reserve_sample(&mut next, idle), idle + SAMPLE_INTERVAL);
}
#[tokio::test(flavor = "current_thread")]
async fn packaged_page_authentication_and_live_cursor() {
    let expected = include_str!("../../celc-project/assets/observer.html").replace("\r\n", "\n");
    assert_eq!(page(None).unwrap().as_ref(), expected);
    let mut vm = Vm::new(1, 128).unwrap();
    let service = Service::attach(
        &vm,
        Config {
            max_actors: 128,
            ..Default::default()
        },
    )
    .unwrap();
    let ast =
        celc_parser::parse("actor Leaf{state{v:u64=0;}on Get()->u64{return state.v;}}").unwrap();
    let plan = Arc::new(Plan::compile(&ast, "Leaf", 1).unwrap());
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    for _ in 0..55 {
        service.spawn(plan.clone(), image.clone(), 0).unwrap();
    }
    let module = "module std_observer_assets; pub fn page()->String{return \"packaged-ui\";}";
    let server = listen(
        "127.0.0.1:0".parse().unwrap(),
        service.observer(),
        Default::default(),
        Some(module),
        Default::default(),
    )
    .unwrap();
    let (addr, token) = server
        .url
        .strip_prefix("http://")
        .unwrap()
        .split_once("/#")
        .unwrap();
    let mut http = TcpStream::connect(addr).await.unwrap();
    http.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut body = String::new();
    http.read_to_string(&mut body).await.unwrap();
    assert!(body.ends_with("packaged-ui"));
    let url = format!("ws://{addr}/stream");
    let (mut bad, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    bad.send(Message::text(r#"{"token":"bad"}"#)).await.unwrap();
    assert!(
        matches!(bad.next().await,Some(Ok(Message::Close(Some(frame)))) if frame.code==CloseCode::Policy)
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(Message::text(json!({"token":token}).to_string()))
        .await
        .unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap().to_text().unwrap(),
        r#"{"auth":true}"#
    );
    let mut cursor = Json::Null;
    let mut ids = std::collections::BTreeSet::new();
    for n in [PAGE, 55 - PAGE] {
        ws.send(Message::text(
            json!({"view":"actors","cursor":cursor}).to_string(),
        ))
        .await
        .unwrap();
        let reply = ws.next().await.unwrap().unwrap();
        let data: Json = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        assert_eq!(data["metrics"][0], 55);
        let rows = data["rows"].as_array().unwrap();
        assert_eq!(rows.len(), n);
        for row in rows {
            assert!(ids.insert(row["cells"][0].to_string()));
        }
        cursor = data["next"].clone();
    }
    assert!(cursor.is_null());
    assert_eq!(ids.len(), 55);
    drop(server);
    service.shutdown();
    vm.shutdown();
}

#[tokio::test(flavor = "current_thread")]
async fn v2_rich_views_sorting_detail_state_trace_filter_and_stop_actor() {
    let mut vm = Vm::new(2, 128).unwrap();
    let service = Service::attach(
        &vm,
        Config {
            max_actors: 128,
            ..Default::default()
        },
    )
    .unwrap();
    let ast = celc_parser::parse(
        "actor Counter{state{count:u64=42;label:String=\"alpha\";}on Inc(n:u64)->u64{state.count+=n;return state.count;}}",
    )
    .unwrap();
    let plan = Arc::new(Plan::compile(&ast, "Counter", 1).unwrap());
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let a1 = service.spawn(plan.clone(), image.clone(), 0).unwrap();
    let a2 = service.spawn(plan.clone(), image.clone(), 0).unwrap();
    let id1 = a1.id();
    let id2 = a2.id();
    let server = listen(
        "127.0.0.1:0".parse().unwrap(),
        service.observer(),
        Arc::new(service.observer().type_names()),
        None,
        Default::default(),
    )
    .unwrap();
    let (addr, token) = parts(&server.url);
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/stream"))
        .await
        .unwrap();
    ws.send(Message::text(json!({"token":token}).to_string()))
        .await
        .unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap().to_text().unwrap(),
        r#"{"auth":true}"#
    );

    // 1. System view keeps 5 groups and exposes lifecycle stats
    let sys = request_view(&mut ws, &json!({"v":2,"view":"system"})).await;
    assert_eq!(sys["groups"].as_array().unwrap().len(), 5);

    // 2. Load view exposes >= 7 charts including active actors
    let load = request_view(&mut ws, &json!({"v":2,"view":"load"})).await;
    assert!(load["charts"].as_array().unwrap().len() >= 7);

    // 3. Memory view exposes breakdown bar data
    let mem = request_view(&mut ws, &json!({"v":2,"view":"memory"})).await;
    assert!(!mem["breakdown"].as_array().unwrap().is_empty());

    // 4. Actors v2 query supports sorting and filtering
    let actors_desc = request_view(
        &mut ws,
        &json!({"v":2,"view":"actors","sort":"id","dir":"desc","q":"Counter"}),
    )
    .await;
    let rows = actors_desc["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], id2.to_string());
    assert_eq!(rows[1]["id"], id1.to_string());

    // 5. Detail view returns live state field values + relations
    let detail = request_view(
        &mut ws,
        &json!({"v":2,"view":"detail","actor":id1.to_string()}),
    )
    .await;
    let state_fields = detail["state"].as_array().unwrap();
    assert_eq!(detail["stackStatus"]["state"], "idle");
    assert_eq!(detail["stackStatus"]["depth"], 0);
    assert_eq!(detail["rows"], json!([]));
    assert!(state_fields
        .iter()
        .any(|f| f[0] == "count" && f[1] == "42"));
    assert!(state_fields
        .iter()
        .any(|f| f[0] == "label" && f[1] == "\"alpha\""));
    assert!(detail["relations"].is_object());
    for (section, key) in [
        ("overview", "groups"),
        ("messages", "queue"),
        ("dictionary", "pdict"),
        ("stack", "rows"),
        ("state", "state"),
    ] {
        let part = request_view(
            &mut ws,
            &json!({"v":2,"view":"detail","actor":id1.to_string(),"section":section}),
        )
        .await;
        assert_eq!(part[key], detail[key]);
        for preview in ["state", "queue", "pdict"] {
            assert_eq!(part.get(preview).is_some(), key == preview);
        }
        assert_eq!(part.get("relations").is_some(), section == "overview");
    }
    let load = request_view(&mut ws, &json!({"v":2,"view":"load","cursor":"1"})).await;
    let clocks = load["schedulerCpu"]["threads"].as_array().unwrap();
    assert_eq!(clocks.len(), 2);
    assert_eq!(load["rows"].as_array().unwrap().len(), 1);
    assert_eq!(load["rows"][0]["cells"][0], 1);
    assert_eq!(&load["rows"][0]["cpu"], &clocks[1]);

    // 6. Names & tree views respond cleanly
    let names_view = request_view(&mut ws, &json!({"v":2,"view":"names"})).await;
    assert!(names_view["rows"].is_array());
    let tree_view = request_view(&mut ws, &json!({"v":2,"view":"tree"})).await;
    assert!(tree_view["tree"].is_array());

    // 7. Stop actor action stops id2 cleanly
    let stop = request_view(
        &mut ws,
        &json!({"v":2,"action":"stop_actor","actor":id2.to_string()}),
    )
    .await;
    assert_eq!(stop["action"], "stop_actor");
    assert_eq!(stop["stopped"], true);

    drop(ws);
    drop(server);
    service.shutdown();
    vm.shutdown();
}

#[tokio::test(flavor = "current_thread")]
async fn crash_dump_view_and_export_action() {
    let html = page(None).expect("observer HTML page");
    assert!(html.contains("Crash Dump"));
    assert!(html.contains("export_dump"));
    assert!(html.contains("renderCrashDump"));

    let mut vm = Vm::new(2, 64).unwrap();
    let service = Service::attach(&vm, Config::default()).unwrap();
    let ast = celc_parser::parse("actor Counter{state{count:u64=1;}on Inc(n:u64)->u64{state.count+=n;return state.count;}}").unwrap();
    let plan = Arc::new(Plan::compile(&ast, "Counter", 1).unwrap());
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let _actor = service.spawn(plan, image, 0).unwrap();
    let server = listen(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        service.observer(),
        Arc::new(service.observer().type_names()),
        None,
        Default::default(),
    )
    .unwrap();
    let (addr, token) = parts(&server.url);
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/stream"))
        .await
        .unwrap();
    ws.send(Message::text(json!({"token":token}).to_string()))
        .await
        .unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap().to_text().unwrap(),
        r#"{"auth":true}"#
    );

    let tab_view = request_view(&mut ws, &json!({"v":2,"view":"crashdump"})).await;
    assert!(tab_view["groups"].is_array());
    assert!(tab_view["statusBar"].is_object());

    let exported = request_view(
        &mut ws,
        &json!({"v":2,"action":"export_dump","reason":"observer test"}),
    )
    .await;
    assert_eq!(exported["action"], "export_dump");
    let dump = &exported["dump"];
    assert_eq!(dump["format_version"], crate::crash_dump::FORMAT_VERSION);
    assert_eq!(dump["kind"], crate::crash_dump::KIND_HEALTHY_SNAPSHOT);
    assert_eq!(dump["reason"], "observer test");
    assert!(dump["vm"].is_object());
    let serialized = serde_json::to_string(dump).unwrap();
    assert!(crate::crash_dump::parse_dump(&serialized).is_ok());

    drop(ws);
    drop(server);
    service.shutdown();
    vm.shutdown();
}

#[tokio::test]
async fn metrics_endpoints_require_auth_and_export_prometheus_and_json() {
    let mut vm = Vm::new(2, 64).unwrap();
    let service = Service::attach(&vm, Config::default()).unwrap();
    let ast = celc_parser::parse("actor Counter{state{count:u64=1;}on Inc(n:u64)->u64{state.count+=n;return state.count;}}").unwrap();
    let plan = Arc::new(Plan::compile(&ast, "Counter", 1).unwrap());
    let image = Arc::new(CodeImage::new(1, [0; 32], 1, ()));
    let _actor = service.spawn(plan, image, 0).unwrap();
    let server = listen(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        service.observer(),
        Arc::new(service.observer().type_names()),
        None,
        Default::default(),
    )
    .unwrap();
    let (addr, token) = parts(&server.url);

    let fetch = |req: String| async move {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        String::from_utf8(buf).unwrap()
    };

    // 1. Unauthenticated /metrics must fail with 401
    let unauth = fetch(format!("GET /metrics HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
    assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "got: {unauth}");

    // 2. Bearer-authenticated /metrics returns Prometheus exposition format
    let prom = fetch(format!(
        "GET /metrics HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    ))
    .await;
    assert!(prom.starts_with("HTTP/1.1 200 OK\r\n"), "got: {prom}");
    assert!(prom.contains("text/plain; version=0.0.4"));
    for needle in [
        "cel_actors_total ",
        "cel_tables_rows_total ",
        "cel_tables_bytes_total ",
        "cel_mailbox_pending_messages_total ",
        "cel_mailbox_pending_max ",
        "cel_scheduler_workers 2",
        "cel_scheduler_run_queue_depth ",
        "cel_waits_pending ",
        "cel_io_inflight ",
        "cel_io_sockets 0",
        "cel_mailbox_sample_available 1",
    ] {
        assert!(prom.contains(needle), "missing `{needle}` in:\n{prom}");
    }

    // 3. Query-token-authenticated /metrics.json returns structured schema v1 JSON
    let json_resp = fetch(format!(
        "GET /metrics.json?token={token} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    ))
    .await;
    assert!(json_resp.starts_with("HTTP/1.1 200 OK\r\n"), "got: {json_resp}");
    let body = json_resp.split_once("\r\n\r\n").unwrap().1;
    let v: Json = serde_json::from_str(body).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["scheduler"]["workers"], 2);
    assert!(v["mailbox"]["pending_max"].is_u64());
    assert!(v["waits"]["pending"].is_u64());
    assert!(v["io"]["inflight"].is_u64());
    assert_eq!(v["io"]["sockets"], 0);
    assert_eq!(v["mailbox"]["sampled"], true);

    // 4. Unauthenticated /actors/top and /actors/1 must fail with 401
    let unauth_top = fetch(format!("GET /actors/top HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
    assert!(unauth_top.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "got: {unauth_top}");
    let unauth_detail = fetch(format!("GET /actors/1 HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")).await;
    assert!(unauth_detail.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "got: {unauth_detail}");

    // 5. Authenticated /actors/top returns sorted actors JSON
    let top_resp = fetch(format!(
        "GET /actors/top?sort=mailbox&limit=5&token={token} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    ))
    .await;
    assert!(top_resp.starts_with("HTTP/1.1 200 OK\r\n"), "got: {top_resp}");
    let top_v: Json = serde_json::from_str(top_resp.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(top_v["sort"], "mailbox");
    assert_eq!(top_v["limit"], 5);
    assert!(top_v["actors"].as_array().is_some_and(|arr| !arr.is_empty()));
    let first_id = top_v["actors"][0]["id"].as_u64().unwrap();

    // 6. Authenticated /actors/<id> returns detail + relations + supervision snapshot
    let detail_resp = fetch(format!(
        "GET /actors/{first_id} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    ))
    .await;
    assert!(detail_resp.starts_with("HTTP/1.1 200 OK\r\n"), "got: {detail_resp}");
    let detail_v: Json = serde_json::from_str(detail_resp.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(detail_v["id"], first_id);
    assert!(detail_v["relations"].is_object());
    assert!(detail_v["supervision"]["strategy"].is_string());

    // 7. Unknown actor returns 404
    let missing_resp = fetch(format!(
        "GET /actors/999999999?token={token} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    ))
    .await;
    assert!(missing_resp.starts_with("HTTP/1.1 404 Not Found\r\n"), "got: {missing_resp}");

    drop(server);
    service.shutdown();
    vm.shutdown();
}
