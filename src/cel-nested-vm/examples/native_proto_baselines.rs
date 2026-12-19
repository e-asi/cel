//! Native Rust baselines for TLS (`cel-tls`), HTTP/2 (`h2`), and HTTP/3 (`quinn`+`h3`)
//! matching the exact scenarios in `cel_multi_protocol_bench.rs`.
use bytes::{Buf, Bytes};
use http::{Request, Response, StatusCode};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::Arc,
    thread,
    time::Instant,
};

const CERT: &str = include_str!("../../../examples/http-service/tls/cert.pem");
const KEY: &str = include_str!("../../../examples/http-service/tls/key.pem");
const CA: &str = include_str!("../../../examples/http-service/tls/ca.pem");

fn bench_tls_1mb_native() {
    let srv_cfg = cel_tls::server_config(CERT.as_bytes(), KEY.as_bytes()).unwrap();
    let cli_cfg = cel_tls::client_config_with_ca(CA.as_bytes()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let rounds = 32usize;
    let chunk_size = 1024 * 1024usize;
    let target = rounds * chunk_size;

    let srv = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_nodelay(true).unwrap();
        let mut tls = cel_tls::accept(&srv_cfg, tcp).unwrap();
        let mut buf = vec![0u8; 65536];
        let mut total = 0usize;
        while total < target {
            let n = tls.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            total += n;
        }
        tls.write_all(b"OK").unwrap();
        tls.flush().unwrap();
        total
    });

    let tcp = TcpStream::connect(addr).unwrap();
    tcp.set_nodelay(true).unwrap();
    let mut cli = cel_tls::connect(&cli_cfg, "localhost", tcp).unwrap();
    let payload = vec![66u8; chunk_size];

    let t0 = Instant::now();
    for _ in 0..rounds {
        cli.write_all(&payload).unwrap();
    }
    cli.flush().unwrap();
    let mut ack = [0u8; 2];
    cli.read_exact(&mut ack).unwrap();
    assert_eq!(&ack, b"OK");
    let elapsed = t0.elapsed();
    assert_eq!(srv.join().unwrap(), target);
    let ms = elapsed.as_secs_f64() * 1e3;
    let mb_s = 32.0 / elapsed.as_secs_f64();
    println!(
        "{{\"proto\":\"tls_rust_native\",\"scenario\":\"1mb_x32\",\"mb\":32,\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
    );
}

async fn bench_h2_native() {
    // 1. get_1conn_500req
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = 500usize;
        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tcp.set_nodelay(true).unwrap();
            let mut conn = h2::server::Builder::new()
                .initial_window_size(2 * 1024 * 1024)
                .initial_connection_window_size(16 * 1024 * 1024)
                .max_frame_size(256 * 1024)
                .max_send_buffer_size(2 * 1024 * 1024)
                .handshake::<_, Bytes>(tcp)
                .await
                .unwrap();
            let mut n = 0usize;
            while let Some(res) = conn.accept().await {
                let (_req, mut respond) = res.unwrap();
                let resp = Response::builder().status(StatusCode::OK).body(()).unwrap();
                let _ = respond.send_response(resp, true).unwrap();
                n += 1;
                if n == count {
                    break;
                }
            }
            let _ = std::future::poll_fn(|cx| conn.poll_closed(cx)).await;
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let (sender, conn) = h2::client::Builder::new()
            .initial_window_size(2 * 1024 * 1024)
            .initial_connection_window_size(16 * 1024 * 1024)
            .max_frame_size(256 * 1024)
            .max_send_buffer_size(2 * 1024 * 1024)
            .enable_push(false)
            .handshake::<_, Bytes>(tcp)
            .await
            .unwrap();
        let drv = tokio::spawn(async move {
            let _ = conn.await;
        });

        let t0 = Instant::now();
        for _ in 0..count {
            let mut s = sender.clone().ready().await.unwrap();
            let req = Request::get("http://localhost/ping").body(()).unwrap();
            let (resp_fut, _) = s.send_request(req, true).unwrap();
            let resp = resp_fut.await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        let elapsed = t0.elapsed();
        drop(sender);
        drv.abort();
        let _ = srv.await;
        let ms = elapsed.as_secs_f64() * 1e3;
        let qps = count as f64 / elapsed.as_secs_f64();
        println!(
            "{{\"proto\":\"http2_rust_native\",\"scenario\":\"get_1conn_500req\",\"ops\":{count},\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
        );
    }

    // 2. post_1mb_x32
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = 32usize;
        let payload = Bytes::from(vec![67u8; 1024 * 1024]);
        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tcp.set_nodelay(true).unwrap();
            let mut conn = h2::server::Builder::new()
                .initial_window_size(2 * 1024 * 1024)
                .initial_connection_window_size(16 * 1024 * 1024)
                .max_frame_size(256 * 1024)
                .max_send_buffer_size(2 * 1024 * 1024)
                .handshake::<_, Bytes>(tcp)
                .await
                .unwrap();
            let total = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut tasks = Vec::with_capacity(count);
            while let Some(res) = conn.accept().await {
                let (req, mut respond) = res.unwrap();
                let t = Arc::clone(&total);
                tasks.push(tokio::spawn(async move {
                    let mut body = req.into_body();
                    while let Some(chunk) = body.data().await {
                        let c = chunk.unwrap();
                        t.fetch_add(c.len(), std::sync::atomic::Ordering::Relaxed);
                        body.flow_control().release_capacity(c.len()).unwrap();
                    }
                    let resp = Response::builder().status(StatusCode::OK).body(()).unwrap();
                    let mut send = respond.send_response(resp, false).unwrap();
                    send.send_data(Bytes::from_static(b"ok"), true).unwrap();
                }));
                if tasks.len() == count {
                    break;
                }
            }
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(200),
                std::future::poll_fn(|cx| conn.poll_closed(cx)),
            ).await;
            for h in tasks {
                let _ = h.await;
            }
            total.load(std::sync::atomic::Ordering::Relaxed)
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let (sender, conn) = h2::client::Builder::new()
            .initial_window_size(2 * 1024 * 1024)
            .initial_connection_window_size(16 * 1024 * 1024)
            .max_frame_size(256 * 1024)
            .max_send_buffer_size(2 * 1024 * 1024)
            .enable_push(false)
            .handshake::<_, Bytes>(tcp)
            .await
            .unwrap();
        let drv = tokio::spawn(async move {
            let _ = conn.await;
        });

        let t0 = Instant::now();
        for _ in 0..count {
            let mut s = sender.clone().ready().await.unwrap();
            let req = Request::post("http://localhost/upload").body(()).unwrap();
            let (resp_fut, mut send) = s.send_request(req, false).unwrap();
            let mut rem = payload.clone();
            while !rem.is_empty() {
                send.reserve_capacity((64 * 1024).min(rem.len()));
                let cap = std::future::poll_fn(|cx| send.poll_capacity(cx))
                    .await
                    .unwrap()
                    .unwrap();
                let chunk = rem.split_to(cap.min(rem.len()));
                send.send_data(chunk, rem.is_empty()).unwrap();
            }
            let resp = resp_fut.await.unwrap();
            let mut body = resp.into_body();
            while let Some(chunk) = body.data().await {
                let c = chunk.unwrap();
                body.flow_control().release_capacity(c.len()).unwrap();
            }
        }
        let elapsed = t0.elapsed();
        drop(sender);
        drv.abort();
        assert_eq!(srv.await.unwrap(), count * 1024 * 1024);
        let ms = elapsed.as_secs_f64() * 1e3;
        let mb_s = count as f64 / elapsed.as_secs_f64();
        println!(
            "{{\"proto\":\"http2_rust_native\",\"scenario\":\"post_1mb_x32\",\"mb\":{count},\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
        );
    }
}

async fn bench_h3_native() {
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(4096u32.into())
        .max_concurrent_uni_streams(8u32.into())
        .stream_receive_window((2 * 1024 * 1024u32).into())
        .receive_window((16 * 1024 * 1024u32).into())
        .send_window(16 * 1024 * 1024)
        .datagram_receive_buffer_size(None)
        .datagram_send_buffer_size(0);
    let transport = Arc::new(transport);

    let mut srv_tls = cel_tls::server_config(CERT.as_bytes(), KEY.as_bytes()).unwrap();
    Arc::make_mut(&mut srv_tls).alpn_protocols = vec![b"h3".to_vec()];
    let srv_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(srv_tls).unwrap();
    let mut srv_cfg = quinn::ServerConfig::with_crypto(Arc::new(srv_crypto));
    srv_cfg.transport_config(Arc::clone(&transport));

    let mut cli_tls = cel_tls::client_config_with_ca(CA.as_bytes()).unwrap();
    Arc::make_mut(&mut cli_tls).alpn_protocols = vec![b"h3".to_vec()];
    let cli_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(cli_tls).unwrap();
    let mut cli_cfg = quinn::ClientConfig::new(Arc::new(cli_crypto));
    cli_cfg.transport_config(Arc::clone(&transport));

    // 1. get_1conn_300req
    {
        let ep_srv = quinn::Endpoint::server(srv_cfg.clone(), "127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = ep_srv.local_addr().unwrap();
        let count = 300usize;
        let srv = tokio::spawn(async move {
            let conn = ep_srv.accept().await.unwrap().await.unwrap();
            let mut h3_srv: h3::server::Connection<_, Bytes> = h3::server::builder()
                .build(h3_quinn::Connection::new(conn))
                .await
                .unwrap();
            for _ in 0..count {
                let resolver = h3_srv.accept().await.unwrap().unwrap();
                let (_req, mut stream) = resolver.resolve_request().await.unwrap();
                let resp = Response::builder().status(StatusCode::OK).body(()).unwrap();
                stream.send_response(resp).await.unwrap();
                stream.finish().await.unwrap();
            }
            let _ = h3_srv.accept().await;
        });

        let ep_cli = quinn::Endpoint::client("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let conn = ep_cli.connect_with(cli_cfg.clone(), addr, "localhost").unwrap().await.unwrap();
        let (mut driver, mut sender) = h3::client::builder()
            .build::<_, _, Bytes>(h3_quinn::Connection::new(conn))
            .await
            .unwrap();
        let drv = tokio::spawn(async move { driver.wait_idle().await; });

        let t0 = Instant::now();
        for _ in 0..count {
            let req = Request::get("https://localhost/ping").body(()).unwrap();
            let mut stream = sender.send_request(req).await.unwrap();
            stream.finish().await.unwrap();
            let resp = stream.recv_response().await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        let elapsed = t0.elapsed();
        drv.abort();
        let _ = srv.await;
        let ms = elapsed.as_secs_f64() * 1e3;
        let qps = count as f64 / elapsed.as_secs_f64();
        println!(
            "{{\"proto\":\"http3_rust_native\",\"scenario\":\"get_1conn_300req\",\"ops\":{count},\"elapsed_ms\":{ms:.2},\"qps\":{qps:.1}}}"
        );
    }

    // 2. post_1mb_x16
    {
        let ep_srv = quinn::Endpoint::server(srv_cfg, "127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let addr = ep_srv.local_addr().unwrap();
        let count = 16usize;
        let payload = Bytes::from(vec![68u8; 1024 * 1024]);
        let srv = tokio::spawn(async move {
            let conn = ep_srv.accept().await.unwrap().await.unwrap();
            let mut h3_srv: h3::server::Connection<_, Bytes> = h3::server::builder()
                .build(h3_quinn::Connection::new(conn))
                .await
                .unwrap();
            let mut total = 0usize;
            for _ in 0..count {
                let resolver = h3_srv.accept().await.unwrap().unwrap();
                let (_req, mut stream) = resolver.resolve_request().await.unwrap();
                while let Some(chunk) = stream.recv_data().await.unwrap() {
                    total += chunk.remaining();
                }
                let resp = Response::builder().status(StatusCode::OK).body(()).unwrap();
                stream.send_response(resp).await.unwrap();
                stream.send_data(Bytes::from_static(b"ok")).await.unwrap();
                stream.finish().await.unwrap();
            }
            let _ = h3_srv.accept().await;
            total
        });

        let ep_cli = quinn::Endpoint::client("127.0.0.1:0".parse::<SocketAddr>().unwrap()).unwrap();
        let conn = ep_cli.connect_with(cli_cfg, addr, "localhost").unwrap().await.unwrap();
        let (mut driver, mut sender) = h3::client::builder()
            .build::<_, _, Bytes>(h3_quinn::Connection::new(conn))
            .await
            .unwrap();
        let drv = tokio::spawn(async move { driver.wait_idle().await; });

        let t0 = Instant::now();
        for _ in 0..count {
            let req = Request::post("https://localhost/upload").body(()).unwrap();
            let mut stream = sender.send_request(req).await.unwrap();
            stream.send_data(payload.clone()).await.unwrap();
            stream.finish().await.unwrap();
            let _resp = stream.recv_response().await.unwrap();
            while let Some(_c) = stream.recv_data().await.unwrap() {}
        }
        let elapsed = t0.elapsed();
        drv.abort();
        assert_eq!(srv.await.unwrap(), count * 1024 * 1024);
        let ms = elapsed.as_secs_f64() * 1e3;
        let mb_s = count as f64 / elapsed.as_secs_f64();
        println!(
            "{{\"proto\":\"http3_rust_native\",\"scenario\":\"post_1mb_x16\",\"mb\":{count},\"elapsed_ms\":{ms:.2},\"mb_per_s\":{mb_s:.1}}}"
        );
    }
}

fn main() {
    bench_tls_1mb_native();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        bench_h2_native().await;
        bench_h3_native().await;
    });
}
