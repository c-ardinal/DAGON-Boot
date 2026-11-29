//! What one flash erase costs on the node, measured by an app built with
//! feature `erase-time` (lifecycle-events 11.3: the worst-case erase time
//! of the board's part, the watchdog margin left at the end of one erase,
//! and the link's recovery after it). A debug probe reads the records by
//! symbol while the app runs; a board with no probe blinks them
//! ([`crate::readout`]).
//!
//! - [`DAGON_ERASE_MAX_US`]: the longest single flash erase operation (one
//!   erase unit), on the MCU package's reference clock ([`Reference`]),
//!   with [`DAGON_ERASE_COUNT`] the operations timed;
//! - [`DAGON_ERASE_LOST_MAX_US`]: the most the app's clock (the one the
//!   guard and the link's deadlines read) fell behind the reference over
//!   one erase: 0 where the clock keeps counting through it;
//! - [`DAGON_FEED_GAP_MAX_MS`]: the longest time between two feeds of the
//!   hardware watchdog, on the app's clock with every erase's loss between
//!   the two feeds added back: the watchdog period less this is the margin
//!   left;
//! - [`DAGON_RECOVER_MAX_MS`]: the longest time from the end of an erase
//!   to the reply that followed it having left (the parent's retry
//!   answered), on the app's clock, rounded up to a whole millisecond (at
//!   least 1 once a reply was recorded, 0 while none was): the replies go
//!   through [`Replies`];
//! - [`DAGON_FLASH_JEDEC`]: the JEDEC ID the flash chip answered at the
//!   start (maker, memory type, capacity in its low three bytes), on an
//!   MCU package that reads one: the part whose erase time is measured.
//!
//! Loads and stores only: the targets include ARMv6-M, and an erase may
//! run with interrupts masked. The records are written by one task at a
//! time (the erase and the reply by the serving task, the feed inside the
//! guard's critical section or by the serving task).

use core::sync::atomic::{AtomicU32, Ordering};

use dagon_port::{Link, LinkError, LinkKind, Reconnect};

/// The longest single erase, microseconds on the reference clock.
#[no_mangle]
pub static DAGON_ERASE_MAX_US: AtomicU32 = AtomicU32::new(0);
/// How many erase operations were timed.
#[no_mangle]
pub static DAGON_ERASE_COUNT: AtomicU32 = AtomicU32::new(0);
/// The most the app's clock lost against the reference over one erase,
/// microseconds.
#[no_mangle]
pub static DAGON_ERASE_LOST_MAX_US: AtomicU32 = AtomicU32::new(0);
/// The longest time between two hardware watchdog feeds, milliseconds,
/// the clock the erases between them lost included.
#[no_mangle]
pub static DAGON_FEED_GAP_MAX_MS: AtomicU32 = AtomicU32::new(0);
/// The longest time from the end of an erase to the next reply sent,
/// milliseconds, at least 1 once a reply was recorded.
#[no_mangle]
pub static DAGON_RECOVER_MAX_MS: AtomicU32 = AtomicU32::new(0);

/// The flash chip's JEDEC ID (0x00MMTTCC), 0 where none was read.
#[no_mangle]
pub static DAGON_FLASH_JEDEC: AtomicU32 = AtomicU32::new(0);

/// The three bytes of a JEDEC ID, maker first, as a board with no probe
/// blinks them after [`blinked`].
pub fn jedec_bytes(id: u32) -> [u32; 3] {
    let [_, maker, kind, capacity] = id.to_be_bytes();
    [maker, kind, capacity].map(u32::from)
}

/// No time recorded yet.
const NONE: u32 = u32::MAX;
static LAST_FEED_MS: AtomicU32 = AtomicU32::new(NONE);
static ERASE_END_MS: AtomicU32 = AtomicU32::new(NONE);
/// The clock the erases since the last feed lost, microseconds: an erase
/// plan erases unit after unit without a feed between them.
static LOST_SINCE_FEED_US: AtomicU32 = AtomicU32::new(0);

/// A free-running counter that keeps counting while an erase stalls the
/// CPU or masks interrupts (a cycle counter, a 64-bit hardware timer):
/// `ticks` wraps, `per_us` ticks make a microsecond.
#[derive(Clone, Copy)]
pub struct Reference {
    pub ticks: fn() -> u32,
    pub per_us: u32,
}

/// Runs the erase `f`, timing it on `reference` and on the app's clock
/// `app_us` (microseconds since boot). Erases longer than the reference's
/// wrap are not measured right: the longest erase unit of any MCU is a
/// few seconds, and every reference wraps after more than 50 s.
pub fn timed<R>(reference: Reference, app_us: fn() -> u64, f: impl FnOnce() -> R) -> R {
    let (t0, a0) = ((reference.ticks)(), app_us());
    let r = f();
    let (t1, a1) = ((reference.ticks)(), app_us());
    note_erase(
        t1.wrapping_sub(t0) / reference.per_us.max(1),
        a1.saturating_sub(a0),
        a1 / 1_000,
    );
    r
}

fn max(at: &AtomicU32, v: u32) {
    if v > at.load(Ordering::Relaxed) {
        at.store(v, Ordering::Relaxed);
    }
}

fn ms32(ms: u64) -> u32 {
    // NONE stays the "not yet" mark: a clock at it reads one less.
    u32::try_from(ms).unwrap_or(NONE - 1).min(NONE - 1)
}

fn note_erase(us: u32, app_us: u64, end_ms: u64) {
    max(&DAGON_ERASE_MAX_US, us);
    let app = u32::try_from(app_us).unwrap_or(u32::MAX);
    let lost = us.saturating_sub(app);
    max(&DAGON_ERASE_LOST_MAX_US, lost);
    let since = LOST_SINCE_FEED_US.load(Ordering::Relaxed);
    LOST_SINCE_FEED_US.store(since.saturating_add(lost), Ordering::Relaxed);
    let n = DAGON_ERASE_COUNT.load(Ordering::Relaxed);
    DAGON_ERASE_COUNT.store(n.saturating_add(1), Ordering::Relaxed);
    ERASE_END_MS.store(ms32(end_ms), Ordering::Relaxed);
}

/// The hardware watchdog was fed at `now_ms` on the app's clock.
pub fn fed(now_ms: u64) {
    let now = ms32(now_ms);
    let last = LAST_FEED_MS.load(Ordering::Relaxed);
    LAST_FEED_MS.store(now, Ordering::Relaxed);
    let lost_ms = LOST_SINCE_FEED_US.load(Ordering::Relaxed).div_ceil(1_000);
    LOST_SINCE_FEED_US.store(0, Ordering::Relaxed);
    if last != NONE {
        max(
            &DAGON_FEED_GAP_MAX_MS,
            now.saturating_sub(last).saturating_add(lost_ms),
        );
    }
}

/// A reply left at `now_ms` on the app's clock (sent whole: [`Replies`],
/// or the MCU package's own successful write): the first after an erase
/// records the recovery, rounded up so a reply within the erase's last
/// millisecond still reads as one.
pub fn replied(now_ms: u64) {
    let end = ERASE_END_MS.load(Ordering::Relaxed);
    if end != NONE {
        ERASE_END_MS.store(NONE, Ordering::Relaxed);
        max(
            &DAGON_RECOVER_MAX_MS,
            ms32(now_ms).saturating_sub(end).saturating_add(1),
        );
    }
}

/// A link whose replies sent whole are noted ([`replied`]) at `now_ms` on
/// the app's clock: the serving loop's link in an `erase-time` build, so a
/// write that failed (the host gone) records no recovery.
pub struct Replies<L> {
    link: L,
    now_ms: fn() -> u64,
}

impl<L: Link> Replies<L> {
    pub fn new(link: L, now_ms: fn() -> u64) -> Self {
        Replies { link, now_ms }
    }
}

impl<L: Link> Link for Replies<L> {
    fn max_payload(&self) -> usize {
        self.link.max_payload()
    }
    fn reconnect(&self) -> Reconnect {
        self.link.reconnect()
    }
    fn kind(&self) -> LinkKind {
        self.link.kind()
    }
    fn addr(&self) -> u8 {
        self.link.addr()
    }
    async fn read_frame(&mut self) -> Result<&[u8], LinkError> {
        self.link.read_frame().await
    }
    async fn write_frame(&mut self, frame: &[u8]) -> Result<(), LinkError> {
        self.link.write_frame(frame).await?;
        replied((self.now_ms)());
        Ok(())
    }
    async fn no_reply(&mut self) -> Result<(), LinkError> {
        self.link.no_reply().await
    }
    async fn flush(&mut self) -> Result<(), LinkError> {
        self.link.flush().await
    }
}

/// The records in the order a board with no probe blinks them: the
/// longest erase (milliseconds, rounded up), the clock lost over one
/// (milliseconds, rounded up), the longest feed gap and the longest
/// recovery.
pub fn blinked() -> [u32; 4] {
    let ms = |us: u32| us.div_ceil(1_000);
    [
        ms(DAGON_ERASE_MAX_US.load(Ordering::Relaxed)),
        ms(DAGON_ERASE_LOST_MAX_US.load(Ordering::Relaxed)),
        DAGON_FEED_GAP_MAX_MS.load(Ordering::Relaxed),
        DAGON_RECOVER_MAX_MS.load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod tests {
    use core::sync::atomic::AtomicU64;

    use super::*;

    static TICKS: AtomicU32 = AtomicU32::new(0);
    static APP: AtomicU64 = AtomicU64::new(0);

    fn ticks() -> u32 {
        TICKS.load(Ordering::Relaxed)
    }
    fn app() -> u64 {
        APP.load(Ordering::Relaxed)
    }
    const REF: Reference = Reference { ticks, per_us: 84 };

    /// One erase of `us` on the reference, of which the app's clock sees
    /// `seen_us`.
    fn erase(us: u32, seen_us: u64) {
        timed(REF, app, || {
            TICKS.store(
                TICKS.load(Ordering::Relaxed).wrapping_add(us * 84),
                Ordering::Relaxed,
            );
            APP.fetch_add(seen_us, Ordering::Relaxed);
        });
    }

    // One test: the records are global.
    #[test]
    fn a_jedec_id_blinks_maker_type_and_capacity() {
        // W25Q128JV: Winbond, SPI type 0x40, 2^24 bytes.
        assert_eq!(jedec_bytes(0x00EF_4018), [0xEF, 0x40, 0x18]);
    }

    #[test]
    fn an_erase_its_lost_clock_the_feed_gap_and_the_recovery_are_kept() {
        // A reference about to wrap.
        TICKS.store(u32::MAX - 1_000, Ordering::Relaxed);
        APP.store(10_000_000, Ordering::Relaxed);
        fed(10_000);
        erase(400_000, 400_000);
        erase(2_400_000, 2_000_000);
        erase(45_000, 45_000);
        assert_eq!(DAGON_ERASE_COUNT.load(Ordering::Relaxed), 3);
        assert_eq!(DAGON_ERASE_MAX_US.load(Ordering::Relaxed), 2_400_000);
        assert_eq!(DAGON_ERASE_LOST_MAX_US.load(Ordering::Relaxed), 400_000);
        // Fed again after the erases: 10.000 s to 12.445 s on the app's
        // clock, which lost 0.4 s over them: 2.845 s on the reference.
        fed(app() / 1_000);
        assert_eq!(DAGON_FEED_GAP_MAX_MS.load(Ordering::Relaxed), 2_845);
        // Two erases between the same two feeds lose their sum.
        erase(400_000, 100_000);
        erase(400_000, 100_000);
        fed(app() / 1_000 + 100);
        assert_eq!(DAGON_FEED_GAP_MAX_MS.load(Ordering::Relaxed), 2_845);
        assert_eq!(DAGON_ERASE_LOST_MAX_US.load(Ordering::Relaxed), 400_000);
        erase(1_600_000, 100_000);
        erase(1_600_000, 100_000);
        fed(app() / 1_000);
        // 0.1 s on the app's clock since the last feed, 3.0 s lost.
        assert_eq!(DAGON_FEED_GAP_MAX_MS.load(Ordering::Relaxed), 3_100);
        // The reply 30 ms after the last erase, rounded up; one that
        // follows no erase records nothing.
        replied(app() / 1_000 + 30);
        replied(app() / 1_000 + 9_000);
        assert_eq!(DAGON_RECOVER_MAX_MS.load(Ordering::Relaxed), 31);
        assert_eq!(blinked(), [2_400, 1_500, 3_100, 31]);
    }
}
