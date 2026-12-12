//! How long a boot core's steps take, measured on the node: a boot core
//! built to measure one step keeps the microseconds it took in a record
//! ([`keep`]) and in the retained cell the app takes at its start
//! ([`crate::boot_measure`]), then goes on to start the app as a normal
//! one does: the app reports the value in VERSION, read over the node's
//! own link.
//!
//! - [`DAGON_LISTEN_US`] (boot core feature `listen-time`): from the boot
//!   core's start to the end of its listen window, when no STAY came.
//! - [`DAGON_DECIDE_US`] (boot core feature `decide-time`): the boot
//!   decision, the signature check of the app it starts included.
//!
//! The records stay in the boot core's image (a measuring build has them;
//! samples/hardware-test measure.py checks the image it wrote by them).

use core::sync::atomic::{AtomicU32, Ordering};

use dagon_proto::measured::{boot_kind, Boot};

/// Microseconds from the boot core's start to the end of its listen
/// window; 0 until then.
#[no_mangle]
pub static DAGON_LISTEN_US: AtomicU32 = AtomicU32::new(0);
/// Microseconds the boot decision took; 0 until it is taken.
#[no_mangle]
pub static DAGON_DECIDE_US: AtomicU32 = AtomicU32::new(0);

/// The step a record measures.
#[derive(Clone, Copy)]
pub enum Step {
    Listen,
    Decide,
}

/// Keeps `us` (at most `u32::MAX`) in the step's record and leaves it in
/// the retained cell through `write` (`crate::boot_measure::cell`).
pub fn keep(step: Step, us: u64, write: impl FnOnce([u32; 2])) {
    let (record, kind) = match step {
        Step::Listen => (&DAGON_LISTEN_US, boot_kind::LISTEN),
        Step::Decide => (&DAGON_DECIDE_US, boot_kind::DECIDE),
    };
    let value = u32::try_from(us).unwrap_or(u32::MAX);
    // A store only: the targets include ARMv6-M, and one core runs here.
    record.store(value, Ordering::Relaxed);
    write(crate::boot_measure::cell(Boot {
        kind,
        value,
        count: 1,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_stores_saturates_and_leaves_the_cell() {
        let mut cell = [0; 2];
        keep(Step::Listen, 61_000, |c| cell = c);
        assert_eq!(DAGON_LISTEN_US.load(Ordering::Relaxed), 61_000);
        let b = crate::boot_measure::of_cell(cell).unwrap();
        assert_eq!((b.kind, b.value, b.count), (boot_kind::LISTEN, 61_000, 1));
        keep(Step::Decide, u64::MAX, |c| cell = c);
        assert_eq!(DAGON_DECIDE_US.load(Ordering::Relaxed), u32::MAX);
        assert_eq!(
            crate::boot_measure::of_cell(cell).unwrap().kind,
            boot_kind::DECIDE
        );
    }
}
