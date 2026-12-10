//! The ESP32-S3's reset causes as DAGON reports them: the code the chip
//! keeps for the last reset (RTC_CNTL_RESET_STATE for the PRO CPU, as the
//! ROM's `rtc_get_reset_reason(0)` and esp-hal's `reset_reason` read it),
//! and the retained word in which the boot core under stage0 carries the
//! cause across its request for the app (`dagon_node::handed::carry`).

use dagon_port::ResetCause;

/// The retained word of the carried cause: the RTC slow memory word below
/// stage0's cell ([`crate::under_stage0`]), which a reset keeps and no app
/// segment may load over.
pub const CARRIED_CAUSE: u32 = 0x5000_1FF4;

/// The cause of the chip's reset code `code` (ESP-IDF's `soc_reset_reason_t`
/// for the ESP32-S3; esp-hal's `SocResetReason`).
pub const fn cause_of(code: u32) -> ResetCause {
    match code {
        // Power-on (also a chip brown-out or super watchdog), a brown-out of
        // the system, a glitch on the power.
        0x01 | 0x0F | 0x17 => ResetCause::PowerOn,
        // The main and RTC watchdogs, of the core, the CPU or the system,
        // and the super watchdog.
        0x07 | 0x08 | 0x09 | 0x0B | 0x0D | 0x10 | 0x11 | 0x12 => ResetCause::Watchdog,
        // The software resets of the system and of the CPU.
        0x03 | 0x0C => ResetCause::Software,
        // The host over USB (the UART or the JTAG side: espflash, a monitor).
        0x15 | 0x16 => ResetCause::Pin,
        _ => ResetCause::Unknown,
    }
}

/// The cause the running image reports: the chip's, or the one the boot
/// core carried across its request for the app, the word cleared
/// (`dagon_node::handed::take_cause`).
#[cfg(target_arch = "xtensa")]
pub fn taken(chip: ResetCause) -> ResetCause {
    let at = CARRIED_CAUSE as *mut u32;
    dagon_node::handed::take_cause(
        chip,
        // SAFETY: a word of retained RTC slow memory, read and written as
        // a word; nothing else uses it while the image starts.
        || unsafe { core::ptr::read_volatile(at) },
        |w| unsafe { core::ptr::write_volatile(at, w) },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_code_esp_hal_names_has_its_cause() {
        use ResetCause::*;
        // esp-hal 1.2's SocResetReason for the ESP32-S3, with the cause
        // src/sys.rs gave each before this table.
        let named = [
            (0x01, PowerOn),  // ChipPowerOn
            (0x03, Software), // CoreSw
            (0x05, Unknown),  // CoreDeepSleep
            (0x07, Watchdog), // CoreMwdt0
            (0x08, Watchdog), // CoreMwdt1
            (0x09, Watchdog), // CoreRtcWdt
            (0x0B, Watchdog), // CpuMwdt0
            (0x0C, Software), // CpuSw
            (0x0D, Watchdog), // CpuRtcWdt
            (0x0F, PowerOn),  // SysBrownOut
            (0x10, Watchdog), // SysRtcWdt
            (0x11, Watchdog), // CpuMwdt1
            (0x12, Watchdog), // SysSuperWdt
            (0x13, Unknown),  // SysClkGlitch
            (0x14, Unknown),  // CoreEfuseCrc
            (0x15, Pin),      // CoreUsbUart
            (0x16, Pin),      // CoreUsbJtag
            (0x17, PowerOn),  // CorePwrGlitch
        ];
        for (code, cause) in named {
            assert_eq!(cause_of(code), cause, "code {code:#x}");
        }
        assert_eq!(cause_of(0), Unknown);
    }

    #[test]
    fn the_carried_cause_sits_below_the_cell_in_rtc_slow_memory() {
        let (lo, hi) = crate::app_image::RTC_SLOW;
        assert!(lo <= CARRIED_CAUSE && CARRIED_CAUSE + 4 <= hi - 8);
    }
}
