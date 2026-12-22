use std::{io::Write, net::TcpListener};
use celc_mir::sum_layout::Value;

#[test]
fn active_packets_reach_the_controller_mailbox_and_passive_reads_resume() {
    let peer = TcpListener::bind("127.0.0.1:0").unwrap();
    let source=r#"
import std_tcp;
actor Receiver {
 state { socket:u64=0, packets:u64=0, credits:u64=0, eof:u64=0, checksum:u64=0 }
 async on Open(address:String)->Result<bool,String> {
   socket=std::net::tcp_connect(address)?;state.socket=socket;
   return std_tcp:active_n(socket,2,std_tcp::ActivePacket::Packet2,64);
 }
 on TcpEvent(socket:u64,kind:u64,data:Binary) {
   assert(socket==state.socket);
   if kind==0 -> begin state.packets+=1;if len(data)>0 -> begin state.checksum+=data[0]; end end end end
   if kind==1 -> begin state.credits+=1; end end
   if kind==2 -> begin state.eof+=1; end end
 }
 on Status()->u64 {return state.packets+state.credits*10+state.eof*100+state.checksum*1000;}
 async on PassiveRead()->Result<Option<Binary>,String> {return std::net::tcp_read_frame2_timeout(state.socket,64,2000);}
 async on Once()->Result<bool,String> {return std_tcp:active_once(state.socket,std_tcp::ActivePacket::Packet2,64);}
 async on All()->Result<bool,String> {return std_tcp:active(state.socket,std_tcp::ActivePacket::Packet2,64);}
 async on Pause()->Result<bool,String> {return std_tcp:passive(state.socket);}
}

async fn main()->Result<u64,String>{
 child=spawn(Receiver);
 assert(call(child,Receiver::Open("ADDRESS"))?);
 while call(child,Receiver::Status())!=3012 begin await std::time::sleep_ms(1);end
 next=call(child,Receiver::PassiveRead())?;
 case next of Some(data) -> begin assert(len(data)==1);assert(data[0]==5);end; None -> begin assert(false);end end
 assert(call(child,Receiver::Once())?);
 while call(child,Receiver::Status())!=10013 begin await std::time::sleep_ms(1);end
 assert(call(child,Receiver::Pause())?);
 assert(call(child,Receiver::All())?);
 while call(child,Receiver::Status())!=19114 begin await std::time::sleep_ms(1);end
 result=call(child,Receiver::Status());
 stop(child,Receiver);
 return Ok(result);
}"#.replace("ADDRESS",&peer.local_addr().unwrap().to_string());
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
            on Open(address:String, packet:u64)->Result<bool,String> {
                socket=std::net::tcp_connect(address)?;
                return std::net::tcp_set_active(socket,1,0,packet,8);
            }
            on TcpEvent(socket:u64,kind:u64,data:Binary) {
                if kind==0 -> begin assert(len(data)==1);state.result=data[0];end end
                if kind==3 -> begin assert(len(data)>0);state.result=255;end end
            }
            on Status()->u64 { return state.result; }
        }
        fn main()->Result<u64,String> {
            receiver=spawn(Receiver);
            assert(call(receiver,Receiver::Open("ADDRESS",PACKET))?);
            result=call(receiver,Receiver::Status());
            while result==0 {
                std::time::sleep_ms(1),
                result=call(receiver,Receiver::Status())
            }
            stop(receiver,Receiver);
            return Ok(result);
        }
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
        let source = format!("fn main()->Result<bool,String> {{ return std::net::tcp_set_active(0,1,0,{packet},{limit}); }}");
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
