use std::{io::Write, net::TcpListener};
use celc_mir::sum_layout::Value;

#[test]
fn active_packets_reach_the_controller_mailbox_and_passive_reads_resume() {
    let peer = TcpListener::bind("127.0.0.1:0").unwrap();
    let source=r#"
import std_tcp.
actor Receiver {
 state { socket:u64=0, packets:u64=0, credits:u64=0, eof:u64=0, checksum:u64=0 }
 async Open(address:String):Result<bool,String> ->
   socket=std::net::tcp_connect(address)?,state.socket=socket,
   return std_tcp:active_n(socket,2,std_tcp::ActivePacket::Packet2,64)
 .
 TcpEvent(socket:u64,kind:u64,data:Binary) ->
   assert(socket==state.socket),
   if kind==0 -> begin state.packets+=1,if len(data)>0 -> begin state.checksum+=data[0] end end end end,
   if kind==1 -> begin state.credits+=1 end end,
   if kind==2 -> begin state.eof+=1 end end
 .
 Status():u64 -> return state.packets+state.credits*10+state.eof*100+state.checksum*1000.
 async PassiveRead():Result<Option<Binary>,String> -> return std::net::tcp_read_frame2_timeout(state.socket,64,2000).
 async Once():Result<bool,String> -> return std_tcp:active_once(state.socket,std_tcp::ActivePacket::Packet2,64).
 async All():Result<bool,String> -> return std_tcp:active(state.socket,std_tcp::ActivePacket::Packet2,64).
 async Pause():Result<bool,String> -> return std_tcp:passive(state.socket).
}

async main():Result<u64,String> ->
 child=spawn(Receiver),
 assert(call(child,Receiver::Open("ADDRESS"))?),
 while call(child,Receiver::Status())!=3012 begin await std::time::sleep_ms(1)end,
 next=call(child,Receiver::PassiveRead())?,
 case next of Some(data) -> begin assert(len(data)==1),assert(data[0]==5)end; None -> begin assert(false)end end,
 assert(call(child,Receiver::Once())?),
 while call(child,Receiver::Status())!=10013 begin await std::time::sleep_ms(1)end,
 assert(call(child,Receiver::Pause())?),
 assert(call(child,Receiver::All())?),
 while call(child,Receiver::Status())!=19114 begin await std::time::sleep_ms(1)end,
 result=call(child,Receiver::Status()),
 stop(child,Receiver),
 return Ok(result)
."#.replace("ADDRESS",&peer.local_addr().unwrap().to_string());
    let writer = std::thread::spawn(move || {
        let (mut socket, _) = peer.accept().unwrap();
        socket
            .write_all(&[0, 1, 3, 0, 0, 0, 1, 5, 0, 1, 7, 0, 1, 9])
            .unwrap();
    });
    let runtime = cel_eval::Runtime {
        io: Some(Default::default()),
        ..Default::default()
    };
    let result = cel_eval::evaluate_with_runtime(
        &source,
        cel_eval::Mode::Program,
        Default::default(),
        runtime,
    )
    .unwrap();
    assert_eq!(result.outcome.error, None);
    assert_eq!(
        result.outcome.reply,
        Some(Value::Ok(Box::new(Value::U64(19114))))
    );
    writer.join().unwrap();
}

#[test]
fn active_raw_line_and_packet4_deliver_data_or_a_framing_error() {
    let source = r#"
        actor Receiver {
            state { result:u64=0 }
            Open(address:String, packet:u64):Result<bool,String> ->
                socket=std::net::tcp_connect(address)?,
                return std::net::tcp_set_active(socket,1,0,packet,8).
            TcpEvent(socket:u64,kind:u64,data:Binary) ->
                if kind==0 -> begin assert(len(data)==1),state.result=data[0] end end,
                if kind==3 -> begin assert(len(data)>0),state.result=255 end end.
            Status():u64 -> return state.result.
        }
        main():Result<u64,String> ->
            receiver=spawn(Receiver),
            assert(call(receiver,Receiver::Open("ADDRESS",PACKET))?),
            result=call(receiver,Receiver::Status()),
            while result==0 {
                std::time::sleep_ms(1),
                result=call(receiver,Receiver::Status())
            },
            stop(receiver,Receiver),
            return Ok(result).
    "#;
    for (packet, bytes, expected) in [
        (0, &[42][..], 42),
        (1, &[42, b'\n'][..], 42),
        (4, &[0, 0, 0, 1, 42][..], 42),
        (4, &[0, 0, 0, 9][..], 255),
    ] {
        let peer = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = peer.local_addr().unwrap().to_string();
        let writer = std::thread::spawn(move || peer.accept().unwrap().0.write_all(bytes).unwrap());
        let program = source
            .replace("ADDRESS", &address)
            .replace("PACKET", &packet.to_string());
        let runtime = cel_eval::Runtime {
            io: Some(Default::default()),
            ..Default::default()
        };
        let result = cel_eval::evaluate_with_runtime(
            &program,
            cel_eval::Mode::Program,
            Default::default(),
            runtime,
        )
        .unwrap();
        assert_eq!(result.outcome.error, None, "{:?}", result.outcome);
        assert_eq!(
            result.outcome.reply,
            Some(Value::Ok(Box::new(Value::U64(expected))))
        );
        writer.join().unwrap();
    }
}

#[test]
fn active_rejects_invalid_packet_and_zero_limit_at_admission() {
    for (packet, limit) in [(3, 32), (0, 0)] {
        let source = format!("main():Result<bool,String> -> return std::net::tcp_set_active(0,1,0,{packet},{limit}) .");
        let runtime = cel_eval::Runtime {
            io: Some(Default::default()),
            ..Default::default()
        };
        let result = cel_eval::evaluate_with_runtime(
            &source,
            cel_eval::Mode::Program,
            Default::default(),
            runtime,
        )
        .unwrap();
        let Some(error) = result.outcome.error else {
            panic!("invalid active options reached the socket controller");
        };
        assert!(format!("{error:?}").contains("invalid socket arguments or byte limits"));
    }
}

#[test]
fn actor_http1_chunked_with_trailers_and_invalid_crlf_rejection() {
    // 1. Valid multi-chunk HTTP/1.1 request with trailer headers decoded inside an Actor
    //    (verifies both Actor HIR inline Copy profile compatibility of `std::http1` and
    //    scalar CRLF/trailer framing logic).
    let peer_ok = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_ok = peer_ok.local_addr().unwrap().to_string();
    let writer_ok = std::thread::spawn(move || {
        let (mut socket, _) = peer_ok.accept().unwrap();
        let raw = concat!(
            "POST /upload HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Transfer-Encoding: chunked\r\n",
            "\r\n",
            "5\r\nhello\r\n",
            "7\r\n world!\r\n",
            "0\r\n",
            "X-Checksum: ok\r\n",
            "\r\n"
        );
        socket.write_all(raw.as_bytes()).unwrap();
    });

    let source_ok = r#"
import std.http1.
import std.string.
import std.tcp.

actor ChunkedReader {
    ReadBody(addr: String): Result<String, String> ->
        sock = tcp:connect(addr)?,
        defer { _ = tcp:close(sock) },
        msg = http1:recv_request(sock, 4096, 2000)?,
        case msg of
            Some(m) -> string:from_binary(m.body);
            None -> Err("unexpected eof")
        end.
}

main(): Result<String, String> ->
    w = spawn(ChunkedReader),
    defer { stop(w, ChunkedReader) },
    call(w, ChunkedReader::ReadBody("ADDR"))
."#.replace("ADDR", &addr_ok);

    let runtime = cel_eval::Runtime {
        io: Some(Default::default()),
        ..Default::default()
    };
    let res_ok = cel_eval::evaluate_with_runtime(
        &source_ok,
        cel_eval::Mode::Program,
        Default::default(),
        runtime,
    )
    .unwrap();
    assert_eq!(res_ok.outcome.error, None, "{:?}", res_ok.outcome);
    assert_eq!(
        res_ok.outcome.reply,
        Some(Value::Ok(Box::new(Value::Text("hello world!".into()))))
    );
    writer_ok.join().unwrap();

    // 2. Malformed chunk terminator (`\rX` instead of `\r\n`) must be rejected cleanly.
    let peer_bad = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_bad = peer_bad.local_addr().unwrap().to_string();
    let writer_bad = std::thread::spawn(move || {
        let (mut socket, _) = peer_bad.accept().unwrap();
        let raw = concat!(
            "POST /upload HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Transfer-Encoding: chunked\r\n",
            "\r\n",
            "5\r\nhello\rX",
            "0\r\n\r\n"
        );
        let _ = socket.write_all(raw.as_bytes());
    });

    let source_bad = source_ok.replace(&addr_ok, &addr_bad);
    let runtime_bad = cel_eval::Runtime {
        io: Some(Default::default()),
        ..Default::default()
    };
    let res_bad = cel_eval::evaluate_with_runtime(
        &source_bad,
        cel_eval::Mode::Program,
        Default::default(),
        runtime_bad,
    )
    .unwrap();
    assert_eq!(res_bad.outcome.error, None, "{:?}", res_bad.outcome);
    assert_eq!(
        res_bad.outcome.reply,
        Some(Value::Err(Box::new(Value::Text("invalid chunk terminator".into()))))
    );
    writer_bad.join().unwrap();
}
