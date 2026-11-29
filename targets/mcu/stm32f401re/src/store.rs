//! Kind S receiver: APP slots and boot core slots with the header inline at
//! the slot start, boot target switches and confirms appended to the state
//! log (one log holds the APP and the boot core records). The store is
//! the shared one of the MCUs with a state log
//! (`dagon_node::log_store`), under this MCU's definition.

use dagon_node::log_store::{LogMcu, LogStore};
#[cfg(any(feature = "hal", test))]
use dagon_proto::payload::Isolation;

/// The STM32F401RE as the log store takes it.
pub enum F401 {}

impl LogMcu for F401 {
    const WRITE_UNIT: usize = crate::WRITE_UNIT as usize;
    const ERASED: u8 = crate::ERASED_VALUE;
    const TRIAL_ATTEMPTS: u8 = crate::TRIAL_ATTEMPTS;
    const SLOT_LAYOUTS: &'static [dagon_port::timeout::SlotLayout] = &crate::SLOT_LAYOUTS;
    const STAGE0: Option<(u32, u32)> = Some((crate::layout::STAGE0, crate::layout::STAGE0_SIZE));

    #[cfg(feature = "hal")]
    fn isolation() -> Option<Isolation> {
        Some(isolation_of(embassy_stm32::pac::FLASH.optcr().read().0))
    }
}

/// The flash sectors of the STM32F401RE (RM0368 section 3.3: 0 to 7).
#[cfg(any(feature = "hal", test))]
const SECTORS: u32 = 8;
#[cfg(any(feature = "hal", test))]
const _: () = assert!(SECTORS <= u8::BITS);

/// The sectors stage0 spans, as nWRP bits: the erase units of
/// `[execution] erase_regions` numbered from the flash start (RM0368
/// section 3.3, each erase unit one sector).
#[cfg(any(feature = "hal", test))]
const ROOT_SECTORS: u32 = {
    let (at, len) = (crate::layout::STAGE0, crate::layout::STAGE0_SIZE);
    let r = &crate::ERASE_REGIONS;
    let (mut mask, mut sector, mut i) = (0u32, 0u32, 0);
    while i < r.len() {
        let mut unit = r[i].start;
        while unit < r[i].start + r[i].len {
            if unit < at + len && at < unit + r[i].unit {
                mask |= 1 << sector;
            }
            unit += r[i].unit;
            sector += 1;
        }
        i += 1;
    }
    assert!(mask != 0, "stage0 lies in no erase region");
    assert!(
        sector <= SECTORS,
        "more erase units than the part's sectors"
    );
    mask
};

/// VERSION's isolation value from the option control register FLASH_OPTCR
/// (RM0368 section 3.8.7): the readout protection level from its RDP byte
/// (0xAA level 0, 0xCC level 2, any other level 1) and the sectors whose
/// nWRP bit is clear (write protected, SPRMOD 0 on this part). Write
/// protection counts as root protection only when it covers every sector
/// of stage0; `wrp_sectors` keeps the whole mask.
#[cfg(any(feature = "hal", test))]
pub fn isolation_of(optcr: u32) -> Isolation {
    use dagon_proto::payload::isolation::protection::{RDP1, RDP2, WRP};
    let rdp = (optcr >> 8) & 0xFF;
    let level = match rdp {
        0xAA => 0,
        0xCC => 2,
        _ => 1,
    };
    // At most 8 sectors, so the mask fits VERSION's `u8`.
    let wrp = (!(optcr >> 16) & ((1 << SECTORS) - 1)) as u8;
    let on = |k| match k {
        RDP1 => level == 1,
        RDP2 => level == 2,
        WRP => u32::from(wrp) & ROOT_SECTORS == ROOT_SECTORS,
        _ => false,
    };
    Isolation::of(
        crate::ISOLATION_KIND,
        crate::BOOT_EXTENSIONS,
        crate::ROOT_PROTECTION,
        on,
        wrp,
    )
}

pub type KindSStore<F> = LogStore<F, F401>;

#[cfg(test)]
mod tests {
    extern crate std;
    use std::vec;
    use std::vec::Vec;

    use super::*;
    use dagon_proto::payload::isolation::protection::{RDP1, RDP2, WRP};

    fn set(i: &Isolation) -> Vec<u8> {
        i.listed().filter(|p| p.on).map(|p| p.kind).collect()
    }

    #[test]
    fn the_option_bytes_give_the_protection_set() {
        // The reset value: level 0, no sector protected (RM0368 3.8.7).
        let factory = isolation_of(0x0FFF_AAED);
        assert_eq!(factory.listed().count(), 3);
        assert_eq!((set(&factory), factory.wrp_sectors), (vec![], 0));
        let level1 = isolation_of(0x0FFF_55ED);
        assert_eq!(set(&level1), [RDP1]);
        let level2 = isolation_of(0x0FFF_CCED);
        assert_eq!(set(&level2), [RDP2]);
        // Sectors 0 and 1 write protected: stage0 (sector 0) is covered.
        let wrp = isolation_of(0x0FFC_AAED);
        assert_eq!((set(&wrp), wrp.wrp_sectors), (vec![WRP], 0b11));
        // Only sector 5 (an APP slot) protected: the root is still writable.
        let app = isolation_of(0x0FDF_AAED);
        assert_eq!((set(&app), app.wrp_sectors), (vec![], 0b10_0000));
        assert_eq!(ROOT_SECTORS, 0b1);
        assert!(factory.boot_extensions && !factory.fuse_tripped);
    }
}
