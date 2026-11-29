//! Re-attach of the USB Serial/JTAG device to a host that never resets the
//! bus ([`dagon_mcu_common::reattach`]), behind the feature `usb-reattach`
//! until the hardware shows the ESP32-S3 needs it: the RP2040 does behind
//! some hubs after a reset, and this chip's pull-up, held by its USB pad
//! logic, has not been seen in that case yet (samples/hardware-test
//! README, "USB re-attach").
//!
//! The pull-up goes through USB_SERIAL_JTAG_CONF0 (pad pull override, D+
//! pull-up) and the bus resets are counted from the raw
//! USB_BUS_RESET interrupt, cleared on its own bit, so esp-hal's driver,
//! which uses the serial interrupts only, is not disturbed.

use core::sync::atomic::{AtomicU32, Ordering};

use dagon_mcu_common::reattach::{Pullup, Reattach, DETACH_MS, WAIT_MS};
use embassy_time::{Instant, Timer};
use esp_hal::peripherals::USB_DEVICE;

// The first re-attach ends before an unconfirmed app is reset. The trial
// period (4 s) is shorter than all the tries (`SPAN_MS`); a host that has
// not reset the bus by then sees the device again after that reset, as
// without this module.
const _: () = assert!(WAIT_MS + DETACH_MS < crate::TRIAL_WDT_MS as u64);

/// Bus resets seen since start.
static RESETS: AtomicU32 = AtomicU32::new(0);

/// Counts a latched bus reset and clears only its own raw bit.
fn resets() -> u32 {
    let usb = USB_DEVICE::regs();
    if usb.int_raw().read().usb_bus_reset().bit_is_set() {
        usb.int_clr()
            .write(|w| w.usb_bus_reset().clear_bit_by_one());
        RESETS.fetch_add(1, Ordering::Relaxed);
    }
    RESETS.load(Ordering::Relaxed)
}

/// The D+ pull-up. Detach overrides the pad pulls with both off; attach
/// gives the pad its own pull-up back (with the pins swapped by eFuse,
/// esp-hal's override that sets the pull-up on D+, which is then repeated).
struct PadPullup {
    swapped: bool,
}

impl Pullup for PadPullup {
    fn attach(&mut self) {
        USB_DEVICE::regs().conf0().modify(|_, w| {
            if self.swapped {
                w.pad_pull_override().set_bit();
                w.dm_pullup().clear_bit();
                w.dp_pullup().set_bit()
            } else {
                w.dp_pullup().clear_bit();
                w.pad_pull_override().clear_bit()
            }
        });
    }
    fn detach(&mut self) {
        USB_DEVICE::regs().conf0().modify(|_, w| {
            w.pad_pull_override().set_bit();
            w.dp_pullup().clear_bit();
            w.dm_pullup().clear_bit()
        });
    }
}

/// Steps the re-attach from the device's start until the host resets the
/// bus or the tries are used up.
#[embassy_executor::task]
pub async fn run() {
    let now = || Instant::now().as_millis();
    let mut pullup = PadPullup {
        swapped: esp_hal::efuse::read_bit(esp_hal::efuse::USB_EXCHG_PINS),
    };
    let mut r = Reattach::new(now(), resets());
    while let Some(at) = r.step(now(), resets(), &mut pullup) {
        Timer::at(Instant::from_millis(at)).await;
    }
}
