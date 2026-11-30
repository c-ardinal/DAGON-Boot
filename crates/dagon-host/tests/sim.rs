//! dagon-host against the simulated hub (hub + F401 on I2C), over the USB
//! byte stream, on the simulator's clock.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use dagon_format::header::{image_kind, target_tag, McuId};
use dagon_format::Version;
use dagon_host::{
    rom, ConfirmOutcome, Error, Event, Host, HostClock, NodeOutcome, Outcome, RecoverAssets,
    RecoverPath, Silence, Target, Transport, WritePath,
};
use dagon_port::timeout::{CONFIRM_RETRY_MS, NODE_POLL_MS, REQUEST_MS};
use dagon_proto::payload::{phase, SlotState};
use dagon_proto::{flags, Cmd, Status};
use dagon_sign::image::{self, sign_image, ImageSpec};
use dagon_sim::{block_on, demo_hub, SimRelay, TrialApp, NODE_I2C_ADDR, NODE_I2C_PORT};
use ed25519_compact::{KeyPair, Seed};

/// RFC 8032 section 7.1 TEST 1 key (public test data).
const SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];

#[path = "sim/deep.rs"]
mod deep;
#[path = "sim/hand_over.rs"]
mod hand_over;
#[path = "sim/lossy_uart.rs"]
mod lossy_uart;
#[path = "sim/ring.rs"]
mod ring;
#[path = "sim/serial_rom.rs"]
mod serial_rom;
#[path = "sim/tcp.rs"]
mod tcp;

const YAML: &str = include_str!("../../../topology/sim-pair.yaml");

/// The simulated hub's `target_tag`, as text.
fn hub_tag() -> String {
    let tag = dagon_sim::hub_config().target_tag;
    let end = tag.iter().position(|&b| b == 0).unwrap_or(tag.len());
    String::from_utf8_lossy(&tag[..end]).into_owned()
}

/// The sim topology with the hub tag the simulator actually accepts.
fn yaml() -> String {
    YAML.replace("tag: hub-rp2040-lcd", &format!("tag: {}", hub_tag()))
}

const SEG: u8 = 1;

/// The target of node `id` of `t` from the hub, as the built-in definitions
/// give it.
fn target_of(t: &dagon_topology::Topology, id: &str) -> Target {
    let reg = dagon_topology::defs::Registry::builtin();
    let all = dagon_host::node_targets(reg, t, "hub").unwrap();
    all.into_iter()
        .find(|(n, _)| n == id)
        .map(|(_, to)| to.unwrap())
        .unwrap()
}

/// The seg's target in the sim topology.
fn seg_at() -> Target {
    target_of(&dagon_topology::parse_str(&yaml()).unwrap(), "seg")
}
/// The app slots of the seg node's MCU (STM32F401RE: A and B).
const SEG_SLOTS: &[u8] = &[0, 1];

fn key() -> KeyPair {
    KeyPair::from_seed(Seed::new(SEED))
}

fn img(mcu: &str, tag: &str, slot: u8, v: Version, fill: u8) -> Vec<u8> {
    let (flags, caps) = image::default_bits(image_kind::APP);
    let spec = ImageSpec {
        image_kind: image_kind::APP,
        port_kind: image::port_kind_of("self-boot").unwrap(),
        mcu_id: image::mcu_id_of(mcu).unwrap(),
        slot: image::slot(mcu, image_kind::APP, slot).unwrap(),
        version: v,
        build_flags: flags,
        release_seq: 1,
        min_bootcore_version: Version::new(1, 0, 0),
        target_tag: target_tag(tag),
        proto_version: 1,
        capabilities: caps,
    };
    sign_image(&spec, &[fill; 3000], &key()).unwrap()
}

fn seg_img(slot: u8, v: Version) -> Vec<u8> {
    img("stm32f401re", "seg-f401-7seg", slot, v, 0x5A + slot)
}

fn hub_img(slot: u8, v: Version) -> Vec<u8> {
    img("rp2040", &hub_tag(), slot, v, 0x11 + slot)
}

fn topology(yaml: &str) -> Vec<u8> {
    dagon_topology::compile_str(yaml).unwrap()
}

/// Release 1.1.0 for hub and seg, both slots.
fn release() -> Vec<u8> {
    let t = dagon_topology::parse_str(&yaml()).unwrap();
    let v = Version::new(1, 1, 0);
    let images = [seg_img(0, v), seg_img(1, v), hub_img(0, v), hub_img(1, v)];
    dagon_sign::release::build(
        dagon_topology::defs::Registry::builtin(),
        &t,
        &topology(&yaml()),
        &images,
        "r1.1",
        &key(),
    )
    .unwrap()
    .bundle
}

/// Hub and seg both running 1.0.0 from slot A, confirmed.
fn sim() -> Sim {
    sim_of(hub_and_seg())
}

/// The simulated hub and seg of [`sim`].
fn hub_and_seg() -> SimRelay {
    let mut hub = demo_hub(*key().pk, 7);
    let v = Version::new(1, 0, 0);
    hub.node
        .provision_core(|m| *key().sk.sign(m, None))
        .unwrap();
    hub.node.provision(&hub_img(0, v), 0).unwrap();
    let seg = hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap();
    seg.provision_core(|m| *key().sk.sign(m, None)).unwrap();
    seg.provision(&seg_img(0, v), 0).unwrap();
    hub
}

/// The host's side of the link to `hub`.
fn sim_of(hub: SimRelay) -> Sim {
    Sim {
        relay: Rc::new(RefCell::new(hub)),
        pending: Vec::new(),
        reopens: Rc::default(),
        late_reboot: 0,
        held: None,
        faults: Rc::default(),
        inject: Rc::default(),
        max: dagon_proto::max_payload::USB,
        reconnect: dagon_host::Reconnect::Reopen,
        largest: Rc::default(),
    }
}

/// Injected link faults, keyed by the request's command (the inner one for
/// RELAY).
#[derive(Default)]
struct Faults {
    /// (command, n): the next n requests never reach the hub.
    drop_req: Vec<(u8, u32)>,
    /// (command, k): the response to every k-th such request is lost after
    /// the hub (and node) handled it.
    drop_resp_every: Option<(u8, usize)>,
    /// The response to the next request with this command is lost.
    drop_resp_first: Option<u8>,
    /// (command, n): the response to every such request after the first n
    /// is lost.
    drop_resp_after: Option<(u8, usize)>,
    /// (command, n): every such request after the first n never reaches the
    /// hub.
    drop_req_after: Option<(u8, usize)>,
    /// The response to every request with this command to the hub itself
    /// (not relayed) is lost.
    drop_local_resp: Option<u8>,
    /// The node holds NRST low during the next RELAY (it NACKs), then is
    /// released.
    nack_once: bool,
    /// Every request written: (command, RETRY flag set).
    seen: Vec<(u8, bool)>,
    /// The number on the node's display when XFER_END left: the transfer's end.
    number_at_end: Option<Option<u8>>,
}

/// Command and RETRY flag of a request frame (inner frame for RELAY).
fn effective(b: &[u8]) -> (u8, bool) {
    let (f, _) = dagon_proto::Frame::decode(b, dagon_proto::max_payload::USB).unwrap();
    let relayed = f.cmd == Cmd::Relay as u8;
    let inner = relayed.then(|| dagon_proto::payload::Relay::parse(f.payload).unwrap().inner);
    let b = inner.unwrap_or(b);
    (b[5], b[3] & flags::RETRY != 0)
}

#[derive(Clone)]
struct Sim {
    relay: Rc<RefCell<SimRelay>>,
    pending: Vec<u8>,
    reopens: Rc<RefCell<u32>>,
    faults: Rc<RefCell<Faults>>,
    /// The hub's old firmware keeps answering for this many reopens after
    /// acknowledging REBOOT.
    late_reboot: u32,
    held: Option<Vec<u8>>,
    /// Bytes that arrive just before the hub's reply to the next request
    /// (a previous session's replies still on the link).
    inject: Rc<RefCell<Vec<u8>>>,
    /// The uplink's largest payload and what it does on a hub reboot.
    max: usize,
    reconnect: dagon_host::Reconnect,
    /// Largest frame payload written.
    largest: Rc<RefCell<usize>>,
}

impl Transport for Sim {
    type Error = ();
    fn max_payload(&self) -> usize {
        self.max
    }
    fn reconnect_kind(&self) -> dagon_host::Reconnect {
        self.reconnect
    }
    async fn write(&mut self, bytes: &[u8]) -> Result<(), ()> {
        let is_reboot = bytes.len() > 5 && bytes[3] == 0 && bytes[5] == Cmd::Reboot as u8;
        if is_reboot && self.late_reboot > 0 {
            let mut ack = vec![0u8; dagon_proto::frame_len(1)];
            dagon_proto::finish(&mut ack, flags::RESP, bytes[4], bytes[5], 1).unwrap();
            self.pending.extend(ack);
            self.held = Some(bytes.to_vec());
            return Ok(());
        }
        self.pending.extend(self.inject.borrow_mut().drain(..));
        let payload = bytes.len().saturating_sub(dagon_proto::frame_len(0));
        let mut big = self.largest.borrow_mut();
        *big = (*big).max(payload);
        drop(big);
        let (cmd, retry) = effective(bytes);
        let mut f = self.faults.borrow_mut();
        f.seen.push((cmd, retry));
        if let Some(d) = f.drop_req.iter_mut().find(|d| d.0 == cmd && d.1 > 0) {
            d.1 -= 1;
            return Ok(());
        }
        let sent = f.seen.iter().filter(|s| s.0 == cmd).count();
        if f.drop_req_after.is_some_and(|(c, k)| c == cmd && sent > k) {
            return Ok(());
        }
        let mut hub = self.relay.borrow_mut();
        if cmd == Cmd::XferEnd as u8 {
            let seg = hub
                .i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
                .map(|n| n.app_snapshot().percent);
            f.number_at_end = seg.or(f.number_at_end);
        }
        let nack = bytes[5] == Cmd::Relay as u8 && std::mem::take(&mut f.nack_once);
        if nack {
            hub.bus.set_reset(true);
        }
        hub.usb_write(bytes);
        if nack {
            hub.bus.set_reset(false);
        }
        let n = f.seen.iter().filter(|s| s.0 == cmd).count();
        let every = f
            .drop_resp_every
            .is_some_and(|(c, k)| c == cmd && n.is_multiple_of(k));
        let first = f.drop_resp_first == Some(cmd);
        if first {
            f.drop_resp_first = None;
        }
        let after = f.drop_resp_after.is_some_and(|(c, k)| c == cmd && n > k);
        let local = bytes[5] != Cmd::Relay as u8 && f.drop_local_resp == Some(cmd);
        if every || first || after || local {
            hub.usb_read();
        }
        Ok(())
    }
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        self.pending.extend(self.relay.borrow_mut().usb_read());
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
    async fn reopen(&mut self) -> Result<(), ()> {
        *self.reopens.borrow_mut() += 1;
        if self.held.is_some() {
            self.late_reboot -= 1;
            if self.late_reboot == 0 {
                let mut hub = self.relay.borrow_mut();
                hub.usb_write(&self.held.take().unwrap());
                hub.usb_read();
            }
        }
        Ok(())
    }
}

impl HostClock for Sim {
    fn now_ms(&self) -> u64 {
        self.relay.borrow().now_ms()
    }
    async fn sleep_ms(&mut self, ms: u32) {
        self.relay.borrow_mut().advance_ms(ms as u64);
    }
}

/// A host with each node's timings and the hub's relay links from the
/// builtin definitions.
fn host(s: &Sim) -> Host<Sim, Sim> {
    let mut h = Host::new(s.clone(), s.clone());
    let topo = dagon_topology::parse_str(&yaml()).unwrap();
    let reg = dagon_topology::defs::Registry::builtin();
    h.timings = dagon_host::node_timings(reg, &topo).unwrap();
    h.local = dagon_host::local_node(reg, &topo, "hub");
    h
}

/// A node's target comes from the connected node the host is given and its
/// relay table; with no configuration, or a link whose port has no entry,
/// nothing is sent.
#[test]
fn a_nodes_target_comes_from_the_connected_node_the_host_is_given() {
    let s = sim();
    let topo = topology(&yaml());
    let mut h = host(&s);
    let way = block_on(h.write_path(SEG, &topo, &[])).unwrap();
    assert_eq!(way, WritePath::Transfer);

    let before = s.relay.borrow().now_ms();
    let mut none = host(&s);
    none.local = Err(dagon_host::RouteError::NoConfiguration);
    let r = block_on(none.write_path(SEG, &topo, &[]));
    assert!(
        matches!(
            r,
            Err(Error::Route(dagon_host::RouteError::NoConfiguration))
        ),
        "{r:?}"
    );
    // The hub's MCU relaying over no link at all.
    let mut no_entry = host(&s);
    no_entry.local = Ok(dagon_host::LocalNode {
        answers_on_spare: Vec::new(),
        index: 0,
        links: Vec::new(),
        relays: Vec::new(),
    });
    let r = block_on(no_entry.write_path(SEG, &topo, &[]));
    let Err(Error::Route(why)) = r else {
        panic!("{r:?}")
    };
    assert!(
        why.to_string().contains("node 0") && why.to_string().contains("node 1"),
        "{why}"
    );
    assert_eq!(s.relay.borrow().now_ms(), before, "nothing was sent");
}

/// An update whose targets do not resolve sends nothing at all: a table
/// without the node's port, no definition of the connected node's MCU, no
/// configuration.
#[test]
fn a_route_error_sends_nothing() {
    let topo = topology(&yaml());
    let bundle = release();
    let no_mcu = dagon_host::RouteError::NoMcu {
        local: "hub".into(),
        mcu: "nova-m4".into(),
    };
    let cases = [
        Ok(dagon_host::LocalNode {
            answers_on_spare: Vec::new(),
            index: 0,
            links: Vec::new(),
            relays: Vec::new(),
        }),
        Err(no_mcu),
        Err(dagon_host::RouteError::NoConfiguration),
    ];
    for local in cases {
        let s = sim();
        let mut h = host(&s);
        h.local = local.clone();
        let r = block_on(h.apply(&bundle, &topo, &key().pk, None, &mut |_| {}));
        assert!(matches!(r, Err(Error::Route(_))), "{local:?}: {r:?}");
        let r = block_on(h.apply(&bundle, &topo, &key().pk, Some(&[SEG]), &mut |_| {}));
        assert!(matches!(r, Err(Error::Route(_))), "{local:?}: {r:?}");
        let writes = s.faults.borrow().seen.len();
        assert_eq!(writes, 0, "{local:?}: nothing was written");
    }
}

/// The shortest `[watchdog] trial_ms` of the builtin MCU definitions.
fn shortest_trial_ms() -> u64 {
    let reg = dagon_topology::defs::Registry::builtin();
    let trials = reg
        .mcus()
        .iter()
        .filter_map(|m| m.watchdog.map(|w| w.trial_ms));
    trials.min().unwrap().into()
}

#[test]
fn status_and_discover() {
    let s = sim();
    let mut h = host(&s);
    let hub = block_on(h.status(Target::Local)).unwrap();
    assert_eq!(hub.hello.active_version, Version::new(1, 0, 0));
    let seg = block_on(h.status(seg_at())).unwrap();
    assert_eq!((seg.status.active, seg.status.confirmed), (0, 0));

    let d = block_on(h.discover(&rom_addrs())).unwrap();
    assert_eq!(d.nodes.len(), 1);
    assert_eq!(d.nodes[0].0, seg_at());
    assert_eq!(d.nodes[0].1.active_version, Version::new(1, 0, 0));
}

#[test]
fn version_of_the_hub_and_a_node_and_of_an_agent_that_predates_it() {
    let s = sim();
    let mut h = host(&s);
    for (to, mcu) in [
        (Target::Local, McuId::of_name("rp2040")),
        (seg_at(), McuId::of_name("stm32f401re")),
    ] {
        let v = block_on(h.version(to)).unwrap().expect("answers VERSION");
        assert_eq!((v.wire, v.mcu_id), (Some(2), Some(mcu)), "{to:?}");
        assert_eq!(v.stage0, Some(dagon_sim::store::STAGE0_VERSION));
        assert!(v.core_slots.is_some(), "boot core slots behind stage0");
        assert_eq!(v.boot_core, Some(Version::new(1, 0, 0)));
        let app = v.app_slots.unwrap();
        assert_eq!(
            (app.active, app.running()),
            (0, Some(Version::new(1, 0, 0)))
        );
    }

    // An agent built before VERSION: unknown, not an error; the rest of
    // the session goes on.
    let old = [Cmd::Version as u8].to_vec();
    s.relay
        .borrow_mut()
        .i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
        .unwrap()
        .predates = old.clone();
    s.relay.borrow_mut().node.predates = old;
    assert_eq!(block_on(h.version(seg_at())).unwrap(), None);
    assert_eq!(block_on(h.version(Target::Local)).unwrap(), None);
    assert_eq!(
        block_on(h.status(seg_at())).unwrap().hello.active_version,
        Version::new(1, 0, 0)
    );
}

#[test]
fn version_of_a_stage0_without_its_mark_is_unknown() {
    let s = sim();
    let mut h = host(&s);
    // A stage0 built before the mark existed: its region holds code, no mark.
    let (at, len) = dagon_sim::Layout::of("stm32f401re").bootcore;
    let mut hub = s.relay.borrow_mut();
    let seg = hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap();
    let mut f = seg.flash();
    dagon_port::Flash::erase(&mut *f, at, len).unwrap();
    dagon_port::Flash::write(&mut *f, at, b"DGBC").unwrap();
    drop(f);
    drop(hub);
    let v = block_on(h.version(seg_at())).unwrap().unwrap();
    assert_eq!(v.stage0, None, "left out: unknown");
    assert!(v.app_slots.is_some());
}

#[test]
fn every_caller_is_told_one_number_that_reaches_100_only_when_confirmed() {
    let s = sim();
    let mut h = host(&s);
    let mut seen = 0;
    block_on(
        h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |e| {
            assert!(e.shown < 100 || e.phase == phase::CONFIRM, "{e:?}");
            seen += 1;
        }),
    )
    .unwrap();
    assert!(seen > 10, "{seen}");

    // A new run on the same node starts from 0: the 100 of the write is not held over.
    let mut numbers = Vec::new();
    block_on(h.rollback(seg_at(), SEG, SEG_SLOTS, &mut |e| numbers.push(e.shown))).unwrap();
    assert_eq!(numbers.first(), Some(&0), "{numbers:?}");
    assert_eq!(numbers.last(), Some(&100), "{numbers:?}");
    assert!(numbers.windows(2).all(|w| w[0] <= w[1]), "{numbers:?}");
}

/// What the node's own display reads: the snapshot its app folds.
fn seg_snapshot(s: &Sim) -> dagon_agent::snapshot::AppSnapshot {
    let mut hub = s.relay.borrow_mut();
    hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
        .unwrap()
        .app_snapshot()
}

#[test]
fn the_number_a_node_is_told_is_the_consoles_at_every_step() {
    use dagon_agent::snapshot::Phase;
    let s = sim();
    let mut h = host(&s);
    let mut told: Option<u8> = None;
    let mut steps = 0;
    block_on(
        h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |e| {
            // The tell follows its event: at the next step of the bytes the
            // snapshot holds what the last step said.
            if let (phase::TRANSFER, Some(n)) = (e.phase, told) {
                assert_eq!(seg_snapshot(&s).percent, Some(n), "{e:?}");
                steps += 1;
            }
            told = (e.node == SEG && e.phase == phase::TRANSFER).then_some(e.shown);
            // Past the bytes the node is told no number: it shows its step.
            if e.node == SEG && e.phase != phase::TRANSFER {
                let snapshot = seg_snapshot(&s);
                assert_eq!(snapshot.percent, None, "{e:?}");
                assert_ne!(snapshot.phase, Phase::Transferring, "{e:?}");
            }
        }),
    )
    .unwrap();
    assert!(steps >= 10, "{steps}");
}

#[test]
fn a_lost_tell_is_told_again_at_the_next_step_and_never_resent() {
    let s = sim();
    let mut h = host(&s);
    let (mut armed, mut last, mut steps, mut events) = (true, 0, 0, 0);
    let out = block_on(h.apply(
        &release(),
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |e| {
            events += 1;
            if e.phase == phase::TRANSFER {
                (last, steps) = (e.shown, steps + 1);
                if armed && e.percent >= 30 {
                    armed = false;
                    let drop = (Cmd::Show as u8, 3);
                    s.faults.borrow_mut().drop_req.push(drop);
                }
            }
        },
    ))
    .unwrap();
    assert!(matches!(out[0].outcome, Outcome::Done(_)), "{out:?}");
    let f = s.faults.borrow();
    assert!(!armed);
    assert_eq!(f.drop_req, [(Cmd::Show as u8, 0)], "all three were lost");
    assert_eq!(f.number_at_end, Some(Some(last)), "the number froze");
    // No extra resend: at most one SHOW to the node per step.
    let shows: Vec<_> = f.seen.iter().filter(|x| x.0 == Cmd::Show as u8).collect();
    assert!(shows.iter().all(|x| !x.1), "a SHOW is never resent");
    assert!(shows.len() <= steps, "{} {events} {steps}", shows.len());
}

#[test]
fn telling_a_node_costs_a_write_at_most_a_request_per_step_and_an_old_agent_none() {
    let seg_data_ms = |predates: &[u8]| {
        let s = sim();
        s.relay
            .borrow_mut()
            .i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
            .unwrap()
            .predates = predates.to_vec();
        let mut h = host(&s);
        let mut t = None;
        // The node's number changes at most once per step of the bytes:
        // each new number is one tell.
        let mut numbers = std::collections::BTreeSet::new();
        let outcome = block_on(h.apply(
            &release(),
            &topology(&yaml()),
            &key().pk,
            Some(&[SEG]),
            &mut |e| {
                t = e.times.or(t);
                if e.node == SEG && e.phase == phase::TRANSFER {
                    numbers.insert(e.shown);
                }
            },
        ))
        .unwrap();
        // The display never decides the write.
        assert!(
            matches!(outcome[0].outcome, Outcome::Done(_)),
            "{outcome:?}"
        );
        (t.unwrap().data_ms, numbers.len() as u32)
    };
    // One relayed request in the simulator: the PC's round trip and the
    // mailbox polls.
    const RELAYED_MS: u32 = 6;
    let (told, numbers) = seg_data_ms(&[]);
    // An agent built before the tell refuses the first one, before any
    // data: nothing more is sent to it.
    let (old, _) = seg_data_ms(&[Cmd::Show as u8]);
    assert!(numbers > 1, "{numbers}");
    assert_eq!(
        told - old,
        (numbers - 1) * RELAYED_MS,
        "one request per new number"
    );
}

#[test]
fn full_apply_then_rollback() {
    let s = sim();
    let mut h = host(&s);
    let hub_max = usize::from(block_on(h.hello(Target::Local)).unwrap().max_payload);
    let mut events = Vec::new();
    let out = block_on(
        h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |e| {
            events.push(e)
        }),
    )
    .unwrap();
    let v = Version::new(1, 1, 0);
    let order: Vec<_> = out.iter().map(|o| o.node).collect();
    assert_eq!(order, [SEG, 0], "children first, hub last");
    assert!(out
        .iter()
        .all(|o| matches!(o.outcome, Outcome::Done(x) if x == v)));
    assert!(*s.reopens.borrow() >= 1, "port reopened after hub REBOOT");

    let confirmed = |e: &&Event| e.phase == phase::CONFIRM;
    assert_eq!(events.iter().filter(confirmed).count(), 2);
    assert!(events
        .iter()
        .any(|e| e.phase == phase::TRANSFER && e.percent == 100));
    // Each written image reports how long its erase, data and verify took,
    // once, with its VERIFY event.
    let timed: Vec<_> = events.iter().filter(|e| e.times.is_some()).collect();
    assert_eq!(timed.len(), 2, "{events:?}");
    assert!(timed.iter().all(|e| e.phase == phase::VERIFY));
    // The hub's own image: the simulator's clock moves PC_ROUND_TRIP_MS per
    // request, so each phase is exactly its requests. Erase is the one
    // request the hub erases on (the last header chunk; the header's other
    // chunks and XFER_BEGIN are no phase), verify the one XFER_END, data one
    // request per body chunk and one SHOW per new number the hub is told
    // (the first goes before XFER_BEGIN).
    let rt = dagon_sim::relay::PC_ROUND_TRIP_MS as u32;
    let chunk = hub_max.min(s.max_payload()) - dagon_proto::payload::XferChunk::OVERHEAD;
    let body = hub_img(1, v).len() - dagon_format::header::HEADER_SIZE;
    let numbers: Vec<u8> = events
        .iter()
        .filter(|e| e.node == 0 && e.phase == phase::TRANSFER && !e.boot_core)
        .map(|e| e.shown)
        .collect();
    let shows = numbers.windows(2).filter(|w| w[1] != w[0]).count();
    let t = timed.iter().find(|e| e.node == 0).unwrap().times.unwrap();
    assert_eq!(
        (t.erase_ms, t.data_ms, t.verify_ms),
        (rt, rt * (body.div_ceil(chunk) + shows) as u32, rt),
        "{t:?}"
    );
    assert!(events
        .iter()
        .filter(|e| e.phase != phase::VERIFY)
        .all(|e| e.times.is_none()));

    for to in [seg_at(), Target::Local] {
        let st = block_on(h.status(to)).unwrap();
        assert_eq!((st.hello.active_version, st.hello.trial), (v, false));
        assert_eq!((st.status.active, st.status.confirmed), (1, 1));
    }
    // Still confirmed after the trial watchdog would have fired.
    s.relay.borrow_mut().advance_ms(30_000);
    assert_eq!(block_on(h.status(seg_at())).unwrap().status.active, 1);

    let back = block_on(h.rollback(seg_at(), SEG, SEG_SLOTS, &mut |_| {})).unwrap();
    assert_eq!(back, Version::new(1, 0, 0));
    let st = block_on(h.status(seg_at())).unwrap();
    assert_eq!((st.status.active, st.status.confirmed), (0, 0));
    assert_eq!(st.status.slots[0].state, SlotState::Confirmed);
    assert!(!st.hello.trial);
}

/// A node given one app slot has no previous version, whatever STATUS says
/// about a slot B it does not have (here a stale written image there): the
/// rollback answers so and no SET_PENDING goes out.
#[test]
fn a_one_slot_node_is_never_switched_to_a_slot_it_does_not_have() {
    let s = sim();
    let mut h = host(&s);
    block_on(h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |_| {})).unwrap();
    block_on(h.rollback(seg_at(), SEG, SEG_SLOTS, &mut |_| {})).unwrap();
    let st = block_on(h.status(seg_at())).unwrap().status;
    assert_eq!((st.active, st.slots[1].state), (0, SlotState::Written));
    let pending = count(&s, Cmd::SetPending);
    let r = block_on(h.rollback(seg_at(), SEG, &[0], &mut |_| {}));
    assert!(matches!(r, Err(Error::NoPreviousVersion)), "{r:?}");
    assert_eq!(count(&s, Cmd::SetPending), pending, "no SET_PENDING");
    let after = block_on(h.status(seg_at())).unwrap().status;
    assert_eq!((after.active, after.confirmed), (0, 0));
}

#[test]
fn topology_mismatch_refuses_before_sending() {
    let s = sim();
    let mut h = host(&s);
    let other = topology(&yaml().replace("addr: 0x42", "addr: 0x43"));
    let t0 = s.relay.borrow().now_ms();
    let r = block_on(h.apply(&release(), &other, &key().pk, None, &mut |_| {}));
    assert!(matches!(r, Err(Error::TopologyMismatch { .. })));
    assert_eq!(s.relay.borrow().now_ms(), t0, "no request reached the hub");
}

#[test]
fn tampered_release_refused() {
    let s = sim();
    let mut h = host(&s);
    let mut b = release();
    let n = b.len();
    b[n - 10] ^= 1;
    let r = block_on(h.apply(&b, &topology(&yaml()), &key().pk, None, &mut |_| {}));
    assert!(matches!(r, Err(Error::Format(_))));
}

#[test]
fn without_host_verify_the_node_rejects_tampered_images() {
    use dagon_format::bundle::{dest, BundleView};
    use dagon_format::header::{HEADER_SIZE, SIGNED_LEN};
    use dagon_proto::Status;
    let cases = [
        (0x18, Status::Signature),
        (HEADER_SIZE + 100, Status::Digest),
        (SIGNED_LEN + 5, Status::Signature),
    ];
    for (at, status) in cases {
        let s = sim();
        let mut b = release();
        let seg_items: Vec<usize> = {
            let v = BundleView::parse(&b).unwrap();
            (0..v.item_count())
                .map(|i| v.item(i))
                .filter(|it| it.dest == dest::SUB_STORE)
                .map(|it| it.offset as usize)
                .collect()
        };
        for off in seg_items {
            b[off + at] ^= 1;
        }
        let topo = topology(&yaml());
        let mut h = host(&s);
        assert!(block_on(h.apply(&b, &topo, &key().pk, None, &mut |_| {})).is_err());
        let out = block_on(h.apply_unverified(&b, &topo, None, &mut |_| {})).unwrap();
        match &out[0].outcome {
            Outcome::Failed(Error::Rejected { status: st, .. }) => assert_eq!(*st, status),
            o => panic!("flip at {at:#x}: {o:?}"),
        }
        assert!(matches!(out[1].outcome, Outcome::NotStarted));
        let st = block_on(h.status(seg_at())).unwrap();
        assert_eq!(
            (st.hello.active_version, st.status.active),
            (Version::new(1, 0, 0), 0)
        );
    }
}

#[test]
fn partial_apply_skips_the_hub() {
    let s = sim();
    let mut h = host(&s);
    let out = block_on(h.apply(
        &release(),
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |_| {},
    ))
    .unwrap();
    assert_eq!(out.len(), 1);
    let hub = block_on(h.hello(Target::Local)).unwrap();
    assert_eq!(hub.active_version, Version::new(1, 0, 0));
}

#[test]
fn node_that_falls_back_stops_the_run_and_confirm_rule() {
    let s = sim();
    s.relay
        .borrow_mut()
        .i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
        .unwrap()
        .trial_app = TrialApp::NeverConfirms;
    let mut h = host(&s);
    let out =
        block_on(h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |_| {})).unwrap();
    assert!(matches!(
        out[0].outcome,
        Outcome::Failed(Error::Rejected { .. })
    ));
    assert!(
        matches!(out[1].outcome, Outcome::NotStarted),
        "hub untouched"
    );

    // On trial with the version this session applied: CONFIRM is sent (and
    // refused by the node's self-check). A fresh session must ask first.
    let r = block_on(h.confirm(seg_at(), false));
    assert!(matches!(r, Err(Error::Rejected { .. })));
    let mut fresh = host(&s);
    let r = block_on(fresh.confirm(seg_at(), false)).unwrap();
    assert_eq!(r, ConfirmOutcome::NeedsChoice(Version::new(1, 1, 0)));

    // The trial watchdog takes it back to A; B is Reverted, not a target.
    for _ in 0..4 {
        s.relay.borrow_mut().advance_ms(10_000);
    }
    let st = block_on(h.status(seg_at())).unwrap().status;
    assert_eq!((st.active, st.slots[1].state), (0, SlotState::Reverted));
    let r = block_on(h.rollback(seg_at(), SEG, SEG_SLOTS, &mut |_| {}));
    assert!(matches!(r, Err(Error::NoPreviousVersion)));
}

/// A hub as its first write left it, and nothing on its links.
fn hub_alone() -> SimRelay {
    let mut hub = demo_hub(*key().pk, 7);
    hub.node
        .provision_core(|m| *key().sk.sign(m, None))
        .unwrap();
    hub.node
        .provision(&hub_img(0, Version::new(1, 0, 0)), 0)
        .unwrap();
    hub
}

/// A write of every node of the sample.
fn apply_all(h: &mut Host<Sim, Sim>) -> Vec<NodeOutcome<()>> {
    block_on(h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |_| {})).unwrap()
}

fn xfers(s: &Sim) -> usize {
    let seen = &s.faults.borrow().seen;
    seen.iter().filter(|c| c.0 == Cmd::XferBegin as u8).count()
}

/// Never reached. A node added to the configuration since the last write
/// runs no DAGON yet: it answers nothing, and the hub's records, complete
/// since its first write, hold none of it. A write of every node gives it
/// its own outcome, sends it nothing, and writes the others.
#[test]
fn a_node_that_was_never_reached_does_not_stop_the_others() {
    let s = sim_of(hub_alone());
    let mut h = host(&s);
    let out = apply_all(&mut h);
    assert_eq!(out[0].node, SEG);
    assert!(
        matches!(out[0].outcome, Outcome::NeedsFirstWrite),
        "{out:?}"
    );
    assert_eq!(Silence::of(&out[0].outcome), Some(Silence::NeverReached));
    assert!(
        matches!(out[1].outcome, Outcome::Done(v) if v == Version::new(1, 1, 0)),
        "{out:?}"
    );
    assert_eq!(xfers(&s), 1, "only the relaying node took a transfer");
}

/// Lost. The hub recorded the node when it answered; silent now, it stops
/// the run as any written node that fails. The record decides, in the
/// hub's flash: a session that never saw the node answer says the same,
/// and so does one after the hub restarted.
#[test]
fn a_node_that_answered_before_and_is_silent_stops_the_run() {
    let s = sim();
    block_on(host(&s).hello(seg_at())).unwrap();
    wipe_seg(&s);
    s.relay.borrow_mut().node.reset(0);
    let mut h = host(&s);
    let out = apply_all(&mut h);
    assert!(
        matches!(out[0].outcome, Outcome::Failed(Error::Lost { node: SEG })),
        "{out:?}"
    );
    assert_eq!(Silence::of(&out[0].outcome), Some(Silence::Lost));
    assert_eq!(dagon_host::reason(&Error::<()>::Lost { node: SEG }), "LOST");
    assert!(matches!(out[1].outcome, Outcome::NotStarted), "{out:?}");
    assert_eq!(xfers(&s), 0, "nothing was written");
}

/// History unknown. A hub whose log lost its records (rebuilt, or written
/// before the records existed) cannot say the node never answered: the
/// run stops and nothing is written. So does a hub built before PEERS.
#[test]
fn a_silent_node_whose_history_the_hub_cannot_tell_stops_the_run() {
    let unknown = |hub: SimRelay| {
        let s = sim_of(hub);
        let mut h = host(&s);
        let out = apply_all(&mut h);
        assert!(
            matches!(
                out[0].outcome,
                Outcome::Failed(Error::HistoryUnknown { node: SEG })
            ),
            "{out:?}"
        );
        assert_eq!(Silence::of(&out[0].outcome), Some(Silence::HistoryUnknown));
        assert!(matches!(out[1].outcome, Outcome::NotStarted), "{out:?}");
        assert_eq!(xfers(&s), 0, "nothing was written");
    };
    let mut lost_records = hub_alone();
    lost_records.node.store().lose_peers_kept().unwrap();
    unknown(lost_records);
    let mut before_peers = hub_alone();
    before_peers.serves_peers = false;
    unknown(before_peers);
    assert_eq!(
        dagon_host::reason(&Error::<()>::HistoryUnknown { node: SEG }),
        "HISTORY UNKNOWN"
    );
}

/// A record of the node is a record whatever else the log lost: lost,
/// not history unknown.
#[test]
fn a_record_of_the_node_outweighs_an_incomplete_history() {
    let s = sim();
    block_on(host(&s).hello(seg_at())).unwrap();
    wipe_seg(&s);
    let hub = &s.relay;
    hub.borrow_mut().node.store().lose_peers_kept().unwrap();
    assert_eq!(block_on(host(&s).silence(seg_at())).unwrap(), Silence::Lost);
}

/// The records are read a page at a time: a record on a later page is
/// found, a node on none of them was never reached, and a log that holds
/// as many records as it can says nothing of a node it has none of.
#[test]
fn the_hubs_records_are_read_page_by_page() {
    let s = sim_of(hub_alone());
    let Target::Linked { link, addr, .. } = seg_at() else {
        panic!("the seg is a linked node");
    };
    let record = |a: u8| assert!(s.relay.borrow_mut().node.peer_answered(link, a));
    // Nine other peers: more than a page of eight.
    (0..9).for_each(|i| record(addr + 1 + i));
    assert_eq!(
        block_on(host(&s).silence(seg_at())).unwrap(),
        Silence::NeverReached
    );
    record(addr);
    assert_eq!(block_on(host(&s).silence(seg_at())).unwrap(), Silence::Lost);

    let full = sim_of(hub_alone());
    let record = |a: u8| full.relay.borrow_mut().node.peer_answered(link, a);
    assert!((0..16).all(|i| record(addr + 1 + i)));
    assert_eq!(
        block_on(host(&full).silence(seg_at())).unwrap(),
        Silence::HistoryUnknown
    );
    // The node the PC is connected to is not a peer of anyone.
    assert_eq!(
        block_on(host(&full).silence(Target::Local)).unwrap(),
        Silence::HistoryUnknown
    );
}

#[test]
fn old_hub_firmware_answering_after_reboot_is_waited_out() {
    let mut s = sim();
    s.late_reboot = 3;
    let mut h = host(&s);
    let out =
        block_on(h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |_| {})).unwrap();
    let v = Version::new(1, 1, 0);
    assert!(
        out.iter()
            .all(|o| matches!(o.outcome, Outcome::Done(x) if x == v)),
        "{out:?}"
    );
    assert!(*s.reopens.borrow() >= 3);
    let hub = block_on(h.status(Target::Local)).unwrap();
    assert_eq!((hub.status.active, hub.status.confirmed), (1, 1));
}

/// Stage0's bytes for the F401's ROM path (the simulator runs no code).
const STAGE0: [u8; 0x400] = [0x5A; 0x400];

fn bootcore() -> Vec<u8> {
    let (flags, caps) = image::default_bits(image_kind::BOOTCORE);
    let mcu = "stm32f401re";
    let spec = ImageSpec {
        image_kind: image_kind::BOOTCORE,
        port_kind: image::port_kind_of("self-boot").unwrap(),
        mcu_id: image::mcu_id_of(mcu).unwrap(),
        slot: image::slot(mcu, image_kind::BOOTCORE, 0).unwrap(),
        version: Version::new(1, 0, 0),
        build_flags: flags,
        release_seq: 1,
        min_bootcore_version: Version::new(0, 0, 0),
        target_tag: target_tag("seg-f401-7seg"),
        proto_version: 1,
        capabilities: caps,
    };
    sign_image(&spec, &[0xB0; 2000], &key()).unwrap()
}

#[test]
fn rom_plan_matches_the_provision_binary() {
    let (boot, app) = (bootcore(), seg_img(0, Version::new(1, 1, 0)));
    let map = f401_rom();
    let log = rom::first_log(
        boot[..512].try_into().unwrap(),
        app[..512].try_into().unwrap(),
        &map,
    )
    .unwrap();
    let want = dagon_sign::provision::first_install_file(
        dagon_topology::defs::Registry::builtin()
            .mcu("stm32f401re")
            .unwrap(),
        Some(&STAGE0),
        (
            &image::slot("stm32f401re", image_kind::BOOTCORE, 0).unwrap(),
            &boot,
        ),
        (
            &image::slot("stm32f401re", image_kind::APP, 0).unwrap(),
            &app,
        ),
    )
    .unwrap();
    let mut got = vec![0xFF; want.len()];
    let base = map.stage0.unwrap().0;
    for r in rom::regions(&boot, &app, &log, Some(&STAGE0), &map) {
        let off = (r.addr - base) as usize;
        got[off..off + r.data.len()].copy_from_slice(r.data);
    }
    assert!(got == want, "ROM regions and provision binary differ");
}

/// Erases the whole F401 and resets it: nothing answers on I2C any more.
fn wipe_seg(s: &Sim) {
    let mut hub = s.relay.borrow_mut();
    let now = hub.now_ms();
    let node = hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap();
    node.flash().erase_all().unwrap();
    node.reset(now);
}

fn recover_seg(s: &Sim) -> (RecoverPath, Version) {
    let (rel, topo, boot) = (release(), topology(&yaml()), bootcore());
    let assets = RecoverAssets {
        release: &rel,
        topology: &topo,
        pubkey: &key().pk,
        bootcore: Some(&boot),
        stage0: Some(&STAGE0),
        roms: &roms(),
        rom_confirmed: true,
    };
    block_on(host(s).recover(SEG, &assets, &mut |_| {})).unwrap()
}

#[test]
fn erased_f401_comes_back_through_the_rom_loader() {
    // A V1.1 command list (17 codes) as on the F401.
    let v11 = [
        0x00, 0x01, 0x02, 0x11, 0x21, 0x31, 0x32, 0x44, 0x45, 0x63, 0x64, 0x73, 0x74, 0x82, 0x83,
        0x92, 0x93,
    ];
    // (no_stretch, 17-code list, expected over-reads). Strict reads fail an
    // over-read: only the 19-byte Get guess against a shorter list may
    // over-read, and the driver then re-reads Get exactly.
    for (no_stretch, full_list, over) in [(true, true, 0), (true, false, 1), (false, false, 1)] {
        let s = sim();
        {
            let mut hub = s.relay.borrow_mut();
            let rom = &mut hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap().rom;
            rom.strict_reads = true;
            if full_list {
                rom.commands = v11.to_vec();
            }
            if !no_stretch {
                rom.commands.retain(|&c| c != 0x32 && c != 0x45);
            }
        }
        wipe_seg(&s);
        assert!(
            block_on(host(&s).hello(seg_at())).is_err(),
            "silent after erase"
        );

        let (path, v) = recover_seg(&s);
        let RecoverPath::Rom(stats) = path else {
            panic!("expected the ROM path, got {path:?}");
        };
        assert_eq!((stats.no_stretch, stats.attempts), (no_stretch, 1));
        assert_eq!(v, Version::new(1, 1, 0));
        let st = block_on(host(&s).status(seg_at())).unwrap();
        assert_eq!((st.hello.active_version, st.hello.trial), (v, false));
        assert_eq!((st.status.active, st.status.confirmed), (0, 0));
        let mut hub = s.relay.borrow_mut();
        let rom = &hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap().rom;
        assert_eq!((rom.timeouts, rom.over_reads), (0, over));
    }
}

/// The definitions with the STM32F401's ROM loader moved to an address no
/// built-in definition uses, as a project's dagon.toml loads them.
fn rom_moved() -> dagon_topology::defs::Registry {
    let dir = std::env::temp_dir().join(format!("dagon-host-rom-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let toml = dir.join("dagon.toml");
    let text = "format = 1\n\n[mcu_override.stm32f401re.rom_i2c]\naddr = 0x3B\n";
    std::fs::write(&toml, text).unwrap();
    let reg = dagon_topology::defs::Registry::load(&[dagon_topology::defs::Source::Project(&toml)]);
    std::fs::remove_dir_all(&dir).unwrap();
    reg.expect("the override loads")
}

/// The ROM path reaches the loader where the node's MCU definition puts it:
/// the host's ROM map, the relay's recovery and the loader all take it from
/// there.
#[test]
fn the_rom_path_reaches_the_loader_at_its_definitions_address() {
    let reg = rom_moved();
    let at = reg
        .mcu("stm32f401re")
        .unwrap()
        .rom_i2c
        .as_ref()
        .unwrap()
        .addr;
    assert_eq!(at, 0x3B);
    let s = sim();
    {
        let mut hub = s.relay.borrow_mut();
        hub.rom_addr = Some(at);
        hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap().rom_addr = Some(at);
    }
    wipe_seg(&s);
    let (rel, topo, boot) = (release(), topology(&yaml()), bootcore());
    let roms = rom::rom_maps(&reg);
    assert_eq!(roms.iter().map(|m| m.addr).collect::<Vec<_>>(), [at]);
    let assets = RecoverAssets {
        release: &rel,
        topology: &topo,
        pubkey: &key().pk,
        bootcore: Some(&boot),
        stage0: Some(&STAGE0),
        roms: &roms,
        rom_confirmed: true,
    };
    let (path, v) = block_on(host(&s).recover(SEG, &assets, &mut |_| {})).unwrap();
    assert!(matches!(path, RecoverPath::Rom(_)), "{path:?}");
    assert_eq!(v, Version::new(1, 1, 0));
}

/// The host takes the ROM path to the node the hub's I2C ROM link reaches
/// whether or not the hub's end names the reset and boot lines, as
/// `dagon gen` gives the hub that node's loader address.
#[test]
fn the_rom_path_follows_the_rom_link_without_named_lines() {
    let s = sim();
    wipe_seg(&s);
    let topo = topology(&yaml().replace(", nrst: 18, boot: 28", ""));
    assert_eq!(
        block_on(host(&s).write_path(SEG, &topo, &roms())).unwrap(),
        WritePath::Rom
    );
}

/// A silent node with a ROM entry waits for the confirmation: nothing is
/// erased, no line moves and no ROM event goes out before it.
#[test]
fn a_silent_node_with_rom_entry_waits_for_the_confirmation() {
    let s = sim();
    wipe_seg(&s);
    let (rel, topo, boot) = (release(), topology(&yaml()), bootcore());
    assert_eq!(
        block_on(host(&s).write_path(SEG, &topo, &roms())).unwrap(),
        WritePath::Rom
    );
    let ask = RecoverAssets {
        release: &rel,
        topology: &topo,
        pubkey: &key().pk,
        bootcore: Some(&boot),
        stage0: Some(&STAGE0),
        roms: &roms(),
        rom_confirmed: false,
    };
    s.relay
        .borrow_mut()
        .i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
        .unwrap()
        .flash()
        .clear_ops();
    let mut events = 0;
    let r = block_on(host(&s).recover(SEG, &ask, &mut |_| events += 1));
    assert!(
        matches!(r, Err(Error::RomNotConfirmed { node: SEG })),
        "{r:?}"
    );
    assert_eq!(events, 0);
    {
        let mut hub = s.relay.borrow_mut();
        let node = hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap();
        assert!(!node.boot0(), "BOOT0 stays low");
        assert!(node.flash().ops().is_empty(), "nothing erased");
    }
    // Confirmed: the ROM path.
    let (path, _) = recover_seg(&s);
    assert!(matches!(path, RecoverPath::Rom(_)), "{path:?}");
}

/// A silent node whose MCU or link has no ROM entry is for the factory write.
#[test]
fn a_silent_node_without_rom_entry_is_written_directly() {
    let s = sim();
    wipe_seg(&s);
    let topo = topology(&yaml());
    assert_eq!(
        block_on(host(&s).write_path(SEG, &topo, &[])).unwrap(),
        WritePath::Direct
    );
}

/// An answering node takes the normal transfer, confirmed or not.
#[test]
fn an_answering_node_takes_the_normal_transfer_without_a_confirmation() {
    let s = sim();
    let (rel, topo, boot) = (release(), topology(&yaml()), bootcore());
    assert_eq!(
        block_on(host(&s).write_path(SEG, &topo, &roms())).unwrap(),
        WritePath::Transfer
    );
    let assets = RecoverAssets {
        release: &rel,
        topology: &topo,
        pubkey: &key().pk,
        bootcore: Some(&boot),
        stage0: Some(&STAGE0),
        roms: &roms(),
        rom_confirmed: false,
    };
    let (path, _) = block_on(host(&s).recover(SEG, &assets, &mut |_| {})).unwrap();
    assert_eq!(path, RecoverPath::Retransfer);
}

/// A 構成 at the limit: the coordinator and every other node linked to it over I2C.
fn yaml_at_the_limit() -> String {
    let children = dagon_format::topology::MAX_NODES - 1;
    let mut nodes = String::new();
    let mut links = String::new();
    let mut tiers = String::new();
    let mut order = String::new();
    for i in 0..children {
        nodes += &format!(
            "  - id: n{i}\n    mcu: stm32f401re\n    board: nucleo-f401re\n    role: node\n    \
             port: self-boot\n    flash_map: f401-default\n    max_attempts: 3\n    \
             listen_window_ms: 50\n    tag: n{i}-f401\n"
        );
        links += &format!(
            "  - kind: i2c\n    bus: i2c-main\n    ends:\n      - {{ node: hub, port: i2c0 }}\n      \
             - {{ node: n{i}, port: i2c3, addr: {}, node_pins: {{ sda: PB4, scl: PA8 }} }}\n    \
             control: {{ kind: cooperative, rom_entry: stm32-i2c-rom }}\n",
            0x10 + i
        );
        tiers += &format!("  n{i}: [local]\n");
        order += &format!("n{i}, ");
    }
    format!(
        "dagon: 2\nname: limit\nnodes:\n  - id: hub\n    mcu: rp2040\n    \
         board: waveshare-rp2040-touch-lcd-1.28\n    role: coordinator\n    port: self-boot\n    \
         flash_map: rp2040-4m\n    max_attempts: 3\n    listen_window_ms: 0\n    tag: {hub}\n\
         {nodes}buses:\n  - id: i2c-main\n    kind: i2c\n    controller: i2c0\n    sda: 16\n    \
         scl: 17\n    speed_hz: 400000\n    pullups: external\nlinks:\n{links}recovery:\n  \
         hub: [local]\n{tiers}update:\n  order: [{order}hub]\n",
        hub = hub_tag()
    )
}

/// An F401 app as built: the sample's is about 93 KB.
const F401_APP_BYTES: usize = 93 * 1024;

/// `tag`'s app for the F401 at its real size.
fn f401_app(tag: &str, slot: u8, v: Version, fill: u8) -> Vec<u8> {
    let (flags, caps) = image::default_bits(image_kind::APP);
    let spec = ImageSpec {
        image_kind: image_kind::APP,
        port_kind: image::port_kind_of("self-boot").unwrap(),
        mcu_id: image::mcu_id_of("stm32f401re").unwrap(),
        slot: image::slot("stm32f401re", image_kind::APP, slot).unwrap(),
        version: v,
        build_flags: flags,
        release_seq: 1,
        min_bootcore_version: Version::new(1, 0, 0),
        target_tag: target_tag(tag),
        proto_version: 1,
        capabilities: caps,
    };
    sign_image(&spec, &vec![fill; F401_APP_BYTES], &key()).unwrap()
}

/// One release writes every node of a 構成 at the limit, its apps at their
/// real size, each to its other slot and confirmed.
#[test]
fn one_write_reaches_every_node_of_a_topology_at_the_limit() {
    let children = dagon_format::topology::MAX_NODES - 1;
    let yaml = yaml_at_the_limit();
    let (old, new) = (Version::new(1, 0, 0), Version::new(1, 1, 0));
    let tag = |i: usize| format!("n{i}-f401");
    let s = sim();
    {
        let mut hub = s.relay.borrow_mut();
        let now = hub.now_ms();
        for i in 0..children {
            let mut cfg = dagon_sim::f401_config();
            cfg.target_tag = target_tag(&tag(i));
            let mut n = dagon_sim::SimNode::new(
                cfg,
                *key().pk,
                dagon_sim::SimFlash::stm32f401xe(i as u64),
                dagon_sim::Layout::of("stm32f401re"),
            );
            n.i2c_addr = Some(0x10 + i as u8);
            n.provision_core(|m| *key().sk.sign(m, None)).unwrap();
            n.provision(&img("stm32f401re", &tag(i), 0, old, 0x20), 0)
                .unwrap();
            n.reset(now);
            hub.add_i2c(NODE_I2C_PORT, n, false);
        }
    }
    let t = dagon_topology::parse_str(&yaml).unwrap();
    let topo = topology(&yaml);
    let mut images = vec![hub_img(0, new), hub_img(1, new)];
    for i in 0..children {
        images.push(f401_app(&tag(i), 0, new, 0x30));
        images.push(f401_app(&tag(i), 1, new, 0x31));
    }
    let bundle = dagon_sign::release::build(
        dagon_topology::defs::Registry::builtin(),
        &t,
        &topo,
        &images,
        "limit",
        &key(),
    )
    .unwrap()
    .bundle;
    let mut h = host(&s);
    h.local = dagon_host::local_node(dagon_topology::defs::Registry::builtin(), &t, "hub");
    let out = block_on(h.apply(&bundle, &topo, &key().pk, None, &mut |_| {})).unwrap();
    assert_eq!(out.len(), children + 1);
    for r in &out {
        assert!(
            matches!(r.outcome, Outcome::Done(v) if v == new),
            "{}: {:?}",
            r.node,
            r.outcome
        );
    }
    for i in 0..children {
        let st = block_on(h.status(target_of(&t, &format!("n{i}")))).unwrap();
        assert_eq!(
            (st.hello.active_version, st.hello.trial),
            (new, false),
            "n{i}"
        );
    }
}

#[test]
fn rom_session_gives_up_after_three_attempts() {
    let s = sim();
    {
        let mut hub = s.relay.borrow_mut();
        // Sector 5 then stays BUSY for 12.8 s, past its wait.
        hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
            .unwrap()
            .rom
            .sector_erase_ms[5] = 12_800;
    }
    wipe_seg(&s);
    let (rel, topo, boot) = (release(), topology(&yaml()), bootcore());
    let assets = RecoverAssets {
        release: &rel,
        topology: &topo,
        pubkey: &key().pk,
        bootcore: Some(&boot),
        stage0: Some(&STAGE0),
        roms: &roms(),
        rom_confirmed: true,
    };
    let r = block_on(host(&s).recover(SEG, &assets, &mut |_| {}));
    assert!(
        matches!(r, Err(Error::Rom(dagon_host::RomError::Busy))),
        "{r:?}"
    );
    let mut hub = s.relay.borrow_mut();
    assert!(
        !hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap().boot0(),
        "BOOT0 left low"
    );
}

#[test]
fn answering_node_is_recovered_by_a_normal_transfer() {
    let s = sim();
    let (path, v) = recover_seg(&s);
    assert_eq!((path, v), (RecoverPath::Retransfer, Version::new(1, 1, 0)));
    let st = block_on(host(&s).status(seg_at())).unwrap();
    assert_eq!((st.hello.active_version, st.status.active), (v, 1));
}

#[test]
fn rom_path_needs_a_valid_boot_core() {
    let s = sim();
    wipe_seg(&s);
    let (rel, topo) = (release(), topology(&yaml()));
    let mut boot = bootcore();
    boot[600] ^= 1;
    let assets = RecoverAssets {
        release: &rel,
        topology: &topo,
        pubkey: &key().pk,
        bootcore: Some(&boot),
        stage0: Some(&STAGE0),
        roms: &roms(),
        rom_confirmed: true,
    };
    let r = block_on(host(&s).recover(SEG, &assets, &mut |_| {}));
    assert!(matches!(r, Err(Error::Format(_))));
}

const HELLO: u8 = Cmd::Hello as u8;
const XFER_BEGIN: u8 = Cmd::XferBegin as u8;

/// A host whose session with the hub and the seg node is already open, and
/// the fault log cleared.
fn opened(s: &Sim) -> Host<Sim, Sim> {
    let mut h = host(s);
    block_on(h.hello(Target::Local)).unwrap();
    block_on(h.hello(seg_at())).unwrap();
    s.faults.borrow_mut().seen.clear();
    h
}

fn count(s: &Sim, cmd: Cmd) -> usize {
    s.faults
        .borrow()
        .seen
        .iter()
        .filter(|x| x.0 == cmd as u8)
        .count()
}

fn xfer_begin(slot: u8, hdr_len: u16) -> Vec<u8> {
    let mut b = [0u8; 32];
    let n = dagon_proto::payload::XferBegin {
        target: dagon_proto::payload::target::APP,
        slot,
        total_len: hdr_len as u32 + 100,
        hdr_len,
    }
    .encode(&mut b)
    .unwrap();
    b[..n].to_vec()
}

#[test]
fn a_new_session_never_gets_the_previous_sessions_stored_reply() {
    let s = sim();
    // Session A: its first request to the node, refused (bad header length).
    let mut a = host(&s);
    let r = block_on(a.call(seg_at(), Cmd::XferBegin, &xfer_begin(1, 0), REQUEST_MS));
    assert!(matches!(r, Err(Error::Rejected { .. })), "{r:?}");
    drop(a);
    // Session B restarts its seq count. Its first XFER_BEGIN, valid this time,
    // must run on the node, not get A's stored refusal back.
    let mut b = host(&s);
    let r = block_on(b.call(seg_at(), Cmd::XferBegin, &xfer_begin(1, 512), REQUEST_MS));
    assert!(r.is_ok(), "{r:?}");
    let seen = s.faults.borrow().seen.clone();
    let opening = seen.iter().position(|x| x.0 == XFER_BEGIN).unwrap();
    assert!(
        seen[..opening].iter().any(|x| x.0 == HELLO),
        "opening HELLO first"
    );
}

/// A HELLO reply for every PC seq whose body is no HELLO: taken for an
/// answer, it fails the caller's HELLO.
fn stale_hellos() -> Vec<u8> {
    let mut out = Vec::new();
    for seq in 0..=0x7Fu8 {
        let mut f = vec![0u8; dagon_proto::frame_len(1)];
        dagon_proto::finish(&mut f, flags::RESP, seq, Cmd::Hello as u8, 1).unwrap();
        out.extend(f);
    }
    out
}

#[test]
fn replies_of_a_previous_session_still_on_the_link_are_not_taken() {
    let s = sim();
    let mut h = host(&s);
    // They arrive right before the reply to this session's opening HELLO,
    // one of them with its seq.
    s.inject.borrow_mut().extend(stale_hellos());
    let st = block_on(h.status(Target::Local));
    assert!(st.is_ok(), "{st:?}");
    assert_eq!(st.unwrap().hello.active_version, Version::new(1, 0, 0));
}

#[test]
fn what_the_link_held_before_a_reopen_is_not_taken() {
    let s = sim();
    let mut h = host(&s);
    block_on(h.status(Target::Local)).unwrap();
    h.transport.pending.extend(stale_hellos());
    block_on(h.reopen()).unwrap();
    let st = block_on(h.status(Target::Local));
    assert!(st.is_ok(), "{st:?}");
}

#[test]
fn a_session_opens_each_target_once() {
    let s = sim();
    let mut h = host(&s);
    for _ in 0..3 {
        block_on(h.status(seg_at())).unwrap();
    }
    // 1 opening HELLO + 3 × (HELLO + STATUS).
    assert_eq!((count(&s, Cmd::Hello), count(&s, Cmd::Status)), (4, 3));
}

#[test]
fn lost_requests_are_resent_after_300_ms_and_backoff() {
    let s = sim();
    let mut h = opened(&s);
    s.faults.borrow_mut().drop_req.push((HELLO, 2));
    let t0 = s.relay.borrow().now_ms();
    let v = block_on(h.hello(seg_at())).unwrap().active_version;
    assert_eq!(v, Version::new(1, 0, 0));
    let seen = s.faults.borrow().seen.clone();
    assert_eq!(seen, [(HELLO, false), (HELLO, true), (HELLO, true)]);
    // Each lost attempt waits its full answer time: the node's 300 ms plus
    // 300 ms for the hub's RELAY reply. Then 50 and 100 ms backoff.
    let waited = s.relay.borrow().now_ms() - t0;
    let floor = 2 * (REQUEST_MS as u64 * 2) + 50 + 100;
    assert!((floor..floor + 100).contains(&waited), "{waited} ms");
}

#[test]
fn resending_stops_after_three_retries() {
    let s = sim();
    let mut h = opened(&s);
    s.faults.borrow_mut().drop_req.push((HELLO, 10));
    let r = block_on(h.hello(seg_at()));
    assert!(matches!(r, Err(Error::Timeout)), "{r:?}");
    assert_eq!(count(&s, Cmd::Hello), 4);
}

#[test]
fn a_transient_nack_is_resent_and_then_answered() {
    let s = sim();
    let mut h = opened(&s);
    // NRST held low during the next RELAY: the node NACKs, the hub answers
    // E_TIMEOUT; the node is released (and boots) before the resend.
    s.faults.borrow_mut().nack_once = true;
    let v = block_on(h.hello(seg_at())).unwrap().active_version;
    assert_eq!(v, Version::new(1, 0, 0));
    let seen = s.faults.borrow().seen.clone();
    assert_eq!(seen, [(HELLO, false), (HELLO, true)]);
}

#[test]
fn an_absent_node_is_tried_four_times() {
    let s = sim();
    let mut h = opened(&s);
    // The configuration has the seg at 0x43, where nothing answers.
    let t = dagon_topology::parse_str(&yaml().replace("addr: 0x42", "addr: 0x43")).unwrap();
    let r = block_on(h.hello(target_of(&t, "seg")));
    assert!(matches!(r, Err(Error::Relay(dagon_proto::Status::Timeout))));
    let seen = s.faults.borrow().seen.clone();
    assert_eq!(seen.len(), 4, "opening HELLO sent and resent 3 times");
    assert!(seen[1..].iter().all(|&(c, retry)| c == HELLO && retry));
}

#[test]
fn subctl_and_i2c_raw_are_never_resent() {
    let s = sim();
    let mut h = opened(&s);
    s.faults
        .borrow_mut()
        .drop_req
        .extend([(Cmd::SubCtl as u8, 1), (Cmd::I2cRaw as u8, 1)]);
    let r = block_on(h.call(
        Target::Local,
        Cmd::SubCtl,
        &wire(|b| {
            dagon_proto::payload::SubCtl {
                nrst: 0,
                boot0: 0,
                target: None,
            }
            .encode(b)
        }),
        REQUEST_MS,
    ));
    assert!(matches!(r, Err(Error::Timeout)), "{r:?}");
    let raw = [1u8, 0, 1, 0, 0x00];
    let r = block_on(h.call(Target::Local, Cmd::I2cRaw, &raw, REQUEST_MS));
    assert!(matches!(r, Err(Error::Timeout)), "{r:?}");
    assert_eq!((count(&s, Cmd::SubCtl), count(&s, Cmd::I2cRaw)), (1, 1));
}

#[test]
fn conf_run_is_never_resent() {
    let s = sim();
    let mut h = opened(&s);
    block_on(h.hello(seg_at())).unwrap();
    s.faults.borrow_mut().drop_req.push((Cmd::ConfRun as u8, 1));
    let r = block_on(h.call(seg_at(), Cmd::ConfRun, &[1], REQUEST_MS));
    assert!(r.is_err(), "{r:?}");
    assert_eq!(count(&s, Cmd::ConfRun), 1, "a conformance step runs once");
}

/// Flash writes into seg's slot B (0x08040000..0x08060000).
fn slot_b_writes(s: &Sim) -> Vec<(u32, u32)> {
    let mut hub = s.relay.borrow_mut();
    let f = hub.i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR).unwrap().flash();
    f.ops()
        .iter()
        .filter(|o| {
            o.kind == dagon_sim::OpKind::Write && (0x0804_0000..0x0806_0000).contains(&o.addr)
        })
        .map(|o| (o.addr, o.len))
        .collect()
}

fn apply_seg(s: &Sim) -> Vec<NodeOutcome<()>> {
    block_on(host(s).apply(
        &release(),
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |_| {},
    ))
    .unwrap()
}

/// SEG's numbers through one write, with `timings` as the host's.
fn seg_numbers(timings: Vec<(u8, dagon_host::HostTimings)>) -> Vec<u8> {
    let s = sim();
    let mut h = host(&s);
    h.timings = timings;
    let mut numbers = Vec::new();
    block_on(h.apply(
        &release(),
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |e| numbers.push(e.shown),
    ))
    .unwrap();
    numbers
}

/// A node the host has no timings for is counted with the fallback's
/// trial, as if its entry were the fallback.
#[test]
fn a_node_without_timings_counts_the_fallback_trial() {
    use dagon_port::timeout::NodeTimings;
    let missing = seg_numbers(Vec::new());
    let fallback = seg_numbers(vec![(SEG, NodeTimings::FALLBACK)]);
    assert_eq!(missing, fallback);
    // The fallback trial weighs: bytes alone would end the transfer higher.
    let bytes_only = seg_numbers(vec![(
        SEG,
        NodeTimings {
            trial_ms: 1,
            ..NodeTimings::FALLBACK
        },
    )]);
    assert_ne!(missing, bytes_only);
}

#[test]
fn lost_xfer_data_replies_do_not_write_twice() {
    let clean = sim();
    assert!(matches!(apply_seg(&clean)[0].outcome, Outcome::Done(_)));
    let want = slot_b_writes(&clean);

    let s = sim();
    // Every third XFER_DATA reply is lost after the node wrote the chunk.
    s.faults.borrow_mut().drop_resp_every = Some((Cmd::XferData as u8, 3));
    let out = apply_seg(&s);
    assert!(matches!(out[0].outcome, Outcome::Done(_)), "{out:?}");
    let f = s.faults.borrow();
    assert!(f.seen.iter().any(|&(c, r)| c == Cmd::XferData as u8 && r));
    drop(f);
    assert_eq!(
        slot_b_writes(&s),
        want,
        "same flash writes as without faults"
    );
}

#[test]
fn a_lost_confirm_reply_is_resent() {
    let s = sim();
    s.faults.borrow_mut().drop_resp_first = Some(Cmd::Confirm as u8);
    let out = apply_seg(&s);
    assert!(matches!(out[0].outcome, Outcome::Done(_)), "{out:?}");
    let f = s.faults.borrow();
    let confirms: Vec<bool> = f
        .seen
        .iter()
        .filter(|x| x.0 == Cmd::Confirm as u8)
        .map(|x| x.1)
        .collect();
    assert_eq!(confirms, [false, true]);
    drop(f);
    let st = block_on(host(&s).status(seg_at())).unwrap().status;
    assert_eq!((st.active, st.confirmed), (1, 1));
}

#[test]
fn a_lost_reboot_reply_is_not_resent() {
    let s = sim();
    s.faults.borrow_mut().drop_resp_first = Some(Cmd::Reboot as u8);
    let out = apply_seg(&s);
    assert!(matches!(out[0].outcome, Outcome::Done(_)), "{out:?}");
    assert_eq!(count(&s, Cmd::Reboot), 1);
}

/// Simulated ms from REBOOT to CONFIRM on seg while its first four HELLO
/// polls after the reboot are lost (still booting), polling every
/// `spacing` ms.
fn confirm_after_lost_polls(spacing: u32) -> u64 {
    let s = sim();
    let mut h = host(&s);
    h.node_poll_ms = spacing;
    let (faults, hub) = (s.faults.clone(), s.relay.clone());
    let mut at = [0u64; 2];
    let out = block_on(h.apply(
        &release(),
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |e| match e.phase {
            phase::REBOOT => {
                faults.borrow_mut().drop_req.push((HELLO, 4));
                at[0] = hub.borrow().now_ms();
            }
            phase::CONFIRM => at[1] = hub.borrow().now_ms(),
            _ => {}
        },
    ))
    .unwrap();
    assert!(matches!(out[0].outcome, Outcome::Done(_)), "{out:?}");
    at[1] - at[0]
}

#[test]
fn polling_every_300_ms_is_what_keeps_confirm_inside_the_trial() {
    let at_300 = confirm_after_lost_polls(NODE_POLL_MS);
    assert!(at_300 < shortest_trial_ms(), "{at_300} ms");
    let at_500 = confirm_after_lost_polls(500);
    assert!(
        at_500 >= shortest_trial_ms(),
        "{at_500} ms: 500 ms would miss it"
    );
}

#[test]
fn f401_confirm_lands_inside_a_4_s_trial() {
    let s = sim();
    s.relay
        .borrow_mut()
        .i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
        .unwrap()
        .trial_wdt_ms = 4_000;
    let out = block_on(host(&s).apply(
        &release(),
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |_| {},
    ))
    .unwrap();
    assert!(matches!(out[0].outcome, Outcome::Done(_)), "{out:?}");
    s.relay.borrow_mut().advance_ms(20_000);
    let st = block_on(host(&s).status(seg_at())).unwrap().status;
    assert_eq!(
        (st.active, st.confirmed),
        (1, 1),
        "confirmed, not rolled back"
    );
}

#[test]
fn the_uplink_sets_the_frame_size_and_what_a_hub_reboot_does() {
    // A UART adapter: smaller frames, and the link stays while the hub
    // reboots (polled, never reopened). The same update completes.
    let mut s = sim();
    s.max = 512;
    s.reconnect = dagon_host::Reconnect::Stays;
    let mut h = host(&s);
    let out =
        block_on(h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |_| {})).unwrap();
    let v = Version::new(1, 1, 0);
    assert!(
        out.iter()
            .all(|o| matches!(o.outcome, Outcome::Done(x) if x == v)),
        "{out:?}"
    );
    assert!(*s.largest.borrow() <= 512, "{} > 512", s.largest.borrow());
    assert_eq!(*s.reopens.borrow(), 0, "a link that stays is not reopened");
    // USB CDC: full-size frames, reopened after the hub's REBOOT.
    let s = sim();
    let mut h = host(&s);
    block_on(h.apply(&release(), &topology(&yaml()), &key().pk, None, &mut |_| {})).unwrap();
    assert!(*s.largest.borrow() > 512);
    assert!(*s.reopens.borrow() >= 1);
}

/// The ROM maps of the builtin MCU definitions.
fn roms() -> Vec<rom::RomMap> {
    rom::rom_maps(dagon_topology::defs::Registry::builtin())
}

fn rom_addrs() -> Vec<u8> {
    roms().iter().map(|m| m.addr).collect()
}

fn f401_rom() -> rom::RomMap {
    let wire = image::mcu_id_of("stm32f401re").unwrap();
    roms().into_iter().find(|m| m.mcu_id == wire).unwrap()
}

/// A host whose retry notes are counted.
fn noting_host(s: &Sim) -> (Host<Sim, Sim>, Arc<AtomicUsize>) {
    let notes = Arc::new(AtomicUsize::new(0));
    let mut h = host(s);
    let n = notes.clone();
    h.note = Some(Box::new(move |_| {
        n.fetch_add(1, Ordering::Relaxed);
    }));
    (h, notes)
}

/// Applies the release to the F401 only, its trial image behaving as `app`.
fn apply_seg_as(app: TrialApp) -> (Sim, Host<Sim, Sim>, Arc<AtomicUsize>, Vec<NodeOutcome<()>>) {
    let s = sim();
    s.relay
        .borrow_mut()
        .i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
        .unwrap()
        .trial_app = app;
    let (mut h, notes) = noting_host(&s);
    let out = block_on(h.apply(
        &release(),
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |_| {},
    ))
    .unwrap();
    (s, h, notes, out)
}

#[test]
fn confirm_is_sent_again_while_the_self_check_is_not_ready() {
    let (_s, mut h, notes, out) = apply_seg_as(TrialApp::ConfirmsAfter(600));
    assert!(
        matches!(out[0].outcome, Outcome::Done(_)),
        "{:?}",
        out[0].outcome
    );
    assert!(notes.load(Ordering::Relaxed) >= 1, "a retry is noted");
    let st = block_on(h.status(seg_at())).unwrap().status;
    assert_eq!((st.active, st.confirmed), (1, 1));
}

#[test]
fn a_target_that_confirms_at_once_is_not_retried() {
    let (_s, _h, notes, out) = apply_seg_as(TrialApp::Confirms);
    assert!(matches!(out[0].outcome, Outcome::Done(_)));
    assert_eq!(notes.load(Ordering::Relaxed), 0);
}

#[test]
fn a_self_check_that_never_passes_fails_after_the_bounded_retries() {
    let (s, mut h, notes, out) = apply_seg_as(TrialApp::NeverConfirms);
    assert!(matches!(
        out[0].outcome,
        Outcome::Failed(Error::Rejected {
            cmd: Cmd::Confirm,
            status: Status::State
        })
    ));
    assert_eq!(notes.load(Ordering::Relaxed), CONFIRM_RETRY_MS.len());
    // Still rolled back by the trial watchdog.
    for _ in 0..4 {
        s.relay.borrow_mut().advance_ms(10_000);
    }
    let st = block_on(h.status(seg_at())).unwrap().status;
    assert_eq!((st.active, st.slots[1].state), (0, SlotState::Reverted));
}

// Boot core A/B of the hub through a release.

fn hub_core(slot: u8, v: Version) -> Vec<u8> {
    let (flags, caps) = image::default_bits(image_kind::BOOTCORE);
    let spec = ImageSpec {
        image_kind: image_kind::BOOTCORE,
        port_kind: image::port_kind_of("self-boot").unwrap(),
        mcu_id: image::mcu_id_of("rp2040").unwrap(),
        slot: image::slot("rp2040", image_kind::BOOTCORE, slot).unwrap(),
        version: v,
        build_flags: flags,
        release_seq: 1,
        min_bootcore_version: Version::new(0, 0, 0),
        target_tag: target_tag(&hub_tag()),
        proto_version: 1,
        capabilities: caps,
    };
    sign_image(&spec, &[0xC0 + slot; 2000], &key()).unwrap()
}

/// Release 1.1.0 for the hub: app A/B and boot core A/B.
fn hub_core_release() -> Vec<u8> {
    let t = dagon_topology::parse_str(&yaml()).unwrap();
    let v = Version::new(1, 1, 0);
    let images = [hub_img(0, v), hub_img(1, v), hub_core(0, v), hub_core(1, v)];
    dagon_sign::release::build(
        dagon_topology::defs::Registry::builtin(),
        &t,
        &topology(&yaml()),
        &images,
        "r1.1",
        &key(),
    )
    .unwrap()
    .bundle
}

fn apply_hub(s: &Sim) -> Vec<NodeOutcome<()>> {
    let mut h = host(s);
    block_on(h.apply(
        &hub_core_release(),
        &topology(&yaml()),
        &key().pk,
        Some(&[0]),
        &mut |_| {},
    ))
    .unwrap()
}

fn core_status(s: &Sim) -> dagon_proto::payload::StatusResp {
    block_on(host(s).boot_core_status(Target::Local)).unwrap()
}

#[test]
fn a_release_with_hub_boot_cores_writes_the_idle_core_slot_and_the_new_core_takes_over() {
    let s = sim();
    let before = core_status(&s);
    assert_eq!((before.active, before.confirmed), (0, 0));
    assert_eq!(before.slots[0].version, Version::new(1, 0, 0));
    let out = apply_hub(&s);
    let v = Version::new(1, 1, 0);
    assert!(
        matches!(out[0].outcome, Outcome::Done(x) if x == v),
        "{:?}",
        out[0].outcome
    );
    let after = core_status(&s);
    assert_eq!((after.active, after.confirmed), (1, 1));
    assert_eq!(after.slots[1].version, v);
    assert_eq!(after.slots[1].state, SlotState::Confirmed);
    assert_eq!(after.slots[0].state, SlotState::Written);
    let st = block_on(host(&s).status(Target::Local)).unwrap();
    assert_eq!(st.hello.active_version, v, "the app updated after the core");

    // The same release again: the running core is the release's; nothing
    // is written to the boot core slots.
    let again = apply_hub(&s);
    assert!(matches!(again[0].outcome, Outcome::Done(_)));
    let same = core_status(&s);
    assert_eq!(
        (same.confirmed, same.log_generation, same.slots),
        (1, after.log_generation, after.slots)
    );
}

#[test]
fn a_core_that_fails_its_own_check_is_rolled_back_and_the_run_stops() {
    let s = sim();
    s.relay.borrow_mut().node.store().broken_core = Some(Version::new(1, 1, 0));
    let out = apply_hub(&s);
    assert!(
        matches!(
            out[0].outcome,
            Outcome::Failed(Error::BootCoreRolledBack { running, .. })
                if running == Version::new(1, 0, 0)
        ),
        "{:?}",
        out[0].outcome
    );
    let st = core_status(&s);
    assert_eq!((st.active, st.confirmed), (0, 0));
    assert_eq!(st.slots[1].state, SlotState::Reverted);
    assert_eq!(
        st.last_reason,
        dagon_format::statelog::reason::TRIAL_EXHAUSTED
    );
    let hello = block_on(host(&s).status(Target::Local)).unwrap().hello;
    assert_eq!(hello.active_version, Version::new(1, 0, 0), "app untouched");
}

// A hub whose MCU definition gives the boot core one slot: its app writes
// that slot, and stage0 starts the confirmed app when no core may start.

/// Its APP slots and its boot core slot where the RP2040 definition puts
/// them (stage0 checks that an image is linked for its slot), the log and
/// the boot core log after them, in 4 MiB of flash.
fn one_core_layout() -> dagon_sim::Layout {
    let hub = dagon_sim::Layout::of("rp2040");
    let mut cores = hub.cores.unwrap();
    cores.slots = &[(0x1000_8000, 0x2_0000)];
    cores.log.faces = [0x1032_0000, 0x1032_1000];
    dagon_sim::Layout {
        bootcore: (0x1000_0000, 0x8000),
        log: (0x1030_0000, 0x1000),
        slots: &[(0x1004_8000, 0x10_0000), (0x1014_8000, 0x10_0000)],
        cores: Some(cores),
        ..hub
    }
}

/// The hub alone, one boot core slot, its app 1.0.0 in slot A.
fn one_core_sim() -> Sim {
    let flash = dagon_sim::SimFlash::new(
        &[dagon_port::FlashRegion {
            start: 0x1000_0000,
            len: 0x40_0000,
            erase_size: 0x1000,
            write_size: 256,
            erased_value: 0xFF,
        }],
        7,
    );
    let mut hub =
        dagon_sim::SimNode::new(dagon_sim::hub_config(), *key().pk, flash, one_core_layout());
    hub.provision_core(|m| *key().sk.sign(m, None)).unwrap();
    hub.provision(&hub_img(0, Version::new(1, 0, 0)), 0)
        .unwrap();
    sim_of(SimRelay::new(hub))
}

/// The built-in definitions with the RP2040's boot core slot B left out,
/// as a project overrides them.
fn one_core_defs() -> dagon_topology::defs::Registry {
    use dagon_topology::defs::{Registry, Source};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("dagon-host-one-core-{}-{call}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let toml = dir.join("dagon.toml");
    let over = "format = 1
        [[mcu_override.rp2040.slot]]
image = \"bootcore\"
binding = \"b\"
dagon-remove = true
        [[mcu_override.rp2040.slot_layout]]
target = \"bootcore\"
slot = \"b\"
dagon-remove = true
";
    std::fs::write(&toml, over).unwrap();
    let r = Registry::load(&[Source::Project(&toml)]);
    std::fs::remove_dir_all(dir).unwrap();
    r.unwrap()
}

/// A release for the hub: app A/B and the boot core for slot A, each `v`.
fn one_core_release(v: Version) -> Vec<u8> {
    let t = dagon_topology::parse_str(&yaml()).unwrap();
    let images = [hub_img(0, v), hub_img(1, v), hub_core(0, v)];
    dagon_sign::release::build(
        &one_core_defs(),
        &t,
        &topology(&yaml()),
        &images,
        "r",
        &key(),
    )
    .unwrap()
    .bundle
}

fn apply_one_core(s: &Sim, v: Version) -> Outcome<()> {
    let mut h = host(s);
    block_on(h.apply(
        &one_core_release(v),
        &topology(&yaml()),
        &key().pk,
        Some(&[0]),
        &mut |_| {},
    ))
    .unwrap()
    .remove(0)
    .outcome
}

#[test]
fn the_only_boot_core_slot_is_written_and_the_new_core_takes_over() {
    let s = one_core_sim();
    let v = Version::new(1, 1, 0);
    let out = apply_one_core(&s, v);
    assert!(matches!(out, Outcome::Done(x) if x == v), "{out:?}");
    let core = core_status(&s);
    assert_eq!((core.active, core.confirmed), (0, 0));
    assert_eq!(
        (core.slots[0].state, core.slots[0].version),
        (SlotState::Confirmed, v)
    );
    assert_eq!(core.slots[1].state, SlotState::Empty, "no slot B");
}

/// A new core that fails in the only slot leaves no core to start: stage0
/// starts the confirmed app, the run reports that the core did not take
/// over and that none runs, and the next release writes the core again.
#[test]
fn a_failing_core_in_the_only_slot_leaves_the_app_to_write_it_again() {
    let s = one_core_sim();
    let bad = Version::new(1, 1, 0);
    s.relay.borrow_mut().node.store().broken_core = Some(bad);
    let out = apply_one_core(&s, bad);
    assert!(
        matches!(
            out,
            Outcome::Failed(Error::BootCoreRolledBack { expected, running, .. })
                if expected == bad && running == Version::default()
        ),
        "{out:?}"
    );
    let hello = block_on(host(&s).status(Target::Local)).unwrap().hello;
    assert_eq!(
        hello.active_version,
        Version::new(1, 0, 0),
        "the confirmed app runs"
    );
    let good = Version::new(1, 2, 0);
    let out = apply_one_core(&s, good);
    assert!(matches!(out, Outcome::Done(x) if x == good), "{out:?}");
    let core = core_status(&s);
    assert_eq!(
        (core.confirmed, core.slots[0].state, core.slots[0].version),
        (0, SlotState::Confirmed, good)
    );
}

/// The one-core hub with its app 1.1.0 on trial (its self-check refuses
/// CONFIRM), its boot core untouched (the release's core is the one it
/// runs). The host that applied it.
fn one_core_on_trial() -> (Sim, Host<Sim, Sim>) {
    let s = one_core_sim();
    s.relay.borrow_mut().node.trial_app = TrialApp::NeverConfirms;
    let mut h = host(&s);
    let t = dagon_topology::parse_str(&yaml()).unwrap();
    let v = Version::new(1, 1, 0);
    let images = [
        hub_img(0, v),
        hub_img(1, v),
        hub_core(0, Version::new(1, 0, 0)),
    ];
    let rel = dagon_sign::release::build(
        &one_core_defs(),
        &t,
        &topology(&yaml()),
        &images,
        "r",
        &key(),
    )
    .unwrap()
    .bundle;
    let out =
        block_on(h.apply(&rel, &topology(&yaml()), &key().pk, Some(&[0]), &mut |_| {})).unwrap();
    assert!(
        matches!(
            out[0].outcome,
            Outcome::Failed(Error::Rejected {
                cmd: Cmd::Confirm,
                ..
            })
        ),
        "{:?}",
        out[0].outcome
    );
    let hello = block_on(h.hello(Target::Local)).unwrap();
    assert_eq!((hello.active_version, hello.trial), (v, true));
    s.relay.borrow_mut().node.trial_app = TrialApp::Confirms;
    (s, h)
}

/// While the app runs on trial, a new core for the only boot core slot is
/// not written: the run stops before any flash operation with the choice
/// to confirm or roll back the app; a power cut then leaves the node
/// running its core and its app. Once the app is confirmed the core is
/// written and takes over.
#[test]
fn the_only_boot_core_is_not_rewritten_during_an_app_trial() {
    let (s, mut h) = one_core_on_trial();
    let before = core_status(&s);
    s.relay.borrow().node.flash().clear_ops();
    let out = apply_one_core(&s, Version::new(1, 2, 0));
    assert!(
        matches!(out, Outcome::Failed(Error::AppOnTrial { running }) if running == Version::new(1, 1, 0)),
        "{out:?}"
    );
    // Nothing of the hub's flash is written, its boot core slot and log
    // among it.
    let ops = s.relay.borrow().node.flash().ops().to_vec();
    assert!(ops.is_empty(), "{ops:x?}");
    // The power goes and comes back: the hub starts its core and its app.
    {
        let mut hub = s.relay.borrow_mut();
        let now = hub.now_ms();
        hub.node.power_on(now);
    }
    let after = core_status(&s);
    assert_eq!(
        (after.confirmed, after.slots[0]),
        (before.confirmed, before.slots[0])
    );
    block_on(host(&s).status(Target::Local)).expect("the hub answers");

    // Confirmed, the app lets the core be written.
    let r = block_on(h.confirm(Target::Local, true)).unwrap();
    assert!(matches!(r, ConfirmOutcome::Confirmed(_)), "{r:?}");
    let good = Version::new(1, 2, 0);
    let out = apply_one_core(&s, good);
    assert!(matches!(out, Outcome::Done(x) if x == good), "{out:?}");
    let core = core_status(&s);
    assert_eq!(
        (core.slots[0].state, core.slots[0].version),
        (SlotState::Confirmed, good)
    );
}

/// A power cut at every flash operation of a run started while the
/// one-core hub's app is on trial: the hub always comes back on its
/// confirmed core and its app, and once the app is confirmed the core is
/// written.
#[test]
fn a_power_cut_while_the_app_is_on_trial_leaves_the_one_core_hub_recoverable() {
    let ops = {
        let (s, _) = one_core_on_trial();
        s.relay.borrow().node.flash().clear_ops();
        apply_one_core(&s, Version::new(1, 2, 0));
        let n = s.relay.borrow().node.flash().ops().len();
        n
    };
    for i in 0..ops {
        for cut in [
            dagon_sim::CutPoint::During(i),
            dagon_sim::CutPoint::After(i),
        ] {
            let (s, mut h) = one_core_on_trial();
            let before = core_status(&s);
            {
                let hub = s.relay.borrow();
                let mut f = hub.node.flash();
                f.clear_ops();
                f.arm_cut(cut);
            }
            // Cut, the run may end without an outcome.
            let _ = block_on(host(&s).apply(
                &one_core_release(Version::new(1, 2, 0)),
                &topology(&yaml()),
                &key().pk,
                Some(&[0]),
                &mut |_| {},
            ));
            {
                let mut hub = s.relay.borrow_mut();
                let now = hub.now_ms();
                hub.node.power_on(now);
            }
            let after = core_status(&s);
            assert_eq!(
                (after.confirmed, after.slots[0]),
                (before.confirmed, before.slots[0]),
                "{cut:?}"
            );
            let r = block_on(h.confirm(Target::Local, true)).unwrap();
            assert!(matches!(r, ConfirmOutcome::Confirmed(_)), "{cut:?}: {r:?}");
            let good = Version::new(1, 2, 0);
            let out = apply_one_core(&s, good);
            assert!(
                matches!(out, Outcome::Done(x) if x == good),
                "{cut:?}: {out:?}"
            );
        }
    }
}

fn seg_core(slot: u8, v: Version) -> Vec<u8> {
    let (flags, caps) = image::default_bits(image_kind::BOOTCORE);
    let mcu = "stm32f401re";
    let spec = ImageSpec {
        image_kind: image_kind::BOOTCORE,
        port_kind: image::port_kind_of("self-boot").unwrap(),
        mcu_id: image::mcu_id_of(mcu).unwrap(),
        slot: image::slot(mcu, image_kind::BOOTCORE, slot).unwrap(),
        version: v,
        build_flags: flags,
        release_seq: 1,
        min_bootcore_version: Version::new(0, 0, 0),
        target_tag: target_tag("seg-f401-7seg"),
        proto_version: 1,
        capabilities: caps,
    };
    sign_image(&spec, &[0xD0 + slot; 2000], &key()).unwrap()
}

/// The F401 (stage0, boot core A/B) takes a new boot core through a
/// release over the hub's relay, as the hub does.
#[test]
fn the_f401_takes_a_new_boot_core_through_the_release() {
    let s = sim();
    let st = block_on(host(&s).boot_core_status(seg_at())).unwrap();
    assert_eq!((st.active, st.confirmed), (0, 0));
    let t = dagon_topology::parse_str(&yaml()).unwrap();
    let v = Version::new(1, 1, 0);
    let images = [seg_img(0, v), seg_img(1, v), seg_core(0, v), seg_core(1, v)];
    let rel = dagon_sign::release::build(
        dagon_topology::defs::Registry::builtin(),
        &t,
        &topology(&yaml()),
        &images,
        "r1.1",
        &key(),
    )
    .unwrap()
    .bundle;
    // Both images' numbers reach the node, the Console's at every step.
    let mut told: Option<u8> = None;
    let mut core_steps = 0;
    let out = block_on(host(&s).apply(
        &rel,
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |e| {
            if let (phase::TRANSFER, Some(n)) = (e.phase, told) {
                assert_eq!(seg_snapshot(&s).percent, Some(n), "{e:?}");
            }
            told = (e.phase == phase::TRANSFER).then_some(e.shown);
            core_steps += usize::from(e.boot_core && told.is_some());
        },
    ))
    .unwrap();
    assert!(core_steps > 0);
    assert!(
        matches!(out[0].outcome, Outcome::Done(x) if x == v),
        "{:?}",
        out[0].outcome
    );
    let st = block_on(host(&s).boot_core_status(seg_at())).unwrap();
    assert_eq!((st.active, st.confirmed, st.slots[1].version), (1, 1, v));
    assert_eq!(st.slots[0].state, SlotState::Written);
}

/// After the ROM loader's full rewrite the F401 runs boot core A, recorded.
/// A package of `images` for the sample of this file.
fn package(images: &[Vec<u8>]) -> Vec<u8> {
    dagon_sign::release::build(
        dagon_topology::defs::Registry::builtin(),
        &dagon_topology::parse_str(&yaml()).unwrap(),
        &topology(&yaml()),
        images,
        "r",
        &key(),
    )
    .unwrap()
    .bundle
}

fn write_seg(s: &Sim, images: &[Vec<u8>]) -> Vec<Event> {
    let mut events = Vec::new();
    let out = block_on(host(s).apply(
        &package(images),
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |e| events.push(e),
    ))
    .unwrap();
    assert!(matches!(out[0].outcome, Outcome::Done(_)), "{out:?}");
    events
}

#[test]
fn a_boot_loader_only_write_keeps_the_app_to_go_back_to() {
    let s = sim();
    let (v0, v1) = (Version::new(1, 0, 0), Version::new(1, 1, 0));
    let apps = [seg_img(0, v1), seg_img(1, v1)];
    write_seg(&s, &apps);
    let before = block_on(host(&s).status(seg_at())).unwrap().status;
    assert_eq!(before.active, 1);

    let core = [
        apps[0].clone(),
        apps[1].clone(),
        seg_core(0, v1),
        seg_core(1, v1),
    ];
    let events = write_seg(&s, &core);
    // Only the boot core's bytes moved, and the node's one number still ends at 100.
    assert!(
        events
            .iter()
            .all(|e| e.phase != phase::TRANSFER || e.boot_core),
        "{events:?}"
    );
    let last = events.last().unwrap();
    assert!(last.wrote, "the boot core was written");
    assert_eq!(
        (last.phase, last.shown, last.boot_core, last.version),
        (phase::CONFIRM, 100, false, v1)
    );
    assert!(
        events.windows(2).all(|w| w[0].shown <= w[1].shown),
        "{events:?}"
    );
    let after = block_on(host(&s).status(seg_at())).unwrap().status;
    assert_eq!(after.active, before.active, "the app did not move");
    assert_eq!(after.slots[0].version, v0, "the previous version stays");
    assert_eq!(
        block_on(host(&s).boot_core_status(seg_at())).unwrap().slots[1].version,
        v1
    );

    assert_eq!(
        block_on(host(&s).rollback(seg_at(), SEG, SEG_SLOTS, &mut |_| {})).unwrap(),
        v0
    );
}

#[test]
fn nothing_differing_writes_nothing_and_says_the_node_is_on_it() {
    let s = sim();
    let v1 = Version::new(1, 1, 0);
    let apps = [seg_img(0, v1), seg_img(1, v1)];
    write_seg(&s, &apps);
    let before = block_on(host(&s).status(seg_at())).unwrap().status;
    s.faults.borrow_mut().seen.clear();
    let events = write_seg(&s, &apps);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        (events[0].phase, events[0].shown, events[0].wrote),
        (phase::CONFIRM, 100, false)
    );
    // Nothing was confirmed: no display is told so.
    assert_eq!(count(&s, Cmd::Show), 0);
    assert_eq!(block_on(host(&s).status(seg_at())).unwrap().status, before);
}

#[test]
fn a_slot_waiting_for_the_next_boot_is_no_app_to_leave_alone() {
    let s = sim();
    let (x, y) = (Version::new(1, 1, 0), Version::new(1, 2, 0));
    let same = [seg_img(0, x), seg_img(1, x)];
    write_seg(&s, &same);
    let st = block_on(host(&s).status(seg_at())).unwrap().status;
    assert_eq!(st.active, 1);
    // Y goes into the other slot and is set pending; its REBOOT never arrives.
    s.faults.borrow_mut().drop_req.push((Cmd::Reboot as u8, 1));
    let pkg = package(&[seg_img(0, y), seg_img(1, y)]);
    let _ = block_on(host(&s).apply(
        &pkg,
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |_| {},
    ));
    let st = block_on(host(&s).status(seg_at())).unwrap().status;
    assert_eq!(st.active, 1, "still on X");
    assert_eq!(st.slots[0].state, SlotState::Pending, "{st:?}");

    // X again: not called the same, or Y would boot at the next reset.
    let events = write_seg(&s, &same);
    assert!(
        events.iter().any(|e| e.phase == phase::TRANSFER),
        "{events:?}"
    );
    let st = block_on(host(&s).status(seg_at())).unwrap().status;
    assert_eq!(st.slots[usize::from(st.active)].version, x);
    assert!(
        !st.slots
            .iter()
            .any(|x| matches!(x.state, SlotState::Pending | SlotState::Trying)),
        "{st:?}"
    );
}

#[test]
fn a_same_version_rebuild_with_another_digest_is_written() {
    let s = sim();
    let v1 = Version::new(1, 1, 0);
    write_seg(&s, &[seg_img(0, v1), seg_img(1, v1)]);
    let before = block_on(host(&s).status(seg_at())).unwrap().status;
    let rebuilt = |slot| img("stm32f401re", "seg-f401-7seg", slot, v1, 0x77 + slot);
    let events = write_seg(&s, &[rebuilt(0), rebuilt(1)]);
    assert!(events
        .iter()
        .any(|e| e.phase == phase::TRANSFER && !e.boot_core));
    let after = block_on(host(&s).status(seg_at())).unwrap().status;
    assert_ne!(after.active, before.active);
    assert_ne!(
        after.slots[usize::from(after.active)].digest16,
        before.slots[usize::from(before.active)].digest16
    );
}

#[test]
fn a_recovery_rewrites_the_same_app_when_asked() {
    let s = sim();
    let v1 = Version::new(1, 1, 0);
    let apps = package(&[seg_img(0, v1), seg_img(1, v1)]);
    block_on(host(&s).apply(
        &apps,
        &topology(&yaml()),
        &key().pk,
        Some(&[SEG]),
        &mut |_| {},
    ))
    .unwrap();
    let before = block_on(host(&s).status(seg_at())).unwrap().status;
    let topo = topology(&yaml());
    let assets = RecoverAssets {
        release: &apps,
        topology: &topo,
        pubkey: &key().pk,
        bootcore: None,
        stage0: None,
        roms: &[],
        rom_confirmed: false,
    };
    let (path, v) = block_on(host(&s).recover(SEG, &assets, &mut |_| {})).unwrap();
    assert_eq!((path, v), (RecoverPath::Retransfer, v1));
    assert_ne!(
        block_on(host(&s).status(seg_at())).unwrap().status.active,
        before.active
    );
}

#[test]
fn the_rom_path_leaves_boot_core_a_recorded() {
    let s = sim();
    wipe_seg(&s);
    recover_seg(&s);
    let st = block_on(host(&s).boot_core_status(seg_at())).unwrap();
    assert_eq!((st.active, st.confirmed), (0, 0));
    assert_eq!(st.slots[0].state, SlotState::Confirmed);
}

/// A power cut at every flash operation of the hub's boot core and app
/// update: after power returns the hub starts a boot core and an app, and
/// the boot core log holds one confirmed core and no open trial.
#[test]
fn a_power_cut_at_every_hub_flash_step_leaves_a_bootable_hub() {
    let ops = {
        let s = sim();
        s.relay.borrow().node.flash().clear_ops();
        apply_hub(&s);
        let n = s.relay.borrow().node.flash().ops().len();
        n
    };
    assert!(ops > 8, "{ops}");
    for i in 0..ops {
        for cut in [
            dagon_sim::CutPoint::During(i),
            dagon_sim::CutPoint::After(i),
        ] {
            let s = sim();
            {
                let hub = s.relay.borrow();
                let mut f = hub.node.flash();
                f.clear_ops();
                f.arm_cut(cut);
            }
            let _ = block_on(host(&s).apply(
                &hub_core_release(),
                &topology(&yaml()),
                &key().pk,
                Some(&[0]),
                &mut |_| {},
            ));
            {
                let mut hub = s.relay.borrow_mut();
                let now = hub.now_ms();
                let off = !hub.node.flash().is_powered();
                if off {
                    hub.node.power_on(now);
                }
            }
            let st = core_status(&s);
            assert!(st.confirmed < 2, "{cut:?}: no confirmed core");
            assert_eq!(st.active, st.confirmed, "{cut:?}");
            assert!(
                !st.slots
                    .iter()
                    .any(|x| matches!(x.state, SlotState::Pending | SlotState::Trying)),
                "{cut:?}: open trial {st:?}"
            );
            block_on(host(&s).status(Target::Local))
                .unwrap_or_else(|e| panic!("{cut:?}: hub silent: {e:?}"));
        }
    }
}

/// The request payload `enc` writes.
#[allow(dead_code)]
fn wire(enc: impl FnOnce(&mut [u8]) -> Result<usize, dagon_proto::FrameError>) -> Vec<u8> {
    let mut b = vec![0u8; 1100];
    let n = enc(&mut b).unwrap();
    b.truncate(n);
    b
}

// Compatibility constraints after a node stayed off the release's version.

/// Applies release 1.1.0 built for the sim topology plus `constraints`,
/// with the hub's images tampered (the hub refuses them), the host-side
/// checks off. The seg is written first and confirms.
fn apply_with_a_refused_hub(constraints: &str) -> (Host<Sim, Sim>, Vec<NodeOutcome<()>>) {
    refused_hub(constraints, Faults::default())
}

/// [`apply_with_a_refused_hub`] over a link with `faults`.
fn refused_hub(constraints: &str, faults: Faults) -> (Host<Sim, Sim>, Vec<NodeOutcome<()>>) {
    use dagon_format::bundle::{dest, BundleView};
    let yaml = format!("{}{constraints}", yaml());
    let t = dagon_topology::parse_str(&yaml).unwrap();
    let v = Version::new(1, 1, 0);
    let images = [seg_img(0, v), seg_img(1, v), hub_img(0, v), hub_img(1, v)];
    let reg = dagon_topology::defs::Registry::builtin();
    let mut b = dagon_sign::release::build(reg, &t, &topology(&yaml), &images, "r1.1", &key())
        .unwrap()
        .bundle;
    let hub_items: Vec<usize> = {
        let view = BundleView::parse(&b).unwrap();
        (0..view.item_count())
            .map(|i| view.item(i))
            .filter(|it| it.dest != dest::SUB_STORE)
            .map(|it| it.offset as usize)
            .collect()
    };
    for off in hub_items {
        b[off + 0x18] ^= 1;
    }
    let s = sim();
    *s.faults.borrow_mut() = faults;
    let mut h = host(&s);
    let out = block_on(h.apply_unverified(&b, &topology(&yaml), None, &mut |_| {})).unwrap();
    *s.faults.borrow_mut() = Faults::default();
    (h, out)
}

#[test]
fn a_node_in_lockstep_with_one_that_stayed_goes_back_to_its_version() {
    let (mut h, out) = apply_with_a_refused_hub("constraints:\n  - lockstep: [hub, seg]\n");
    let old = Version::new(1, 0, 0);
    assert!(
        matches!(out[0].outcome, Outcome::Realigned(v) if v == old),
        "{out:?}"
    );
    assert!(matches!(out[1].outcome, Outcome::Failed(_)), "{out:?}");
    let st = block_on(h.status(seg_at())).unwrap();
    assert_eq!(
        (st.hello.active_version, st.hello.trial, st.status.confirmed),
        (old, false, 0),
        "the seg runs its earlier version, confirmed"
    );
    assert_eq!(
        block_on(h.status(Target::Local))
            .unwrap()
            .hello
            .active_version,
        old
    );
}

#[test]
fn a_node_no_constraint_ties_to_the_one_that_stayed_keeps_the_new_version() {
    let new = Version::new(1, 1, 0);
    for constraints in [
        "",
        "constraints:\n  - requires: { node: hub, needs: seg, min: 1.1.0 }\n",
    ] {
        let (mut h, out) = apply_with_a_refused_hub(constraints);
        assert!(
            matches!(out[0].outcome, Outcome::Done(v) if v == new),
            "{constraints}: {out:?}"
        );
        assert!(matches!(out[1].outcome, Outcome::Failed(_)), "{out:?}");
        let st = block_on(h.status(seg_at())).unwrap();
        assert_eq!(st.hello.active_version, new);
    }
}

#[test]
fn a_node_that_needs_the_one_that_stayed_goes_back() {
    let (_h, out) = apply_with_a_refused_hub(
        "constraints:\n  - requires: { node: seg, needs: hub, min: 1.1.0 }\n",
    );
    assert!(
        matches!(out[0].outcome, Outcome::Realigned(v) if v == Version::new(1, 0, 0)),
        "{out:?}"
    );
}

const LOCKSTEP: &str = "constraints:\n  - lockstep: [hub, seg]\n";

/// The seg confirmed the new version but no CONFIRM reply reached the host:
/// it failed for the host, and the hub was not started. It goes back as a
/// node that is done would, and keeps its failure as its result.
#[test]
fn a_failed_node_that_confirmed_the_new_version_goes_back_too() {
    let faults = Faults {
        drop_resp_every: Some((Cmd::Confirm as u8, 1)),
        ..Default::default()
    };
    let (mut h, out) = refused_hub(LOCKSTEP, faults);
    assert!(matches!(out[0].outcome, Outcome::Failed(_)), "{out:?}");
    assert!(matches!(out[1].outcome, Outcome::NotStarted), "{out:?}");
    let st = block_on(h.status(seg_at())).unwrap();
    assert_eq!(
        (st.hello.active_version, st.hello.trial, st.status.confirmed),
        (Version::new(1, 0, 0), false, 0)
    );
}

/// The seg goes back, but the replies to that CONFIRM are lost: the host
/// reads what the seg runs and reports that, not the version it left.
#[test]
fn a_node_whose_way_back_lost_its_replies_is_reported_as_it_runs() {
    let faults = Faults {
        drop_resp_after: Some((Cmd::Confirm as u8, 1)),
        ..Default::default()
    };
    let (_h, out) = refused_hub(LOCKSTEP, faults);
    assert!(
        matches!(out[0].outcome, Outcome::Realigned(v) if v == Version::new(1, 0, 0)),
        "{out:?}"
    );
}

/// The seg goes back, but no CONFIRM of that reaches it: it stays on trial,
/// so no version of it is settled and the result is a failure.
#[test]
fn a_node_left_on_trial_on_its_way_back_is_a_failure() {
    let faults = Faults {
        drop_req_after: Some((Cmd::Confirm as u8, 1)),
        ..Default::default()
    };
    let (mut h, out) = refused_hub(LOCKSTEP, faults);
    assert!(matches!(out[0].outcome, Outcome::Failed(_)), "{out:?}");
    assert!(block_on(h.status(seg_at())).unwrap().hello.trial);
}

/// The hub's STATUS replies are lost, so the host sends it nothing and has
/// no state of it from its turn. It still answers HELLO on its earlier
/// version: the seg goes back to stay in lockstep with it.
#[test]
fn a_node_whose_state_could_not_be_read_still_counts_for_a_constraint() {
    let faults = Faults {
        drop_local_resp: Some(Cmd::Status as u8),
        ..Default::default()
    };
    let (_h, out) = refused_hub(LOCKSTEP, faults);
    assert!(
        matches!(out[0].outcome, Outcome::Realigned(v) if v == Version::new(1, 0, 0)),
        "{out:?}"
    );
    assert!(matches!(out[1].outcome, Outcome::Failed(_)), "{out:?}");
}

/// The hub already runs 1.1.0 on trial over its confirmed 1.0.0 when the
/// release is applied: the seg takes 1.1.0, the hub fails. The hub keeps
/// 1.0.0 unless its trial is confirmed, so the seg goes back to stay in
/// lockstep with it.
#[test]
fn a_node_already_on_trial_counts_as_on_its_confirmed_version() {
    let yaml = format!("{}{LOCKSTEP}", yaml());
    let t = dagon_topology::parse_str(&yaml).unwrap();
    let v = Version::new(1, 1, 0);
    let images = [seg_img(0, v), seg_img(1, v), hub_img(0, v), hub_img(1, v)];
    let reg = dagon_topology::defs::Registry::builtin();
    let b = dagon_sign::release::build(reg, &t, &topology(&yaml), &images, "r1.1", &key())
        .unwrap()
        .bundle;
    let s = sim();
    s.relay.borrow_mut().node.trial_app = TrialApp::NeverConfirms;
    let mut h = host(&s);
    let hub_only =
        block_on(h.apply(&b, &topology(&yaml), &key().pk, Some(&[0]), &mut |_| {})).unwrap();
    assert!(matches!(hub_only[0].outcome, Outcome::Failed(_)));
    let hello = block_on(h.hello(Target::Local)).unwrap();
    assert_eq!((hello.active_version, hello.trial), (v, true));

    let out = block_on(h.apply(&b, &topology(&yaml), &key().pk, None, &mut |_| {})).unwrap();
    assert!(
        matches!(out[0].outcome, Outcome::Realigned(v) if v == Version::new(1, 0, 0)),
        "{out:?}"
    );
    assert!(matches!(out[1].outcome, Outcome::Failed(_)), "{out:?}");
}
