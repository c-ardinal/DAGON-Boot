//! The ble uplink: the node is a BLE peripheral with one GATT service that
//! the page (Web Bluetooth) writes frames to and is notified through. As
//! on the TCP uplink, the bytes are the frames of every other link, cut
//! into pieces that fit one ATT packet: no delimiter of its own.
//!
//! - One central at a time; after it disconnects the node advertises again.
//! - After the node restarts the page connects again
//!   (`Reconnect::Reenumerates`).
//! - [`SERVICE`] holds [`RX`] (write, write without response: page to node)
//!   and [`TX`] (notify: node to page).
//!
//! [`Shared`] is the part that does not depend on the chip: the bytes
//! between the radio's task (thread mode, where the controller's blob runs)
//! and the link task (the interrupt executor), and it runs on the host.
//! The chip's part (the controller, the host stack, the GATT server) is in
//! `node_ble` below.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::pipe::Pipe;
use embassy_sync::signal::Signal;

use crate::framer::MAX_UART_FRAME;
use crate::links::{Kind, Reconnect, Stream};
use crate::wifi::{first, First};

/// The service the page looks for (Web Bluetooth's `optionalServices`).
pub const SERVICE: &str = "8b36d196-8771-47f6-91cc-7db14c7cb11f";
/// [`SERVICE`] as a number, for the advertisement (the page's chooser finds
/// the node by the service it advertises).
pub const SERVICE_U128: u128 = 0x8b36d196_8771_47f6_91cc_7db14c7cb11f;
/// Page to node: the page writes the bytes of its frames here.
pub const RX: &str = "8b36d197-8771-47f6-91cc-7db14c7cb11f";
/// Node to page: the node notifies the bytes of its frames here.
pub const TX: &str = "8b36d198-8771-47f6-91cc-7db14c7cb11f";

/// The most bytes in one notification (an ATT MTU of 247, the largest
/// one LE packet carries).
pub const CHUNK_MAX: usize = 244;
/// The fewest: the default ATT MTU of 23 less the ATT header.
pub const CHUNK_MIN: usize = 20;
/// A partial frame is dropped after this long without a write: ATT packets
/// arrive whole and in order, a connection interval (7.5 ms to 4 s) or more
/// apart, so the UART's 20 ms would drop a frame cut into several.
pub const STREAM_GAP_MS: u32 = 4_000;
/// Received bytes the link task has not read yet: two frames.
pub const RX_BYTES: usize = 2 * MAX_UART_FRAME;
/// Bytes of the reply being notified: the largest frame fits whole.
pub const TX_BYTES: usize = MAX_UART_FRAME;

/// The bytes of one notification for an ATT MTU of `mtu`.
pub const fn chunk_len(mtu: u16) -> usize {
    let n = (mtu as usize).saturating_sub(3);
    if n < CHUNK_MIN {
        CHUNK_MIN
    } else if n > CHUNK_MAX {
        CHUNK_MAX
    } else {
        n
    }
}

type Raw = CriticalSectionRawMutex;

/// The bytes between the GATT server and the link, and the connection's
/// state. A `static`: both sides hold `&'static Shared`.
pub struct Shared {
    rx: Pipe<Raw, RX_BYTES>,
    tx: Pipe<Raw, TX_BYTES>,
    /// The reply in `tx` was notified (`true`) or dropped (`false`).
    sent: Signal<Raw, bool>,
    /// The central disconnected, or received bytes did not fit.
    dropped: Signal<Raw, ()>,
    lost: AtomicBool,
    connected: AtomicBool,
    /// A central connected since the link last asked ([`Shared::take_new_peer`]).
    new_peer: AtomicBool,
    chunk: AtomicUsize,
}

impl Default for Shared {
    fn default() -> Self {
        Self::new()
    }
}

impl Shared {
    pub const fn new() -> Self {
        Shared {
            rx: Pipe::new(),
            tx: Pipe::new(),
            sent: Signal::new(),
            dropped: Signal::new(),
            lost: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            new_peer: AtomicBool::new(false),
            chunk: AtomicUsize::new(CHUNK_MIN),
        }
    }

    // The GATT server's side.

    /// A central connected with an ATT MTU of `mtu`. A loss not yet read
    /// (the last central disconnected with a partial frame) is kept: the
    /// link drops that partial frame before the new central's bytes.
    pub fn connected(&self, mtu: u16) {
        self.rx.clear();
        self.tx.clear();
        self.chunk.store(chunk_len(mtu), Ordering::Release);
        self.new_peer.store(true, Ordering::Release);
        self.connected.store(true, Ordering::Release);
    }

    /// The ATT MTU changed.
    pub fn mtu(&self, mtu: u16) {
        self.chunk.store(chunk_len(mtu), Ordering::Release);
    }

    /// The central wrote `data` to [`RX`]. Bytes that do not fit drop the
    /// frame being received (the link's next read is `Err`).
    pub fn received(&self, mut data: &[u8]) {
        if data.len() > self.rx.free_capacity() {
            self.rx.clear();
            self.lost.store(true, Ordering::Release);
            self.dropped.signal(());
            return;
        }
        while !data.is_empty() {
            match self.rx.try_write(data) {
                Ok(n) => data = &data[n..],
                Err(_) => break,
            }
        }
    }

    /// Waits for the next bytes to notify and copies them to `buf`
    /// (at most the connection's chunk); returns how many.
    pub async fn next_chunk(&self, buf: &mut [u8]) -> usize {
        let n = self.chunk.load(Ordering::Acquire).min(buf.len());
        self.tx.read(&mut buf[..n]).await
    }

    /// The chunk [`Self::next_chunk`] gave was notified (`ok`) or not.
    pub fn chunk_sent(&self, ok: bool) {
        if !ok {
            self.tx.clear();
            self.sent.signal(false);
        } else if self.tx.is_empty() {
            self.sent.signal(true);
        }
    }

    /// The central disconnected.
    pub fn disconnected(&self) {
        self.connected.store(false, Ordering::Release);
        self.rx.clear();
        self.tx.clear();
        self.lost.store(true, Ordering::Release);
        self.dropped.signal(());
        self.sent.signal(false);
    }

    // The link's side.

    /// Whether a central connected since the last call: its frames are
    /// another requester's.
    pub fn take_new_peer(&self) -> bool {
        self.new_peer.swap(false, Ordering::AcqRel)
    }

    /// Whether a central is connected.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Waits for received bytes; `Err` when bytes were lost (the central
    /// disconnected, or wrote more than the node holds) since the last
    /// read.
    pub async fn read(&self, buf: &mut [u8]) -> Result<usize, ()> {
        loop {
            if self.lost.swap(false, Ordering::AcqRel) {
                self.dropped.reset();
                return Err(());
            }
            if let Ok(n) = self.rx.try_read(buf) {
                return Ok(n);
            }
            match first(self.rx.read(buf), self.dropped.wait()).await {
                First::A(n) => return Ok(n),
                First::B(()) => {}
            }
        }
    }

    /// Hands `frame` to the GATT server and waits until it was notified
    /// whole; `Err` when no central is connected, the frame is larger than
    /// [`TX_BYTES`], or the central disconnected first.
    pub async fn send(&self, mut frame: &[u8]) -> Result<(), ()> {
        if !self.is_connected() || frame.len() > TX_BYTES {
            return Err(());
        }
        if frame.is_empty() {
            return Ok(());
        }
        // The reply before this one finished (both are the link task's), so
        // `tx` is empty and nothing else writes it.
        self.sent.reset();
        while !frame.is_empty() {
            match self.tx.try_write(frame) {
                Ok(n) => frame = &frame[n..],
                Err(_) => return Err(()),
            }
        }
        if self.sent.wait().await {
            Ok(())
        } else {
            Err(())
        }
    }
}

/// The node's end of the BLE uplink: a [`Stream`] over [`Shared`], with a
/// limit on how long a reply may take (`T`, the chip's timer).
pub struct BlePort<T> {
    shared: &'static Shared,
    timer: T,
}

/// Waits a reply's limit; the chip's timer, a script on the host.
#[allow(async_fn_in_trait)]
pub trait SendLimit {
    async fn expire(&mut self);
}

impl<T: SendLimit> BlePort<T> {
    pub fn new(shared: &'static Shared, timer: T) -> Self {
        BlePort { shared, timer }
    }
}

impl<T: SendLimit> Stream for BlePort<T> {
    const KIND: Kind = Kind::Ble;
    const RECONNECT: Reconnect = Reconnect::Reenumerates;
    const GAP_MS: u32 = STREAM_GAP_MS;

    fn take_new_peer(&mut self) -> bool {
        self.shared.take_new_peer()
    }

    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        self.shared.read(buf).await
    }

    async fn send(&mut self, frame: &[u8]) -> Result<(), ()> {
        match first(self.shared.send(frame), self.timer.expire()).await {
            First::A(r) => r,
            First::B(()) => {
                // The page stopped reading notifications: drop the rest.
                self.shared.tx.clear();
                Err(())
            }
        }
    }
}

#[cfg(all(target_arch = "xtensa", feature = "ble"))]
pub use node_ble::{start, Ble, BlePeripherals};

#[cfg(all(target_arch = "xtensa", feature = "ble"))]
mod node_ble {
    use bt_hci::controller::ExternalController;
    use embassy_executor::Spawner;
    use embassy_time::{Duration, Timer};
    use esp_hal::peripherals::BT;
    use esp_radio::ble::controller::BleConnector;
    use static_cell::StaticCell;
    use trouble_host::prelude::*;

    use super::{BlePort, SendLimit, Shared, CHUNK_MAX, SERVICE_U128};
    use crate::links::StreamLink;
    use crate::sys::now_ms;

    /// The heap the controller's blob allocates from.
    const HEAP_SIZE: usize = 64 * 1024;
    /// Give up on a reply after this long (the page stopped reading).
    const SEND_TIMEOUT: Duration = Duration::from_millis(500);
    /// The name the node advertises.
    const NAME: &str = "DAGON";
    /// HCI command slots of the controller.
    const SLOTS: usize = 20;

    type Controller = ExternalController<BleConnector<'static>, SLOTS>;

    /// The BT peripheral and the app's thread-mode spawner: the
    /// controller's blob blocks on the radio's task and so cannot run on
    /// the link task's interrupt executor.
    pub struct BlePeripherals {
        pub bt: BT<'static>,
        pub station: Spawner,
    }

    /// The bytes between the radio's task and the link task.
    static SHARED: Shared = Shared::new();

    /// The reply limit on the chip's timer.
    pub struct Limit;

    impl SendLimit for Limit {
        async fn expire(&mut self) {
            Timer::after(SEND_TIMEOUT).await
        }
    }

    /// Up `ble`.
    pub type Ble = StreamLink<BlePort<Limit>>;

    /// Starts the controller and the GATT server on the app's thread-mode
    /// executor and returns the link. Call from thread mode, after
    /// `esp_rtos::start`. `None` when the controller does not start: the
    /// node then serves its other links.
    pub fn start(p: BlePeripherals) -> Option<Ble> {
        esp_alloc::heap_allocator!(size: HEAP_SIZE);
        let connector = BleConnector::new(p.bt, Default::default()).ok()?;
        let controller: Controller = ExternalController::new(connector);
        p.station.spawn(peripheral(controller).ok()?);
        Some(StreamLink::over(BlePort::new(&SHARED, Limit), now_ms))
    }

    #[gatt_server]
    struct Server {
        link: DagonLink,
    }

    #[gatt_service(uuid = "8b36d196-8771-47f6-91cc-7db14c7cb11f")]
    struct DagonLink {
        #[characteristic(
            uuid = "8b36d197-8771-47f6-91cc-7db14c7cb11f",
            write,
            write_without_response
        )]
        rx: heapless::Vec<u8, CHUNK_MAX>,
        #[characteristic(uuid = "8b36d198-8771-47f6-91cc-7db14c7cb11f", notify)]
        tx: heapless::Vec<u8, CHUNK_MAX>,
    }

    #[embassy_executor::task]
    async fn peripheral(controller: Controller) {
        static RESOURCES: StaticCell<HostResources<Controller, DefaultPacketPool, 1, 1>> =
            StaticCell::new();
        static SERVER: StaticCell<Server<'static>> = StaticCell::new();
        let resources = RESOURCES.init(HostResources::new());
        let stack = trouble_host::new(controller, resources).build();
        let mut runner = stack.runner();
        let mut peripheral = stack.peripheral();
        let Ok(server) = Server::new_with_config(GapConfig::Peripheral(PeripheralConfig {
            name: NAME,
            appearance: &appearance::UNKNOWN,
        })) else {
            return;
        };
        let server: &'static Server<'static> = SERVER.init(server);
        let _ = embassy_futures::join::join(runner.run(), serve(&mut peripheral, server)).await;
    }

    /// Advertises, serves one central, and again after it disconnects.
    async fn serve(
        peripheral: &mut Peripheral<'_, Controller, DefaultPacketPool>,
        server: &Server<'_>,
    ) {
        let mut adv = [0u8; 31];
        let Ok(len) = AdStructure::encode_slice(
            &[
                AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
                AdStructure::CompleteLocalName(NAME.as_bytes()),
                // Little-endian, as on the air.
                AdStructure::CompleteServiceUuids128(&[SERVICE_U128.to_le_bytes()]),
            ],
            &mut adv,
        ) else {
            return;
        };
        loop {
            let Ok(acceptor) = peripheral
                .advertise(
                    &Default::default(),
                    Advertisement::ConnectableScannableUndirected {
                        adv_data: &adv[..len],
                        scan_data: &[],
                    },
                )
                .await
            else {
                Timer::after(Duration::from_secs(1)).await;
                continue;
            };
            let Ok(conn) = acceptor.accept().await else {
                continue;
            };
            let Ok(conn) = conn.with_attribute_server(server) else {
                continue;
            };
            SHARED.connected(conn.raw().att_mtu());
            embassy_futures::select::select(events(&conn, server), notify(&conn, server)).await;
            SHARED.disconnected();
        }
    }

    /// Hands the central's writes to the link, until it disconnects.
    async fn events(conn: &GattConnection<'_, '_, DefaultPacketPool>, server: &Server<'_>) {
        let rx = server.link.rx.handle;
        loop {
            match conn.next().await {
                GattConnectionEvent::Disconnected { .. } => return,
                GattConnectionEvent::Gatt { event } => {
                    if let GattEvent::Write(w) = &event {
                        if w.handle() == rx {
                            w.with_data(|_, data| SHARED.received(data));
                        }
                    }
                    if let Ok(reply) = event.accept() {
                        reply.send().await;
                    }
                }
                _ => SHARED.mtu(conn.raw().att_mtu()),
            }
        }
    }

    /// Notifies the link's replies, a chunk at a time.
    async fn notify(conn: &GattConnection<'_, '_, DefaultPacketPool>, server: &Server<'_>) {
        let mut buf = [0u8; CHUNK_MAX];
        loop {
            let n = SHARED.next_chunk(&mut buf).await;
            let ok = server
                .link
                .tx
                .notify_raw(conn, &buf[..n], false)
                .await
                .is_ok();
            SHARED.chunk_sent(ok);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};

    /// Polls once: `Some` when the future finished without waiting.
    fn now<F: Future>(f: F) -> Option<F::Output> {
        let mut f = pin!(f);
        match f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(v) => Some(v),
            Poll::Pending => None,
        }
    }

    fn shared() -> &'static Shared {
        Box::leak(Box::new(Shared::new()))
    }

    fn read(s: &Shared) -> Option<Result<Vec<u8>, ()>> {
        let mut buf = [0u8; 64];
        now(s.read(&mut buf)).map(|r| r.map(|n| buf[..n].to_vec()))
    }

    /// Takes every chunk the GATT side would notify, acknowledging each.
    fn drain(s: &Shared) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut buf = [0u8; CHUNK_MAX];
        while let Some(n) = now(s.next_chunk(&mut buf)) {
            out.push(buf[..n].to_vec());
            s.chunk_sent(true);
        }
        out
    }

    /// A limit that never expires, or one that already has.
    struct Never;
    impl SendLimit for Never {
        async fn expire(&mut self) {
            core::future::pending().await
        }
    }
    struct Expired;
    impl SendLimit for Expired {
        async fn expire(&mut self) {}
    }

    #[test]
    fn the_chunk_follows_the_mtu_within_one_packet() {
        assert_eq!(chunk_len(0), CHUNK_MIN);
        assert_eq!(chunk_len(23), 20);
        assert_eq!(chunk_len(100), 97);
        assert_eq!(chunk_len(247), 244);
        assert_eq!(chunk_len(517), CHUNK_MAX);
    }

    #[test]
    fn writes_are_read_in_order() {
        let s = shared();
        s.connected(23);
        assert_eq!(read(s), None);
        s.received(b"ab");
        s.received(b"cd");
        assert_eq!(read(s), Some(Ok(b"abcd".to_vec())));
        assert_eq!(read(s), None);
    }

    #[test]
    fn a_reply_is_notified_in_chunks_of_the_mtu() {
        let s = shared();
        s.connected(23);
        let frame: Vec<u8> = (0..50).collect();
        let mut send = pin!(s.send(&frame));
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(send.as_mut().poll(cx).is_pending());
        let chunks = drain(s);
        assert_eq!(
            chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            [20, 20, 10]
        );
        assert_eq!(chunks.concat(), frame);
        assert_eq!(send.as_mut().poll(cx), Poll::Ready(Ok(())));
    }

    #[test]
    fn a_larger_mtu_sends_fewer_chunks() {
        let s = shared();
        s.connected(23);
        s.mtu(247);
        let frame = [7u8; 300];
        let mut send = pin!(s.send(&frame));
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(send.as_mut().poll(cx).is_pending());
        let lens: Vec<usize> = drain(s).iter().map(Vec::len).collect();
        assert_eq!(lens, [244, 56]);
        assert_eq!(send.as_mut().poll(cx), Poll::Ready(Ok(())));
    }

    #[test]
    fn without_a_central_a_reply_fails_and_reads_wait() {
        let s = shared();
        assert_eq!(now(s.send(b"x")), Some(Err(())));
        assert_eq!(read(s), None);
    }

    #[test]
    fn a_frame_larger_than_the_buffer_fails() {
        let s = shared();
        s.connected(247);
        let frame = vec![0u8; TX_BYTES + 1];
        assert_eq!(now(s.send(&frame)), Some(Err(())));
    }

    #[test]
    fn a_failed_notification_fails_the_reply() {
        let s = shared();
        s.connected(23);
        let frame = [1u8; 30];
        let mut send = pin!(s.send(&frame));
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(send.as_mut().poll(cx).is_pending());
        let mut buf = [0u8; CHUNK_MAX];
        assert_eq!(now(s.next_chunk(&mut buf)), Some(20));
        s.chunk_sent(false);
        assert_eq!(send.as_mut().poll(cx), Poll::Ready(Err(())));
        assert_eq!(now(s.next_chunk(&mut buf)), None);
    }

    #[test]
    fn a_disconnect_ends_the_read_and_the_reply() {
        let s = shared();
        s.connected(23);
        s.received(b"part");
        let frame = [1u8; 30];
        let mut send = pin!(s.send(&frame));
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(send.as_mut().poll(cx).is_pending());
        s.disconnected();
        assert!(!s.is_connected());
        assert_eq!(send.as_mut().poll(cx), Poll::Ready(Err(())));
        assert_eq!(read(s), Some(Err(())));
        assert_eq!(read(s), None);
        assert!(s.take_new_peer(), "the first central");
        s.connected(23);
        assert!(s.take_new_peer(), "a central again: another requester");
        assert!(!s.take_new_peer());
        s.received(b"next");
        assert_eq!(read(s), Some(Ok(b"next".to_vec())));
    }

    #[test]
    fn a_reconnect_before_the_read_still_reports_the_loss() {
        let s = shared();
        s.connected(23);
        s.received(b"part");
        assert_eq!(read(s), Some(Ok(b"part".to_vec())));
        s.disconnected();
        s.connected(23);
        s.received(b"hello");
        assert_eq!(read(s), Some(Err(())), "the partial frame is dropped first");
        assert_eq!(read(s), Some(Ok(b"hello".to_vec())));
    }

    #[test]
    fn a_waiting_read_ends_when_the_central_goes() {
        let s = shared();
        s.connected(23);
        let mut buf = [0u8; 8];
        let mut r = pin!(s.read(&mut buf));
        let cx = &mut Context::from_waker(Waker::noop());
        assert!(r.as_mut().poll(cx).is_pending());
        s.disconnected();
        assert_eq!(r.as_mut().poll(cx), Poll::Ready(Err(())));
    }

    #[test]
    fn bytes_beyond_the_buffer_drop_the_frame() {
        let s = shared();
        s.connected(247);
        s.received(&vec![1u8; RX_BYTES]);
        s.received(b"more");
        assert_eq!(read(s), Some(Err(())));
        s.received(b"fresh");
        assert_eq!(read(s), Some(Ok(b"fresh".to_vec())));
    }

    #[test]
    fn a_reply_the_page_does_not_take_fails_at_the_limit() {
        let s = shared();
        s.connected(23);
        let mut port = BlePort::new(s, Expired);
        assert_eq!(now(port.send(b"reply")), Some(Err(())));
        let mut buf = [0u8; CHUNK_MAX];
        assert_eq!(now(s.next_chunk(&mut buf)), None);
        let mut port = BlePort::new(s, Never);
        assert_eq!(now(port.send(b"r")), None);
    }

    #[test]
    fn the_advertised_service_is_the_service() {
        assert_eq!(format!("{SERVICE_U128:032x}"), SERVICE.replace('-', ""));
    }

    #[test]
    fn the_three_uuids_share_one_base() {
        assert_eq!(&SERVICE[8..], &RX[8..]);
        assert_eq!(&SERVICE[8..], &TX[8..]);
        assert_ne!(SERVICE, RX);
        assert_ne!(RX, TX);
    }
}
