//! First-install flash contents: the F401 ST-LINK binary and the hub
//! rescue UF2, each with a state log that starts with the slot A image
//! provisioned and confirmed.

use std::collections::{BTreeMap, BTreeSet};

use dagon_format::header::{self, ImageHeader, HEADER_SIZE};
use dagon_format::statelog::{self, kind, reason, slot, FaceHeader, Record};

use dagon_topology::defs::{requirements, McuDef, Writer};

use crate::image::Slot;

/// State log face: header (generation 1), PROVISION and CONFIRMED for
/// slot A of `target`.
pub fn initial_log(target: u8, image: &[u8]) -> Vec<u8> {
    initial_log_for(&[(target, image)])
}

/// State log face holding PROVISION and CONFIRMED for slot A of each
/// `(target, image)`, in order (one log for several targets).
pub fn initial_log_for(images: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = FaceHeader { generation: 1 }.to_bytes().to_vec();
    let mut seq = 0;
    for &(target, image) in images {
        let raw: [u8; HEADER_SIZE] = image[..HEADER_SIZE].try_into().expect("signed image");
        let h = ImageHeader::parse(&raw).expect("signed image");
        for k in [kind::PROVISION, kind::CONFIRMED] {
            seq += 1;
            let rec = Record {
                kind: k,
                target,
                slot: slot::A,
                reason: reason::NONE,
                seq,
                version: h.version,
                digest16: header::header_digest16(&raw),
            };
            out.extend_from_slice(&rec.to_bytes());
        }
    }
    out
}

/// PEERS_KEPT, the record with which the app log of a node that relays
/// starts its peer records: only a first write puts it there, so a log
/// that lost records never says a peer has not answered. `seq` follows
/// the records before it.
pub fn peers_kept(seq: u32) -> [u8; statelog::RECORD_SIZE] {
    Record {
        kind: kind::PEERS_KEPT,
        target: statelog::target::APP,
        slot: slot::NONE,
        reason: reason::NONE,
        seq,
        version: Default::default(),
        digest16: [0; 16],
    }
    .to_bytes()
}

/// The page the definitions are checked against (`requirements::PAGE`).
const PAGE: usize = requirements::PAGE as usize;

/// Sparse flash contents in 256-byte pages; unwritten bytes read 0xFF.
#[derive(Default)]
pub struct FlashImage {
    pages: BTreeMap<u32, [u8; PAGE]>,
}

impl FlashImage {
    pub fn put(&mut self, addr: u32, data: &[u8]) {
        for (i, &b) in data.iter().enumerate() {
            let a = addr + i as u32;
            let page = self
                .pages
                .entry(a & !(PAGE as u32 - 1))
                .or_insert([0xFF; PAGE]);
            page[a as usize % PAGE] = b;
        }
    }

    /// Covers `len` bytes from `addr` with 0xFF so the region is rewritten.
    pub fn blank(&mut self, addr: u32, len: u32) {
        self.put(addr, &vec![0xFF; len as usize]);
    }

    /// Header and payload of a signed image at their slot addresses.
    pub fn put_image(&mut self, slot: &Slot, image: &[u8]) {
        self.put(slot.header_addr, &image[..HEADER_SIZE]);
        self.put(slot.load_addr, &image[HEADER_SIZE..]);
    }

    /// Contiguous bytes from `base` to the last written page.
    pub fn to_bin(&self, base: u32) -> Vec<u8> {
        let end = self
            .pages
            .keys()
            .next_back()
            .map_or(base, |&a| a + PAGE as u32);
        let mut out = vec![0xFF; (end - base) as usize];
        for (&a, page) in &self.pages {
            let off = (a - base) as usize;
            out[off..off + PAGE].copy_from_slice(page);
        }
        out
    }

    /// The written pages as runs of contiguous bytes, `(address, bytes)`
    /// ascending: what a writer that takes one file per address writes.
    pub fn runs(&self) -> Vec<(u32, Vec<u8>)> {
        let mut out: Vec<(u32, Vec<u8>)> = Vec::new();
        for (&a, page) in &self.pages {
            match out.last_mut() {
                Some((at, run)) if *at + run.len() as u32 == a => run.extend_from_slice(page),
                _ => out.push((a, page.to_vec())),
            }
        }
        out
    }

    /// UF2 file, one 256-byte block per written page, ascending.
    /// UF2 file covering every touched 4 KiB sector whole: its 16 pages in
    /// ascending order, unwritten bytes 0xFF. The RP2040 boot ROM erases a
    /// sector per 4 KiB write it receives; a sector split across two writes
    /// loses the part written first, so sectors must never straddle them.
    pub fn to_uf2(&self, family_id: u32) -> Vec<u8> {
        self.to_uf2_with(family_id, DEFAULT_UF2_SECTOR)
    }

    /// [`to_uf2`](Self::to_uf2) with the writer's erase `sector`, which
    /// must meet [`requirements::uf2_sector_ok`] and end below 2^32 (as
    /// definitions are checked to on load).
    pub fn to_uf2_with(&self, family_id: u32, sector: u32) -> Vec<u8> {
        assert!(
            requirements::uf2_sector_ok(sector),
            "UF2 sector {sector:#x} breaks the UF2 builder's requirement"
        );
        let sectors: BTreeSet<u32> = self.pages.keys().map(|a| a & !(sector - 1)).collect();
        assert!(
            sectors.iter().all(|s| s.checked_add(sector).is_some()),
            "a UF2 sector ends at 2^32"
        );
        let pages: Vec<(u32, [u8; PAGE])> = sectors
            .iter()
            .flat_map(|&s| (s..s + sector).step_by(PAGE))
            .map(|a| (a, self.pages.get(&a).copied().unwrap_or([0xFF; PAGE])))
            .collect();
        let n = pages.len() as u32;
        let mut out = Vec::with_capacity(pages.len() * 512);
        for (i, (addr, page)) in pages.iter().enumerate() {
            let addr = *addr;
            let mut block = [0u8; 512];
            let words = [
                UF2_MAGIC0,
                UF2_MAGIC1,
                UF2_FLAG_FAMILY,
                addr,
                PAGE as u32,
                i as u32,
                n,
                family_id,
            ];
            for (j, w) in words.iter().enumerate() {
                block[j * 4..j * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            block[32..32 + PAGE].copy_from_slice(page);
            block[508..].copy_from_slice(&UF2_MAGIC_END.to_le_bytes());
            out.extend_from_slice(&block);
        }
        out
    }
}

/// Erase sector [`FlashImage::to_uf2`] rounds to; a UF2 writer's
/// definition (`sector`) gives its own to `to_uf2_with`.
const DEFAULT_UF2_SECTOR: u32 = 0x1000;
// The UF2 format's own words (not an MCU's).
const UF2_MAGIC0: u32 = 0x0A32_4655;
const UF2_MAGIC1: u32 = 0x9E5D_5157;
const UF2_MAGIC_END: u32 = 0x0AB1_6F30;
const UF2_FLAG_FAMILY: u32 = 0x0000_2000;

/// The `(target, image)` pairs one log face is provisioned with.
type LogImages<'a> = &'a [(u8, &'a [u8])];

/// First-install contents of `mcu` from its definition: stage0 at its
/// region (exactly when the layout has one), each state log with face A
/// provisioned (PROVISION + CONFIRMED for slot A; the app log of an MCU
/// with relay links also PEERS_KEPT) and face B erased, and the boot core
/// and app images in their slots. Callers check sizes.
pub fn first_install(
    mcu: &McuDef,
    stage0: Option<&[u8]>,
    boot: (&Slot, &[u8]),
    app: (&Slot, &[u8]),
) -> Result<FlashImage, String> {
    let mut f = FlashImage::default();
    match (mcu.layout.stage0, stage0) {
        (Some(r), Some(bytes)) => f.put(r.at, bytes),
        (None, None) => {}
        (Some(_), None) => return Err(format!("{} needs stage0", mcu.id)),
        (None, Some(_)) => return Err(format!("{} has no stage0 region", mcu.id)),
    }
    let core = (statelog::target::BOOTCORE, boot.1);
    let app_rec = (statelog::target::APP, app.1);
    let shared = mcu.layout.bootcore_log.is_some() && mcu.layout.bootcore_log == mcu.layout.app_log;
    let logs: [(_, LogImages); 2] = if shared {
        [(mcu.layout.app_log, &[core, app_rec]), (None, &[])]
    } else {
        [
            (mcu.layout.bootcore_log, &[core]),
            (mcu.layout.app_log, &[app_rec]),
        ]
    };
    for (log, images) in logs {
        let Some(log) = log else { continue };
        for face in log.faces {
            f.blank(face, log.face_size);
        }
        let mut face = initial_log_for(images);
        if Some(log) == mcu.layout.app_log && !mcu.relay_links.is_empty() {
            let records = (face.len() - statelog::FACE_HEADER_SIZE) / statelog::RECORD_SIZE;
            face.extend_from_slice(&peers_kept(records as u32 + 1));
        }

        assert!(
            face.len() as u32 <= log.face_size,
            "{}: a provisioned face needs {} bytes (requirements::LOG_FACE_MIN)",
            mcu.id,
            face.len()
        );
        f.put(log.faces[0], &face);
    }
    f.put_image(boot.0, boot.1);
    f.put_image(app.0, app.1);
    Ok(f)
}

/// The file `mcu`'s writer takes for a first install: a UF2 (`uf2-drive`)
/// or a binary from the flash base (`probe-rs`, after a chip erase). An
/// `espflash` writer takes partitions one by one (dagon-cli).
pub fn first_install_file(
    mcu: &McuDef,
    stage0: Option<&[u8]>,
    boot: (&Slot, &[u8]),
    app: (&Slot, &[u8]),
) -> Result<Vec<u8>, String> {
    let f = first_install(mcu, stage0, boot, app)?;
    match &mcu.writer {
        Writer::Uf2Drive { family, sector, .. } => Ok(f.to_uf2_with(*family, *sector)),
        Writer::ProbeRs { .. } => Ok(f.to_bin(mcu.default_flash_map().base)),
        Writer::Espflash { .. } => Err(format!(
            "{} is written partition by partition, not as one file",
            mcu.id
        )),
    }
}
