use super::*;
use std::net::TcpStream as Peer;
fn wait(reactor:&mut Reactor,id:u64)->io::Result<Value>{let until=Instant::now()+Duration::from_secs(2);loop{if let Some(done) = reactor.poll(Duration::from_millis(5)).unwrap().into_iter().next(){assert_eq!(done.id,id);return done.result;}assert!(Instant::now()<until);}}
fn request(reactor:&mut Reactor,id:u64,request:Request)->io::Result<Value>{reactor.submit(id,request,Instant::now()+Duration::from_secs(2)).unwrap();wait(reactor,id)}
fn handle(value:Value)->u64{let Value::Handle(value)=value else{panic!("handle expected")};value}
fn listen(reactor:&mut Reactor)->(u64,SocketAddr){let listener=handle(request(reactor,1,Request::Listen("127.0.0.1:0".parse().unwrap())).unwrap());(listener,reactor.address(listener,false).unwrap())}

#[test]
fn packet4_batch_write_interoperates_with_single_frame_reads() {
    let mut reactor = Reactor::new(4, 4).unwrap();
    let (listener, address) = listen(&mut reactor);
    let mut peer = Peer::connect(address).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let socket = handle(request(&mut reactor, 2, Request::Accept(listener)).unwrap());
    let messages = vec![Arc::new(b"one".to_vec()), Arc::new(vec![]), Arc::new(b"two".to_vec())];
    assert!(matches!(
        request(&mut reactor, 3, Request::WriteFrames(socket, messages)).unwrap(),
        Value::Count(6)
    ));
    let mut wire = [0; 18];
    peer.read_exact(&mut wire).unwrap();
    assert_eq!(&wire, b"\0\0\0\x03one\0\0\0\0\0\0\0\x03two");
}

#[test]
fn dropping_the_reactor_closes_retained_direct_tcp_handles() {
    let mut reactor = Reactor::new(2, 4).unwrap();
    let (listener, address) = listen(&mut reactor);
    let mut peer = Peer::connect(address).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let socket = handle(request(&mut reactor, 2, Request::Accept(listener)).unwrap());
    let direct = reactor.direct_tcp(socket).unwrap();
    direct.set_owner(7);

    drop(reactor);

    assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
    assert!(matches!(direct.try_write_frames_partial(7, &[b"late"], 16), DirectWrite::Retry));
}

#[test]
fn direct_tcp_respects_controller_ownership_and_roundtrips_packet4_slab() {
    let mut reactor = Reactor::new(4, 4).unwrap();
    let (listener, address) = listen(&mut reactor);
    let mut peer = Peer::connect(address).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let socket = handle(request(&mut reactor, 2, Request::Accept(listener)).unwrap());
    let direct = reactor.direct_tcp(socket).expect("plain TCP stream exposes DirectTcp");
    direct.set_owner(42);
    // Non-controller is rejected and must fall back to Reactor.
    assert!(direct.try_write_frames(99, &[b"nope"]).is_none());
    // Controller writes directly without Reactor poll.
    assert_eq!(direct.try_write_frames(42, &[b"abc", b"", b"xy"]), Some(5));
    let mut wire = [0u8; 17];
    peer.read_exact(&mut wire).unwrap();
    assert_eq!(&wire, b"\0\0\0\x03abc\0\0\0\0\0\0\0\x02xy");
    // Peer sends two Packet4 frames back; controller reads via single-slab fast path.
    peer.write_all(b"\0\0\0\x04ping\0\0\0\x04pong").unwrap();
    let Some(Some((backing, ranges))) = direct.try_read_frames_slab(42, 1024, 8, 50_000) else {
        panic!("expected direct slab read");
    };
    assert_eq!(ranges.len(), 2);
    assert_eq!(&backing[ranges[0].0 as usize..(ranges[0].0 + ranges[0].1) as usize], b"ping");
    assert_eq!(&backing[ranges[1].0 as usize..(ranges[1].0 + ranges[1].1) as usize], b"pong");
    // Ownership transfer revokes old controller immediately.
    direct.set_owner(77);
    direct.fence();
    assert!(direct.try_write_frames(42, &[b"old"]).is_none());
    assert_eq!(direct.try_write_frames(77, &[b"new"]), Some(3));
}

#[test]
fn direct_raw_read_and_write_reject_non_owner_and_zero_actor_id() {
    let mut reactor = Reactor::new(4, 4).unwrap();
    let (listener, address) = listen(&mut reactor);
    let mut peer = Peer::connect(address).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let socket = handle(request(&mut reactor, 2, Request::Accept(listener)).unwrap());
    let direct = reactor.direct_tcp(socket).expect("plain TCP stream exposes DirectTcp");

    // Unowned socket (owner == 0) must reject even actor_id == 0 and empty writes.
    assert!(matches!(direct.try_write_raw_partial(0, b"nope", 64), DirectWrite::Retry));
    assert!(matches!(direct.try_write_raw_partial(0, b"", 64), DirectWrite::Retry));
    assert!(direct.try_read_raw(0, 64, 0).is_none());

    // Once owned by actor 42, non-owner and 0 are rejected (including empty writes) while owner 42 succeeds.
    direct.set_owner(42);
    assert!(matches!(direct.try_write_raw_partial(99, b"nope", 64), DirectWrite::Retry));
    assert!(matches!(direct.try_write_raw_partial(99, b"", 64), DirectWrite::Retry));
    assert!(matches!(direct.try_write_raw_partial(0, b"nope", 64), DirectWrite::Retry));
    assert!(matches!(direct.try_write_raw_partial(0, b"", 64), DirectWrite::Retry));
    assert!(matches!(direct.try_write_raw_partial(42, b"", 64), DirectWrite::Complete(0)));
    assert!(matches!(direct.try_write_raw_partial(42, b"hello", 64), DirectWrite::Complete(5)));
    let mut buf = [0u8; 5];
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hello");

    peer.write_all(b"world").unwrap();
    assert!(direct.try_read_raw(99, 64, 0).is_none());
    assert!(direct.try_read_raw(0, 64, 0).is_none());
    let received = direct.try_read_raw(42, 64, 50_000).expect("owner direct raw read");
    assert_eq!(&received, b"world");
}

#[test]
fn concurrent_writes_queue_in_order_and_cancel_queued_write_preserves_stream() {
    let mut reactor = Reactor::new(4, 4).unwrap();
    let (listener, address) = listen(&mut reactor);
    let mut peer = Peer::connect(address).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let socket = handle(request(&mut reactor, 2, Request::Accept(listener)).unwrap());
    let deadline = Instant::now() + Duration::from_secs(2);

    // Queue three concurrent writes on the same socket before polling.
    reactor.submit(10, Request::Write(socket, b"first-".to_vec()), deadline).unwrap();
    reactor.submit(11, Request::Write(socket, b"CANCEL-".to_vec()), deadline).unwrap();
    reactor.submit(12, Request::Write(socket, b"third".to_vec()), deadline).unwrap();

    // Cancelling a queued (not-yet-started) write must not close or corrupt the stream.
    assert!(reactor.cancel(11));

    let mut done_ids = Vec::new();
    let until = Instant::now() + Duration::from_secs(2);
    while done_ids.len() < 2 {
        assert!(Instant::now() < until, "timed out waiting for queued writes: {done_ids:?}");
        for c in reactor.poll(Duration::from_millis(5)).unwrap() {
            assert!(c.result.is_ok(), "unexpected error on id {}: {:?}", c.id, c.result);
            done_ids.push(c.id);
        }
    }
    assert_eq!(done_ids, vec![10, 12]);
    assert!(reactor.is_idle(socket));

    let mut received = [0u8; 11];
    peer.read_exact(&mut received).unwrap();
    assert_eq!(&received, b"first-third");
}

#[test]
fn write_queue_enforces_max_queued_writes_bound() {
    let limit = 4;
    let mut reactor = Reactor::new(4, limit + 8).unwrap().with_max_queued_writes(limit);
    let (listener, address) = listen(&mut reactor);
    let _peer = Peer::connect(address).unwrap();
    let socket = handle(request(&mut reactor, 2, Request::Accept(listener)).unwrap());
    let deadline = Instant::now() + Duration::from_secs(2);

    // 1 active write + `limit` queued writes are admitted.
    for i in 0..=(limit as u64) {
        reactor.submit(100 + i, Request::Write(socket, b"x".to_vec()), deadline).unwrap();
    }
    // Next write exceeds the configured per-socket queue bound and fails with WouldBlock.
    let err = reactor
        .submit(1000, Request::Write(socket, b"overflow".to_vec()), deadline)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
}

#[test]
fn packet4_batch_retains_partial_tail_and_limits_complete_frames() {
    let mut buffer = StreamBuf{data: Some(Arc::new(b"\0\0\0\x03one\0\0\0\x02tw\0\0\0\x03".to_vec())), pos: 0, end: 17};
    let mut input = io::Cursor::new(b"end");
    assert!(matches!(read_frames(&mut input, &mut buffer, 3, 8).unwrap(),
        Progress::Complete(Value::Frames(Some(frames))) if frames == [b"one".to_vec()]));
    assert!(matches!(read_frames(&mut input, &mut buffer, 10, 1).unwrap(),
        Progress::Complete(Value::Frames(Some(frames))) if frames == [b"tw".to_vec()]));
    assert!(matches!(read_frames(&mut input, &mut buffer, 10, 8).unwrap(),
        Progress::Complete(Value::Frames(Some(frames))) if frames == [b"end".to_vec()]));
    assert!(matches!(read_frames(&mut input, &mut buffer, 10, 8).unwrap(),
        Progress::Complete(Value::Frames(None))));
}

#[test]
fn packet4_batch_rejects_oversized_length_and_truncated_eof() {
    for (data, error) in [
        (&b"\0\0\0\x05"[..], io::ErrorKind::InvalidData),
        (&b"\0\0\0\x04a"[..], io::ErrorKind::UnexpectedEof),
    ] {
        let Err(actual) = read_frames(&mut io::Cursor::new(data), &mut StreamBuf::default(), 4, 8)
        else { panic!("malformed Packet4 input was accepted") };
        assert_eq!(actual.kind(), error);
    }
}

#[test]
fn one_poll_drives_persistent_sockets_and_exchange_through_multiple_turns() {
    let mut reactor = Reactor::new(2, 4).unwrap();
    let (listener, address) = listen(&mut reactor);
    let deadline = Instant::now() + Duration::from_secs(3);
    let payload = vec![b'x'; 70_000];

    reactor.submit(2, Request::Accept(listener), deadline).unwrap();
    reactor.submit_exchange(2, address, payload.clone(), payload.len(), deadline).unwrap();
    let socket = handle(wait(&mut reactor, 2).unwrap());
    reactor.submit(3, Request::ReadExact(socket, payload.len()), deadline).unwrap();
    assert!(matches!(wait(&mut reactor, 3).unwrap(), Value::Bytes(bytes) if bytes == payload));
    reactor.submit(4, Request::Write(socket, payload.clone()), deadline).unwrap();
    assert!(matches!(wait(&mut reactor, 4).unwrap(), Value::Count(70_000)));
    assert!(reactor.close(socket));

    loop {
        assert!(reactor.poll(Duration::from_millis(5)).unwrap().is_empty());
        let mut completed = reactor.take_exchange_completions();
        if let Some(exchange) = completed.pop() {
            assert_eq!(exchange.id, 2);
            assert_eq!(exchange.result.unwrap(), payload);
            assert!(completed.is_empty());
            break;
        }
        assert!(Instant::now() < deadline, "exchange completion was lost");
    }
    assert_eq!(reactor.resources(), 1);
}

#[test]
fn shared_exchange_poll_respects_deadline_and_cancellation() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut reactor = Reactor::new(1, 1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    reactor.submit_exchange(1, address, vec![], 1, deadline).unwrap();
    assert!(reactor.cancel_exchange(1));
    assert!(!reactor.cancel_exchange(1));

    reactor.submit_exchange(2, address, vec![], 1, Instant::now() + Duration::from_millis(50)).unwrap();
    loop {
        assert!(reactor.poll(Duration::from_millis(100)).unwrap().is_empty());
        if !reactor.exchange_completions.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "exchange timeout was lost");
    }
    assert_eq!(reactor.submit_exchange(3, address, vec![], 1, deadline).unwrap_err().kind(), io::ErrorKind::WouldBlock);
    let completed = reactor.take_exchange_completions();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].id, 2);
    assert_eq!(completed[0].result.as_ref().unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(reactor.take_exchange_completions().is_empty());
}

#[test]
fn frozen_service_unbounded_accept_preserves_listener_deadline_cancellation_and_shutdown(){
 let mut reactor=Reactor::new(8,8).unwrap();let(listener,address)=listen(&mut reactor);
 reactor.submit(2,Request::Accept(listener),Instant::now()+Duration::from_millis(2)).unwrap();
 reactor.accept_unbounded(3,listener).unwrap();
 std::thread::sleep(Duration::from_millis(4));
 let expired=wait(&mut reactor,2);assert!(expired.is_err());assert!(reactor.ids.contains_key(&3));
 let peer=Peer::connect(address).unwrap();let socket=handle(wait(&mut reactor,3).unwrap());drop(peer);reactor.close(socket);
 reactor.accept_unbounded(4,listener).unwrap();assert!(reactor.cancel(4));assert!(reactor.contains(listener));
 reactor.accept_unbounded(5,listener).unwrap();assert!(reactor.interrupt_for_shutdown(5));assert!(reactor.contains(listener));assert!(reactor.is_idle(listener));
 reactor.close(listener);assert_eq!(reactor.resources(),0);
}
#[test]
fn service_lifecycle_shutdown_preserves_completed_packets_and_active_writes(){
 let mut reactor=Reactor::new(8,8).unwrap();let(listener,address)=listen(&mut reactor);
 let deadline=Instant::now()+Duration::from_secs(2);
 reactor.submit(2,Request::Accept(listener),deadline).unwrap();assert!(!reactor.is_idle(listener));
 assert!(reactor.interrupt_for_shutdown(2));assert!(reactor.contains(listener));assert!(reactor.is_idle(listener));
 let mut peer=Peer::connect(address).unwrap();let socket=handle(request(&mut reactor,3,Request::Accept(listener)).unwrap());
 reactor.submit(4,Request::ReadFrame(socket,64),deadline).unwrap();peer.write_all(&[0,0,0,2,b'o',b'k']).unwrap();
 // Stage a completion without publishing it to the caller.
 while reactor.ids.contains_key(&4){reactor.service(socket);assert!(Instant::now()<deadline);std::thread::yield_now();}
 assert!(!reactor.interrupt_for_shutdown(4));
 assert!(matches!(wait(&mut reactor,4).unwrap(),Value::Frame(Some(bytes))if bytes==b"ok"));
 reactor.submit(5,Request::ReadFrame(socket,64),deadline).unwrap();
 reactor.submit(6,Request::Write(socket,vec![1;32]),deadline).unwrap();
 assert!(!reactor.interrupt_for_shutdown(5),"shutdown must not truncate an active write");
 assert!(matches!(wait(&mut reactor,6).unwrap(),Value::Count(32)));
 assert!(reactor.interrupt_for_shutdown(5));assert!(!reactor.contains(socket));
 assert!(reactor.poll(Duration::ZERO).unwrap().is_empty());
}
#[test]
fn persistent_tcp_accept_pool_fragmented_exact_read_and_full_duplex(){
 let mut reactor=Reactor::new(8,8).unwrap();let(listener,address)=listen(&mut reactor);let deadline=Instant::now()+Duration::from_secs(2);
 reactor.submit(2,Request::Accept(listener),deadline).unwrap();reactor.submit(3,Request::Accept(listener),deadline).unwrap();
 assert!(reactor.poll(Duration::ZERO).unwrap().is_empty());assert!(reactor.dirty.is_empty(),"idle acceptors must not spin");
 let mut a=Peer::connect(address).unwrap();let b=Peer::connect(address).unwrap();let mut accepted=vec![];
 while accepted.len()<2{accepted.extend(reactor.poll(Duration::from_millis(5)).unwrap());assert!(Instant::now()<deadline);}
 accepted.sort_by_key(|done|done.id);let first=handle(accepted.remove(0).result.unwrap());let second=handle(accepted.remove(0).result.unwrap());assert_ne!(first,second);
 reactor.submit(4,Request::ReadExact(first,4),deadline).unwrap();a.write_all(&[1,2]).unwrap();
 assert!(reactor.poll(Duration::from_millis(5)).unwrap().is_empty());assert!(reactor.dirty.is_empty(),"partial read waiting for peer must not spin");
 a.write_all(&[3,4]).unwrap();assert!(matches!(wait(&mut reactor,4).unwrap(),Value::Bytes(bytes)if bytes==vec![1,2,3,4]));
 let payload=vec![9;70000];let expected=payload.clone();let reader=std::thread::spawn(move||{a.set_read_timeout(Some(Duration::from_secs(2))).unwrap();let mut bytes=vec![0;70000];a.read_exact(&mut bytes).unwrap();assert_eq!(bytes,expected);a.write_all(&[8,7]).unwrap();});
 reactor.submit(5,Request::ReadExact(first,2),deadline).unwrap();reactor.submit(6,Request::Write(first,payload),deadline).unwrap();let mut results=vec![];
 while results.len()<2{results.extend(reactor.poll(Duration::from_millis(5)).unwrap());assert!(Instant::now()<deadline);}
 assert!(results.iter().any(|done|done.id==6&&matches!(&done.result,Ok(Value::Count(70000)))));assert!(results.iter().any(|done|done.id==5&&matches!(&done.result,Ok(Value::Bytes(bytes))if bytes==&[8,7])));
 reader.join().unwrap();assert!(reactor.close(first));assert_eq!(reactor.resources(),2);drop(b);assert!(reactor.close(second));assert!(reactor.close(listener));assert_eq!(reactor.resources(),0);
}
#[test]
fn persistent_tcp_capacity_stale_handles_and_cancelled_accept_do_not_leak(){
 let mut reactor=Reactor::new(2,8).unwrap();let(listener,address)=listen(&mut reactor);let deadline=Instant::now()+Duration::from_secs(2);
 reactor.submit(2,Request::Accept(listener),deadline).unwrap();assert!(reactor.cancel(2));assert!(reactor.poll(Duration::ZERO).unwrap().is_empty());assert_eq!(reactor.resources(),1);
 let mut peer=Peer::connect(address).unwrap();let socket=handle(request(&mut reactor,3,Request::Accept(listener)).unwrap());let _queued=Peer::connect(address).unwrap();
 assert!(request(&mut reactor,4,Request::Accept(listener)).is_err());assert_eq!(reactor.resources(),2);
 reactor.submit(5,Request::Read(socket,16),deadline).unwrap();reactor.poll(Duration::ZERO).unwrap();assert!(reactor.cancel(5));assert_eq!(reactor.resources(),1);
 peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();assert_eq!(peer.read(&mut [0;1]).unwrap(),0);
 assert!(reactor.submit(6,Request::Read(socket,1),deadline).is_err());let fresh=handle(request(&mut reactor,7,Request::Accept(listener)).unwrap());assert_ne!(fresh,socket);
 let mut other=Reactor::new(2,2).unwrap();assert!(other.submit(1,Request::Read(fresh,1),deadline).is_err());
 assert!(matches!(request(&mut reactor,8,Request::Close(fresh)).unwrap(),Value::Closed(true)));assert!(matches!(request(&mut reactor,9,Request::Close(fresh)).unwrap(),Value::Closed(false)));
}
#[test]
fn persistent_tcp_deadlines_and_unclaimed_created_handles_retire_resources(){
 let mut reactor=Reactor::new(4,8).unwrap();reactor.submit(1,Request::Listen("127.0.0.1:0".parse().unwrap()),Instant::now()+Duration::from_secs(1)).unwrap();assert_eq!(reactor.resources(),1);assert!(reactor.cancel(1));assert_eq!(reactor.resources(),0);
 let(listener,address)=listen(&mut reactor);reactor.submit(2,Request::Accept(listener),Instant::now()+Duration::from_millis(2)).unwrap();std::thread::sleep(Duration::from_millis(3));assert!(wait(&mut reactor,2).is_err());assert_eq!(reactor.resources(),1);
 let mut peer=Peer::connect(address).unwrap();let socket=handle(request(&mut reactor,3,Request::Accept(listener)).unwrap());peer.write_all(&[1]).unwrap();
 reactor.submit(4,Request::ReadExact(socket,2),Instant::now()+Duration::from_millis(10)).unwrap();assert!(wait(&mut reactor,4).is_err());assert_eq!(reactor.resources(),1);assert!(reactor.ids.is_empty());
 reactor.close(listener);assert_eq!(reactor.resources(),0);
}
#[test]
fn service_frame_fragmented_headers_coalesced_empty_frames_and_mode_switch_preserve_bytes(){
 let mut reactor=Reactor::new(4,8).unwrap();let(listener,address)=listen(&mut reactor);let mut peer=Peer::connect(address).unwrap();let socket=handle(request(&mut reactor,2,Request::Accept(listener)).unwrap());
 reactor.submit(3,Request::ReadFrame(socket,8),Instant::now()+Duration::from_secs(1)).unwrap();peer.write_all(&[0,0]).unwrap();assert!(reactor.poll(Duration::ZERO).unwrap().is_empty());assert!(reactor.dirty.is_empty());
 peer.write_all(&[0,3,1,2,3,0,0,0,0,b'a',b'\n',b'b',b'\n']).unwrap();assert!(matches!(wait(&mut reactor,3).unwrap(),Value::Frame(Some(bytes))if bytes==vec![1,2,3]));
 assert!(matches!(request(&mut reactor,4,Request::ReadFrame(socket,8)).unwrap(),Value::Frame(Some(bytes))if bytes.is_empty()));
 for(id,expected)in [(5,b"a".to_vec()),(6,b"b".to_vec())]{assert!(matches!(request(&mut reactor,id,Request::ReadLine(socket,8)).unwrap(),Value::Frame(Some(bytes))if bytes==expected));}
 peer.shutdown(std::net::Shutdown::Write).unwrap();assert!(matches!(request(&mut reactor,7,Request::ReadFrame(socket,8)).unwrap(),Value::Frame(None)));
 assert!(matches!(request(&mut reactor,8,Request::WriteFrame(socket,vec![7,8])).unwrap(),Value::Count(2)));let mut framed=[0;6];peer.read_exact(&mut framed).unwrap();assert_eq!(framed,[0,0,0,2,7,8]);
 assert!(matches!(request(&mut reactor,9,Request::WriteLine(socket,b"ok".to_vec())).unwrap(),Value::Count(2)));let mut line=[0;3];peer.read_exact(&mut line).unwrap();assert_eq!(&line,b"ok\n");
 assert!(reactor.submit(10,Request::WriteLine(socket,b"bad\nline".to_vec()),Instant::now()+Duration::from_secs(1)).is_err());assert!(reactor.contains(socket));
}
#[test]
fn service_frame_oversize_and_mid_packet_eof_close_the_stream(){
 for(mode,payload)in [(0,vec![0,0,0,9]),(0,vec![0,0]),(0,vec![0,0,0,3,1]),(1,b"without-newline".to_vec()),(1,b"ninebytes\n".to_vec())]{
  let mut reactor=Reactor::new(4,8).unwrap();let(listener,address)=listen(&mut reactor);let mut peer=Peer::connect(address).unwrap();let socket=handle(request(&mut reactor,2,Request::Accept(listener)).unwrap());peer.write_all(&payload).unwrap();peer.shutdown(std::net::Shutdown::Write).unwrap();
  let operation=if mode==0{Request::ReadFrame(socket,8)}else{Request::ReadLine(socket,8)};assert!(request(&mut reactor,3,operation).is_err());assert!(!reactor.contains(socket));assert!(reactor.contains(listener));
 }
}
#[test]
fn packet2_wire_format_preserves_fragmented_headers_empty_frames_and_eof() {
    let mut reactor = Reactor::new(4, 8).unwrap();
    let (listener, address) = listen(&mut reactor);
    let mut peer = Peer::connect(address).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let socket = handle(request(&mut reactor, 2, Request::Accept(listener)).unwrap());
    let deadline = Instant::now() + Duration::from_secs(2);

    reactor.submit(3, Request::ReadFrame2(socket, 8), deadline).unwrap();
    peer.write_all(&[0]).unwrap();
    assert!(reactor.poll(Duration::from_millis(5)).unwrap().is_empty());
    peer.write_all(&[2, 7, 9, 0, 0]).unwrap();
    assert!(matches!(wait(&mut reactor, 3).unwrap(), Value::Frame(Some(bytes)) if bytes == [7, 9]));
    assert!(matches!(request(&mut reactor, 4, Request::ReadFrame2(socket, 8)).unwrap(), Value::Frame(Some(bytes)) if bytes.is_empty()));
    assert!(reactor.submit(5, Request::WriteFrame2(socket, vec![0; 65536]), deadline).is_err());
    assert!(matches!(request(&mut reactor, 6, Request::WriteFrame2(socket, vec![1, 2])).unwrap(), Value::Count(2)));
    let mut wire = [0; 4];
    peer.read_exact(&mut wire).unwrap();
    assert_eq!(wire, [0, 2, 1, 2]);
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(matches!(request(&mut reactor, 7, Request::ReadFrame2(socket, 8)).unwrap(), Value::Frame(None)));

    for input in [&[0, 9][..], &[0], &[0, 2, 1]] {
        let mut peer = Peer::connect(address).unwrap();
        let socket = handle(request(&mut reactor, 8, Request::Accept(listener)).unwrap());
        peer.write_all(input).unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(request(&mut reactor, 9, Request::ReadFrame2(socket, 8)).is_err());
        assert!(!reactor.contains(socket));
    }
}
#[test]
fn delimiter_reads_stop_at_terminator_and_keep_the_remainder(){
 let mut reactor=Reactor::new(4,8).unwrap();let(listener,address)=listen(&mut reactor);let mut peer=Peer::connect(address).unwrap();
 let socket=handle(request(&mut reactor,2,Request::Accept(listener)).unwrap());let deadline=Instant::now()+Duration::from_secs(1);
 reactor.submit(3,Request::ReadUntil(socket,64,b"\r\n\r\n".to_vec()),deadline).unwrap();
 peer.write_all(b"GET / HTTP/1.1\r\n").unwrap();
 assert!(reactor.poll(Duration::from_millis(5)).unwrap().is_empty(),"a partial delimiter must wait instead of returning early");
 peer.write_all(b"\r\nBODY").unwrap();
 assert!(matches!(wait(&mut reactor,3).unwrap(),Value::Frame(Some(bytes))if bytes==b"GET / HTTP/1.1\r\n\r\n"));
 assert!(matches!(request(&mut reactor,4,Request::Read(socket,16)).unwrap(),Value::Bytes(bytes)if bytes==b"BODY".to_vec()));
 assert!(reactor.submit(5,Request::ReadUntil(socket,4,b"0123456789".to_vec()),deadline).is_err());
 assert!(reactor.submit(6,Request::ReadUntil(socket,4,Vec::new()),deadline).is_err());
 peer.shutdown(std::net::Shutdown::Write).unwrap();
 assert!(matches!(request(&mut reactor,7,Request::ReadUntil(socket,64,b"\r\n\r\n".to_vec())).unwrap(),Value::Frame(None)));
}
#[test]
fn delimiter_reads_fail_closed_on_overflow_and_mid_terminator_eof(){
 for(limit,payload)in [(4,b"0123456789\r\n\r\n".to_vec()),(8,b"no-terminator".to_vec())]{
  let mut reactor=Reactor::new(4,8).unwrap();let(listener,address)=listen(&mut reactor);let mut peer=Peer::connect(address).unwrap();
  let socket=handle(request(&mut reactor,2,Request::Accept(listener)).unwrap());peer.write_all(&payload).unwrap();peer.shutdown(std::net::Shutdown::Write).unwrap();
  assert!(request(&mut reactor,3,Request::ReadUntil(socket,limit,b"\r\n\r\n".to_vec())).is_err());assert!(!reactor.contains(socket));assert!(reactor.contains(listener));
 }
}
const CERT:&str=include_str!("../../../examples/http-service/tls/cert.pem");
const KEY:&str=include_str!("../../../examples/http-service/tls/key.pem");
const CA:&str=include_str!("../../../examples/http-service/tls/ca.pem");
fn tls_listener(reactor:&mut Reactor)->(u64,SocketAddr){
 let listener=handle(request(reactor,1,Request::TlsListen("127.0.0.1:0".parse().unwrap(),CERT.into(),KEY.into())).unwrap());
 (listener,reactor.address(listener,false).unwrap())
}
/// Collects completions until every wanted id arrives, keeping the others so a
/// test can still inspect a completion that landed earlier than expected.
fn pump(reactor:&mut Reactor,wanted:&[u64],deadline:Instant)->Vec<(u64,io::Result<Value>)>{
 let mut got:Vec<(u64,io::Result<Value>)>=vec![];
 loop{
  if wanted.iter().all(|id|got.iter().any(|(done,_)|done==id)){return got;}
  for done in reactor.poll(Duration::from_millis(10)).unwrap(){got.push((done.id,done.result));}
  assert!(Instant::now()<deadline,"timed out waiting for {:?}, got {:?}",wanted,got);
 }
}
fn take(got:&mut Vec<(u64,io::Result<Value>)>,id:u64)->io::Result<Value>{
 let index=got.iter().position(|(done,_)|*done==id).unwrap_or_else(||panic!("completion {id} missing"));
 got.remove(index).1
}
/// Accept, hand the server socket a read, and only then finish the client
/// connect: the server side handshakes lazily, so a peer that never reads
/// cannot complete a client handshake.
fn handshake(reactor:&mut Reactor,deadline:Instant)->(u64,u64,u64){
 let(listener,address)=tls_listener(reactor);
 reactor.submit(2,Request::Accept(listener),deadline).unwrap();
 reactor.submit(3,Request::TlsConnect(address,"localhost".into(),Some(CA.into())),deadline).unwrap();
 let mut events=pump(reactor,&[2],deadline);
 let server=handle(take(&mut events,2).unwrap());
 reactor.submit(4,Request::ReadExact(server,4),deadline).unwrap();
 events.append(&mut pump(reactor,&[3],deadline));
 let client=handle(take(&mut events,3).unwrap_or_else(|_|panic!("connect result missing: {events:?}")));
 (listener,client,server)
}
#[test]
fn tls_client_connect_means_the_handshake_already_finished(){
 let mut reactor=Reactor::new(8,8).unwrap();let deadline=Instant::now()+Duration::from_secs(10);
 let(listener,client,server)=handshake(&mut reactor,deadline);
 assert_ne!(client,server);
 // No plaintext has been exchanged yet, but the session is established.
 reactor.submit(5,Request::Write(client,b"ping".to_vec()),deadline).unwrap();
 let mut results=pump(&mut reactor,&[4,5],deadline);
 let received=take(&mut results,4);let wrote=take(&mut results,5);
 assert!(matches!(&received,Ok(Value::Bytes(bytes))if bytes==b"ping"),"server got {received:?}, client write was {wrote:?}");
 assert!(matches!(wrote,Ok(Value::Count(4))),"client must report four accepted bytes, got {wrote:?}");
 reactor.submit(6,Request::Write(server,b"pong".to_vec()),deadline).unwrap();
 reactor.submit(7,Request::ReadExact(client,4),deadline).unwrap();
 let mut results=pump(&mut reactor,&[6,7],deadline);
 assert!(matches!(take(&mut results,7),Ok(Value::Bytes(bytes))if bytes==b"pong"),"client must receive the decrypted response");
 assert!(matches!(request(&mut reactor,8,Request::PeerAddr(client)).unwrap(),Value::Address(_)));
 assert!(matches!(request(&mut reactor,9,Request::SetNoDelay(client,false)).unwrap(),Value::OptionValue(true)));
 assert!(matches!(request(&mut reactor,10,Request::NoDelay(client)).unwrap(),Value::OptionValue(false)));
 assert!(reactor.close(client));assert!(reactor.close(server));assert!(reactor.close(listener));
}
#[test]
fn tls_client_rejects_a_certificate_for_another_name(){
 let mut reactor=Reactor::new(4,8).unwrap();let(listener,address)=tls_listener(&mut reactor);let deadline=Instant::now()+Duration::from_secs(10);
 reactor.submit(2,Request::Accept(listener),deadline).unwrap();
 reactor.submit(3,Request::TlsConnect(address,"not-the-owner.test".into(),Some(CA.into())),deadline).unwrap();
 let mut events=pump(&mut reactor,&[2],deadline);
 let server=handle(take(&mut events,2).unwrap());
 // Without a pending read the server never answers the ClientHello, so the
 // client could not even learn which certificate to reject.
 reactor.submit(4,Request::ReadExact(server,64),deadline).unwrap();
 // The rejection now happens on connect, not on the first write: "connected"
 // must mean the handshake verified the peer.
 events.append(&mut pump(&mut reactor,&[3],deadline));
 let failed=take(&mut events,3);
 assert!(matches!(failed,Err(ref error)if matches!(error.kind(),io::ErrorKind::InvalidData)),"expected a certificate error, got {failed:?}");
 assert_eq!(reactor.resources(),2,"only the listener and the accepted stream may remain");
}
#[test]
fn a_stalled_tls_handshake_is_closed_when_the_window_expires(){
 let mut reactor=Reactor::new(4,8).unwrap().with_handshake_timeout(Duration::from_millis(150));
 let(listener,address)=tls_listener(&mut reactor);let deadline=Instant::now()+Duration::from_secs(5);
 reactor.submit(2,Request::Accept(listener),deadline).unwrap();
 let peer=Peer::connect(address).unwrap();
 let mut opened=pump(&mut reactor,&[2],deadline);
 let server=handle(take(&mut opened,2).unwrap());
 assert!(reactor.contains(server));
 let until=Instant::now()+Duration::from_secs(3);
 while reactor.contains(server){
  assert!(Instant::now()<until,"a stalled handshake must not outlive its window");
  let _=reactor.poll(Duration::from_millis(40)).unwrap();
 }
 assert!(reactor.contains(listener),"the listener itself must stay usable");
 drop(peer);
}
#[test]
fn an_established_tls_connection_outlives_the_handshake_window(){
 let mut reactor=Reactor::new(8,8).unwrap().with_handshake_timeout(Duration::from_millis(300));
 let deadline=Instant::now()+Duration::from_secs(10);
 let(listener,client,server)=handshake(&mut reactor,deadline);
 // The window is far shorter than this idle stretch: once the handshake is
 // done the clock must stop, or every quiet keep-alive would be reaped.
 let idle=Instant::now()+Duration::from_millis(700);
 while Instant::now()<idle{let _=reactor.poll(Duration::from_millis(50)).unwrap();}
 assert!(reactor.contains(client)&&reactor.contains(server),"an established connection was reaped by the handshake window");
 assert!(reactor.close(client));assert!(reactor.close(server));assert!(reactor.close(listener));
}

#[test]
fn pausing_active_reads_restores_partial_headers_payloads_and_lines(){
 for (packet,prefix,suffix,expected) in [
  (2,&[0][..],&[2,b'a',b'b'][..],&b"ab"[..]),
  (4,&[0,0,0,2,b'a'][..],&b"b"[..],&b"ab"[..]),
  (1,&b"li"[..],&b"ne\n"[..],&b"line"[..]),
 ] {
  let mut reactor=Reactor::new(4,8).unwrap();
  let(listener,address)=listen(&mut reactor);
  let mut peer=Peer::connect(address).unwrap();
  let socket=handle(request(&mut reactor,2,Request::Accept(listener)).unwrap());
  let read=||match packet{2=>Request::ReadFrame2(socket,64),4=>Request::ReadFrame(socket,64),_=>Request::ReadLine(socket,64)};
  reactor.active_read(3,read()).unwrap();
  peer.write_all(prefix).unwrap();
  let deadline=Instant::now()+Duration::from_secs(2);
  loop {
   assert!(reactor.poll(Duration::from_millis(5)).unwrap().is_empty());
   let pending=reactor.resources[&socket].read.as_ref().unwrap();
   if let Work::Read{mode,bytes,..}=&pending.work{
    let header=match mode{Mode::Frame{used,..}=>*used,_=>0};
    if header+bytes.len()==prefix.len(){break;}
   }
   assert!(Instant::now()<deadline);
  }
  assert!(reactor.pause_read(3));
  peer.write_all(suffix).unwrap();
  assert!(matches!(request(&mut reactor,4,read()).unwrap(),Value::Frame(Some(b)) if b==expected));
 }
}

#[test]
fn an_active_read_leaves_room_for_foreground_io_with_one_inflight_permit(){
 let mut reactor=Reactor::new(2,1).unwrap();
 let(listener,address)=listen(&mut reactor);let mut peer=Peer::connect(address).unwrap();
 let socket=handle(request(&mut reactor,2,Request::Accept(listener)).unwrap());
 reactor.active_read(3,Request::Read(socket,16)).unwrap();
 assert!(matches!(request(&mut reactor,4,Request::Write(socket,b"ok".to_vec())).unwrap(),Value::Count(2)));
 let mut bytes=[0;2];peer.read_exact(&mut bytes).unwrap();assert_eq!(&bytes,b"ok");
 assert!(reactor.pause_read(3));
}

#[test]
fn vectored_write_waits_for_flush_under_backpressure(){
 struct DeferredFlushWriter {
  written: Vec<u8>,
  flush_calls: usize,
 }
 impl io::Write for DeferredFlushWriter {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
   self.written.extend_from_slice(buf);
   Ok(buf.len())
  }
  fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
   let mut total = 0;
   for b in bufs {
    self.written.extend_from_slice(b);
    total += b.len();
   }
   Ok(total)
  }
  fn flush(&mut self) -> io::Result<()> {
   self.flush_calls += 1;
   if self.flush_calls == 1 {
    Err(io::Error::new(io::ErrorKind::WouldBlock, "tls ciphertext backpressure"))
   } else {
    Ok(())
   }
  }
 }
 let mut writer = DeferredFlushWriter { written: Vec::new(), flush_calls: 0 };
 let chunks = vec![b"hdr:".to_vec(), b"body".to_vec()];
 let mut chunk_idx = 0usize;
 let mut offset = 0usize;
 let first = write_vectored(&mut writer, &chunks, &mut chunk_idx, &mut offset, 8).unwrap();
 assert!(matches!(first, Progress::Blocked), "must block when flush returns WouldBlock");
 assert_eq!(chunk_idx, 2);
 assert_eq!(writer.written, b"hdr:body");
 let second = write_vectored(&mut writer, &chunks, &mut chunk_idx, &mut offset, 8).unwrap();
 assert!(matches!(second, Progress::Complete(Value::Count(8))));
 assert_eq!(writer.flush_calls, 2);
}

#[test]
fn ordinary_write_waits_for_flush_under_backpressure(){
 struct DeferredFlushWriter {
  written: Vec<u8>,
  flush_calls: usize,
 }
 impl io::Write for DeferredFlushWriter {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
   self.written.extend_from_slice(buf);
   Ok(buf.len())
  }
  fn flush(&mut self) -> io::Result<()> {
   self.flush_calls += 1;
   if self.flush_calls == 1 {
    Err(io::Error::new(io::ErrorKind::WouldBlock, "tls ciphertext backpressure"))
   } else {
    Ok(())
   }
  }
 }
 let mut writer = DeferredFlushWriter { written: Vec::new(), flush_calls: 0 };
 let bytes = b"hello-tls";
 let mut offset = 0usize;
 let first = write(&mut writer, bytes, &mut offset, bytes.len()).unwrap();
 assert!(matches!(first, Progress::Blocked), "must block when flush returns WouldBlock");
 assert_eq!(offset, bytes.len());
 assert_eq!(writer.written, bytes);
 let second = write(&mut writer, bytes, &mut offset, bytes.len()).unwrap();
 assert!(matches!(second, Progress::Complete(Value::Count(9))));
 assert_eq!(writer.flush_calls, 2);
}

#[test]
fn flush_interrupted_returns_more_for_requeue(){
 struct InterruptedFlushWriter {
  flush_calls: usize,
 }
 impl io::Write for InterruptedFlushWriter {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> { Ok(buf.len()) }
  fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
   Ok(bufs.iter().map(|b| b.len()).sum())
  }
  fn flush(&mut self) -> io::Result<()> {
   self.flush_calls += 1;
   if self.flush_calls == 1 {
    Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"))
   } else {
    Ok(())
   }
  }
 }
 let mut w1 = InterruptedFlushWriter { flush_calls: 0 };
 let mut off = 0usize;
 assert!(matches!(write(&mut w1, b"abc", &mut off, 3).unwrap(), Progress::More));
 assert!(matches!(write(&mut w1, b"abc", &mut off, 3).unwrap(), Progress::Complete(Value::Count(3))));

 let mut w2 = InterruptedFlushWriter { flush_calls: 0 };
 let chunks = vec![b"ab".to_vec(), b"c".to_vec()];
 let mut ci = 0usize;
 let mut co = 0usize;
 assert!(matches!(write_vectored(&mut w2, &chunks, &mut ci, &mut co, 3).unwrap(), Progress::More));
 assert!(matches!(write_vectored(&mut w2, &chunks, &mut ci, &mut co, 3).unwrap(), Progress::Complete(Value::Count(3))));
}

#[test]
fn direct_tcp_and_reactor_share_busy_state_and_close_immediately(){
 let mut reactor=Reactor::new(4,8).unwrap();
 let deadline=||Instant::now()+Duration::from_secs(5);
 let (listener,address)=listen(&mut reactor);
 let mut peer=Peer::connect(address).unwrap();
 peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
 let sock=handle(request(&mut reactor,2,Request::Accept(listener)).unwrap());
 let direct=reactor.direct_tcp(sock).unwrap();
 direct.set_owner(7);

 // 1. Direct write must not interleave with an in-flight Reactor write.
 let frame_bytes=256*1024;
 reactor.submit(3,Request::WriteFrames(sock,vec![Arc::new(vec![b'A';frame_bytes])]),deadline()).unwrap();
 assert!(reactor.poll(Duration::ZERO).unwrap().is_empty());
 assert!(!reactor.is_idle(sock));
 let mut prefix=[0_u8;8];
 peer.read_exact(&mut prefix).unwrap();
 assert_eq!(u32::from_be_bytes(prefix[..4].try_into().unwrap()) as usize,frame_bytes);
 assert_eq!(&prefix[4..],b"AAAA");
 assert!(direct.try_write_frames(7,&[b"marker"]).is_none());
 let total=4+frame_bytes;
 let reader=std::thread::spawn(move||{
  let mut wire=vec![0_u8;total];
  wire[..prefix.len()].copy_from_slice(&prefix);
  peer.read_exact(&mut wire[prefix.len()..]).unwrap();
  (peer,wire)
 });
 assert!(matches!(wait(&mut reactor,3).unwrap(),Value::Count(count) if count==frame_bytes as u64));
 let (mut peer,wire)=reader.join().unwrap();
 assert!(wire[4..4+frame_bytes].iter().all(|&b|b==b'A'),"in-flight Reactor frame was corrupted");

 // 2. Direct read must not steal remaining bytes from an in-flight Reactor read.
 reactor.submit(4,Request::ReadFrame(sock,64),deadline()).unwrap();
 peer.write_all(b"\0\0\0\x08A").unwrap();
 for _ in 0..5{assert!(reactor.poll(Duration::from_millis(5)).unwrap().is_empty());}
 peer.write_all(b"\0\0\0\x03XYZ").unwrap();
 assert!(direct.try_read_frames_slab(7,64,8,1000).is_none());
 assert!(matches!(wait(&mut reactor,4).unwrap(),Value::Frame(Some(bytes)) if bytes==b"A\0\0\0\x03XYZ"));

 // 3. Closing in Reactor must close the OS socket immediately even while Arc<DirectTcp> is held.
 assert!(reactor.close(sock));
 peer.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
 let mut byte=[0u8;1];
 let while_held=peer.read(&mut byte);
 assert!(matches!(while_held,Ok(0)),"peer should see immediate EOF while Arc<DirectTcp> is held, got {while_held:?}");
 drop(direct);
}

#[test]
fn direct_tcp_partial_write_respects_max_bytes_and_poisons_on_drop(){
 let mut reactor=Reactor::new(4,8).unwrap();
 let deadline=||Instant::now()+Duration::from_secs(5);
 let (listener,address)=listen(&mut reactor);
 let mut peer=Peer::connect(address).unwrap();
 peer.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
 let sock=handle(request(&mut reactor,2,Request::Accept(listener)).unwrap());
 let direct=reactor.direct_tcp(sock).unwrap();
 direct.set_owner(9);

 // Respects configured max_bytes lower than MAX_BYTES.
 assert!(matches!(direct.try_write_frames_partial(9,&[b"12345"],4),DirectWrite::Retry));
 assert!(matches!(direct.try_write_frames_partial(9,&[b"1234"],4),DirectWrite::Complete(4)));
 let mut got=[0u8;8];
 peer.read_exact(&mut got).unwrap();
 assert_eq!(&got,b"\0\0\0\x041234");

 // Dropping an unhanded PartialWrite immediately poisons and closes the socket.
 {
  let mut state=lock_direct(&direct.inner);
  state.partial_write_pending=true;
 }
 let abandoned=PartialWrite{direct:Arc::clone(&direct),bytes:b"rest".to_vec(),offset:0,reported:10,handed_off:false};
 // While partial_write_pending is active, another WriteFrames is rejected.
 assert!(reactor.submit(3,Request::WriteFrames(sock,vec![Arc::new(b"new".to_vec())]),deadline()).is_err());
 drop(abandoned);
 // After dropping the abandoned PartialWrite, the socket is closed and poisoned.
 assert!(reactor.submit(4,Request::WriteFrames(sock,vec![Arc::new(b"new".to_vec())]),deadline()).is_err());
 let mut byte=[0u8;1];
 assert!(matches!(peer.read(&mut byte),Ok(0)),"peer should see EOF after abandoned PartialWrite drops");
}

#[cfg(target_os = "linux")]
#[test]
fn direct_tls_accept_connect_read_write_line_exact_via_direct_poller(){
 use std::sync::atomic::{AtomicUsize, Ordering as AOrd};
 struct WakeCounter(Arc<AtomicUsize>);
 impl DirectReadHook for WakeCounter{
  fn on_direct_read(&self,_ticket:DirectReadTicket,_timed_out:bool,_readable:bool){
   self.0.fetch_add(1,AOrd::Relaxed);
  }
 }
 let poller=Arc::new(DirectPoller::new().unwrap());
 let slots=SocketSlots::new(16);
 let cfg=cel_tls::server_config(CERT.as_bytes(),KEY.as_bytes()).unwrap();
 let std_listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
 std_listener.set_nonblocking(true).unwrap();
 let addr=std_listener.local_addr().unwrap();
 let mio_listener=TcpListener::from_std(std_listener);
 let listener=DirectListener::new_tls(mio_listener,Some(cfg),true,slots.clone(),Some(Arc::clone(&poller)));

 let wakes=Arc::new(AtomicUsize::new(0));
 let deadline=Some(Instant::now()+Duration::from_secs(10));
 let t_acc=DirectReadTicket{invocation:1,ordinal:1};
 let t_conn=DirectReadTicket{invocation:2,ordinal:1};
 let t_srv_read=DirectReadTicket{invocation:1,ordinal:2};
 let t_cli_write=DirectReadTicket{invocation:2,ordinal:2};
 let t_srv_write=DirectReadTicket{invocation:1,ordinal:3};
 let t_cli_read=DirectReadTicket{invocation:2,ordinal:3};

 // 1. Start DirectTls client connect (non-blocking TCP + TLS handshake).
 let client=match DirectTcp::start_direct_connect_tls(
  addr,"localhost",Some(CA),200,2,slots.acquire().unwrap(),Arc::clone(&poller),deadline,t_conn,
  ||Arc::new(WakeCounter(Arc::clone(&wakes))),
 ){
  DirectConnectArm::Connected(d)|DirectConnectArm::Armed(d)=>d,
  DirectConnectArm::Err(e)=>panic!("start_direct_connect_tls failed: {e}"),
 };

 // 2. Accept TLS server stream via DirectListener on DirectPoller.
 let mut server_opt=None;
 for _ in 0..100{
  match listener.try_accept_or_arm(1,deadline,t_acc,||Arc::new(WakeCounter(Arc::clone(&wakes)))){
   DirectAcceptArm::Immediate(stream,slot)=>{
    server_opt=Some(DirectTcp::from_accepted_direct(stream,100,1,slot,Arc::clone(&poller)));
    break;
   }
   DirectAcceptArm::Armed=>{
    std::thread::sleep(Duration::from_millis(5));
   }
   other=>panic!("unexpected accept outcome: {}", match other{DirectAcceptArm::Err(e)=>format!("{e}"),_=>"fallback".into()}),
  }
 }
 let server=server_opt.expect("DirectListener should accept TLS connection");
 assert_ne!(server.flags.load(AOrd::Relaxed)&FLAG_IS_TLS,0);
 assert_ne!(client.flags.load(AOrd::Relaxed)&FLAG_IS_TLS,0);

 // 3. Drive server lazy TLS handshake (via ReadMode::Line) concurrently with client resume_direct_connect.
 let mut line_buf=Vec::new();
 let mut client_connected=false;
 let mut server_got_line:Option<Vec<u8>>=None;
 let mut client_wrote_line=false;
 for _ in 0..400{
  if !client_connected{
   match client.resume_direct_connect(deadline,t_conn){
    DirectConnectResume::Connected=>{client_connected=true;}
    DirectConnectResume::Armed=>{}
    DirectConnectResume::Err(e)=>panic!("client TLS handshake failed: {e}"),
   }
  }
  if client_connected&&!client_wrote_line{
   match client.try_write_or_arm(2,b"GET /hello HTTP/1.1\r\n",0,1024*1024,t_cli_write,||Arc::new(WakeCounter(Arc::clone(&wakes))),||deadline){
    DirectWriteArm::Complete(n)=>{assert_eq!(n,21);client_wrote_line=true;}
    DirectWriteArm::Armed{..}|DirectWriteArm::More{..}=>{}
    DirectWriteArm::Fallback{..}=>panic!("unexpected fallback on client line write"),
   }
  }
  if server_got_line.is_none(){
   match server.try_read_mode_or_arm(1,1024,&DirectReadMode::Line,&mut line_buf,deadline,t_srv_read,||Arc::new(WakeCounter(Arc::clone(&wakes)))){
    DirectModeReadArm::Complete(Some(line))=>{server_got_line=Some(line);}
    DirectModeReadArm::Armed=>{}
    _=>panic!("unexpected server line read"),
   }
  }
  if client_connected&&client_wrote_line&&server_got_line.is_some(){break;}
  std::thread::sleep(Duration::from_millis(5));
 }
 assert!(client_connected,"client TLS handshake must complete");
 assert_eq!(server_got_line.as_deref(),Some(b"GET /hello HTTP/1.1\r".as_slice()));

 // 4. Large 256 KiB payload from server -> client to exercise TLS record chunking, EPOLLOUT & tls_flush_pending.
 let payload:Vec<u8>=(0..262_144usize).map(|i|((i*31+7)&0xFF) as u8).collect();
 let mut srv_off=0usize;
 let mut srv_done=false;
 let mut cli_received=Vec::new();
 for _ in 0..1000{
  if !srv_done{
   match server.try_write_or_arm(1,&payload,srv_off,1024*1024,t_srv_write,||Arc::new(WakeCounter(Arc::clone(&wakes))),||deadline){
    DirectWriteArm::Complete(n)=>{assert_eq!(n,payload.len() as u64);srv_done=true;}
    DirectWriteArm::Armed{written}|DirectWriteArm::More{written}=>{srv_off=written;}
    DirectWriteArm::Fallback{..}=>panic!("unexpected fallback on server large write"),
   }
  }
  if cli_received.len()<payload.len(){
   let rem=payload.len()-cli_received.len();
   match client.try_read_or_arm(2,rem.min(32768),deadline,t_cli_read,||Arc::new(WakeCounter(Arc::clone(&wakes)))){
    DirectReadArm::Immediate(chunk)=>{assert!(!chunk.is_empty());cli_received.extend_from_slice(&chunk);}
    DirectReadArm::Armed=>{}
    DirectReadArm::Fallback=>panic!("unexpected fallback on client large read"),
   }
  }
  if srv_done&&cli_received.len()==payload.len(){break;}
  std::thread::sleep(Duration::from_millis(2));
 }
 assert!(srv_done,"server large TLS write must finish");
 assert_eq!(cli_received,payload,"client must receive exact 256 KiB decrypted payload");
 assert!(client.close_now());
 assert!(server.close_now());
}

#[cfg(target_os="linux")]
#[test]
fn direct_udp_epoll_recv_and_send_via_direct_poller(){
 use std::sync::atomic::{AtomicUsize,Ordering};
 struct WakeCounter(Arc<AtomicUsize>);
 impl DirectReadHook for WakeCounter{
  fn on_direct_read(&self,_ticket:DirectReadTicket,_timed_out:bool,_readable:bool){
   self.0.fetch_add(1,Ordering::AcqRel);
  }
 }
 let poller=Arc::new(DirectPoller::with_shards(2).expect("direct poller"));
 let s1=std::net::UdpSocket::bind("127.0.0.1:0").expect("bind s1");
 let s2=std::net::UdpSocket::bind("127.0.0.1:0").expect("bind s2");
 let h1=(1u64<<63)|101;
 let h2=(1u64<<63)|102;
 let u1=DirectUdp::new(s1,h1,Arc::clone(&poller)).expect("u1");
 let u2=DirectUdp::new(s2,h2,Arc::clone(&poller)).expect("u2");
 let a1=u1.local_addr().unwrap();
 let a2=u2.local_addr().unwrap();

 let wakes=Arc::new(AtomicUsize::new(0));
 let ticket=DirectReadTicket{invocation:1,ordinal:1};
 let deadline=Some(Instant::now()+Duration::from_secs(2));

 // 1. Arm u1 when no datagram is queued yet -> Armed
 match u1.try_recv_or_arm_with(1,64,ticket,||Arc::new(WakeCounter(Arc::clone(&wakes))),||deadline,|b|b.to_vec()){
  DirectUdpRecvArm::Armed=>{}
  _=>panic!("expected Armed on empty UDP socket"),
 }

 // 2. Send from u2 -> u1 and poll DirectPoller -> wakes u1
 assert_eq!(u2.try_send_to(b"hello-direct-udp",a1).unwrap(),16);
 let mut evs=[std::mem::MaybeUninit::<DirectPollEvent>::uninit();16];
 let mut got_h1=false;
 for _ in 0..50{
  let n=poller.poll_nonblocking_events_uninit(0,&mut evs);
  for slot in &evs[..n]{
   let ev=unsafe{slot.assume_init()};
   if ev.handle==h1&&ev.readable{
    assert!(u1.wake_direct_reader(true,false));
    got_h1=true;
   }
  }
  if got_h1{break;}
  std::thread::sleep(Duration::from_millis(2));
 }
 assert!(got_h1,"DirectPoller must report EPOLLIN for DirectUdp");
 assert_eq!(wakes.load(Ordering::Acquire),1);

 // 3. Immediate receive after wakeup
 match u1.try_recv_or_arm_with(1,64,ticket,||Arc::new(WakeCounter(Arc::clone(&wakes))),||deadline,|b|b.to_vec()){
  DirectUdpRecvArm::Immediate{from,bytes}=>{
   assert_eq!(from,a2);
   assert_eq!(bytes,b"hello-direct-udp");
  }
  _=>panic!("expected Immediate datagram"),
 }

 // 4. Oversized datagram returns Err("datagram exceeds receive limit")
 assert_eq!(u2.try_send_to(b"0123456789",a1).unwrap(),10);
 match u1.try_recv_or_arm_with(1,4,ticket,||Arc::new(WakeCounter(Arc::clone(&wakes))),||deadline,|b|b.to_vec()){
  DirectUdpRecvArm::Err(msg)=>assert_eq!(msg,"datagram exceeds receive limit"),
  _=>panic!("expected oversized datagram error"),
 }

 // 5. Closing wakes an armed reader
 match u1.try_recv_or_arm_with(1,64,ticket,||Arc::new(WakeCounter(Arc::clone(&wakes))),||deadline,|b|b.to_vec()){
  DirectUdpRecvArm::Armed=>{}
  _=>panic!("expected Armed"),
 }
 u1.close_now();
 assert_eq!(wakes.load(Ordering::Acquire),2);
 assert!(u1.is_closed());
 u2.close_now();
}
