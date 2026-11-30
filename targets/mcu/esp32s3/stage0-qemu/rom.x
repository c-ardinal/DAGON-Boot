/* The ESP32-S3 ROM's functions the test images call (esp-rom-sys 0.1.5
 * ld/esp32s3/rom, MIT OR Apache-2.0). */
ets_printf = 0x400005d0;
software_reset = 0x400006d8;
rom_config_instruction_cache_mode = 0x40001a1c;
rom_config_data_cache_mode = 0x40001a28;
Cache_Suspend_DCache = 0x400018b4;
Cache_Resume_DCache = 0x400018c0;
