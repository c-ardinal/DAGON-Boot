//! What the node's measuring builds keep, as the agent reports it in
//! VERSION (`dagon_proto::measured`, `Agent::report_measures`): the host
//! reads the values over the node's own link (`dagon status`, its
//! `measured:` line), on a board with no debug probe as on one with.
//!
//! - an app built with `erase-time` ([`crate::erase_time`]) or
//!   `masked-time` ([`crate::masked_time`]) reports its records while it
//!   runs;
//! - a stage0 or boot core built to measure one of its steps left the
//!   value in the MCU package's retained cell
//!   (`dagon_mcu_common::boot_measure`); every app takes it at its start
//!   ([`take_boot`]) and reports it until its next start.
//!
//! The MCU package hands [`insert`] to the agent when it opens it. A
//! debug probe reads the boot step the app took by symbol
//! ([`DAGON_BOOT_MEASURED`]).

use core::sync::atomic::{AtomicU32, Ordering};

use dagon_mcu_common::boot_measure;
use dagon_proto::measured::{Boot, Measures};

/// The boot step the app took at its start, as the retained cell held
/// it (`dagon_mcu_common::boot_measure::cell`); `[0, 0]` none.
#[no_mangle]
pub static DAGON_BOOT_MEASURED: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

/// Takes the boot step a measuring stage0 or boot core left in the
/// retained cell (`read`, cleared through `write`) and keeps it for
/// [`measures`]. Called once, at the app's start, before the agent
/// serves.
pub fn take_boot(read: impl FnOnce() -> [u32; 2], write: impl FnOnce([u32; 2])) {
    if let Some(b) = boot_measure::take(read, write) {
        let [w0, w1] = boot_measure::cell(b);
        // Stores only: the targets include ARMv6-M, and the serving task
        // that reads them has not started yet.
        DAGON_BOOT_MEASURED[0].store(w0, Ordering::Relaxed);
        DAGON_BOOT_MEASURED[1].store(w1, Ordering::Relaxed);
    }
}

fn boot() -> Option<Boot> {
    boot_measure::of_cell(
        DAGON_BOOT_MEASURED
            .each_ref()
            .map(|w| w.load(Ordering::Relaxed)),
    )
}

#[cfg(feature = "erase-time")]
fn erase() -> Option<dagon_proto::measured::Erase> {
    use crate::erase_time::*;
    let at = |r: &AtomicU32| r.load(Ordering::Relaxed);
    Some(dagon_proto::measured::Erase {
        max_us: at(&DAGON_ERASE_MAX_US),
        count: at(&DAGON_ERASE_COUNT),
        lost_max_us: at(&DAGON_ERASE_LOST_MAX_US),
        feed_gap_max_ms: at(&DAGON_FEED_GAP_MAX_MS),
        recover_max_ms: at(&DAGON_RECOVER_MAX_MS),
        flash_jedec: at(&DAGON_FLASH_JEDEC),
    })
}

#[cfg(not(feature = "erase-time"))]
fn erase() -> Option<dagon_proto::measured::Erase> {
    None
}

#[cfg(feature = "masked-time")]
fn masked() -> Option<dagon_proto::measured::Masked> {
    use crate::masked_time::*;
    Some(dagon_proto::measured::Masked {
        max_us: DAGON_MASKED_MAX_US.load(Ordering::Relaxed),
        count: DAGON_MASKED_COUNT.load(Ordering::Relaxed),
    })
}

#[cfg(not(feature = "masked-time"))]
fn masked() -> Option<dagon_proto::measured::Masked> {
    None
}

/// The records this build reports now ([`insert`] puts them in VERSION).
pub fn measures() -> Measures {
    Measures {
        erase: erase(),
        masked: masked(),
        boot: boot(),
    }
}

/// [`measures`] put into the VERSION body of `len` bytes in `buf`
/// (`dagon_agent::Measured`): what the MCU package hands to the agent.
pub fn insert(buf: &mut [u8], len: usize) -> usize {
    measures().insert(buf, len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagon_proto::measured::boot_kind;

    // One test: the record is global.
    #[test]
    fn the_boot_step_left_in_the_cell_is_taken_once_and_reported() {
        assert_eq!(measures().boot, None);
        let b = Boot {
            kind: boot_kind::DECIDE,
            value: 61_000,
            count: 1,
        };
        let left = boot_measure::cell(b);
        let mut cell = None;
        take_boot(|| left, |c| cell = Some(c));
        assert_eq!(cell, Some(boot_measure::CLEARED));
        assert_eq!(measures().boot, Some(b));
        // A start with nothing left keeps what was taken: this run's.
        take_boot(|| boot_measure::CLEARED, |_| unreachable!());
        assert_eq!(measures().boot, Some(b));
    }
}
