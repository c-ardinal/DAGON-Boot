//! Helpers for MCUs written by espflash (`flash` and `deploy`): the app ELF
//! turned into an ESP image (espflash save-image), the bundled unmodified
//! 2nd stage checked against its checksums, the partitions a first write
//! fills and the first otadata entry. Chip, flash size, table offset and
//! the vendor files come from the MCU definition's `espflash` writer.

use std::path::{Path, PathBuf};
use std::process::Command;

use dagon_topology::defs::{Binding, ImageKind, McuDef, Writer};

/// otadata `ota_state` Valid.
const OTA_VALID: u32 = 2;
/// The ESP-IDF partition that selects the OTA slot to boot.
pub(crate) const OTADATA: &str = "otadata";
/// Where espflash puts the 2nd stage (shown in the plan only; espflash
/// places it itself).
// true for the ESP32-S3 (and C3/C6/S2-class chips), not the
// classic ESP32 (0x1000); move to the writer definition when one is added.
pub(crate) const BOOTLOADER_AT: u32 = 0x0;

/// An MCU definition's `espflash` writer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Esp<'a> {
    pub chip: &'a str,
    /// The flash size the bundled 2nd stage was built for (its image
    /// header): every image and every write uses it.
    pub flash_size: &'a str,
    /// Where the 2nd stage reads the partition table (its sdkconfig).
    pub table_at: u32,
    /// Package-relative paths of the 2nd stage and its checksums.
    pub bootloader: &'a str,
    pub checksums: &'a str,
}

impl<'a> Esp<'a> {
    /// `mcu`'s writer when it is `espflash`.
    pub(crate) fn of(mcu: &'a McuDef) -> Option<Esp<'a>> {
        match &mcu.writer {
            Writer::Espflash {
                chip,
                flash_size,
                table_at,
                bootloader,
                checksums,
                ..
            } => Some(Esp {
                chip,
                flash_size,
                table_at: *table_at,
                bootloader,
                checksums,
            }),
            _ => None,
        }
    }
}

/// The partitions a first write fills, by name and offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Layout {
    pub otadata: u32,
    /// The recovery agent's partition.
    pub factory: (String, u32),
    /// The app's slot A partition.
    pub ota_0: (String, u32),
    /// The partition holding the app's detached header, and the header's
    /// absolute address.
    pub dagon: (String, u32),
}

/// The first-write partitions of `mcu`, from its slots (app slot A, the
/// agent) and its partition table (otadata).
pub(crate) fn layout(mcu: &McuDef) -> Result<Layout, String> {
    let slot = |image: ImageKind| {
        mcu.slot_defs
            .iter()
            .zip(&mcu.slots)
            .find(|(d, _)| d.image == image && matches!(d.binding, Binding::A | Binding::Any))
            .ok_or_else(|| format!("{} has no {image:?} slot A", mcu.id))
    };
    let partition = |d: &dagon_topology::defs::SlotDef, what: &str| {
        d.partition
            .clone()
            .ok_or_else(|| format!("{}: the {what} slot names no partition", mcu.id))
    };
    let (app_def, app) = slot(ImageKind::App)?;
    let (agent_def, agent) = slot(ImageKind::Agent)?;
    let header = app_def
        .header_partition
        .clone()
        .ok_or_else(|| format!("{}: the app header names no partition", mcu.id))?;
    let otadata = mcu
        .partition_table
        .iter()
        .find(|p| p.name == OTADATA)
        .ok_or_else(|| format!("the partition table has no offset for {OTADATA}"))?
        .offset;
    Ok(Layout {
        otadata,
        factory: (partition(agent_def, "agent")?, agent.start),
        ota_0: (partition(app_def, "app")?, app.start),
        dagon: (header, app.header_addr),
    })
}

/// Where a first write leaves a copy of the agent's header for an agent
/// image of `payload` bytes on `board`: the last erase unit of the agent's
/// partition (`header_copy_at`), where the node finds it with the header
/// partition erased. `None` when the image reaches that unit.
pub(crate) fn agent_header_copy_at(
    mcu: &McuDef,
    board: Option<&dagon_topology::defs::BoardDef>,
    payload: u32,
) -> Option<u32> {
    let agent = mcu
        .slot_defs
        .iter()
        .zip(&mcu.slots)
        .find(|(d, _)| d.image == ImageKind::Agent)?
        .1;
    let unit = mcu
        .erase_regions_on(board)?
        .iter()
        .find(|r| agent.start >= r.start && agent.start - r.start < r.len)?
        .unit;
    dagon_format::header::header_copy_at(agent.start, agent.size, unit, payload)
}

/// The bundled 2nd stage at `bootloader`, only when its SHA-256 is the one
/// `sums` lists for its file name (the unmodified ESP-IDF build).
pub(crate) fn checked_bootloader(bootloader: &Path, sums: &Path) -> Result<Vec<u8>, String> {
    let list = std::fs::read_to_string(sums).map_err(|e| format!("{}: {e}", sums.display()))?;
    let name = bootloader
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let want = list
        .lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .find(|(_, n)| n.trim().trim_start_matches('*') == name)
        .map(|(sum, _)| sum.trim().to_ascii_lowercase())
        .ok_or_else(|| format!("{} lists no {name}", sums.display()))?;
    let bytes = std::fs::read(bootloader).map_err(|e| format!("{}: {e}", bootloader.display()))?;
    let got = dagon_sign::to_hex(&dagon_format::sha256(&bytes));
    if got != want {
        return Err(format!(
            "{} is not the bundled ESP-IDF 2nd stage (sha256 {got}, {} {want}); \
             nothing is written",
            bootloader.display(),
            sums.display()
        ));
    }
    Ok(bytes)
}

/// CRC of an otadata entry, as the 2nd stage computes it over `ota_seq`
/// (`esp_rom_crc32_le(UINT32_MAX, &seq, 4)`).
fn seq_crc(seq: u32) -> u32 {
    dagon_format::crc32_after(u32::MAX, &seq.to_le_bytes())
}

/// otadata entry 0 selecting ota_0 as Valid (seq 1): the first write starts
/// the app in slot A, confirmed.
pub(crate) fn otadata_slot_a() -> [u8; 32] {
    let mut e = [0xFF; 32];
    e[0..4].copy_from_slice(&1u32.to_le_bytes());
    e[24..28].copy_from_slice(&OTA_VALID.to_le_bytes());
    e[28..32].copy_from_slice(&seq_crc(1).to_le_bytes());
    e
}

/// Turns the app ELF into the ESP image the OTA partitions hold.
pub(crate) fn save_image(esp: &Esp<'_>, elf: &Path, out: &Path) -> Result<Vec<u8>, String> {
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let args = save_image_args(esp, elf, out);
    let o = Command::new("espflash")
        .args(&args)
        .output()
        .map_err(|e| format!("cannot run espflash ({e}); see `dagon doctor`"))?;
    if !o.status.success() {
        return Err(format!(
            "espflash save-image failed for {}: {}",
            elf.display(),
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    std::fs::read(out).map_err(|e| format!("{}: {e}", out.display()))
}

pub(crate) fn save_image_args(esp: &Esp<'_>, elf: &Path, out: &Path) -> Vec<String> {
    let mut a: Vec<String> = [
        "save-image",
        "--chip",
        esp.chip,
        "--flash-size",
        esp.flash_size,
    ]
    .map(String::from)
    .to_vec();
    a.push(elf.display().to_string());
    a.push(out.display().to_string());
    a
}

/// The bundled 2nd stage, its checksums and the partition table of `mcu`,
/// whose package is `pkg`.
pub(crate) fn vendor_files(
    mcu: &McuDef,
    esp: &Esp<'_>,
    pkg: &Path,
) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let table = mcu
        .partitions
        .as_deref()
        .ok_or_else(|| format!("{} has no partition table", mcu.id))?;
    Ok((
        pkg.join(esp.bootloader),
        pkg.join(esp.checksums),
        pkg.join(table),
    ))
}

/// Bytes of the ESP-IDF partition table: its 32-byte entries, the rest
/// 0xFF (no MD5 entry, which readers check only when present).
pub(crate) const TABLE_BYTES: usize = 0xC00;

/// The binary partition table of an ESP-IDF partition table CSV (`# Name,
/// Type, SubType, Offset, Size`, offsets and sizes explicit), as the 2nd
/// stage and espflash read it at the definition's `table_at`.
pub(crate) fn table_bin(csv: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for line in csv.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        let [name, ty, sub, offset, size, ..] = f[..] else {
            return Err(format!("partition row '{line}': 5 fields needed"));
        };
        let ty_n = match ty {
            "app" => 0x00,
            "data" => 0x01,
            n => number(n)
                .filter(|v| *v <= 0xFE)
                .ok_or(format!("partition type '{n}'"))?,
        };
        let sub_n = match (ty_n, sub) {
            (0x00, "factory") => 0x00,
            (0x00, "test") => 0x20,
            (0x00, s) if s.starts_with("ota_") => s[4..]
                .parse::<u32>()
                .ok()
                .filter(|n| *n < 16)
                .map(|n| 0x10 + n)
                .ok_or(format!("partition subtype '{s}'"))?,
            (0x01, "ota") => 0x00,
            (0x01, "phy") => 0x01,
            (0x01, "nvs") => 0x02,
            (0x01, "coredump") => 0x03,
            (0x01, "nvs_keys") => 0x04,
            (0x01, "efuse") => 0x05,
            (0x01, "spiffs") => 0x82,
            (_, s) => number(s)
                .filter(|v| *v <= 0xFE)
                .ok_or(format!("partition subtype '{s}'"))?,
        };
        let at = number(offset).ok_or(format!("partition '{name}' offset '{offset}'"))?;
        let len = number(size).ok_or(format!("partition '{name}' size '{size}'"))?;
        if name.len() > 16 {
            return Err(format!("partition name '{name}' is over 16 bytes"));
        }
        out.extend([0xAA, 0x50, ty_n as u8, sub_n as u8]);
        out.extend(at.to_le_bytes());
        out.extend(len.to_le_bytes());
        let mut label = [0u8; 16];
        label[..name.len()].copy_from_slice(name.as_bytes());
        out.extend(label);
        out.extend(0u32.to_le_bytes());
    }
    if out.len() >= TABLE_BYTES {
        return Err("the partition table holds over 95 rows".into());
    }
    out.resize(TABLE_BYTES, 0xFF);
    Ok(out)
}

/// `0x...`, decimal, or a K / M multiple.
fn number(s: &str) -> Option<u32> {
    let (digits, mul) = match s.as_bytes().last() {
        Some(b'K' | b'k') => (&s[..s.len() - 1], 1024),
        Some(b'M' | b'm') => (&s[..s.len() - 1], 1024 * 1024),
        _ => (s, 1),
    };
    let v = match digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        Some(h) => u32::from_str_radix(h, 16).ok()?,
        None => digits.parse().ok()?,
    };
    v.checked_mul(mul)
}

#[cfg(test)]
// Tests set up and inspect their own scratch folders directly.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use dagon_topology::defs::Registry;

    fn s3() -> &'static McuDef {
        Registry::builtin().mcu("esp32s3").unwrap()
    }

    /// The rows as ESP-IDF's gen_esp32part.py packs them (`<2sBBLL16sL`:
    /// magic 0xAA50, type, subtype, offset, size, name, flags).
    #[test]
    fn the_partition_table_is_packed_as_esp_idf_reads_it() {
        let csv = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../targets/mcu/esp32s3/partitions.csv"),
        )
        .unwrap();
        let t = table_bin(&csv).unwrap();
        assert_eq!(t.len(), TABLE_BYTES);
        let row = |i: usize| {
            let r = &t[i * 32..][..32];
            let w = |o: usize| u32::from_le_bytes(r[o..o + 4].try_into().unwrap());
            let name =
                String::from_utf8(r[12..28].iter().copied().take_while(|b| *b != 0).collect());
            ((r[0], r[1], r[2], r[3]), w(4), w(8), name.unwrap(), w(28))
        };
        assert_eq!(
            row(0),
            ((0xAA, 0x50, 1, 0), 0xD000, 0x2000, "otadata".into(), 0)
        );
        assert_eq!(
            row(1),
            ((0xAA, 0x50, 0, 0), 0x1_0000, 0x10_0000, "factory".into(), 0)
        );
        assert_eq!(
            row(2),
            (
                (0xAA, 0x50, 0, 0x10),
                0x11_0000,
                0x30_0000,
                "ota_0".into(),
                0
            )
        );
        assert_eq!(
            row(3),
            (
                (0xAA, 0x50, 0, 0x11),
                0x41_0000,
                0x30_0000,
                "ota_1".into(),
                0
            )
        );
        assert_eq!(
            row(4),
            (
                (0xAA, 0x50, 0x40, 0),
                0x71_0000,
                0x1_0000,
                "dagon".into(),
                0
            )
        );
        assert!(t[5 * 32..].iter().all(|b| *b == 0xFF));
        assert!(table_bin("x, app, ota_16, 0x0, 1K\n").is_err());
        assert!(table_bin("x, app\n").is_err());
    }

    #[test]
    fn the_layout_comes_from_the_definition_and_matches_signing() {
        let l = layout(s3()).unwrap();
        assert_eq!(
            l,
            Layout {
                otadata: 0xD000,
                factory: ("factory".into(), 0x1_0000),
                ota_0: ("ota_0".into(), 0x11_0000),
                dagon: ("dagon".into(), 0x71_0000),
            }
        );
        use dagon_format::header::{image_kind, slot_binding};
        let s = dagon_sign::image::slot("esp32s3", image_kind::APP, slot_binding::A).unwrap();
        assert_eq!((s.load_addr, s.header_addr), (l.ota_0.1, l.dagon.1));
        assert!(layout(Registry::builtin().mcu("rp2040").unwrap()).is_err());
    }

    #[test]
    fn the_writer_parameters_are_the_definitions() {
        let e = Esp::of(s3()).unwrap();
        assert_eq!(
            (e.chip, e.flash_size, e.table_at),
            ("esp32s3", "16mb", 0x8000)
        );
        assert!(Esp::of(Registry::builtin().mcu("stm32f401re").unwrap()).is_none());
    }

    #[test]
    fn the_first_otadata_entry_is_ota_0_valid() {
        let e = otadata_slot_a();
        assert_eq!(&e[0..4], &[1, 0, 0, 0]);
        assert!(e[4..24].iter().all(|&b| b == 0xFF));
        assert_eq!(&e[24..28], &[2, 0, 0, 0]);
        // The value the manual procedure writes (its printf), and that the
        // watch's 2nd stage accepted.
        assert_eq!(&e[28..32], &[0x9a, 0x98, 0x43, 0x47]);
    }

    #[test]
    fn only_the_unmodified_bootloader_passes() {
        let pkg = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../targets/mcu/esp32s3");
        let esp = Esp::of(s3()).unwrap();
        let (bl, sums, table) = vendor_files(s3(), &esp, &pkg).unwrap();
        assert!(table.is_file());
        assert!(checked_bootloader(&bl, &sums).is_ok());

        let d = std::env::temp_dir().join(format!("dagon-esp-bl-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (bl2, sums2) = (d.join("bootloader.bin"), d.join("SHA256SUMS"));
        std::fs::copy(&sums, &sums2).unwrap();
        let mut bytes = std::fs::read(&bl).unwrap();
        bytes[100] ^= 1;
        std::fs::write(&bl2, &bytes).unwrap();
        let e = checked_bootloader(&bl2, &sums2).unwrap_err();
        assert!(e.contains("not the bundled ESP-IDF 2nd stage"), "{e}");
        std::fs::write(&sums2, "00  other.bin\n").unwrap();
        assert!(checked_bootloader(&bl2, &sums2).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
