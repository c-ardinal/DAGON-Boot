//! One bit of the flash turns over while the node is off (a cell that lost
//! its charge, a write disturbed), on the ESP32-S3 in stage0's layout
//! (stage0/src/layout.rs, checked on the board): in the boot core's and
//! both apps' detached headers and bodies and in the written part of both
//! logs. Stage0's decision (`dagon_core::bootcore::start_handed`, with and
//! without the boot core's request for the app) never starts the image
//! holding the changed bit, and nothing panics. Starting nothing is
//! allowed: a node whose only boot core and confirmed app hold the change
//! has nothing left to start. Every bit of every log byte, and of the
//! images in the installed state; in the other states one bit of each image
//! byte, the bit moving with the byte (`DAGON_EXPLORE_BITS=all`: every bit
//! there too). The same check on the
//! other MCUs is `an_image_with_a_flipped_bit_is_never_started` in their
//! tests/explore.rs.

#[allow(dead_code)]
#[path = "../stage0/src/layout.rs"]
mod layout;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ops::Range;

use dagon_core::boot::Place;
use dagon_core::bootcore::{
    start_handed, Apps, CoreFail, Handed, NoCore, NoDiag, Stage0, CLEARED, START_APP,
};
use dagon_core::log::{Log, LogLayout, SlotRef};
use dagon_ed25519::Ed25519Small;
use dagon_format::header::*;
use dagon_format::statelog::{kind, reason};
use dagon_format::{key_id, sha256, Version};
use dagon_mcu_esp32s3::{MCU_ID, TRIAL_ATTEMPTS};
use dagon_port::{Flash, FlashError, FlashRegion};
use ed25519_compact::{KeyPair, Seed};

/// RFC 8032 section 7.1 TEST 1 key (public test data).
const SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];
const TAG: [u8; 16] = target_tag("esp-flips");
const SECTOR: u32 = 0x1000;
/// The body length of every test image.
const BODY: usize = 1024;

/// The 16 MiB flash, sector by sector; an absent sector is erased.
#[derive(Clone, Default)]
struct Mem(BTreeMap<u32, Vec<u8>>);

impl Mem {
    fn byte(&self, at: u32) -> u8 {
        self.0
            .get(&(at / SECTOR))
            .map_or(0xFF, |s| s[(at % SECTOR) as usize])
    }
    fn set(&mut self, at: u32, b: u8) {
        let s = self
            .0
            .entry(at / SECTOR)
            .or_insert_with(|| vec![0xFF; SECTOR as usize]);
        s[(at % SECTOR) as usize] = b;
    }
    fn put(&mut self, at: u32, data: &[u8]) {
        for (i, b) in data.iter().enumerate() {
            self.set(at + i as u32, *b);
        }
    }
    fn check(at: u32, len: usize) -> Result<(), FlashError> {
        (u64::from(at) + len as u64 <= 0x100_0000)
            .then_some(())
            .ok_or(FlashError::Range)
    }
}

impl Flash for Mem {
    fn geometry(&self) -> &[FlashRegion] {
        &[]
    }
    fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        Self::check(addr, buf.len())?;
        let mut at = addr;
        for chunk in buf.chunks_mut(SECTOR as usize) {
            // A sector at a time: the part of `chunk` in at's sector, then the rest.
            let off = (at % SECTOR) as usize;
            let n = chunk.len().min(SECTOR as usize - off);
            let (head, tail) = chunk.split_at_mut(n);
            for (part, from) in [(head, at), (tail, at + n as u32)] {
                let o = (from % SECTOR) as usize;
                match self.0.get(&(from / SECTOR)) {
                    Some(s) => part.copy_from_slice(&s[o..o + part.len()]),
                    None => part.fill(0xFF),
                }
            }
            at += chunk.len() as u32;
        }
        Ok(())
    }
    fn erase(&mut self, addr: u32, len: u32) -> Result<(), FlashError> {
        Self::check(addr, len as usize)?;
        if !addr.is_multiple_of(SECTOR) || !len.is_multiple_of(SECTOR) {
            return Err(FlashError::Align);
        }
        for s in addr / SECTOR..(addr + len) / SECTOR {
            self.0.remove(&s);
        }
        Ok(())
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), FlashError> {
        Self::check(addr, data.len())?;
        if !addr.is_multiple_of(4) || !data.len().is_multiple_of(4) {
            return Err(FlashError::Align);
        }
        if (0..data.len()).any(|i| self.byte(addr + i as u32) != 0xFF) {
            return Err(FlashError::Hw);
        }
        self.put(addr, data);
        Ok(())
    }
}

/// An ESP image's entry point is its body, as stage0 takes it.
fn at_body(_: [u8; 8], body: u32) -> u32 {
    body
}

const STAGE0: Stage0<'static> = Stage0 {
    log: &layout::CORE_LOG,
    slots: &layout::CORE_PLACES,
    max: TRIAL_ATTEMPTS,
    mcu_id: MCU_ID,
};

fn apps() -> Apps<'static> {
    Apps {
        log: &layout::APP_LOG,
        slots: &layout::APP_PLACES,
        target_tag: TAG,
        entry: at_body,
    }
}

fn verifier() -> Ed25519Small {
    Ed25519Small::new(*KeyPair::from_seed(Seed::new(SEED)).pk)
}

/// A signed image of kind `image` for slot `slot`, written at `place`.
fn install(m: &mut Mem, place: Place, slot: u8, image: u8, minor: u8) -> SlotRef {
    let kp = KeyPair::from_seed(Seed::new(SEED));
    let body: Vec<u8> = (0..BODY as u32)
        .map(|i| (i.wrapping_mul(31) ^ u32::from(minor)) as u8)
        .collect();
    let core = image == image_kind::BOOTCORE;
    let mut h = ImageHeader {
        image_kind: image,
        port_kind: port_kind::SELF_BOOT,
        mcu_id: MCU_ID,
        slot_binding: slot,
        placement: place.placement,
        load_addr: place.body,
        payload_size: BODY as u32,
        version: Version::new(1, minor, 0),
        build_flags: if core {
            build_flags::VERIFY_ENFORCED
        } else {
            build_flags::TEST_KEY
        },
        release_seq: 1,
        min_bootcore_version: Version::new(1, 0, 0),
        payload_sha256: sha256(&body),
        key_id: key_id(&kp.pk),
        target_tag: TAG,
        proto_version: 1,
        capabilities: if core {
            capabilities::SIG_VERIFIER
        } else {
            capabilities::CONFIRM_BY_HUB
        },
        signature: [0; 64],
    };
    let msg = [SIGN_DOMAIN, &h.to_bytes()[..SIGNED_LEN]].concat();
    h.signature = *kp.sk.sign(msg, None);
    let hdr = h.to_bytes();
    m.put(place.header, &hdr);
    m.put(place.body, &body);
    SlotRef {
        slot,
        version: h.version,
        digest16: header_digest16(&hdr),
    }
}

/// The bytes of the image at `place`: its header and its body.
fn extent(place: Place) -> [Range<u32>; 2] {
    [
        place.header..place.header + HEADER_SIZE as u32,
        place.body..place.body + BODY as u32,
    ]
}

/// One of the states an update passes through.
#[derive(Clone, Copy, Debug)]
enum Way {
    /// The boot core and app A, both confirmed.
    Installed,
    /// App B written and pending.
    Pending,
    /// App B confirmed after its trial.
    Confirmed,
    /// App A confirmed and no boot core record (a core never written).
    NoCore,
}

fn state(way: Way) -> Mem {
    let mut m = Mem::default();
    if !matches!(way, Way::NoCore) {
        let c = install(&mut m, layout::CORE_PLACES[0], 0, image_kind::BOOTCORE, 0);
        let mut log = Log::load_or_create(&mut m, &layout::CORE_LOG).unwrap();
        log.append_core(&mut m, kind::PROVISION, c, reason::NONE)
            .unwrap();
    }
    let a = install(&mut m, layout::APP_PLACES[0], 0, image_kind::APP, 1);
    let mut log = Log::load_or_create(&mut m, &layout::APP_LOG).unwrap();
    log.append(&mut m, kind::PROVISION, a, reason::NONE)
        .unwrap();
    if matches!(way, Way::Pending | Way::Confirmed) {
        let b = install(&mut m, layout::APP_PLACES[1], 1, image_kind::APP, 2);
        log.append(&mut m, kind::SLOT_PENDING, b, reason::NONE)
            .unwrap();
        if matches!(way, Way::Confirmed) {
            log.append(&mut m, kind::CONFIRMED, b, reason::NONE)
                .unwrap();
        }
    }
    m
}

/// Stage0's decision over `m` with the cell holding `cell`.
fn decide(m: &mut Mem, cell: [u32; 2]) -> Result<Handed, NoCore<CoreFail>> {
    let cell = Cell::new(cell);
    let write = |i: usize, w: u32| {
        let mut v = cell.get();
        v[i] = w;
        cell.set(v);
    };
    start_handed(
        m,
        (&STAGE0, &apps()),
        (|| cell.get(), write),
        &verifier(),
        &mut NoDiag,
    )
}

/// The written part of each face of `log`, with the room of the next
/// records after it.
fn written(m: &Mem, log: &LogLayout) -> Vec<Range<u32>> {
    log.faces
        .iter()
        .map(|&start| {
            let end = (start..start + log.face_len)
                .rev()
                .find(|a| m.byte(*a) != 0xFF)
                .map_or(start, |a| a + 1);
            start..(end + 64).min(start + log.face_len)
        })
        .collect()
}

#[test]
fn the_states_start_what_they_should_before_any_bit_turns() {
    let app = |slot: u8, trial: bool| Handed::App {
        slot,
        body: layout::APP_PLACES[usize::from(slot)].body,
        trial,
    };
    for (way, request, want) in [
        (Way::Installed, START_APP, app(0, false)),
        (Way::Pending, START_APP, app(1, true)),
        (Way::Confirmed, START_APP, app(1, false)),
        (Way::NoCore, CLEARED, app(0, false)),
    ] {
        assert_eq!(decide(&mut state(way), request), Ok(want), "{way:?}");
    }
    for way in [Way::Installed, Way::Pending, Way::Confirmed] {
        assert!(
            matches!(decide(&mut state(way), CLEARED), Ok(Handed::Core(s)) if s.slot == 0),
            "{way:?}: the boot core starts"
        );
    }
}

#[test]
fn an_image_with_a_flipped_bit_is_never_started() {
    let all = std::env::var("DAGON_EXPLORE_BITS").is_ok_and(|v| v == "all");
    let places: Vec<Place> = layout::CORE_PLACES
        .iter()
        .chain(&layout::APP_PLACES)
        .copied()
        .collect();
    // One thread for the logs and one for each image, in each state: the
    // flips are independent.
    let counts: Vec<(usize, usize)> = std::thread::scope(|scope| {
        let mut runs = Vec::new();
        for way in [Way::Installed, Way::Pending, Way::Confirmed, Way::NoCore] {
            let m = state(way);
            let mut logs = written(&m, &layout::CORE_LOG);
            logs.extend(written(&m, &layout::APP_LOG));
            let images = all || matches!(way, Way::Installed);
            let mut groups = vec![(logs, true)];
            groups.extend(places.iter().map(|p| (extent(*p).to_vec(), images)));
            for (sites, each) in groups {
                let m = m.clone();
                runs.push(scope.spawn(move || flip(way, &m, &sites, each)));
            }
        }
        runs.into_iter()
            .map(|r| r.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    let (flips, halts) = counts.iter().fold((0, 0), |(f, h), (a, b)| (f + a, h + b));
    println!("{flips} decisions over a flipped bit, {halts} left stage0 nothing to start");
}

/// The flips of [`an_image_with_a_flipped_bit_is_never_started`] in the
/// bytes `sites` of state `way` (`m`), every bit of each byte when `each`:
/// the decisions taken and how many started nothing.
fn flip(way: Way, m: &Mem, sites: &[Range<u32>], each: bool) -> (usize, usize) {
    let (mut flips, mut halts) = (0usize, 0usize);
    for at in sites.iter().flat_map(|r| r.clone()) {
        let bits = if each {
            0..8u8
        } else {
            (at % 8) as u8..(at % 8) as u8 + 1
        };
        for bit in bits {
            let mut changed = m.clone();
            changed.set(at, changed.byte(at) ^ (1 << bit));
            for request in [CLEARED, START_APP] {
                flips += 1;
                let what = format!("{way:?}, cell {request:x?}: bit {bit} of byte {at:#x}");
                let holds = |p: Place| extent(p).iter().any(|r| r.contains(&at));
                match decide(&mut changed.clone(), request) {
                    Ok(Handed::Core(s)) => assert!(
                        !holds(layout::CORE_PLACES[usize::from(s.slot)]),
                        "{what}: stage0 starts the changed boot core"
                    ),
                    Ok(Handed::App { slot, .. }) => assert!(
                        !holds(layout::APP_PLACES[usize::from(slot)]),
                        "{what}: stage0 starts the changed app"
                    ),
                    Err(_) => halts += 1,
                }
            }
        }
    }
    (flips, halts)
}
