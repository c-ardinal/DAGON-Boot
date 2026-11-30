//! A simulated hub reached over TCP: the `wifi-tcp` uplink as a host sees
//! it, on a localhost socket. The [`SimRelay`] answers the frames that
//! arrive on the connection, unchanged, as it answers its USB CDC stream.
//!
//! The hub runs on a thread of its own and keeps the simulator's time:
//! [`SimClock`] is the host's clock, and moves the simulator forward when
//! the host waits. [`TcpHub::fault`] injects the faults of a network link:
//! a hub that stops answering, and a connection that drops. Like a real
//! hub, the simulated one closes its connection when it resets (a REBOOT
//! it answered), so the host has to connect anew.
//!
//! The link takes no simulated time: bytes the host wrote reach the hub
//! before the simulator moves on, and the hub's answers reach the host
//! before it reads its clock again. The kernel may hold localhost bytes
//! back for a while on a loaded machine, so this is not left to chance:
//! the host's side keeps count in a [`Wire`] that its clock shares
//! ([`SimClock::wire`]): what it wrote on which connection, and what it
//! read. A wait first lets the hub read everything written, and tells the
//! host how much the hub sent; the host's link reads that much before it
//! says that nothing arrived.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::SimRelay;

/// A link fault the hub's side injects from now on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// None: every request is answered.
    None,
    /// The hub takes requests and answers none (a hub hung, or a network
    /// that loses every answer); the connection stays.
    Mute,
    /// The hub closes the connection now.
    DropNow,
    /// The hub sends `n` more answers, then closes the connection instead
    /// of sending the next one (whose request it did run).
    DropAfter(u32),
}

/// One connection as both ends count it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counts {
    /// The host's end of the connection (the hub's peer address).
    host: SocketAddr,
    /// Bytes the host wrote on it.
    sent: u64,
}

enum Ctl {
    /// Moves the simulator by the ms once the hub has read what the host
    /// wrote; answers with the bytes the hub sent on that connection.
    Advance(u64, Option<Counts>, Sender<u64>),
    /// Applies the fault, then answers.
    Fault(Fault, Sender<()>),
    Stop,
}

/// How long the hub's thread waits for the host's clock between looks at
/// the connection.
const IDLE: Duration = Duration::from_micros(200);
/// The longest wall time either end waits for bytes the other has counted
/// as sent; past it the bytes count as lost (a broken test, not a slow
/// machine).
const CATCH_UP: Duration = Duration::from_secs(10);

/// The simulated hub listening on `127.0.0.1`.
pub struct TcpHub {
    addr: SocketAddr,
    ctl: Sender<Ctl>,
    now: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl TcpHub {
    /// Builds the hub with `make` on its own thread (a [`SimRelay`] stays
    /// on the thread that made it) and listens on a free port.
    pub fn start(make: impl FnOnce() -> SimRelay + Send + 'static) -> io::Result<TcpHub> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let (ctl, rx) = mpsc::channel();
        let now = Arc::new(AtomicU64::new(0));
        let shared = now.clone();
        let (ready, started) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let relay = make();
            shared.store(relay.now_ms(), Ordering::SeqCst);
            let _ = ready.send(());
            Hub::new(relay, listener).serve(rx, shared);
        });
        started
            .recv()
            .map_err(|_| io::Error::other("the simulated hub did not start"))?;
        Ok(TcpHub {
            addr,
            ctl,
            now,
            thread: Some(thread),
        })
    }

    /// `127.0.0.1:<port>`, for the host's TCP link.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The simulator's clock, for the host, with a new [`Wire`] the host's
    /// link is to count on.
    pub fn clock(&self) -> SimClock {
        SimClock {
            ctl: self.ctl.clone(),
            now: self.now.clone(),
            wire: Wire::default(),
        }
    }

    /// Injects `f` (replacing the one before); returns once the hub has
    /// applied it, so the next request the host sends meets it.
    pub fn fault(&self, f: Fault) {
        let (done, applied) = mpsc::channel();
        if self.ctl.send(Ctl::Fault(f, done)).is_ok() {
            let _ = applied.recv();
        }
    }
}

impl Drop for TcpHub {
    fn drop(&mut self) {
        let _ = self.ctl.send(Ctl::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Debug, Default)]
struct WireState {
    /// The connection the host writes on, and what it wrote there.
    conn: Option<Counts>,
    /// Bytes the host read on it, and the bytes the hub said it sent.
    read: u64,
    owed: u64,
}

/// The host's count of one connection to a [`TcpHub`], shared by its link
/// and its [`SimClock`]. The link calls [`Wire::connected`] after each
/// connect, [`Wire::wrote`] after each write and [`Wire::got`] after each
/// read, and asks [`Wire::waiting`] whether to read again before it says
/// that nothing arrived.
#[derive(Debug, Clone, Default)]
pub struct Wire(Arc<Mutex<WireState>>);

impl Wire {
    fn state(&self) -> MutexGuard<'_, WireState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new connection from the host's `local` address.
    pub fn connected(&self, local: SocketAddr) {
        *self.state() = WireState {
            conn: Some(Counts {
                host: local,
                sent: 0,
            }),
            read: 0,
            owed: 0,
        };
    }

    pub fn wrote(&self, n: usize) {
        if let Some(c) = self.state().conn.as_mut() {
            c.sent += n as u64;
        }
    }

    pub fn got(&self, n: usize) {
        self.state().read += n as u64;
    }

    /// Whether the hub sent bytes on the connection that the host has not
    /// read yet: true for at most [`CATCH_UP`] from `since`.
    pub fn waiting(&self, since: Instant) -> bool {
        let s = self.state();
        s.read < s.owed && since.elapsed() < CATCH_UP
    }
}

/// The simulator's time as the host's clock: a wait moves the simulator
/// forward by as much, and returns once the hub has done so.
#[derive(Clone)]
pub struct SimClock {
    ctl: Sender<Ctl>,
    now: Arc<AtomicU64>,
    wire: Wire,
}

impl SimClock {
    /// The count the host's link keeps for this clock.
    pub fn wire(&self) -> Wire {
        self.wire.clone()
    }
}

impl dagon_romlink::HostClock for SimClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    async fn sleep_ms(&mut self, ms: u32) {
        let (done, wait) = mpsc::channel();
        let conn = self.wire.state().conn;
        if self
            .ctl
            .send(Ctl::Advance(u64::from(ms), conn, done))
            .is_ok()
        {
            if let Ok(owed) = wait.recv() {
                let mut s = self.wire.state();
                if s.conn.map(|c| c.host) == conn.map(|c| c.host) {
                    s.owed = s.owed.max(owed);
                }
            }
        }
    }
}

/// What one read of the connection gave.
enum Got {
    Bytes(usize),
    Nothing,
    Closed,
}

fn take(s: &mut TcpStream, buf: &mut [u8]) -> Got {
    match s.read(buf) {
        Ok(0) => Got::Closed,
        Ok(n) => Got::Bytes(n),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Got::Nothing
        }
        Err(_) => Got::Closed,
    }
}

/// The hub's open connection and its counts.
struct Conn {
    stream: TcpStream,
    host: SocketAddr,
    received: u64,
    sent: u64,
}

/// The hub's thread state: one connection at a time. A new one replaces
/// the old, as after the host reopens the link; what the host wrote on the
/// old one before closing it (a REBOOT it does not wait the answer of)
/// still reaches the hub, as TCP delivers it before the close.
struct Hub {
    relay: SimRelay,
    listener: TcpListener,
    conn: Option<Conn>,
    /// The connections the hub no longer reads: the host's end, and the
    /// bytes the hub sent on it.
    gone: Vec<(SocketAddr, u64)>,
    fault: Fault,
    /// The hub's resets so far: a new one closes the connection.
    boots: u32,
    buf: [u8; 2048],
}

impl Hub {
    fn new(relay: SimRelay, listener: TcpListener) -> Hub {
        let boots = relay.node.boots();
        Hub {
            relay,
            listener,
            conn: None,
            gone: Vec::new(),
            fault: Fault::None,
            boots,
            buf: [0; 2048],
        }
    }

    fn close(&mut self) {
        if let Some(c) = self.conn.take() {
            self.gone.push((c.host, c.sent));
        }
    }

    /// Takes a waiting connection, after what the old one still holds.
    fn accept(&mut self) -> bool {
        let Ok((stream, host)) = self.listener.accept() else {
            return false;
        };
        if let Some(mut old) = self.conn.take() {
            while let Got::Bytes(n) = take(&mut old.stream, &mut self.buf) {
                self.relay.usb_write(&self.buf[..n]);
                self.answer_old(&mut old);
            }
            self.gone.push((old.host, old.sent));
        }
        let ok = stream.set_nonblocking(true).is_ok() && stream.set_nodelay(true).is_ok();
        self.conn = ok.then_some(Conn {
            stream,
            host,
            received: 0,
            sent: 0,
        });
        if !ok {
            self.gone.push((host, 0));
        }
        true
    }

    /// Answers on `old` while it is read out, before it is replaced.
    fn answer_old(&mut self, old: &mut Conn) {
        let out = self.relay.usb_read();
        if !out.is_empty() && old.stream.write_all(&out).is_ok() {
            old.sent += out.len() as u64;
        }
    }

    /// Reads what the connection holds into the hub.
    fn read(&mut self) {
        let Some(c) = self.conn.as_mut() else {
            return;
        };
        match take(&mut c.stream, &mut self.buf) {
            Got::Bytes(n) => {
                c.received += n as u64;
                self.relay.usb_write(&self.buf[..n]);
            }
            Got::Nothing => {}
            Got::Closed => self.close(),
        }
        self.answer();
    }

    /// Sends what the hub answered, as the fault allows; a reset since the
    /// last look closes the connection after the answers before it.
    fn answer(&mut self) {
        let out = self.relay.usb_read();
        if !out.is_empty() {
            let keep = match &mut self.fault {
                Fault::Mute => true,
                Fault::DropNow | Fault::DropAfter(0) => {
                    self.fault = Fault::None;
                    false
                }
                Fault::DropAfter(n) => {
                    *n -= 1;
                    self.write(&out)
                }
                Fault::None => self.write(&out),
            };
            if !keep {
                self.close();
            }
        }
        let boots = self.relay.node.boots();
        if boots != self.boots {
            self.boots = boots;
            self.close();
        }
    }

    /// Writes `out` whole; false: the connection failed.
    fn write(&mut self, out: &[u8]) -> bool {
        let Some(c) = self.conn.as_mut() else {
            return true;
        };
        let s = &mut c.stream;
        let ok = s.set_nonblocking(false).is_ok()
            && s.write_all(out).is_ok()
            && s.set_nonblocking(true).is_ok();
        if ok {
            c.sent += out.len() as u64;
        }
        ok
    }

    /// The bytes the hub sent on the connection from the host's `host`
    /// end, open or closed.
    fn sent_on(&self, host: SocketAddr) -> Option<u64> {
        match &self.conn {
            Some(c) if c.host == host => Some(c.sent),
            _ => self.gone.iter().find(|g| g.0 == host).map(|g| g.1),
        }
    }

    /// Reads until the hub has everything the host wrote on `want`'s
    /// connection, which may still be waiting to be accepted (bytes written
    /// on a connection the hub closed are lost, as on a network).
    fn catch_up(&mut self, want: Option<Counts>) {
        let Some(want) = want else {
            return;
        };
        let start = Instant::now();
        loop {
            match self.conn.as_ref() {
                Some(c) if c.host == want.host => {
                    if c.received >= want.sent {
                        return;
                    }
                }
                _ if self.gone.iter().any(|g| g.0 == want.host) => return,
                _ => {
                    if !self.accept() {
                        std::thread::yield_now();
                    }
                }
            }
            if start.elapsed() > CATCH_UP {
                return;
            }
            self.read();
        }
    }

    /// Applies one control message; false: the hub is to stop.
    fn control(&mut self, c: Ctl, now: &AtomicU64) -> bool {
        match c {
            Ctl::Advance(ms, want, done) => {
                self.catch_up(want);
                self.relay.advance_ms(ms);
                self.answer();
                now.store(self.relay.now_ms(), Ordering::SeqCst);
                let sent = want.and_then(|w| self.sent_on(w.host));
                let _ = done.send(sent.unwrap_or(0));
            }
            Ctl::Fault(f, done) => {
                if f == Fault::DropNow {
                    self.close();
                    self.fault = Fault::None;
                } else {
                    self.fault = f;
                }
                let _ = done.send(());
            }
            Ctl::Stop => return false,
        }
        true
    }

    /// Each round applies the control messages that came first, then looks
    /// at the connection, then waits for the next message.
    fn serve(mut self, ctl: Receiver<Ctl>, now: Arc<AtomicU64>) {
        loop {
            loop {
                match ctl.try_recv() {
                    Ok(c) => {
                        if !self.control(c, &now) {
                            return;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            self.accept();
            self.read();
            now.store(self.relay.now_ms(), Ordering::SeqCst);
            match ctl.recv_timeout(IDLE) {
                Ok(c) => {
                    if !self.control(c, &now) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}
