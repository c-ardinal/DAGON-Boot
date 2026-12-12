//! The agent over the DAGON wire against an in-memory slot store: what it
//! answers, what it writes, and the events and decisions on the way.

use dagon_port::{SlotStore, StoreError};
use std::cell::RefCell;
use std::rc::Rc;

use dagon_agent::snapshot::{AppSnapshot, Phase};
use dagon_agent::{image, requests, session, Agent, Config, Transition};
use dagon_ed25519::Ed25519Compact;
use dagon_events::{
    compose, Accept, Bounds, Composed, Ctx, Delay, Event, Extension, Health, Layer, Nop, Published,
    Reader, RebootRequest, TrialInfo, UpdateOffer, Watchdog,
};
use dagon_format::header::*;
use dagon_format::{key_id, sha256, Version};
use dagon_port::timeout::{EraseLayout, EraseOp, EraseRegion, HeaderPlace, Plan, SlotLayout};
use dagon_proto::payload::*;
use dagon_proto::{flags, max_payload, split_status, Cmd, Frame, Status};
use ed25519_compact::{KeyPair, Seed};

/// RFC 8032 section 7.1 TEST 1 key (public test data).
const SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];
const TAG: [u8; 16] = target_tag("seg-f401-7seg");
const CAP: usize = 4096;
/// Watchdog periods of the test layer: a reboot delay is capped at 2000 ms.
const WATCHDOG: Watchdog = Watchdog::new(4000, 8000);

fn keypair() -> KeyPair {
    KeyPair::from_seed(Seed::new(SEED))
}

fn image(slot: u8, body: &[u8]) -> Vec<u8> {
    let kp = keypair();
    let mut h = ImageHeader {
        image_kind: image_kind::APP,
        port_kind: port_kind::SELF_BOOT,
        mcu_id: McuId::of_name("stm32f401re"),
        slot_binding: slot,
        placement: placement::INLINE,
        load_addr: 0x0802_0200,
        payload_size: body.len() as u32,
        version: Version::new(1, 1, 0),
        build_flags: build_flags::TEST_KEY,
        release_seq: 1,
        min_bootcore_version: Version::new(1, 0, 0),
        payload_sha256: sha256(body),
        key_id: key_id(&kp.pk),
        target_tag: TAG,
        proto_version: 1,
        capabilities: capabilities::CONFIRM_BY_HUB,
        signature: [0; 64],
    };
    let msg = [SIGN_DOMAIN, &h.to_bytes()[..SIGNED_LEN]].concat();
    h.signature = *kp.sk.sign(msg, None);
    [&h.to_bytes()[..], body].concat()
}

struct Mem {
    status: StatusResp,
    bodies: [Vec<u8>; 2],
    headers: [[u8; HEADER_SIZE]; 2],
    erases: usize,
    writes: usize,
    pending: Option<u8>,
    confirms: usize,
    /// Header bytes flipped on read-back (a flash fault).
    bad_readback: bool,
    /// The erase layout the store reports, and the planned erases it got.
    layout: Option<EraseLayout>,
    planned: Vec<EraseOp>,
}

impl Mem {
    /// Running confirmed from A; B empty.
    fn new() -> Self {
        let mut status = StatusResp {
            active: 0,
            confirmed: 0,
            ..Default::default()
        };
        status.slots[0].state = SlotState::Confirmed;
        status.slots[0].version = Version::new(1, 0, 0);
        status.slots[2].state = SlotState::Empty;
        Mem {
            status,
            bodies: [vec![0xFF; CAP], vec![0xFF; CAP]],
            headers: [[0xFF; HEADER_SIZE]; 2],
            erases: 0,
            writes: 0,
            pending: None,
            confirms: 0,
            bad_readback: false,
            layout: None,
            planned: Vec::new(),
        }
    }
}

impl SlotStore for Mem {
    type Transition = Transition;

    fn status(&mut self) -> StatusResp {
        self.status
    }
    fn capacity(&self, target: u8, _slot: u8) -> u32 {
        if target == target::APP {
            CAP as u32
        } else {
            0
        }
    }
    fn erase(&mut self, _t: u8, slot: u8, len: u32, _: &Transition) -> Result<(), StoreError> {
        self.erases += 1;
        self.bodies[slot as usize][..len as usize].fill(0xFF);
        self.headers[slot as usize] = [0xFF; HEADER_SIZE];
        self.status.slots[slot as usize].state = SlotState::Empty;
        Ok(())
    }
    fn erase_layout(&self) -> Option<EraseLayout> {
        self.layout
    }
    fn erase_planned(
        &mut self,
        t: u8,
        slot: u8,
        len: u32,
        plan: Plan<'_>,
        tr: &Transition,
    ) -> Result<(), StoreError> {
        self.planned.extend(plan);
        self.erase(t, slot, len, tr)
    }
    fn write(
        &mut self,
        _t: u8,
        slot: u8,
        off: u32,
        data: &[u8],
        _: &Transition,
    ) -> Result<(), StoreError> {
        self.writes += 1;
        self.bodies[slot as usize][off as usize..][..data.len()].copy_from_slice(data);
        Ok(())
    }
    fn read(&mut self, _t: u8, slot: u8, off: u32, buf: &mut [u8]) -> Result<(), StoreError> {
        let src = self.bodies[slot as usize].get(off as usize..off as usize + buf.len());
        buf.copy_from_slice(src.ok_or(StoreError::Range)?);
        Ok(())
    }
    fn write_header(
        &mut self,
        slot: u8,
        h: &[u8; HEADER_SIZE],
        _: &Transition,
    ) -> Result<(), StoreError> {
        self.headers[slot as usize] = *h;
        let info = &mut self.status.slots[slot as usize];
        info.state = SlotState::Written;
        info.version = ImageHeader::parse(h).map_or(Version::default(), |h| h.version);
        Ok(())
    }
    fn read_header(&mut self, slot: u8, out: &mut [u8; HEADER_SIZE]) -> Result<(), StoreError> {
        *out = self.headers[slot as usize];
        if self.bad_readback {
            out[100] ^= 1;
        }
        Ok(())
    }
    fn set_pending(
        &mut self,
        slot: u8,
        _h: &[u8; HEADER_SIZE],
        _: &Transition,
    ) -> Result<(), StoreError> {
        // The log names one pending slot: the one before is an image again,
        // or the confirmed one again.
        let st = &mut self.status;
        for (i, info) in st.slots[..2].iter_mut().enumerate() {
            if i != slot as usize && matches!(info.state, SlotState::Pending | SlotState::Trying) {
                info.state = if i == st.confirmed as usize {
                    SlotState::Confirmed
                } else {
                    SlotState::Written
                };
                if i == st.active as usize {
                    st.active = st.confirmed;
                }
            }
        }
        self.pending = Some(slot);
        st.slots[slot as usize].state = SlotState::Pending;
        Ok(())
    }
    fn confirm(
        &mut self,
        slot: u8,
        _h: &[u8; HEADER_SIZE],
        _: &Transition,
    ) -> Result<(), StoreError> {
        self.confirms += 1;
        let old = self.status.confirmed;
        if old != slot && (old as usize) < 2 {
            self.status.slots[old as usize].state = SlotState::Written;
        }
        self.status.slots[slot as usize].state = SlotState::Confirmed;
        self.status.confirmed = slot;
        Ok(())
    }
}

/// What the test extension saw: every event kind (`replay:` when
/// replayed), and the decision arguments.
#[derive(Default)]
struct Seen {
    events: Vec<String>,
    offers: Vec<UpdateOffer>,
    trials: Vec<TrialInfo>,
    /// `rolled_back` payloads: from, to, reason, version.
    rollbacks: Vec<(u8, u8, u8, Version)>,
}

/// A user extension recording what it sees and answering as told.
#[derive(Default, Clone)]
struct Probe {
    seen: Rc<RefCell<Seen>>,
    refuse_update: bool,
    health: Option<Health>,
    delay: Option<Delay>,
}

impl Extension for Probe {
    fn id(&self) -> &'static str {
        "probe"
    }
    fn on_event(&mut self, e: &Event<'_>, _: &Ctx<'_>) {
        let k = if e.is_replayed() {
            format!("replay:{}", kind_name(e))
        } else {
            kind_name(e).to_string()
        };
        let mut seen = self.seen.borrow_mut();
        seen.events.push(k);
        if let Some(r) = e.get::<image::RolledBack>() {
            seen.rollbacks.push((r.from, r.to, r.reason, r.version));
        }
    }
    fn accept_update(&mut self, o: &UpdateOffer, _: &Ctx<'_>) -> Option<Accept> {
        self.seen.borrow_mut().offers.push(*o);
        self.refuse_update.then_some(Accept::No)
    }
    fn allow_reboot_now(&mut self, _: &RebootRequest, _: &Ctx<'_>) -> Option<Delay> {
        self.delay
    }
    fn self_check(&mut self, t: &TrialInfo, _: &Ctx<'_>) -> Option<Health> {
        self.seen.borrow_mut().trials.push(*t);
        self.health
    }
}

type Chain = Composed<&'static Published<AppSnapshot, 32>, Nop, Probe, fn() -> u64>;

fn now() -> u64 {
    0
}

fn chain(probe: Probe) -> Chain {
    let events: &'static mut Published<AppSnapshot, 32> = Box::leak(Box::new(Published::new()));
    compose(
        Layer::App,
        events,
        Nop,
        probe,
        Bounds::new(now as fn() -> u64, WATCHDOG),
    )
}

fn config() -> Config {
    Config {
        mcu_id: McuId::of_name("stm32f401re"),
        port_kind: port_kind::SELF_BOOT,
        target_tag: TAG,
        role: role::NODE,
        mode: mode::APP,
        max_payload: max_payload::I2C as u16,
        trial_attempts: 3,
    }
}

fn verifier() -> Ed25519Compact {
    Ed25519Compact::new(*keypair().pk)
}

struct Node {
    /// The slot store, shared with the bench (it plays the boot core).
    mem: &'static RefCell<Mem>,
    agent: Agent<&'static RefCell<Mem>, Chain, Ed25519Compact>,
    /// The agent's published snapshot.
    events: Reader<AppSnapshot, 32>,
    probe: Probe,
    seq: u8,
}

impl Node {
    fn new(probe: Probe) -> Self {
        Self::with(Mem::new(), probe)
    }

    fn with(mem: Mem, probe: Probe) -> Self {
        let mem: &'static RefCell<Mem> = Box::leak(Box::new(RefCell::new(mem)));
        let c = chain(probe.clone());
        let events = c.reader();
        Node {
            mem,
            agent: Agent::new(config(), verifier(), mem, c),
            events,
            probe,
            seq: 0,
        }
    }

    /// A reset: the store as `boot` leaves it, a fresh agent over it.
    fn reset(&mut self, boot: impl FnOnce(&mut Mem)) {
        boot(&mut self.mem.borrow_mut());
        self.probe.seen.borrow_mut().events.clear();
        let c = chain(self.probe.clone());
        self.events = c.reader();
        self.agent = Agent::new(config(), verifier(), self.mem, c);
    }

    /// The published snapshot's phase.
    fn phase(&self) -> Phase {
        self.events.latest().expect("published").state.phase
    }

    fn events(&self) -> Vec<String> {
        std::mem::take(&mut self.probe.seen.borrow_mut().events)
    }

    /// Sends one request with a fresh seq; returns status, body, reboot flag.
    fn call(&mut self, cmd: Cmd, payload: &[u8]) -> (Status, Vec<u8>, bool) {
        self.seq = self.seq.wrapping_add(1);
        self.call_seq(self.seq, cmd, payload)
    }

    fn call_seq(&mut self, seq: u8, cmd: Cmd, payload: &[u8]) -> (Status, Vec<u8>, bool) {
        let mut buf = vec![0u8; 300];
        let n = Frame {
            flags: 0,
            seq,
            cmd: cmd as u8,
            payload,
        }
        .encode(&mut buf)
        .unwrap();
        let reply = self.agent.handle(&buf[..n]).expect("reply");
        let (f, _) = Frame::decode(reply.frame, 300).unwrap();
        assert_eq!((f.seq, f.cmd, f.flags), (seq, cmd as u8, flags::RESP));
        let (st, body) = split_status(f.payload).unwrap();
        let body = bulk_of(f.cmd, st, body);
        (st, body.to_vec(), reply.reboot)
    }

    fn enc<T>(
        v: T,
        f: impl Fn(&T, &mut [u8]) -> Result<usize, dagon_proto::FrameError>,
    ) -> Vec<u8> {
        let mut b = vec![0u8; 300];
        let n = f(&v, &mut b).unwrap();
        b.truncate(n);
        b
    }

    /// Full XFER of `img` to `slot`; returns the first non-OK status (or OK).
    fn transfer(&mut self, slot: u8, img: &[u8]) -> Status {
        let begin = XferBegin {
            target: target::APP,
            slot,
            total_len: img.len() as u32,
            hdr_len: 512,
        };
        let st = self
            .call(Cmd::XferBegin, &Self::enc(begin, XferBegin::encode))
            .0;
        if st != Status::Ok {
            return st;
        }
        let (hdr, body) = img.split_at(HEADER_SIZE);
        for (cmd, part) in [(Cmd::XferHdr, hdr), (Cmd::XferData, body)] {
            for (i, chunk) in part.chunks(251).enumerate() {
                let c = XferChunk {
                    offset: (i * 251) as u32,
                    data: chunk,
                };
                let (st, b, _) = self.call(cmd, &Self::enc(c, XferChunk::encode));
                if st != Status::Ok {
                    return st;
                }
                assert_eq!(
                    parse_next_offset(&b).unwrap() as usize,
                    i * 251 + chunk.len()
                );
            }
        }
        let (st, digest, _) = self.call(Cmd::XferEnd, &[]);
        if st == Status::Ok {
            assert_eq!(parse_digest(&digest).unwrap(), sha256(body));
        }
        st
    }

    fn store(&mut self) -> std::cell::RefMut<'static, Mem> {
        self.mem.borrow_mut()
    }
}

const REGIONS: [EraseRegion; 1] = [EraseRegion {
    start: 0x1000_0000,
    len: 0x1_0000,
    unit: 0x400,
    unit_max_ms: 50,
}];
const SLOT_B: [SlotLayout; 1] = [SlotLayout {
    target: target::APP,
    slot: 1,
    start: 0x1000_8000,
    capacity: CAP as u32,
    header: HeaderPlace::Inline,
}];

/// A store with an erase layout gets exactly the plan a host waits for,
/// and a slot its layout has no plan for is refused.
#[test]
fn a_store_with_an_erase_layout_erases_the_shared_plan() {
    let layout: EraseLayout = EraseLayout {
        regions: &REGIONS,
        slots: &SLOT_B,
    };
    let mut mem = Mem::new();
    mem.layout = Some(layout);
    let mut n = Node::with(mem, Probe::default());
    let body = body();
    assert_eq!(n.transfer(1, &image(1, &body)), Status::Ok);
    let want: Vec<EraseOp> = layout
        .plan(target::APP, 1, 512, body.len() as u32)
        .unwrap()
        .collect();
    // 512 + 1000 bytes: two 1 KiB units from the slot start.
    assert_eq!(want.len(), 2);
    assert_eq!(n.store().planned, want);
    // Slot A has no layout: nothing is erased.
    let mut mem = Mem::new();
    b_on_trial(&mut mem);
    mem.status.slots[0].state = SlotState::Written;
    mem.status.confirmed = 1;
    mem.layout = Some(layout);
    let mut n = Node::with(mem, Probe::default());
    assert_eq!(n.transfer(0, &image(0, &body)), Status::Unsupported);
    let m = n.store();
    assert_eq!((m.erases, m.planned.len()), (0, 0));
}

fn body() -> Vec<u8> {
    (0..1000u32).map(|i| (i * 13) as u8).collect()
}

/// After the boot core starts B on trial.
fn b_on_trial(m: &mut Mem) {
    m.status.active = 1;
    m.status.attempts = 1;
    m.status.slots[1] = SlotInfo {
        state: SlotState::Trying,
        version: Version::new(1, 1, 0),
        digest16: [0; 16],
    };
}

fn dedup(events: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in events {
        if out.last() != Some(&e) {
            out.push(e);
        }
    }
    out
}

#[test]
fn update_set_pending_reboot_confirm() {
    let mut n = Node::new(Probe::default());
    assert_eq!(n.events(), ["starting", "store_opened"]);
    let img = image(1, &body());
    assert_eq!(n.transfer(1, &img), Status::Ok);
    assert_eq!(
        n.store().headers[1][..],
        img[..HEADER_SIZE],
        "header written last"
    );
    assert_eq!(
        dedup(n.events()),
        [
            "update_offered",
            "header_received",
            "header_verified",
            "transfer_started",
            "body_opened",
            "transfer_progress",
            "verify_started",
            "verify_ok",
            "written",
        ]
    );
    assert_eq!(n.agent.images().state(1), Some(image::State::Written));

    assert_eq!(
        n.call(
            Cmd::SetPending,
            &wire(|b| dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 1
            }
            .encode(b))
        )
        .0,
        Status::Ok
    );
    assert_eq!(n.store().pending, Some(1));
    let (st, _, reboot) = n.call(
        Cmd::Reboot,
        &wire(|b| dagon_proto::payload::encode_reboot(reboot_mode::NORMAL, b)),
    );
    assert_eq!((st, reboot), (Status::Ok, true));
    assert_eq!(n.events(), ["pending_set", "reboot_requested"]);

    n.reset(b_on_trial);
    assert_eq!(
        n.events(),
        ["starting", "store_opened", "replay:trial_started"]
    );
    assert!(n.agent.images().on_trial());
    let hello = Node::enc(
        HelloReq {
            proto_ver: 1,
            max_payload: 1088,
        },
        HelloReq::encode,
    );
    let (st, body, _) = n.call(Cmd::Hello, &hello);
    let h = HelloResp::parse(&body).unwrap();
    assert_eq!(
        (st, h.active_version, h.trial),
        (Status::Ok, Version::new(1, 1, 0), true)
    );

    assert_eq!(
        n.call(
            Cmd::Confirm,
            &wire(|b| dagon_proto::payload::encode_confirm(target::APP, b))
        )
        .0,
        Status::Ok
    );
    assert_eq!(
        n.call(
            Cmd::Confirm,
            &wire(|b| dagon_proto::payload::encode_confirm(target::APP, b))
        )
        .0,
        Status::Ok,
        "repeat is OK"
    );
    assert_eq!(n.store().confirms, 1, "repeat writes nothing");
    assert_eq!(
        n.events(),
        ["hello", "self_check", "confirmed", "demoted"],
        "the old confirmed slot is demoted"
    );
    let t = n.probe.seen.borrow().trials[0];
    assert_eq!(
        (t.slot, t.version, t.attempt, t.max),
        (1, Version::new(1, 1, 0), 1, config().trial_attempts),
        "the boot core's attempt limit comes from the configuration"
    );
    let (_, body, _) = n.call(Cmd::Status, &[]);
    assert_eq!(StatusResp::parse(&body).unwrap().confirmed, 1);
    assert_eq!(n.agent.images().state(0), Some(image::State::Written));
    assert!(!n.agent.images().on_trial());
}

#[test]
fn a_rollback_the_boot_core_made_is_replayed() {
    let mut n = Node::new(Probe::default());
    n.reset(|m| {
        m.status.slots[1].state = SlotState::Reverted;
        m.status.slots[1].version = Version::new(1, 4, 0);
        m.status.last_reason = 3;
    });
    assert_eq!(
        n.events(),
        ["starting", "store_opened", "replay:rolled_back"]
    );
    assert_eq!(n.agent.images().state(1), Some(image::State::Reverted));
    // The image rolled back is named: a consumer tells this rollback from
    // one of another image.
    assert_eq!(
        n.probe.seen.borrow().rollbacks,
        [(1, 0, 3, Version::new(1, 4, 0))]
    );
}

/// A transfer is open from its offer until its end or a refusal that
/// ends it; a refusal that leaves it (a chunk out of place) keeps it open.
#[test]
fn a_transfer_is_open_from_its_offer_until_it_ends() {
    let mut n = Node::new(Probe::default());
    assert!(!n.agent.transfer_open());
    let mut b = [0u8; 32];
    let len = XferBegin {
        target: target::APP,
        slot: 1,
        total_len: 600,
        hdr_len: 512,
    }
    .encode(&mut b)
    .unwrap();
    assert_eq!(
        ask(&mut n.agent, 1, Cmd::XferBegin, &b[..len]).0,
        Status::Ok
    );
    assert!(n.agent.transfer_open());
    let mut c = [0u8; 32];
    let len = XferChunk {
        offset: 7,
        data: &[0; 4],
    }
    .encode(&mut c)
    .unwrap();
    assert_eq!(
        ask(&mut n.agent, 2, Cmd::XferHdr, &c[..len]).0,
        Status::Range
    );
    assert!(n.agent.transfer_open(), "a chunk out of place keeps it");
    n.agent.abort();
    assert!(!n.agent.transfer_open());
}

#[test]
fn tampered_header_is_rejected_without_erase() {
    let mut n = Node::new(Probe::default());
    let mut img = image(1, &body());
    img[0x018] ^= 1;
    assert_eq!(n.transfer(1, &img), Status::Signature);
    assert_eq!(n.store().erases, 0);
    assert!(!n.agent.transfer_open(), "the refusal ended the transfer");
    let ev = dedup(n.events());
    assert_eq!(
        ev[ev.len() - 2..],
        ["transfer_aborted", "header_rejected"],
        "{ev:?}"
    );
}

#[test]
fn tampered_body_is_rejected_without_header() {
    let mut n = Node::new(Probe::default());
    let mut img = image(1, &body());
    img[HEADER_SIZE + 10] ^= 1;
    assert_eq!(n.transfer(1, &img), Status::Digest);
    assert_eq!(
        n.store().headers[1],
        [0xFF; HEADER_SIZE],
        "slot stays imageless"
    );
    assert_eq!(n.agent.images().state(1), Some(image::State::Empty));
    assert_eq!(
        n.call(
            Cmd::SetPending,
            &wire(|b| dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 1
            }
            .encode(b))
        )
        .0,
        Status::State
    );
    let ev = n.events();
    assert!(
        ev.ends_with(&["verify_failed".into(), "pending_refused".into()]),
        "{ev:?}"
    );
}

#[test]
fn wrong_board_or_key_is_rejected() {
    let mut n = Node::new(Probe::default());
    n.agent = Agent::new(
        Config {
            target_tag: target_tag("other"),
            ..config()
        },
        verifier(),
        n.mem,
        chain(Probe::default()),
    );
    assert_eq!(n.transfer(1, &image(1, &body())), Status::Compat);
    assert_eq!(
        n.transfer(1, &image(0, &body())),
        Status::Compat,
        "slot binding A into B"
    );
    let mut img = image(1, &body());
    img[0x048] ^= 1;
    assert_eq!(n.transfer(1, &img), Status::Key);
    assert_eq!(n.store().erases, 0);
}

#[test]
fn running_and_confirmed_slots_are_protected() {
    let mut n = Node::new(Probe::default());
    assert_eq!(n.transfer(0, &image(0, &body())), Status::State);
    n.store().status.active = 1;
    assert_eq!(
        n.transfer(0, &image(0, &body())),
        Status::State,
        "confirmed slot"
    );
    assert_eq!(
        n.call(
            Cmd::SetPending,
            &wire(|b| dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 1
            }
            .encode(b))
        )
        .0,
        Status::State,
        "running slot"
    );
    assert!(n.probe.seen.borrow().offers.is_empty(), "never offered");
    let ev = n.events();
    assert_eq!(
        ev,
        [
            "starting",
            "store_opened",
            "update_refused",
            "update_refused",
            "pending_refused"
        ]
    );
}

#[test]
fn extensions_answer_the_decision_points() {
    let mut n = Node::new(Probe {
        refuse_update: true,
        ..Default::default()
    });
    assert_eq!(n.transfer(1, &image(1, &body())), Status::State);
    assert_eq!(n.store().erases, 0);
    let o = n.probe.seen.borrow().offers[0];
    assert_eq!((o.target, o.slot, o.body_len), (target::APP, 1, 1000));
    assert_eq!(
        n.events(),
        [
            "starting",
            "store_opened",
            "update_offered",
            "transfer_aborted",
            "update_refused"
        ]
    );

    for answer in [Health::Unhealthy, Health::Pending] {
        let mut n = Node::with(
            {
                let mut m = Mem::new();
                b_on_trial(&mut m);
                m
            },
            Probe {
                health: Some(answer),
                ..Default::default()
            },
        );
        assert_eq!(
            n.call(
                Cmd::Confirm,
                &wire(|b| dagon_proto::payload::encode_confirm(target::APP, b))
            )
            .0,
            Status::State
        );
        assert_eq!(n.store().confirms, 0);
        assert!(n.agent.images().on_trial());
    }

    let mut n = Node::new(Probe {
        delay: Some(Delay::After(60_000)),
        ..Default::default()
    });
    let reply = {
        let mut buf = [0u8; 16];
        let k = Frame {
            flags: 0,
            seq: 9,
            cmd: Cmd::Reboot as u8,
            payload: &[],
        }
        .encode(&mut buf)
        .unwrap();
        let r = n.agent.handle(&buf[..k]).unwrap();
        (r.reboot, r.reboot_delay_ms)
    };
    assert_eq!(reply, (true, WATCHDOG.reboot_delay_max_ms()), "capped");
}

#[test]
fn an_app_confirms_its_own_trial() {
    let mut on_trial = Mem::new();
    b_on_trial(&mut on_trial);
    let mut n = Node::with(on_trial, Probe::default());
    n.events();
    assert_eq!(n.agent.confirm_own(), Ok(()));
    assert_eq!(n.store().confirms, 1);
    assert_eq!(n.events(), ["self_check", "confirmed", "demoted"]);
    assert_eq!(n.agent.confirm_own(), Err(Status::State), "not on trial");
    assert_eq!(n.store().confirms, 1);
    assert_eq!(n.events(), ["confirm_refused"]);

    let mut on_trial = Mem::new();
    b_on_trial(&mut on_trial);
    let mut n = Node::with(
        on_trial,
        Probe {
            health: Some(Health::Unhealthy),
            ..Default::default()
        },
    );
    n.events();
    assert_eq!(n.agent.confirm_own(), Err(Status::State));
    assert_eq!(n.store().confirms, 0);
    assert_eq!(n.events(), ["self_check", "confirm_refused"]);
}

/// Every failure lands in a defined phase of the published snapshot: a
/// refused, rejected, failed or dropped transfer and a refused SET_PENDING
/// are `Failed`; a refused confirm leaves the trial running (`Trial`).
#[test]
fn every_failure_lands_in_a_defined_phase() {
    // Refused by DAGON: the running slot.
    let mut n = Node::new(Probe::default());
    assert_eq!(n.phase(), Phase::Idle);
    assert_eq!(n.transfer(0, &image(0, &body())), Status::State);
    assert_eq!(dedup(n.events()).last().unwrap(), "update_refused");
    assert_eq!(n.phase(), Phase::Failed);

    // Refused by an extension.
    let mut n = Node::new(Probe {
        refuse_update: true,
        ..Default::default()
    });
    assert_eq!(n.transfer(1, &image(1, &body())), Status::State);
    assert_eq!(n.events().last().unwrap(), "update_refused");
    assert_eq!(n.phase(), Phase::Failed);

    // A header that fails its signature.
    let mut n = Node::new(Probe::default());
    let mut img = image(1, &body());
    img[0x018] ^= 1;
    assert_eq!(n.transfer(1, &img), Status::Signature);
    assert_eq!(dedup(n.events()).last().unwrap(), "header_rejected");
    assert_eq!(n.phase(), Phase::Failed);

    // A body that fails its digest, then a refused SET_PENDING.
    let mut n = Node::new(Probe::default());
    let mut img = image(1, &body());
    img[HEADER_SIZE + 10] ^= 1;
    assert_eq!(n.transfer(1, &img), Status::Digest);
    assert_eq!(n.events().last().unwrap(), "verify_failed");
    assert_eq!(n.phase(), Phase::Failed);
    let mut n = Node::new(Probe::default());
    assert_eq!(
        n.call(
            Cmd::SetPending,
            &wire(|b| dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 1
            }
            .encode(b))
        )
        .0,
        Status::State
    );
    assert_eq!(n.events().last().unwrap(), "pending_refused");
    assert_eq!(n.phase(), Phase::Failed);

    // A transfer dropped after silence.
    let mut n = Node::new(Probe::default());
    let begin = XferBegin {
        target: target::APP,
        slot: 1,
        total_len: 1512,
        hdr_len: 512,
    };
    n.call(Cmd::XferBegin, &Node::enc(begin, XferBegin::encode));
    n.agent.abort();
    assert_eq!(n.events().last().unwrap(), "transfer_aborted");
    assert_eq!(n.phase(), Phase::Failed);

    // A refused confirm: the trial goes on.
    let mut m = Mem::new();
    b_on_trial(&mut m);
    let mut n = Node::with(
        m,
        Probe {
            health: Some(Health::Unhealthy),
            ..Default::default()
        },
    );
    assert_eq!(n.phase(), Phase::Trial);
    assert_eq!(n.agent.confirm_own(), Err(Status::State));
    assert_eq!(n.events().last().unwrap(), "confirm_refused");
    assert_eq!(n.phase(), Phase::Trial);
}

#[test]
fn an_idle_transfer_is_aborted() {
    let mut n = Node::new(Probe::default());
    let begin = XferBegin {
        target: target::APP,
        slot: 1,
        total_len: 1512,
        hdr_len: 512,
    };
    n.call(Cmd::XferBegin, &Node::enc(begin, XferBegin::encode));
    n.agent.abort();
    n.agent.abort();
    assert_eq!(
        n.events(),
        [
            "starting",
            "store_opened",
            "update_offered",
            "transfer_aborted"
        ]
    );
    n.agent.before_reboot();
    assert_eq!(n.events(), ["before_reboot"]);
}

#[test]
fn retried_request_is_not_executed_twice() {
    let mut n = Node::new(Probe::default());
    let img = image(1, &body());
    let begin = XferBegin {
        target: target::APP,
        slot: 1,
        total_len: img.len() as u32,
        hdr_len: 512,
    };
    n.call(Cmd::XferBegin, &Node::enc(begin, XferBegin::encode));
    for (i, c) in img[..HEADER_SIZE].chunks(251).enumerate() {
        let p = Node::enc(
            XferChunk {
                offset: (i * 251) as u32,
                data: c,
            },
            XferChunk::encode,
        );
        assert_eq!(n.call(Cmd::XferHdr, &p).0, Status::Ok);
    }
    let p = Node::enc(
        XferChunk {
            offset: 0,
            data: &img[HEADER_SIZE..][..251],
        },
        XferChunk::encode,
    );
    let first = n.call_seq(0x40, Cmd::XferData, &p);
    let again = n.call_seq(0x40, Cmd::XferData, &p);
    assert_eq!(first, again);
    assert_eq!(n.store().writes, 1);
}

#[test]
fn show_answers_ok_and_a_malformed_one_is_refused() {
    let mut n = Node::new(Probe::default());
    // Core: the phase; field 2: the percent.
    assert_eq!(n.call(Cmd::Show, &[1, 0x04, 1, 42]).0, Status::Ok);
    assert_eq!(n.call(Cmd::Show, &[2, 0x04, 1, 99]).0, Status::Ok);
    assert_eq!(n.call(Cmd::Show, &[]).0, Status::Arg);
    assert_eq!(n.call(Cmd::Show, &[1, 0x04, 2, 42, 0]).0, Status::Arg);
}

#[test]
fn unknown_and_hub_commands_are_unsupported_on_nodes() {
    let mut n = Node::new(Probe::default());
    // The app handles ENTER_ROM before the agent sees it.
    assert_eq!(n.call(Cmd::EnterRom, &[1]).0, Status::Unsupported);
    // The removed topology copy's target: reserved, taken by no node.
    #[allow(deprecated)]
    let begin = XferBegin {
        target: target::TOPOLOGY,
        slot: 0,
        total_len: 64,
        hdr_len: 0,
    };
    assert_eq!(
        n.call(Cmd::XferBegin, &Node::enc(begin, XferBegin::encode))
            .0,
        Status::Arg
    );
    assert_eq!(
        n.call(Cmd::XferData, &[0, 0, 0, 0, 0, 1]).0,
        Status::State,
        "no session"
    );
}

#[test]
fn the_agent_declares_its_machines() {
    let names: Vec<_> = dagon_agent::MACHINES
        .catalogs()
        .iter()
        .map(|c| c.machine)
        .collect();
    assert_eq!(
        names,
        [
            "image",
            "core_image",
            "session",
            "node",
            "relay",
            "requests"
        ]
    );
    assert_eq!(session::CATALOG.initial, "Idle");
    assert_eq!(requests::CATALOG.states, ["Ready"]);
}

#[test]
fn switching_away_from_a_pending_or_trial_slot_moves_or_withdraws_it() {
    let mut n = Node::new(Probe::default());
    assert_eq!(n.transfer(1, &image(1, &body())), Status::Ok);
    assert_eq!(
        n.call(
            Cmd::SetPending,
            &wire(|b| dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 1
            }
            .encode(b))
        )
        .0,
        Status::Ok
    );
    n.reset(|m| {
        // The confirmed image in A, then B started on trial.
        let a = image(0, &body());
        m.headers[0].copy_from_slice(&a[..HEADER_SIZE]);
        m.bodies[0][..a.len() - HEADER_SIZE].copy_from_slice(&a[HEADER_SIZE..]);
        b_on_trial(m);
    });
    n.events();

    // Back to the confirmed slot A while B is on trial: B is an image again.
    assert_eq!(
        n.call(
            Cmd::SetPending,
            &wire(|b| dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 0
            }
            .encode(b))
        )
        .0,
        Status::Ok
    );
    assert_eq!(n.events(), ["pending_set", "pending_moved"]);
    assert_eq!(n.agent.images().state(0), Some(image::State::Pending));
    assert_eq!(n.agent.images().state(1), Some(image::State::Written));

    // Then B again: A, still the confirmed slot, is the confirmed one again.
    assert_eq!(
        n.call(
            Cmd::SetPending,
            &wire(|b| dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 1
            }
            .encode(b))
        )
        .0,
        Status::Ok
    );
    assert_eq!(n.events(), ["pending_set", "pending_withdrawn"]);
    assert_eq!(n.agent.images().state(0), Some(image::State::Confirmed));
    assert_eq!(n.agent.images().state(1), Some(image::State::Pending));
}

#[test]
fn a_header_that_does_not_read_back_leaves_no_image() {
    let mut n = Node::new(Probe::default());
    n.store().bad_readback = true;
    assert_eq!(n.transfer(1, &image(1, &body())), Status::Flash);
    assert_eq!(n.store().headers[1], [0xFF; HEADER_SIZE], "erased again");
    assert_eq!(n.store().status.slots[1].state, SlotState::Empty);
    assert_eq!(n.agent.images().state(1), Some(image::State::Empty));
    let ev = n.events();
    assert!(!ev.contains(&"written".to_string()), "{ev:?}");
    assert_eq!(ev.last().map(String::as_str), Some("verify_failed"));

    n.store().bad_readback = false;
    assert_eq!(
        n.transfer(1, &image(1, &body())),
        Status::Ok,
        "the slot takes the next one"
    );
}

#[test]
fn a_restart_reads_the_slots_again() {
    let mut n = Node::new(Probe::default());
    assert_eq!(n.transfer(1, &image(1, &body())), Status::Ok);
    assert_eq!(
        n.call(
            Cmd::SetPending,
            &wire(|b| dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 1
            }
            .encode(b))
        )
        .0,
        Status::Ok
    );
    n.events();
    b_on_trial(&mut n.store());
    n.agent.restart();
    assert_eq!(
        n.events(),
        ["starting", "store_opened", "replay:trial_started"]
    );
    assert!(n.agent.images().on_trial());
}

/// The kind's name as a log display shows it, looked up from its code.
fn kind_name(e: &dagon_events::Event<'_>) -> &'static str {
    [&dagon_agent::MACHINES, &dagon_events::MACHINES]
        .iter()
        .find_map(|m| m.entry(e.layer(), e.kind()))
        .map_or("?", |x| x.kind)
}

/// A request frame of another wire version is told so, and the reply kept
/// for a repeat of the request before it stays.
#[test]
fn a_frame_of_another_wire_version_is_refused_with_an_answer() {
    let mut n = Node::new(Probe::default());
    let mut buf = [0u8; 16];
    let k = Frame {
        flags: 0,
        seq: 9,
        cmd: Cmd::Status as u8,
        payload: &[],
    }
    .encode(&mut buf)
    .unwrap();
    let first = n.agent.handle(&buf[..k]).unwrap().frame.to_vec();
    let mut other = buf;
    other[2] = dagon_proto::PROTO_VERSION + 1;
    let reply = n.agent.handle(&other[..k]).expect("an answer");
    let (f, _) = Frame::decode(reply.frame, 300).unwrap();
    assert_eq!((f.flags, f.seq, f.cmd), (flags::RESP, 9, Cmd::Status as u8));
    assert_eq!(split_status(f.payload).unwrap().0, Status::Frame);
    other[3] = flags::RESP;
    assert!(
        n.agent.handle(&other[..k]).is_none(),
        "a response is never answered"
    );
    assert_eq!(
        n.agent.handle(&buf[..k]).unwrap().frame,
        first,
        "the repeat's reply"
    );
}

/// The request payload `enc` writes.
#[allow(dead_code)]
fn wire(enc: impl FnOnce(&mut [u8]) -> Result<usize, dagon_proto::FrameError>) -> Vec<u8> {
    let mut b = vec![0u8; 1100];
    let n = enc(&mut b).unwrap();
    b.truncate(n);
    b
}

/// The bulk of an OK RELAY or I2C_RAW response; any other body as it is.
#[allow(dead_code)]
fn bulk_of(cmd: u8, status: dagon_proto::Status, body: &[u8]) -> &[u8] {
    match dagon_proto::Cmd::from_u8(cmd) {
        Some(c @ (dagon_proto::Cmd::Relay | dagon_proto::Cmd::I2cRaw))
            if status == dagon_proto::Status::Ok =>
        {
            dagon_proto::payload::parse_bulk_resp(c, body).unwrap()
        }
        _ => body,
    }
}

/// STATUS reports the reset cause the node noted at its start, for every
/// target; a start that notes none (a restart over the same agent)
/// reports none.
#[test]
fn status_reports_the_reset_the_node_noted() {
    use dagon_proto::payload::{encode_status_req, reset_cause, target};
    let mut n = Node::new(Probe::default());
    let cause = |n: &mut Node, t| {
        let mut req = [0u8; 4];
        let len = encode_status_req(t, &mut req).unwrap();
        let (_, body, _) = n.call(Cmd::Status, &req[..len]);
        StatusResp::parse(&body).unwrap().reset_cause
    };
    assert_eq!(cause(&mut n, target::APP), reset_cause::NONE);
    n.agent.note_reset(dagon_port::ResetCause::Watchdog);
    assert_eq!(cause(&mut n, target::APP), reset_cause::WATCHDOG);
    n.agent.restart();
    assert_eq!(cause(&mut n, target::APP), reset_cause::NONE);
}

/// STATUS counts the reset line operations of a relay per link: a low
/// or a pulse counts, a release does not, the count stays at its limit,
/// a link beyond the table is not counted, and a restart clears it.
#[test]
fn status_counts_the_child_resets_of_a_relay() {
    use dagon_proto::payload::{nrst, ChildResets, CHILD_RESET_LINKS};
    fn resets(n: &mut Node) -> [ChildResets; CHILD_RESET_LINKS] {
        let (_, body, _) = n.call(Cmd::Status, &[]);
        StatusResp::parse(&body).unwrap().child_resets
    }
    let entry = |link, count| ChildResets { link, count };
    let mut n = Node::new(Probe::default());
    assert_eq!(resets(&mut n), [ChildResets::default(); CHILD_RESET_LINKS]);
    n.agent.pc_up(4, 0);
    n.agent.child_control(3, nrst::PULSE, 0);
    n.agent.child_control(1, nrst::LOW, 1);
    n.agent.child_control(1, nrst::RELEASE, 1);
    n.agent.child_control(3, nrst::PULSE, 0);
    let got = resets(&mut n);
    assert_eq!(got[..2], [entry(3, 2), entry(1, 1)]);
    assert_eq!(got[2..], [ChildResets::default(); 2]);
    for link in [7, 8, 9] {
        n.agent.child_control(link, nrst::PULSE, 0);
    }
    assert_eq!(resets(&mut n)[2..], [entry(7, 1), entry(8, 1)]);
    for _ in 0..300 {
        n.agent.child_control(3, nrst::PULSE, 0);
    }
    assert_eq!(resets(&mut n)[0], entry(3, 255));
    n.agent.restart();
    assert_eq!(resets(&mut n), [ChildResets::default(); CHILD_RESET_LINKS]);
}

/// A relay's own work is published as `relay.*` events, in the order the
/// relay reports it: the PC link, a relayed request, the recovery lines
/// and raw bus, the PC gone.
#[test]
fn a_relays_work_is_published() {
    let mut n = Node::new(Probe::default());
    n.events();
    n.agent.pc_up(4, 0);
    n.agent.relayed(1, 0x42, Cmd::Hello as u8);
    n.agent.child_control(1, 2, 1);
    n.agent.child_raw(0x39, 3, 1);
    n.agent.pc_down(4, 0);
    assert_eq!(
        n.events(),
        [
            "pc_up",
            "relay_request",
            "child_control",
            "child_raw",
            "pc_down"
        ]
    );
}

/// A test Diagnostics: answers VERSION's agent version (0x03) and records
/// every number it is asked and the room it had.
#[derive(Default, Clone)]
struct Diag {
    asked: Rc<RefCell<Vec<(u8, usize)>>>,
}

impl dagon_agent::Diagnostics for Diag {
    // 0x0D is DAGON's own (WIRE) and 0x20 means the same in every
    // command: neither is ever asked.
    const VERSION_IDS: &'static [u8] = &[0x03, 0x05, 0x0D, 0x11, 0x20];

    fn version_field(&mut self, id: u8, out: &mut [u8]) -> Option<usize> {
        self.asked.borrow_mut().push((id, out.len()));
        let value: &[u8] = match id {
            0x03 => &[1, 2, 3],
            // Longer than any room VERSION has under a 64-byte requester.
            0x05 => &[0x55; 48],
            _ => return None,
        };
        out.get_mut(..value.len())?.copy_from_slice(value);
        Some(value.len())
    }
}

/// The fields of a body whose keys and lengths are one byte each.
fn tlvs(mut b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    while let [key, len, rest @ ..] = b {
        let (v, next) = rest.split_at(usize::from(*len));
        out.push((key >> 1, v.to_vec()));
        b = next;
    }
    out
}

/// Sends `payload` as command `cmd` in a DAGON frame; status and body.
fn ask<D: dagon_agent::Diagnostics>(
    a: &mut Agent<
        &'static RefCell<Mem>,
        Chain,
        Ed25519Compact,
        dagon_agent::writer::App,
        1,
        dagon_format::Software,
        D,
    >,
    seq: u8,
    cmd: Cmd,
    payload: &[u8],
) -> (Status, Vec<u8>) {
    let mut buf = vec![0u8; 300];
    let n = Frame {
        flags: 0,
        seq,
        cmd: cmd as u8,
        payload,
    }
    .encode(&mut buf)
    .unwrap();
    let reply = a.handle(&buf[..n]).expect("reply");
    let (f, _) = Frame::decode(reply.frame, 300).unwrap();
    let (st, body) = split_status(f.payload).unwrap();
    (st, body.to_vec())
}

/// The session asks its Diagnostics for the VERSION numbers it leaves
/// out and sends their answers in number order after DAGON's own, which
/// stay as the default sends them; CAPS of VERSION says them; a value
/// past the room the requester takes is left out.
#[test]
fn a_diagnostics_answers_version_fields_beyond_dagons_own() {
    let mem = || -> &'static RefCell<Mem> { Box::leak(Box::new(RefCell::new(Mem::new()))) };
    let diag = Diag::default();
    let mut a = Agent::with_ports(
        config(),
        verifier(),
        mem(),
        chain(Probe::default()),
        dagon_format::Software,
        diag.clone(),
        dagon_agent::DagonWire,
    );
    let mut plain = Node::new(Probe::default());
    let (st, ours, _) = plain.call(Cmd::Version, &[]);
    assert_eq!(st, Status::Ok);
    assert!(
        tlvs(&ours).iter().all(|(id, _)| *id != 0x03),
        "the default answers nothing beyond DAGON's"
    );

    let (st, body) = ask(&mut a, 1, Cmd::Version, &[]);
    assert_eq!(st, Status::Ok);
    let asked: Vec<u8> = diag.asked.borrow().iter().map(|(id, _)| *id).collect();
    assert_eq!(
        asked,
        [0x03, 0x05, 0x11],
        "never DAGON's own nor a common one"
    );
    let fields = tlvs(&body);
    let ids: Vec<u8> = fields.iter().map(|(id, _)| *id).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{ids:?}");
    assert!(fields.contains(&(0x03, vec![1, 2, 3])));
    assert!(fields.contains(&(0x05, vec![0x55; 48])));
    assert_eq!(VersionResp::parse(&body), VersionResp::parse(&ours));

    let mut req = [0u8; 8];
    let n = CapsReq {
        cmd: Cmd::Version as u8,
        link: None,
    }
    .encode(&mut req)
    .unwrap();
    let (st, caps) = ask(&mut a, 2, Cmd::Caps, &req[..n]);
    assert_eq!(st, Status::Ok);
    let caps = CapsResp::parse(&caps).unwrap();
    assert!(caps.resp_fields.has(0x03) && caps.resp_fields.has(0x11));
    assert!(caps.resp_fields.has(0x0D), "DAGON's own stay");
    assert!(!caps.resp_fields.has(0x20), "never a common one");

    // A requester that takes 64 bytes: the long value has no room.
    let hello = HelloReq {
        proto_ver: u32::from(dagon_proto::PROTO_VERSION),
        max_payload: max_payload::SMALLEST as u16,
    };
    let n = hello.encode(&mut req).unwrap();
    assert_eq!(ask(&mut a, 3, Cmd::Hello, &req[..n]).0, Status::Ok);
    diag.asked.borrow_mut().clear();
    let (st, body) = ask(&mut a, 4, Cmd::Version, &[]);
    assert_eq!(st, Status::Ok);
    assert!(body.len() < max_payload::SMALLEST);
    let fields = tlvs(&body);
    assert!(fields.contains(&(0x03, vec![1, 2, 3])));
    assert!(fields.iter().all(|(id, _)| *id != 0x05), "no room");
    let room = diag.asked.borrow()[0].1;
    assert_eq!(room, max_payload::SMALLEST - 1 - ours.len() - 2);
}

fn measures() -> dagon_proto::measured::Measures {
    use dagon_proto::measured::{boot_kind, Boot, Erase, Measures};
    Measures {
        erase: Some(Erase {
            max_us: 412_345,
            count: 3,
            lost_max_us: 0,
            feed_gap_max_ms: 450,
            recover_max_ms: 12,
            flash_jedec: 0x00EF_4018,
        }),
        masked: None,
        boot: Some(Boot {
            kind: boot_kind::LISTEN,
            value: 52_000,
            count: 1,
        }),
    }
}

/// An app's session reports what its measuring build keeps in VERSION
/// (0x20 to 0x22), after DAGON's own values, which stay as they were; a
/// record past the room the requester takes is left out, never the reply.
#[test]
fn a_measuring_app_reports_its_records_in_version() {
    let mem: &'static RefCell<Mem> = Box::leak(Box::new(RefCell::new(Mem::new())));
    let mut a = Agent::new(config(), verifier(), mem, chain(Probe::default()));
    let (st, plain) = ask(&mut a, 1, Cmd::Version, &[]);
    assert_eq!(st, Status::Ok);
    assert_eq!(
        dagon_proto::measured::Measures::of_version(&plain),
        Ok(dagon_proto::measured::Measures::NONE)
    );
    a.report_measures(|buf, len| measures().insert(buf, len));
    let (st, body) = ask(&mut a, 2, Cmd::Version, &[]);
    assert_eq!(st, Status::Ok);
    assert_eq!(
        dagon_proto::measured::Measures::of_version(&body),
        Ok(measures())
    );
    assert_eq!(VersionResp::parse(&body), VersionResp::parse(&plain));

    // A requester that takes 64 bytes: the reply stays within it.
    let mut req = [0u8; 8];
    let hello = HelloReq {
        proto_ver: u32::from(dagon_proto::PROTO_VERSION),
        max_payload: max_payload::SMALLEST as u16,
    };
    let n = hello.encode(&mut req).unwrap();
    assert_eq!(ask(&mut a, 3, Cmd::Hello, &req[..n]).0, Status::Ok);
    let (st, body) = ask(&mut a, 4, Cmd::Version, &[]);
    assert_eq!(st, Status::Ok);
    assert!(body.len() < max_payload::SMALLEST);
    let got = dagon_proto::measured::Measures::of_version(&body).unwrap();
    assert!(got.erase.is_none() || got.boot.is_none(), "{got:?}");
    assert_eq!(VersionResp::parse(&body), VersionResp::parse(&plain));
}

/// A test Diagnostics that fills all the room it is given.
#[derive(Default, Clone)]
struct Greedy;

impl dagon_agent::Diagnostics for Greedy {
    const VERSION_IDS: &'static [u8] = &[0x05];

    fn version_field(&mut self, _: u8, out: &mut [u8]) -> Option<usize> {
        out.fill(0x5A);
        Some(out.len())
    }
}

/// An answer that takes all its room still leaves the frame's own bytes:
/// VERSION is answered, not a panic, under the widest requester.
#[test]
fn a_diagnostics_filling_its_room_leaves_the_frame_room() {
    let mem: &'static RefCell<Mem> = Box::leak(Box::new(RefCell::new(Mem::new())));
    let mut a = Agent::with_ports(
        config(),
        verifier(),
        mem,
        chain(Probe::default()),
        dagon_format::Software,
        Greedy,
        dagon_agent::DagonWire,
    );
    let (st, body) = ask(&mut a, 1, Cmd::Version, &[]);
    assert_eq!(st, Status::Ok);
    let filled = tlvs(&body).into_iter().find(|(id, _)| *id == 0x05);
    assert!(filled.is_some_and(|(_, v)| !v.is_empty()), "{body:?}");
}

/// A protocol of its own: `seq`, `cmd`, then the payload, and the answer
/// the same way; a message starting 0xFF is refused with 0xEE.
#[derive(Default, Clone)]
struct Bare {
    decoded: Rc<RefCell<usize>>,
    replied: Rc<RefCell<usize>>,
}

impl dagon_agent::UpdateProtocol for Bare {
    const ID: u8 = 0x80;
    const PAYLOAD_AT: usize = 2;

    fn decode<'a>(&mut self, m: &'a [u8], max_payload: usize) -> dagon_agent::Decoded<'a> {
        *self.decoded.borrow_mut() += 1;
        match m {
            [0xFF, ..] => dagon_agent::Decoded::Refused,
            [seq, cmd, payload @ ..] if payload.len() <= max_payload => {
                dagon_agent::Decoded::Request {
                    seq: *seq,
                    cmd: *cmd,
                    payload,
                }
            }
            _ => dagon_agent::Decoded::Dropped,
        }
    }

    fn refusal(&mut self, _: &[u8], out: &mut [u8]) -> Option<usize> {
        *out.first_mut()? = 0xEE;
        Some(1)
    }

    fn reply(&mut self, seq: u8, cmd: u8, out: &mut [u8], len: usize) -> Option<usize> {
        *self.replied.borrow_mut() += 1;
        let [s, c, ..] = out else { return None };
        (*s, *c) = (seq, cmd);
        Some(2 + len)
    }
}

type BareAgent = Agent<
    &'static RefCell<Mem>,
    Chain,
    Ed25519Compact,
    dagon_agent::writer::App,
    1,
    dagon_format::Software,
    dagon_agent::NoDiagnostics,
    Bare,
>;

/// Requests come and answers go in the messages of the session's
/// protocol, and the session's guards run on them as on the DAGON wire's.
#[test]
fn another_protocol_carries_the_requests_and_the_guards_still_run() {
    let probe = Probe::default();
    let bare = Bare::default();
    let mut a: BareAgent = Agent::with_ports(
        config(),
        verifier(),
        &*Box::leak(Box::new(RefCell::new(Mem::new()))),
        chain(probe.clone()),
        dagon_format::Software,
        dagon_agent::NoDiagnostics,
        bare.clone(),
    );
    let msg = |a: &mut BareAgent, m: &[u8]| a.handle(m).map(|r| r.frame.to_vec());
    let st = msg(&mut a, &[7, Cmd::Status as u8]).unwrap();
    assert_eq!(st[..3], [7, Cmd::Status as u8, Status::Ok as u8]);
    assert_eq!(StatusResp::parse(&st[3..]).unwrap().active, 0);

    // Slot A runs: the session refuses it, whatever protocol asks.
    let mut b = [0u8; 32];
    let n = XferBegin {
        target: target::APP,
        slot: 0,
        total_len: 600,
        hdr_len: 512,
    }
    .encode(&mut b)
    .unwrap();
    let begin = [&[8, Cmd::XferBegin as u8], &b[..n]].concat();
    let r = msg(&mut a, &begin).unwrap();
    assert_eq!(r[..3], [8, Cmd::XferBegin as u8, Status::State as u8]);
    assert!(probe.seen.borrow().offers.is_empty(), "never offered");

    // A repeat is answered from the reply kept, without a new one.
    let replies = *bare.replied.borrow();
    assert_eq!(msg(&mut a, &begin).unwrap(), r);
    assert_eq!(*bare.replied.borrow(), replies);

    assert_eq!(msg(&mut a, &[0xFF, 1]), Some(vec![0xEE]), "its refusal");
    assert_eq!(msg(&mut a, &[1]), None, "dropped");
    assert!(*bare.decoded.borrow() >= 5);
}

/// `Bare`, but its reply rewrites the status byte in place (as a protocol
/// that answers in its own codes does): 0 becomes 0x80.
#[derive(Default, Clone)]
struct Recoded(Bare);

impl dagon_agent::UpdateProtocol for Recoded {
    const ID: u8 = 0x81;
    const PAYLOAD_AT: usize = Bare::PAYLOAD_AT;

    fn decode<'a>(&mut self, m: &'a [u8], max_payload: usize) -> dagon_agent::Decoded<'a> {
        self.0.decode(m, max_payload)
    }

    fn refusal(&mut self, m: &[u8], out: &mut [u8]) -> Option<usize> {
        self.0.refusal(m, out)
    }

    fn reply(&mut self, seq: u8, cmd: u8, out: &mut [u8], len: usize) -> Option<usize> {
        let n = self.0.reply(seq, cmd, out, len)?;
        let at = &mut out[Self::PAYLOAD_AT];
        if *at == Status::Ok as u8 {
            *at = 0x80;
        }
        Some(n)
    }
}

type RecodedAgent = Agent<
    &'static RefCell<Mem>,
    Chain,
    Ed25519Compact,
    dagon_agent::writer::App,
    1,
    dagon_format::Software,
    dagon_agent::NoDiagnostics,
    Recoded,
>;

/// A transfer whose requests are served keeps going past the idle timeout
/// in all: what keeps it is the session's own outcome, whatever bytes the
/// protocol's reply carries.
#[test]
fn served_requests_keep_the_transfer_whatever_the_reply_bytes() {
    use dagon_agent::UpdateProtocol;
    let mut a: RecodedAgent = Agent::with_ports(
        config(),
        verifier(),
        &*Box::leak(Box::new(RefCell::new(Mem::new()))),
        chain(Probe::default()),
        dagon_format::Software,
        dagon_agent::NoDiagnostics,
        Recoded::default(),
    );
    // One request every 4 s, its reply leaving at once: the whole
    // transfer takes well over the idle timeout.
    let step_us = u64::from(dagon_agent::IDLE_TIMEOUT_MS) * 1_000 * 2 / 5;
    let mut seq = 0u8;
    let mut send = |a: &mut RecodedAgent, cmd: Cmd, p: &[u8]| {
        seq += 1;
        let now = u64::from(seq) * step_us;
        a.tick(now);
        let m = [&[seq, cmd as u8], p].concat();
        let at = a.handle(&m).expect("answered").frame[Recoded::PAYLOAD_AT];
        a.reply_left(now);
        at
    };
    let img = image(1, &body());
    let mut b = [0u8; 300];
    let n = XferBegin {
        target: target::APP,
        slot: 1,
        total_len: img.len() as u32,
        hdr_len: 512,
    }
    .encode(&mut b)
    .unwrap();
    assert_eq!(send(&mut a, Cmd::XferBegin, &b[..n]), 0x80);
    for (i, data) in img[..512].chunks(128).enumerate() {
        let offset = (i * 128) as u32;
        let n = XferChunk { offset, data }.encode(&mut b).unwrap();
        assert_eq!(
            send(&mut a, Cmd::XferHdr, &b[..n]),
            0x80,
            "header at {offset}"
        );
    }
    for (i, data) in img[512..].chunks(128).enumerate() {
        let offset = (i * 128) as u32;
        let n = XferChunk { offset, data }.encode(&mut b).unwrap();
        assert_eq!(
            send(&mut a, Cmd::XferData, &b[..n]),
            0x80,
            "body at {offset}"
        );
    }
    assert!(a.transfer_open());
    assert_eq!(send(&mut a, Cmd::XferEnd, &[]), 0x80);
    assert!(!a.transfer_open());
}
