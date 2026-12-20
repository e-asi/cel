//! Passive UDP operations preserve one send/receive per datagram. Read an
//! extra byte so truncated application messages are reported as errors.
use super::{Context, Value};
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};

#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(not(target_os = "linux"))]
use std::cell::RefCell;
#[cfg(not(target_os = "linux"))]
use tokio::net::UdpSocket;

#[cfg(not(target_os = "linux"))]
thread_local! {
    /// Per-thread 64 KiB + 1 byte datagram scratch buffer so UDP receives never
    /// allocate 64 KiB on the heap while parked or for small datagrams.
    static UDP_SCRATCH: RefCell<Box<[u8]>> = RefCell::new(vec![0u8; 65536].into_boxed_slice());
}

#[cfg(target_os = "linux")]
pub(super) struct UdpEntry(pub(super) Arc<cel_net::sockets::DirectUdp>);

#[cfg(target_os = "linux")]
impl Drop for UdpEntry {
    fn drop(&mut self) {
        self.0.close_now();
    }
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
/// worker thread. Returns `None` only when the operation must yield
/// (e.g. `WouldBlock` on `send`/`recv`).
#[cfg(target_os = "linux")]
pub(super) fn try_run_sync(
    cx: &mut Context,
    op: &str,
    args: &[Value],
) -> Option<Result<Value, String>> {
    match (op, args) {
        ("open", [Value::U64(port), Value::Text(ip)]) => Some((|| {
            let poller = cx
                .direct_poller()
                .ok_or_else(|| "UDP direct poller unavailable".to_string())?;
            let target = address(ip, *port)?;
            cx.insert_with(|id| {
                let std_sock = std::net::UdpSocket::bind(target).map_err(|e| e.to_string())?;
                let direct =
                    cel_net::sockets::DirectUdp::new(std_sock, id, poller).map_err(|e| e.to_string())?;
                Ok(UdpEntry(direct))
            })
        })()),
        ("local_addr", [Value::U64(id)]) => Some((|| {
            let addr = cx
                .get::<UdpEntry>(*id)?
                .0
                .local_addr()
                .map_err(|e| e.to_string())?;
            Ok(Value::Record(vec![
                Value::Text(addr.ip().to_string()),
                Value::U64(addr.port().into()),
            ]))
        })()),
        ("send", [Value::U64(id), Value::Text(ip), Value::U64(port), Value::Bytes(data)]) => {
            let entry = match cx.get::<UdpEntry>(*id) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            let target = match address(ip, *port) {
                Ok(a) => a,
                Err(e) => return Some(Err(e)),
            };
            match entry.0.try_send_to(data, target) {
                Ok(size) => Some(Ok(Value::U64(size as u64))),
                Err(e) if e.kind() == ErrorKind::WouldBlock => None,
                Err(e) => Some(Err(e.to_string())),
            }
        }
        ("recv", [Value::U64(id), Value::U64(requested)]) => {
            let entry = match cx.get::<UdpEntry>(*id) {
                Ok(s) => s,
                Err(e) => return Some(Err(e)),
            };
            let limit = match resolve_recv_limit(cx, *requested) {
                Ok(n) => n,
                Err(e) => return Some(Err(e)),
            };
            match entry
                .0
                .try_recv_from_with(limit, celc_mir::sum_layout::SharedBytes::from_slice_pooled)
            {
                Ok(Ok((from, bytes))) => Some(Ok(Value::Record(vec![
                    Value::Text(from.ip().to_string()),
                    Value::U64(from.port().into()),
                    Value::Bytes(bytes),
                ]))),
                Ok(Err(msg)) => Some(Err(msg)),
                Err(e) if e.kind() == ErrorKind::WouldBlock => None,
                Err(e) => Some(Err(e.to_string())),
            }
        }
        _ => None,
    }
}

#[cfg(target_os = "linux")]
pub(super) async fn run(cx: &mut Context, op: &str, args: Vec<Value>) -> Result<Value, String> {
    match (op, args.as_slice()) {
        ("open", [Value::U64(port), Value::Text(ip)]) => {
            let poller = cx
                .direct_poller()
                .ok_or_else(|| "UDP direct poller unavailable".to_string())?;
            let target = address(ip, *port)?;
            cx.insert_with(|id| {
                let std_sock = std::net::UdpSocket::bind(target).map_err(|e| e.to_string())?;
                let direct =
                    cel_net::sockets::DirectUdp::new(std_sock, id, poller).map_err(|e| e.to_string())?;
                Ok(UdpEntry(direct))
            })
        }
        ("local_addr", [Value::U64(id)]) => {
            let addr = cx
                .get::<UdpEntry>(*id)?
                .0
                .local_addr()
                .map_err(|e| e.to_string())?;
            Ok(Value::Record(vec![
                Value::Text(addr.ip().to_string()),
                Value::U64(addr.port().into()),
            ]))
        }
        ("send", [Value::U64(id), Value::Text(ip), Value::U64(port), Value::Bytes(data)]) => {
            let entry = cx.get::<UdpEntry>(*id)?;
            let target = address(ip, *port)?;
            let mut async_sock: Option<tokio::net::UdpSocket> = None;
            let mut spins = 0u32;
            loop {
                match entry.0.try_send_to(data, target) {
                    Ok(size) => return Ok(Value::U64(size as u64)),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        if entry.0.is_closed() {
                            return Err("unknown protocol handle or incorrect handle kind".into());
                        }
                        if spins < 2 {
                            spins += 1;
                            tokio::task::yield_now().await;
                        } else {
                            let sock = match async_sock.as_ref() {
                                Some(s) => s,
                                None => {
                                    let std_sock = entry.0.try_clone_socket().map_err(|e| e.to_string())?;
                                    let s = tokio::net::UdpSocket::from_std(std_sock).map_err(|e| e.to_string())?;
                                    async_sock.insert(s)
                                }
                            };
                            sock.writable().await.map_err(|e| e.to_string())?;
                        }
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        ("recv", [Value::U64(id), Value::U64(requested)]) => {
            let entry = cx.get::<UdpEntry>(*id)?;
            let limit = resolve_recv_limit(cx, *requested)?;
            let mut async_sock: Option<tokio::net::UdpSocket> = None;
            let mut spins = 0u32;
            loop {
                match entry
                    .0
                    .try_recv_from_with(limit, celc_mir::sum_layout::SharedBytes::from_slice_pooled)
                {
                    Ok(Ok((from, bytes))) => {
                        return Ok(Value::Record(vec![
                            Value::Text(from.ip().to_string()),
                            Value::U64(from.port().into()),
                            Value::Bytes(bytes),
                        ]))
                    }
                    Ok(Err(msg)) => return Err(msg),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        if entry.0.is_closed() {
                            return Err("unknown protocol handle or incorrect handle kind".into());
                        }
                        if spins < 2 {
                            spins += 1;
                            tokio::task::yield_now().await;
                        } else {
                            let sock = match async_sock.as_ref() {
                                Some(s) => s,
                                None => {
                                    let std_sock = entry.0.try_clone_socket().map_err(|e| e.to_string())?;
                                    let s = tokio::net::UdpSocket::from_std(std_sock).map_err(|e| e.to_string())?;
                                    async_sock.insert(s)
                                }
                            };
                            sock.readable().await.map_err(|e| e.to_string())?;
                        }
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        _ => Err("invalid UDP operation".into()),
    }
}

#[cfg(not(target_os = "linux"))]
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

#[cfg(not(target_os = "linux"))]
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
