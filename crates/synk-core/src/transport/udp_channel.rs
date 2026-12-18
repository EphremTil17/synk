//! Encrypted UDP input channel (phone -> host), on plain blocking/non-blocking std sockets.
//!
//! Nothing here allocates per packet, and nothing here needs an async runtime.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};

pub use crate::crypto::udp_cipher::{UdpOpener, UdpReject};
use crate::crypto::udp_cipher::{UdpSealer, DIRECTION_PHONE_TO_HOST};
use crate::error::SynkResult;
use crate::protocol::input_packet::InputState;

/// DSCP EF (0xB8): Wi-Fi WMM voice priority for the uplink, where latency is decided.
const DSCP_EXPEDITED: u32 = 0xB8;

/// Sender socket buffer: room for about 16 datagrams. A Wi-Fi stall then fills it within tens of
/// milliseconds and `send` fails with `WouldBlock`, so the caller can carry the fresh motion forward
/// instead of the kernel queueing hundreds of milliseconds of stale motion. (Linux doubles the value.)
const SEND_BUFFER_BYTES: usize = 8 * 1024;

/// Why `UdpInputSender::send` failed. `Copy`, so reporting it never allocates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpSendError {
    /// The OS refused the datagram (e.g. `WouldBlock` when the send buffer is full).
    Io(io::ErrorKind),
}

impl std::fmt::Display for UdpSendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self::Io(kind) = self;
        write!(f, "UDP send failed: {kind}")
    }
}

impl std::error::Error for UdpSendError {}

fn new_udp_socket(addr: &SocketAddr) -> io::Result<Socket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
}

/// Phone-side sender: one non-blocking, `connect()`ed, DSCP-marked socket per session.
pub struct UdpInputSender {
    socket: UdpSocket,
    sealer: UdpSealer,
    next_seq: AtomicU64,
}

impl UdpInputSender {
    /// Open a socket towards `target`, sealing every datagram with `key`.
    ///
    /// Marks the socket DSCP EF where the OS allows it (best-effort), and `connect()`s it so the kernel
    /// resolves the route once and each `send` is a single cheap syscall.
    pub fn connect(target: SocketAddr, key: &[u8; 32]) -> SynkResult<Self> {
        let socket = new_udp_socket(&target)?;
        match target {
            SocketAddr::V4(_) => {
                let _ = socket.set_tos_v4(DSCP_EXPEDITED);
            }
            #[cfg(unix)]
            SocketAddr::V6(_) => {
                let _ = socket.set_tclass_v6(DSCP_EXPEDITED);
            }
            #[cfg(not(unix))]
            SocketAddr::V6(_) => {}
        }
        // Best effort: without it the OS default buffer only delays the `WouldBlock`.
        let _ = socket.set_send_buffer_size(SEND_BUFFER_BYTES);
        socket.set_nonblocking(true)?;
        let unspecified = match target {
            SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        socket.bind(&SocketAddr::new(unspecified, 0).into())?;
        socket.connect(&target.into())?;
        Ok(Self {
            socket: socket.into(),
            sealer: UdpSealer::new(key, DIRECTION_PHONE_TO_HOST),
            next_seq: AtomicU64::new(1),
        })
    }

    /// Seal and send one state packet; returns its sequence number.
    pub fn send(&self, pkt: &InputState) -> Result<u64, UdpSendError> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let wire = self.sealer.seal(seq, pkt);
        self.socket
            .send(&wire)
            .map_err(|e| UdpSendError::Io(e.kind()))?;
        Ok(seq)
    }

    #[cfg(test)]
    fn tos(&self) -> io::Result<u32> {
        socket2::SockRef::from(&self.socket).tos_v4()
    }
}

/// Host-side receiver: one socket bound once for the daemon's lifetime.
///
/// Intended for a single dedicated thread: block in `recv_raw`, then drain the burst with
/// `try_recv_raw`. The socket stays in blocking mode with its read timeout the whole time, so a
/// wake-up costs the receive itself plus one cheap "is anything queued" check, and no mode switches.
pub struct UdpInputReceiver {
    socket: UdpSocket,
}

impl UdpInputReceiver {
    pub fn bind(addr: SocketAddr) -> SynkResult<Self> {
        let socket = new_udp_socket(&addr)?;
        socket.bind(&addr.into())?;
        Ok(Self {
            socket: socket.into(),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Timeout for `recv_raw` (`None` blocks forever), so a loop can notice a stop request.
    pub fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.socket.set_read_timeout(d)
    }

    /// Block (up to the read timeout) for the next datagram.
    ///
    /// A datagram larger than the buffer is discarded and reported as `InvalidData` on Windows; on
    /// Unix it is truncated to the buffer, which makes it a wrong-length (never valid) input packet.
    pub fn recv_raw(&self, buf: &mut [u8; 64]) -> io::Result<(usize, SocketAddr)> {
        self.socket.recv_from(buf).map_err(oversize_as_invalid_data)
    }

    /// Take the next already-queued datagram, or fail with `WouldBlock` when there is none. Never
    /// blocks. Oversized datagrams are reported like in `recv_raw`.
    #[cfg(windows)]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a Windows socket handle is a pointer-sized value that std exposes as u64"
    )]
    pub fn try_recv_raw(&self, buf: &mut [u8; 64]) -> io::Result<(usize, SocketAddr)> {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{ioctlsocket, FIONREAD};

        let mut queued: u32 = 0;
        // SAFETY: the handle is the live socket owned by `self`; FIONREAD writes one u32.
        let status = unsafe {
            ioctlsocket(
                self.socket.as_raw_socket() as usize,
                FIONREAD,
                &raw mut queued,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        if queued == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        // Data is queued and this thread is the only reader, so this returns at once.
        self.recv_raw(buf)
    }

    /// Take the next already-queued datagram, or fail with `WouldBlock` when there is none. Never
    /// blocks (`MSG_DONTWAIT`).
    #[cfg(unix)]
    pub fn try_recv_raw(&self, buf: &mut [u8; 64]) -> io::Result<(usize, SocketAddr)> {
        use std::mem::MaybeUninit;

        // SAFETY: `MaybeUninit<u8>` has the layout of `u8`, and the kernel only writes initialised bytes.
        let out =
            unsafe { &mut *(std::ptr::from_mut(buf.as_mut_slice()) as *mut [MaybeUninit<u8>]) };
        let (len, from) =
            socket2::SockRef::from(&self.socket).recv_from_with_flags(out, libc::MSG_DONTWAIT)?;
        let from = from
            .as_socket()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?;
        Ok((len, from))
    }
}

/// Windows reports a datagram larger than the receive buffer as WSAEMSGSIZE after discarding it.
/// Map it to the one error kind callers treat as "drop it and carry on".
#[cfg(windows)]
fn oversize_as_invalid_data(err: io::Error) -> io::Error {
    if err.raw_os_error() == Some(windows_sys::Win32::Networking::WinSock::WSAEMSGSIZE) {
        return io::ErrorKind::InvalidData.into();
    }
    err
}

/// Unix truncates an oversized datagram to the buffer, so there is nothing to map.
#[cfg(not(windows))]
const fn oversize_as_invalid_data(err: io::Error) -> io::Error {
    err
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::random_bytes;
    use crate::protocol::input_packet::INPUT_STATE_WIRE_LEN;

    fn loopback_pair() -> (UdpInputSender, UdpInputReceiver, [u8; 32]) {
        let key = random_bytes::<32>();
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let tx = UdpInputSender::connect(rx.local_addr().unwrap(), &key).unwrap();
        (tx, rx, key)
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "a test pattern: only the low bits of the counter matter"
    )]
    fn state(i: u16) -> InputState {
        InputState {
            buttons: (i % 8) as u8,
            press: [i as u8, (i >> 2) as u8, 0],
            modifiers: 0,
            dx: i as i16,
            dy: -(i as i16),
            wheel_y: 120,
            wheel_x: 0,
        }
    }

    #[test]
    fn loopback_delivers_a_thousand_states_in_order() {
        let (tx, rx, key) = loopback_pair();
        let mut opener = UdpOpener::new(&key);
        let mut buf = [0u8; 64];
        for i in 0..1000u16 {
            assert_eq!(tx.send(&state(i)).unwrap(), u64::from(i) + 1);
            let (len, from) = rx.recv_raw(&mut buf).unwrap();
            assert_eq!(len, INPUT_STATE_WIRE_LEN);
            assert!(from.ip().is_loopback());
            let (seq, got) = opener.open(&buf[..len]).unwrap();
            assert_eq!(seq, u64::from(i) + 1);
            assert_eq!(got, state(i));
        }
    }

    /// `try_recv_raw`, retried for up to 2 s while it reports `WouldBlock`: Linux may still be moving
    /// a loopback datagram into the queue after `send` returned.
    fn try_recv_soon(rx: &UdpInputReceiver, buf: &mut [u8; 64]) -> io::Result<(usize, SocketAddr)> {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match rx.try_recv_raw(buf) {
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                got => return got,
            }
        }
    }

    #[test]
    fn try_recv_drains_a_burst_then_reports_would_block() {
        let (tx, rx, _) = loopback_pair();
        for i in 0..5 {
            tx.send(&state(i)).unwrap();
        }
        let mut buf = [0u8; 64];
        rx.recv_raw(&mut buf).unwrap();
        for _ in 0..4 {
            try_recv_soon(&rx, &mut buf).unwrap();
        }
        let err = rx.try_recv_raw(&mut buf).unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::WouldBlock,
            "the burst is drained"
        );
        tx.send(&state(9)).unwrap();
        assert!(
            rx.recv_raw(&mut buf).is_ok(),
            "blocking mode must be restored"
        );
    }

    #[test]
    fn recv_times_out_when_idle() {
        let (_, rx, _) = loopback_pair();
        rx.set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let err = rx.recv_raw(&mut [0u8; 64]).unwrap_err();
        assert!(matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn try_recv_never_blocks_even_with_a_long_read_timeout() {
        let (tx, rx, _) = loopback_pair();
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = [0u8; 64];
        let started = std::time::Instant::now();
        let err = rx.try_recv_raw(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        tx.send(&state(1)).unwrap();
        rx.recv_raw(&mut buf).unwrap();
        let err = rx.try_recv_raw(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn an_oversized_datagram_is_one_discarded_error_and_the_next_packet_still_arrives() {
        let (tx, rx, key) = loopback_pair();
        let raw = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut buf = [0u8; 64];
        let mut opener = UdpOpener::new(&key);

        for drain in [false, true] {
            raw.send_to(&[7u8; 100], rx.local_addr().unwrap()).unwrap();
            tx.send(&state(2)).unwrap();
            // Linux may deliver datagrams from two sockets in either order, so take both and sort.
            let (mut oversized, mut valid) = (0, 0);
            for _ in 0..2 {
                let got = if drain {
                    try_recv_soon(&rx, &mut buf)
                } else {
                    rx.recv_raw(&mut buf)
                };
                match got {
                    Ok((len, _)) if len == INPUT_STATE_WIRE_LEN => {
                        assert!(opener.open(&buf[..len]).is_ok());
                        valid += 1;
                    }
                    // Unix truncates it to the buffer: a wrong length, never a valid packet.
                    Ok(_) if !cfg!(windows) => oversized += 1,
                    // Windows discards it and reports it as invalid data.
                    Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::InvalidData => {
                        oversized += 1;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert_eq!((oversized, valid), (1, 1), "drain {drain}");
        }
    }

    #[test]
    fn sender_socket_keeps_a_small_send_buffer() {
        let (tx, _, _) = loopback_pair();
        let size = socket2::SockRef::from(&tx.socket)
            .send_buffer_size()
            .unwrap();
        assert!(size <= 32 * 1024, "send buffer is {size} bytes");
    }

    #[test]
    fn sender_socket_is_marked_dscp_ef() {
        let (tx, _, _) = loopback_pair();
        assert_eq!(tx.tos().unwrap() & 0xFF, 0xB8);
    }
}
