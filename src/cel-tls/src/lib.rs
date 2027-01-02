//! TLS transport for persistent sockets.
//!
//! Only a bounded, explicit subset is exposed: one certificate chain and one
//! private key on the server side, and either the compiled-in public root
//! store or one caller-supplied trust anchor on the client side. No client
//! certificates, no ALPN, no session resumption tuning, no 0-RTT.
//!
//! The caller owns the TCP socket and its readiness loop. Handshakes are lazy:
//! they are driven by the first read or write, and a handshake that cannot make
//! progress surfaces as `WouldBlock` so the ordinary poll loop keeps owning
//! fairness and deadlines.
use std::io::{self, Read, Write};
use std::sync::{Arc, OnceLock};

use rustls::crypto::ring;
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, RootCertStore, ServerConnection, StreamOwned};
pub use rustls::{ClientConfig, ServerConfig};

/// One established TLS session over an owned TCP stream.
///
/// Both directions are exposed through the plain `Read`/`Write` traits, which
/// is what lets the socket reactor treat TLS and plaintext identically.
pub struct TlsInner<C, S: Read + Write> {
    session: StreamOwned<C, S>,
    pending_rx: Option<(Vec<u8>, usize)>,
}

impl<C, S: Read + Write> std::ops::Deref for TlsInner<C, S> {
    type Target = StreamOwned<C, S>;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

impl<C, S: Read + Write> std::ops::DerefMut for TlsInner<C, S> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.session
    }
}

pub enum TlsStream<S: Read + Write> {
    Server(Box<TlsInner<ServerConnection, S>>),
    Client(Box<TlsInner<ClientConnection, S>>),
}

impl<S: Read + Write> TlsStream<S> {
    /// The underlying transport, for readiness registration and addresses.
    pub fn tcp(&mut self) -> &mut S {
        match self {
            Self::Server(session) => &mut session.sock,
            Self::Client(session) => &mut session.sock,
        }
    }

    /// The underlying transport without touching session state.
    pub fn transport(&self) -> &S {
        match self {
            Self::Server(session) => &session.sock,
            Self::Client(session) => &session.sock,
        }
    }

    /// True while the handshake still needs more bytes in either direction.
    pub fn is_handshaking(&self) -> bool {
        match self {
            Self::Server(session) => session.conn.is_handshaking(),
            Self::Client(session) => session.conn.is_handshaking(),
        }
    }

    /// True when the TLS state machine needs to read more ciphertext from the transport.
    #[inline]
    pub fn wants_read(&self) -> bool {
        match self {
            Self::Server(session) => session.conn.wants_read(),
            Self::Client(session) => session.conn.wants_read(),
        }
    }

    /// True when the TLS state machine has encrypted bytes queued to write to the transport.
    #[inline]
    pub fn wants_write(&self) -> bool {
        match self {
            Self::Server(session) => session.conn.wants_write(),
            Self::Client(session) => session.conn.wants_write(),
        }
    }

    /// Non-blocking write for reactor/direct-socket callers.
    ///
    /// Once the handshake is complete, drains any queued ciphertext before
    /// encrypting more plaintext and never invokes `read_tls` during writes.
    /// Returns `Err(WouldBlock)` instead of `Ok(0)` when the underlying socket
    /// cannot accept more ciphertext so callers can arm `EPOLLOUT` cleanly
    /// without falling back to a slower path.
    pub fn write_nonblocking(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.is_handshaking() {
            return self.write(buffer);
        }
        match self {
            Self::Server(session) => write_nonblocking_conn(&mut session.session.conn, &mut session.session.sock, buffer),
            Self::Client(session) => write_nonblocking_conn(&mut session.session.conn, &mut session.session.sock, buffer),
        }
    }

    /// Non-blocking flush of queued ciphertext without invoking `read_tls` once
    /// the handshake has completed.
    pub fn flush_nonblocking(&mut self) -> io::Result<()> {
        if self.is_handshaking() {
            return self.flush();
        }
        match self {
            Self::Server(session) => drain_tls_writes(&mut session.session.conn, &mut session.session.sock),
            Self::Client(session) => drain_tls_writes(&mut session.session.conn, &mut session.session.sock),
        }
    }

    /// Non-blocking read for reactor/direct-socket callers.
    ///
    /// Once the handshake is complete, reads up to 64 KiB of ciphertext from the
    /// underlying transport in a single `read` syscall (avoiding rustls's 4 KiB
    /// `read_tls` chunking) and decrypts directly into `buffer`.
    pub fn read_nonblocking(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.is_handshaking() {
            return self.read(buffer);
        }
        match self {
            Self::Server(inner) => read_nonblocking_conn(&mut inner.session.conn, &mut inner.session.sock, &mut inner.pending_rx, buffer),
            Self::Client(inner) => read_nonblocking_conn(&mut inner.session.conn, &mut inner.session.sock, &mut inner.pending_rx, buffer),
        }
    }

    /// The negotiated ALPN protocol identifier (e.g. `b"h2"`, `b"http/1.1"`), if any.
    #[inline]
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        match self {
            Self::Server(session) => session.conn.alpn_protocol(),
            Self::Client(session) => session.conn.alpn_protocol(),
        }
    }

    /// The negotiated protocol version once the handshake has completed.
    pub fn protocol(&self) -> Option<&'static str> {
        let version = match self {
            Self::Server(session) => session.conn.protocol_version(),
            Self::Client(session) => session.conn.protocol_version(),
        }?;
        Some(match version {
            rustls::ProtocolVersion::TLSv1_2 => "TLSv1.2",
            rustls::ProtocolVersion::TLSv1_3 => "TLSv1.3",
            _ => "unknown",
        })
    }
}

impl<S: Read + Write> Read for TlsStream<S> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        match self {
            Self::Server(inner) => {
                if let Some(n) = drain_pending_rx_conn(&mut inner.session.conn, &mut inner.pending_rx, buffer)? {
                    return Ok(n);
                }
                inner.session.read(buffer)
            }
            Self::Client(inner) => {
                if let Some(n) = drain_pending_rx_conn(&mut inner.session.conn, &mut inner.pending_rx, buffer)? {
                    return Ok(n);
                }
                inner.session.read(buffer)
            }
        }
    }
}

impl<S: Read + Write> Write for TlsStream<S> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Server(session) => session.write(buffer),
            Self::Client(session) => session.write(buffer),
        }
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        const TLS_MAX_RECORD_PLAINTEXT: usize = 16 * 1024;
        let mut iter = bufs.iter().filter(|b| !b.is_empty());
        let Some(first) = iter.next() else {
            return Ok(0);
        };
        let Some(second) = iter.next() else {
            return self.write(first);
        };
        if first.len() >= TLS_MAX_RECORD_PLAINTEXT {
            return self.write(first);
        }
        let mut coalesced = [0u8; TLS_MAX_RECORD_PLAINTEXT];
        let mut filled = 0usize;
        for slice in std::iter::once(first).chain(std::iter::once(second)).chain(iter) {
            let take = slice.len().min(TLS_MAX_RECORD_PLAINTEXT - filled);
            if take == 0 {
                break;
            }
            coalesced[filled..filled + take].copy_from_slice(&slice[..take]);
            filled += take;
            if filled == TLS_MAX_RECORD_PLAINTEXT {
                break;
            }
        }
        self.write(&coalesced[..filled])
    }

    /// `flush` is where plaintext already accepted by the session is pushed
    /// onto the wire, so a `WouldBlock` here is meaningful: the caller still
    /// owes those bytes to the peer and retries instead of dropping them.
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Server(session) => session.flush(),
            Self::Client(session) => session.flush(),
        }
    }
}

fn drain_tls_writes<D, S: Write>(
    conn: &mut rustls::ConnectionCommon<D>,
    sock: &mut S,
) -> io::Result<()> {
    while conn.wants_write() {
        let n = conn.write_tls(sock)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "TLS transport write returned 0",
            ));
        }
    }
    Ok(())
}

fn write_nonblocking_conn<D, S: Read + Write>(
    conn: &mut rustls::ConnectionCommon<D>,
    sock: &mut S,
    buffer: &[u8],
) -> io::Result<usize> {
    if conn.wants_write() {
        drain_tls_writes(conn, sock)?;
    }
    let len = conn.writer().write(buffer)?;
    if conn.wants_write() {
        match drain_tls_writes(conn, sock) {
            Ok(()) => {}
            Err(e) if len > 0 && matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
    }
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "TLS send buffer full",
        ));
    }
    Ok(len)
}

const TLS_RECORD_PLAINTEXT: usize = 16 * 1024;
const TLS_READ_SCRATCH_CAP: usize = 68 * 1024;

thread_local! {
    static TLS_READ_SCRATCH: std::cell::RefCell<Box<[u8; TLS_READ_SCRATCH_CAP]>> =
        std::cell::RefCell::new(Box::new([0u8; TLS_READ_SCRATCH_CAP]));
}

fn drain_pending_rx_conn<D>(
    conn: &mut rustls::ConnectionCommon<D>,
    pending_rx: &mut Option<(Vec<u8>, usize)>,
    buffer: &mut [u8],
) -> io::Result<Option<usize>> {
    let Some((buf, pos)) = pending_rx.as_mut() else {
        return Ok(None);
    };
    if *pos >= buf.len() {
        buf.clear();
        *pos = 0;
        return Ok(None);
    }
    match conn.reader().read(buffer) {
        Ok(n) => return Ok(Some(n)),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    let mut filled = 0usize;
    while *pos < buf.len() {
        let mut slice = &buf[*pos..];
        let consumed = conn.read_tls(&mut slice)?;
        if consumed == 0 {
            break;
        }
        *pos += consumed;
        conn.process_new_packets()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        while filled < buffer.len() {
            match conn.reader().read(&mut buffer[filled..]) {
                Ok(0) => {
                    if *pos >= buf.len() {
                        buf.clear();
                        *pos = 0;
                    }
                    return Ok(Some(filled));
                }
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    if *pos >= buf.len() {
                        buf.clear();
                        *pos = 0;
                    }
                    if filled > 0 {
                        return Ok(Some(filled));
                    }
                    return Err(e);
                }
            }
        }
    }
    let still_unread = if *pos >= buf.len() {
        buf.clear();
        *pos = 0;
        false
    } else {
        true
    };
    if filled > 0 {
        return Ok(Some(filled));
    }
    if still_unread {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    Ok(None)
}

fn read_nonblocking_conn<D, S: Read + Write>(
    conn: &mut rustls::ConnectionCommon<D>,
    sock: &mut S,
    pending_rx: &mut Option<(Vec<u8>, usize)>,
    buffer: &mut [u8],
) -> io::Result<usize> {
    match conn.reader().read(buffer) {
        Ok(n) => return Ok(n),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    if conn.wants_write() {
        let _ = drain_tls_writes(conn, sock);
    }
    if let Some(n) = drain_pending_rx_conn(conn, pending_rx, buffer)? {
        return Ok(n);
    }
    let mut filled = 0usize;
    TLS_READ_SCRATCH.with(|cell| {
        let mut raw = cell.borrow_mut();
        loop {
            let overhead = (buffer.len() / TLS_RECORD_PLAINTEXT + 1) * 64;
            let read_max = buffer.len().saturating_add(overhead).clamp(4096, raw.len());
            let raw_len = match sock.read(&mut raw[..read_max]) {
                Ok(0) => {
                    if filled > 0 {
                        return Ok(filled);
                    }
                    let mut empty: &[u8] = &[];
                    let _ = conn.read_tls(&mut empty)?;
                    conn.process_new_packets()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    return match conn.reader().read(buffer) {
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "TLS peer closed connection without close_notify",
                        )),
                        other => other,
                    };
                }
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if filled > 0 {
                        return Ok(filled);
                    }
                    return Err(e);
                }
            };
            let mut pos = 0usize;
            while pos < raw_len {
                let mut slice = &raw[pos..raw_len];
                let consumed = conn.read_tls(&mut slice)?;
                let stash_tail = |pending: &mut Option<(Vec<u8>, usize)>, tail: &[u8]| {
                    if let Some((buf, cur)) = pending.as_mut() {
                        if *cur >= buf.len() {
                            buf.clear();
                            *cur = 0;
                        } else if *cur > 0 && buf.len() - *cur + tail.len() > buf.capacity() {
                            let rem = buf.len() - *cur;
                            buf.copy_within(*cur.., 0);
                            buf.truncate(rem);
                            *cur = 0;
                        }
                        buf.extend_from_slice(tail);
                    } else {
                        let mut buf = Vec::with_capacity(tail.len().max(4096));
                        buf.extend_from_slice(tail);
                        *pending = Some((buf, 0));
                    }
                };
                if consumed == 0 {
                    stash_tail(pending_rx, &raw[pos..raw_len]);
                    break;
                }
                pos += consumed;
                conn.process_new_packets()
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                while filled < buffer.len() {
                    match conn.reader().read(&mut buffer[filled..]) {
                        Ok(0) => {
                            if pos < raw_len {
                                stash_tail(pending_rx, &raw[pos..raw_len]);
                            }
                            return Ok(filled);
                        }
                        Ok(n) => filled += n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            if pos < raw_len {
                                stash_tail(pending_rx, &raw[pos..raw_len]);
                            }
                            if filled > 0 {
                                return Ok(filled);
                            }
                            return Err(e);
                        }
                    }
                }
            }
            if filled > 0 {
                return Ok(filled);
            }
            match conn.reader().read(buffer) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
    })
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: std::sync::OnceLock<Arc<rustls::crypto::CryptoProvider>> =
        std::sync::OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(ring::default_provider())))
}

fn pem_certificates(pem: &[u8]) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>, String> {
    if pem.is_empty() {
        return Err("certificate PEM is empty".into());
    }
    let certificates = rustls_pemfile::certs(&mut &pem[..])
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("invalid certificate PEM: {error}"))?;
    if certificates.is_empty() {
        return Err("certificate PEM contains no CERTIFICATE block".into());
    }
    Ok(certificates)
}

/// Parse a comma-separated ALPN list (e.g. `"h2,http/1.1"`) into wire protocol byte vectors.
pub fn parse_alpn_csv(alpn_csv: &str) -> Vec<Vec<u8>> {
    alpn_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.as_bytes().to_vec())
        .collect()
}

/// Builds one immutable server configuration from PEM text with optional ALPN protocols.
pub fn server_config_alpn(
    certificate_pem: &[u8],
    key_pem: &[u8],
    alpn_protocols: &[Vec<u8>],
) -> Result<Arc<ServerConfig>, String> {
    if certificate_pem.is_empty() || key_pem.is_empty() {
        return Err("TLS certificate and private key are both required".into());
    }
    let certificates = pem_certificates(certificate_pem)?;
    let key = rustls_pemfile::private_key(&mut &key_pem[..])
        .map_err(|error| format!("invalid TLS private key PEM: {error}"))?
        .ok_or_else(|| "TLS key PEM contains no PRIVATE KEY block".to_owned())?;
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS protocol versions rejected: {error}"))?
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(|error| format!("TLS certificate and key do not match: {error}"))?;
    if !alpn_protocols.is_empty() {
        config.alpn_protocols = alpn_protocols.to_vec();
    }
    Ok(Arc::new(config))
}

/// Builds one immutable server configuration from PEM text.
pub fn server_config(certificate_pem: &[u8], key_pem: &[u8]) -> Result<Arc<ServerConfig>, String> {
    server_config_alpn(certificate_pem, key_pem, &[])
}

/// Builds a mutual-TLS (mTLS) server configuration requiring client certificates
/// signed by one of the CA anchors in `client_ca_pem`.
pub fn server_config_mtls(
    certificate_pem: &[u8],
    key_pem: &[u8],
    client_ca_pem: &[u8],
) -> Result<Arc<ServerConfig>, String> {
    if certificate_pem.is_empty() || key_pem.is_empty() || client_ca_pem.is_empty() {
        return Err("mTLS requires server certificate, private key, and client CA PEM".into());
    }
    let certificates = pem_certificates(certificate_pem)?;
    let key = rustls_pemfile::private_key(&mut &key_pem[..])
        .map_err(|error| format!("invalid TLS private key PEM: {error}"))?
        .ok_or_else(|| "TLS key PEM contains no PRIVATE KEY block".to_owned())?;
    let mut client_roots = RootCertStore::empty();
    for ca in pem_certificates(client_ca_pem)? {
        client_roots
            .add(ca)
            .map_err(|error| format!("unusable client CA certificate: {error}"))?;
    }
    if client_roots.is_empty() {
        return Err("mTLS client CA store is empty".into());
    }
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(client_roots),
        provider(),
    )
    .build()
    .map_err(|error| format!("mTLS client verifier build failed: {error}"))?;
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS protocol versions rejected: {error}"))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certificates, key)
        .map_err(|error| format!("TLS certificate and key do not match: {error}"))?;
    Ok(Arc::new(config))
}

/// Builds a mutual-TLS (mTLS) client configuration trusting `ca_pem` and presenting
/// `client_cert_pem` / `client_key_pem` during handshake.
pub fn client_config_mtls(
    ca_pem: &[u8],
    client_cert_pem: &[u8],
    client_key_pem: &[u8],
) -> Result<Arc<ClientConfig>, String> {
    if ca_pem.is_empty() || client_cert_pem.is_empty() || client_key_pem.is_empty() {
        return Err("mTLS client requires CA PEM, client certificate, and client private key".into());
    }
    let mut roots = RootCertStore::empty();
    for certificate in pem_certificates(ca_pem)? {
        roots
            .add(certificate)
            .map_err(|error| format!("unusable CA certificate: {error}"))?;
    }
    if roots.is_empty() {
        return Err("no trust anchors available: the TLS client cannot verify any server".into());
    }
    let client_certs = pem_certificates(client_cert_pem)?;
    let client_key = rustls_pemfile::private_key(&mut &client_key_pem[..])
        .map_err(|error| format!("invalid client private key PEM: {error}"))?
        .ok_or_else(|| "client key PEM contains no PRIVATE KEY block".to_owned())?;
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS protocol versions rejected: {error}"))?
        .with_root_certificates(roots)
        .with_client_auth_cert(client_certs, client_key)
        .map_err(|error| format!("client certificate and key do not match: {error}"))?;
    Ok(Arc::new(config))
}

/// Wraps an accepted non-blocking stream. The handshake happens lazily on the
/// first read or write, driven by the caller's ordinary readiness loop.
pub fn accept<S: Read + Write>(config: &Arc<ServerConfig>, stream: S) -> Result<TlsStream<S>, String> {
    let mut session = ServerConnection::new(Arc::clone(config)).map_err(|error| format!("TLS session setup failed: {error}"))?;
    session.set_buffer_limit(Some(256 * 1024));
    Ok(TlsStream::Server(Box::new(TlsInner { session: StreamOwned::new(session, stream), pending_rx: None })))
}

/// Client configuration trusting only the caller-supplied anchor certificates.
pub fn client_config_with_ca(ca_pem: &[u8]) -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    for certificate in pem_certificates(ca_pem)? {
        roots.add(certificate).map_err(|error| format!("unusable CA certificate: {error}"))?;
    }
    build_client_config(roots)
}

/// Client configuration trusting the compiled-in public root store.
///
/// The store is built once per process: it is immutable, and rebuilding the
/// parsed trust anchors on every connection would be pure overhead.
pub fn client_config_public() -> Result<Arc<ClientConfig>, String> {
    static CACHED: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            let mut roots = RootCertStore::empty();
            roots.roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            build_client_config(roots)
        })
        .clone()
}

#[derive(Debug)]
struct NoCertificateVerification(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn public_root_store() -> Arc<RootCertStore> {
    static ROOTS: OnceLock<Arc<RootCertStore>> = OnceLock::new();
    Arc::clone(ROOTS.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        roots.roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        Arc::new(roots)
    }))
}

fn build_client_config(roots: RootCertStore) -> Result<Arc<ClientConfig>, String> {
    if roots.is_empty() {
        return Err("no trust anchors available: the TLS client cannot verify any server".into());
    }
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("TLS protocol versions rejected: {error}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Cached client configuration supporting custom CA PEM, `verify_none` (for dev/local self-signed certs),
/// and ALPN protocol negotiation (`h2`, `http/1.1`).
pub fn client_config_opts(
    ca_pem: Option<&[u8]>,
    verify_none: bool,
    alpn_protocols: &[Vec<u8>],
) -> Result<Arc<ClientConfig>, String> {
    use std::collections::HashMap;
    use std::sync::RwLock;
    type CacheKey = (bool, Option<Vec<u8>>, Vec<Vec<u8>>);
    static OPT_CACHE: OnceLock<RwLock<HashMap<CacheKey, Arc<ClientConfig>>>> = OnceLock::new();

    if !verify_none && ca_pem.is_none() && alpn_protocols.is_empty() {
        return client_config_public();
    }
    let ca_key: Option<Vec<u8>> = if verify_none {
        None
    } else {
        ca_pem.map(<[u8]>::to_vec)
    };
    let key: CacheKey = (verify_none, ca_key, alpn_protocols.to_vec());
    let cache = OPT_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Some(hit) = cache.read().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(Arc::clone(hit));
    }
    let prov = provider();
    let mut cfg = if verify_none {
        ClientConfig::builder_with_provider(Arc::clone(&prov))
            .with_safe_default_protocol_versions()
            .map_err(|error| format!("TLS protocol versions rejected: {error}"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification(prov)))
            .with_no_client_auth()
    } else if let Some(pem) = ca_pem {
        let mut roots = RootCertStore::empty();
        for certificate in pem_certificates(pem)? {
            roots
                .add(certificate)
                .map_err(|error| format!("unusable CA certificate: {error}"))?;
        }
        if roots.is_empty() {
            return Err("no trust anchors available: the TLS client cannot verify any server".into());
        }
        ClientConfig::builder_with_provider(prov)
            .with_safe_default_protocol_versions()
            .map_err(|error| format!("TLS protocol versions rejected: {error}"))?
            .with_root_certificates(roots)
            .with_no_client_auth()
    } else {
        ClientConfig::builder_with_provider(prov)
            .with_safe_default_protocol_versions()
            .map_err(|error| format!("TLS protocol versions rejected: {error}"))?
            .with_root_certificates(public_root_store())
            .with_no_client_auth()
    };
    if !alpn_protocols.is_empty() {
        cfg.alpn_protocols = alpn_protocols.to_vec();
    }
    let arc = Arc::new(cfg);
    let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 256 {
        guard.clear();
    }
    guard.insert(key, Arc::clone(&arc));
    Ok(arc)
}

/// Validates the name used for both certificate checking and SNI.
///
/// This has to be the name the peer's certificate is issued for, not simply the
/// address the socket dialled.
pub fn server_name(name: &str) -> Result<ServerName<'static>, String> {
    ServerName::try_from(name.trim().to_owned()).map_err(|_| format!("invalid TLS server name '{name}': expected a DNS name or IP literal"))
}

/// Wraps a connected non-blocking stream for the client side.
pub fn connect<S: Read + Write>(config: &Arc<ClientConfig>, name: &str, stream: S) -> Result<TlsStream<S>, String> {
    let name = server_name(name)?;
    let mut session = ClientConnection::new(Arc::clone(config), name).map_err(|error| format!("TLS client session setup failed: {error}"))?;
    session.set_buffer_limit(Some(256 * 1024));
    Ok(TlsStream::Client(Box::new(TlsInner { session: StreamOwned::new(session, stream), pending_rx: None })))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERT: &[u8] = include_bytes!("../../../examples/http-service/tls/cert.pem");
    const KEY: &[u8] = include_bytes!("../../../examples/http-service/tls/key.pem");

    #[test]
    fn server_configuration_requires_both_halves() {
        assert!(server_config(b"", KEY).is_err());
        assert!(server_config(CERT, b"").is_err());
        assert!(server_config(b"not a certificate", KEY).is_err());
        assert!(server_config(CERT, CERT).unwrap_err().contains("PRIVATE KEY"));
        assert!(server_config(CERT, KEY).is_ok());
    }

    #[test]
    fn client_configuration_refuses_an_empty_or_unusable_trust_store() {
        assert!(client_config_with_ca(b"").is_err());
        assert!(client_config_with_ca(b"garbage").is_err());
        assert!(client_config_with_ca(CERT).is_ok());
        // The public store is compiled in and must never be empty.
        assert!(client_config_public().is_ok());
        assert!(Arc::ptr_eq(&client_config_public().unwrap(), &client_config_public().unwrap()), "the public root store must be built once");
    }

    #[test]
    fn server_names_accept_dns_and_ip_literals_only() {
        assert!(server_name("localhost").is_ok());
        assert!(server_name("127.0.0.1").is_ok());
        assert!(server_name(" example.test ").is_ok());
        assert!(server_name("").is_err());
        assert!(server_name("bad name.test").is_err());
        assert!(server_name("https://example.test").is_err());
    }

    #[test]
    fn nonblocking_read_and_write_roundtrip_large_payload() {
        let ca = include_bytes!("../../../examples/http-service/tls/ca.pem");
        let srv_cfg = server_config(CERT, KEY).unwrap();
        let cli_cfg = client_config_with_ca(ca).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let cli_tcp = std::net::TcpStream::connect(addr).unwrap();
        let (srv_tcp, _) = listener.accept().unwrap();
        cli_tcp.set_nodelay(true).unwrap();
        srv_tcp.set_nodelay(true).unwrap();
        cli_tcp.set_nonblocking(true).unwrap();
        srv_tcp.set_nonblocking(true).unwrap();

        let mut cli = connect(&cli_cfg, "localhost", cli_tcp).unwrap();
        let mut srv = accept(&srv_cfg, srv_tcp).unwrap();

        let payload: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();
        let srv_thr = std::thread::spawn(move || {
            let mut got = Vec::with_capacity(expected.len());
            let mut buf = vec![0u8; 32768];
            while got.len() < expected.len() {
                match srv.read_nonblocking(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => got.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                    Err(e) => panic!("server read_nonblocking failed: {e}"),
                }
            }
            assert_eq!(got, expected);
            let mut ack_off = 0;
            let ack = b"OK";
            while ack_off < ack.len() {
                match srv.write_nonblocking(&ack[ack_off..]) {
                    Ok(n) => ack_off += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                    Err(e) => panic!("server write_nonblocking failed: {e}"),
                }
            }
            loop {
                match srv.flush_nonblocking() {
                    Ok(()) => break,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                    Err(e) => panic!("server flush_nonblocking failed: {e}"),
                }
            }
        });

        let mut off = 0;
        while off < payload.len() {
            match cli.write_nonblocking(&payload[off..]) {
                Ok(n) => off += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(e) => panic!("client write_nonblocking failed: {e}"),
            }
        }
        loop {
            match cli.flush_nonblocking() {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(e) => panic!("client flush_nonblocking failed: {e}"),
            }
        }
        let mut ack = [0u8; 2];
        let mut ack_got = 0;
        while ack_got < 2 {
            match cli.read_nonblocking(&mut ack[ack_got..]) {
                Ok(n) => ack_got += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(e) => panic!("client read_nonblocking failed: {e}"),
            }
        }
        assert_eq!(&ack, b"OK");
        srv_thr.join().unwrap();
    }

}

#[cfg(test)]
mod mtls_validation_tests {
    use super::*;

    #[test]
    fn mtls_builders_reject_empty_inputs() {
        assert!(server_config_mtls(b"", b"k", b"ca").is_err());
        assert!(server_config_mtls(b"c", b"", b"ca").is_err());
        assert!(server_config_mtls(b"c", b"k", b"").is_err());
        assert!(client_config_mtls(b"", b"c", b"k").is_err());
        assert!(client_config_mtls(b"ca", b"", b"k").is_err());
        assert!(client_config_mtls(b"ca", b"c", b"").is_err());
    }

    #[test]
    fn client_config_opts_does_not_alias_empty_ca_pem_with_none() {
        let alpn = [b"h2".to_vec()];
        let pub_cfg = client_config_opts(None, false, &alpn);
        assert!(pub_cfg.is_ok(), "None ca_pem should use public roots: {pub_cfg:?}");
        let empty_ca = client_config_opts(Some(b""), false, &alpn);
        assert!(
            empty_ca.is_err(),
            "Some(b\"\") ca_pem must not hit None cache entry and must fail with no trust anchors"
        );
    }

    #[test]
    fn mixed_read_nonblocking_and_std_read_preserves_pending_rx() {
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};

        let cert_pem = include_bytes!("../../../examples/http-service/tls/cert.pem");
        let key_pem = include_bytes!("../../../examples/http-service/tls/key.pem");
        let ca_pem = include_bytes!("../../../examples/http-service/tls/ca.pem");
        let srv_cfg = server_config(cert_pem, key_pem).unwrap();
        let cli_cfg = client_config_opts(Some(ca_pem), false, &[]).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let c_tcp = TcpStream::connect(addr).unwrap();
        let (s_tcp, _) = listener.accept().unwrap();
        c_tcp.set_nodelay(true).unwrap();
        s_tcp.set_nodelay(true).unwrap();
        c_tcp.set_nonblocking(true).unwrap();
        s_tcp.set_nonblocking(true).unwrap();

        let mut srv = accept(&srv_cfg, s_tcp).unwrap();
        let mut cli = connect(&cli_cfg, "localhost", c_tcp).unwrap();

        // Send >32 KiB (multiple TLS records) so read_nonblocking with a small buffer stashes
        // trailing ciphertext in pending_rx, then switch to std::io::Read::read.
        let payload: Vec<u8> = (0..40_000usize).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        let send_payload = payload.clone();
        let writer = std::thread::spawn(move || {
            let mut off = 0;
            while off < send_payload.len() {
                match cli.write_nonblocking(&send_payload[off..]) {
                    Ok(n) => off += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                    Err(e) => panic!("client write failed: {e}"),
                }
            }
            loop {
                match cli.flush_nonblocking() {
                    Ok(()) => break,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                    Err(e) => panic!("client flush failed: {e}"),
                }
            }
            cli
        });

        let mut got = Vec::with_capacity(payload.len());
        let mut small = [0u8; 1024];
        // First read via read_nonblocking with small buffer to populate pending_rx.
        loop {
            match srv.read_nonblocking(&mut small) {
                Ok(n) if n > 0 => {
                    got.extend_from_slice(&small[..n]);
                    break;
                }
                Ok(_) => panic!("unexpected EOF"),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(e) => panic!("read_nonblocking failed: {e}"),
            }
        }
        // Now read the remainder via Read::read; if pending_rx were skipped, TLS framing would fail.
        let mut rest_buf = [0u8; 4096];
        while got.len() < payload.len() {
            match srv.read(&mut rest_buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&rest_buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(e) => panic!("Read::read failed after read_nonblocking: {e}"),
            }
        }
        let _cli = writer.join().unwrap();
        assert_eq!(got, payload);
    }
}
