//! The retained cell a stage0 or boot core built to measure one of its
//! steps leaves the value in for the app (`dagon_proto::measured::Boot`):
//! the measuring build goes on to start the app as a normal one does, and
//! the app takes the cell at its start and reports the value in VERSION,
//! so the host reads it over the node's own link.
//!
//! Two words the MCU package keeps through the jumps from stage0 to the
//! boot core to the app (and its resets but power-on): word 0 is [`TAG`]
//! with the count of checks in bits 8 to 15 and the kind in bits 0 to 7,
//! word 1 the value. Whatever else the words hold (a power-on's, a cell
//! taken) reads as no record.

use dagon_proto::measured::Boot;

/// Word 0's high half when the cell holds a record.
pub const TAG: u32 = 0xD6B0_0000;
const TAG_MASK: u32 = 0xFFFF_0000;
/// The cell with no record.
pub const CLEARED: [u32; 2] = [0, 0];

/// The cell that holds `b` (a count past 255 kept as 255).
pub fn cell(b: Boot) -> [u32; 2] {
    let count = b.count.min(0xFF);
    [TAG | count << 8 | u32::from(b.kind), b.value]
}

/// The record the cell holds, if any.
pub fn of_cell([tagged, value]: [u32; 2]) -> Option<Boot> {
    let kind = (tagged & 0xFF) as u8;
    if tagged & TAG_MASK != TAG || kind == 0 {
        return None;
    }
    Some(Boot {
        kind,
        value,
        count: (tagged >> 8) & 0xFF,
    })
}

/// The record the cell holds, read through `read`; a cell that held one
/// is cleared through `write`, so the next start reports only what a
/// measuring build left then.
pub fn take(read: impl FnOnce() -> [u32; 2], write: impl FnOnce([u32; 2])) -> Option<Boot> {
    let b = of_cell(read())?;
    write(CLEARED);
    Some(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagon_proto::measured::boot_kind;

    #[test]
    fn a_record_round_trips_and_anything_else_is_none() {
        let b = Boot {
            kind: boot_kind::VERIFY,
            value: 48_750_000,
            count: 2,
        };
        assert_eq!(of_cell(cell(b)), Some(b));
        let many = Boot { count: 300, ..b };
        assert_eq!(of_cell(cell(many)).map(|b| b.count), Some(255));
        assert_eq!(of_cell(CLEARED), None);
        assert_eq!(of_cell([TAG, 5]), None, "no kind");
        assert_eq!(of_cell([0x1234_0102, 5]), None, "not the tag");
    }

    #[test]
    fn take_clears_only_a_cell_that_held_a_record() {
        let b = Boot {
            kind: boot_kind::LISTEN,
            value: 52_000,
            count: 1,
        };
        let mut written = None;
        assert_eq!(take(|| cell(b), |c| written = Some(c)), Some(b));
        assert_eq!(written, Some(CLEARED));
        let mut written = None;
        assert_eq!(take(|| [7, 7], |c| written = Some(c)), None);
        assert_eq!(written, None, "memory a power-on left stays as it is");
    }
}
