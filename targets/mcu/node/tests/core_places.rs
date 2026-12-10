//! An app's update of its boot core on an MCU whose boot core slots keep
//! their headers detached and whose boot core records go to the core's own
//! log (`LogStore::with_core_places`, the ESP32-S3 under stage0): the store
//! writes the idle slot (body, then its detached header) and its pending
//! record to the core log, where stage0's choice (`bootcore::decide`)
//! reads it and starts the new core on trial; the app log holds no core
//! record.

use std::cell::RefCell;
use std::rc::Rc;

use dagon_agent::Transition;
use dagon_core::boot::{Place, SlotLayout};
use dagon_core::bootcore::{self, Stage0};
use dagon_core::log::{Log, LogLayout, SlotRef};
use dagon_ed25519::Ed25519Compact;
use dagon_format::header::*;
use dagon_format::statelog::{kind, reason};
use dagon_format::{key_id, sha256, Version};
use dagon_node::log_store::{LogMcu, LogStore};
use dagon_port::timeout::{EraseRegion, HeaderPlace, SlotLayout as Erased};
use dagon_port::{Flash, FlashError, FlashRegion, SlotStore};
use dagon_proto::payload::target;
use ed25519_compact::{KeyPair, Seed};

const SEED: [u8; 32] = [3; 32];
const SECTOR: u32 = 0x1000;
const SIZE: u32 = 0x2_0000;

const CORE_LOG: LogLayout = LogLayout {
    faces: [0x0000, 0x2000],
    face_len: 0x2000,
};
const APP_LOG: LogLayout = LogLayout {
    faces: [0x4000, 0x6000],
    face_len: 0x2000,
};
/// Two boot core slots, each header in its own sector.
static CORES: [Place; 2] = [
    Place::detached(0x8000, 0x1_0000, 0x4000),
    Place::detached(0x9000, 0x1_4000, 0x4000),
];
static APPS: [Place; 1] = [Place::detached(0xA000, 0x1_8000, 0x4000)];
const GEOMETRY: [FlashRegion; 1] = [FlashRegion {
    start: 0,
    len: SIZE,
    erase_size: SECTOR,
    write_size: 4,
    erased_value: 0xFF,
}];
static REGIONS: [EraseRegion; 1] = [EraseRegion {
    start: 0,
    len: SIZE,
    unit: SECTOR,
    unit_max_ms: 400,
}];

enum Mcu {}

impl LogMcu for Mcu {
    const WRITE_UNIT: usize = 4;
    const ERASED: u8 = 0xFF;
    const TRIAL_ATTEMPTS: u8 = 3;
    const SLOT_LAYOUTS: &'static [Erased] = &[
        Erased {
            target: target::APP,
            slot: 0,
            start: 0x1_8000,
            capacity: 0x4000,
            header: HeaderPlace::Detached { at: 0xA000 },
        },
        Erased {
            target: target::BOOTCORE,
            slot: 0,
            start: 0x1_0000,
            capacity: 0x4000,
            header: HeaderPlace::Detached { at: 0x8000 },
        },
        Erased {
            target: target::BOOTCORE,
            slot: 1,
            start: 0x1_4000,
            capacity: 0x4000,
            header: HeaderPlace::Detached { at: 0x9000 },
        },
    ];
    const STAGE0: Option<(u32, u32)> = None;
}

/// The flash, shared by the store and the test.
#[derive(Clone)]
struct Mem(Rc<RefCell<Vec<u8>>>);

impl Flash for Mem {
    fn geometry(&self) -> &[FlashRegion] {
        &GEOMETRY
    }
    fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        let a = addr as usize;
        let m = self.0.borrow();
        buf.copy_from_slice(m.get(a..a + buf.len()).ok_or(FlashError::Range)?);
        Ok(())
    }
    fn erase(&mut self, addr: u32, len: u32) -> Result<(), FlashError> {
        let a = addr as usize;
        self.0
            .borrow_mut()
            .get_mut(a..a + len as usize)
            .ok_or(FlashError::Range)?
            .fill(0xFF);
        Ok(())
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), FlashError> {
        let a = addr as usize;
        let mut m = self.0.borrow_mut();
        let to = m.get_mut(a..a + data.len()).ok_or(FlashError::Range)?;
        for (t, d) in to.iter_mut().zip(data) {
            *t &= d;
        }
        Ok(())
    }
}

/// A boot core image for slot `s`, signed under [`SEED`].
fn core(s: u8, minor: u8) -> Vec<u8> {
    let body = vec![minor; 1000];
    let kp = KeyPair::from_seed(Seed::new(SEED));
    let mut h = ImageHeader {
        image_kind: image_kind::BOOTCORE,
        port_kind: port_kind::SELF_BOOT,
        mcu_id: McuId::of_name("test"),
        slot_binding: s,
        placement: placement::DETACHED,
        load_addr: CORES[usize::from(s)].body,
        payload_size: body.len() as u32,
        version: Version::new(1, minor, 0),
        build_flags: build_flags::TEST_KEY,
        release_seq: 1,
        min_bootcore_version: Version::new(0, 0, 0),
        payload_sha256: sha256(&body),
        key_id: key_id(&kp.pk),
        target_tag: [0; 16],
        proto_version: 1,
        capabilities: 0,
        signature: [0; 64],
    };
    let msg = [SIGN_DOMAIN, &h.to_bytes()[..SIGNED_LEN]].concat();
    h.signature = *kp.sk.sign(msg, None);
    [&h.to_bytes()[..], &body].concat()
}

fn at(img: &[u8], s: u8) -> SlotRef {
    let raw: &[u8; HEADER_SIZE] = img[..HEADER_SIZE].try_into().unwrap();
    SlotRef {
        slot: s,
        version: ImageHeader::parse(raw).unwrap().version,
        digest16: header_digest16(raw),
    }
}

/// A node as its first write leaves it: core A in its slot, provisioned in
/// the core log; an empty app log.
fn installed() -> Mem {
    let mut f = Mem(Rc::new(RefCell::new(vec![0xFF; SIZE as usize])));
    let a = core(0, 1);
    f.write(CORES[0].header, &a[..HEADER_SIZE]).unwrap();
    f.write(CORES[0].body, &a[HEADER_SIZE..]).unwrap();
    let mut log = Log::load_or_create(&mut f, &CORE_LOG).unwrap();
    log.append_core(&mut f, kind::PROVISION, at(&a, 0), reason::NONE)
        .unwrap();
    Log::load_or_create(&mut f, &APP_LOG).unwrap();
    f
}

fn store(f: &Mem) -> LogStore<Mem, Mcu> {
    LogStore::<Mem, Mcu>::load(
        f.clone(),
        &APP_LOG,
        SlotLayout { slots: &APPS },
        &REGIONS,
        0,
    )
    .unwrap()
    .with_core_places(&CORES, &CORE_LOG, true)
}

fn stage0_starts(f: &Mem) -> u8 {
    let at = Stage0 {
        log: &CORE_LOG,
        slots: &CORES,
        max: Mcu::TRIAL_ATTEMPTS,
        mcu_id: McuId::of_name("test"),
    };
    let verifier = Ed25519Compact::new(*KeyPair::from_seed(Seed::new(SEED)).pk);
    bootcore::decide(
        &mut f.clone(),
        &at,
        bootcore::CLEARED,
        &verifier,
        &mut bootcore::NoDiag,
    )
    .expect("a boot core starts")
    .slot
}

#[test]
fn the_app_writes_the_idle_core_slot_and_stage0_starts_it_on_trial() {
    let f = installed();
    assert_eq!(stage0_starts(&f), 0);
    let mut s = store(&f);
    let st = s.target_status(target::BOOTCORE).unwrap();
    assert_eq!((st.active, st.confirmed), (0, 0));
    let img = core(1, 2);
    let (hdr, body) = img.split_at(HEADER_SIZE);
    let hdr: &[u8; HEADER_SIZE] = hdr.try_into().unwrap();
    let t = Transition::for_store_tests();
    s.erase(target::BOOTCORE, 1, body.len() as u32, &t).unwrap();
    for (i, c) in body.chunks(256).enumerate() {
        s.write(target::BOOTCORE, 1, (i * 256) as u32, c, &t)
            .unwrap();
    }
    s.write_target_header(target::BOOTCORE, 1, hdr, &t).unwrap();
    s.set_target_pending(target::BOOTCORE, 1, hdr, &t).unwrap();

    // The header in its own sector, the body at the slot's start.
    let m = f.0.borrow().clone();
    assert_eq!(&m[0x9000..0x9000 + HEADER_SIZE], &hdr[..]);
    assert_eq!(&m[0x1_4000..0x1_4000 + body.len()], body);
    // The pending core is in the core log, not in the app's.
    let mut g = f.clone();
    let core_log = Log::load(&mut g, &CORE_LOG).unwrap();
    assert_eq!(core_log.core.pending.map(|r| r.slot), Some(1));
    let app_log = Log::load(&mut g, &APP_LOG).unwrap();
    assert_eq!(app_log.core.pending, None);
    assert_eq!(stage0_starts(&f), 1);
}

#[test]
fn without_a_core_log_the_store_takes_no_core() {
    let f = installed();
    // Both faces of the core log lost.
    for face in CORE_LOG.faces {
        f.clone().erase(face, CORE_LOG.face_len).unwrap();
    }
    let mut s = store(&f);
    assert!(s.target_status(target::BOOTCORE).is_none());
    let t = Transition::for_store_tests();
    assert!(s.erase(target::BOOTCORE, 1, 100, &t).is_err());
}
