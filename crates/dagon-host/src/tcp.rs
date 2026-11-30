//! [`Transport`] over a TCP connection to the hub: the `wifi-tcp` uplink
//! (and an `ethernet` one, which carries the same stream). The bytes are the
//! frames as on USB CDC, unchanged; TCP adds no framing of its own.
//!
//! The hub's TCP connection goes away when it reboots, like its USB
//! device: [`Reconnect::Reopen`], and [`Transport::reopen`] connects anew.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::{Reconnect, Transport};

/// How long the link waits on the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TcpWaits {
    /// How long one [`Transport::read`] waits for bytes before it gives
    /// `Ok(0)` (the host then lets its clock run and reads again); zero:
    /// it does not wait (a host on a simulator's clock).
    pub read: Duration,
    /// How long a request's bytes may wait for the hub to take them.
    pub write: Duration,
    /// How long one connect may take; a hub that is still rebooting or
    /// joining its network answers no connect.
    pub connect: Duration,
}

impl TcpWaits {
    /// The CLI's: a read waits as long as the serial port's, a write as
    /// long as one plain request, a connect as long as the host waits
    /// between reopen attempts several times over.
    pub const DEFAULT: TcpWaits = TcpWaits {
        read: Duration::from_millis(10),
        write: Duration::from_millis(dagon_port::timeout::REQUEST_MS as u64),
        connect: Duration::from_millis(2_000),
    };
}

/// One TCP connection to the hub at `addr` (`host:port`), resolved again on
/// every connect (a hub that got another address from DHCP is found under
/// its name).
pub struct TcpLink {
    addr: String,
    waits: TcpWaits,
    stream: Option<TcpStream>,
}

impl TcpLink {
    /// Connects to `addr` (`host:port`).
    pub fn open(addr: &str, waits: TcpWaits) -> io::Result<TcpLink> {
        let mut l = TcpLink {
            addr: addr.to_string(),
            waits,
            stream: None,
        };
        l.connect()?;
        Ok(l)
    }

    /// This end of the open connection.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.stream.as_ref().and_then(|s| s.local_addr().ok())
    }

    /// The address the link connects to, as given.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Whether a connection is open (it is dropped on an I/O error or when
    /// the hub closes it, until the next [`Transport::reopen`]).
    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    fn connect(&mut self) -> io::Result<()> {
        self.close();
        let mut last = io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} names no address", self.addr),
        );
        let addrs: Vec<SocketAddr> = self.addr.to_socket_addrs()?.collect();
        for a in addrs {
            match TcpStream::connect_timeout(&a, self.waits.connect) {
                Ok(s) => {
                    s.set_nodelay(true)?;
                    match self.waits.read {
                        Duration::ZERO => s.set_nonblocking(true)?,
                        w => s.set_read_timeout(Some(w))?,
                    }
                    s.set_write_timeout(Some(self.waits.write))?;
                    self.stream = Some(s);
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn close(&mut self) {
        if let Some(s) = self.stream.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    fn stream(&mut self) -> io::Result<&mut TcpStream> {
        self.stream
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
    }

    /// Drops the connection after an I/O error so that the next reopen
    /// starts clean.
    fn check<T>(&mut self, r: io::Result<T>) -> io::Result<T> {
        if r.is_err() {
            self.close();
        }
        r
    }
}

/// Writes all of `bytes`, waiting up to `wait` for the hub to take them.
/// The socket's own write timeout bounds one call; a socket that does not
/// wait to read ([`TcpWaits::read`] zero) does not wait to write either, so
/// a full send buffer is waited out here instead of failing the write
/// part-way.
fn write_within(w: &mut impl Write, mut bytes: &[u8], wait: Duration) -> io::Result<()> {
    let start = Instant::now();
    while !bytes.is_empty() {
        match w.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if nothing_yet(&e) && start.elapsed() < wait => {
                if e.kind() == io::ErrorKind::WouldBlock {
                    std::thread::sleep(WRITE_RETRY);
                }
            }
            Err(e) if nothing_yet(&e) => return Err(io::ErrorKind::TimedOut.into()),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Pause before a write the hub's full buffer refused is tried again.
const WRITE_RETRY: Duration = Duration::from_millis(1);

/// Whether `e` only says that nothing arrived within the read wait.
fn nothing_yet(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

impl Transport for TcpLink {
    type Error = io::Error;
    /// As much as the hub's USB CDC port carries: the hub answers with the
    /// payload of its own uplink, whichever medium carries the stream.
    fn max_payload(&self) -> usize {
        dagon_proto::max_payload::USB
    }
    fn reconnect_kind(&self) -> Reconnect {
        Reconnect::Reopen
    }

    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let wait = self.waits.write;
        let r = self.stream().and_then(|s| write_within(s, bytes, wait));
        self.check(r)
    }

    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let r = match self.stream()?.read(buf) {
            // A closed connection reads as 0 bytes: not "nothing yet".
            Ok(0) if !buf.is_empty() => Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the hub closed the connection",
            )),
            Err(e) if nothing_yet(&e) => Ok(0),
            r => r,
        };
        self.check(r)
    }

    async fn reopen(&mut self) -> io::Result<()> {
        self.connect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagon_sim::block_on;
    use std::net::TcpListener;

    const QUICK: TcpWaits = TcpWaits {
        read: Duration::from_millis(5),
        write: Duration::from_millis(200),
        connect: Duration::from_millis(500),
    };

    /// Bytes pass both ways unchanged; nothing arrived reads as 0; a closed
    /// connection is an error, and a reopen connects again.
    #[test]
    fn bytes_pass_unchanged_and_a_closed_connection_is_an_error_until_reopened() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap().to_string();
        let mut link = TcpLink::open(&addr, QUICK).unwrap();
        let (mut peer, _) = server.accept().unwrap();
        let mut buf = [0u8; 16];
        assert_eq!(block_on(link.read(&mut buf)).unwrap(), 0);

        block_on(link.write(b"\x7Eframe")).unwrap();
        let mut got = [0u8; 6];
        peer.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"\x7Eframe");
        peer.write_all(b"answer").unwrap();
        let mut n = 0;
        while n == 0 {
            n = block_on(link.read(&mut buf)).unwrap();
        }
        assert_eq!(&buf[..n], &b"answer"[..n]);

        drop(peer);
        let mut e = None;
        for _ in 0..100 {
            match block_on(link.read(&mut buf)) {
                Ok(_) => {}
                Err(x) => {
                    e = Some(x);
                    break;
                }
            }
        }
        assert_eq!(e.unwrap().kind(), io::ErrorKind::ConnectionAborted);
        assert!(!link.is_connected());
        assert_eq!(
            block_on(link.write(b"x")).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );

        block_on(link.reopen()).unwrap();
        let (mut again, _) = server.accept().unwrap();
        block_on(link.write(b"y")).unwrap();
        let mut one = [0u8; 1];
        again.read_exact(&mut one).unwrap();
        assert_eq!(&one, b"y");
    }

    /// Nobody listening: the open fails, within the connect wait. Windows retries a refused
    /// connection until the wait ends, so there it is a timeout rather than a refusal.
    #[test]
    fn nobody_listening_fails_the_open() {
        let addr = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().to_string()
        };
        let e = TcpLink::open(&addr, QUICK).err().unwrap();
        assert!(
            matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
            ),
            "{e:?}"
        );
    }

    /// A link that does not wait to read still waits to write: a hub that
    /// reads slowly gets every byte, not an error at the first full send
    /// buffer. (How much a socket takes before it refuses differs by OS, so
    /// the write wait running out is checked on a stand-in below.)
    #[test]
    fn a_write_waits_for_a_slow_reader() {
        const NO_READ_WAIT: TcpWaits = TcpWaits {
            read: Duration::ZERO,
            write: Duration::from_millis(2_000),
            connect: Duration::from_millis(500),
        };
        // More than the socket buffers hold, so the write must wait.
        let big: Vec<u8> = (0..16 << 20).map(|i| i as u8).collect();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap().to_string();

        let mut link = TcpLink::open(&addr, NO_READ_WAIT).unwrap();
        let (mut peer, _) = server.accept().unwrap();
        let len = big.len();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            let mut got = vec![0u8; len];
            peer.read_exact(&mut got).unwrap();
            got
        });
        block_on(link.write(&big)).unwrap();
        assert_eq!(reader.join().unwrap(), big);
        assert!(link.is_connected());
    }

    /// A socket that takes `step` bytes per write after refusing `busy`
    /// writes (WouldBlock, a full send buffer).
    struct Busy {
        busy: usize,
        step: usize,
        got: Vec<u8>,
    }

    impl Write for Busy {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if self.busy > 0 {
                self.busy -= 1;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = b.len().min(self.step);
            self.got.extend_from_slice(&b[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A full send buffer is waited out within the write wait, part writes
    /// carrying on where they stopped; one that stays full ends the write
    /// as timed out once the wait has passed, not at once.
    #[test]
    fn a_full_send_buffer_is_waited_out_within_the_write_wait() {
        let mut w = Busy {
            busy: 3,
            step: 5,
            got: Vec::new(),
        };
        write_within(&mut w, b"0123456789ab", Duration::from_secs(5)).unwrap();
        assert_eq!(w.got, b"0123456789ab");

        let mut full = Busy {
            busy: usize::MAX,
            step: 1,
            got: Vec::new(),
        };
        let start = Instant::now();
        let e = write_within(&mut full, b"x", Duration::from_millis(50)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_millis(50));
    }
}
