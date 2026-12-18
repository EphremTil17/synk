use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ServerConfig};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

use crate::crypto::sha256;
use crate::error::{SynkError, SynkResult};
use crate::protocol::control::{
    decode_payload, encode_chunk_into, encode_into, is_known_kind, kind_allowed_before_auth,
    parse_header, version_answer, HEADER_LEN,
};
use crate::protocol::ControlFrame;

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
/// How long a refused connection is kept open for the client to read the TLS alert.
const LINGER_AFTER_REFUSAL: Duration = Duration::from_secs(2);
/// Maximum concurrent linger tasks spawned on `PeerMismatch`; excess sockets drop immediately.
const MAX_LINGER: usize = 8;
/// Maximum unread client bytes drained during a linger before closing the socket.
const MAX_LINGER_BYTES: usize = 4 * 1024;

static LINGER_SLOTS: Semaphore = Semaphore::const_new(MAX_LINGER);

/// Unsent bytes the kernel may hold per connection on Linux and Android: one chunk. Anything more
/// would sit ahead of a keystroke that the writer picks next.
#[cfg(any(target_os = "android", target_os = "linux"))]
const NOTSENT_LOWAT_BYTES: u32 = 16 * 1024;

/// Spare capacity kept ready for the next socket read, and the buffer size worth keeping once a
/// large frame has been consumed.
const READ_CHUNK: usize = 16 * 1024;
const KEEP_BUFFER_BYTES: usize = 64 * 1024;

type TlsTcp = TlsStream<TcpStream>;

/// Authenticated mutual-TLS 1.3 control stream used for the handshake, before it is split into a
/// reader and a writer for the session.
pub struct MtlsPeerStream {
    stream: TlsTcp,
    rbuf: ReadBuffer,
    wbuf: Vec<u8>,
    peer_fingerprint: [u8; 32],
}

impl MtlsPeerStream {
    pub const fn peer_fingerprint(&self) -> [u8; 32] {
        self.peer_fingerprint
    }

    /// 32 bytes of TLS exporter keying material for `label` (RFC 5705/8446, no context). Both ends
    /// of one TLS session derive the same bytes; any other session derives different ones.
    pub fn export_key(&self, label: &[u8]) -> SynkResult<[u8; 32]> {
        let out = [0u8; 32];
        match &self.stream {
            TlsStream::Client(s) => s.get_ref().1.export_keying_material(out, label, None),
            TlsStream::Server(s) => s.get_ref().1.export_keying_material(out, label, None),
        }
        .map_err(|err| SynkError::Crypto(format!("TLS key export failed: {err}")))
    }

    pub async fn send(&mut self, frame: &ControlFrame) -> SynkResult<()> {
        encode_into(&mut self.wbuf, frame)?;
        write_encoded(&mut self.stream, &mut self.wbuf).await
    }

    /// Next frame. Cancel-safe: bytes already read stay buffered if the future is dropped.
    pub async fn recv(&mut self) -> SynkResult<ControlFrame> {
        recv_frame(&mut self.rbuf, &mut self.stream).await
    }

    /// Send TLS `close_notify` so the peer sees a clean close instead of an abrupt drop.
    pub async fn shutdown(&mut self) -> SynkResult<()> {
        self.stream.shutdown().await.map_err(classify_io)
    }

    /// Tell a peer whose first frame had another protocol version which version this side speaks
    /// (a bare `Hello` header), so its decoder reports the mismatch.
    pub async fn send_version_answer(&mut self) -> SynkResult<()> {
        self.wbuf.clear();
        self.wbuf.extend_from_slice(&version_answer());
        write_encoded(&mut self.stream, &mut self.wbuf).await
    }

    /// Write `bytes` as they are, bypassing the encoder (tests play older peers with it).
    #[cfg(test)]
    pub(crate) async fn send_raw(&mut self, bytes: &[u8]) -> SynkResult<()> {
        self.wbuf.clear();
        self.wbuf.extend_from_slice(bytes);
        write_encoded(&mut self.stream, &mut self.wbuf).await
    }

    /// Read exactly `len` bytes, bypassing the decoder (tests play older peers with it).
    #[cfg(test)]
    pub(crate) async fn recv_raw(&mut self, len: usize) -> SynkResult<Vec<u8>> {
        let mut out = vec![0; len];
        self.stream
            .read_exact(&mut out)
            .await
            .map_err(classify_io)?;
        Ok(out)
    }

    /// Split into independent reader and writer halves; buffered unread bytes move to the reader,
    /// which accepts every frame kind from then on.
    pub fn into_split(self) -> (FrameReader, FrameWriter) {
        let (read, write) = split(self.stream);
        let mut buf = self.rbuf;
        buf.pre_auth = false;
        (
            FrameReader { inner: read, buf },
            FrameWriter {
                inner: write,
                buf: self.wbuf,
            },
        )
    }
}

/// Receiving half of a control stream.
pub struct FrameReader<R = ReadHalf<TlsTcp>> {
    inner: R,
    buf: ReadBuffer,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: ReadBuffer::new(false),
        }
    }

    /// Next frame. Cancel-safe: bytes already read stay buffered if the future is dropped.
    pub async fn recv(&mut self) -> SynkResult<ControlFrame> {
        recv_frame(&mut self.buf, &mut self.inner).await
    }

    /// Total bytes read from the peer so far, complete frames or not. Lets a liveness check see a
    /// large frame still arriving.
    pub const fn bytes_received(&self) -> u64 {
        self.buf.received
    }

    /// After `recv` failed with `PeerClosed`: true when the stream ended cleanly between two frames
    /// (on TLS that means the peer sent `close_notify` first), false for an end inside a frame.
    /// An abrupt TLS end or a reset surfaces as an I/O error, never as a clean end.
    pub const fn ended_cleanly(&self) -> bool {
        self.buf.clean_eof
    }
}

/// Sending half of a control stream.
///
/// Every frame is encoded once into a reused buffer, written and flushed. Encoding fails with
/// `SynkError::Protocol` before anything is written, so such an error leaves the stream intact.
pub struct FrameWriter<W = WriteHalf<TlsTcp>> {
    inner: W,
    buf: Vec<u8>,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub const fn new(inner: W) -> Self {
        Self {
            inner,
            buf: Vec::new(),
        }
    }

    pub async fn send(&mut self, frame: &ControlFrame) -> SynkResult<()> {
        encode_into(&mut self.buf, frame)?;
        write_encoded(&mut self.inner, &mut self.buf).await
    }

    /// Send a `TransferChunk` encoded straight from `data`.
    pub async fn send_chunk(
        &mut self,
        transfer_id: u64,
        offset: u64,
        data: &[u8],
    ) -> SynkResult<()> {
        encode_chunk_into(&mut self.buf, transfer_id, offset, data)?;
        write_encoded(&mut self.inner, &mut self.buf).await
    }

    /// Finish the stream in an orderly way: on TLS this sends `close_notify` and then closes the
    /// write half, so the peer sees a clean end.
    pub async fn shutdown(&mut self) -> SynkResult<()> {
        self.inner.shutdown().await.map_err(classify_io)
    }
}

/// Bytes received but not yet decoded. Lives outside the `recv` future so a cancelled `recv`
/// loses nothing.
struct ReadBuffer {
    buf: Vec<u8>,
    pos: usize,
    /// Before the handshake completes only handshake kinds are legal; checked from the header so a
    /// peer that is not yet authenticated cannot make us buffer a large payload.
    pre_auth: bool,
    received: u64,
    /// The stream hit EOF with no partial frame buffered.
    clean_eof: bool,
}

impl ReadBuffer {
    fn new(pre_auth: bool) -> Self {
        Self {
            buf: Vec::with_capacity(READ_CHUNK),
            pos: 0,
            pre_auth,
            received: 0,
            clean_eof: false,
        }
    }

    /// Decode the next frame if it is fully buffered, dropping whole frames of kinds this build does
    /// not know (legal only after the handshake). Otherwise make room for the missing bytes (at most
    /// the kind's limit, known from the header) and return `None`.
    fn try_parse(&mut self) -> SynkResult<Option<ControlFrame>> {
        let missing = loop {
            let avail = &self.buf[self.pos..];
            if avail.len() < HEADER_LEN {
                break HEADER_LEN - avail.len();
            }
            let (kind, len) = parse_header(avail)?;
            if self.pre_auth && !kind_allowed_before_auth(kind) {
                return Err(SynkError::Protocol(format!(
                    "frame kind {kind} is not allowed before the handshake completes"
                )));
            }
            let need = HEADER_LEN + len;
            if avail.len() < need {
                break need - avail.len();
            }
            let frame = is_known_kind(kind).then(|| decode_payload(kind, &avail[HEADER_LEN..need]));
            self.pos += need;
            if self.pos == self.buf.len() {
                self.buf.clear();
                self.pos = 0;
                self.buf.shrink_to(KEEP_BUFFER_BYTES);
            }
            if let Some(frame) = frame {
                return frame.map(Some);
            }
        };
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.reserve(missing.max(READ_CHUNK));
        Ok(None)
    }
}

async fn recv_frame<R: AsyncRead + Unpin>(
    rbuf: &mut ReadBuffer,
    reader: &mut R,
) -> SynkResult<ControlFrame> {
    loop {
        if let Some(frame) = rbuf.try_parse()? {
            return Ok(frame);
        }
        // `read_buf` is cancel-safe: it appends to `rbuf.buf` in the same poll that reads.
        let read = reader.read_buf(&mut rbuf.buf).await.map_err(classify_io)?;
        if read == 0 {
            rbuf.clean_eof = rbuf.pos == rbuf.buf.len();
            return Err(SynkError::PeerClosed);
        }
        rbuf.received += read as u64;
    }
}

async fn write_encoded<W: AsyncWrite + Unpin>(writer: &mut W, buf: &mut Vec<u8>) -> SynkResult<()> {
    writer.write_all(buf).await.map_err(classify_io)?;
    writer.flush().await.map_err(classify_io)?;
    if buf.capacity() > KEEP_BUFFER_BYTES {
        *buf = Vec::new();
    }
    Ok(())
}

/// Map an I/O failure on an established stream to the error callers branch on.
fn classify_io(err: io::Error) -> SynkError {
    if let Some(rejection) = tls_rejection(&err) {
        return rejection;
    }
    match err.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe => SynkError::PeerClosed,
        _ => SynkError::Io(err),
    }
}

/// Who rejected whom. A TLS alert came from the peer, which rejected us (`HandshakeRejected`).
/// `InvalidCertificate` is raised by our own verifier (see `crypto::tls`) for a certificate that is
/// not the trusted one (`PeerMismatch`). TLS 1.3 lets a client finish its handshake before the
/// server has verified the client certificate, so a rejected client sees the server's alert on its
/// first read.
fn tls_rejection(err: &io::Error) -> Option<SynkError> {
    match tls_error(err)? {
        rustls::Error::AlertReceived(_) => Some(SynkError::HandshakeRejected),
        rustls::Error::InvalidCertificate(_) => Some(SynkError::PeerMismatch),
        _ => None,
    }
}

fn tls_error(err: &io::Error) -> Option<&rustls::Error> {
    err.get_ref()?.downcast_ref::<rustls::Error>()
}

fn classify_handshake(err: &io::Error) -> SynkError {
    tls_rejection(err)
        .unwrap_or_else(|| SynkError::Transport(format!("mTLS handshake failed: {err}")))
}

fn tune_socket(tcp: &TcpStream) -> SynkResult<()> {
    tcp.set_nodelay(true)?;
    let sock = SockRef::from(tcp);
    sock.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(KEEPALIVE_IDLE)
            .with_interval(KEEPALIVE_INTERVAL),
    )?;
    // Best effort. Windows has no equivalent.
    #[cfg(any(target_os = "android", target_os = "linux"))]
    let _ = sock.set_tcp_notsent_lowat(NOTSENT_LOWAT_BYTES);
    Ok(())
}

fn finish(stream: TlsTcp) -> SynkResult<MtlsPeerStream> {
    let peer_fingerprint = extract_peer_fingerprint(stream.get_ref().1)?;
    Ok(MtlsPeerStream {
        stream,
        rbuf: ReadBuffer::new(true),
        wbuf: Vec::new(),
        peer_fingerprint,
    })
}

/// Accept an incoming TCP connection and complete the mutual TLS 1.3 handshake (10 s limit).
pub async fn accept_mtls(
    tcp: TcpStream,
    server_config: Arc<ServerConfig>,
) -> SynkResult<MtlsPeerStream> {
    tune_socket(&tcp)?;
    let accepted = timeout(
        TLS_HANDSHAKE_TIMEOUT,
        TlsAcceptor::from(server_config).accept(tcp).into_fallible(),
    )
    .await
    .map_err(|_| SynkError::Timeout("TLS handshake"))?;
    match accepted {
        Ok(tls) => finish(TlsStream::Server(tls)),
        Err((err, tcp)) => {
            let rejection = classify_handshake(&err);
            if matches!(rejection, SynkError::PeerMismatch) {
                spawn_linger(tcp, &LINGER_SLOTS, MAX_LINGER_BYTES);
            }
            Err(rejection)
        }
    }
}

fn spawn_linger(tcp: TcpStream, slots: &'static Semaphore, max_bytes: usize) -> bool {
    let Ok(permit) = slots.try_acquire() else {
        return false;
    };
    tokio::spawn(async move {
        let _permit = permit;
        linger(tcp, max_bytes).await;
    });
    true
}

/// Close a connection whose client certificate was refused without resetting it. A TLS 1.3 client
/// has finished its handshake and sent its first frame by the time our alert reaches it; dropping
/// the socket with that frame unread makes the OS send a reset, which can arrive first and discard
/// the alert, so the phone would see a dropped connection instead of a refusal. So: end our side,
/// then read whatever comes until the peer closes (bounded in time and bytes), and only then let go.
async fn linger(mut tcp: TcpStream, max_bytes: usize) {
    let _ = timeout(LINGER_AFTER_REFUSAL, async {
        let _ = tcp.shutdown().await;
        let mut sink = [0u8; 1024];
        let mut drained = 0usize;
        while drained < max_bytes {
            let cap = sink.len().min(max_bytes - drained);
            match tcp.read(&mut sink[..cap]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => drained += n,
            }
        }
    })
    .await;
}

/// Dial a remote Synk host (5 s to connect) and complete the mutual TLS 1.3 handshake (10 s limit).
pub async fn connect_mtls(
    addr: SocketAddr,
    client_config: Arc<ClientConfig>,
) -> SynkResult<MtlsPeerStream> {
    let tcp = timeout(TCP_CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| SynkError::Timeout("TCP connect"))??;
    tune_socket(&tcp)?;

    let server_name = ServerName::try_from("synk.local")
        .map_err(|err| SynkError::Transport(format!("invalid SNI: {err}")))?;
    let tls = timeout(
        TLS_HANDSHAKE_TIMEOUT,
        TlsConnector::from(client_config).connect(server_name, tcp),
    )
    .await
    .map_err(|_| SynkError::Timeout("TLS handshake"))?
    .map_err(|err| classify_handshake(&err))?;
    finish(TlsStream::Client(tls))
}

fn extract_peer_fingerprint(conn: &rustls::CommonState) -> SynkResult<[u8; 32]> {
    let certs = conn
        .peer_certificates()
        .ok_or_else(|| SynkError::UntrustedPeer("peer presented no TLS certificate".to_string()))?;
    let leaf = certs
        .first()
        .ok_or_else(|| SynkError::UntrustedPeer("peer certificate chain is empty".to_string()))?;
    Ok(sha256(leaf.as_ref()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use tokio::io::duplex;
    use tokio::net::TcpListener;

    use crate::crypto::{build_client_config, build_server_config, DeviceIdentity, PeerTrustMode};
    use crate::protocol::control::encode_frame;
    use crate::protocol::{ClipboardTextFrame, PROTOCOL_MAGIC, PROTOCOL_VERSION};

    use super::*;

    fn pinned(fp: [u8; 32]) -> PeerTrustMode {
        PeerTrustMode::Pinned(HashSet::from([fp]))
    }

    /// Not run on Windows: the option only exists on Linux and Android.
    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[tokio::test]
    async fn the_kernel_holds_at_most_one_chunk_of_unsent_data() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        tune_socket(&tcp).unwrap();
        assert_eq!(
            SockRef::from(&tcp).tcp_notsent_lowat().unwrap(),
            NOTSENT_LOWAT_BYTES
        );
    }

    #[tokio::test]
    async fn pinned_handshake_exchanges_frames_and_agrees_on_exporter_keys() {
        let host_id = DeviceIdentity::generate("win-host").unwrap();
        let phone_id = DeviceIdentity::generate("pixel-10").unwrap();
        let server_cfg =
            build_server_config(&host_id, pinned(phone_id.fingerprint_sha256)).unwrap();
        let phone_cfg = build_client_config(&phone_id, pinned(host_id.fingerprint_sha256)).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut peer = accept_mtls(tcp, server_cfg).await.unwrap();
            let msg = peer.recv().await.unwrap();
            peer.send(&msg).await.unwrap();
            (
                peer.peer_fingerprint(),
                peer.export_key(b"label-a").unwrap(),
                peer,
            )
        });

        let mut client = connect_mtls(addr, phone_cfg).await.unwrap();
        // Before the split only handshake frames are legal.
        let nonce = ControlFrame::PairNonce { nonce: [7; 32] };
        client.send(&nonce).await.unwrap();
        assert_eq!(client.recv().await.unwrap(), nonce);
        assert_eq!(client.peer_fingerprint(), host_id.fingerprint_sha256);

        let (seen_fp, server_key, _peer) = server_task.await.unwrap();
        assert_eq!(seen_fp, phone_id.fingerprint_sha256);
        assert_eq!(client.export_key(b"label-a").unwrap(), server_key);
        assert_ne!(client.export_key(b"label-b").unwrap(), server_key);
    }

    /// Exporter keys and the SAS bind to one full handshake, so neither side may resume a session.
    #[tokio::test]
    async fn reconnecting_with_the_same_configs_runs_a_full_handshake() {
        let host_id = DeviceIdentity::generate("win-host").unwrap();
        let phone_id = DeviceIdentity::generate("pixel-10").unwrap();
        let server_cfg =
            build_server_config(&host_id, pinned(phone_id.fingerprint_sha256)).unwrap();
        let phone_cfg = build_client_config(&phone_id, pinned(host_id.fingerprint_sha256)).unwrap();
        let kind = |s: &MtlsPeerStream| match &s.stream {
            TlsStream::Client(c) => c.get_ref().1.handshake_kind(),
            TlsStream::Server(c) => c.get_ref().1.handshake_kind(),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        for _ in 0..2 {
            let server_cfg = Arc::clone(&server_cfg);
            let accept = async {
                let (tcp, _) = listener.accept().await.unwrap();
                accept_mtls(tcp, server_cfg).await.unwrap()
            };
            let (mut server, client) =
                tokio::join!(accept, connect_mtls(addr, Arc::clone(&phone_cfg)));
            let mut client = client.unwrap();
            // A TLS 1.3 client stores a session ticket only while reading after the handshake.
            let frame = ControlFrame::PairConfirm { accepted: true };
            server.send(&frame).await.unwrap();
            assert_eq!(client.recv().await.unwrap(), frame);
            assert_eq!(kind(&client), Some(rustls::HandshakeKind::Full));
            assert_eq!(kind(&server), Some(rustls::HandshakeKind::Full));
        }
    }

    /// The host's own verifier rejects an untrusted phone (`PeerMismatch`); the phone only sees the
    /// host's alert (`HandshakeRejected`), on its first read.
    #[tokio::test]
    async fn rogue_client_is_rejected_by_the_server_verifier() {
        let host_id = DeviceIdentity::generate("win-host").unwrap();
        let phone_id = DeviceIdentity::generate("pixel-10").unwrap();
        let rogue_id = DeviceIdentity::generate("rogue-phone").unwrap();
        let server_cfg =
            build_server_config(&host_id, pinned(phone_id.fingerprint_sha256)).unwrap();
        let rogue_cfg = build_client_config(&rogue_id, pinned(host_id.fingerprint_sha256)).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            accept_mtls(tcp, server_cfg).await.map(|_| ())
        });

        // The rogue client trusts the real host, so its own handshake completes under TLS 1.3.
        let mut rogue = connect_mtls(addr, rogue_cfg).await.unwrap();
        let server_res = server_task.await.unwrap();
        assert!(
            matches!(server_res, Err(SynkError::PeerMismatch)),
            "server must reject the unpinned client certificate, got {server_res:?}"
        );
        let client_res = rogue.recv().await;
        assert!(
            matches!(client_res, Err(SynkError::HandshakeRejected)),
            "the rejected client sees the server's alert, got {client_res:?}"
        );
    }

    #[tokio::test]
    async fn client_rejects_an_impostor_server() {
        let real_host = DeviceIdentity::generate("win-host").unwrap();
        let impostor = DeviceIdentity::generate("impostor").unwrap();
        let phone_id = DeviceIdentity::generate("pixel-10").unwrap();
        let impostor_cfg =
            build_server_config(&impostor, pinned(phone_id.fingerprint_sha256)).unwrap();
        let phone_cfg =
            build_client_config(&phone_id, pinned(real_host.fingerprint_sha256)).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let impostor_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            accept_mtls(tcp, impostor_cfg).await.map(|_| ())
        });

        let client_res = connect_mtls(addr, phone_cfg).await;
        assert!(
            matches!(client_res, Err(SynkError::PeerMismatch)),
            "client must reject a server that is not the pinned host, got {:?}",
            client_res.map(|_| ())
        );
        let impostor_res = impostor_task.await.unwrap();
        assert!(
            matches!(impostor_res, Err(SynkError::HandshakeRejected)),
            "the rejected server sees the phone's alert, got {impostor_res:?}"
        );
    }

    fn slow_pieces(bytes: &[u8]) -> [&[u8]; 3] {
        let (a, rest) = bytes.split_at(3); // splits the header
        let (b, c) = rest.split_at(rest.len() / 2); // splits the payload
        [a, b, c]
    }

    #[tokio::test]
    async fn recv_is_cancel_safe_across_many_cancellations() {
        let frame = ControlFrame::ClipboardText(ClipboardTextFrame {
            text: "x".repeat(100 * 1024),
            sensitive: false,
        });
        let bytes = encode_frame(&frame).unwrap();
        let (client, server) = duplex(1024);
        let mut reader = FrameReader::new(server);

        let writer = tokio::spawn(async move {
            let (mut _r, mut w) = split(client);
            for _ in 0..3 {
                for piece in slow_pieces(&bytes) {
                    for slice in piece.chunks(1024) {
                        w.write_all(slice).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }
            }
        });

        let mut cancelled = 0;
        for _ in 0..3 {
            let got = loop {
                tokio::select! {
                    r = reader.recv() => break r.unwrap(),
                    () = tokio::time::sleep(Duration::from_millis(1)) => cancelled += 1,
                }
            };
            assert_eq!(got, frame);
        }
        writer.await.unwrap();
        assert!(cancelled > 50, "recv was only cancelled {cancelled} times");
    }

    #[tokio::test]
    async fn pipelined_frames_decode_in_order_and_eof_is_peer_closed() {
        let (client, server) = duplex(64 * 1024);
        let mut reader = FrameReader::new(server);
        let mut writer = FrameWriter::new(client);
        for i in 0..50u64 {
            writer
                .send(&ControlFrame::Ping { timestamp_us: i })
                .await
                .unwrap();
        }
        drop(writer);
        for i in 0..50u64 {
            assert_eq!(
                reader.recv().await.unwrap(),
                ControlFrame::Ping { timestamp_us: i }
            );
        }
        assert!(matches!(reader.recv().await, Err(SynkError::PeerClosed)));
        assert!(reader.ended_cleanly(), "EOF between two frames is clean");
    }

    #[tokio::test]
    async fn eof_inside_a_frame_is_not_a_clean_end() {
        let bytes = encode_frame(&ControlFrame::Ping { timestamp_us: 7 }).unwrap();
        for cut in [3, HEADER_LEN, bytes.len() - 1] {
            let (mut client, server) = duplex(1024);
            let mut reader = FrameReader::new(server);
            client.write_all(&bytes[..cut]).await.unwrap();
            drop(client);
            assert!(matches!(reader.recv().await, Err(SynkError::PeerClosed)));
            assert!(!reader.ended_cleanly(), "cut at {cut}");
        }
    }

    fn raw_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![PROTOCOL_MAGIC[0], PROTOCOL_MAGIC[1], PROTOCOL_VERSION, kind];
        bytes.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    #[tokio::test]
    async fn after_the_handshake_unknown_kinds_are_skipped_and_known_frames_may_grow() {
        let (mut client, server) = duplex(256 * 1024);
        let mut reader = FrameReader::new(server);
        let ping = ControlFrame::Ping { timestamp_us: 9 };
        let mut longer_ping = encode_frame(&ping).unwrap();
        longer_ping.extend_from_slice(&[1, 2, 3]);
        longer_ping[7] += 3;
        let mut stream = raw_frame(20, &vec![0xAB; 64 * 1024]);
        stream.extend(raw_frame(255, &[]));
        stream.extend(longer_ping);
        stream.extend(raw_frame(0, &[7; 10]));
        stream.extend(encode_frame(&ControlFrame::Pong { timestamp_us: 1 }).unwrap());
        client.write_all(&stream).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(5), reader.recv())
                .await
                .unwrap()
                .unwrap(),
            ping
        );
        assert_eq!(
            timeout(Duration::from_secs(5), reader.recv())
                .await
                .unwrap()
                .unwrap(),
            ControlFrame::Pong { timestamp_us: 1 }
        );

        // Larger than 64 KiB: still the end of the session.
        let (mut client, server) = duplex(1024);
        let mut reader = FrameReader::new(server);
        client
            .write_all(&raw_frame(20, &vec![0; 64 * 1024 + 1])[..HEADER_LEN])
            .await
            .unwrap();
        assert!(matches!(
            timeout(Duration::from_secs(5), reader.recv())
                .await
                .unwrap(),
            Err(SynkError::Protocol(_))
        ));
        assert!(reader.buf.buf.capacity() < 64 * 1024);
    }

    #[tokio::test]
    async fn before_the_handshake_an_unknown_kind_is_still_an_error() {
        let (mut client, server) = duplex(1024);
        let mut reader = FrameReader::new(server);
        reader.buf.pre_auth = true;
        client.write_all(&raw_frame(19, &[1])).await.unwrap();
        assert!(matches!(
            timeout(Duration::from_secs(5), reader.recv())
                .await
                .unwrap(),
            Err(SynkError::Protocol(_))
        ));
    }

    /// Random kinds and lengths after the handshake: never a panic, never a buffer beyond the
    /// largest per-kind cap, and every frame either decodes, is skipped, or ends the stream.
    #[test]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the generator's values are cut to bytes and lengths on purpose"
    )]
    fn random_kinds_and_lengths_never_panic_or_overallocate() {
        let mut rng = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for _ in 0..3000 {
            let mut rb = ReadBuffer::new(false);
            let kind = next() as u8;
            let len = match next() % 4 {
                0 => (next() % 64) as usize,
                1 => (next() % (64 * 1024 + 2)) as usize,
                2 => 64 * 1024 + (next() % 3) as usize,
                _ => (next() % (3 << 20)) as usize,
            };
            let mut header = vec![PROTOCOL_MAGIC[0], PROTOCOL_MAGIC[1], PROTOCOL_VERSION, kind];
            header.extend_from_slice(&(len as u32).to_be_bytes());
            rb.buf.extend_from_slice(&header);
            // An error or a decoded frame (header only, zero length) ends this round.
            if !matches!(rb.try_parse(), Ok(None)) {
                continue;
            }
            // Only a length within the kind's cap gets this far, and only it is reserved.
            assert!(
                is_known_kind(kind) || len <= 64 * 1024,
                "kind {kind} len {len}"
            );
            assert!(
                rb.buf.capacity() <= (HEADER_LEN + len).max(2 * READ_CHUNK),
                "kind {kind} len {len}"
            );
            let body: Vec<u8> = (0..len.min(70_000)).map(|_| next() as u8).collect();
            rb.buf.extend_from_slice(&body);
            let _ = rb.try_parse();
        }
    }

    #[tokio::test]
    async fn hostile_headers_are_rejected_without_buffering_the_announced_size() {
        let header = |version: u8, kind: u8, len: u32| {
            let mut h = vec![PROTOCOL_MAGIC[0], PROTOCOL_MAGIC[1], version, kind];
            h.extend_from_slice(&len.to_be_bytes());
            h
        };

        let (mut client, server) = duplex(1024);
        let mut reader = FrameReader::new(server);
        client
            .write_all(&header(PROTOCOL_VERSION, 1, u32::MAX))
            .await
            .unwrap();
        assert!(matches!(reader.recv().await, Err(SynkError::Protocol(_))));
        assert!(reader.buf.buf.capacity() < 64 * 1024);

        // Before the handshake, a kind that is legal only later is refused from its header alone,
        // so an unauthenticated peer cannot make us reserve a 2 MiB clipboard payload.
        let (mut client, server) = duplex(1024);
        let mut reader = FrameReader::new(server);
        reader.buf.pre_auth = true;
        client
            .write_all(&header(PROTOCOL_VERSION, 7, 2 * 1024 * 1024))
            .await
            .unwrap();
        assert!(matches!(reader.recv().await, Err(SynkError::Protocol(_))));
        assert!(reader.buf.buf.capacity() < 64 * 1024);

        let (mut client, server) = duplex(1024);
        let mut reader = FrameReader::new(server);
        client.write_all(&header(1, 1, 4)).await.unwrap();
        assert!(matches!(
            reader.recv().await,
            Err(SynkError::ProtocolVersion(1))
        ));

        let (mut client, server) = duplex(1024);
        let mut reader = FrameReader::new(server);
        client
            .write_all(&[0xDE, 0xAD, 2, 1, 0, 0, 0, 0])
            .await
            .unwrap();
        assert!(matches!(reader.recv().await, Err(SynkError::Protocol(_))));
    }

    #[tokio::test]
    async fn linger_stops_draining_at_the_byte_cap_and_bounds_concurrency() {
        static SLOTS: Semaphore = Semaphore::const_new(MAX_LINGER);

        // Byte cap: flooding more than MAX_LINGER_BYTES closes the socket well before LINGER_AFTER_REFUSAL.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client_res, server_res) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let mut client = client_res.unwrap();
        let (server, _) = server_res.unwrap();
        let task = tokio::spawn(linger(server, MAX_LINGER_BYTES));
        client
            .write_all(&vec![0xAB; MAX_LINGER_BYTES + 2048])
            .await
            .unwrap();
        timeout(Duration::from_millis(500), task)
            .await
            .expect("linger must exit once MAX_LINGER_BYTES are drained, without waiting 2 s")
            .unwrap();

        // Concurrency cap: only MAX_LINGER (8) tasks can linger at once; excess sockets drop immediately.
        assert_eq!(MAX_LINGER, 8);
        let mut clients = Vec::new();
        for _ in 0..MAX_LINGER {
            let (c, s) = tokio::join!(TcpStream::connect(addr), listener.accept());
            clients.push(c.unwrap());
            assert!(spawn_linger(s.unwrap().0, &SLOTS, MAX_LINGER_BYTES));
        }
        assert_eq!(SLOTS.available_permits(), 0);

        let (extra_client, extra_server) =
            tokio::join!(TcpStream::connect(addr), listener.accept());
        let _extra_client = extra_client.unwrap();
        assert!(
            !spawn_linger(extra_server.unwrap().0, &SLOTS, MAX_LINGER_BYTES),
            "socket past MAX_LINGER must be dropped without spawning"
        );

        // Dropping the held clients closes EOF on the lingering sockets and frees all permits promptly.
        drop(clients);
        timeout(Duration::from_millis(500), async {
            while SLOTS.available_permits() < MAX_LINGER {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("lingering tasks release permits once clients close");
    }
}
