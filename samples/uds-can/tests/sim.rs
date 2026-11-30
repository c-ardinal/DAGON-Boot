//! A tester drives whole updates over simulated CAN frames: ISO-TP on
//! both ends, the UDS server and DAGON's session built with the UDS ports,
//! over dagon-sim's slot store and flash (its boot decision, power cuts).
//! The simulated node is the sample topology's F401 node with a CAN link
//! the simulator models here, frame by frame.

use std::cell::Cell;
use std::rc::Rc;

use dagon_agent::snapshot::AppSnapshot;
use dagon_agent::writer::{App, BootCore};
use dagon_agent::{Agent, Config};
use dagon_ed25519::Ed25519Compact;
use dagon_events::{compose, Bounds, Composed, Health, Layer, Nop, Published, Watchdog};
use dagon_format::header::image_kind;
use dagon_format::statelog::slot;
use dagon_format::{sha256, Software, Version};
use dagon_port::SlotStore;
use dagon_proto::payload::{mode, target, SlotState};
use dagon_proto::Cmd;
use dagon_sign::image::{self, sign_image, ImageSpec};
use dagon_sim::OpKind;
use dagon_sim::{f401_config, sample, CutPoint, Layout, SimFlash, SimStore};
use ed25519_compact::{KeyPair, Seed};
use uds_can::isotp::{Frame, IsoTp, Rx};
use uds_can::uds::{did, download_address, nrc, routine, sid};
use uds_can::{
    BootNote, BootNotes, Session, UdsApp, UdsDiagnostics, UdsServer, UdsWire, Vehicle,
    LINK_PAYLOAD, STAGED_AT,
};

/// The simulated node's MCU definition (the sample topology's F401 node).
const MCU: &str = "stm32f401re";
/// RFC 8032 section 7.1 TEST 1 key (public test data): the fixtures' key.
const SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];
const PART_NUMBER: &[u8] = b"DAGON-UDS-1";
/// The server's buffers: the largest request it takes.
const BUF: usize = 256;

#[derive(Clone, Default)]
struct Notes(Rc<Cell<Option<BootNote>>>);

impl BootNotes for Notes {
    fn put(&mut self, note: BootNote) {
        self.0.set(Some(note));
    }
    fn get(&self) -> Option<BootNote> {
        self.0.get()
    }
}

#[derive(Clone)]
struct Car {
    stationary: Rc<Cell<bool>>,
    health: Rc<Cell<Health>>,
}

impl Vehicle for Car {
    fn stationary(&self) -> bool {
        self.stationary.get()
    }
    fn self_test(&self) -> Health {
        self.health.get()
    }
}

type AppChain = Composed<&'static Published<AppSnapshot, 8>, Nop, UdsApp<Car>, fn() -> u64>;
type CoreChain = Composed<&'static Published<(), 4>, Nop, Nop, fn() -> u64>;
type AppAgent =
    Agent<SimStore, AppChain, Ed25519Compact, App, 1, Software, UdsDiagnostics<Notes>, UdsWire>;
type CoreAgent = Agent<
    SimStore,
    CoreChain,
    Ed25519Compact,
    BootCore,
    1,
    Software,
    UdsDiagnostics<Notes>,
    UdsWire,
>;

fn bounds() -> Bounds<fn() -> u64> {
    let now: fn() -> u64 = || 0;
    Bounds::new(now, Watchdog::new(4000, 8000))
}

fn config(in_mode: u8) -> Config {
    Config {
        max_payload: LINK_PAYLOAD,
        mode: in_mode,
        ..f401_config()
    }
}

/// What the node runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Run {
    App(u8),
    /// The boot core serves its session in this HELLO mode.
    BootCore(u8),
    Dead,
    Off,
}

/// The node: its boot stage (dagon-sim's), its app's or boot core's
/// session over UDS, and its UDS server.
struct Ecu {
    store: SimStore,
    run: Run,
    app: Option<AppAgent>,
    core: Option<CoreAgent>,
    server: UdsServer<BUF>,
    car: Car,
    notes: Notes,
    reset_at: Option<u64>,
    boots: u32,
    /// The next staged XFER_DATA never reaches the session (a fault
    /// between the server and the session: the request is dropped).
    drop_data: bool,
}

/// The session with the fault [`Ecu::drop_data`] injects.
struct Lossy<'a, S: Session> {
    inner: &'a mut S,
    drop_data: &'a mut bool,
}

impl<S: Session> Session for Lossy<'_, S> {
    fn handle(&mut self, message: &[u8]) -> Option<dagon_agent::Reply<'_>> {
        if *self.drop_data && message.get(STAGED_AT - 1) == Some(&(Cmd::XferData as u8)) {
            *self.drop_data = false;
            return None;
        }
        self.inner.handle(message)
    }
    fn abort(&mut self) {
        self.inner.abort();
    }
    fn transfer_open(&self) -> bool {
        self.inner.transfer_open()
    }
}

impl Ecu {
    fn new() -> Ecu {
        let mut store = SimStore::new(SimFlash::stm32f401xe(7), Layout::of(MCU), sample::PUBKEY);
        store.stage0_node = Some((f401_config().mcu_id, f401_config().target_tag));
        store.provision_core(sample::SEG_CORE_1_0_0).unwrap();
        store.provision(slot::A, sample::SEG_1_0_0).unwrap();
        let mut e = Ecu {
            store,
            run: Run::Off,
            app: None,
            core: None,
            server: UdsServer::new(LINK_PAYLOAD),
            car: Car {
                stationary: Rc::new(Cell::new(true)),
                health: Rc::new(Cell::new(Health::Healthy)),
            },
            notes: Notes::default(),
            reset_at: None,
            boots: 0,
            drop_data: false,
        };
        e.reset();
        e
    }

    /// A reset: RAM is gone (sessions, the UDS server); the boot stage
    /// decides; the boot record is what `BootTrace` leaves at the
    /// decision (dagon-sim's boot stage runs no boot extensions, so the
    /// harness writes it as the hook would; tests/boot_trace.rs runs the
    /// hook on DAGON's real boot core).
    fn reset(&mut self) {
        self.boots += 1;
        self.app = None;
        self.core = None;
        self.reset_at = None;
        self.server = UdsServer::new(LINK_PAYLOAD);
        self.notes.0.set(None);
        if !self.store.flash().is_powered() {
            self.run = Run::Off;
            return;
        }
        let core = self.store.start_core();
        if core && self.store.take_stay() {
            return self.serve_core(mode::UPDATE);
        }
        match self.store.boot_with(core) {
            dagon_sim::store::Boot::Run(s) => {
                let trial = self.store.status().slots[s as usize].state == SlotState::Trying;
                self.notes.put(BootNote { slot: s, trial });
                let events: &'static mut Published<AppSnapshot, 8> =
                    Box::leak(Box::new(Published::new()));
                let chain = compose(
                    Layer::App,
                    events,
                    Nop,
                    UdsApp::new(self.car.clone()),
                    bounds(),
                );
                self.app = Some(Agent::with_ports(
                    config(mode::APP),
                    Ed25519Compact::new(sample::PUBKEY),
                    self.store.clone(),
                    chain,
                    Software,
                    UdsDiagnostics::new(PART_NUMBER, self.notes.clone()),
                    UdsWire::default(),
                ));
                self.run = Run::App(s);
            }
            dagon_sim::store::Boot::Nothing if core => self.serve_core(mode::RECOVERY),
            dagon_sim::store::Boot::Nothing => self.run = Run::Dead,
        }
    }

    fn serve_core(&mut self, in_mode: u8) {
        self.store.run_no_app();
        let events: &'static mut Published<(), 4> = Box::leak(Box::new(Published::new()));
        let chain = compose(Layer::App, events, Nop, Nop, bounds());
        self.core = Some(Agent::with_ports(
            config(in_mode),
            Ed25519Compact::new(sample::PUBKEY),
            self.store.clone(),
            chain,
            Software,
            UdsDiagnostics::new(PART_NUMBER, self.notes.clone()),
            UdsWire::default(),
        ));
        self.run = Run::BootCore(in_mode);
    }

    fn powered(&self) -> bool {
        self.store.flash().is_powered()
    }

    /// One frame from the request ID.
    fn rx(&mut self, data: &[u8], now: u64) {
        if !self.powered() {
            self.run = Run::Off;
        }
        match (&mut self.app, &mut self.core) {
            (Some(a), _) if matches!(self.run, Run::App(_)) => {
                let mut s = Lossy {
                    inner: a,
                    drop_data: &mut self.drop_data,
                };
                self.server.on_frame(data, now, &mut s);
            }
            (_, Some(c)) if matches!(self.run, Run::BootCore(_)) => {
                let mut s = Lossy {
                    inner: c,
                    drop_data: &mut self.drop_data,
                };
                self.server.on_frame(data, now, &mut s);
            }
            _ => {}
        }
    }

    /// The time is `now`: the frames for the response ID, and the reset
    /// a reboot asked for.
    fn poll(&mut self, now: u64) -> Vec<Frame> {
        if !self.powered() {
            self.run = Run::Off;
            return Vec::new();
        }
        let mut out = Vec::new();
        let now_us = now * 1_000;
        while let Some(f) = self.server.next_frame(now_us) {
            out.push(f);
        }
        // The session's clock runs as the board's does: its idle timeout
        // is DAGON's (`Agent::tick`), and a transfer is kept from when the
        // reply left (`Agent::reply_left`).
        let left = self.server.next_due_us().is_none() && !out.is_empty();
        match (&mut self.app, &mut self.core) {
            (Some(a), _) => {
                if left {
                    a.reply_left(now_us);
                }
                a.tick(now_us);
                self.server.tick(now, a);
                if let Some(ms) = self.server.take_reboot() {
                    a.before_reboot();
                    self.reset_at = Some(now + u64::from(ms));
                }
            }
            (_, Some(c)) => {
                if left {
                    c.reply_left(now_us);
                }
                c.tick(now_us);
                self.server.tick(now, c);
                if let Some(ms) = self.server.take_reboot() {
                    c.before_reboot();
                    self.reset_at = Some(now + u64::from(ms));
                }
            }
            _ => {}
        }
        if self.reset_at.is_some_and(|at| now >= at) {
            self.reset();
        }
        out
    }

    fn power_on(&mut self) {
        self.store.flash().power_on();
        self.store.power_lost();
        self.reset();
    }

    fn slot_state(&mut self, s: u8) -> SlotState {
        self.store.status().slots[s as usize].state
    }
}

/// The tester and the node on one simulated CAN bus.
struct Bench {
    ecu: Ecu,
    tester: IsoTp<512>,
    now: u64,
    /// Tester frames sent so far, and the one the bus loses.
    sent: usize,
    lose: Option<usize>,
    /// Every frame the tester received, with its time (ms).
    heard: Vec<(u64, Frame)>,
    /// A pause before each TransferData (ms).
    pause: u64,
}

impl Bench {
    fn new() -> Bench {
        Bench {
            ecu: Ecu::new(),
            tester: IsoTp::new(0, 0),
            now: 0,
            sent: 0,
            lose: None,
            heard: Vec::new(),
            pause: 0,
        }
    }

    /// Sends one request; its response (`None`: none came).
    fn ask(&mut self, pdu: &[u8]) -> Option<Vec<u8>> {
        assert!(self.tester.send(pdu, self.now));
        let mut idle = 0;
        while idle < 50 {
            self.now += 1;
            let mut moved = false;
            if let Some(f) = self.tester.next_frame(self.now * 1_000) {
                moved = true;
                self.sent += 1;
                if self.lose != Some(self.sent) {
                    self.ecu.rx(&f, self.now);
                }
            }
            for f in self.ecu.poll(self.now) {
                moved = true;
                self.heard.push((self.now, f));
                if let Rx::Message(m) = self.tester.on_frame(&f, self.now) {
                    return Some(m.to_vec());
                }
            }
            self.tester.tick(self.now);
            idle = if moved { 0 } else { idle + 1 };
        }
        self.tester.reset();
        None
    }

    /// Lets `ms` pass with the bus quiet.
    fn wait(&mut self, ms: u64) {
        for _ in 0..ms {
            self.now += 1;
            self.ecu.poll(self.now);
        }
    }

    fn programming(&mut self) {
        assert_eq!(self.ask(&[0x10, 0x02]).unwrap()[..2], [0x50, 0x02]);
    }

    /// RequestDownload of `len` bytes to `slot` of the app.
    fn request_download(&mut self, slot: u8, len: usize) -> Vec<u8> {
        let a = download_address(target::APP, slot).to_be_bytes();
        let n = (len as u32).to_be_bytes();
        let pdu = [&[sid::REQUEST_DOWNLOAD, 0x00, 0x44][..], &a[..], &n[..]].concat();
        self.ask(&pdu).unwrap()
    }

    /// TransferData blocks of `block` bytes from block counter 1; stops
    /// at the first negative response, which it returns.
    fn transfer(&mut self, img: &[u8], block: usize) -> Result<u8, Vec<u8>> {
        let mut counter = 0u8;
        for chunk in img.chunks(block) {
            counter = counter.wrapping_add(1);
            self.wait(self.pause);
            let pdu = [&[sid::TRANSFER_DATA, counter][..], chunk].concat();
            let r = self.ask(&pdu).ok_or_else(Vec::new)?;
            if r != [0x76, counter] {
                return Err(r);
            }
        }
        Ok(counter)
    }

    fn read(&mut self, id: u16) -> Vec<u8> {
        let [h, l] = id.to_be_bytes();
        let r = self.ask(&[sid::READ_DATA_BY_ID, h, l]).unwrap();
        assert_eq!(r[..3], [0x62, h, l], "{r:02X?}");
        r[3..].to_vec()
    }

    fn routine(&mut self, id: u16) -> Vec<u8> {
        let [h, l] = id.to_be_bytes();
        self.ask(&[sid::ROUTINE_CONTROL, routine::START, h, l])
            .unwrap()
    }

    /// The whole write of `img` into `slot`, its activation and the reset
    /// into it.
    fn update(&mut self, img: &[u8], slot: u8) {
        self.programming();
        let r = self.request_download(slot, img.len());
        assert_eq!(r[..2], [0x74, 0x20], "{r:02X?}");
        let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
        self.transfer(img, block).unwrap();
        let r = self.ask(&[sid::TRANSFER_EXIT]).unwrap();
        assert_eq!(r[0], 0x77);
        assert_eq!(r[1..], sha256(&img[512..]));
        assert_eq!(self.routine(routine::ACTIVATE), [0x71, 0x01, 0xFF, 0x01]);
        assert_eq!(self.ask(&[sid::ECU_RESET, 0x01]).unwrap(), [0x51, 0x01]);
        self.wait(50);
    }
}

/// The F401 node's app 1.1.0 for `slot`, signed with the test key.
fn image(slot: u8, len: usize) -> Vec<u8> {
    let cfg = f401_config();
    let (flags, caps) = image::default_bits(image_kind::APP);
    let spec = ImageSpec {
        image_kind: image_kind::APP,
        port_kind: image::port_kind_of("self-boot").unwrap(),
        mcu_id: cfg.mcu_id,
        slot: image::slot(MCU, image_kind::APP, slot).unwrap(),
        version: Version::new(1, 1, 0),
        build_flags: flags,
        release_seq: 2,
        min_bootcore_version: Version::new(1, 0, 0),
        target_tag: cfg.target_tag,
        proto_version: 1,
        capabilities: caps,
    };
    let body: Vec<u8> = (0..len)
        .map(|i| (i as u8).wrapping_mul(13) ^ 0x3C)
        .collect();
    let key = KeyPair::from_seed(Seed::new(SEED));
    sign_image(&spec, &body, &key).unwrap()
}

fn negative(service: u8, code: u8) -> Vec<u8> {
    vec![sid::NEGATIVE, service, code]
}

const V1_0_0: [u8; 4] = [1, 0, 0, 0];
const V1_1_0: [u8; 4] = [1, 1, 0, 0];

/// The whole update over CAN frames: identification, the guard that
/// keeps the running slot, the download into the other slot with its
/// block counter rules, activation, the reset into the trial and the
/// confirm.
#[test]
fn a_tester_updates_the_node_over_can() {
    let mut b = Bench::new();
    assert_eq!(b.ecu.run, Run::App(slot::A));
    assert_eq!(b.read(did::APP_SOFTWARE), V1_0_0);
    assert_eq!(b.read(did::PART_NUMBER), PART_NUMBER);
    assert_eq!(b.read(did::BOOT_NOTE), [slot::A, 0]);
    assert_eq!(b.read(did::BOOT_SOFTWARE).len(), 4);
    assert_eq!(
        b.ask(&[sid::READ_DATA_BY_ID, 0x12, 0x34]),
        Some(negative(sid::READ_DATA_BY_ID, nrc::OUT_OF_RANGE))
    );
    assert_eq!(b.ask(&[0x3E, 0x00]), Some(vec![0x7E, 0x00]));
    assert_eq!(
        b.ask(&[0x85, 0x01]),
        Some(negative(0x85, nrc::SERVICE_NOT_SUPPORTED))
    );

    let img = image(slot::B, 3000);
    // Not in the programming session.
    assert_eq!(
        b.request_download(slot::B, img.len()),
        negative(sid::REQUEST_DOWNLOAD, nrc::NOT_IN_SESSION)
    );
    b.programming();
    // DAGON's guard: never the slot the app runs from.
    assert_eq!(
        b.request_download(slot::A, img.len()),
        negative(sid::REQUEST_DOWNLOAD, nrc::CONDITIONS_NOT_CORRECT)
    );
    let r = b.request_download(slot::B, img.len());
    let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
    assert_eq!(block, b.ecu.server.block_data());
    // 512 is no multiple of the block: one block carries the header's end
    // and the body's start.
    assert_ne!(512 % block, 0);
    let blocks: Vec<&[u8]> = img.chunks(block).collect();
    let td = |n: u8, data: &[u8]| [&[sid::TRANSFER_DATA, n][..], data].concat();
    assert_eq!(b.ask(&td(1, blocks[0])), Some(vec![0x76, 1]));
    // A repeat is answered, not written again; a skipped counter refused.
    assert_eq!(b.ask(&td(1, blocks[0])), Some(vec![0x76, 1]));
    assert_eq!(
        b.ask(&td(3, blocks[2])),
        Some(negative(sid::TRANSFER_DATA, nrc::WRONG_BLOCK_COUNTER))
    );
    for (i, data) in blocks.iter().enumerate().skip(1) {
        assert_eq!(b.ask(&td(i as u8 + 1, data)), Some(vec![0x76, i as u8 + 1]));
    }
    let r = b.ask(&[sid::TRANSFER_EXIT]).unwrap();
    assert_eq!(r[1..], sha256(&img[512..]));
    assert_eq!(b.ecu.slot_state(slot::B), SlotState::Written);
    assert_eq!(b.routine(routine::ACTIVATE), [0x71, 0x01, 0xFF, 0x01]);
    assert_eq!(b.ecu.slot_state(slot::B), SlotState::Pending);
    assert_eq!(b.ask(&[sid::ECU_RESET, 0x01]), Some(vec![0x51, 0x01]));
    let boots = b.ecu.boots;
    b.wait(50);
    assert_eq!(b.ecu.boots, boots + 1, "reset after the response left");

    // The new image runs on trial; the tester confirms it.
    assert_eq!(b.ecu.run, Run::App(slot::B));
    assert_eq!(b.read(did::APP_SOFTWARE), V1_1_0);
    assert_eq!(b.read(did::BOOT_NOTE), [slot::B, 1]);
    assert_eq!(
        b.routine(routine::CONFIRM),
        negative(sid::ROUTINE_CONTROL, nrc::NOT_IN_SESSION)
    );
    assert_eq!(b.ask(&[0x10, 0x03]).unwrap()[..2], [0x50, 0x03]);
    assert_eq!(b.routine(routine::CONFIRM), [0x71, 0x01, 0x02, 0x01]);
    assert_eq!(b.ecu.slot_state(slot::B), SlotState::Confirmed);
}

/// The app's extension refuses a download while the vehicle moves.
#[test]
fn the_app_refuses_a_download_while_the_vehicle_moves() {
    let mut b = Bench::new();
    b.ecu.car.stationary.set(false);
    b.programming();
    let img = image(slot::B, 1000);
    assert_eq!(
        b.request_download(slot::B, img.len()),
        negative(sid::REQUEST_DOWNLOAD, nrc::CONDITIONS_NOT_CORRECT)
    );
    b.ecu.car.stationary.set(true);
    assert_eq!(b.request_download(slot::B, img.len())[0], 0x74);
}

/// An image whose signature does not verify is refused when its header is
/// complete, before anything of its body is written.
#[test]
fn a_bad_signature_ends_the_download() {
    let mut b = Bench::new();
    let mut img = image(slot::B, 1000);
    img[500] ^= 0xFF;
    b.programming();
    let r = b.request_download(slot::B, img.len());
    let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
    let refused = b.transfer(&img, block).unwrap_err();
    assert_eq!(
        refused,
        negative(sid::TRANSFER_DATA, nrc::PROGRAMMING_FAILURE)
    );
    assert_eq!(b.ecu.run, Run::App(slot::A));
    assert_ne!(b.ecu.slot_state(slot::B), SlotState::Pending);
}

/// A tester that goes quiet: S3 ends the programming session and its
/// download; the next download starts over.
#[test]
fn silence_ends_the_session_and_its_download() {
    let mut b = Bench::new();
    let img = image(slot::B, 2000);
    b.programming();
    let r = b.request_download(slot::B, img.len());
    let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
    let td = [&[sid::TRANSFER_DATA, 1][..], &img[..block]].concat();
    assert_eq!(b.ask(&td), Some(vec![0x76, 1]));
    b.wait(uds_can::uds::S3_MS);
    assert_eq!(
        b.ask(&td),
        Some(negative(sid::TRANSFER_DATA, nrc::NOT_IN_SESSION))
    );
    b.update(&img, slot::B);
    assert_eq!(b.ecu.run, Run::App(slot::B));
}

/// A lost CAN frame drops the request on the node; the tester sends it
/// again and the transfer goes on.
#[test]
fn a_lost_frame_is_a_request_sent_again() {
    let mut b = Bench::new();
    let img = image(slot::B, 1500);
    b.programming();
    let r = b.request_download(slot::B, img.len());
    let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
    let td = [&[sid::TRANSFER_DATA, 1][..], &img[..block]].concat();
    // The block's third frame (a consecutive frame) is lost.
    b.lose = Some(b.sent + 3);
    assert_eq!(b.ask(&td), None);
    b.wait(1000);
    assert_eq!(b.ask(&td), Some(vec![0x76, 1]));
}

/// Power fails while the body is written: the node starts its confirmed
/// image again, and the tester writes the whole image anew.
#[test]
fn a_power_cut_during_the_write_keeps_the_running_image() {
    let mut b = Bench::new();
    let img = image(slot::B, 3000);
    b.programming();
    let r = b.request_download(slot::B, img.len());
    let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
    // Past the erase and a few writes: the power fails in a write.
    let at = b.ecu.store.flash().ops().len() + 6;
    b.ecu.store.flash().arm_cut(CutPoint::During(at));
    assert_eq!(b.transfer(&img, block), Err(Vec::new()), "no response");
    assert_eq!(b.ecu.run, Run::Off);
    b.ecu.power_on();
    assert_eq!(b.ecu.run, Run::App(slot::A));
    assert_eq!(b.read(did::APP_SOFTWARE), V1_0_0);
    b.update(&img, slot::B);
    assert_eq!(b.ecu.run, Run::App(slot::B));
    assert_eq!(b.read(did::APP_SOFTWARE), V1_1_0);
}

/// A trial whose self-check fails is not confirmed: the confirm is
/// refused, and the boot core rolls back once its attempts run out.
#[test]
fn an_unhealthy_trial_is_refused_and_rolled_back() {
    let mut b = Bench::new();
    b.update(&image(slot::B, 1000), slot::B);
    assert_eq!(b.ecu.run, Run::App(slot::B));
    b.ecu.car.health.set(Health::Unhealthy);
    assert_eq!(b.ask(&[0x10, 0x03]).unwrap()[..2], [0x50, 0x03]);
    assert_eq!(
        b.routine(routine::CONFIRM),
        negative(sid::ROUTINE_CONTROL, nrc::CONDITIONS_NOT_CORRECT)
    );
    for _ in 0..8 {
        if b.ecu.run == Run::App(slot::A) {
            break;
        }
        assert_eq!(b.ask(&[sid::ECU_RESET, 0x01]), Some(vec![0x51, 0x01]));
        b.wait(50);
    }
    assert_eq!(b.ecu.run, Run::App(slot::A));
    assert_eq!(b.read(did::APP_SOFTWARE), V1_0_0);
}

/// ECUReset 0x60 hands over to the boot core, whose session answers the
/// same UDS (with the same ports) and writes the app.
#[test]
fn the_boot_core_writes_the_app_over_uds_too() {
    let mut b = Bench::new();
    assert_eq!(b.ask(&[sid::ECU_RESET, 0x60]), Some(vec![0x51, 0x60]));
    b.wait(50);
    assert_eq!(b.ecu.run, Run::BootCore(mode::UPDATE));
    assert_eq!(b.read(did::PART_NUMBER), PART_NUMBER);
    b.update(&image(slot::B, 2000), slot::B);
    assert_eq!(b.ecu.run, Run::App(slot::B));
    assert_eq!(b.read(did::APP_SOFTWARE), V1_1_0);
}

/// The block that carries the header's end and the body's start, its
/// index and the block size, after RequestDownload of `img` into slot B;
/// the blocks before it are written.
fn up_to_the_split(b: &mut Bench, img: &[u8]) -> (usize, usize) {
    b.programming();
    let r = b.request_download(slot::B, img.len());
    let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
    let split = 512 / block;
    assert_ne!(512 % block, 0, "a block crosses byte 512");
    for (i, data) in img.chunks(block).enumerate().take(split) {
        let n = i as u8 + 1;
        let td = [&[sid::TRANSFER_DATA, n][..], data].concat();
        assert_eq!(b.ask(&td), Some(vec![0x76, n]));
    }
    (split, block)
}

/// The rest of the blocks from `from`, the exit, the activation and the
/// reset: the body's digest and the new image running.
fn finish(b: &mut Bench, img: &[u8], block: usize, from: usize) {
    for (i, data) in img.chunks(block).enumerate().skip(from) {
        let n = i as u8 + 1;
        let td = [&[sid::TRANSFER_DATA, n][..], data].concat();
        assert_eq!(b.ask(&td), Some(vec![0x76, n]));
    }
    let r = b.ask(&[sid::TRANSFER_EXIT]).unwrap();
    assert_eq!(r[1..], sha256(&img[512..]));
    assert_eq!(b.routine(routine::ACTIVATE), [0x71, 0x01, 0xFF, 0x01]);
    assert_eq!(b.ask(&[sid::ECU_RESET, 0x01]), Some(vec![0x51, 0x01]));
    b.wait(50);
    assert_eq!(b.ecu.run, Run::App(slot::B));
    assert_eq!(b.read(did::APP_SOFTWARE), V1_1_0);
    assert_eq!(
        b.ecu.store.status().slots[slot::B as usize].state,
        SlotState::Trying
    );
}

/// The block across byte 512: its header part is taken (XFER_HDR ends,
/// the header verifies and the slot is erased) and its body part is lost
/// on the way to the session. The tester repeats the block: the server
/// skips the header part the session already has and sends the body part
/// as XFER_DATA from offset 0, where the session's transfer stands; the
/// image is whole, its digest right, and it starts.
#[test]
fn a_repeat_of_the_block_across_the_header_end_skips_what_was_taken() {
    let mut b = Bench::new();
    let img = image(slot::B, 3000);
    let (split, block) = up_to_the_split(&mut b, &img);
    let data = img.chunks(block).nth(split).unwrap();
    let n = split as u8 + 1;
    let td = [&[sid::TRANSFER_DATA, n][..], data].concat();
    let erases = |b: &Bench| {
        let f = b.ecu.store.flash();
        f.ops().iter().filter(|o| o.kind == OpKind::Erase).count()
    };
    let before = erases(&b);
    b.ecu.drop_data = true;
    assert_eq!(
        b.ask(&td),
        Some(negative(sid::TRANSFER_DATA, nrc::GENERAL_REJECT))
    );
    let erased = erases(&b);
    assert!(
        erased > before,
        "the header part was taken and the slot erased"
    );
    // A repeat of the block (the counter not accepted yet): the header
    // part is not sent again (it would be refused as out of range, and
    // nothing is erased again).
    assert_eq!(b.ask(&td), Some(vec![0x76, n]));
    assert_eq!(erases(&b), erased);
    finish(&mut b, &img, block, split + 1);
}

/// The block across byte 512 whose body part fails in the store: the
/// session ends its transfer, so the server ends the download too; the
/// repeated block is out of sequence and a new RequestDownload writes the
/// image whole.
#[test]
fn a_store_failure_after_the_header_part_ends_the_download() {
    let img = image(slot::B, 3000);
    // A twin bench finds the operation that writes the block's body part.
    let mut twin = Bench::new();
    let (split, block) = up_to_the_split(&mut twin, &img);
    let start = twin.ecu.store.flash().ops().len();
    let data = img.chunks(block).nth(split).unwrap();
    let n = split as u8 + 1;
    let td = [&[sid::TRANSFER_DATA, n][..], data].concat();
    assert_eq!(twin.ask(&td), Some(vec![0x76, n]));
    let ops = twin.ecu.store.flash().ops()[start..].to_vec();
    let body_write = ops.iter().rposition(|o| o.kind == OpKind::Write).unwrap();
    assert!(ops[..body_write].iter().any(|o| o.kind == OpKind::Erase));

    let mut b = Bench::new();
    let (_, block) = up_to_the_split(&mut b, &img);
    let at = b.ecu.store.flash().ops().len() + body_write;
    b.ecu.store.flash().arm_failure(at, false);
    assert_eq!(
        b.ask(&td),
        Some(negative(sid::TRANSFER_DATA, nrc::PROGRAMMING_FAILURE))
    );
    assert_eq!(
        b.ask(&td),
        Some(negative(sid::TRANSFER_DATA, nrc::SEQUENCE_ERROR))
    );
    let r = b.request_download(slot::B, img.len());
    assert_eq!(r[..2], [0x74, 0x20]);
    finish(&mut b, &img, block, 0);
    assert_eq!(b.ecu.run, Run::App(slot::B));
}

/// `img` with its header changed by `edit` and signed again with the test
/// key: a header whose signature checks, so its other checks decide.
fn resigned(img: &[u8], edit: impl FnOnce(&mut [u8])) -> Vec<u8> {
    use dagon_format::header::{SIGNED_LEN, SIGN_DOMAIN};
    let mut img = img.to_vec();
    edit(&mut img[..512]);
    let key = KeyPair::from_seed(Seed::new(SEED));
    let signed = [SIGN_DOMAIN, &img[..SIGNED_LEN]].concat();
    let sig = key.sk.sign(signed, None);
    img[SIGNED_LEN..512].copy_from_slice(&sig[..]);
    img
}

/// A download refused when its header is complete (the refusal ends the
/// session's transfer, whatever status answered it): the server's
/// download ends with it. The repeat of the block is out of sequence and
/// the corrected RequestDownload is taken and writes the image whole.
fn a_terminal_header_refusal_ends_the_download(bad: &[u8], declared: usize, code: u8) {
    let good = image(slot::B, 3000);
    let mut b = Bench::new();
    b.programming();
    let r = b.request_download(slot::B, declared);
    assert_eq!(r[..2], [0x74, 0x20], "{r:02X?}");
    let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
    let refused = b.transfer(bad, block).unwrap_err();
    assert_eq!(refused, negative(sid::TRANSFER_DATA, code));
    let split = 512 / block;
    let n = split as u8 + 1;
    let data = bad.chunks(block).nth(split).unwrap();
    let td = [&[sid::TRANSFER_DATA, n][..], data].concat();
    assert_eq!(
        b.ask(&td),
        Some(negative(sid::TRANSFER_DATA, nrc::SEQUENCE_ERROR))
    );
    assert_eq!(
        b.ask(&[sid::TRANSFER_EXIT]),
        Some(negative(sid::TRANSFER_EXIT, nrc::SEQUENCE_ERROR))
    );
    let r = b.request_download(slot::B, good.len());
    assert_eq!(r[..2], [0x74, 0x20], "{r:02X?}");
    finish(&mut b, &good, block, 0);
}

#[test]
fn a_header_with_a_bad_magic_ends_the_download() {
    let bad = resigned(&image(slot::B, 3000), |h| h[0] ^= 0xFF);
    a_terminal_header_refusal_ends_the_download(&bad, bad.len(), nrc::OUT_OF_RANGE);
}

#[test]
fn a_header_of_an_unsupported_version_ends_the_download() {
    let bad = resigned(&image(slot::B, 3000), |h| h[4] = h[4].wrapping_add(1));
    a_terminal_header_refusal_ends_the_download(&bad, bad.len(), nrc::OUT_OF_RANGE);
}

#[test]
fn a_header_with_a_bad_field_ends_the_download() {
    // A reserved field that is not zero: what a broken header copy shows
    // (the format has no CRC of its own; the signature covers it).
    let bad = resigned(&image(slot::B, 3000), |h| h[0x0A] = 1);
    a_terminal_header_refusal_ends_the_download(&bad, bad.len(), nrc::OUT_OF_RANGE);
}

#[test]
fn a_header_whose_size_is_not_the_one_declared_ends_the_download() {
    // RequestDownload declares a shorter image than its header's payload.
    let img = image(slot::B, 3000);
    a_terminal_header_refusal_ends_the_download(&img, img.len() - 100, nrc::OUT_OF_RANGE);
}

/// A slow tester: a TransferData every 4 s, so the whole download takes
/// far longer than DAGON's idle timeout. Each block served keeps the
/// session's transfer (`Agent::tick` runs all the while), so the update
/// ends as one written at full speed.
#[test]
fn a_download_slower_than_the_idle_timeout_completes() {
    let mut b = Bench::new();
    let img = image(slot::B, 3000);
    b.pause = 4000;
    let start = b.now;
    b.update(&img, slot::B);
    assert!(b.now - start > 4 * u64::from(dagon_agent::IDLE_TIMEOUT_MS));
    assert_eq!(b.ecu.run, Run::App(slot::B));
    assert_eq!(b.read(did::APP_SOFTWARE), V1_1_0);
}

/// A tester that asks for STmin 5 ms in its flow control: the node keeps
/// at least that between the consecutive frames of a long response.
#[test]
fn the_node_keeps_the_stmin_the_tester_asks_for() {
    let mut b = Bench::new();
    b.tester = IsoTp::new(0, 5);
    let img = image(slot::B, 1000);
    b.programming();
    let r = b.request_download(slot::B, img.len());
    let block = usize::from(u16::from_be_bytes([r[2], r[3]])) - 2;
    b.transfer(&img, block).unwrap();
    b.heard.clear();
    // RequestTransferExit's response: 33 bytes, a first frame and four
    // consecutive frames.
    let r = b.ask(&[sid::TRANSFER_EXIT]).unwrap();
    assert_eq!(r[1..], sha256(&img[512..]));
    let cf: Vec<u64> = b
        .heard
        .iter()
        .filter(|(_, f)| f[0] >> 4 == 2)
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(cf.len(), 4);
    for pair in cf.windows(2) {
        assert!(pair[1] - pair[0] >= 5, "{cf:?}");
    }
}
