//! The clocks an `erase-time` build times each erase on: the cycle
//! counter (DWT CYCCNT, counting through the stall, unlike the timer
//! interrupt `embassy-time` counts periods by) as the reference, and the
//! app's `embassy-time` clock, whose loss over an erase is the measure of
//! the timer's continuation.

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
/// clock over 10 ms (no erase runs yet), to the nearest cycle: the node's start calls it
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
    // To the nearest cycle: truncating 83.99 to 83 would read every erase
    // 1.2 % long, more than the loss `measure.py` tolerates.
    let cycles = c1.wrapping_sub(c0);
    PER_US.store(((cycles + us / 2) / us).max(1), Ordering::Relaxed);
}

pub fn reference() -> Reference {
    Reference {
        ticks: cycles,
        per_us: PER_US.load(Ordering::Relaxed),
    }
}
