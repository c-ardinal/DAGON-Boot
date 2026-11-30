//! The `wifi-tcp` uplink: dagon-host's TCP link to the simulated hub on a
//! localhost socket, the frames unchanged, on the simulator's clock. A
//! whole update runs over it; a hub that stops answering and a connection
//! that drops end the request they cut, and the link carries on after.

use super::*;
use dagon_host::tcp::{TcpLink, TcpWaits};
use dagon_sim::tcp::{Fault, SimClock, TcpHub, Wire};
use std::io;
use std::time::{Duration, Instant};

/// The host's clock is the simulator's, so a read that waited on the wall
/// clock would only make the test slower.
const QUICK: TcpWaits = TcpWaits {
    read: Duration::ZERO,
    write: Duration::from_millis(500),
    connect: Duration::from_millis(500),
};

/// dagon-host's TCP link, counting what it writes and reads in the
/// [`Wire`] the simulator's clock shares: the link takes no simulated time
/// however long the machine holds the bytes back.
struct Counted {
    link: TcpLink,
    wire: Wire,
}

impl Counted {
    fn open(hub: &TcpHub, wire: Wire) -> Counted {
        let link = TcpLink::open(&hub.addr().to_string(), QUICK).unwrap();
        wire.connected(link.local_addr().unwrap());
        Counted { link, wire }
    }

    fn is_connected(&self) -> bool {
        self.link.is_connected()
    }
}

impl Transport for Counted {
    type Error = io::Error;
    fn max_payload(&self) -> usize {
        self.link.max_payload()
    }
    fn reconnect_kind(&self) -> dagon_host::Reconnect {
        self.link.reconnect_kind()
    }
    async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.link.write(bytes).await?;
        self.wire.wrote(bytes.len());
        Ok(())
    }
    async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let since = Instant::now();
        loop {
            let n = self.link.read(buf).await?;
            self.wire.got(n);
            if n > 0 || !self.wire.waiting(since) {
                return Ok(n);
            }
            std::thread::yield_now();
        }
    }
    async fn reopen(&mut self) -> io::Result<()> {
        self.link.reopen().await?;
        if let Some(a) = self.link.local_addr() {
            self.wire.connected(a);
        }
        Ok(())
    }
}

type TcpHost = Host<Counted, SimClock>;

/// A host on a TCP link to `hub`, with the topology's timings and routes.
fn tcp_host(hub: &TcpHub) -> TcpHost {
    let clock = hub.clock();
    let mut h = Host::new(Counted::open(hub, clock.wire()), clock);
    let topo = dagon_topology::parse_str(&yaml()).unwrap();
    let reg = dagon_topology::defs::Registry::builtin();
    h.timings = dagon_host::node_timings(reg, &topo).unwrap();
    h.local = dagon_host::local_node(reg, &topo, "hub");
    h
}

fn apply(h: &mut TcpHost) -> Result<Vec<NodeOutcome<io::Error>>, String> {
    block_on(h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |_| {}))
        .map_err(|e| format!("{e:?}"))
}

fn all_done(out: &[NodeOutcome<io::Error>]) -> bool {
    let v = Version::new(1, 1, 0);
    out.iter()
        .all(|o| matches!(o.outcome, Outcome::Done(x) if x == v))
}

/// Hub and seg confirmed on `v`, as STATUS over the link says.
fn confirmed_on(h: &mut TcpHost, v: Version) {
    for to in [seg_at(), Target::Local] {
        let st = block_on(h.status(to)).unwrap();
        assert_eq!((st.hello.active_version, st.hello.trial), (v, false));
        assert_eq!(st.status.active, st.status.confirmed);
    }
}

/// The release goes to the seg and the hub over TCP; the hub's reboot drops
/// the connection's other end and the host connects anew.
#[test]
fn a_whole_update_runs_over_a_tcp_connection() {
    let hub = TcpHub::start(hub_and_seg).unwrap();
    let mut h = tcp_host(&hub);
    let out = apply(&mut h).unwrap();
    let order: Vec<_> = out.iter().map(|o| o.node).collect();
    assert_eq!(order, [SEG, 0], "children first, hub last");
    assert!(all_done(&out), "{out:?}");
    confirmed_on(&mut h, Version::new(1, 1, 0));
}

/// A hub that takes requests and answers none: the request times out on
/// the simulator's clock and the connection stays; once the hub answers
/// again, the same link carries the next request.
#[test]
fn a_hub_that_stops_answering_times_out_and_the_link_stays() {
    let hub = TcpHub::start(hub_and_seg).unwrap();
    let mut h = tcp_host(&hub);
    block_on(h.status(Target::Local)).unwrap();
    hub.fault(Fault::Mute);
    let before = h.clock.now_ms();
    let e = block_on(h.status(Target::Local)).err().unwrap();
    assert!(matches!(e, Error::Timeout), "{e:?}");
    assert!(h.clock.now_ms() - before >= u64::from(REQUEST_MS));
    assert!(h.transport.is_connected());
    hub.fault(Fault::None);
    block_on(h.status(Target::Local)).unwrap();
    block_on(h.status(seg_at())).unwrap();
}

/// The hub closes the connection: the request fails with the transport's
/// error at once, not after its time limit; after a reopen the host goes on.
#[test]
fn a_dropped_connection_fails_the_request_until_reopened() {
    let hub = TcpHub::start(hub_and_seg).unwrap();
    let mut h = tcp_host(&hub);
    block_on(h.status(Target::Local)).unwrap();
    hub.fault(Fault::DropNow);
    let before = h.clock.now_ms();
    let e = block_on(h.status(seg_at())).err().unwrap();
    assert!(matches!(e, Error::Transport(_)), "{e:?}");
    assert!(h.clock.now_ms() - before < u64::from(REQUEST_MS));
    assert!(!h.transport.is_connected());
    block_on(h.reopen()).unwrap();
    block_on(h.status(seg_at())).unwrap();
}

/// The connection drops in the middle of the seg's transfer: the update
/// does not complete, nothing is confirmed on a version it did not get,
/// and the same release applied again after a reopen completes.
#[test]
fn an_update_cut_by_a_dropped_connection_completes_when_applied_again() {
    let hub = TcpHub::start(hub_and_seg).unwrap();
    let mut h = tcp_host(&hub);
    hub.fault(Fault::DropAfter(20));
    let cut = apply(&mut h);
    assert!(!cut.as_ref().is_ok_and(|o| all_done(o)), "{cut:?}");
    block_on(h.reopen()).unwrap();
    let out = apply(&mut h).unwrap();
    assert!(all_done(&out), "{out:?}");
    confirmed_on(&mut h, Version::new(1, 1, 0));
}

/// The hub resets on a REBOOT it answered and closes the connection after
/// the answer, as a real hub's TCP connection goes with it: the old
/// connection carries no request to the restarted hub, and a new one does.
#[test]
fn the_hub_closes_the_connection_when_it_resets() {
    let hub = TcpHub::start(hub_and_seg).unwrap();
    let mut h = tcp_host(&hub);
    // A normal restart: the mode left out.
    block_on(h.call(Target::Local, Cmd::Reboot, &[], REQUEST_MS)).unwrap();
    let e = block_on(h.status(Target::Local)).err().unwrap();
    assert!(matches!(e, Error::Transport(_)), "{e:?}");
    assert!(!h.transport.is_connected());
    block_on(h.reopen()).unwrap();
    block_on(h.status(Target::Local)).unwrap();
}

/// A fault holds from the request after [`TcpHub::fault`] returns: the
/// next request never meets the hub as it was before.
#[test]
fn a_fault_holds_from_the_next_request() {
    let hub = TcpHub::start(hub_and_seg).unwrap();
    let mut h = tcp_host(&hub);
    for i in 0..200 {
        // Opens the session, so the HELLO after the fault is one request.
        block_on(h.status(Target::Local)).unwrap();
        // Lands the fault anywhere in the hub's wait between looks at the
        // connection.
        std::thread::sleep(Duration::from_micros(i * 7 % 400));
        hub.fault(Fault::DropNow);
        let r = block_on(h.hello(Target::Local));
        assert!(matches!(r, Err(Error::Transport(_))), "{i}: {r:?}");
        block_on(h.reopen()).unwrap();
    }
}
