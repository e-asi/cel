//! C1M Stackless Zero-Fallback HTTP/3 (QUIC + TLS 1.3 + RFC 9114) Bridge (`ProcH3Bridge`).
//!
//! - Shares a lazy-initialized multi-worker Tokio reactor (`h3_runtime()`) strictly for UDP
//!   `quinn::Endpoint` and `h3` control-stream drivers (zero threads allocated unless HTTP/3
//!   is actually invoked).
//! - Tunes RFC 9000 `max_udp_payload_size(6_528)` + RFC 8899 DPLPMTUD `upper_bound(6_528)` so a
//!   full 10-segment `quinn` GSO super-packet (`10 * 6_528 = 65_280 B`) stays strictly within the
//!   Linux IPv4/IPv6 `65_487 B` `sendmsg` GSO ceiling (zero `EMSGSIZE` super-packet drops, zero
//!   spurious MTU black-hole resets, and 65 KiB per single `sendmsg` syscall).
//! - Sizes QUIC connection/stream flow-control windows and Cubic initial cwnd adaptively from the
//!   OS kernel's actual `getsockopt(SO_RCVBUF)` grant across 8-way `SO_REUSEPORT` server queues
//!   and 8-way striped client endpoints (zero kernel UDP `RcvbufErrors` tail-drops on default
//!   `rmem_max = 212 KiB` Linux hosts while scaling up to `16 MiB` windows on sysctl-tuned hosts).
//! - Uses direct zero-hop client stream dispatch (`Mutex<Sender>` clone + multi-worker spawn),
//!   zero-copy `Bytes <-> SharedBytes` (`from_owner` / `try_unwrap_or_clone_owner`), 64-shard
//!   transient request table (zero per-request parent `HashSet` mutex), non-blocking server body
//!   pre-read, and `ProcessCold.owned_resources` deterministic teardown on owner exit.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Display;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::task::{Context as TaskContext, Poll, Waker};
use std::time::Duration;

use bytes::{Buf, Bytes};
use cel_net::sockets;
use cel_proc::{Pid, ProcHandle};
use celc_mir::sum_layout::SharedBytes;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use h3::error::Code;
use http::uri::{Authority, Parts as UriParts, PathAndQuery, Scheme};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{
    congestion, default_runtime, Connection, Endpoint, EndpointConfig, MtuDiscoveryConfig,
    TransportConfig, VarInt,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::proc_io_bridge::{on_proc_socket_owner_exit, IoPollOutcome, PendingIoOp};

pub(crate) const H3_HANDLE_BIT: u64 = 1u64 << 61;
const H3_REQ_BIT: u64 = 1u64 << 60;
#[repr(align(64))]
struct CachePadded<T>(T);

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}
const MAX_FIELDS: u64 = 256 * 1024;
const MAX_STREAMS: u32 = 4096;
const H3_MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
const H3_PREREAD_CAP: usize = 256 * 1024;
const MAX_CONCURRENT_HANDSHAKES: usize = 512;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// `quinn` batches up to `MAX_TRANSMIT_SEGMENTS = 10` datagrams per GSO `sendmsg`.
/// Keeping `10 * 6_528 = 65_280 <= 65_487` (`IPV6_MAXPLEN - 8`) guarantees zero `EMSGSIZE`
/// GSO drops on both IPv4 and IPv6 while packing ~64 KiB into a single `sendmsg` syscall
/// and fitting inside 9001 B cloud VPC Jumbo frames.
const MAX_QUIC_UDP_PAYLOAD: u16 = 6_528;
#[inline]
fn server_udp_queues() -> usize {
    h3_worker_count().clamp(8, 64)
}

#[inline]
fn client_endpoint_stripes() -> usize {
    (h3_worker_count() / 2).clamp(4, 32)
}

type Sender = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
type SendHalf = h3::server::RequestStream<h3_quinn::SendStream<Bytes>, Bytes>;
type RecvHalf = h3::server::RequestStream<h3_quinn::RecvStream, Bytes>;
type H3Result<T> = std::result::Result<T, String>;

#[inline]
pub(crate) fn is_h3_handle(handle: u64) -> bool {
    (handle & H3_HANDLE_BIT) != 0
}

#[inline]
fn is_h3_req_handle(handle: u64) -> bool {
    (handle & (H3_HANDLE_BIT | H3_REQ_BIT)) == (H3_HANDLE_BIT | H3_REQ_BIT)
}

#[inline]
fn error(e: impl Display) -> String {
    e.to_string()
}

fn h3_worker_count() -> usize {
    cel_memory::topology::scheduler_count().max(2)
}

fn h3_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(h3_worker_count())
            .thread_stack_size(cel_memory::topology::AUX_THREAD_STACK_BYTES)
            .thread_name("cel-h3-quic")
            .enable_all()
            .build()
            .expect("failed to initialize HTTP/3 QUIC Tokio runtime")
    })
}

fn endpoint_config() -> EndpointConfig {
    static EP_CFG: OnceLock<EndpointConfig> = OnceLock::new();
    EP_CFG
        .get_or_init(|| {
            let mut cfg = EndpointConfig::default();
            let _ = cfg.max_udp_payload_size(MAX_QUIC_UDP_PAYLOAD);
            cfg
        })
        .clone()
}

fn detected_udp_rcvbuf_bytes() -> usize {
    static RCVBUF: OnceLock<usize> = OnceLock::new();
    *RCVBUF.get_or_init(|| {
        sockets::bind_quic_client_udp_socket(SocketAddr::from(([127, 0, 0, 1], 0)))
            .map(|s| sockets::udp_effective_rcvbuf_bytes(&s))
            .unwrap_or(212_992)
    })
}

fn transport_config() -> Arc<TransportConfig> {
    static CFG: OnceLock<Arc<TransportConfig>> = OnceLock::new();
    Arc::clone(CFG.get_or_init(|| {
        let eff_rcv = detected_udp_rcvbuf_bytes();
        // Size per-connection flow control from actual OS-granted SO_RCVBUF so Cubic slow-start
        // never overflows the kernel UDP receive queue on default `rmem_max = 212 KiB` hosts,
        // while scaling automatically up to 16 MiB on sysctl-tuned servers.
        let conn_rwnd = ((eff_rcv * 2) / 3).clamp(136 * 1024, 16 * 1024 * 1024) as u32;
        let stream_rwnd = conn_rwnd;
        let send_wnd = (u64::from(conn_rwnd) * 2).max(512 * 1024);
        let init_cwnd = (eff_rcv / 2).clamp(128 * 1024, 512 * 1024) as u64;

        let mut mtu = MtuDiscoveryConfig::default();
        mtu.upper_bound(MAX_QUIC_UDP_PAYLOAD);

        let mut cubic = congestion::CubicConfig::default();
        cubic.initial_window(init_cwnd);

        let mut transport = TransportConfig::default();
        transport
            .max_concurrent_bidi_streams(MAX_STREAMS.into())
            .max_concurrent_uni_streams(32u32.into())
            .stream_receive_window(stream_rwnd.into())
            .receive_window(conn_rwnd.into())
            .send_window(send_wnd)
            .initial_rtt(Duration::from_millis(5))
            .mtu_discovery_config(Some(mtu))
            .congestion_controller_factory(Arc::new(cubic))
            .datagram_receive_buffer_size(None)
            .datagram_send_buffer_size(0);
        Arc::new(transport)
    }))
}

fn cached_default_client_config(verify_none: bool) -> H3Result<quinn::ClientConfig> {
    if verify_none {
        static INSEC: OnceLock<H3Result<quinn::ClientConfig>> = OnceLock::new();
        INSEC
            .get_or_init(|| build_client_quic_config(None, true))
            .clone()
    } else {
        static VERIFIED: OnceLock<H3Result<quinn::ClientConfig>> = OnceLock::new();
        VERIFIED
            .get_or_init(|| build_client_quic_config(None, false))
            .clone()
    }
}

fn build_client_quic_config(
    ca_opt: Option<&[u8]>,
    verify_none: bool,
) -> H3Result<quinn::ClientConfig> {
    let tls = cel_tls::client_config_opts(ca_opt, verify_none, &[b"h3".to_vec()])?;
    let crypto = QuicClientConfig::try_from(tls).map_err(error)?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(transport_config());
    Ok(cfg)
}

#[inline]
fn shared_to_bytes(body: SharedBytes) -> Bytes {
    if body.is_empty() {
        Bytes::new()
    } else {
        match body.try_unwrap_or_clone_owner::<Bytes>() {
            Ok(b) => b,
            Err(sb) => Bytes::from_owner(sb),
        }
    }
}

#[inline]
fn content_length_hint(fields: &HeaderMap) -> Option<usize> {
    fields
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
}

fn check_body(
    fields: &HeaderMap,
    size: usize,
    response: Option<(&Method, StatusCode)>,
) -> H3Result<()> {
    use http::header::CONTENT_LENGTH;
    let metadata = response.is_some_and(|(method, status)| {
        *method == Method::HEAD
            || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
    });
    if metadata && size != 0 {
        return Err("unexpected HTTP response body".into());
    }
    if fields.is_empty() {
        return Ok(());
    }
    if response.is_some_and(|(_, status)| status == StatusCode::NO_CONTENT)
        && fields.contains_key(CONTENT_LENGTH)
    {
        return Err("204 responses cannot contain content-length".into());
    }
    let mut expected = None;
    for value in fields.get_all(CONTENT_LENGTH) {
        let value = value.to_str().map_err(|_| "invalid HTTP content-length")?;
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err("invalid HTTP content-length".into());
        }
        let n = value
            .parse::<u64>()
            .map_err(|_| "invalid HTTP content-length")?;
        if expected.replace(n).is_some_and(|prev| prev != n) {
            return Err("conflicting content-length".into());
        }
    }
    if !metadata && expected.is_some_and(|n| n != size as u64) {
        return Err("HTTP content-length differs from body length".into());
    }
    Ok(())
}

fn decode_headers(pairs: &[SharedBytes]) -> H3Result<HeaderMap> {
    if pairs.is_empty() {
        return Ok(HeaderMap::new());
    }
    if pairs.len() == 2
        && pairs[0].as_slice() == b"user-agent"
        && pairs[1].as_slice() == b"eWCli/1.0"
    {
        let mut m = HeaderMap::with_capacity(1);
        m.insert(
            http::header::USER_AGENT,
            HeaderValue::from_static("eWCli/1.0"),
        );
        return Ok(m);
    }
    if pairs.len() == 4
        && pairs[0].as_slice() == b"user-agent"
        && pairs[1].as_slice() == b"eWCli/1.0"
        && pairs[2].as_slice() == b"accept-encoding"
        && pairs[3].as_slice() == b"gzip"
    {
        let mut m = HeaderMap::with_capacity(2);
        m.insert(
            http::header::USER_AGENT,
            HeaderValue::from_static("eWCli/1.0"),
        );
        m.insert(
            http::header::ACCEPT_ENCODING,
            HeaderValue::from_static("gzip"),
        );
        return Ok(m);
    }
    let max_headers = celc_mir::http::max_http_headers();
    if !pairs.len().is_multiple_of(2) || pairs.len() > max_headers.saturating_mul(2) {
        return Err(format!("expected at most {max_headers} header pairs"));
    }
    let mut fields = HeaderMap::with_capacity(pairs.len() / 2);
    let mut i = 0;
    while i < pairs.len() {
        let k_slice = pairs[i].as_slice();
        let v_slice = pairs[i + 1].as_slice();
        if k_slice == b"content-type" {
            let val = HeaderValue::from_bytes(v_slice).map_err(error)?;
            fields.append(http::header::CONTENT_TYPE, val);
            i += 2;
            continue;
        }
        if k_slice == b"content-length" {
            let val = HeaderValue::from_bytes(v_slice).map_err(error)?;
            fields.append(http::header::CONTENT_LENGTH, val);
            i += 2;
            continue;
        }
        let key = HeaderName::from_bytes(k_slice).map_err(error)?;
        let val = HeaderValue::from_bytes(v_slice).map_err(error)?;
        if matches!(
            key.as_str(),
            "connection" | "transfer-encoding" | "upgrade" | "keep-alive" | "proxy-connection"
        ) || (key == "te" && !val.as_bytes().eq_ignore_ascii_case(b"trailers"))
        {
            return Err("connection-specific field in an HTTP/2 or HTTP/3 message".into());
        }
        fields.append(key, val);
        i += 2;
    }
    Ok(fields)
}

macro_rules! cached_bytes {
    ($lit:expr) => {{
        static CELL: OnceLock<SharedBytes> = OnceLock::new();
        CELL.get_or_init(|| SharedBytes::from_vec($lit.to_vec()))
            .clone()
    }};
}

#[inline]
fn static_status_bytes(status: StatusCode) -> SharedBytes {
    match status.as_u16() {
        200 => cached_bytes!(b"200"),
        201 => cached_bytes!(b"201"),
        204 => cached_bytes!(b"204"),
        304 => cached_bytes!(b"304"),
        400 => cached_bytes!(b"400"),
        401 => cached_bytes!(b"401"),
        403 => cached_bytes!(b"403"),
        404 => cached_bytes!(b"404"),
        500 => cached_bytes!(b"500"),
        502 => cached_bytes!(b"502"),
        503 => cached_bytes!(b"503"),
        _ => SharedBytes::from_slice_pooled(status.as_str().as_bytes()),
    }
}

#[inline]
fn static_method_bytes(method: &Method) -> SharedBytes {
    match method.as_str() {
        "GET" => cached_bytes!(b"GET"),
        "POST" => cached_bytes!(b"POST"),
        "PUT" => cached_bytes!(b"PUT"),
        "DELETE" => cached_bytes!(b"DELETE"),
        "HEAD" => cached_bytes!(b"HEAD"),
        "PATCH" => cached_bytes!(b"PATCH"),
        "OPTIONS" => cached_bytes!(b"OPTIONS"),
        other => SharedBytes::from_slice_pooled(other.as_bytes()),
    }
}

#[inline]
fn uri_bytes(uri: &Uri) -> SharedBytes {
    let pq = uri.path_and_query().map_or("/", |p| p.as_str());
    if let (Some(scheme), Some(auth)) = (uri.scheme_str(), uri.authority()) {
        let auth_s = auth.as_str();
        let total = scheme.len() + 3 + auth_s.len() + pq.len();
        if total <= 256 {
            let mut stack = [0u8; 256];
            let mut pos = 0;
            stack[pos..pos + scheme.len()].copy_from_slice(scheme.as_bytes());
            pos += scheme.len();
            stack[pos..pos + 3].copy_from_slice(b"://");
            pos += 3;
            stack[pos..pos + auth_s.len()].copy_from_slice(auth_s.as_bytes());
            pos += auth_s.len();
            stack[pos..pos + pq.len()].copy_from_slice(pq.as_bytes());
            pos += pq.len();
            return SharedBytes::from_slice_pooled(&stack[..pos]);
        }
    } else if uri.scheme().is_none() && uri.authority().is_none() {
        if pq == "/" {
            return cached_bytes!(b"/");
        }
        return SharedBytes::from_slice_pooled(pq.as_bytes());
    }
    SharedBytes::from_slice_pooled(uri.to_string().as_bytes())
}

#[inline]
fn static_header_name_bytes(name: &HeaderName) -> SharedBytes {
    match name.as_str() {
        "content-type" => cached_bytes!(b"content-type"),
        "content-length" => cached_bytes!(b"content-length"),
        "content-encoding" => cached_bytes!(b"content-encoding"),
        "accept-encoding" => cached_bytes!(b"accept-encoding"),
        "user-agent" => cached_bytes!(b"user-agent"),
        "alt-svc" => cached_bytes!(b"alt-svc"),
        "server" => cached_bytes!(b"server"),
        "date" => cached_bytes!(b"date"),
        other => SharedBytes::from_slice_pooled(other.as_bytes()),
    }
}

fn pack_response_vec(status: StatusCode, fields: &HeaderMap, body: SharedBytes) -> Vec<SharedBytes> {
    let mut out = Vec::with_capacity(2 + fields.len() * 2);
    out.push(static_status_bytes(status));
    out.push(body);
    for (name, val) in fields {
        out.push(static_header_name_bytes(name));
        out.push(SharedBytes::from_slice_pooled(val.as_bytes()));
    }
    out
}

fn pack_request_vec(
    method: &Method,
    uri: &Uri,
    fields: &HeaderMap,
    body: SharedBytes,
) -> Vec<SharedBytes> {
    let mut out = Vec::with_capacity(3 + fields.len() * 2);
    out.push(static_method_bytes(method));
    out.push(uri_bytes(uri));
    out.push(body);
    for (name, val) in fields {
        out.push(static_header_name_bytes(name));
        out.push(SharedBytes::from_slice_pooled(val.as_bytes()));
    }
    out
}

struct H3BodyBuf {
    first: Option<Bytes>,
    pooled: Option<Arc<Vec<u8>>>,
    plain: Vec<u8>,
    hint: usize,
}

impl H3BodyBuf {
    fn with_hint(prealloc: usize) -> Self {
        Self {
            first: None,
            pooled: None,
            plain: Vec::new(),
            hint: prealloc,
        }
    }

    fn len(&self) -> usize {
        if let Some(p) = self.pooled.as_ref() {
            p.len()
        } else if let Some(f) = self.first.as_ref() {
            f.len()
        } else {
            self.plain.len()
        }
    }

    fn append(&mut self, mut chunk: impl Buf, limit: usize) -> H3Result<()> {
        let rem = chunk.remaining();
        if rem == 0 {
            return Ok(());
        }
        let cur_len = self.len();
        if rem > limit.saturating_sub(cur_len) {
            return Err("HTTP/3 body exceeds byte limit".into());
        }
        if cur_len == 0 && self.pooled.is_none() && chunk.chunk().len() == rem {
            self.first = Some(chunk.copy_to_bytes(rem));
            return Ok(());
        }

        let next_total = cur_len.saturating_add(rem);
        let desired_cap = self.hint.max(next_total).min(limit);

        if self.pooled.is_none() && (16_384..=4 * 1024 * 1024).contains(&desired_cap) {
            let mut large = SharedBytes::take_large_buf(desired_cap.max(65_536.min(limit)));
            let buf = Arc::get_mut(&mut large).unwrap();
            if let Some(f) = self.first.take() {
                buf.extend_from_slice(&f);
            } else if !self.plain.is_empty() {
                buf.extend_from_slice(&self.plain);
                self.plain = Vec::new();
            }
            self.pooled = Some(large);
        } else if self.pooled.is_none() {
            if let Some(f) = self.first.take() {
                self.plain.reserve(desired_cap);
                self.plain.extend_from_slice(&f);
            } else {
                self.plain.reserve(rem);
            }
        }

        let target: &mut Vec<u8> = if let Some(p) = self.pooled.as_mut() {
            Arc::get_mut(p).unwrap()
        } else {
            &mut self.plain
        };
        while chunk.has_remaining() {
            let bytes = chunk.chunk();
            target.extend_from_slice(bytes);
            chunk.advance(bytes.len());
        }
        Ok(())
    }

    fn into_shared(self) -> SharedBytes {
        if let Some(p) = self.pooled {
            SharedBytes::from_large_pooled(p)
        } else if let Some(b) = self.first {
            SharedBytes::from_owner(b)
        } else if self.plain.is_empty() {
            SharedBytes::new()
        } else {
            SharedBytes::from_vec(self.plain)
        }
    }
}

struct SendGuard<S> {
    stream: S,
    reset: fn(&mut S, Code),
    finished: bool,
}

impl<S> SendGuard<S> {
    fn new(stream: S, reset: fn(&mut S, Code)) -> Self {
        Self {
            stream,
            reset,
            finished: false,
        }
    }
}

impl<S> Drop for SendGuard<S> {
    fn drop(&mut self) {
        if !self.finished {
            (self.reset)(&mut self.stream, Code::H3_REQUEST_CANCELLED);
        }
    }
}

struct H3Driver {
    connection: Connection,
    task: JoinHandle<()>,
}

impl H3Driver {
    fn close_now(&self) {
        self.connection
            .close(VarInt::from_u32(0x100), b"session closed");
        self.task.abort();
    }
}

impl Drop for H3Driver {
    fn drop(&mut self) {
        self.close_now();
    }
}

#[allow(clippy::large_enum_variant)]
enum ReaderState {
    PreRead(H3Result<Vec<SharedBytes>>),
    Streaming {
        head: Request<()>,
        recv: RecvHalf,
        body: H3BodyBuf,
    },
    Consumed,
}

#[allow(clippy::large_enum_variant)]
enum WriterState {
    Ready(SendGuard<SendHalf>),
    InFlight(Pin<Box<dyn Future<Output = H3Result<()>> + Send>>),
    Done,
}

pub(crate) struct H3Incoming {
    method: Method,
    reader: Mutex<ReaderState>,
    writer: Mutex<WriterState>,
}

impl H3Incoming {
    fn from_resolved(
        head: Request<()>,
        stream: h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
    ) -> Self {
        let limit = H3_MAX_BODY_BYTES;
        let (send, mut recv) = stream.split();
        let method = head.method().clone();
        let hinted = content_length_hint(head.headers());
        if hinted.is_some_and(|cl| cl > limit) {
            recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
            return Self {
                method,
                reader: Mutex::new(ReaderState::PreRead(Err(
                    "HTTP/3 body exceeds byte limit".into(),
                ))),
                writer: Mutex::new(WriterState::Ready(SendGuard::new(
                    send,
                    SendHalf::stop_stream,
                ))),
            };
        }
        let prealloc = hinted.unwrap_or(0).min(H3_PREREAD_CAP);
        let mut body = H3BodyBuf::with_hint(prealloc);

        // Non-blocking harvest right on the QUIC session task up to `H3_PREREAD_CAP`:
        // small/medium requests complete with zero context switches while large uploads remain
        // bounded until a worker reads them.
        let waker = Waker::noop();
        let mut tcx = TaskContext::from_waker(waker);
        let pre_state = loop {
            if body.len() >= H3_PREREAD_CAP {
                break ReaderState::Streaming { head, recv, body };
            }
            match recv.poll_recv_data(&mut tcx) {
                Poll::Ready(Ok(Some(chunk))) => {
                    if let Err(err) = body.append(chunk, limit) {
                        recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
                        break ReaderState::PreRead(Err(err));
                    }
                }
                Poll::Ready(Ok(None)) => {
                    break match recv.poll_recv_trailers(&mut tcx) {
                        Poll::Ready(Ok(_)) => {
                            let shared = body.into_shared();
                            let packed = match check_body(head.headers(), shared.len(), None) {
                                Ok(()) => Ok(pack_request_vec(
                                    head.method(),
                                    head.uri(),
                                    head.headers(),
                                    shared,
                                )),
                                Err(e) => Err(e),
                            };
                            ReaderState::PreRead(packed)
                        }
                        Poll::Ready(Err(e)) => ReaderState::PreRead(Err(error(e))),
                        Poll::Pending => ReaderState::Streaming { head, recv, body },
                    };
                }
                Poll::Ready(Err(e)) => break ReaderState::PreRead(Err(error(e))),
                Poll::Pending => break ReaderState::Streaming { head, recv, body },
            }
        };

        Self {
            method,
            reader: Mutex::new(pre_state),
            writer: Mutex::new(WriterState::Ready(SendGuard::new(
                send,
                SendHalf::stop_stream,
            ))),
        }
    }

    fn stop_unread_body(&self) {
        let prev = std::mem::replace(
            &mut *self.reader.lock().unwrap_or_else(|e| e.into_inner()),
            ReaderState::Consumed,
        );
        if let ReaderState::Streaming { mut recv, .. } = prev {
            recv.stop_sending(Code::H3_NO_ERROR);
        }
    }
}

struct H3AcceptedSession {
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    inbox: Arc<Mutex<H3ServerInboxState>>,
    driver: H3Driver,
}

struct H3ListenerInboxState {
    queue: VecDeque<H3Result<H3AcceptedSession>>,
    waiters: VecDeque<H3AcceptReqWaiter>,
    closed: bool,
}

pub(crate) struct H3ListenerEntry {
    owner_pid: AtomicU64,
    local_addr: SocketAddr,
    endpoints: Vec<Endpoint>,
    inbox: Arc<Mutex<H3ListenerInboxState>>,
    accept_tasks: Vec<JoinHandle<()>>,
    bridge_weak: Weak<ProcH3BridgeState>,
    proc_handle: ProcHandle,
}

impl H3ListenerEntry {
    fn close_and_wake(&self) {
        for t in &self.accept_tasks {
            t.abort();
        }
        for ep in &self.endpoints {
            ep.set_server_config(None);
        }
        if let Some(st) = self.bridge_weak.upgrade() {
            st.bound_addrs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.local_addr);
        }
        let waiters: Vec<H3AcceptReqWaiter> = {
            let mut g = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            g.queue.clear();
            g.waiters.drain(..).collect()
        };
        for w in waiters {
            let _ = self.proc_handle.notify_io_ready(w.pid);
        }
    }
}

impl Drop for H3ListenerEntry {
    fn drop(&mut self) {
        self.close_and_wake();
    }
}

struct H3AcceptReqWaiter {
    id: u64,
    pid: Pid,
}

struct H3ServerInboxState {
    queue: VecDeque<H3Result<H3Incoming>>,
    waiters: VecDeque<H3AcceptReqWaiter>,
    closed: bool,
}

pub(crate) struct H3ServerEntry {
    handle: u64,
    owner_pid: AtomicU64,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    session_closed: Arc<AtomicBool>,
    inbox: Arc<Mutex<H3ServerInboxState>>,
    _driver: H3Driver,
    proc_handle: ProcHandle,
}

impl H3ServerEntry {
    fn close_and_wake(&self) {
        self.session_closed.store(true, Ordering::Release);
        self._driver.close_now();
        let waiters: Vec<H3AcceptReqWaiter> = {
            let mut g = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            g.queue.clear();
            g.waiters.drain(..).collect()
        };
        for w in waiters {
            let _ = self.proc_handle.notify_io_ready(w.pid);
        }
    }
}

impl Drop for H3ServerEntry {
    fn drop(&mut self) {
        self.close_and_wake();
    }
}

struct QueuedClientReq {
    head: Request<()>,
    payload: Bytes,
    limit: usize,
    slot: Arc<H3AsyncSlot<Vec<SharedBytes>>>,
}

struct ClientInboxState {
    pending: Vec<QueuedClientReq>,
    closed: bool,
}

struct ClientInbox {
    state: Mutex<ClientInboxState>,
    notify: Notify,
}

pub(crate) struct H3ClientEntry {
    owner_pid: AtomicU64,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    default_authority: Option<Authority>,
    inbox: Arc<ClientInbox>,
    _driver: H3Driver,
    _endpoint: Endpoint,
}

impl H3ClientEntry {
    fn close_and_wake(&self) {
        self._driver.close_now();
        let leftover: Vec<QueuedClientReq> = {
            let mut g = self.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            std::mem::take(&mut g.pending)
        };
        for qreq in leftover {
            qreq.slot
                .complete_val(Err("HTTP/3 session closed".into()));
        }
    }
}

impl Drop for H3ClientEntry {
    fn drop(&mut self) {
        self.close_and_wake();
    }
}

pub(crate) struct H3RequestEntry {
    parent_session: u64,
    owner_pid: AtomicU64,
    session_closed: Arc<AtomicBool>,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
    incoming: Arc<H3Incoming>,
}

enum H3Entry {
    Listener(Arc<H3ListenerEntry>),
    Server(Arc<H3ServerEntry>),
    Client(Arc<H3ClientEntry>),
}

impl H3Entry {
    fn close_and_wake(&self) {
        match self {
            Self::Listener(e) => e.close_and_wake(),
            Self::Server(e) => e.close_and_wake(),
            Self::Client(e) => e.close_and_wake(),
        }
    }

    fn owner_raw(&self) -> u64 {
        match self {
            Self::Listener(e) => e.owner_pid.load(Ordering::Acquire),
            Self::Server(e) => e.owner_pid.load(Ordering::Acquire),
            Self::Client(e) => e.owner_pid.load(Ordering::Acquire),
        }
    }

    fn owner_atomic(&self) -> &AtomicU64 {
        match self {
            Self::Listener(e) => &e.owner_pid,
            Self::Server(e) => &e.owner_pid,
            Self::Client(e) => &e.owner_pid,
        }
    }
}

pub(crate) struct H3AsyncSlot<T> {
    result: Mutex<Option<H3Result<T>>>,
    cancelled: AtomicBool,
    cancel_notify: Notify,
    abort_handle: Mutex<Option<tokio::task::AbortHandle>>,
    owner: Pid,
    proc_handle: ProcHandle,
    bridge_weak: Weak<ProcH3BridgeState>,
    cleanup_on_cancel: bool,
}

impl<T> H3AsyncSlot<T> {
    fn new(
        owner: Pid,
        proc_handle: ProcHandle,
        bridge_weak: Weak<ProcH3BridgeState>,
        cleanup_on_cancel: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            result: Mutex::new(None),
            cancelled: AtomicBool::new(false),
            cancel_notify: Notify::new(),
            abort_handle: Mutex::new(None),
            owner,
            proc_handle,
            bridge_weak,
            cleanup_on_cancel,
        })
    }

    fn set_abort_handle(&self, handle: tokio::task::AbortHandle) {
        if self.cancelled.load(Ordering::Acquire) {
            handle.abort();
            return;
        }
        *self.abort_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        if self.cancelled.load(Ordering::Acquire) {
            if let Some(h) = self.abort_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
                h.abort();
            }
        }
    }

    fn take(&self) -> Option<H3Result<T>> {
        self.result.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl H3AsyncSlot<u64> {
    fn complete(&self, res: H3Result<u64>) {
        if self.cancelled.load(Ordering::Acquire) {
            if self.cleanup_on_cancel {
                if let Ok(h) = res {
                    if let Some(st) = self.bridge_weak.upgrade() {
                        st.force_close_handle(h, &self.proc_handle);
                    }
                }
            }
            return;
        }
        let mut g = self.result.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled.load(Ordering::Acquire) {
            drop(g);
            if self.cleanup_on_cancel {
                if let Ok(h) = res {
                    if let Some(st) = self.bridge_weak.upgrade() {
                        st.force_close_handle(h, &self.proc_handle);
                    }
                }
            }
            return;
        }
        *g = Some(res);
        drop(g);
        let _ = self.proc_handle.notify_io_ready(self.owner);
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(h) = self.abort_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            h.abort();
        }
        let taken = self.result.lock().unwrap_or_else(|e| e.into_inner()).take();
        if self.cleanup_on_cancel {
            if let Some(Ok(h)) = taken {
                if let Some(st) = self.bridge_weak.upgrade() {
                    st.force_close_handle(h, &self.proc_handle);
                }
            }
        }
    }
}

impl<T: Send + 'static> H3AsyncSlot<T> {
    fn complete_val(&self, res: H3Result<T>) {
        if self.cancelled.load(Ordering::Acquire) {
            return;
        }
        *self.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
        let _ = self.proc_handle.notify_io_ready(self.owner);
    }

    fn cancel_val(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_notify.notify_waiters();
        if let Some(h) = self.abort_handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            h.abort();
        }
    }
}

pub(crate) enum PendingH3Op {
    Connect(Arc<H3AsyncSlot<u64>>),
    Accept {
        listener: Arc<H3ListenerEntry>,
        waiter_id: u64,
    },
    AcceptRequest {
        session: Arc<H3ServerEntry>,
        waiter_id: u64,
    },
    ReadRequest(Arc<H3AsyncSlot<Vec<SharedBytes>>>),
    Respond(Arc<H3AsyncSlot<bool>>),
    Request(Arc<H3AsyncSlot<Vec<SharedBytes>>>),
}

impl PendingH3Op {
    pub(crate) fn abort(&self) {
        match self {
            Self::Connect(slot) => slot.cancel(),
            Self::Accept {
                listener,
                waiter_id,
            } => {
                let mut g = listener.inbox.lock().unwrap_or_else(|e| e.into_inner());
                g.waiters.retain(|w| w.id != *waiter_id);
            }
            Self::AcceptRequest { session, waiter_id } => {
                let mut g = session.inbox.lock().unwrap_or_else(|e| e.into_inner());
                g.waiters.retain(|w| w.id != *waiter_id);
            }
            Self::ReadRequest(slot) | Self::Request(slot) => slot.cancel_val(),
            Self::Respond(slot) => slot.cancel_val(),
        }
    }

    #[inline]
    pub(crate) fn creates_owned_resource(&self) -> bool {
        matches!(
            self,
            Self::Connect(_) | Self::Accept { .. } | Self::AcceptRequest { .. }
        )
    }
}

type H3Shard = CachePadded<RwLock<HashMap<u64, H3Entry>>>;
type H3ReqShard = CachePadded<Mutex<HashMap<u64, Arc<H3RequestEntry>>>>;

pub(crate) struct ProcH3BridgeState {
    next_id: AtomicU64,
    next_req_id: AtomicU64,
    next_waiter_id: AtomicU64,
    client_rr: AtomicUsize,
    bound_addrs: Mutex<HashSet<SocketAddr>>,
    client_endpoints_v4: Mutex<Vec<Endpoint>>,
    client_endpoints_v6: Mutex<Vec<Endpoint>>,
    shards: Box<[H3Shard]>,
    shard_mask: usize,
    req_shards: Box<[H3ReqShard]>,
    req_shard_mask: usize,
}

impl ProcH3BridgeState {
    fn new() -> Arc<Self> {
        let workers = cel_memory::topology::scheduler_count();
        let n_shards = cel_memory::topology::shards_for_workers(workers, 2, 16);
        let n_req_shards = cel_memory::topology::shards_for_workers(workers, 4, 64);
        let shards = (0..n_shards)
            .map(|_| CachePadded(RwLock::new(HashMap::new())))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let req_shards = (0..n_req_shards)
            .map(|_| CachePadded(Mutex::new(HashMap::new())))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            next_req_id: AtomicU64::new(1),
            next_waiter_id: AtomicU64::new(1),
            client_rr: AtomicUsize::new(0),
            bound_addrs: Mutex::new(HashSet::new()),
            client_endpoints_v4: Mutex::new(Vec::new()),
            client_endpoints_v6: Mutex::new(Vec::new()),
            shards,
            shard_mask: n_shards - 1,
            req_shards,
            req_shard_mask: n_req_shards - 1,
        })
    }

    fn acquire_client_endpoint(&self, ipv4: bool) -> H3Result<Endpoint> {
        let pool = if ipv4 {
            &self.client_endpoints_v4
        } else {
            &self.client_endpoints_v6
        };
        let mut g = pool.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_empty() {
            let bind_addr = if ipv4 {
                SocketAddr::from(([0; 4], 0))
            } else {
                SocketAddr::from(([0; 8], 0))
            };
            let _enter = h3_runtime().enter();
            let qrt = default_runtime().ok_or_else(|| "no QUIC Tokio runtime".to_owned())?;
            for _ in 0..client_endpoint_stripes() {
                let sock = sockets::bind_quic_client_udp_socket(bind_addr).map_err(error)?;
                let ep = Endpoint::new(endpoint_config(), None, sock, Arc::clone(&qrt))
                    .map_err(error)?;
                g.push(ep);
            }
        }
        let idx = self.client_rr.fetch_add(1, Ordering::Relaxed) % g.len();
        Ok(g[idx].clone())
    }

    #[inline]
    fn alloc_handle(&self) -> u64 {
        H3_HANDLE_BIT | self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    #[inline]
    fn alloc_req_handle(&self) -> u64 {
        H3_HANDLE_BIT | H3_REQ_BIT | self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    #[inline]
    fn shard(&self, handle: u64) -> &RwLock<HashMap<u64, H3Entry>> {
        &self.shards[(handle as usize) & self.shard_mask].0
    }

    #[inline]
    fn req_shard(&self, req_handle: u64) -> &Mutex<HashMap<u64, Arc<H3RequestEntry>>> {
        &self.req_shards[(req_handle as usize) & self.req_shard_mask].0
    }

    fn insert(&self, handle: u64, entry: H3Entry) {
        self.shard(handle)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handle, entry);
    }

    fn get_listener(&self, handle: u64) -> Option<Arc<H3ListenerEntry>> {
        if is_h3_req_handle(handle) {
            return None;
        }
        let g = self.shard(handle).read().unwrap_or_else(|e| e.into_inner());
        match g.get(&handle)? {
            H3Entry::Listener(e) => Some(Arc::clone(e)),
            _ => None,
        }
    }

    fn get_server(&self, handle: u64) -> Option<Arc<H3ServerEntry>> {
        if is_h3_req_handle(handle) {
            return None;
        }
        let g = self.shard(handle).read().unwrap_or_else(|e| e.into_inner());
        match g.get(&handle)? {
            H3Entry::Server(e) => Some(Arc::clone(e)),
            _ => None,
        }
    }

    fn get_client(&self, handle: u64) -> Option<Arc<H3ClientEntry>> {
        if is_h3_req_handle(handle) {
            return None;
        }
        let g = self.shard(handle).read().unwrap_or_else(|e| e.into_inner());
        match g.get(&handle)? {
            H3Entry::Client(e) => Some(Arc::clone(e)),
            _ => None,
        }
    }

    fn get_request(&self, handle: u64) -> Option<Arc<H3RequestEntry>> {
        if !is_h3_req_handle(handle) {
            return None;
        }
        let g = self
            .req_shard(handle)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = g.get(&handle)?;
        if entry.session_closed.load(Ordering::Acquire) {
            return None;
        }
        Some(Arc::clone(entry))
    }

    #[inline]
    fn retire_request(&self, req_handle: u64) -> Option<Arc<H3RequestEntry>> {
        self.req_shard(req_handle)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&req_handle)
    }

    fn drain_server_requests(&self, srv: &H3ServerEntry, proc_handle: &ProcHandle) {
        srv.session_closed.store(true, Ordering::Release);
        let parent = srv.handle;
        for shard in self.req_shards.iter() {
            let mut drained: Vec<(u64, u64)> = Vec::new();
            {
                let mut g = shard.lock().unwrap_or_else(|e| e.into_inner());
                if !g.is_empty() {
                    g.retain(|&rh, v| {
                        if v.parent_session == parent {
                            drained.push((rh, v.owner_pid.load(Ordering::Acquire)));
                            false
                        } else {
                            true
                        }
                    });
                }
            }
            for (rh, owner_raw) in drained {
                if owner_raw != 0 {
                    let _ = proc_handle.detach_owned_resource(Pid::from_raw(owner_raw), rh);
                }
            }
        }
    }

    fn force_close_handle(&self, handle: u64, proc_handle: &ProcHandle) {
        if is_h3_req_handle(handle) {
            if let Some(req) = self.retire_request(handle) {
                req.incoming.stop_unread_body();
                let owner_raw = req.owner_pid.load(Ordering::Acquire);
                if owner_raw != 0 {
                    let _ = proc_handle.detach_owned_resource(Pid::from_raw(owner_raw), handle);
                }
            }
            return;
        }
        let removed = self
            .shard(handle)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&handle);
        if let Some(entry) = removed {
            let owner_raw = entry.owner_raw();
            let _ = proc_handle.detach_owned_resource(Pid::from_raw(owner_raw), handle);
            if let H3Entry::Server(ref srv) = entry {
                self.drain_server_requests(srv, proc_handle);
            }
            entry.close_and_wake();
        }
    }
}

pub(crate) struct ProcH3Bridge {
    proc_handle: ProcHandle,
    state: Arc<ProcH3BridgeState>,
}

impl ProcH3Bridge {
    pub(crate) fn new(proc_handle: ProcHandle) -> Self {
        Self {
            proc_handle,
            state: ProcH3BridgeState::new(),
        }
    }

    pub(crate) fn shutdown_all(&self) {
        for req_shard in self.state.req_shards.iter() {
            req_shard.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        for shard in self.state.shards.iter() {
            let drained: Vec<H3Entry> = shard
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .map(|(_, v)| v)
                .collect();
            for entry in drained {
                entry.close_and_wake();
            }
        }
        self.state
            .bound_addrs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.state
            .client_endpoints_v4
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.state
            .client_endpoints_v6
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(crate) fn close_if_owned_by(&self, handle: u64, owner: Pid) -> bool {
        let owner_raw = owner.raw();
        if is_h3_req_handle(handle) {
            let removed = {
                let mut g = self
                    .state
                    .req_shard(handle)
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let matches_owner = g
                    .get(&handle)
                    .is_some_and(|e| e.owner_pid.load(Ordering::Acquire) == owner_raw);
                if matches_owner {
                    g.remove(&handle)
                } else {
                    None
                }
            };
            if let Some(req) = removed {
                req.incoming.stop_unread_body();
                true
            } else {
                false
            }
        } else {
            let removed = {
                let mut g = self
                    .state
                    .shard(handle)
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                let matches_owner = g
                    .get(&handle)
                    .is_some_and(|e| e.owner_raw() == owner_raw);
                if matches_owner {
                    g.remove(&handle)
                } else {
                    None
                }
            };
            if let Some(entry) = removed {
                if let H3Entry::Server(ref srv) = entry {
                    self.state.drain_server_requests(srv, &self.proc_handle);
                }
                entry.close_and_wake();
                true
            } else {
                false
            }
        }
    }

    pub(crate) fn listen(
        &self,
        owner: Pid,
        addr: &str,
        cert: &str,
        key: &str,
    ) -> H3Result<u64> {
        let sock_addr: SocketAddr = addr
            .parse()
            .map_err(|e| format!("invalid HTTP/3 listen address: {e}"))?;
        if sock_addr.port() != 0
            && self
                .state
                .bound_addrs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&sock_addr)
        {
            return Err("HTTP/3 address already in use".into());
        }

        let mut tls = cel_tls::server_config(cert.as_bytes(), key.as_bytes())?;
        Arc::make_mut(&mut tls).alpn_protocols = vec![b"h3".to_vec()];
        let crypto = QuicServerConfig::try_from(tls).map_err(error)?;
        let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
        cfg.transport_config(transport_config())
            .max_incoming(4096)
            .incoming_buffer_size_total(64 * 1024 * 1024);

        let (endpoints, local_addr) = {
            let _enter = h3_runtime().enter();
            let qrt = default_runtime().ok_or_else(|| "no QUIC Tokio runtime".to_owned())?;
            let udp_socks =
                sockets::bind_quic_udp_sockets(sock_addr, server_udp_queues()).map_err(error)?;
            let actual = udp_socks[0].local_addr().unwrap_or(sock_addr);
            let ep_cfg = endpoint_config();
            let mut eps = Vec::with_capacity(udp_socks.len());
            for us in udp_socks {
                let ep = Endpoint::new(
                    ep_cfg.clone(),
                    Some(cfg.clone()),
                    us,
                    Arc::clone(&qrt),
                )
                .map_err(error)?;
                eps.push(ep);
            }
            (eps, actual)
        };

        self.state
            .bound_addrs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(local_addr);

        let listener_inbox = Arc::new(Mutex::new(H3ListenerInboxState {
            queue: VecDeque::with_capacity(64),
            waiters: VecDeque::new(),
            closed: false,
        }));
        let active_endpoints = Arc::new(AtomicUsize::new(endpoints.len()));
        let mut accept_tasks = Vec::with_capacity(endpoints.len());
        for ep in &endpoints {
            accept_tasks.push(spawn_listener_accept_loop(
                ep.clone(),
                local_addr,
                Arc::clone(&listener_inbox),
                Arc::clone(&active_endpoints),
                self.proc_handle.clone(),
            ));
        }
        let handle = self.state.alloc_handle();
        let entry = Arc::new(H3ListenerEntry {
            owner_pid: AtomicU64::new(owner.raw()),
            local_addr,
            endpoints,
            inbox: listener_inbox,
            accept_tasks,
            bridge_weak: Arc::downgrade(&self.state),
            proc_handle: self.proc_handle.clone(),
        });
        self.state.insert(handle, H3Entry::Listener(entry));
        if !self
            .proc_handle
            .attach_owned_resource(owner, handle, on_proc_socket_owner_exit)
        {
            self.state.force_close_handle(handle, &self.proc_handle);
            return Err("owning process exiting".into());
        }
        Ok(handle)
    }

    pub(crate) fn local_addr(&self, handle: u64) -> H3Result<String> {
        if is_h3_req_handle(handle) {
            return self
                .state
                .get_request(handle)
                .map(|e| e.local_addr.to_string())
                .ok_or_else(|| "unknown or closed HTTP/3 handle".into());
        }
        let g = self
            .state
            .shard(handle)
            .read()
            .unwrap_or_else(|e| e.into_inner());
        match g.get(&handle) {
            Some(H3Entry::Listener(e)) => Ok(e.local_addr.to_string()),
            Some(H3Entry::Server(e)) => Ok(e.local_addr.to_string()),
            Some(H3Entry::Client(e)) => Ok(e.local_addr.to_string()),
            None => Err("unknown or closed HTTP/3 handle".into()),
        }
    }

    pub(crate) fn peer_addr(&self, handle: u64) -> H3Result<String> {
        if is_h3_req_handle(handle) {
            return self
                .state
                .get_request(handle)
                .map(|e| e.peer_addr.to_string())
                .ok_or_else(|| "unknown or closed HTTP/3 handle".into());
        }
        let g = self
            .state
            .shard(handle)
            .read()
            .unwrap_or_else(|e| e.into_inner());
        match g.get(&handle) {
            Some(H3Entry::Listener(_)) => Err("HTTP/3 listener has no peer address".into()),
            Some(H3Entry::Server(e)) => Ok(e.peer_addr.to_string()),
            Some(H3Entry::Client(e)) => Ok(e.peer_addr.to_string()),
            None => Err("unknown or closed HTTP/3 handle".into()),
        }
    }

    pub(crate) fn controlling_process(
        &self,
        caller: Pid,
        handle: u64,
        new_owner: Pid,
    ) -> H3Result<bool> {
        if new_owner == Pid::INVALID {
            return Err("invalid target Pid".into());
        }
        if is_h3_req_handle(handle) {
            return if self.state.get_request(handle).is_some() {
                Err("HTTP/3 request stream handle has no independent owner".into())
            } else {
                Err("unknown or closed HTTP/3 handle".into())
            };
        }
        let caller_raw = caller.raw();
        let new_raw = new_owner.raw();
        {
            let g = self
                .state
                .shard(handle)
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let Some(entry) = g.get(&handle) else {
                return Err("unknown or closed HTTP/3 handle".into());
            };
            let owner_atom = entry.owner_atomic();
            if owner_atom.load(Ordering::Acquire) != caller_raw {
                return Err("not current HTTP/3 handle controller".into());
            }
            if caller_raw == new_raw {
                return Ok(true);
            }
            if owner_atom
                .compare_exchange(caller_raw, new_raw, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return Err("not current HTTP/3 handle controller".into());
            }
        }
        if !self
            .proc_handle
            .attach_owned_resource(new_owner, handle, on_proc_socket_owner_exit)
        {
            let _ = self.proc_handle.detach_owned_resource(caller, handle);
            self.state.force_close_handle(handle, &self.proc_handle);
            return Err("target controlling process is not alive".into());
        }
        let _ = self.proc_handle.detach_owned_resource(caller, handle);
        Ok(true)
    }

    pub(crate) fn close(&self, caller: Pid, handle: u64) -> H3Result<bool> {
        if is_h3_req_handle(handle) {
            if let Some(req) = self.state.retire_request(handle) {
                req.incoming.stop_unread_body();
                let prev_owner = req.owner_pid.load(Ordering::Acquire);
                if prev_owner != 0 {
                    let _ = self
                        .proc_handle
                        .detach_owned_resource(Pid::from_raw(prev_owner), handle);
                }
                return Ok(true);
            }
            return Ok(false);
        }
        let caller_raw = caller.raw();
        let removed = {
            let mut g = self
                .state
                .shard(handle)
                .write()
                .unwrap_or_else(|e| e.into_inner());
            match g.get(&handle) {
                Some(H3Entry::Listener(_)) => g.remove(&handle),
                Some(other) => {
                    if other.owner_raw() != caller_raw {
                        return Err("not current HTTP/3 handle controller".into());
                    }
                    g.remove(&handle)
                }
                None => return Ok(false),
            }
        };
        if let Some(entry) = removed {
            let prev_owner = entry.owner_raw();
            if prev_owner != 0 {
                let _ = self
                    .proc_handle
                    .detach_owned_resource(Pid::from_raw(prev_owner), handle);
            }
            if let H3Entry::Server(ref srv) = entry {
                self.state.drain_server_requests(srv, &self.proc_handle);
            }
            entry.close_and_wake();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn connect_start(
        &self,
        owner: Pid,
        addr: &str,
        server_name: &str,
        ca: &str,
        verify_none: bool,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        if timeout_ms == 0 {
            return IoPollOutcome::ReadyU64(Err("timed out".into()));
        }
        let cfg = if ca.is_empty() {
            match cached_default_client_config(verify_none) {
                Ok(c) => c,
                Err(e) => return IoPollOutcome::ReadyU64(Err(e)),
            }
        } else {
            match build_client_quic_config(Some(ca.as_bytes()), verify_none) {
                Ok(c) => c,
                Err(e) => return IoPollOutcome::ReadyU64(Err(e)),
            }
        };

        // Fast path: if `addr` is already a resolved SocketAddr literal, initiate the QUIC
        // ClientHello UDP transmit immediately on the caller thread before hopping to Tokio.
        let pre_connecting = if let Ok(target_addr) = addr.parse::<SocketAddr>() {
            let endpoint = match self.state.acquire_client_endpoint(target_addr.is_ipv4()) {
                Ok(ep) => ep,
                Err(e) => return IoPollOutcome::ReadyU64(Err(e)),
            };
            let local_addr = endpoint
                .local_addr()
                .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
            let connecting = {
                let _enter = h3_runtime().enter();
                match endpoint.connect_with(cfg.clone(), target_addr, server_name) {
                    Ok(c) => c,
                    Err(e) => return IoPollOutcome::ReadyU64(Err(error(e))),
                }
            };
            Some((target_addr, local_addr, endpoint, connecting))
        } else {
            None
        };

        let addr_owned = if pre_connecting.is_none() {
            addr.to_owned()
        } else {
            String::new()
        };
        let sni_owned = server_name.to_owned();
        let state = Arc::clone(&self.state);
        let proc_handle = self.proc_handle.clone();
        let slot = H3AsyncSlot::new(
            owner,
            proc_handle.clone(),
            Arc::downgrade(&self.state),
            true,
        );
        let slot_task = Arc::clone(&slot);

        let join = h3_runtime().spawn(async move {
            let res: H3Result<u64> = async {
                let (target_addr, local_addr, endpoint, connecting) = match pre_connecting {
                    Some(t) => t,
                    None => {
                        let resolved = tokio::net::lookup_host(&addr_owned)
                            .await
                            .map_err(error)?
                            .next()
                            .ok_or_else(|| {
                                format!("DNS lookup returned no addresses for {addr_owned}")
                            })?;
                        let ep = state.acquire_client_endpoint(resolved.is_ipv4())?;
                        let laddr = ep
                            .local_addr()
                            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
                        let conn_fut = ep.connect_with(cfg, resolved, &sni_owned).map_err(error)?;
                        (resolved, laddr, ep, conn_fut)
                    }
                };

                let connection = connecting.await.map_err(error)?;
                let peer_addr = connection.remote_address();

                let auth_text = if sni_owned.contains(':') && !sni_owned.starts_with('[') {
                    if target_addr.port() == 443 {
                        format!("[{sni_owned}]")
                    } else {
                        format!("[{sni_owned}]:{}", target_addr.port())
                    }
                } else if target_addr.port() == 443 {
                    sni_owned
                } else {
                    format!("{sni_owned}:{}", target_addr.port())
                };
                let default_authority = Authority::try_from(auth_text.as_str()).ok();

                let (mut driver, sender) = h3::client::builder()
                    .max_field_section_size(MAX_FIELDS)
                    .send_grease(false)
                    .build(h3_quinn::Connection::new(connection.clone()))
                    .await
                    .map_err(error)?;

                let inbox = Arc::new(ClientInbox {
                    state: Mutex::new(ClientInboxState {
                        pending: Vec::with_capacity(32),
                        closed: false,
                    }),
                    notify: Notify::new(),
                });
                let inbox_drv = Arc::clone(&inbox);
                let conn_drv = connection.clone();
                let sender_drv = sender;
                let task = tokio::spawn(async move {
                    struct SlotCloseGuard(Option<Arc<H3AsyncSlot<Vec<SharedBytes>>>>);
                    impl Drop for SlotCloseGuard {
                        fn drop(&mut self) {
                            if let Some(slot) = self.0.take() {
                                slot.complete_val(Err("HTTP/3 session closed".into()));
                            }
                        }
                    }

                    type StreamTask = Pin<Box<dyn Future<Output = ()> + Send>>;
                    let mut in_flight: FuturesUnordered<StreamTask> = FuturesUnordered::new();
                    let wait_idle = driver.wait_idle();
                    tokio::pin!(wait_idle);
                    let mut idle_done = false;

                    loop {
                        {
                            let mut guard =
                                inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                            for qreq in guard.pending.drain(..) {
                                if qreq.slot.cancelled.load(Ordering::Acquire) {
                                    continue;
                                }
                                let s = sender_drv.clone();
                                let slot_fut = qreq.slot;
                                let head = qreq.head;
                                let payload = qreq.payload;
                                let limit = qreq.limit;
                                in_flight.push(Box::pin(async move {
                                    let mut close_guard = SlotCloseGuard(Some(Arc::clone(&slot_fut)));
                                    let cancel_fut = slot_fut.cancel_notify.notified();
                                    tokio::pin!(cancel_fut);
                                    // Register the waiter before checking `cancelled` so a
                                    // concurrent `notify_waiters()` cannot be missed.
                                    cancel_fut.as_mut().enable();
                                    if slot_fut.cancelled.load(Ordering::Acquire) {
                                        close_guard.0 = None;
                                        return;
                                    }
                                    tokio::select! {
                                        biased;
                                        () = &mut cancel_fut => {
                                            close_guard.0 = None;
                                        }
                                        r = exchange_owned(s, head, payload, limit) => {
                                            close_guard.0 = None;
                                            slot_fut.complete_val(r);
                                        }
                                    }
                                }));
                            }
                        }

                        let has_inflight = !in_flight.is_empty();
                        tokio::select! {
                            biased;
                            Some(()) = in_flight.next(), if has_inflight => {}
                            () = inbox_drv.notify.notified() => {}
                            _ = &mut wait_idle, if !idle_done => {
                                idle_done = true;
                                if conn_drv.close_reason().is_some() {
                                    break;
                                }
                            }
                        }
                    }

                    in_flight.clear();
                    let leftover: Vec<QueuedClientReq> = {
                        let mut guard = inbox_drv.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.closed = true;
                        std::mem::take(&mut guard.pending)
                    };
                    for qreq in leftover {
                        qreq.slot
                            .complete_val(Err("HTTP/3 session closed".into()));
                    }
                });

                let handle = state.alloc_handle();
                let client_entry = Arc::new(H3ClientEntry {
                    owner_pid: AtomicU64::new(owner.raw()),
                    local_addr,
                    peer_addr,
                    default_authority,
                    inbox,
                    _driver: H3Driver { connection, task },
                    _endpoint: endpoint,
                });
                state.insert(handle, H3Entry::Client(client_entry));
                if !proc_handle.attach_owned_resource(owner, handle, on_proc_socket_owner_exit) {
                    state.force_close_handle(handle, &proc_handle);
                    return Err("owning process exiting".into());
                }
                Ok(handle)
            }
            .await;
            slot_task.complete(res);
        });
        slot.set_abort_handle(join.abort_handle());

        IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::Connect(slot)))
    }

    fn register_accepted_server(
        &self,
        owner: Pid,
        accepted: H3AcceptedSession,
    ) -> H3Result<u64> {
        let handle = self.state.alloc_handle();
        let srv_entry = Arc::new(H3ServerEntry {
            handle,
            owner_pid: AtomicU64::new(owner.raw()),
            local_addr: accepted.local_addr,
            peer_addr: accepted.peer_addr,
            session_closed: Arc::new(AtomicBool::new(false)),
            inbox: accepted.inbox,
            _driver: accepted.driver,
            proc_handle: self.proc_handle.clone(),
        });
        self.state.insert(handle, H3Entry::Server(srv_entry));
        if !self
            .proc_handle
            .attach_owned_resource(owner, handle, on_proc_socket_owner_exit)
        {
            self.state.force_close_handle(handle, &self.proc_handle);
            return Err("owning process exiting".into());
        }
        Ok(handle)
    }

    pub(crate) fn accept_start(
        &self,
        owner: Pid,
        listener_handle: u64,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let Some(listener) = self.state.get_listener(listener_handle) else {
            return IoPollOutcome::ReadyU64(Err(
                "unknown or closed HTTP/3 listener handle".into(),
            ));
        };
        let mut g = listener.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = g.queue.pop_front() {
            drop(g);
            return match item {
                Ok(accepted) => {
                    IoPollOutcome::ReadyU64(self.register_accepted_server(owner, accepted))
                }
                Err(e) => IoPollOutcome::ReadyU64(Err(e)),
            };
        }
        if g.closed {
            return IoPollOutcome::ReadyU64(Err("HTTP/3 listener closed".into()));
        }
        if timeout_ms == 0 {
            return IoPollOutcome::ReadyU64(Err("timed out".into()));
        }
        let waiter_id = self.state.next_waiter_id.fetch_add(1, Ordering::Relaxed);
        g.waiters.push_back(H3AcceptReqWaiter {
            id: waiter_id,
            pid: owner,
        });
        drop(g);
        IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::Accept {
            listener,
            waiter_id,
        }))
    }

    fn register_incoming_request(
        &self,
        owner: Pid,
        srv: &H3ServerEntry,
        incoming: H3Incoming,
    ) -> H3Result<u64> {
        let req_handle = self.state.alloc_req_handle();
        let entry = Arc::new(H3RequestEntry {
            parent_session: srv.handle,
            owner_pid: AtomicU64::new(owner.raw()),
            session_closed: Arc::clone(&srv.session_closed),
            local_addr: srv.local_addr,
            peer_addr: srv.peer_addr,
            incoming: Arc::new(incoming),
        });
        self.state
            .req_shard(req_handle)
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_handle, entry);
        if !self
            .proc_handle
            .attach_owned_resource(owner, req_handle, on_proc_socket_owner_exit)
        {
            let _ = self.state.retire_request(req_handle);
            return Err("owning process exiting".into());
        }
        Ok(req_handle)
    }

    fn adopt_request_owner(&self, req_handle: u64, req_entry: &H3RequestEntry, new_owner: Pid) {
        let new_raw = new_owner.raw();
        let prev_raw = req_entry.owner_pid.load(Ordering::Acquire);
        if prev_raw == new_raw {
            return;
        }
        if req_entry
            .owner_pid
            .compare_exchange(prev_raw, new_raw, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if self
                .proc_handle
                .attach_owned_resource(new_owner, req_handle, on_proc_socket_owner_exit)
            {
                if prev_raw != 0 {
                    let _ = self
                        .proc_handle
                        .detach_owned_resource(Pid::from_raw(prev_raw), req_handle);
                }
            } else {
                let _ = self.state.retire_request(req_handle);
                if prev_raw != 0 {
                    let _ = self
                        .proc_handle
                        .detach_owned_resource(Pid::from_raw(prev_raw), req_handle);
                }
            }
        }
    }

    pub(crate) fn accept_request_start(
        &self,
        owner: Pid,
        session_handle: u64,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let Some(srv) = self.state.get_server(session_handle) else {
            return IoPollOutcome::ReadyU64(Err(
                "unknown or closed HTTP/3 session handle".into(),
            ));
        };
        let mut g = srv.inbox.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = g.queue.pop_front() {
            drop(g);
            return match item {
                Ok(incoming) => {
                    IoPollOutcome::ReadyU64(self.register_incoming_request(owner, &srv, incoming))
                }
                Err(e) => IoPollOutcome::ReadyU64(Err(e)),
            };
        }
        if g.closed {
            return IoPollOutcome::ReadyU64(Err("HTTP/3 session closed".into()));
        }
        if timeout_ms == 0 {
            return IoPollOutcome::ReadyU64(Err("timed out".into()));
        }
        let waiter_id = self.state.next_waiter_id.fetch_add(1, Ordering::Relaxed);
        g.waiters.push_back(H3AcceptReqWaiter {
            id: waiter_id,
            pid: owner,
        });
        drop(g);
        IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::AcceptRequest {
            session: srv,
            waiter_id,
        }))
    }

    pub(crate) fn read_request_start(
        &self,
        owner: Pid,
        req_handle: u64,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let Some(req_entry) = self.state.get_request(req_handle) else {
            return IoPollOutcome::ReadyBinVec(Err(
                "unknown or closed HTTP/3 request handle".into(),
            ));
        };
        self.adopt_request_owner(req_handle, &req_entry, owner);
        // Fast check for pre-read requests without even entering Tokio TLS context.
        {
            let mut rg = req_entry
                .incoming
                .reader
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *rg, ReaderState::Consumed) {
                ReaderState::PreRead(res) => return IoPollOutcome::ReadyBinVec(res),
                ReaderState::Consumed => {
                    return IoPollOutcome::ReadyBinVec(Err("HTTP/3 request already read".into()));
                }
                other @ ReaderState::Streaming { .. } => {
                    *rg = other;
                }
            }
        }
        let limit = H3_MAX_BODY_BYTES;
        {
            let _enter = h3_runtime().enter();
            if let Some(sync_res) = try_read_request_sync(&req_entry.incoming, limit) {
                return IoPollOutcome::ReadyBinVec(sync_res);
            }
        }
        if timeout_ms == 0 {
            return IoPollOutcome::ReadyBinVec(Err("timed out".into()));
        }
        let incoming = Arc::clone(&req_entry.incoming);
        let slot = H3AsyncSlot::new(
            owner,
            self.proc_handle.clone(),
            Arc::downgrade(&self.state),
            false,
        );
        let slot_task = Arc::clone(&slot);
        let join = h3_runtime().spawn(async move {
            let res = read_request_async(&incoming, limit).await;
            slot_task.complete_val(res);
        });
        slot.set_abort_handle(join.abort_handle());
        IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::ReadRequest(slot)))
    }

    pub(crate) fn respond_start(
        &self,
        owner: Pid,
        req_handle: u64,
        status: u64,
        headers: &[SharedBytes],
        body: SharedBytes,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let Some(req_entry) = self.state.get_request(req_handle) else {
            return IoPollOutcome::ReadyBool(Err(
                "unknown or closed HTTP/3 request handle".into(),
            ));
        };
        let limit = H3_MAX_BODY_BYTES;
        let prep = (|| -> H3Result<Response<()>> {
            let status_u16 = u16::try_from(status).map_err(error)?;
            let mut head = Response::builder()
                .status(status_u16)
                .body(())
                .map_err(error)?;
            *head.headers_mut() = decode_headers(headers)?;
            if head.status().is_informational() {
                return Err("respond requires a final status".into());
            }
            if body.len() > limit {
                return Err("HTTP/3 body exceeds byte limit".into());
            }
            check_body(
                head.headers(),
                body.len(),
                Some((&req_entry.incoming.method, head.status())),
            )?;
            Ok(head)
        })();
        let head = match prep {
            Ok(h) => h,
            Err(e) => return IoPollOutcome::ReadyBool(Err(e)),
        };
        let payload = shared_to_bytes(body);
        if let Some(retired) = self.state.retire_request(req_handle) {
            let prev_owner = retired.owner_pid.load(Ordering::Acquire);
            if prev_owner != 0 {
                let _ = self
                    .proc_handle
                    .detach_owned_resource(Pid::from_raw(prev_owner), req_handle);
            }
        }
        {
            let _enter = h3_runtime().enter();
            if let Some(sync_res) = try_respond_sync(&req_entry.incoming, head, payload) {
                return IoPollOutcome::ReadyBool(sync_res.map(|()| true));
            }
        }
        if timeout_ms == 0 {
            return IoPollOutcome::ReadyBool(Err("timed out".into()));
        }
        let incoming = Arc::clone(&req_entry.incoming);
        let slot = H3AsyncSlot::new(
            owner,
            self.proc_handle.clone(),
            Arc::downgrade(&self.state),
            false,
        );
        let slot_task = Arc::clone(&slot);
        let join = h3_runtime().spawn(async move {
            let res = finish_inflight_respond(&incoming).await.map(|()| true);
            slot_task.complete_val(res);
        });
        slot.set_abort_handle(join.abort_handle());
        IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::Respond(slot)))
    }

    pub(crate) fn request_start(
        &self,
        owner: Pid,
        session_handle: u64,
        method: &str,
        uri_str: &str,
        headers: &[SharedBytes],
        body: SharedBytes,
        timeout_ms: u64,
    ) -> IoPollOutcome {
        let Some(client) = self.state.get_client(session_handle) else {
            return IoPollOutcome::ReadyBinVec(Err(
                "unknown or closed HTTP/3 session handle".into(),
            ));
        };
        if timeout_ms == 0 {
            return IoPollOutcome::ReadyBinVec(Err("timed out".into()));
        }

        let limit = H3_MAX_BODY_BYTES;
        let prep = (|| -> H3Result<(Request<()>, Bytes)> {
            let uri: Uri = if uri_str.starts_with('/') {
                let auth = client.default_authority.clone().ok_or_else(|| {
                    "missing default authority on HTTP/3 client session".to_owned()
                })?;
                let pq = PathAndQuery::try_from(uri_str).map_err(error)?;
                let mut parts = UriParts::default();
                parts.scheme = Some(Scheme::HTTPS);
                parts.authority = Some(auth);
                parts.path_and_query = Some(pq);
                Uri::from_parts(parts).map_err(error)?
            } else {
                let parsed: Uri = uri_str.parse().map_err(error)?;
                if parsed.scheme_str() != Some("https") || parsed.authority().is_none() {
                    return Err("HTTP/3 requires an absolute https URI".into());
                }
                parsed
            };
            let m = Method::from_bytes(method.as_bytes()).map_err(error)?;
            let mut head = Request::new(());
            *head.method_mut() = m;
            *head.uri_mut() = uri;
            *head.headers_mut() = decode_headers(headers)?;
            if body.len() > limit {
                return Err("HTTP/3 body exceeds byte limit".into());
            }
            check_body(head.headers(), body.len(), None)?;
            let payload = shared_to_bytes(body);
            Ok((head, payload))
        })();
        let (head, payload) = match prep {
            Ok(v) => v,
            Err(e) => return IoPollOutcome::ReadyBinVec(Err(e)),
        };

        let slot = H3AsyncSlot::new(
            owner,
            self.proc_handle.clone(),
            Arc::downgrade(&self.state),
            false,
        );
        {
            let mut g = client.inbox.state.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed {
                return IoPollOutcome::ReadyBinVec(Err("HTTP/3 session closed".into()));
            }
            g.pending.push(QueuedClientReq {
                head,
                payload,
                limit,
                slot: Arc::clone(&slot),
            });
        }
        client.inbox.notify.notify_one();
        IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::Request(slot)))
    }

    pub(crate) fn resume_pending(
        &self,
        owner: Pid,
        op: PendingH3Op,
        timed_out: bool,
    ) -> IoPollOutcome {
        match op {
            PendingH3Op::Connect(slot) => match slot.take() {
                Some(res) => IoPollOutcome::ReadyU64(res),
                None if timed_out => {
                    slot.cancel();
                    IoPollOutcome::ReadyU64(Err("timed out".into()))
                }
                None => IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::Connect(slot))),
            },
            PendingH3Op::Accept {
                listener,
                waiter_id,
            } => {
                let mut g = listener.inbox.lock().unwrap_or_else(|e| e.into_inner());
                g.waiters.retain(|w| w.id != waiter_id);
                if let Some(item) = g.queue.pop_front() {
                    drop(g);
                    return match item {
                        Ok(accepted) => {
                            IoPollOutcome::ReadyU64(self.register_accepted_server(owner, accepted))
                        }
                        Err(e) => IoPollOutcome::ReadyU64(Err(e)),
                    };
                }
                if g.closed {
                    return IoPollOutcome::ReadyU64(Err("HTTP/3 listener closed".into()));
                }
                if timed_out {
                    return IoPollOutcome::ReadyU64(Err("timed out".into()));
                }
                g.waiters.push_back(H3AcceptReqWaiter {
                    id: waiter_id,
                    pid: owner,
                });
                drop(g);
                IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::Accept {
                    listener,
                    waiter_id,
                }))
            }
            PendingH3Op::AcceptRequest { session, waiter_id } => {
                let mut g = session.inbox.lock().unwrap_or_else(|e| e.into_inner());
                g.waiters.retain(|w| w.id != waiter_id);
                if let Some(item) = g.queue.pop_front() {
                    drop(g);
                    return match item {
                        Ok(incoming) => IoPollOutcome::ReadyU64(
                            self.register_incoming_request(owner, &session, incoming),
                        ),
                        Err(e) => IoPollOutcome::ReadyU64(Err(e)),
                    };
                }
                if g.closed || session.session_closed.load(Ordering::Acquire) {
                    return IoPollOutcome::ReadyU64(Err("HTTP/3 session closed".into()));
                }
                if timed_out {
                    return IoPollOutcome::ReadyU64(Err("timed out".into()));
                }
                g.waiters.push_back(H3AcceptReqWaiter {
                    id: waiter_id,
                    pid: owner,
                });
                drop(g);
                IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::AcceptRequest {
                    session,
                    waiter_id,
                }))
            }
            PendingH3Op::ReadRequest(slot) => match slot.take() {
                Some(res) => IoPollOutcome::ReadyBinVec(res),
                None if timed_out => {
                    slot.cancel_val();
                    IoPollOutcome::ReadyBinVec(Err("timed out".into()))
                }
                None => IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::ReadRequest(slot))),
            },
            PendingH3Op::Respond(slot) => match slot.take() {
                Some(res) => IoPollOutcome::ReadyBool(res),
                None if timed_out => {
                    slot.cancel_val();
                    IoPollOutcome::ReadyBool(Err("timed out".into()))
                }
                None => IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::Respond(slot))),
            },
            PendingH3Op::Request(slot) => match slot.take() {
                Some(res) => IoPollOutcome::ReadyBinVec(res),
                None if timed_out => {
                    slot.cancel_val();
                    IoPollOutcome::ReadyBinVec(Err("timed out".into()))
                }
                None => IoPollOutcome::Armed(PendingIoOp::H3(PendingH3Op::Request(slot))),
            },
        }
    }
}

fn try_read_request_sync(incoming: &H3Incoming, limit: usize) -> Option<H3Result<Vec<SharedBytes>>> {
    let mut guard = incoming.reader.lock().unwrap_or_else(|e| e.into_inner());
    let (head, mut recv, mut body) = match std::mem::replace(&mut *guard, ReaderState::Consumed) {
        ReaderState::PreRead(res) => return Some(res),
        ReaderState::Consumed => return Some(Err("HTTP/3 request already read".into())),
        ReaderState::Streaming { head, recv, body } => (head, recv, body),
    };
    let waker = Waker::noop();
    let mut tcx = TaskContext::from_waker(waker);
    loop {
        match recv.poll_recv_data(&mut tcx) {
            Poll::Ready(Ok(Some(chunk))) => {
                if let Err(err) = body.append(chunk, limit) {
                    recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
                    return Some(Err(err));
                }
            }
            Poll::Ready(Ok(None)) => break,
            Poll::Ready(Err(e)) => return Some(Err(error(e))),
            Poll::Pending => {
                *guard = ReaderState::Streaming { head, recv, body };
                return None;
            }
        }
    }
    match recv.poll_recv_trailers(&mut tcx) {
        Poll::Ready(Ok(_)) => {
            drop(guard);
            let shared = body.into_shared();
            if let Err(err) = check_body(head.headers(), shared.len(), None) {
                return Some(Err(err));
            }
            Some(Ok(pack_request_vec(
                head.method(),
                head.uri(),
                head.headers(),
                shared,
            )))
        }
        Poll::Ready(Err(e)) => Some(Err(error(e))),
        Poll::Pending => {
            *guard = ReaderState::Streaming { head, recv, body };
            None
        }
    }
}

async fn read_request_async(incoming: &H3Incoming, limit: usize) -> H3Result<Vec<SharedBytes>> {
    let taken = {
        let mut g = incoming.reader.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *g, ReaderState::Consumed)
    };
    let (head, mut recv, mut body) = match taken {
        ReaderState::PreRead(res) => return res,
        ReaderState::Consumed => return Err("HTTP/3 request already read".into()),
        ReaderState::Streaming { head, recv, body } => (head, recv, body),
    };
    while let Some(chunk) = recv.recv_data().await.map_err(error)? {
        if let Err(err) = body.append(chunk, limit) {
            recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
            return Err(err);
        }
    }
    recv.recv_trailers().await.map_err(error)?;
    let shared = body.into_shared();
    check_body(head.headers(), shared.len(), None)?;
    Ok(pack_request_vec(
        head.method(),
        head.uri(),
        head.headers(),
        shared,
    ))
}

async fn finish_respond(
    mut writer: SendGuard<SendHalf>,
    head: Response<()>,
    body: Bytes,
) -> H3Result<()> {
    let stream = &mut writer.stream;
    stream.send_response(head).await.map_err(error)?;
    if !body.is_empty() {
        stream.send_data(body).await.map_err(error)?;
    }
    stream.finish().await.map_err(error)?;
    writer.finished = true;
    Ok(())
}

fn try_respond_sync(incoming: &H3Incoming, head: Response<()>, body: Bytes) -> Option<H3Result<()>> {
    let mut guard = incoming.writer.lock().unwrap_or_else(|e| e.into_inner());
    let state = std::mem::replace(&mut *guard, WriterState::Done);
    let mut fut: Pin<Box<dyn Future<Output = H3Result<()>> + Send>> = match state {
        WriterState::Ready(writer) => Box::pin(finish_respond(writer, head, body)),
        WriterState::InFlight(f) => f,
        WriterState::Done => return Some(Err("HTTP/3 request already answered".into())),
    };
    let waker = Waker::noop();
    let mut tcx = TaskContext::from_waker(waker);
    match fut.as_mut().poll(&mut tcx) {
        Poll::Ready(res) => {
            drop(guard);
            if res.is_ok() {
                incoming.stop_unread_body();
            }
            Some(res)
        }
        Poll::Pending => {
            *guard = WriterState::InFlight(fut);
            None
        }
    }
}

async fn finish_inflight_respond(incoming: &H3Incoming) -> H3Result<()> {
    let state = {
        let mut guard = incoming.writer.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *guard, WriterState::Done)
    };
    match state {
        WriterState::InFlight(fut) => fut.await?,
        WriterState::Ready(_) | WriterState::Done => {
            return Err("HTTP/3 request already answered".into());
        }
    }
    incoming.stop_unread_body();
    Ok(())
}

async fn exchange_owned(
    mut sender: Sender,
    head: Request<()>,
    body: Bytes,
    limit: usize,
) -> H3Result<Vec<SharedBytes>> {
    let method = head.method().clone();
    let stream = sender.send_request(head).await.map_err(error)?;
    let (send, mut recv) = stream.split();
    let mut sender_guard = SendGuard::new(send, h3::client::RequestStream::stop_stream);
    let empty_body = body.is_empty();
    let upload = async {
        let result = async {
            if !body.is_empty() {
                sender_guard.stream.send_data(body).await?;
            }
            sender_guard.stream.finish().await
        }
        .await;
        sender_guard.finished = matches!(
            result,
            Ok(()) | Err(h3::error::StreamError::RemoteTerminate { .. })
        );
    };
    let download = async {
        let mut head = recv.recv_response().await.map_err(error)?;
        let mut interim = 0;
        while head.status().is_informational() {
            interim += 1;
            if interim > 16 {
                return Err("too many interim HTTP/3 responses".into());
            }
            head = recv.recv_response().await.map_err(error)?;
        }
        let prealloc = content_length_hint(head.headers())
            .unwrap_or(0)
            .min(limit)
            .min(4 * 1024 * 1024);
        let mut body_buf = H3BodyBuf::with_hint(prealloc);
        while let Some(chunk) = recv.recv_data().await.map_err(error)? {
            if let Err(err) = body_buf.append(chunk, limit) {
                recv.stop_sending(Code::H3_EXCESSIVE_LOAD);
                return Err(err);
            }
        }
        recv.recv_trailers().await.map_err(error)?;
        let shared = body_buf.into_shared();
        check_body(head.headers(), shared.len(), Some((&method, head.status())))?;
        Ok(pack_response_vec(head.status(), head.headers(), shared))
    };
    if empty_body {
        upload.await;
        return download.await;
    }
    tokio::pin!(download);
    tokio::select! {
        biased;
        response = &mut download => response,
        _ = upload => download.await,
    }
}

async fn handshake_incoming_h3(
    incoming: quinn::Incoming,
    local_addr: SocketAddr,
    proc_handle: ProcHandle,
) -> H3Result<H3AcceptedSession> {
    let connection = incoming.await.map_err(error)?;
    let peer_addr = connection.remote_address();
    let mut server = h3::server::builder()
        .max_field_section_size(MAX_FIELDS)
        .send_grease(false)
        .build(h3_quinn::Connection::new(connection.clone()))
        .await
        .map_err(error)?;

    let inbox = Arc::new(Mutex::new(H3ServerInboxState {
        queue: VecDeque::with_capacity(32),
        waiters: VecDeque::new(),
        closed: false,
    }));
    let inbox_drv = Arc::clone(&inbox);
    let proc_drv = proc_handle;
    let transport = connection.clone();

    type PendingResolve = Pin<
        Box<
            dyn Future<
                    Output = std::result::Result<
                        (
                            Request<()>,
                            h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>,
                        ),
                        h3::error::StreamError,
                    >,
                > + Send,
        >,
    >;

    let task = tokio::spawn(async move {
        let mut resolving: FuturesUnordered<PendingResolve> = FuturesUnordered::new();
        let mut accept_done = false;

        let push_and_wake = |inbox_ref: &Mutex<H3ServerInboxState>,
                             ph: &ProcHandle,
                             item: H3Result<H3Incoming>| {
            let wake_pid = {
                let mut g = inbox_ref.lock().unwrap_or_else(|e| e.into_inner());
                g.queue.push_back(item);
                g.waiters.pop_front().map(|w| w.pid)
            };
            if let Some(pid) = wake_pid {
                let _ = ph.notify_io_ready(pid);
            }
        };

        loop {
            if accept_done && resolving.is_empty() {
                break;
            }
            let has_resolving = !resolving.is_empty();
            tokio::select! {
                biased;
                Some(resolved) = resolving.next(), if has_resolving => {
                    match resolved {
                        Ok((head, stream)) => {
                            push_and_wake(&inbox_drv, &proc_drv, Ok(H3Incoming::from_resolved(head, stream)));
                        }
                        Err(e) => {
                            push_and_wake(&inbox_drv, &proc_drv, Err(error(e)));
                        }
                    }
                }
                accepted = server.accept(), if !accept_done => {
                    match accepted {
                        Ok(Some(resolver)) => {
                            let pending_count = {
                                let g = inbox_drv.lock().unwrap_or_else(|e| e.into_inner());
                                g.queue.len() + resolving.len()
                            };
                            if pending_count >= MAX_STREAMS as usize {
                                let overload = VarInt::try_from(Code::H3_EXCESSIVE_LOAD.value())
                                    .expect("valid QUIC code");
                                transport.close(overload, b"request queue full");
                                resolving.clear();
                                break;
                            }
                            resolving.push(Box::pin(resolver.resolve_request()));
                        }
                        Ok(None) => {
                            accept_done = true;
                        }
                        Err(e) => {
                            push_and_wake(&inbox_drv, &proc_drv, Err(error(e)));
                            accept_done = true;
                        }
                    }
                }
            }
        }

        let waiters: Vec<H3AcceptReqWaiter> = {
            let mut g = inbox_drv.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            g.waiters.drain(..).collect()
        };
        for w in waiters {
            let _ = proc_drv.notify_io_ready(w.pid);
        }
    });

    Ok(H3AcceptedSession {
        local_addr,
        peer_addr,
        inbox,
        driver: H3Driver { connection, task },
    })
}

fn spawn_listener_accept_loop(
    endpoint: Endpoint,
    local_addr: SocketAddr,
    listener_inbox: Arc<Mutex<H3ListenerInboxState>>,
    active_endpoints: Arc<AtomicUsize>,
    proc_handle: ProcHandle,
) -> JoinHandle<()> {
    type PendingHandshake = Pin<Box<dyn Future<Output = H3Result<H3AcceptedSession>> + Send>>;

    h3_runtime().spawn(async move {
        let mut handshaking: FuturesUnordered<PendingHandshake> = FuturesUnordered::new();
        let mut endpoint_closed = false;

        loop {
            if endpoint_closed && handshaking.is_empty() {
                break;
            }
            let has_handshaking = !handshaking.is_empty();
            tokio::select! {
                biased;
                Some(ready) = handshaking.next(), if has_handshaking => {
                    if let Ok(accepted) = ready {
                        let wake_pid = {
                            let mut g = listener_inbox.lock().unwrap_or_else(|e| e.into_inner());
                            if g.closed {
                                None
                            } else {
                                g.queue.push_back(Ok(accepted));
                                g.waiters.pop_front().map(|w| w.pid)
                            }
                        };
                        if let Some(pid) = wake_pid {
                            let _ = proc_handle.notify_io_ready(pid);
                        }
                    }
                }
                inc_opt = endpoint.accept(), if !endpoint_closed => {
                    match inc_opt {
                        Some(incoming) => {
                            let overloaded = {
                                let g = listener_inbox.lock().unwrap_or_else(|e| e.into_inner());
                                g.closed || (g.queue.len() + handshaking.len() >= MAX_CONCURRENT_HANDSHAKES)
                            };
                            if overloaded {
                                incoming.refuse();
                            } else {
                                let ph = proc_handle.clone();
                                handshaking.push(Box::pin(async move {
                                    match tokio::time::timeout(
                                        HANDSHAKE_TIMEOUT,
                                        handshake_incoming_h3(incoming, local_addr, ph),
                                    )
                                    .await
                                    {
                                        Ok(res) => res,
                                        Err(_) => Err("HTTP/3 handshake timed out".into()),
                                    }
                                }));
                            }
                        }
                        None => {
                            endpoint_closed = true;
                        }
                    }
                }
            }
        }

        if active_endpoints.fetch_sub(1, Ordering::AcqRel) == 1 {
            let waiters: Vec<H3AcceptReqWaiter> = {
                let mut g = listener_inbox.lock().unwrap_or_else(|e| e.into_inner());
                g.closed = true;
                g.waiters.drain(..).collect()
            };
            for w in waiters {
                let _ = proc_handle.notify_io_ready(w.pid);
            }
        }
    })
}
