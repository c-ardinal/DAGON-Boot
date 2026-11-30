//! The test app: sets the caches up from IRAM, as ESP-IDF's and esp-hal's
//! start code does, then runs from flash through the MMU and tells so.
#![no_std]
#![no_main]

use dagon_esp32s3_stage0_qemu::{say, stay, tell_measure};

extern "C" {
    fn rom_config_instruction_cache_mode(size: u32, ways: u8, line: u8);
    fn rom_config_data_cache_mode(size: u32, ways: u8, line: u8);
    fn Cache_Suspend_DCache() -> u32;
    fn Cache_Resume_DCache(autoload: u32);
}

/// ESP-IDF's defaults for the ESP32-S3: a 16 KiB instruction cache and a
/// 32 KiB data cache, 8 ways, 32-byte lines.
const ICACHE: (u32, u8, u8) = (0x4000, 8, 32);
const DCACHE: (u32, u8, u8) = (0x8000, 8, 32);

#[no_mangle]
#[link_section = ".iram_text"]
pub extern "C" fn app_start() -> ! {
    // SAFETY: the ROM's cache set-up in the order esp-hal's
    // `configure_cpu_caches` calls it; nothing runs from flash before.
    unsafe {
        rom_config_instruction_cache_mode(ICACHE.0, ICACHE.1, ICACHE.2);
        Cache_Suspend_DCache();
        rom_config_data_cache_mode(DCACHE.0, DCACHE.1, DCACHE.2);
        Cache_Resume_DCache(0);
    }
    from_flash()
}

#[inline(never)]
fn from_flash() -> ! {
    tell_measure();
    say(c"app: running from flash\n");
    stay()
}
