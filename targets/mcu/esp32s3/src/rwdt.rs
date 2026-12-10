//! The RTC watchdog's stage 0 hold value for a period, computed from the
//! calibrated RTC slow clock.

/// Fraction bits of the calibrated slow clock period esp-hal keeps in
/// RTC_CNTL_STORE1 (us, fixed point; esp-hal 1.2 `RtcClock::CAL_FRACT`).
pub const CAL_FRACT: u32 = 19;

/// The stage 0 hold value for `period_ms`: slow clock ticks of the period
/// at the calibrated period `cal` (us with [`CAL_FRACT`] fraction bits,
/// above 0), counted in 64 bits, shifted right by 1 + the eFuse
/// WDT_DELAY_SEL `multiplier` as esp-hal 1.2 `Rwdt::set_timeout` does. A
/// count past 32 bits is held at the longest, never cut to a shorter one.
pub const fn stage0_hold(period_ms: u32, cal: u32, multiplier: u8) -> u32 {
    let ticks = ((period_ms as u64 * 1000) << CAL_FRACT) / cal as u64;
    let ticks = if ticks > u32::MAX as u64 {
        u32::MAX
    } else {
        ticks as u32
    };
    ticks >> (1 + multiplier)
}

/// The slow clock rates a calibration in STORE1 may give: the RC_SLOW_CLK
/// (nominal 136 kHz; the ROM's calibration on the M5StopWatch 138.4 to
/// 138.6 kHz, GitHub issue 55) and a 32.768 kHz crystal an app may select,
/// with room on both sides. Anything else is no calibration (0 after a
/// power-on before the ROM wrote it, or a word an app reused).
pub const SLOW_HZ_RANGE: (u32, u32) = (20_000, 200_000);

/// The rate taken without a calibration: above every RC_SLOW_CLK rate
/// measured (138.6 kHz), so a period counted at it runs at least as long
/// as asked on the board's oscillator, never shorter.
pub const FALLBACK_SLOW_HZ: u32 = 150_000;

/// The calibrated slow clock period (us with [`CAL_FRACT`] fraction bits) of
/// a slow clock running `hz`.
pub const fn cal_of(hz: u32) -> u32 {
    ((1_000_000u64 << CAL_FRACT) / hz as u64) as u32
}

/// The calibration stage0 and the boot core count a period with: STORE1
/// as the ROM (or the app before the reset) left it when it is a rate
/// within [`SLOW_HZ_RANGE`], else [`FALLBACK_SLOW_HZ`]'s.
pub const fn slow_cal(store1: u32) -> u32 {
    if store1 >= cal_of(SLOW_HZ_RANGE.1) && store1 <= cal_of(SLOW_HZ_RANGE.0) {
        store1
    } else {
        cal_of(FALLBACK_SLOW_HZ)
    }
}

/// 8 times the slow clock ticks in a millisecond at the calibration `cal`,
/// rounded up: (1000 us << [`CAL_FRACT`] << 3) fits 32 bits, so stage0
/// counts a period with one 32-bit division and no 64-bit one (which
/// would cost it about 1 KiB of its 30 KiB).
pub const fn ticks8_per_ms(cal: u32) -> u32 {
    const NUM: u32 = (1000 << CAL_FRACT) << 3;
    NUM.div_ceil(cal)
}

/// [`stage0_hold`] at the rate [`ticks8_per_ms`] gives: never shorter than
/// the exact count, longer by at most an eighth of a tick a millisecond
/// (0.1 % at the RC_SLOW_CLK, 0.4 % at a 32.768 kHz crystal).
pub const fn stage0_hold_at(period_ms: u32, ticks8: u32, multiplier: u8) -> u32 {
    let ticks = (period_ms as u64 * ticks8 as u64) >> 3;
    let ticks = if ticks > u32::MAX as u64 {
        u32::MAX
    } else {
        ticks as u32
    };
    ticks >> (1 + multiplier)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ROM's calibrations recorded on the M5StopWatch (STORE1 at
    /// stage0's start) are taken as they are; no calibration and words out
    /// of range fall back to a rate above the measured one, so the period
    /// is never shorter than asked.
    #[test]
    fn stage0_takes_the_roms_calibration_or_a_rate_above_the_measured_one() {
        for rom in [0x0039_C666, 0x0039_DCCD] {
            assert_eq!(slow_cal(rom), rom);
            let hz = (1_000_000u64 << CAL_FRACT) / u64::from(rom);
            assert!((138_000..139_000).contains(&hz), "{hz}");
        }
        for word in [0, 1, u32::MAX, cal_of(1_000_000), cal_of(10_000)] {
            assert_eq!(slow_cal(word), cal_of(FALLBACK_SLOW_HZ), "{word:#x}");
        }
        assert_eq!(slow_cal(cal_of(32_768)), cal_of(32_768));
        // Stage0's 32-bit count is the exact one or at most 0.5 %
        // longer, over the range and every period of `[watchdog] range_ms`.
        for hz in [
            SLOW_HZ_RANGE.0,
            32_768,
            136_000,
            138_600,
            FALLBACK_SLOW_HZ,
            SLOW_HZ_RANGE.1,
        ] {
            let c = cal_of(hz);
            for m in 0..=3 {
                for ms in [1, 4_000, 8_000, 3_600_000] {
                    let exact = u64::from(stage0_hold(ms, c, m));
                    let fast = u64::from(stage0_hold_at(ms, ticks8_per_ms(c), m));
                    assert!(
                        fast >= exact && fast <= exact + exact / 200 + 1,
                        "{hz} {m} {ms}: {fast} {exact}"
                    );
                }
            }
        }
        // At the fallback the period runs longer than asked on the
        // measured oscillator.
        let ticks = u64::from(stage0_hold(4_000, cal_of(FALLBACK_SLOW_HZ), 0)) * 2;
        assert!(ticks * 1000 / 138_600 >= 4_000, "{ticks}");
    }

    /// The calibrated period of a slow clock running `hz`.
    const fn cal(hz: u64) -> u32 {
        ((1_000_000u64 << CAL_FRACT) / hz) as u32
    }

    /// The ticks of `ms` at `hz`, computed wide.
    fn wide(ms: u32, cal: u32, multiplier: u8) -> u64 {
        (((u64::from(ms) * 1000) << CAL_FRACT) / u64::from(cal)) >> (1 + multiplier)
    }

    /// The longest period of `[watchdog] range_ms` (3,600,000 ms) at the
    /// nominal 136 kHz RC_SLOW_CLK and at a slow clock calibrated at
    /// 1.19 MHz: the ticks fit 32 bits before the shift, and the hold value
    /// is the wide computation.
    #[test]
    fn the_longest_period_fits_32_bits_at_any_calibrated_slow_clock() {
        for hz in [136_000, 1_190_000] {
            let c = cal(hz);
            let ticks = ((3_600_000u64 * 1000) << CAL_FRACT) / u64::from(c);
            assert!(ticks <= u64::from(u32::MAX), "{hz} Hz: {ticks}");
            for m in 0..=3 {
                for ms in [1, 4_000, 3_600_000] {
                    assert_eq!(
                        u64::from(stage0_hold(ms, c, m)),
                        wide(ms, c, m),
                        "{hz} {m} {ms}"
                    );
                }
            }
        }
        assert_eq!(
            crate::WATCHDOG_RANGE_MS,
            (1, 3_600_000),
            "the range the tick count is checked for"
        );
    }

    /// A period whose ticks pass 32 bits is held at the longest count,
    /// never at a wrapped (shorter) one.
    #[test]
    fn a_count_past_32_bits_saturates_and_never_wraps() {
        let c = cal(1_190_000);
        assert!(wide(30_000_000, c, 0) > u64::from(u32::MAX >> 1));
        assert_eq!(stage0_hold(30_000_000, c, 0), u32::MAX >> 1);
        assert_eq!(stage0_hold(u32::MAX, c, 3), u32::MAX >> 4);
    }
}
