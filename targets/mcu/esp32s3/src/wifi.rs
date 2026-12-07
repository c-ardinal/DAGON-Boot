//! The wifi-tcp uplink: the node joins a Wi-Fi network as a station and
//! serves one TCP connection from the PC (dagon's `--port tcp://HOST:PORT`).
//! The bytes on the connection are the frames of every other link: no
//! delimiter of its own.
//!
//! - One connection at a time. A new connection replaces the one before it
//!   (a PC whose dagon stopped without closing leaves a connection that is
//!   never closed): [`Listener`] keeps a second socket listening and drops
//!   the first when the second is connected.
//! - After the node restarts the PC connects again (`Reconnect::Reenumerates`).
//! - The network, its password and the port are build settings
//!   (`DAGON_WIFI_SSID`, `DAGON_WIFI_PASSWORD`, `DAGON_TCP_PORT`, default
//!   [`DEFAULT_PORT`]): the image carries them, the same way it carries the
//!   node's tag.
//!
//! [`Listener`] is the part that does not depend on the chip: it runs on the
//! host over scripted sockets. The chip's part (the station, the TCP/IP
//! stack, the sockets) is in `node_wifi` below.

use core::future::{poll_fn, Future};
use core::pin::pin;
use core::task::Poll;

use crate::links::{Kind, Reconnect, Stream};

/// A partial frame is dropped after this long without a byte (TCP delivers
/// whole and in order; a retransmission may take a few seconds).
pub const STREAM_GAP_MS: u32 = 5_000;

/// The TCP port the node listens on when the build does not set
/// `DAGON_TCP_PORT` (the port in the CLI's `--port tcp://` examples).
pub const DEFAULT_PORT: u16 = 4280;

/// `DAGON_TCP_PORT` (decimal, 1 to 65535) or [`DEFAULT_PORT`]; anything
/// else stops the build.
pub const PORT: u16 = match option_env!("DAGON_TCP_PORT") {
    None => DEFAULT_PORT,
    Some(s) => match parse_port(s) {
        Some(p) => p,
        None => panic!("DAGON_TCP_PORT is not a TCP port (1 to 65535)"),
    },
};

/// A decimal port number, 1 to 65535.
pub const fn parse_port(s: &str) -> Option<u16> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 5 {
        return None;
    }
    let mut v: u32 = 0;
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b[i] - b'0') as u32;
        i += 1;
    }
    if v == 0 || v > u16::MAX as u32 {
        None
    } else {
        Some(v as u16)
    }
}

/// One TCP socket of the listener, as the chip's TCP/IP stack gives it.
#[allow(async_fn_in_trait)]
pub trait Socket {
    /// Listens on the port and waits until a connection is made; `Err`
    /// when the socket cannot listen (the listener then aborts it). Called
    /// again on a socket that is already listening or connected, it keeps
    /// that state: a connection made while nothing awaited it is not lost.
    async fn accept(&mut self) -> Result<(), ()>;
    /// Waits for received bytes; `Ok(0)` when the PC closed the connection,
    /// `Err` when it was reset or timed out.
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()>;
    /// Sends all of `data` and waits until the stack has sent it; `Err`
    /// when it did not within the send time.
    async fn send(&mut self, data: &[u8]) -> Result<(), ()>;
    /// Drops the connection (a reset to the PC) and leaves the socket closed.
    fn abort(&mut self);
}

/// The first of two futures to finish.
pub(crate) enum First<A, B> {
    A(A),
    B(B),
}

/// Runs both futures and returns the first result (the other is dropped).
pub(crate) async fn first<A: Future, B: Future>(a: A, b: B) -> First<A::Output, B::Output> {
    let mut a = pin!(a);
    let mut b = pin!(b);
    poll_fn(|cx| {
        if let Poll::Ready(v) = a.as_mut().poll(cx) {
            return Poll::Ready(First::A(v));
        }
        if let Poll::Ready(v) = b.as_mut().poll(cx) {
            return Poll::Ready(First::B(v));
        }
        Poll::Pending
    })
    .await
}

/// The node's end of the TCP uplink: two sockets on the same port, one
/// carrying the connection and one listening for the next. A [`Stream`],
/// so the frames on it are cut as on the UART (`links::StreamLink`).
pub struct Listener<S> {
    sockets: [S; 2],
    /// The socket that carries the connection, or is the one listening
    /// while there is none.
    cur: usize,
    connected: bool,
    /// A connection was made since the last [`Stream::take_new_peer`].
    new_peer: bool,
}

impl<S: Socket> Listener<S> {
    pub fn new(a: S, b: S) -> Self {
        Listener {
            sockets: [a, b],
            cur: 0,
            connected: false,
            new_peer: false,
        }
    }

    /// The socket that carries the connection and the other one.
    fn split(&mut self) -> (&mut S, &mut S) {
        let [a, b] = &mut self.sockets;
        if self.cur == 0 {
            (a, b)
        } else {
            (b, a)
        }
    }

    /// Whether a connection from the PC is open.
    pub fn connected(&self) -> bool {
        self.connected
    }
}

impl<S: Socket> Stream for Listener<S> {
    const KIND: Kind = Kind::WifiTcp;
    const RECONNECT: Reconnect = Reconnect::Reenumerates;
    /// TCP delivers in order and without loss, in segments a round trip or a
    /// retransmission apart: a partial frame waits as long as the idle limit.
    const GAP_MS: u32 = STREAM_GAP_MS;

    fn take_new_peer(&mut self) -> bool {
        core::mem::take(&mut self.new_peer)
    }

    /// Waits for bytes on the open connection, and for a connection when
    /// there is none. `Err` when a connection ends or is replaced: the bytes
    /// of a frame it carried in part are lost with it.
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        loop {
            let connected = self.connected;
            let (cur, spare) = self.split();
            if !connected {
                // Either socket may take the next connection (the spare may
                // already hold one that came while the last one closed).
                match first(cur.accept(), spare.accept()).await {
                    First::A(Ok(())) => {
                        self.connected = true;
                        self.new_peer = true;
                    }
                    First::A(Err(())) => cur.abort(),
                    First::B(Ok(())) => {
                        self.cur ^= 1;
                        self.connected = true;
                        self.new_peer = true;
                    }
                    First::B(Err(())) => spare.abort(),
                }
                continue;
            }
            match first(cur.read(buf), spare.accept()).await {
                First::A(Ok(n)) if n > 0 => return Ok(n),
                // Closed or reset by the PC.
                First::A(_) => {
                    cur.abort();
                    self.connected = false;
                    return Err(());
                }
                // A newer connection: it replaces this one.
                First::B(Ok(())) => {
                    cur.abort();
                    self.cur ^= 1;
                    self.new_peer = true;
                    return Err(());
                }
                First::B(Err(())) => spare.abort(),
            }
        }
    }

    /// Sends on the open connection; `Err` (and the connection dropped)
    /// when there is none or it did not take the frame in time.
    async fn send(&mut self, frame: &[u8]) -> Result<(), ()> {
        if !self.connected {
            return Err(());
        }
        let (cur, _) = self.split();
        if cur.send(frame).await.is_ok() {
            return Ok(());
        }
        cur.abort();
        self.connected = false;
        Err(())
    }
}

/// The chip's station and TCP/IP stack.
#[cfg(all(target_arch = "xtensa", feature = "wifi-tcp"))]
pub(crate) mod node_wifi {
    use embassy_executor::Spawner;
    use embassy_net::tcp::{State, TcpSocket};
    use embassy_net::{Config, Runner, StackResources};
    use embassy_time::{with_timeout, Duration, Timer};
    use esp_hal::peripherals::WIFI;
    use esp_radio::wifi::sta::StationConfig;
    use esp_radio::wifi::{AuthenticationMethodConfig, Interface, WifiController};
    use static_cell::StaticCell;

    use super::{Listener, Socket, PORT};
    use crate::links::StreamLink;
    use crate::sys::now_ms;

    /// The network the station joins (`DAGON_WIFI_SSID`, required).
    const SSID: &str = match option_env!("DAGON_WIFI_SSID") {
        Some(s) => s,
        None => panic!("DAGON_WIFI_SSID is unset: set it to the Wi-Fi network the node joins"),
    };
    /// Its WPA2 password (`DAGON_WIFI_PASSWORD`); unset or empty for an
    /// open network.
    const PASSWORD: &str = match option_env!("DAGON_WIFI_PASSWORD") {
        Some(s) => s,
        None => "",
    };

    /// The heap the Wi-Fi driver allocates from (a station takes 47 to
    /// 57 KiB, esp-radio's measurement).
    const HEAP_SIZE: usize = 72 * 1024;
    /// Each socket's receive and send buffers: the largest UART frame
    /// fits whole in either.
    const BUF: usize = 1024;
    /// Give up on a reply after this long (the PC stopped reading, or the
    /// network is gone).
    const SEND_TIMEOUT: Duration = Duration::from_millis(500);
    /// A connection with nothing received or acknowledged for this long is
    /// dropped (the PC is gone without closing it).
    const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
    /// Keep-alive probes on an idle connection, so a PC that is gone is
    /// found within [`IDLE_TIMEOUT`].
    const KEEP_ALIVE: Duration = Duration::from_secs(5);
    /// Wait this long before joining again after the network refused or
    /// dropped the station.
    const REJOIN: Duration = Duration::from_secs(2);

    /// The Wi-Fi peripheral and the app's thread-mode spawner: the
    /// station's own task calls the driver, which blocks on the radio's
    /// task and so cannot run on the link task's interrupt executor.
    pub struct WifiPeripherals {
        pub wifi: WIFI<'static>,
        pub station: Spawner,
    }

    /// One embassy-net TCP socket.
    pub struct NetSocket(TcpSocket<'static>);

    impl Socket for NetSocket {
        async fn accept(&mut self) -> Result<(), ()> {
            match self.0.state() {
                State::Closed | State::Listen => self.0.accept(PORT).await.map_err(|_| ())?,
                // A connection that came while nothing awaited it: keep it.
                State::SynReceived | State::Established => {
                    self.0.wait_write_ready().await;
                    if self.0.state() != State::Established {
                        return Err(());
                    }
                }
                _ => return Err(()),
            }
            self.0.set_timeout(Some(IDLE_TIMEOUT));
            self.0.set_keep_alive(Some(KEEP_ALIVE));
            Ok(())
        }

        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
            self.0.read(buf).await.map_err(|_| ())
        }

        async fn send(&mut self, data: &[u8]) -> Result<(), ()> {
            let s = &mut self.0;
            with_timeout(SEND_TIMEOUT, async {
                let mut sent = 0;
                while sent < data.len() {
                    match s.write(&data[sent..]).await {
                        Ok(0) | Err(_) => return Err(()),
                        Ok(n) => sent += n,
                    }
                }
                s.flush().await.map_err(|_| ())
            })
            .await
            .map_err(|_| ())?
        }

        fn abort(&mut self) {
            self.0.abort();
        }
    }

    /// Up `wifi-tcp`.
    pub type WifiTcp = StreamLink<Listener<NetSocket>>;

    /// What [`start`] hands the link task: the station interface, which the
    /// TCP/IP stack is built on there (the stack and its sockets belong to
    /// one executor).
    pub struct Radio(Interface);

    /// Starts the station (joins `DAGON_WIFI_SSID`, again after every drop)
    /// on the app's thread-mode executor. Call from thread mode, after
    /// `esp_rtos::start`. `None` when the driver does not start: the node
    /// then serves its other links.
    pub fn start(p: WifiPeripherals) -> Option<Radio> {
        esp_alloc::heap_allocator!(size: HEAP_SIZE);
        let controller = WifiController::new(p.wifi, Default::default()).ok()?;
        let task = station(controller).ok()?;
        p.station.spawn(task);
        Some(Radio(Interface::station()))
    }

    #[embassy_executor::task]
    async fn station(mut c: WifiController<'static>) {
        let auth = if PASSWORD.is_empty() {
            AuthenticationMethodConfig::Open
        } else {
            match PASSWORD.try_into() {
                Ok(p) => AuthenticationMethodConfig::Wpa2Personal(p),
                Err(_) => return,
            }
        };
        let Ok(ssid) = SSID.try_into() else {
            return;
        };
        let config = esp_radio::wifi::Config::Station(
            StationConfig::default()
                .with_ssid(ssid)
                .with_authentication(auth),
        );
        if c.set_config(&config).is_err() {
            return;
        }
        loop {
            if c.connect_async().await.is_ok() {
                let _ = c.wait_for_disconnect_async().await;
            }
            Timer::after(REJOIN).await;
        }
    }

    /// Builds the TCP/IP stack (DHCP) on the link task's executor, runs it
    /// there and returns the link on its two sockets.
    pub fn link(radio: Radio, spawner: &Spawner) -> Option<WifiTcp> {
        // DHCP takes a socket of its own besides the listener's two.
        static RESOURCES: StaticCell<StackResources<3>> = StaticCell::new();
        static BUFFERS: StaticCell<[[u8; BUF]; 4]> = StaticCell::new();
        let seed = {
            let rng = esp_hal::rng::Rng::new();
            (u64::from(rng.random()) << 32) | u64::from(rng.random())
        };
        let (stack, runner) = embassy_net::new(
            radio.0,
            Config::dhcpv4(Default::default()),
            RESOURCES.init(StackResources::new()),
            seed,
        );
        spawner.spawn(net(runner).ok()?);
        let [rx0, tx0, rx1, tx1] = BUFFERS.init([[0; BUF]; 4]);
        let a = NetSocket(TcpSocket::new(stack, rx0, tx0));
        let b = NetSocket(TcpSocket::new(stack, rx1, tx1));
        Some(StreamLink::over(Listener::new(a, b), now_ms))
    }

    #[embassy_executor::task]
    async fn net(mut runner: Runner<'static, Interface>) -> ! {
        runner.run().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::task::{Context, Waker};
    use std::collections::VecDeque;

    /// What a scripted socket does next.
    #[derive(Debug, Clone, PartialEq)]
    enum Step {
        /// `accept` returns this.
        Accept(Result<(), ()>),
        /// `read` returns these bytes, or this result.
        Read(Result<Vec<u8>, ()>),
    }

    /// A socket that answers from its script and waits forever past it.
    #[derive(Default)]
    struct Script {
        steps: VecDeque<Step>,
        sent: Vec<Vec<u8>>,
        aborted: usize,
        send_fails: bool,
    }

    impl Script {
        fn of(steps: impl IntoIterator<Item = Step>) -> Self {
            Script {
                steps: steps.into_iter().collect(),
                ..Default::default()
            }
        }
    }

    impl Socket for Script {
        async fn accept(&mut self) -> Result<(), ()> {
            match self.steps.front() {
                Some(Step::Accept(_)) => {}
                _ => return core::future::pending().await,
            }
            let Some(Step::Accept(r)) = self.steps.pop_front() else {
                unreachable!()
            };
            r
        }

        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
            match self.steps.front() {
                Some(Step::Read(_)) => {}
                _ => return core::future::pending().await,
            }
            let Some(Step::Read(r)) = self.steps.pop_front() else {
                unreachable!()
            };
            let bytes = r?;
            buf[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }

        async fn send(&mut self, data: &[u8]) -> Result<(), ()> {
            if self.send_fails {
                return Err(());
            }
            self.sent.push(data.to_vec());
            Ok(())
        }

        fn abort(&mut self) {
            self.aborted += 1;
        }
    }

    /// Polls once: `Some` when the future finished without waiting.
    fn now<F: Future>(f: F) -> Option<F::Output> {
        let mut f = pin!(f);
        match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => Some(v),
            Poll::Pending => None,
        }
    }

    fn read(l: &mut Listener<Script>) -> Option<Result<Vec<u8>, ()>> {
        let mut buf = [0u8; 64];
        now(l.read(&mut buf)).map(|r| r.map(|n| buf[..n].to_vec()))
    }

    use Step::{Accept, Read};

    #[test]
    fn bytes_flow_once_a_connection_is_made() {
        let a = Script::of([Accept(Ok(())), Read(Ok(b"abc".to_vec()))]);
        let mut l = Listener::new(a, Script::default());
        assert!(!l.connected());
        assert_eq!(read(&mut l), Some(Ok(b"abc".to_vec())));
        assert!(l.connected());
        assert_eq!(now(l.send(b"reply")), Some(Ok(())));
        assert_eq!(l.sockets[0].sent, [b"reply".to_vec()]);
    }

    #[test]
    fn without_a_connection_it_waits_and_a_reply_fails() {
        let mut l = Listener::new(Script::default(), Script::default());
        assert_eq!(read(&mut l), None);
        assert_eq!(now(l.send(b"reply")), Some(Err(())));
    }

    #[test]
    fn a_closed_connection_ends_the_read_and_the_next_one_is_served() {
        let a = Script::of([
            Accept(Ok(())),
            Read(Ok(Vec::new())),
            Accept(Ok(())),
            Read(Ok(b"again".to_vec())),
        ]);
        let mut l = Listener::new(a, Script::default());
        assert_eq!(read(&mut l), Some(Err(())));
        assert!(!l.connected());
        assert_eq!(l.sockets[0].aborted, 1);
        assert_eq!(read(&mut l), Some(Ok(b"again".to_vec())));
    }

    #[test]
    fn a_reset_connection_ends_the_read() {
        let a = Script::of([Accept(Ok(())), Read(Err(()))]);
        let mut l = Listener::new(a, Script::default());
        assert_eq!(read(&mut l), Some(Err(())));
        assert!(!l.connected());
    }

    #[test]
    fn a_new_connection_replaces_the_open_one() {
        // The first PC's connection stays open but silent; a second
        // connects on the spare socket.
        let a = Script::of([Accept(Ok(()))]);
        let b = Script::of([Accept(Ok(())), Read(Ok(b"new".to_vec()))]);
        let mut l = Listener::new(a, b);
        assert_eq!(read(&mut l), Some(Err(())));
        assert_eq!(l.sockets[0].aborted, 1, "the old connection is dropped");
        assert!(l.take_new_peer(), "the new connection is another requester");
        assert!(l.connected());
        assert_eq!(read(&mut l), Some(Ok(b"new".to_vec())));
        assert_eq!(now(l.send(b"to new")), Some(Ok(())));
        assert_eq!(l.sockets[1].sent, [b"to new".to_vec()]);
        assert!(l.sockets[0].sent.is_empty());
    }

    #[test]
    fn a_connection_on_the_spare_is_served_when_the_open_one_closes() {
        // The open connection closes; the spare already holds the PC's new one.
        let a = Script::of([Accept(Ok(())), Read(Ok(Vec::new()))]);
        let b = Script::of([Accept(Ok(())), Read(Ok(b"back".to_vec()))]);
        let mut l = Listener::new(a, b);
        // `first` polls the open connection first: its close wins.
        assert_eq!(read(&mut l), Some(Err(())));
        assert!(!l.connected());
        assert_eq!(read(&mut l), Some(Ok(b"back".to_vec())));
        assert!(l.connected());
        assert!(l.take_new_peer(), "another requester");
        assert!(!l.take_new_peer());
        assert_eq!(l.sockets[1].aborted, 0, "the spare's connection is kept");
    }

    #[test]
    fn a_socket_that_cannot_listen_is_aborted_and_tried_again() {
        let a = Script::of([Accept(Err(())), Accept(Ok(())), Read(Ok(b"x".to_vec()))]);
        let mut l = Listener::new(a, Script::default());
        assert_eq!(read(&mut l), Some(Ok(b"x".to_vec())));
        assert_eq!(l.sockets[0].aborted, 1);
        // The spare one too, while a connection is open: it listens again,
        // and the connection it then takes replaces the open one.
        let a = Script::of([Accept(Ok(()))]);
        let b = Script::of([Accept(Err(())), Accept(Ok(()))]);
        let mut l = Listener::new(a, b);
        assert_eq!(read(&mut l), Some(Err(())));
        assert_eq!((l.sockets[0].aborted, l.sockets[1].aborted), (1, 1));
        assert_eq!(l.cur, 1);
    }

    #[test]
    fn a_reply_that_cannot_be_sent_drops_the_connection() {
        let a = Script::of([Accept(Ok(()))]);
        let mut l = Listener::new(a, Script::default());
        assert_eq!(read(&mut l), None);
        assert!(l.connected());
        l.sockets[0].send_fails = true;
        assert_eq!(now(l.send(b"reply")), Some(Err(())));
        assert!(!l.connected());
        assert_eq!(l.sockets[0].aborted, 1);
    }

    #[test]
    fn the_link_is_wifi_tcp_and_reconnects() {
        type L = Listener<Script>;
        assert_eq!(
            (<L as Stream>::KIND, <L as Stream>::RECONNECT),
            (Kind::WifiTcp, Reconnect::Reenumerates)
        );
    }

    #[test]
    fn a_port_is_a_decimal_from_1_to_65535() {
        assert_eq!(parse_port("4280"), Some(4280));
        assert_eq!(parse_port("1"), Some(1));
        assert_eq!(parse_port("65535"), Some(65535));
        for bad in ["", "0", "65536", "99999", "123456", "42a", "-1", " 80"] {
            assert_eq!(parse_port(bad), None, "{bad:?}");
        }
        assert_eq!(PORT, DEFAULT_PORT);
    }
}
