//! Stage0's layout on the ESP32-S3: the boot core slot, the two logs and
//! the retained cell, shared by stage0, the boot core (../bootcore) and
//! the emulator test images (../stage0-qemu).
//!
//! The places hold on the board (M5StopWatch, samples/hardware-test
//! esp_stage0.py, PASS, the record in GitHub issue 55): an app started
//! by stage0 and reset left every word of RTC slow memory below the
//! record unchanged (`changed 0` over 0x5000_0000..0x5000_1E00 at each
//! second start; DAGON's own app, samples/esp32s3-app, links nothing
//! there: its `.rtc_slow.*` sections are empty), and the RTC STORE registers in use at stage0's start
//! were STORE1 and STORE4, the ROM's (the slow clock calibration and the
//! boot flags), so the cell lives in RTC slow memory and in no STORE
//! register. The RTC watchdog's slow clock rate is not fixed here: stage0
//! takes the ROM's calibration from STORE1 (`wdt::arm`).

use dagon_core::boot::{places, Place};
use dagon_core::log::LogLayout;
use dagon_mcu_esp32s3::slots;

/// The boot core: the factory partition, its header detached into the
/// dagon partition (the definition's `agent` slot).
pub static CORE_PLACES: [Place; 1] = places(slots::AGENT_PLACES);

/// APP slot A (ota_0, the definition's `app` slot) and B (ota_1, as the
/// definition's `[[slot_layout]]` app b gives it).
pub static APP_PLACES: [Place; 2] = [
    places(slots::APP_PLACES)[0],
    Place::detached(0x71_1000, 0x41_0000, 0x30_0000),
];

/// The boot core log and the app log: two face pairs of 8 KiB in the
/// dagon partition (0x71_0000, 64 KiB), past the three header sectors.
pub static CORE_LOG: LogLayout = LogLayout {
    faces: [0x71_4000, 0x71_6000],
    face_len: 0x2000,
};
pub static APP_LOG: LogLayout = LogLayout {
    faces: [0x71_8000, 0x71_A000],
    face_len: 0x2000,
};

/// The retained cell: the last two words of RTC slow memory (8 KiB from
/// 0x5000_0000), kept across a main system reset.
pub const CELL: [u32; 2] = [0x5000_1FF8, 0x5000_1FFC];

/// The word below the cell in which the boot core carries the reset cause
/// across its request for the app (`dagon_mcu_esp32s3::reset`).
pub const CAUSE: u32 = dagon_mcu_esp32s3::reset::CARRIED_CAUSE;

/// What no app segment may load over: the carried cause and the cell.
pub const KEPT: (u32, u32) = (CAUSE, CELL[1] + 4);
