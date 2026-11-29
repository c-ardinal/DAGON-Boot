//! SimStore: the agent's receiver over a SimFlash with a kind S layout
//! (inline headers, one state log face), plus the boot decision made at reset.
//! The log is folded and mapped to STATUS by dagon-core
//! (`LogState::apply`, `LogState::status`), as every kind S store does, and
//! the boot decision writes the records the real boot core writes.
//! A clone is another handle on the same flash: the agent holds one, the
//! simulated board (its boot core, ROM loader, power) another.

use dagon_port::{SlotStore, StoreError};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::flash::SimFlash;
use crate::mcu::simulated_mcu;
use dagon_agent::Transition;
use dagon_core::boot::Place;
use dagon_core::bootcore::{
    check_inline, choose, confirmed_app, read_state, settle_log, Apps, Cell, CoreFail, MustReset,
    Settled, CLEARED,
};
use dagon_core::log::{trial_room, Log, LogLayout, LogState, SlotRef};
use dagon_ed25519::Ed25519Compact;
use dagon_format::header::{
    self, build_flags, capabilities, image_kind, placement, port_kind, slot_binding, ImageHeader,
    McuId, HEADER_SIZE,
};
use dagon_format::statelog::{self, kind, reason, FaceHeader, Record, RECORD_SIZE};
use dagon_format::{sha256, stage0, Version};
use dagon_port::{Flash, FlashError, FlashRegion};
use dagon_proto::payload::{target, Isolation, Peer, PeerLog, SlotInfo, SlotState, StatusResp};

/// The version of the stage0 a provisioned layout with boot core slots
/// carries (its mark at [`STAGE0_MARK_AT`] of the `bootcore` region).
pub const STAGE0_VERSION: Version = Version::new(1, 0, 0);
/// Offset of that mark: after the region's 4-byte presence marker.
pub const STAGE0_MARK_AT: u32 = 4;

/// Where things live in a node's flash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The id of the MCU definition this layout models.
    pub mcu: &'static str,
    /// That definition, when the layout was made from one given
    /// ([`Layout::of_definition`]: a project's own, its overrides included);
    /// `None`: the built-in definition of `mcu`.
    pub def: Option<&'static dagon_topology::defs::McuDef>,
    /// Boot core region; all-erased means the chip has nothing to run.
    pub bootcore: (u32, u32),
    /// State log face (one erase unit).
    pub log: (u32, u32),
    /// APP slots, index = slot (A, then B when the MCU definition gives
    /// one): (start, length), header inline at the slot start, body at +512.
    pub slots: &'static [(u32, u32)],
    /// Factory (spare) slot, reported as STATUS slot 2: the recovery
    /// agent's slot (transfer target AGENT, header inline in this model),
    /// first written by [`SimStore::provision_factory`]; never a boot
    /// target here.
    pub factory: Option<(u32, u32)>,
    /// Boot core slots behind a stage0, as the MCU definition's `bootcore`
    /// slots declare them (one or two); `None`: the boot core is the
    /// `bootcore` region alone.
    pub cores: Option<Cores>,
}

/// Boot core slots (header inline at the slot start) and their log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cores {
    /// Index = slot (A, then B when there is one).
    pub slots: &'static [(u32, u32)],
    pub log: LogLayout,
}

impl Layout {
    /// The kind S layout built-in MCU definition `mcu` gives: `[layout]
    /// stage0` as the `bootcore` region, the first `app_log` face as `log`,
    /// the app slots, the agent slot as `factory`, and the boot core slots
    /// with `bootcore_log` as `cores`; for a definition with a partition
    /// table and no stage0, the layout its partitions give
    /// ([`Layout::of_partitions`]). Panics for an MCU the built-in
    /// definitions lack or that gives neither.
    pub fn of(mcu: &str) -> Layout {
        static MADE: Mutex<Vec<Layout>> = Mutex::new(Vec::new());
        let mut made = MADE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(l) = made.iter().find(|l| l.mcu == mcu) {
            return *l;
        }
        let l = Layout::of_def(simulated_mcu(mcu))
            .unwrap_or_else(|| panic!("no layout the simulator models in MCU definition {mcu}"));
        made.push(l);
        l
    }

    /// [`Layout::of`] for one definition; `None` without a stage0 and an
    /// app log, or the partitions [`Layout::of_partitions`] reads.
    fn of_def(m: &'static dagon_topology::defs::McuDef) -> Option<Layout> {
        use dagon_topology::defs::ImageKind;
        let (Some(stage0), Some(app_log)) = (m.layout.stage0, m.layout.app_log) else {
            return Layout::of_partitions(m);
        };
        let slots_of = |kind: ImageKind| -> &'static [(u32, u32)] {
            let mut v: Vec<_> = m.slots.iter().filter(|s| s.image == kind).collect();
            v.sort_by_key(|s| s.binding.wire());
            Box::leak(v.iter().map(|s| (s.start, s.size)).collect())
        };
        let cores = slots_of(ImageKind::Bootcore);
        Some(Layout {
            mcu: m.id.as_str(),
            def: None,
            bootcore: (stage0.at, stage0.size),
            log: (app_log.faces[0], app_log.face_size),
            slots: slots_of(ImageKind::App),
            factory: slots_of(ImageKind::Agent).first().copied(),
            cores: match (cores.is_empty(), m.layout.bootcore_log) {
                (false, Some(l)) => Some(Cores {
                    slots: cores,
                    log: LogLayout {
                        faces: l.faces,
                        face_len: l.face_size,
                    },
                }),
                _ => None,
            },
        })
    }

    /// The layout a definition whose boot stage is the vendor's gives
    /// through its partition table (ESP-IDF's names), simplified to kind S
    /// semantics: the app slots are the app slot's partition and the other
    /// `ota_N` partitions, in flash order (header inline at the slot start
    /// in this model); `factory` is the agent slot's partition; `bootcore`
    /// is the flash before the first partition, where the vendor's loader
    /// and the table are. The definition names no state log, since the
    /// vendor's boot stage selects by `otadata`: the model keeps its log
    /// in the first erase unit of that partition. `None` without those
    /// partitions.
    fn of_partitions(m: &'static dagon_topology::defs::McuDef) -> Option<Layout> {
        use dagon_topology::defs::ImageKind;
        let region = |kind: ImageKind| {
            let s = m.slots.iter().find(|s| s.image == kind)?;
            Some((s.start, s.size))
        };
        let app = region(ImageKind::App)?;
        let mut slots: Vec<(u32, u32)> = m
            .partition_table
            .iter()
            .filter(|p| p.name.starts_with("ota_"))
            .map(|p| (p.offset, p.size))
            .collect();
        if !slots.contains(&app) {
            slots.push(app);
        }
        slots.sort_unstable();
        let otadata = m.partition_table.iter().find(|p| p.name == "otadata")?;
        let unit = m
            .execution
            .as_ref()?
            .erase_regions
            .iter()
            .find(|r| (r.start..r.start + r.len).contains(&otadata.offset))?
            .unit;
        let first = m.partition_table.iter().map(|p| p.offset).min()?;
        Some(Layout {
            mcu: m.id.as_str(),
            def: None,
            bootcore: (0, first),
            log: (otadata.offset, unit),
            slots: Box::leak(slots.into_boxed_slice()),
            factory: region(ImageKind::Agent),
            cores: None,
        })
    }

    /// The layout the given definition `def` gives (a project's own, its
    /// overrides included), as [`Layout::of`] reads a built-in one; `None`
    /// when it gives none the simulator models. The simulated node reads
    /// its boot attempts, ROM loader address and erase plan from `def`,
    /// which is kept for the rest of the program.
    pub fn of_definition(def: &dagon_topology::defs::McuDef) -> Option<Layout> {
        let def: &'static dagon_topology::defs::McuDef = Box::leak(Box::new(def.clone()));
        Layout::of_def(def).map(|l| Layout {
            def: Some(def),
            ..l
        })
    }

    /// The definition the layout models.
    pub fn definition(&self) -> &'static dagon_topology::defs::McuDef {
        self.def.unwrap_or_else(|| simulated_mcu(self.mcu))
    }
}

impl Layout {
    /// Boots the modelled boot stage gives a pending image: the MCU
    /// definition's `[watchdog] trial_attempts`.
    pub fn trial_attempts(&self) -> u8 {
        match self.def {
            Some(d) => d.watchdog.map(|w| w.trial_attempts).unwrap_or_else(|| {
                panic!("MCU definition {} has no [watchdog] trial_attempts", d.id)
            }),
            None => trial_attempts(self.mcu),
        }
    }
}

/// `[watchdog] trial_attempts` of MCU definition `mcu`.
pub fn trial_attempts(mcu: &str) -> u8 {
    dagon_topology::defs::Registry::builtin()
        .mcu(mcu)
        .and_then(|m| m.watchdog)
        .map(|w| w.trial_attempts)
        .unwrap_or_else(|| panic!("MCU definition {mcu} has no [watchdog] trial_attempts"))
}

/// `[[relay_link]]` of MCU definition `mcu`: the links its relay reaches
/// nodes over.
pub fn relay_links(mcu: &str) -> Vec<dagon_port::RelayLinkDef> {
    simulated_mcu(mcu).relay_link_defs()
}

/// The relay link id MCU definition `mcu` gives its port `port`.
pub fn relay_link_id(mcu: &str, port: &str) -> u8 {
    let m = simulated_mcu(mcu);
    let index = m
        .port(port)
        .unwrap_or_else(|| panic!("MCU definition {mcu} has no port {port}"))
        .index;
    m.relay_link_defs()
        .iter()
        .find(|l| l.port == index)
        .unwrap_or_else(|| panic!("MCU definition {mcu} relays over no link on {port}"))
        .id
}

/// The flash as a driver that programs any length at any address shows it
/// (the RP2040's does, by pages): writes are padded to whole write units,
/// the bytes around them rewritten with their current value.
struct Paged<'a>(MutexGuard<'a, SimFlash>);

impl Flash for Paged<'_> {
    fn geometry(&self) -> &[FlashRegion] {
        self.0.geometry()
    }
    fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        self.0.read(addr, buf)
    }
    fn erase(&mut self, addr: u32, len: u32) -> Result<(), FlashError> {
        self.0.erase(addr, len)
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), FlashError> {
        if data.is_empty() {
            return Ok(());
        }
        let ws = self.0.unit_at(addr).ok_or(FlashError::Range)?.write_size as usize;
        let start = addr as usize / ws * ws;
        let mut buf = vec![0xFF; (addr as usize + data.len()).div_ceil(ws) * ws - start];
        self.0.read(start as u32, &mut buf)?;
        buf[addr as usize - start..][..data.len()].copy_from_slice(data);
        self.0.write(start as u32, &buf)
    }
}

/// What the boot core decided at reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boot {
    /// Runs this slot (trying or confirmed).
    Run(u8),
    /// Nothing valid to run: the chip stays silent.
    Nothing,
}

#[derive(Clone)]
pub struct SimStore {
    flash: Arc<Mutex<SimFlash>>,
    pub layout: Layout,
    pubkey: [u8; 32],
    /// The boot core trial cell (retained memory: kept through resets,
    /// cleared by a power loss, [`SimStore::power_lost`]).
    cell: Arc<Mutex<[u32; 2]>>,
    /// A boot core of this version fails its own check (cannot start the
    /// app), as a broken new core does.
    pub broken_core: Option<Version>,
    /// The MCU id and node tag stage0 is built with, for the app it starts
    /// when no boot core may; `None`: it starts none (a stage0 built
    /// without a node tag).
    pub stage0_node: Option<(McuId, [u8; 16])>,
    /// The APP slot the last reset started (`slot::NONE`: none), as the
    /// running app knows its own slot; STATUS reports it as the active one.
    running: Arc<AtomicU8>,
    /// VERSION's isolation value, shared by every clone (the node's MCU
    /// definition's, [`crate::node::SimNode::set_isolation`]).
    isolation: Arc<Mutex<Option<Isolation>>>,
}

impl Default for SimStore {
    fn default() -> Self {
        SimStore::new(SimFlash::new(&[], 0), Layout::of("stm32f401re"), [0; 32])
    }
}

impl SimStore {
    pub fn new(flash: SimFlash, layout: Layout, pubkey: [u8; 32]) -> Self {
        SimStore {
            flash: Arc::new(Mutex::new(flash)),
            layout,
            pubkey,
            cell: Arc::new(Mutex::new(CLEARED)),
            broken_core: None,
            stage0_node: None,
            running: Arc::new(AtomicU8::new(statelog::slot::NONE)),
            isolation: Arc::default(),
        }
    }

    /// VERSION reports `i` from now on.
    pub fn set_isolation(&self, i: Option<Isolation>) {
        *self
            .isolation
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = i;
    }

    /// Power was lost: retained memory (the trial cell) is gone.
    pub fn power_lost(&mut self) {
        *self.cell.lock().unwrap_or_else(PoisonError::into_inner) = CLEARED;
    }

    fn cell(&self) -> MutexGuard<'_, [u32; 2]> {
        self.cell.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A store over a copy of this one's flash (a second, independent
    /// device in the same state).
    pub fn snapshot(&self) -> SimStore {
        SimStore {
            stage0_node: self.stage0_node,
            running: Arc::new(AtomicU8::new(self.running.load(Ordering::Relaxed))),
            isolation: Arc::new(Mutex::new(
                *self
                    .isolation
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            )),
            ..SimStore::new(self.flash().clone(), self.layout, self.pubkey)
        }
    }

    /// The flash, shared with every clone of this store.
    pub fn flash(&self) -> MutexGuard<'_, SimFlash> {
        self.flash.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn region(&self, t: u8, slot: u8) -> Result<(u32, u32), StoreError> {
        match t {
            target::APP => {
                let &(a, l) = self
                    .layout
                    .slots
                    .get(usize::from(slot))
                    .ok_or(StoreError::Unsupported)?;
                Ok((a + HEADER_SIZE as u32, l - HEADER_SIZE as u32))
            }
            target::BOOTCORE => {
                let c = self.layout.cores.ok_or(StoreError::Unsupported)?;
                let &(a, l) = c
                    .slots
                    .get(usize::from(slot))
                    .ok_or(StoreError::Unsupported)?;
                Ok((a + HEADER_SIZE as u32, l - HEADER_SIZE as u32))
            }
            target::AGENT if slot == 2 => {
                let (a, l) = self.layout.factory.ok_or(StoreError::Unsupported)?;
                Ok((a + HEADER_SIZE as u32, l - HEADER_SIZE as u32))
            }
            _ => Err(StoreError::Unsupported),
        }
    }

    /// The app's slots by number, then the factory slot (STATUS slot 2).
    fn slot_base(&self, slot: u8) -> Option<u32> {
        match slot {
            statelog::slot::FACTORY => self.layout.factory.map(|f| f.0),
            s => self.layout.slots.get(usize::from(s)).map(|s| s.0),
        }
    }

    fn header_at(&mut self, slot: u8) -> Option<[u8; HEADER_SIZE]> {
        let mut h = [0u8; HEADER_SIZE];
        self.flash().read(self.slot_base(slot)?, &mut h).ok()?;
        ImageHeader::parse(&h).ok().map(|_| h)
    }

    /// Face generation (0 = no valid face), record places used (torn ones
    /// included) and the valid records.
    fn records(&mut self) -> (u32, usize, Vec<Record>) {
        let (base, len) = self.layout.log;
        let mut buf = vec![0u8; len as usize];
        if self.flash().read(base, &mut buf).is_err() {
            return (0, 0, Vec::new());
        }
        let face: [u8; 32] = buf[..32].try_into().expect("32");
        let Ok(fh) = FaceHeader::parse(&face) else {
            return (0, 0, Vec::new());
        };
        let used: Vec<&[u8; RECORD_SIZE]> = buf[statelog::FACE_HEADER_SIZE..]
            .chunks_exact(RECORD_SIZE)
            .map(|c| <&[u8; RECORD_SIZE]>::try_from(c).expect("32"))
            .take_while(|c| !Record::is_erased(c))
            .collect();
        let recs = used.iter().filter_map(|c| Record::parse(c).ok()).collect();
        (fh.generation, used.len(), recs)
    }

    /// Appends one record (writing the face header first on a blank face).
    pub fn append(&mut self, rec: Record) -> Result<(), StoreError> {
        let (base, len) = self.layout.log;
        let (gen, used, recs) = self.records();
        if gen == 0 {
            self.flash()
                .erase(base, len)
                .map_err(|_| StoreError::Flash)?;
            let fh = FaceHeader { generation: 1 }.to_bytes();
            self.program(base, &fh)?;
        }
        let at = base as usize + statelog::FACE_HEADER_SIZE + used * RECORD_SIZE;
        // One face, no compaction: a full face fails the append.
        if at + RECORD_SIZE > (base + len) as usize {
            return Err(StoreError::Flash);
        }
        let seq = recs.last().map_or(1, |r| r.seq + 1);
        self.program(at as u32, &Record { seq, ..rec }.to_bytes())
    }

    /// Writes bytes at any alignment into erased flash (pads the last unit).
    fn program(&mut self, addr: u32, data: &[u8]) -> Result<(), StoreError> {
        Paged(self.flash()).write(addr, data).map_err(|e| match e {
            FlashError::Range => StoreError::Range,
            _ => StoreError::Flash,
        })
    }

    fn log_record(k: u8, slot: u8, why: u8, hdr: &[u8; HEADER_SIZE]) -> Record {
        let version = ImageHeader::parse(hdr).map_or(Version::default(), |h| h.version);
        Record {
            kind: k,
            target: statelog::target::APP,
            slot,
            reason: why,
            seq: 0,
            version,
            digest16: header::header_digest16(hdr),
        }
    }

    /// Writes a factory image into `slot` and records it as provisioned and
    /// confirmed; also marks the boot core region as present, and on a
    /// layout with boot core slots (behind a stage0) puts stage0's version
    /// mark ([`STAGE0_VERSION`]) after that marker.
    pub fn provision(&mut self, slot: u8, image: &[u8]) -> Result<(), StoreError> {
        let (b, _) = self.layout.bootcore;
        let mut marker = [0u8; 4];
        self.flash()
            .read(b, &mut marker)
            .map_err(|_| StoreError::Flash)?;
        if marker == [0xFF; 4] {
            self.program(b, b"DGBC")?;
            if self.layout.cores.is_some() {
                self.program(b + STAGE0_MARK_AT, &stage0::Mark::of(STAGE0_VERSION).0)?;
            }
        }
        let hdr: [u8; HEADER_SIZE] = image
            .get(..HEADER_SIZE)
            .and_then(|h| h.try_into().ok())
            .ok_or(StoreError::Range)?;
        let body = &image[HEADER_SIZE..];
        self.erase_body(target::APP, slot, body.len() as u32)?;
        self.write_body(target::APP, slot, 0, body)?;
        self.place_header(slot, &hdr)?;
        // The first write of a node that relays starts its peer records.
        let first = self.records().0 == 0 && !self.layout.definition().relay_links.is_empty();
        self.append(Self::log_record(kind::PROVISION, slot, reason::NONE, &hdr))?;
        self.append(Self::log_record(kind::CONFIRMED, slot, reason::NONE, &hdr))?;
        if first {
            self.append(Self::node_wide(kind::PEERS_KEPT, [0; 16]))?;
        }
        Ok(())
    }

    /// A record that names no slot.
    fn node_wide(kind: u8, digest16: [u8; 16]) -> Record {
        Record {
            kind,
            target: statelog::target::APP,
            slot: statelog::slot::NONE,
            reason: reason::NONE,
            seq: 0,
            version: Version::default(),
            digest16,
        }
    }

    /// The peers the log records, as `dagon_core::log::Log` folds them.
    fn peer_log(&mut self) -> Option<PeerLog> {
        let (generation, _, recs) = self.records();
        if generation == 0 {
            return None;
        }
        let mut log = PeerLog::new(false);
        for r in recs {
            match r.kind {
                kind::PEERS_KEPT => log.kept = true,
                kind::PEER_SEEN => {
                    log.insert(Peer {
                        link: r.digest16[statelog::peer::LINK],
                        addr: r.digest16[statelog::peer::ADDR],
                    });
                }
                _ => {}
            }
        }
        Some(log)
    }

    /// Rewrites the log without its PEERS_KEPT: the log of a node whose
    /// peer records were lost (rebuilt, or written before they existed).
    pub fn lose_peers_kept(&mut self) -> Result<(), StoreError> {
        let (base, len) = self.layout.log;
        let (_, _, recs) = self.records();
        self.flash()
            .erase(base, len)
            .map_err(|_| StoreError::Flash)?;
        recs.into_iter()
            .filter(|r| r.kind != kind::PEERS_KEPT)
            .try_for_each(|r| self.append(r))
    }

    /// Erases every unit touching `start..end`.
    fn erase_range(&mut self, start: u32, end: u32) -> Result<(), StoreError> {
        let mut a = start;
        while a < end {
            let unit = self.flash().unit_at(a).ok_or(StoreError::Range)?;
            let unit_start = a - (a - unit.start) % unit.erase_size;
            self.flash()
                .erase(unit_start, unit.erase_size)
                .map_err(|_| StoreError::Flash)?;
            a = unit_start + unit.erase_size;
        }
        Ok(())
    }

    /// Writes an image (header inline, then body) into the factory slot.
    pub fn provision_factory(&mut self, image: &[u8]) -> Result<(), StoreError> {
        let (base, len) = self.layout.factory.ok_or(StoreError::Unsupported)?;
        if image.len() < HEADER_SIZE || image.len() > len as usize {
            return Err(StoreError::Range);
        }
        self.erase_range(base, base + image.len() as u32)?;
        self.program(base + HEADER_SIZE as u32, &image[HEADER_SIZE..])?;
        self.program(base, &image[..HEADER_SIZE])
    }

    /// The first install's boot core for boot core slot A of this layout
    /// (version 1.0.0, for the MCU stage0 is built for), its header signed
    /// by `sign`: Ed25519 of the message it is given (`SIGN_DOMAIN` and the
    /// header's signed bytes) under the secret key of this store's public key, as
    /// the factory's image is. `None` on a layout with no boot core slots.
    pub fn first_core(&self, sign: impl FnOnce(&[u8]) -> [u8; 64]) -> Option<Vec<u8>> {
        let c = self.layout.cores?;
        let body = b"DGBC".repeat(64);
        let mut h = ImageHeader {
            image_kind: image_kind::BOOTCORE,
            port_kind: port_kind::SELF_BOOT,
            mcu_id: self.stage0_mcu_id(),
            slot_binding: slot_binding::A,
            placement: placement::INLINE,
            load_addr: c.slots[0].0 + HEADER_SIZE as u32,
            payload_size: body.len() as u32,
            version: Version::new(1, 0, 0),
            build_flags: build_flags::VERIFY_ENFORCED,
            release_seq: 0,
            min_bootcore_version: Version::default(),
            payload_sha256: sha256(&body),
            key_id: dagon_format::key_id(&self.pubkey),
            target_tag: [0; 16],
            proto_version: 1,
            capabilities: capabilities::SIG_VERIFIER,
            signature: [0; 64],
        };
        let raw = h.to_bytes();
        h.signature = sign(&[header::SIGN_DOMAIN, &raw[..header::SIGNED_LEN]].concat());
        Some([&h.to_bytes()[..], &body].concat())
    }

    /// Writes the boot core image `core` (header inline, then body; as
    /// [`SimStore::first_core`] makes it) into boot core slot A and
    /// appends to the boot core log (started when there is none) the
    /// records naming it as provisioned and confirmed, as the factory does.
    /// Stage0 checks it at reset as any core.
    pub fn provision_core(&mut self, core: &[u8]) -> Result<(), StoreError> {
        let c = self.layout.cores.ok_or(StoreError::Unsupported)?;
        let (base, len) = c.slots[0];
        if core.len() < HEADER_SIZE || core.len() > len as usize {
            return Err(StoreError::Range);
        }
        self.erase_range(base, base + len)?;
        self.program(base + HEADER_SIZE as u32, &core[HEADER_SIZE..])?;
        self.program(base, &core[..HEADER_SIZE])?;
        if Log::load(&mut Paged(self.flash()), &c.log).is_err() {
            for face in c.log.faces {
                self.erase_range(face, face + c.log.face_len)?;
            }
            let fh = FaceHeader { generation: 1 }.to_bytes();
            self.program(c.log.faces[0], &fh)?;
        }
        let at = self.core_head(0).ok_or(StoreError::Range)?;
        let mut f = Paged(self.flash());
        let mut log = Log::load(&mut f, &c.log).map_err(|_| StoreError::Flash)?;
        for k in [kind::PROVISION, kind::CONFIRMED] {
            log.append_core(&mut f, k, at, reason::NONE)
                .map_err(|_| StoreError::Flash)?;
        }
        Ok(())
    }

    /// The header in boot core slot `slot` as a log reference.
    fn core_head(&mut self, slot: u8) -> Option<SlotRef> {
        let &(base, _) = self.layout.cores?.slots.get(usize::from(slot))?;
        let mut h = [0u8; HEADER_SIZE];
        self.flash().read(base, &mut h).ok()?;
        Some(SlotRef {
            slot,
            version: ImageHeader::parse(&h).ok()?.version,
            digest16: header::header_digest16(&h),
        })
    }

    /// Stage0's check of the core in slot `s`, against the record `r`
    /// when one names it: the real stage0's (`dagon_core::bootcore::check_inline`),
    /// its signature under the store's key included, for the MCU stage0 is
    /// built for ([`SimStore::stage0_mcu_id`]).
    fn core_check(&mut self, s: u8, r: Option<&SlotRef>) -> Result<(), CoreFail> {
        let &(base, len) = self
            .layout
            .cores
            .ok_or(CoreFail::Kind)?
            .slots
            .get(usize::from(s))
            .ok_or(CoreFail::Kind)?;
        let verifier = Ed25519Compact::new(self.pubkey);
        let mcu_id = self.stage0_mcu_id();
        check_inline(
            &mut Paged(self.flash()),
            Place::inline(base, len),
            s,
            (r, &verifier),
            mcu_id,
        )
        .map(|_| ())
    }

    /// The MCU id stage0 is built with: [`SimStore::stage0_node`]'s, else
    /// the layout's MCU definition's.
    fn stage0_mcu_id(&self) -> McuId {
        self.stage0_node
            .map(|(id, _)| id)
            .unwrap_or_else(|| self.layout.definition().mcu_id())
    }

    /// Stage0 and the boot core over the boot core slots
    /// (`dagon_core::bootcore`), through the resets a core that fails its
    /// own check causes: the slot of the core that starts the app, `None`
    /// when no core can start (or the power went).
    fn boot_core(&mut self, c: Cores) -> Option<u8> {
        let max = self.layout.trial_attempts();
        for _ in 0..=max + 1 {
            let st = read_state(&mut Paged(self.flash()), &c.log).unwrap_or_default();
            let cell = *self.cell();
            let start = choose(&st, cell, max, c.slots.len() as u8, |s, r| {
                self.core_check(s, r)
            })
            .ok()?;
            *self.cell() = start.cell;
            let healthy = self.core_head(start.slot).map(|h| h.version) != self.broken_core;
            let settled = settle_log(
                &mut Paged(self.flash()),
                &c.log,
                (start.slot, c.slots[usize::from(start.slot)].0),
                Cell {
                    value: start.cell,
                    max,
                    holds: true,
                },
                healthy,
            );
            if !self.flash().is_powered() {
                return None;
            }
            match settled {
                Ok(Settled::Nothing) => return Some(start.slot),
                Ok(_) => {
                    *self.cell() = CLEARED;
                    return Some(start.slot);
                }
                Err(MustReset) => continue,
            }
        }
        None
    }

    fn bootcore_present(&mut self) -> bool {
        let (b, l) = self.layout.bootcore;
        let mut buf = vec![0u8; l as usize];
        self.flash().read(b, &mut buf).is_ok() && buf.iter().any(|&x| x != 0xFF)
    }

    fn verified(&mut self, slot: u8) -> Option<[u8; HEADER_SIZE]> {
        let hdr = self.header_at(slot)?;
        let h = header::verify_header(&hdr, &Ed25519Compact::new(self.pubkey)).ok()?;
        let mut body = vec![0u8; h.payload_size as usize];
        self.read(target::APP, slot, 0, &mut body).ok()?;
        (sha256(&body) == h.payload_sha256).then_some(hdr)
    }

    /// The log folded as every kind S store folds it, and its generation.
    fn log_state(&mut self) -> (LogState, u32) {
        let (gen, _, recs) = self.records();
        let state = recs.iter().fold(LogState::default(), |s, r| s.apply(r));
        (state, gen)
    }

    /// The header in `slot` as a log reference, if it parses.
    fn head(&mut self, slot: u8) -> Option<SlotRef> {
        let h = self.header_at(slot)?;
        Some(SlotRef {
            slot,
            version: ImageHeader::parse(&h).ok()?.version,
            digest16: header::header_digest16(&h),
        })
    }

    fn append_ref(&mut self, k: u8, at: SlotRef, why: u8) -> Result<(), StoreError> {
        self.append(Record {
            kind: k,
            target: statelog::target::APP,
            slot: at.slot,
            reason: why,
            seq: 0,
            version: at.version,
            digest16: at.digest16,
        })
    }

    /// Boot core decision at reset, as dagon-core's: start the pending
    /// image on trial (its header the one the log names, signature and
    /// body verified, attempts left) after a BOOT_ATTEMPT; otherwise roll
    /// it back with a ROLLBACK naming the confirmed slot the boot returns
    /// to; then start the confirmed slot while it holds its image (its
    /// header the one the log names, signature and body verified). Behind
    /// a stage0 with no boot core to start, stage0 starts the confirmed
    /// app itself ([`SimStore::confirmed_app`]). A BOOT_ATTEMPT or
    /// ROLLBACK the log cannot take starts no trial: the confirmed slot
    /// starts with the trial the log names left open.
    pub fn boot(&mut self) -> Boot {
        let core = self.start_core();
        self.boot_with(core)
    }

    /// Stage0's choice at reset: whether a boot core starts (on a layout
    /// with no boot core slots, the `bootcore` region alone), through the
    /// resets a failing core causes. Its result is for this reset only:
    /// [`SimStore::boot_with`] takes it.
    pub fn start_core(&mut self) -> bool {
        if !self.bootcore_present() {
            return false;
        }
        match self.layout.cores {
            Some(c) => self.boot_core(c).is_some(),
            None => true,
        }
    }

    /// [`SimStore::boot`] after stage0's choice `core`
    /// ([`SimStore::start_core`]) of this reset.
    pub fn boot_with(&mut self, core: bool) -> Boot {
        let b = self.decide(core);
        let running = match b {
            Boot::Run(s) => s,
            Boot::Nothing => statelog::slot::NONE,
        };
        self.running.store(running, Ordering::Relaxed);
        b
    }

    fn decide(&mut self, core: bool) -> Boot {
        if !self.bootcore_present() {
            return Boot::Nothing;
        }
        if self.layout.cores.is_some() && !core {
            return self.confirmed_app();
        }
        let (ls, _) = self.log_state();
        if let Some(p) = ls.pending {
            let why = if ls.attempts >= self.layout.trial_attempts() {
                Some(reason::TRIAL_EXHAUSTED)
            } else if self.head(p.slot) == Some(p) && self.verified(p.slot).is_some() {
                if self.append_ref(kind::BOOT_ATTEMPT, p, reason::NONE).is_ok() {
                    return Boot::Run(p.slot);
                }
                None
            } else {
                Some(reason::HASH_MISMATCH)
            };
            if let (Some(why), Some(c)) = (why, ls.confirmed) {
                let back = SlotRef { slot: c.slot, ..p };
                let _ = self.append_ref(kind::ROLLBACK, back, why);
            }
        }
        match ls.confirmed {
            Some(c) if self.head(c.slot) == Some(c) && self.verified(c.slot).is_some() => {
                Boot::Run(c.slot)
            }
            _ => Boot::Nothing,
        }
    }
}

impl SimStore {
    /// Stage0's start of the confirmed app when no boot core may start:
    /// stage0's own decision (`dagon_core::bootcore::confirmed_app`) over
    /// the log face and APP slots, for the node [`SimStore::stage0_node`]
    /// names; a simulated app's entry point is its body's start. Nothing
    /// is recorded.
    fn confirmed_app(&mut self) -> Boot {
        let Some((mcu_id, target_tag)) = self.stage0_node else {
            return Boot::Nothing;
        };
        if !self.flash().is_powered() {
            return Boot::Nothing;
        }
        let (base, len) = self.layout.log;
        let log = LogLayout {
            faces: [base, base],
            face_len: len,
        };
        let places: Vec<Place> = self
            .layout
            .slots
            .iter()
            .map(|&(b, n)| Place::inline(b, n))
            .collect();
        let apps = Apps {
            log: &log,
            slots: &places,
            target_tag,
            entry: |_, body| body,
        };
        let verifier = Ed25519Compact::new(self.pubkey);
        match confirmed_app(&mut Paged(self.flash()), &apps, mcu_id, &verifier) {
            Some((slot, _)) => Boot::Run(slot),
            None => Boot::Nothing,
        }
    }

    fn erase_body(&mut self, t: u8, slot: u8, len: u32) -> Result<(), StoreError> {
        let (body, cap) = self.region(t, slot)?;
        if len > cap {
            return Err(StoreError::Range);
        }
        let start = if matches!(t, target::APP | target::BOOTCORE | target::AGENT) {
            body - HEADER_SIZE as u32
        } else {
            body
        };
        self.erase_range(start, body + len.max(1))
    }

    fn write_body(&mut self, t: u8, slot: u8, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        let (body, cap) = self.region(t, slot)?;
        if offset as u64 + data.len() as u64 > cap as u64 {
            return Err(StoreError::Range);
        }
        self.program(body + offset, data)
    }

    fn place_header(&mut self, slot: u8, hdr: &[u8; HEADER_SIZE]) -> Result<(), StoreError> {
        let a = self
            .layout
            .slots
            .get(slot as usize)
            .ok_or(StoreError::Range)?
            .0;
        self.program(a, hdr)
    }
}

impl SimStore {
    /// Whether the MCU's boot core receives on some link (its
    /// definition's `[boot_receive]`), so the app may hand over to it.
    pub fn boot_core_receives(&self) -> bool {
        self.layout
            .definition()
            .boot_receive
            .as_ref()
            .is_some_and(|r| r.kinds.values().any(|&on| on))
    }

    /// An UPDATE_STAY no UPDATE_DONE has consumed (`Log::request_stay`).
    fn stay_waiting(&mut self) -> bool {
        let (_, _, recs) = self.records();
        recs.iter()
            .rev()
            .find(|r| matches!(r.kind, kind::UPDATE_STAY | kind::UPDATE_DONE))
            .is_some_and(|r| r.kind == kind::UPDATE_STAY)
    }

    fn append_marker(&mut self, k: u8) -> Result<(), StoreError> {
        self.append(Record {
            kind: k,
            target: statelog::target::APP,
            slot: statelog::slot::NONE,
            reason: reason::NONE,
            seq: 0,
            version: Version::default(),
            digest16: [0; 16],
        })
    }

    /// The boot core's start (`Log::take_stay`): `true` when the app
    /// handed over, its UPDATE_STAY now consumed by an UPDATE_DONE.
    pub fn take_stay(&mut self) -> bool {
        self.stay_waiting() && self.append_marker(kind::UPDATE_DONE).is_ok()
    }

    /// No app runs (the boot core serves instead): STATUS reports no
    /// active slot, as the boot core's own store is opened with none.
    pub fn run_no_app(&self) {
        self.running.store(statelog::slot::NONE, Ordering::Relaxed);
    }

    /// The key the boot stages verify images under.
    pub fn pubkey(&self) -> [u8; 32] {
        self.pubkey
    }
}

impl SlotStore for SimStore {
    type Transition = Transition;

    /// The log's fold mapped by dagon-core (a record counts only while
    /// its slot holds the header it names); the factory slot, which no
    /// record names, is reported as written.
    fn status(&mut self) -> StatusResp {
        let (ls, gen) = self.log_state();
        let heads: Vec<_> = (0..self.layout.slots.len() as u8)
            .map(|s| self.head(s))
            .collect();
        let running = self.running.load(Ordering::Relaxed);
        let mut st = ls.status(&heads, running, gen);
        if let Some(f) = self.head(2) {
            st.slots[2] = SlotInfo {
                state: SlotState::Written,
                version: f.version,
                digest16: f.digest16,
            };
        }
        st
    }

    fn capacity(&self, t: u8, slot: u8) -> u32 {
        self.region(t, slot).map_or(0, |(_, l)| l)
    }

    fn erase(&mut self, t: u8, slot: u8, len: u32, _: &Transition) -> Result<(), StoreError> {
        self.erase_body(t, slot, len)
    }

    fn write(
        &mut self,
        t: u8,
        slot: u8,
        offset: u32,
        data: &[u8],
        _: &Transition,
    ) -> Result<(), StoreError> {
        self.write_body(t, slot, offset, data)
    }

    fn read(&mut self, t: u8, slot: u8, offset: u32, buf: &mut [u8]) -> Result<(), StoreError> {
        let (body, cap) = self.region(t, slot)?;
        if offset as u64 + buf.len() as u64 > cap as u64 {
            return Err(StoreError::Range);
        }
        self.flash()
            .read(body + offset, buf)
            .map_err(|_| StoreError::Flash)
    }

    fn write_header(
        &mut self,
        slot: u8,
        hdr: &[u8; HEADER_SIZE],
        _: &Transition,
    ) -> Result<(), StoreError> {
        self.place_header(slot, hdr)
    }

    fn read_header(&mut self, slot: u8, out: &mut [u8; HEADER_SIZE]) -> Result<(), StoreError> {
        let a = self
            .layout
            .slots
            .get(slot as usize)
            .ok_or(StoreError::Range)?
            .0;
        self.flash().read(a, out).map_err(|_| StoreError::Flash)
    }

    fn set_pending(
        &mut self,
        slot: u8,
        hdr: &[u8; HEADER_SIZE],
        _: &Transition,
    ) -> Result<(), StoreError> {
        self.append(Self::log_record(
            kind::SLOT_PENDING,
            slot,
            reason::NONE,
            hdr,
        ))
    }

    fn confirm(
        &mut self,
        slot: u8,
        hdr: &[u8; HEADER_SIZE],
        _: &Transition,
    ) -> Result<(), StoreError> {
        self.append(Self::log_record(kind::CONFIRMED, slot, reason::NONE, hdr))
    }

    /// UPDATE_STAY for the boot core (`Log::request_stay`; this model's
    /// one face makes no room); a stay already waiting is left as it is.
    fn request_update_mode(&mut self) -> Result<(), StoreError> {
        if !self.boot_core_receives() {
            return Err(StoreError::Unsupported);
        }
        if self.stay_waiting() {
            return Ok(());
        }
        self.append_marker(kind::UPDATE_STAY)
    }

    /// The boot core log keeps room for the trials it starts (the boot
    /// stage never erases).
    fn keep_room(&mut self) -> Result<(), StoreError> {
        let Some(c) = self.layout.cores else {
            return Ok(());
        };
        // This model's APP log reads one face only; where the boot core
        // records share it, it does not compact (the MCU package's own
        // tests sweep the shared log's compaction).
        if c.log.faces[0] == self.layout.log.0 {
            return Ok(());
        }
        let max = self.layout.trial_attempts();
        let mut f = Paged(self.flash());
        match Log::load(&mut f, &c.log) {
            Ok(mut log) => log
                .reserve(&mut f, trial_room(max))
                .map_err(|_| StoreError::Flash),
            Err(_) => Ok(()),
        }
    }

    /// One PEER_SEEN for a peer the log has none of (this model's one
    /// face does not compact: a full face fails).
    fn note_peer(&mut self, peer: Peer) -> Result<(), StoreError> {
        let log = self.peer_log().ok_or(StoreError::Flash)?;
        if log.has(peer) || log.is_full() {
            return Ok(());
        }
        let mut digest16 = [0; 16];
        digest16[statelog::peer::LINK] = peer.link;
        digest16[statelog::peer::ADDR] = peer.addr;
        self.append(Self::node_wide(kind::PEER_SEEN, digest16))
    }

    fn peers(&mut self) -> Option<PeerLog> {
        self.peer_log()
    }

    /// Stage0's mark in the `bootcore` region, on a layout that models a
    /// stage0 (boot core slots behind it).
    fn stage0_version(&mut self) -> Option<Version> {
        self.layout.cores?;
        let (at, len) = self.layout.bootcore;
        let mut f = self.flash();
        stage0::find(at, len, |a, b| f.read(a, b).is_ok())
    }

    fn isolation(&mut self) -> Option<Isolation> {
        *self
            .isolation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The boot core slots, folded from their log as the hub's store does
    /// (the confirmed core is the one running: a core settles its trial
    /// before the app starts).
    fn target_status(&mut self, t: u8) -> Option<StatusResp> {
        match t {
            target::APP => Some(self.status()),
            target::BOOTCORE => {
                let c = self.layout.cores?;
                let log = Log::load(&mut Paged(self.flash()), &c.log).ok();
                let (st, gen) = log.map_or((LogState::default(), 0), |l| (l.core, l.generation));
                let heads: Vec<_> = (0..c.slots.len() as u8)
                    .map(|s| self.core_head(s))
                    .collect();
                let running = st.confirmed.map_or(slot_binding::A, |c| c.slot);
                Some(st.status(&heads, running, gen))
            }
            _ => None,
        }
    }

    fn write_target_header(
        &mut self,
        t: u8,
        slot: u8,
        hdr: &[u8; HEADER_SIZE],
        tr: &Transition,
    ) -> Result<(), StoreError> {
        match t {
            target::BOOTCORE | target::AGENT => {
                let (body, _) = self.region(t, slot)?;
                self.program(body - HEADER_SIZE as u32, hdr)
            }
            _ => self.write_header(slot, hdr, tr),
        }
    }

    fn read_target_header(
        &mut self,
        t: u8,
        slot: u8,
        out: &mut [u8; HEADER_SIZE],
    ) -> Result<(), StoreError> {
        match t {
            target::BOOTCORE | target::AGENT => {
                let (body, _) = self.region(t, slot)?;
                self.flash()
                    .read(body - HEADER_SIZE as u32, out)
                    .map_err(|_| StoreError::Flash)
            }
            _ => self.read_header(slot, out),
        }
    }

    fn set_target_pending(
        &mut self,
        t: u8,
        slot: u8,
        hdr: &[u8; HEADER_SIZE],
        tr: &Transition,
    ) -> Result<(), StoreError> {
        match t {
            target::BOOTCORE => {
                let c = self.layout.cores.ok_or(StoreError::Unsupported)?;
                let r = Self::log_record(kind::SLOT_PENDING, slot, reason::NONE, hdr);
                let at = SlotRef {
                    slot,
                    version: r.version,
                    digest16: r.digest16,
                };
                let mut f = Paged(self.flash());
                let mut log = Log::load(&mut f, &c.log).map_err(|_| StoreError::Flash)?;
                log.reserve(&mut f, trial_room(self.layout.trial_attempts()))
                    .map_err(|_| StoreError::Flash)?;
                log.append_core(&mut f, kind::SLOT_PENDING, at, reason::NONE)
                    .map_err(|_| StoreError::Flash)
            }
            _ => self.set_pending(slot, hdr, tr),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The layouts the definitions give are where the boards' firmware
    /// puts things (the values this model held before it read them).
    #[test]
    fn the_kind_s_layouts_come_from_the_definitions() {
        let f401 = Layout::of("stm32f401re");
        assert_eq!(f401.bootcore, (0x0800_0000, 0x4000));
        assert_eq!(f401.log, (0x0800_4000, 0x4000));
        assert_eq!(
            f401.slots,
            &[(0x0802_0000, 0x2_0000), (0x0804_0000, 0x2_0000)]
        );
        assert_eq!(f401.factory, None);
        let c = f401.cores.unwrap();
        assert_eq!(c.slots, &[(0x0801_0000, 0x1_0000), (0x0806_0000, 0x2_0000)]);
        assert_eq!(c.log.faces, [0x0800_4000, 0x0800_8000]);
        let rp = Layout::of("rp2040");
        assert_eq!(rp.bootcore, (0x1000_0000, 0x4000));
        assert_eq!(rp.log, (0x1000_6000, 0x1000));
        assert_eq!(
            rp.slots,
            &[(0x1004_8000, 0x10_0000), (0x1014_8000, 0x10_0000)]
        );
        let c = rp.cores.unwrap();
        assert_eq!(c.slots, &[(0x1000_8000, 0x2_0000), (0x1002_8000, 0x2_0000)]);
        assert_eq!(
            (c.log.faces, c.log.face_len),
            ([0x1000_4000, 0x1000_5000], 0x1000)
        );
    }

    /// The ESP32-S3's layout comes from its partition table: the OTA
    /// partitions as the app slots, the factory partition for the agent,
    /// the model's state log in `otadata`, and the vendor's loader and the
    /// table before the first partition. Its flash is the whole chip the
    /// definition gives.
    #[test]
    fn a_vendor_boot_stages_layout_comes_from_its_partitions() {
        let esp = Layout::of("esp32s3");
        assert_eq!(esp.bootcore, (0, 0xD000));
        assert_eq!(esp.log, (0xD000, 0x1000));
        assert_eq!(esp.slots, &[(0x11_0000, 0x30_0000), (0x41_0000, 0x30_0000)]);
        assert_eq!(esp.factory, Some((0x1_0000, 0x10_0000)));
        assert_eq!(esp.cores, None);
        let flash = crate::SimFlash::esp32s3(1);
        assert!(flash.peek(0x100_0000 - 4, 4).is_some());
        assert!(flash.peek(0x100_0000, 1).is_none());
    }

    /// A host times a node on its MCU's default board (its `[flash]`
    /// regions when it states them); the simulated node takes that long,
    /// so an erase never outlasts the wait the host gives it.
    #[test]
    fn a_built_in_layout_erases_as_a_host_times_its_default_board() {
        let reg = dagon_topology::defs::Registry::builtin();
        for mcu in ["stm32f401re", "rp2040", "esp32s3"] {
            let host = reg
                .mcu(mcu)
                .unwrap()
                .erase_layout_on(reg.default_board(mcu));
            assert_eq!(Layout::of(mcu).definition().erase_layout(), host, "{mcu}");
        }
    }
}
