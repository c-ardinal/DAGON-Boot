//! What a measuring build keeps, as VERSION reports it
//! (site/src/content/docs/en/explanation/lifecycle-events.md 5.4, numbers
//! 0x20 to 0x22, past the numbers below 32 the extensions' Diagnostics
//! may answer): the host reads the records over the node's own link, so
//! a board needs neither a debug probe nor a person counting blinks.
//!
//! - [`Erase`] (0x20): an app built with `erase-time`;
//! - [`Masked`] (0x21): an app built with `masked-time`;
//! - [`Boot`] (0x22): a stage0 or bootloader built to measure one of its
//!   steps kept the value in a retained cell before it went on to start
//!   the app; the app took it at its start.
//!
//! Each value is a fixed run of little-endian `u32`s ([`Boot`] a kind
//! byte first). The agent inserts them after the summary set, each only
//! where the reply still has room for it within what the requester takes,
//! so a node that measures nothing answers VERSION as before.

use crate::field::{read, FieldSpec, MsgSpec};
use crate::Status;

/// The VERSION numbers of the records.
pub const ERASE: u8 = 0x20;
pub const MASKED: u8 = 0x21;
pub const BOOT: u8 = 0x22;

/// What one flash erase costs (dagon-node's `erase_time`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Erase {
    /// The longest single erase, microseconds on the reference clock.
    pub max_us: u32,
    /// The erase operations timed.
    pub count: u32,
    /// The most the app's clock fell behind the reference over one erase,
    /// microseconds.
    pub lost_max_us: u32,
    /// The longest time between two watchdog feeds, milliseconds.
    pub feed_gap_max_ms: u32,
    /// The longest time from the end of an erase to the next reply sent,
    /// milliseconds.
    pub recover_max_ms: u32,
    /// The flash chip's JEDEC ID (`0x00MMTTCC`), 0 where none was read.
    pub flash_jedec: u32,
}

/// How long DAGON's own code masks interrupts (dagon-node's
/// `masked_time`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Masked {
    /// The longest critical section, microseconds.
    pub max_us: u32,
    /// The critical sections timed.
    pub count: u32,
}

/// One step of the boot measured before the app started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boot {
    /// [`boot_kind`].
    pub kind: u8,
    /// The step's value: CPU cycles for [`boot_kind::VERIFY`],
    /// microseconds for the others.
    pub value: u32,
    /// The checks timed ([`boot_kind::VERIFY`]); 1 for the others.
    pub count: u32,
}

/// [`Boot::kind`] codes. A reader shows a code it does not know as a
/// number.
pub mod boot_kind {
    /// Stage0's longest signature check (`verify-time`), CPU cycles on
    /// stage0's clock.
    pub const VERIFY: u8 = 1;
    /// The boot core's start to the end of its listen window
    /// (`listen-time`), microseconds.
    pub const LISTEN: u8 = 2;
    /// The boot core's decision, the app's check included
    /// (`decide-time`), microseconds.
    pub const DECIDE: u8 = 3;

    /// The code's name in `dagon status`.
    pub fn name(kind: u8) -> Option<&'static str> {
        Some(match kind {
            VERIFY => "verify",
            LISTEN => "listen",
            DECIDE => "decide",
            _ => return None,
        })
    }
}

/// The records a node reports: each one its build keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Measures {
    pub erase: Option<Erase>,
    pub masked: Option<Masked>,
    pub boot: Option<Boot>,
}

const WORD: usize = 4;

fn put(out: &mut [u8], words: &[u32]) -> Option<usize> {
    let n = words.len() * WORD;
    let room = out.get_mut(..n)?;
    for (o, w) in room.chunks_exact_mut(WORD).zip(words) {
        o.copy_from_slice(&w.to_le_bytes());
    }
    Some(n)
}

fn words<const N: usize>(b: &[u8]) -> Option<[u32; N]> {
    if b.len() != N * WORD {
        return None;
    }
    let mut out = [0u32; N];
    for (o, w) in out.iter_mut().zip(b.chunks_exact(WORD)) {
        *o = u32::from_le_bytes(w.try_into().ok()?);
    }
    Some(out)
}

impl Erase {
    pub const LEN: usize = 6 * WORD;

    /// Written at the start of `out`: its length; `None` without room.
    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        put(
            out,
            &[
                self.max_us,
                self.count,
                self.lost_max_us,
                self.feed_gap_max_ms,
                self.recover_max_ms,
                self.flash_jedec,
            ],
        )
    }

    pub fn parse(b: &[u8]) -> Option<Self> {
        let [max_us, count, lost_max_us, feed_gap_max_ms, recover_max_ms, flash_jedec] = words(b)?;
        Some(Erase {
            max_us,
            count,
            lost_max_us,
            feed_gap_max_ms,
            recover_max_ms,
            flash_jedec,
        })
    }
}

impl Masked {
    pub const LEN: usize = 2 * WORD;

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        put(out, &[self.max_us, self.count])
    }

    pub fn parse(b: &[u8]) -> Option<Self> {
        let [max_us, count] = words(b)?;
        Some(Masked { max_us, count })
    }
}

impl Boot {
    pub const LEN: usize = 1 + 2 * WORD;

    pub fn encode(&self, out: &mut [u8]) -> Option<usize> {
        let (kind, rest) = out.split_first_mut()?;
        *kind = self.kind;
        put(rest, &[self.value, self.count]).map(|n| n + 1)
    }

    pub fn parse(b: &[u8]) -> Option<Self> {
        let (&kind, rest) = b.split_first()?;
        let [value, count] = words(rest)?;
        Some(Boot { kind, value, count })
    }
}

const FIELDS: [FieldSpec; 3] = [
    FieldSpec::opt(ERASE as u16, Erase::LEN as u8, Erase::LEN as u8),
    FieldSpec::opt(MASKED as u16, Masked::LEN as u8, Masked::LEN as u8),
    FieldSpec::opt(BOOT as u16, Boot::LEN as u8, Boot::LEN as u8),
];

/// The records only: the reader skips VERSION's other numbers.
const RESP: MsgSpec = MsgSpec {
    core: 0,
    fields: &FIELDS,
    bulk: false,
};

impl Measures {
    /// None of the records: a build that measures nothing.
    pub const NONE: Measures = Measures {
        erase: None,
        masked: None,
        boot: None,
    };

    pub fn is_empty(&self) -> bool {
        *self == Self::NONE
    }

    /// The records in a VERSION response body.
    pub fn of_version(b: &[u8]) -> Result<Self, Status> {
        let p = read(b, &RESP).map_err(Status::from)?;
        let [erase, masked, boot] = FIELDS.map(|f| p.field(&f));
        Ok(Measures {
            erase: erase
                .map(Erase::parse)
                .map(|r| r.ok_or(Status::Arg))
                .transpose()?,
            masked: masked
                .map(Masked::parse)
                .map(|r| r.ok_or(Status::Arg))
                .transpose()?,
            boot: boot
                .map(Boot::parse)
                .map(|r| r.ok_or(Status::Arg))
                .transpose()?,
        })
    }

    /// The VERSION body of `len` bytes in `buf` with these records put in
    /// where their numbers place them, the larger first, each only where
    /// `buf` still has room for it: its new length.
    pub fn insert(&self, buf: &mut [u8], mut len: usize) -> usize {
        for id in [ERASE, MASKED, BOOT] {
            let value = |out: &mut [u8]| self.version_field(id, out);
            len = crate::field::insert_field(buf, len, id, value).unwrap_or(len);
        }
        len
    }

    /// The value of VERSION number `id` ([`ERASE`], [`MASKED`], [`BOOT`])
    /// at the start of `out`: its length; `None` for a record this build
    /// does not keep, or without room.
    pub fn version_field(&self, id: u8, out: &mut [u8]) -> Option<usize> {
        match id {
            ERASE => self.erase?.encode(out),
            MASKED => self.masked?.encode(out),
            BOOT => self.boot?.encode(out),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::FieldWriter;

    #[test]
    fn each_record_round_trips_through_a_version_body() {
        let m = Measures {
            erase: Some(Erase {
                max_us: 412_345,
                count: 3,
                lost_max_us: 0,
                feed_gap_max_ms: 450,
                recover_max_ms: 12,
                flash_jedec: 0x00EF_4018,
            }),
            masked: Some(Masked {
                max_us: 12,
                count: 3_456,
            }),
            boot: Some(Boot {
                kind: boot_kind::LISTEN,
                value: 52_000,
                count: 1,
            }),
        };
        let mut b = [0u8; 96];
        let mut w = FieldWriter::new(&mut b);
        // A summary value before the records: skipped by this reader.
        w.field(&FieldSpec::opt(0x0D, 1, 1), &[3]).unwrap();
        for (id, f) in [ERASE, MASKED, BOOT].into_iter().zip(&FIELDS) {
            let mut v = [0u8; 32];
            let n = m.version_field(id, &mut v).unwrap();
            w.field(f, &v[..n]).unwrap();
        }
        let n = w.len();
        assert_eq!(Measures::of_version(&b[..n]), Ok(m));
        assert_eq!(Measures::of_version(&[]), Ok(Measures::NONE));
        assert!(Measures::NONE.is_empty());
    }

    #[test]
    fn a_record_without_room_is_left_out() {
        let e = Erase::default();
        assert_eq!(e.encode(&mut [0u8; Erase::LEN - 1]), None);
        let b = Boot {
            kind: boot_kind::VERIFY,
            value: 1,
            count: 1,
        };
        assert_eq!(b.encode(&mut [0u8; Boot::LEN]), Some(Boot::LEN));
        assert_eq!(b.encode(&mut [0u8; 4]), None);
        assert_eq!(Measures::NONE.version_field(ERASE, &mut [0u8; 64]), None);
    }
}
