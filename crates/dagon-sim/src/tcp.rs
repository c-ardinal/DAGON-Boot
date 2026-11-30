//! A simulated hub reached over TCP: the `wifi-tcp` uplink as a host sees
//! it, on a localhost socket. The [`SimRelay`] answers the frames that
//! arrive on the connection, unchanged, as it answers its USB CDC stream.
//!
//! The hub runs on a thread of its own and keeps the simulator's time:
//! [`SimClock`] is the host's clock, and moves the simulator forward when
//! the host waits. [`TcpHub::fault`] injects the faults of a network link:
//! a hub that stops answering, and a connection that drops.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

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

enum Ctl {
    Advance(u64, Sender<()>),
    Fault(Fault),
    Stop,
}

/// How long the hub's thread waits for the host's clock between looks at
/// the connection.
const IDLE: Duration = Duration::from_micros(200);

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
            serve(relay, listener, rx, shared);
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

    /// The simulator's clock, for the host.
    pub fn clock(&self) -> SimClock {
        SimClock {
            ctl: self.ctl.clone(),
            now: self.now.clone(),
        }
    }

    /// Injects `f` (replacing the one before).
    pub fn fault(&self, f: Fault) {
        let _ = self.ctl.send(Ctl::Fault(f));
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

/// The simulator's time as the host's clock: a wait moves the simulator
/// forward by as much, and returns once the hub has done so.
#[derive(Clone)]
pub struct SimClock {
    ctl: Sender<Ctl>,
    now: Arc<AtomicU64>,
}

impl dagon_romlink::HostClock for SimClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    async fn sleep_ms(&mut self, ms: u32) {
        let (done, wait) = mpsc::channel();
        if self.ctl.send(Ctl::Advance(u64::from(ms), done)).is_ok() {
            let _ = wait.recv();
        }
    }
}

/// Sends `out` unless `fault` says otherwise; false: the connection is to
/// be closed (a drop happens once: `fault` is then [`Fault::None`]).
fn send(stream: &mut TcpStream, fault: &mut Fault, out: &[u8]) -> bool {
    if out.is_empty() {
        return true;
    }
    match fault {
        Fault::Mute => return true,
        Fault::DropNow | Fault::DropAfter(0) => {
            *fault = Fault::None;
            return false;
        }
        Fault::DropAfter(n) => *n -= 1,
        Fault::None => {}
    }
    // The socket reads without waiting; an answer is written whole.
    stream.set_nonblocking(false).is_ok()
        && stream.write_all(out).is_ok()
        && stream.set_nonblocking(true).is_ok()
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

/// The hub's thread: one connection at a time. A new one replaces the old,
/// as after the host reopens the link; what the host wrote on the old one
/// before closing it (a REBOOT it does not wait the answer of) still
/// reaches the hub, as TCP delivers it before the close.
fn serve(mut relay: SimRelay, listener: TcpListener, ctl: Receiver<Ctl>, now: Arc<AtomicU64>) {
    let mut conn: Option<TcpStream> = None;
    let mut fault = Fault::None;
    let mut buf = [0u8; 2048];
    loop {
        if let Ok((stream, _)) = listener.accept() {
            if let Some(mut old) = conn.take() {
                while let Got::Bytes(n) = take(&mut old, &mut buf) {
                    relay.usb_write(&buf[..n]);
                }
            }
            let ok = stream.set_nonblocking(true).is_ok() && stream.set_nodelay(true).is_ok();
            conn = ok.then_some(stream);
        }
        if let Some(s) = conn.as_mut() {
            match take(s, &mut buf) {
                Got::Bytes(n) => relay.usb_write(&buf[..n]),
                Got::Nothing => {}
                Got::Closed => conn = None,
            }
        }
        let out = relay.usb_read();
        if let Some(s) = conn.as_mut() {
            if !send(s, &mut fault, &out) {
                conn = None;
            }
        }
        now.store(relay.now_ms(), Ordering::SeqCst);
        let mut next = ctl.recv_timeout(IDLE);
        loop {
            match next {
                Ok(Ctl::Advance(ms, done)) => {
                    relay.advance_ms(ms);
                    now.store(relay.now_ms(), Ordering::SeqCst);
                    let _ = done.send(());
                }
                Ok(Ctl::Fault(Fault::DropNow)) => {
                    conn = None;
                    fault = Fault::None;
                }
                Ok(Ctl::Fault(f)) => fault = f,
                Ok(Ctl::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => break,
            }
            next = ctl.try_recv().map_err(|e| match e {
                TryRecvError::Empty => RecvTimeoutError::Timeout,
                TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
            });
        }
    }
}
