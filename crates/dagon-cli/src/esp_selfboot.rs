//! The first write of an espflash MCU on DAGON's own port (`port =
//! "self-boot"`, a definition's port profile): stage0's ROM image at flash
//! 0x0 in place of the ESP-IDF 2nd stage, the partition table, then what a
//! self-boot first install holds ([`dagon_sign::provision::first_install`]:
//! the boot core and app slot A with their detached headers, both state logs
//! provisioned). espflash erases the dagon partition, then writes each run
//! of those bytes from its own file.

use std::path::{Path, PathBuf};

use dagon_format::header::{image_kind, slot_binding};
use dagon_sign::image;
use dagon_sign::provision;
use dagon_topology::defs::McuDef;
use dagon_topology::Topology;
use ed25519_compact::KeyPair;

use crate::commands::{command_lines, image_for_node, node_mcu, FirstWrite, SignOpts};
use crate::config::{read_file, ProvisionInputs};
use crate::esp::{self, Esp};
use crate::esp_image::{build_image, chip};

/// The partition stage0's port keeps the headers and state logs in.
const DAGON: &str = "dagon";

/// The plan's lines for these files.
pub(crate) fn plan(mcu: &McuDef, e: &Esp<'_>) -> Result<Vec<String>, String> {
    let row = |file: &str, at: String, what: &str| format!("{file:<16}{at:<13}({what})");
    let stage0 = mcu.layout.stage0.ok_or("no stage0 region")?;
    let (dagon_at, _) = partition(mcu, DAGON)?;
    Ok(vec![
        row("stage0.bin", format!("at {:#x}", stage0.at), "DAGON stage0"),
        row(
            "partitions.bin",
            format!("at {:#x}", e.table_at),
            "partition table",
        ),
        row(
            "bootcore.bin",
            format!("in {}", slot_partition(mcu, image_kind::BOOTCORE)?),
            "boot core",
        ),
        row(
            "body.bin",
            format!("in {}", slot_partition(mcu, image_kind::APP)?),
            "app, slot A",
        ),
        row(
            "flash-*.bin",
            format!("in {DAGON}"),
            &format!("headers and state logs, {DAGON} erased at {dagon_at:#x} first"),
        ),
    ])
}

/// Writes the first-install files of `node` into `out` and returns the
/// espflash commands (without the port). `app_image` is the app's ESP
/// image (espflash's, as the app runs MMU-mapped); stage0 and the boot core
/// are built into ROM-loadable images here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn files(
    reg: &dagon_topology::defs::Registry,
    t: &Topology,
    node: &str,
    i: &ProvisionInputs,
    app_image: &[u8],
    key: &KeyPair,
    csv: &str,
    out: &Path,
    base: &Path,
) -> Result<FirstWrite, String> {
    let mcu = node_mcu(reg, t, node)?;
    let e = Esp::of(mcu).ok_or("not an espflash MCU")?;
    let rom = chip(e.chip)?;
    let region = mcu.layout.stage0.ok_or("no stage0 region")?;
    let stage0_elf = i
        .stage0
        .as_ref()
        .ok_or_else(|| format!("{node}: no stage0 built"))?;
    let stage0 = build_image(&read_file(stage0_elf)?, rom, e.flash_size)
        .map_err(|e| format!("stage0: {e}"))?;
    let room = (region.size as usize).min(e.table_at.saturating_sub(region.at) as usize);
    if stage0.len() > room {
        return Err(format!(
            "stage0 is {} bytes, {room} fit before the partition table",
            stage0.len()
        ));
    }
    let core = build_image(&read_file(&i.bootcore)?, rom, e.flash_size)
        .map_err(|e| format!("boot core: {e}"))?;
    let version = crate::values::version(i.version.as_deref().ok_or("no app version")?)?;
    let core_version = match &i.bootcore_version {
        Some(v) => crate::values::version(v)?,
        None => version,
    };
    let opts = |version, min_bootcore| SignOpts {
        version,
        release_seq: i.release_seq.unwrap_or(1),
        min_bootcore,
        proto: i.proto_version.unwrap_or(1),
        bits: None,
    };
    let sign = |kind, bytes: &[u8], o: SignOpts| {
        image_for_node(reg, t, node, kind, slot_binding::A, bytes, Some(&o), key)
    };
    let core = sign(
        image_kind::BOOTCORE,
        &core,
        opts(core_version, Default::default()),
    )?;
    let app = sign(image_kind::APP, app_image, opts(version, core_version))?;
    let slot = |kind| {
        image::slot_with(reg, &mcu.id, kind, slot_binding::A)
            .ok_or_else(|| format!("{} has no slot A for image kind {kind}", mcu.id))
    };
    let mut f = provision::first_install(
        mcu,
        Some(&stage0),
        (&slot(image_kind::BOOTCORE)?, &core),
        (&slot(image_kind::APP)?, &app),
    )?;
    f.put(e.table_at, &esp::table_bin(csv)?);

    let dest = crate::genfs::Out::of(base, out)?;
    let file = |name: &str, bytes: &[u8]| -> Result<PathBuf, String> {
        crate::genfs::write_out(base, &dest.join(name)?, bytes)?;
        Ok(out.join(name))
    };
    // The signed images and stage0 on their own, as a later rewrite of one
    // of them takes it.
    file("stage0.bin", &stage0)?;
    file("bootcore.img", &core)?;
    file("app-a.img", &app)?;
    let s = |v: &str| v.to_string();
    let common = [s("--chip"), s(e.chip)];
    let (dagon_at, dagon_len) = partition(mcu, DAGON)?;
    let mut erase = vec![s("erase-region")];
    erase.extend(common.clone());
    erase.extend([format!("{dagon_at:#x}"), format!("{dagon_len:#x}")]);
    let mut commands = vec![erase];
    let mut files = Vec::new();
    for (at, bytes) in f.runs() {
        let path = file(&format!("flash-{at:08x}.bin"), &bytes)?;
        let mut c = vec![s("write-bin")];
        c.extend(common.clone());
        c.extend([format!("{at:#x}"), path.display().to_string()]);
        commands.push(c);
        files.push((at, path));
    }
    crate::genfs::write_out(
        base,
        &dest.join("commands.txt")?,
        command_lines("espflash", &commands).as_bytes(),
    )?;
    Ok(FirstWrite::Espflash { files, commands })
}

/// `(offset, size)` of partition `name` of `mcu`.
fn partition(mcu: &McuDef, name: &str) -> Result<(u32, u32), String> {
    mcu.partition_table
        .iter()
        .find(|p| p.name == name)
        .map(|p| (p.offset, p.size))
        .ok_or_else(|| format!("{} has no partition '{name}'", mcu.id))
}

/// The partition slot A of image kind `kind` is in.
fn slot_partition(mcu: &McuDef, kind: u8) -> Result<String, String> {
    mcu.slot_defs
        .iter()
        .find(|s| s.image.wire() == kind)
        .and_then(|s| s.partition.clone())
        .ok_or_else(|| format!("{} has no partition slot for image kind {kind}", mcu.id))
}

#[cfg(test)]
// Tests set up and inspect their own scratch folders directly.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::esp_image::tests::elf;
    use dagon_format::statelog::{self, FaceHeader, Record};

    const IRAM: u32 = 0x403C_B700;
    const DRAM: u32 = 0x3FCE_5700;

    #[test]
    fn the_first_write_holds_stage0_the_table_both_images_and_both_logs() {
        let base = std::env::temp_dir().join(format!("dagon-selfboot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(
            base.join(crate::config::CONFIG_FILE),
            "format = 1\n[mcu_override.esp32s3]\nport = \"self-boot\"\n",
        )
        .unwrap();
        let cfg = Config {
            base: base.clone(),
            ..Config::default()
        };
        let reg = crate::defs::registry(&cfg).unwrap();
        let yaml = include_str!("../../../topology/sample.yaml")
            .replace("port: vendor-stage2", "port: self-boot");
        let t = dagon_topology::parse_str(&yaml).unwrap();
        let file = |n: &str, b: &[u8]| {
            std::fs::write(base.join(n), b).unwrap();
            base.join(n)
        };
        let i = ProvisionInputs {
            stage0: Some(file("stage0.elf", &elf(IRAM, &[(IRAM, &[0x11; 64])], 0))),
            bootcore: file(
                "core.elf",
                &elf(IRAM, &[(DRAM, &[2; 8]), (IRAM, &[0x22; 96])], 0),
            ),
            app: base.join("unused"),
            version: Some("0.1.0".into()),
            bootcore_version: Some("0.2.0".into()),
            release_seq: None,
            proto_version: None,
        };
        let app = vec![0xE9; 7000];
        let key = KeyPair::from_seed(ed25519_compact::Seed::new([7; 32]));
        let csv = include_str!("../../../targets/mcu/esp32s3/partitions-self-boot.csv");
        let out = base.join("out");
        let w = files(&reg, &t, "watch", &i, &app, &key, csv, &out, &base).unwrap();
        let FirstWrite::Espflash { files, commands } = w else {
            panic!("{w:?}")
        };
        let flash = {
            let mut f = vec![0xFF; 0x72_0000];
            for (at, p) in &files {
                let b = std::fs::read(p).unwrap();
                f[*at as usize..][..b.len()].copy_from_slice(&b);
            }
            f
        };
        let stage0 = std::fs::read(out.join("stage0.bin")).unwrap();
        assert_eq!(&flash[..stage0.len()], &stage0[..]);
        assert_eq!(stage0[0], 0xE9, "a ROM image at 0x0");
        assert_eq!(
            &flash[0x8000..0x8020],
            &esp::table_bin(csv).unwrap()[..0x20]
        );
        // The boot core in core_a, the app in ota_0, each header in its
        // sector of the dagon partition, signed for that image.
        let core = std::fs::read(out.join("bootcore.img")).unwrap();
        let app_img = std::fs::read(out.join("app-a.img")).unwrap();
        let (hc, hd) = (dagon_format::header::HEADER_SIZE, core.len());
        assert_eq!(&flash[0x71_2000..][..hc], &core[..hc]);
        assert_eq!(&flash[0x1_0000..][..hd - hc], &core[hc..]);
        assert_eq!(&flash[0x71_0000..][..hc], &app_img[..hc]);
        assert_eq!(&flash[0x11_0000..][..app.len()], &app[..]);
        let h = image::verify_image(&core, &key.pk).unwrap();
        assert_eq!(
            (h.image_kind, h.load_addr),
            (image_kind::BOOTCORE, 0x1_0000)
        );
        assert_eq!(h.port_kind, dagon_format::header::port_kind::SELF_BOOT);
        let h = image::verify_image(&app_img, &key.pk).unwrap();
        assert_eq!((h.image_kind, h.load_addr), (image_kind::APP, 0x11_0000));
        // Each log's face A names its image, face B is blank.
        for (face, target, img) in [
            (0x71_4000usize, statelog::target::BOOTCORE, &core),
            (0x71_8000, statelog::target::APP, &app_img),
        ] {
            let at = |o: usize| -> &[u8; 32] { flash[o..][..32].try_into().unwrap() };
            assert_eq!(FaceHeader::parse(at(face)).map(|f| f.generation), Ok(1));
            let r = Record::parse(at(face + statelog::FACE_HEADER_SIZE)).unwrap();
            assert_eq!((r.kind, r.target), (statelog::kind::PROVISION, target));
            let raw: [u8; 512] = img[..512].try_into().unwrap();
            assert_eq!(r.digest16, dagon_format::header::header_digest16(&raw));
            assert!(flash[face + 0x2000..][..0x2000].iter().all(|b| *b == 0xFF));
        }
        // espflash erases the dagon partition, then writes every run.
        assert_eq!(commands[0][..2], ["erase-region", "--chip"]);
        assert_eq!(commands[0][3..], ["0x710000", "0x10000"]);
        assert!(commands[1..].iter().all(|c| c[0] == "write-bin"));
        assert_eq!(commands.len(), files.len() + 1);
        let plan = plan(
            reg.mcu("esp32s3").unwrap(),
            &Esp::of(reg.mcu("esp32s3").unwrap()).unwrap(),
        )
        .unwrap()
        .join("\n");
        for want in [
            "stage0.bin      at 0x0",
            "partitions.bin  at 0x8000",
            "in core_a",
            "in ota_0",
        ] {
            assert!(plan.contains(want), "{want}: {plan}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
