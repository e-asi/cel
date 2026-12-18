//! Passive UDP operations preserve one send/receive per datagram. Read an
//! extra byte so truncated application messages are reported as errors.
use super::{Context, Value};
use std::cell::RefCell;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use tokio::net::UdpSocket;

thread_local! {
    /// Per-thread 64 KiB + 1 byte datagram scratch buffer so UDP receives never
    /// allocate 64 KiB on the heap while parked or for small datagrams.
    static UDP_SCRATCH: RefCell<Box<[u8]>> = RefCell::new(vec![0u8; 65536].into_boxed_slice());
}

fn address(ip: &str, port: u64) -> Result<SocketAddr, String> {
    let ip: IpAddr = ip.parse().map_err(|_| "expected numeric IP address")?;
    Ok(SocketAddr::new(
        ip,
        u16::try_from(port).map_err(|_| "port outside 0..65535")?,
    ))
}

#[inline]
fn resolve_recv_limit(cx: &Context, requested: u64) -> Result<usize, String> {
    let cap = cx.limit().min(65535);
    if requested == 0 {
        Ok(cap)
    } else {
        usize::try_from(requested)
            .ok()
            .filter(|n| *n <= cap)
            .ok_or_else(|| "UDP receive limit exceeds byte budget".into())
    }
}

/// Non-blocking synchronous fast path executed directly on the calling Cel
/// worker thread. Returns `None` only when the operation must yield to Tokio
/// (e.g. `open`, or `WouldBlock` on `send`/`recv`).
pub(super) fn try_run_sync(
    cx: &mut Context,
    op: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    match (op, args) {
        ("open", [Value::U64(port), Value::Text(ip)]) => Some((|| {
            let std_sock = std::net::UdpSocket::bind(address(ip, *port)?)
                .map_err(|e| e.to_string())?;
            std_sock.set_nonblocking(true).map_err(|e| e.to_string())?;
            let socket = UdpSocket::from_std(std_sock).map_err(|e| e.to_string())?;
            cx.insert(socket)
        })()),
        ("local_addr", [Value::U64(id)]) => Some((|| {
            let addr = cx
                .get::<UdpSocket>(*id)?
                .local_addr()
                .map_err(|e| e.to_string())?;
            Ok(Value::Record(vec![
                Value::Text(addr.ip().to_string()),
                Value::U64(addr.port().into()),
            ]))
        })()),
        ("send", [Value::U64(id), Value::Text(ip), Value::U64(port), Value::Bytes(data)]) => {
            let socket = match cx.get::<UdpSocket>(*id) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            let target = match address(ip, *port) {
                Ok(a) => a,
                Err(e) => return Some(Err(e)),
            };
            match socket.try_send_to(data, target) {
                Ok(size) => Some(Ok(Value::U64(size as u64))),
                Err(e) if e.kind() == ErrorKind::WouldBlock => None,
                Err(e) => Some(Err(e.to_string())),
            }
        }
        ("recv", [Value::U64(id), Value::U64(requested)]) => {
            let socket = match cx.get::<UdpSocket>(*id) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            let limit = match resolve_recv_limit(cx, *requested) {
                Ok(n) => n,
                Err(e) => return Some(Err(e)),
            };
            let res = UDP_SCRATCH.with(|cell| {
                let mut buf = cell.borrow_mut();
                match socket.try_recv_from(&mut buf[..limit + 1]) {
                    Ok((size, from)) => {
                        if size > limit {
                            Some(Err("datagram exceeds receive limit".into()))
                        } else {
                            Some(Ok(Value::Record(vec![
                                Value::Text(from.ip().to_string()),
                                Value::U64(from.port().into()),
                                Value::bytes(buf[..size].to_vec()),
                            ])))
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => None,
                    Err(e) => Some(Err(e.to_string())),
                }
            });
            res
        }
        _ => None,
    }
}

pub(super) async fn run(cx: &mut Context, op: &str, args: Vec<Value>) -> Result<Value, String> {
    match (op, args.as_slice()) {
        ("open", [Value::U64(port), Value::Text(ip)]) => {
            let socket = UdpSocket::bind(address(ip, *port)?)
                .await
                .map_err(|e| e.to_string())?;
            cx.insert(socket)
        }
        ("local_addr", [Value::U64(id)]) => {
            let addr = cx
                .get::<UdpSocket>(*id)?
                .local_addr()
                .map_err(|e| e.to_string())?;
            Ok(Value::Record(vec![
                Value::Text(addr.ip().to_string()),
                Value::U64(addr.port().into()),
            ]))
        }
        ("send", [Value::U64(id), Value::Text(ip), Value::U64(port), Value::Bytes(data)]) => {
            let size = cx
                .get::<UdpSocket>(*id)?
                .send_to(data, address(ip, *port)?)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Value::U64(size as u64))
        }
        ("recv", [Value::U64(id), Value::U64(requested)]) => {
            let socket = cx.get::<UdpSocket>(*id)?;
            let limit = resolve_recv_limit(cx, *requested)?;
            loop {
                socket.readable().await.map_err(|e| e.to_string())?;
                let attempt = UDP_SCRATCH.with(|cell| {
                    let mut buf = cell.borrow_mut();
                    match socket.try_recv_from(&mut buf[..limit + 1]) {
                        Ok((size, from)) => {
                            if size > limit {
                                Some(Err("datagram exceeds receive limit".into()))
                            } else {
                                Some(Ok(Value::Record(vec![
                                    Value::Text(from.ip().to_string()),
                                    Value::U64(from.port().into()),
                                    Value::bytes(buf[..size].to_vec()),
                                ])))
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => None,
                        Err(e) => Some(Err(e.to_string())),
                    }
                });
                if let Some(result) = attempt {
                    return result;
                }
            }
        }
        _ => Err("invalid UDP operation".into()),
    }
}
