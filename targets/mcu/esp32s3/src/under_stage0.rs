//! The ESP32-S3 under DAGON's stage0 (stage0/, the ROM loads it from
//! flash 0x0 in place of the ESP-IDF 2nd stage): its layout (the boot core
//! slot, the two logs, the retained cell and the carried reset cause),
//! shared by stage0, the boot core (bootcore/), the emulator test images
//! (stage0-qemu/) and an app built to run under stage0, and the MCU as
//! the shared state-log store takes it ([`UnderStage0`]).
//!
//! The places hold on the board (M5StopWatch, samples/hardware-test
//! esp_stage0.py, PASS, the record in GitHub issue 55): an app started
//! by stage0 and reset left every word of RTC slow memory below the
//! record unchanged (`changed 0` over 0x5000_0000..0x5000_1E00 at each
//! second start; DAGON's own app, samples/esp32s3-app, links nothing
//! there: its `.rtc_slow.*` sections are empty), and the RTC STORE
//! registers in use at stage0's start were STORE1 and STORE4, the ROM's
//! (the slow clock calibration and the boot flags), so the cell lives in
//! RTC slow memory and in no STORE register. The RTC watchdog's slow clock
//! rate is not fixed here: stage0 takes the ROM's calibration from STORE1
//! (stage0's `wdt::arm`).

use crate::slots;
use dagon_core::boot::{places, Place};
use dagon_core::log::LogLayout;

/// The boot core slots, A first, each header detached into the dagon
/// partition: the definition's `bootcore` slots on the stage0 port (A and
/// B in its own partition table), its `agent` slot (factory) on the
/// ESP-IDF one.
#[cfg(core_slot_bootcore)]
pub static CORE_PLACES: [Place; slots::BOOTCORE_PLACES.len()] = places(slots::BOOTCORE_PLACES);
#[cfg(not(core_slot_bootcore))]
pub static CORE_PLACES: [Place; 1] = places(slots::AGENT_PLACES);

/// APP slot A (ota_0, the definition's `app` slot) and B (ota_1, as the
/// definition's `[[slot_layout]]` app b gives it).
pub static APP_PLACES: [Place; 2] = [
    places(slots::APP_PLACES)[0],
    Place::detached(0x71_1000, 0x41_0000, 0x30_0000),
];

/// The boot core log and the app log: two face pairs of 8 KiB in the
/// dagon partition (0x71_0000, 64 KiB), past the three header sectors.
pub static CORE_LOG: LogLayout = LogLayout {
    faces: [0x71_4000, 0x71_6000],
    face_len: 0x2000,
};
pub static APP_LOG: LogLayout = LogLayout {
    faces: [0x71_8000, 0x71_A000],
    face_len: 0x2000,
};

/// The retained cell: the last two words of RTC slow memory (8 KiB from
/// 0x5000_0000), kept across a main system reset.
pub const CELL: [u32; 2] = [0x5000_1FF8, 0x5000_1FFC];

/// The word below the cell in which the boot core carries the reset cause
/// across its request for the app ([`crate::reset`]).
pub const CAUSE: u32 = crate::reset::CARRIED_CAUSE;

/// The word below the carried cause in which stage0 tells the boot core
/// which of its slots it runs from (the core runs from RAM, so its address
/// does not tell): the slot number, written before every start of a core.
pub const STARTED_CORE: u32 = CAUSE - 4;

/// What no app segment may load over: the started core's slot, the
/// carried cause and the cell.
pub const KEPT: (u32, u32) = (STARTED_CORE, CELL[1] + 4);

/// The ESP32-S3 under stage0 as the shared state-log store
/// (`dagon_node::log_store`) takes it: the boot core's and an app's under
/// stage0.
pub enum UnderStage0 {}

impl dagon_node::log_store::LogMcu for UnderStage0 {
    const WRITE_UNIT: usize = crate::WRITE_UNIT as usize;
    const ERASED: u8 = crate::ERASED_VALUE;
    const TRIAL_ATTEMPTS: u8 = crate::TRIAL_ATTEMPTS;
    const SLOT_LAYOUTS: &'static [dagon_port::timeout::SlotLayout] = &crate::SLOT_LAYOUTS;
    // The definition gives stage0 no region yet.
    const STAGE0: Option<(u32, u32)> = None;
}

/// A flash whose every erase is announced to the watchdog first, for the
/// shared log store, which has no watchdog of its own: an app under stage0
/// erases a slot through it. The announced time is that of the erase units
/// the call covers in its region (`unit_max_ms` each; the longest unit of
/// any region outside them), so the request stays inside its deadline as
/// [`crate::store::EspStore`]'s erase does. A feed follows each erase.
pub struct Announced<F, W> {
    pub flash: F,
    pub wdt: W,
    /// What the board erases in (`BoardDef::erase_regions`).
    pub regions: &'static [dagon_port::timeout::EraseRegion],
}

impl<F, W> Announced<F, W> {
    /// The longest `len` bytes from `addr` take to erase.
    fn erase_ms(&self, addr: u32, len: u32) -> u32 {
        let units = |unit: u32| len.div_ceil(unit.max(1));
        match self
            .regions
            .iter()
            .find(|r| r.start <= addr && addr - r.start < r.len)
        {
            Some(r) => units(r.unit).saturating_mul(r.unit_max_ms),
            None => self
                .regions
                .iter()
                .map(|r| units(r.unit).saturating_mul(r.unit_max_ms))
                .max()
                .unwrap_or(0),
        }
    }
}

impl<F: dagon_port::Flash, W: crate::store::StoreWatchdog> dagon_port::Flash for Announced<F, W> {
    fn geometry(&self) -> &[dagon_port::FlashRegion] {
        self.flash.geometry()
    }
    fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), dagon_port::FlashError> {
        self.flash.read(addr, buf)
    }
    fn erase(&mut self, addr: u32, len: u32) -> Result<(), dagon_port::FlashError> {
        self.wdt.erasing(self.erase_ms(addr, len));
        let done = self.flash.erase(addr, len);
        self.wdt.feed();
        done
    }
    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), dagon_port::FlashError> {
        self.flash.write(addr, data)
    }
    fn sha256(&mut self, addr: u32, len: u32) -> Result<[u8; 32], dagon_port::FlashError> {
        self.flash.sha256(addr, len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagon_port::timeout::EraseRegion;
    use dagon_port::{Flash, FlashError, FlashRegion, Watchdog};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::vec::Vec;

    /// What the watchdog and the flash saw, in order.
    type Seen = Rc<RefCell<Vec<&'static str>>>;

    struct Wdt(Seen, Rc<RefCell<Vec<u32>>>);
    impl Watchdog for Wdt {
        fn start(&mut self, _: u32) {}
        fn feed(&mut self) {
            self.0.borrow_mut().push("feed");
        }
    }
    impl crate::store::StoreWatchdog for Wdt {
        fn erasing(&mut self, max_ms: u32) {
            self.0.borrow_mut().push("erasing");
            self.1.borrow_mut().push(max_ms);
        }
    }

    struct Mem(Seen);
    impl Flash for Mem {
        fn geometry(&self) -> &[FlashRegion] {
            &[]
        }
        fn read(&mut self, _: u32, _: &mut [u8]) -> Result<(), FlashError> {
            Ok(())
        }
        fn erase(&mut self, _: u32, _: u32) -> Result<(), FlashError> {
            self.0.borrow_mut().push("erase");
            Ok(())
        }
        fn write(&mut self, _: u32, _: &[u8]) -> Result<(), FlashError> {
            Ok(())
        }
    }

    static REGIONS: [EraseRegion; 2] = EraseRegion::table([
        (0x0, 0x10_0000, 0x1000, 400),
        (0x10_0000, 0x10_0000, 0x1_0000, 2000),
    ]);

    #[test]
    fn each_erase_is_announced_for_its_units_then_fed() {
        let seen: Seen = Rc::default();
        let ms = Rc::new(RefCell::new(Vec::new()));
        let mut f = Announced {
            flash: Mem(seen.clone()),
            wdt: Wdt(seen.clone(), ms.clone()),
            regions: &REGIONS,
        };
        f.erase(0x2000, 0x1000).unwrap();
        f.erase(0x3000, 0x3000).unwrap();
        f.erase(0x10_0000, 0x1_0000).unwrap();
        // Outside every region: the longest any region's units take.
        f.erase(0x30_0000, 0x1000).unwrap();
        assert_eq!(*ms.borrow(), [400, 1200, 2000, 2000]);
        assert_eq!(
            seen.borrow()[..3],
            ["erasing", "erase", "feed"],
            "announced before, fed after"
        );
        assert_eq!(seen.borrow().len(), 12);
    }

    #[test]
    fn the_headers_and_the_logs_sit_apart_inside_the_dagon_partition() {
        // The detached headers and the logs in the dagon partition
        // (0x71_0000, 64 KiB), past one another.
        let dagon = 0x71_0000..0x72_0000u32;
        let mut used: Vec<(u32, u32)> = APP_PLACES
            .iter()
            .chain(&CORE_PLACES)
            .map(|p| (p.header, 0x1000))
            .chain(
                [CORE_LOG, APP_LOG]
                    .iter()
                    .flat_map(|l| l.faces.map(|f| (f, l.face_len))),
            )
            .collect();
        for (a, n) in &used {
            assert!(dagon.contains(a) && dagon.contains(&(a + n - 1)), "{a:#x}");
        }
        used.sort();
        for w in used.windows(2) {
            assert!(w[0].0 + w[0].1 <= w[1].0, "{:#x?}", w);
        }
    }
}
