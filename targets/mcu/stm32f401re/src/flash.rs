//! The internal flash behind the `dagon_port::Flash` port
//! (erase and write only inside [`FLASH_REGIONS`]).

use dagon_port::{Flash, FlashError, FlashRegion};
use embassy_stm32::flash::{Blocking, Flash as Hal, FLASH_BASE, FLASH_SIZE, WRITE_SIZE};
use embassy_stm32::peripherals::FLASH;
use embassy_stm32::Peri;

use crate::layout::FLASH_REGIONS;

// The driver writes whole `WRITE_SIZE` words.
const _: () = assert!(
    (crate::WRITE_UNIT as usize).is_multiple_of(WRITE_SIZE),
    "[execution] write_unit is not a multiple of the flash driver's write size"
);

pub struct F401Flash<'d>(Hal<'d, Blocking>);

impl<'d> F401Flash<'d> {
    pub fn new(p: Peri<'d, FLASH>) -> Self {
        F401Flash(Hal::new_blocking(p))
    }
}

fn region(addr: u32, len: u32) -> Result<&'static FlashRegion, FlashError> {
    FLASH_REGIONS
        .iter()
        .find(|r| addr >= r.start && addr.saturating_add(len) <= r.start + r.len)
        .ok_or(FlashError::Range)
}

fn offset(addr: u32, len: usize) -> Result<u32, FlashError> {
    let off = addr
        .checked_sub(FLASH_BASE as u32)
        .ok_or(FlashError::Range)?;
    (off as usize + len <= FLASH_SIZE)
        .then_some(off)
        .ok_or(FlashError::Range)
}

/// Runs the erase `f`, timed in an `erase-time` build ([`erase_clock`]).
#[cfg(feature = "erase-time")]
fn measured<R>(f: impl FnOnce() -> R) -> R {
    dagon_node::erase_time::timed(erase_clock::reference(), erase_clock::app_us, f)
}

#[cfg(not(feature = "erase-time"))]
fn measured<R>(f: impl FnOnce() -> R) -> R {
    f()
}

impl Flash for F401Flash<'_> {
    fn geometry(&self) -> &[FlashRegion] {
        &FLASH_REGIONS
    }

    fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), FlashError> {
        let off = offset(addr, buf.len())?;
        self.0.blocking_read(off, buf).map_err(|_| FlashError::Hw)
    }

    fn erase(&mut self, addr: u32, len: u32) -> Result<(), FlashError> {
        let r = region(addr, len)?;
        if !(addr - r.start).is_multiple_of(r.erase_size) || !len.is_multiple_of(r.erase_size) {
            return Err(FlashError::Align);
        }
        let off = offset(addr, len as usize)?;
        measured(|| self.0.blocking_erase(off, off + len)).map_err(|_| FlashError::Hw)
    }

    fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), FlashError> {
        let r = region(addr, data.len() as u32)?;
        if !addr.is_multiple_of(r.write_size) || !(data.len() as u32).is_multiple_of(r.write_size) {
            return Err(FlashError::Align);
        }
        let off = offset(addr, data.len())?;
        self.0.blocking_write(off, data).map_err(|_| FlashError::Hw)
    }
}

/// The clocks an `erase-time` build times each erase on: the cycle
/// counter (DWT CYCCNT, counting through the stall, unlike the timer
/// interrupt `embassy-time` counts periods by) as the reference, and the
/// app's `embassy-time` clock, whose loss over an erase is the measure of
/// the timer's continuation.
#[cfg(feature = "erase-time")]
pub mod erase_clock {
    use core::sync::atomic::{AtomicU32, Ordering};

    use dagon_node::erase_time::Reference;

    static PER_US: AtomicU32 = AtomicU32::new(0);

    fn cycles() -> u32 {
        cortex_m::peripheral::DWT::cycle_count()
    }

    pub fn app_us() -> u64 {
        embassy_time::Instant::now().as_micros()
    }

    /// Starts the cycle counter and measures its rate against the app's
    /// clock over 10 ms (no erase runs yet): the node's start calls it
    /// before the first erase.
    pub fn start() {
        // SAFETY: only the trace and cycle counter enable bits are set; no
        // other code of the node uses the DCB or the DWT.
        let mut p = unsafe { cortex_m::Peripherals::steal() };
        p.DCB.enable_trace();
        p.DWT.enable_cycle_counter();
        let (c0, a0) = (cycles(), app_us());
        embassy_time::block_for(embassy_time::Duration::from_millis(10));
        let (c1, a1) = (cycles(), app_us());
        let us = u32::try_from(a1.saturating_sub(a0))
            .unwrap_or(u32::MAX)
            .max(1);
        PER_US.store((c1.wrapping_sub(c0) / us).max(1), Ordering::Relaxed);
    }

    pub fn reference() -> Reference {
        Reference {
            ticks: cycles,
            per_us: PER_US.load(Ordering::Relaxed),
        }
    }
}
