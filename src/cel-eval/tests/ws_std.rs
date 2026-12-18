use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    thread,
    time::{Duration, Instant, SystemTime},
};
use cel_eval::{evaluate_with_runtime, Mode, Options, Runtime};
use cel_nested_vm::std_io::Config;
use celc_mir::sum_layout::Value;

struct Rendezvous(PathBuf);

impl Drop for Rendezvous {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("endpoint.txt"));
        let _ = fs::remove_dir(&self.0);
    }
}

#[test]
fn cer_websocket_session_negotiates_echoes_and_retires_on_receive_timeout() {
    let unique = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root =
        std::env::temp_dir().join(format!("cel-ws-public-{}-{unique}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let directory = Rendezvous(root);
    let rendezvous = directory.0.join("endpoint.txt");
    let peer = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let address: SocketAddr = loop {
            if let Some(addr) = fs::read_to_string(&rendezvous)
                .ok()
                .and_then(|s| s.parse().ok())
            {
                break addr;
            }
            assert!(
                Instant::now() < deadline,
                "CER listener never published its endpoint"
            );
            thread::sleep(Duration::from_millis(5));
        };
        let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        socket.write_all(b"GET /echo HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: Binary.Echo\r\n\r\n").unwrap();
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            socket.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 101 "));
        assert!(head.contains("sec-websocket-protocol: binary.echo\r\n"));
        socket
            .write_all(&[0x82, 0x82, 1, 2, 3, 4, 1, 0xfd])
            .unwrap();
        let mut echo = [0; 4];
        socket.read_exact(&mut echo).unwrap();
        assert_eq!(echo, [0x82, 2, 0, 255]);
        assert_eq!(
            socket.read(&mut byte).unwrap(),
            0,
            "timed-out receive must retire the transport"
        );
    });
    let source = r#"import std_ws; fn main() -> Result<bool,String> {
        listener = std_ws:listen_timeout("127.0.0.1:0","","",2000)?;
        addr = std_ws:local_addr(listener)?;
        std::fs::write_text("endpoint.txt",addr)?;
        protocols: Vec<String> = vec_new();
        vec_push(protocols, "Binary.Echo");
        session = std_ws:accept_protocols_timeout(listener,protocols,3000)?;
        info = std_ws:handshake_info(session)?;
        path = std::text::decode_utf8(info[0])?;
        assert(str_eq(path,"/echo"));
        selected = std::text::decode_utf8(info[1])?;
        assert(str_eq(selected,"Binary.Echo"));
        frame = std_ws:recv(session)?;
        copy = clone(frame);
        opcode = copy[0];
        assert(opcode[0]==2);
        std_ws:send_message(session,2,frame[1])?;
        case std_ws:recv_timeout(session,30) of
            Ok(msg) -> begin assert(false); end;
            Err(reason) -> begin assert(str_contains(reason,"timed out")); end
        end
        assert(not std_ws:close(session)?);
        return std_ws:close(listener);
    }"#;
    let runtime = Runtime {
        io: Some(Config {
            root: directory.0.clone(),
            ..Config::default()
        }),
        ..Runtime::default()
    };
    let result = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime);
    let peer_result = peer.join();
    let outcome = result.unwrap().outcome;
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
    peer_result.unwrap();
}

#[test]
fn a_selected_listener_adopts_the_parent_and_can_be_closed_only_by_its_controller() {
    let source = r#"
        actor Other {
            on Close(id:u64)->Result<bool,String> { return std_ws:close(id); }
        }
        fn listen()->Result<u64,String> { return std_ws:listen("127.0.0.1:0","",""); }
        fn later()->Result<u64,String> {
            std::time::sleep_ms(3000);
            return Err("listener was not selected");
        }
        fn main()->Result<bool,String> {
            id=select(listen(),later())?;
            other=spawn(Other);
            closed=call(other,Other::Close(id));
            assert(case closed of Err(_) -> true; _ -> false end);
            addr=std_ws:local_addr(id)?;
            assert(str_contains(addr,"127.0.0.1:"));
            stop(other,Other);
            return std_ws:close(id);
        }
    "#;
    let runtime = Runtime {
        io: Some(Config::default()),
        ..Runtime::default()
    };
    let outcome = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime)
        .unwrap()
        .outcome;
    assert_eq!(outcome.error, None, "{outcome:?}");
    assert_eq!(outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
}

#[test]
fn closing_a_ws_listener_wakes_an_actor_awaiting_accept() {
    let source = r#"import std_ws;
        actor Acceptor {
            async on Wait(listener:u64)->bool {
                case std_ws:accept_timeout(listener,5000) of
                    Ok(h) -> begin return false; end;
                    Err(reason) -> begin return not str_contains(reason,"timed out"); end
                end
            }
        }
        async fn main()->Result<bool,String> {
            listener=std_ws:listen("127.0.0.1:0","","")?;
            worker=await spawn(Acceptor);
            pending=await request(worker,Acceptor::Wait(listener));
            await std::time::sleep_ms(50);
            assert(std_ws:close(listener)?);
            wake=await receive(pending,Acceptor::Wait,1000);
            await stop(worker,Acceptor);
            case wake of
                Ok(done) -> begin return Ok(case done of Some(result) -> result; None -> false end); end;
                Err(reason) -> begin return Err(reason); end
            end
        }"#;
    let runtime = Runtime {
        io: Some(Config::default()),
        ..Runtime::default()
    };
    let outcome = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime)
        .unwrap()
        .outcome;
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.reply, Some(Value::Ok(Box::new(Value::Bool(true)))));
}

#[test]
fn cer_websocket_direct_poller_echo_2000_frames() {
    let source = r#"
import std_ws;
actor WsEcho {
    async on Serve(listener: u64, count: u64) -> Result<u64, String> {
        session = std_ws:accept_timeout(listener, 5000)?;
        i: u64 = 0;
        while i < count {
            frame = std_ws:recv(session)?;
            std_ws:send_message(session, 2, frame[1])?;
            i += 1;
        }
        _ = std_ws:close(session)?;
        return Ok(i);
    }
}
async fn main() -> Result<u64, String> {
    listener = std_ws:listen_timeout("127.0.0.1:0", "", "", 5000)?;
    addr = std_ws:local_addr(listener)?;
    count: u64 = 2000;
    srv = await spawn(WsEcho);
    pending = await request(srv, WsEcho::Serve(listener, count));
    client = std_ws:connect_timeout(addr, "ws://localhost/echo", "", 5000)?;
    payload = <<69>>;
    while len(payload) < 64 {
        payload = (std::binary::concat(clone(payload), payload))?;
    }
    i: u64 = 0;
    while i < count {
        std_ws:send_message(client, 2, clone(payload))?;
        reply = std_ws:recv(client)?;
        assert(len(reply[1]) == 64);
        i += 1;
    }
    _ = std_ws:close(client)?;
    res = (await receive(pending, WsEcho::Serve, 10000))?;
    _ = std_ws:close(listener)?;
    await stop(srv, WsEcho);
    case res of
        Some(Ok(n)) -> begin return Ok(n); end;
        _ -> begin return Err("echo failed"); end
    end
}
"#;
    let runtime = Runtime {
        io: Some(Config::default()),
        ..Runtime::default()
    };
    let outcome = evaluate_with_runtime(source, Mode::Program, Options::default(), runtime)
        .unwrap()
        .outcome;
    assert_eq!(outcome.error, None, "outcome: {outcome:?}");
    assert_eq!(outcome.reply, Some(Value::Ok(Box::new(Value::U64(2000)))));
}
