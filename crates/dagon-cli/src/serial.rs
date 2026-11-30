//! The hub's link for dagon-host (a serial port, or a TCP connection for a
//! `wifi-tcp` or `ethernet` uplink) and the wall clock.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use dagon_host::tcp::{TcpLink, TcpWaits};
use dagon_host::{Host, HostClock, Transport};
use dagon_topology::schema::LinkKind;
use dagon_topology::Topology;
use serialport::{SerialPort, SerialPortType};

/// USB IDs and product string of the hub's CDC interface.
pub const HUB_VID: u16 = dagon_proto::usb_id::VID;
pub const HUB_PID: u16 = dagon_proto::usb_id::PID;
pub const HUB_PRODUCT: &str = "DAGON hub";
/// Ignored by USB CDC; set for adapters that care.
const BAUD: u32 = 115_200;
/// How long one read waits for bytes (also the port's bound on one write
/// call, which [`write_within`] repeats).
const READ_WAIT: Duration = Duration::from_millis(10);
/// How long a request's bytes may wait for the hub to take them: a hub
/// takes the next request once it answered the last, and answers within
/// what the host waits (`dagon_port::timeout::RELAY_ANSWER_MARGIN_MS`), so
/// one plain request's time is the most it stays busy.
const WRITE_WAIT: Duration = Duration::from_millis(dagon_port::timeout::REQUEST_MS as u64);

/// Name of the first port that looks like the hub.
pub fn find_hub() -> Result<String, String> {
    let ports = serialport::available_ports().map_err(|e| format!("cannot list ports: {e}"))?;
    ports
        .into_iter()
        .find(|p| match &p.port_type {
            SerialPortType::UsbPort(u) => {
                (u.vid, u.pid) == (HUB_VID, HUB_PID) || u.product.as_deref() == Some(HUB_PRODUCT)
            }
            _ => false,
        })
        .map(|p| p.port_name)
        .ok_or_else(|| "no DAGON hub found; plug it in or pass --port <name>".into())
}

pub struct Serial {
    /// Port given on the command line; otherwise searched again on reopen.
    fixed: Option<String>,
    port: Option<Box<dyn SerialPort>>,
}

impl Serial {
    pub fn open(fixed: Option<&str>) -> Result<Serial, String> {
        let mut s = Serial {
            fixed: fixed.map(String::from),
            port: None,
        };
        s.connect().map_err(|e| e.to_string())?;
        Ok(s)
    }

    fn connect(&mut self) -> io::Result<()> {
        self.port = None;
        let name = match &self.fixed {
            Some(n) => n.clone(),
            None => find_hub().map_err(io::Error::other)?,
        };
        let port = serialport::new(&name, BAUD)
            .timeout(READ_WAIT)
            .dtr_on_open(true)
            .open()
            .map_err(|e| io::Error::other(format!("cannot open {name}: {e}")))?;
        self.port = Some(port);
        Ok(())
    }

    fn port(&mut self) -> io::Result<&mut Box<dyn SerialPort>> {
        self.port
            .as_mut()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))
    }

    /// Drops the port after an I/O error so the next reopen starts clean;
    /// a timeout leaves it (the hub is busy, not gone: the next request,
    /// to it or to another node, goes over the same port).
    fn check<T>(&mut self, r: io::Result<T>) -> io::Result<T> {
        if r.as_ref()
            .is_err_and(|e| e.kind() != io::ErrorKind::TimedOut)
        {
            self.port = None;
        }
        r
    }
}

/// Writes all of `bytes` to `w`, whose own write gives up after
/// [`READ_WAIT`] (`TimedOut`, e.g. Windows' ERROR_SEM_TIMEOUT while the
/// hub takes no bytes), trying again until `wait` has passed. No flush
/// follows, as before: Windows' `FlushFileBuffers` waits on the hub
/// without a timeout.
fn write_within(w: &mut dyn Write, mut bytes: &[u8], wait: Duration) -> io::Result<()> {
    let start = Instant::now();
    while !bytes.is_empty() {
        match w.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::TimedOut && start.elapsed() < wait => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Transport for Serial {
    type Error = io::Error;
    /// The hub's USB CDC port (a UART adapter would carry less and stay
    /// across a reboot).
    fn max_payload(&self) -> usize {
        dagon_proto::max_payload::USB
    }
    fn reconnect_kind(&self) -> dagon_host::Reconnect {
        dagon_host::Reconnect::Reopen
    }

    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let r = self
            .port()
            .and_then(|p| write_within(p.as_mut(), bytes, WRITE_WAIT));
        self.check(r)
    }

    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let r = match self.port()?.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(0),
            r => r,
        };
        self.check(r)
    }

    async fn reopen(&mut self) -> io::Result<()> {
        self.connect()
    }
}

pub struct Wall(Instant);

impl HostClock for Wall {
    fn now_ms(&self) -> u64 {
        self.0.elapsed().as_millis() as u64
    }

    async fn sleep_ms(&mut self, ms: u32) {
        std::thread::sleep(Duration::from_millis(ms as u64));
    }
}

/// What `--port` names the CLI's link to the hub with: a TCP address for a
/// hub whose uplink is a TCP connection (`wifi-tcp`, `ethernet`), else a
/// serial port (none: the hub is searched for by its USB ID).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortArg<'a> {
    Serial(Option<&'a str>),
    /// `host:port` of `tcp://host:port`.
    Tcp(&'a str),
}

/// The prefix of a `--port` that names a TCP address.
pub const TCP_SCHEME: &str = "tcp://";

impl<'a> PortArg<'a> {
    pub fn parse(port: Option<&'a str>) -> Result<PortArg<'a>, String> {
        match port.and_then(|p| p.strip_prefix(TCP_SCHEME)) {
            Some(a)
                if a.rsplit_once(':').is_some_and(|(h, p)| {
                    !h.is_empty() && p.parse::<u16>().is_ok_and(|p| p != 0)
                }) =>
            {
                Ok(PortArg::Tcp(a))
            }
            Some(_) => Err(format!(
                "--port {}: a TCP address is {TCP_SCHEME}HOST:PORT",
                port.unwrap_or_default()
            )),
            None => Ok(PortArg::Serial(port)),
        }
    }
}

/// Whether the hub's uplink of `kind` carries the frames on a TCP
/// connection: `Some(true)`; on a serial port: `Some(false)`; neither
/// (no host link for it yet): `None`.
fn uplink_is_tcp(kind: LinkKind) -> Option<bool> {
    match kind {
        LinkKind::WifiTcp | LinkKind::Ethernet => Some(true),
        LinkKind::UsbCdc | LinkKind::Uart => Some(false),
        LinkKind::I2c | LinkKind::Can | LinkKind::Ble => None,
    }
}

/// Checks `port` against the uplink of the node the PC is connected to in
/// `t`, as the topology describes it: a TCP uplink takes a TCP address, a
/// serial one a serial port. Without a topology any `port` goes.
pub fn check_uplink(port: PortArg<'_>, t: Option<&Topology>) -> Result<(), String> {
    let Some((id, kind)) = t.and_then(|t| {
        let id = dagon_topology::reach_root(t)?;
        Some((id, Topology::uplink(t.node(id)?).kind))
    }) else {
        return Ok(());
    };
    let name = kind.name();
    match (uplink_is_tcp(kind), port) {
        (None, _) => Err(format!(
            "'{id}' reaches the PC over {name} (the topology's uplink), which dagon has no link for"
        )),
        (Some(true), PortArg::Serial(_)) => Err(format!(
            "'{id}' reaches the PC over {name} (the topology's uplink): pass --port {TCP_SCHEME}HOST:PORT"
        )),
        (Some(false), PortArg::Tcp(a)) => Err(format!(
            "--port {TCP_SCHEME}{a} is a TCP address, but '{id}' reaches the PC over {name} (the topology's uplink)"
        )),
        _ => Ok(()),
    }
}

/// The CLI's link to the hub.
pub enum HubLink {
    Serial(Serial),
    Tcp(TcpLink),
}

impl HubLink {
    pub fn open(port: PortArg<'_>) -> Result<HubLink, String> {
        match port {
            PortArg::Serial(p) => Serial::open(p).map(HubLink::Serial),
            PortArg::Tcp(a) => TcpLink::open(a, TcpWaits::DEFAULT)
                .map(HubLink::Tcp)
                .map_err(|e| format!("cannot connect to {TCP_SCHEME}{a}: {e}")),
        }
    }
}

impl Transport for HubLink {
    type Error = io::Error;
    fn max_payload(&self) -> usize {
        match self {
            HubLink::Serial(s) => s.max_payload(),
            HubLink::Tcp(t) => t.max_payload(),
        }
    }
    fn reconnect_kind(&self) -> dagon_host::Reconnect {
        match self {
            HubLink::Serial(s) => s.reconnect_kind(),
            HubLink::Tcp(t) => t.reconnect_kind(),
        }
    }
    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            HubLink::Serial(s) => s.write(bytes).await,
            HubLink::Tcp(t) => t.write(bytes).await,
        }
    }
    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            HubLink::Serial(s) => s.read(buf).await,
            HubLink::Tcp(t) => t.read(buf).await,
        }
    }
    async fn reopen(&mut self) -> io::Result<()> {
        match self {
            HubLink::Serial(s) => s.reopen().await,
            HubLink::Tcp(t) => t.reopen().await,
        }
    }
}

pub type SerialHost = Host<HubLink, Wall>;

/// A host on the link `port` names (`--port`), checked against the uplink
/// topology `t` describes, if given.
pub fn host(port: Option<&str>, t: Option<&Topology>) -> Result<SerialHost, String> {
    let port = PortArg::parse(port)?;
    check_uplink(port, t)?;
    let mut h = Host::new(HubLink::open(port)?, Wall(Instant::now()));
    h.note = Some(Box::new(|line| println!("{line}")));
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A port whose writes time out `busy` times, then take `step` bytes
    /// each.
    struct Busy {
        busy: usize,
        step: usize,
        got: Vec<u8>,
    }

    impl Write for Busy {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if self.busy > 0 {
                self.busy -= 1;
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = b.len().min(self.step);
            self.got.extend_from_slice(&b[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A hub busy for a few of the port's write bounds still gets the whole
    /// request; one that takes nothing for the whole wait ends in a timeout.
    #[test]
    fn a_write_waits_out_a_busy_hub_within_its_bound() {
        // What the port gives on Windows while the hub takes no bytes.
        #[cfg(windows)]
        assert_eq!(
            io::Error::from_raw_os_error(121).kind(),
            io::ErrorKind::TimedOut
        );
        let mut w = Busy {
            busy: 3,
            step: 5,
            got: Vec::new(),
        };
        write_within(&mut w, b"0123456789ab", Duration::from_secs(5)).unwrap();
        assert_eq!(w.got, b"0123456789ab");
        let mut gone = Busy {
            busy: usize::MAX,
            step: 1,
            got: Vec::new(),
        };
        let e = write_within(&mut gone, b"x", Duration::from_millis(20)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }

    fn topology(uplink: dagon_sim::Medium) -> Topology {
        dagon_topology::parse_str(&crate::demo::yaml(uplink)).unwrap()
    }

    #[test]
    fn a_tcp_port_is_told_apart_from_a_serial_one() {
        assert_eq!(PortArg::parse(None), Ok(PortArg::Serial(None)));
        assert_eq!(
            PortArg::parse(Some("/dev/ttyACM0")),
            Ok(PortArg::Serial(Some("/dev/ttyACM0")))
        );
        assert_eq!(
            PortArg::parse(Some("tcp://hub.local:4280")),
            Ok(PortArg::Tcp("hub.local:4280"))
        );
        assert_eq!(
            PortArg::parse(Some("tcp://[::1]:4280")),
            Ok(PortArg::Tcp("[::1]:4280"))
        );
        for bad in [
            "tcp://hub.local",
            "tcp://:4280",
            "tcp://hub:0",
            "tcp://hub:http",
        ] {
            let e = PortArg::parse(Some(bad)).unwrap_err();
            assert!(e.contains("tcp://HOST:PORT"), "{bad}: {e}");
        }
    }

    /// The topology's uplink decides the link: a `wifi-tcp` one takes a TCP
    /// address and refuses a serial port, a USB one the other way round.
    #[test]
    fn the_port_must_be_of_the_uplink_the_topology_describes() {
        use dagon_sim::Medium;
        let wifi = topology(Medium::WifiTcp);
        let usb = topology(Medium::UsbCdc);
        let tcp = PortArg::Tcp("127.0.0.1:4280");
        assert_eq!(check_uplink(tcp, Some(&wifi)), Ok(()));
        let e = check_uplink(PortArg::Serial(None), Some(&wifi)).unwrap_err();
        assert!(
            e.contains("wifi-tcp") && e.contains("--port tcp://HOST:PORT"),
            "{e}"
        );
        assert_eq!(check_uplink(PortArg::Serial(None), Some(&usb)), Ok(()));
        let e = check_uplink(tcp, Some(&usb)).unwrap_err();
        assert!(e.contains("usb-cdc"), "{e}");
        // Without a topology the port is taken as given.
        assert_eq!(check_uplink(tcp, None), Ok(()));
        let ble = crate::demo::yaml(Medium::WifiTcp).replace("kind: wifi-tcp", "kind: ble");
        let ble = dagon_topology::parse_str(&ble).unwrap();
        let e = check_uplink(tcp, Some(&ble)).unwrap_err();
        assert!(e.contains("ble") && e.contains("no link"), "{e}");
    }

    /// `--port tcp://...` with a `wifi-tcp` topology reaches the simulated
    /// hub on a localhost socket, the frames as on USB.
    #[test]
    fn the_cli_reaches_a_hub_over_its_wifi_tcp_uplink() {
        let hub = dagon_sim::tcp::TcpHub::start(|| dagon_sim::sample_hub(1)).unwrap();
        let port = format!("tcp://{}", hub.addr());
        let t = topology(dagon_sim::Medium::WifiTcp);
        let mut h = host(Some(&port), Some(&t)).unwrap();
        assert!(matches!(h.transport, HubLink::Tcp(_)));
        let st = dagon_sim::block_on(h.status(dagon_host::Target::Local)).unwrap();
        assert!(!st.hello.trial, "{st:?}");
    }
}
