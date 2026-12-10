use std::collections::BTreeSet;

use dagon_topology::{check_str_with, defs::Registry, Report, Severity};

fn check_str(yaml: &str) -> Report {
    check_str_with(Registry::builtin(), yaml)
}

const DEMO: &str = include_str!("../../../topology/sample.yaml");

const HUB_WATCH: &str = "      - { node: hub, port: pio-uart, pins: { tx: 26, rx: 27 } }";

fn mutate(from: &str, to: &str) -> String {
    assert!(DEMO.contains(from), "sample has no {from:?}");
    DEMO.replacen(from, to, 1)
}

fn error_rules(yaml: &str) -> BTreeSet<&'static str> {
    check_str(yaml).errors().map(|i| i.rule).collect()
}

fn info_rules(yaml: &str) -> BTreeSet<&'static str> {
    check_str(yaml)
        .issues
        .into_iter()
        .filter(|i| i.severity == Severity::Info)
        .map(|i| i.rule)
        .collect()
}

fn assert_fires(yaml: &str, rule: &str) {
    let rules = error_rules(yaml);
    assert!(rules.contains(rule), "expected {rule}, got {rules:?}");
}

#[test]
fn sample_is_clean() {
    let report = check_str(DEMO);
    assert!(report.issues.is_empty(), "{:?}", report.issues);
    assert!(report.is_pushable());
}

#[test]
fn unparseable_document_is_v01() {
    assert_fires(&mutate("role: coordinator", "role: boss"), "V-01");
    assert_fires("not: [valid", "V-01");
}

/// A name the 構成 writes as a string and this DAGON does not have is said
/// by name, with the names it has, apart from a malformed document.
#[test]
fn a_kind_this_dagon_does_not_know_is_named() {
    use dagon_topology::schema::{LinkKind, UplinkHost};
    let said = |yaml: String| {
        let report = check_str(&yaml);
        let issues: Vec<_> = report.errors().collect();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].rule, "V-01");
        issues[0].message.clone()
    };
    let m = said(mutate("  - kind: i2c", "  - kind: lora"));
    assert!(
        m.contains("this DAGON does not know the link kind `lora`"),
        "{m}"
    );
    for name in LinkKind::NAMES {
        assert!(m.contains(&format!("`{name}`")), "{name}: {m}");
    }
    let m = said(mutate("rom_entry: stm32-i2c-rom", "rom_entry: swd-probe"));
    assert!(
        m.contains("this DAGON does not know the ROM entry `swd-probe`"),
        "{m}"
    );
    // The names are the definitions': no list of them is in the code.
    let names = dagon_topology::defs::Registry::builtin().rom_entries();
    assert_eq!(
        names,
        [
            ("stm32-i2c-rom", 3),
            ("force-download-boot", 1),
            ("m5pm1", 2)
        ]
    );
    for (name, _) in names {
        assert!(m.contains(&format!("`{name}`")), "{name}: {m}");
    }
    let m = said(mutate(
        "role: coordinator",
        "role: coordinator\n    uplink: { kind: usb-cdc, host: satellite }",
    ));
    assert!(
        m.contains("this DAGON does not know the uplink host `satellite`"),
        "{m}"
    );
    for name in UplinkHost::NAMES {
        assert!(m.contains(&format!("`{name}`")), "{name}: {m}");
    }
}

/// Every name reads back to the value that writes it, so a kind added to a
/// list is read with no other change (and no format number moves).
#[test]
fn every_name_reads_as_its_own_value() {
    use dagon_topology::schema::{LinkKind, RomEntry, UplinkHost};
    for k in LinkKind::ALL {
        assert_eq!(LinkKind::from_name(k.name()), Some(*k));
        assert_eq!(yaml_serde::from_str::<LinkKind>(k.name()).unwrap(), *k);
    }
    assert_eq!(LinkKind::NAMES.len(), LinkKind::ALL.len());
    let reg = dagon_topology::defs::Registry::builtin();
    for (name, code) in reg.rom_entries() {
        assert_eq!(reg.rom_entry_code(name), Some(code));
        assert_eq!(reg.rom_entry_name(code), Some(name));
        assert_eq!(yaml_serde::from_str::<RomEntry>(name).unwrap().name(), name);
    }
    for h in UplinkHost::ALL {
        assert_eq!(UplinkHost::from_name(h.name()), Some(*h));
        assert_eq!(yaml_serde::from_str::<UplinkHost>(h.name()).unwrap(), *h);
    }
}

#[test]
fn v01_schema_version() {
    assert_fires(&mutate("dagon: 2", "dagon: 1"), "V-01");
    assert_fires(&mutate("dagon: 2", "dagon: 3"), "V-01");
}

#[test]
fn v01_missing_i2c_address() {
    assert_fires(&mutate(", addr: 0x42", ""), "V-01");
    // An end that gives an address gives its pins.
    assert_fires(&mutate(", node_pins: { sda: PB4, scl: PA8 }", ""), "V-01");
}

#[test]
fn v02_node_ids() {
    assert_fires(&mutate("id: watch", "id: this-id-is-far-too-long"), "V-02");
}

#[test]
fn v03_one_coordinator() {
    assert_fires(&mutate("role: coordinator", "role: node"), "V-03");
}

#[test]
fn v04_links_name_known_nodes() {
    assert_fires(
        &mutate(
            "{ node: hub, port: pio-uart",
            "{ node: ghost, port: pio-uart",
        ),
        "V-04",
    );
}

#[test]
fn v23_grandchild_is_described_but_not_updatable() {
    // seg - watch: a grandchild. A valid 構成 shape, not one updating reaches yet.
    let yaml = mutate(
        HUB_WATCH,
        "      - { node: seg, port: usart1, pins: { tx: 9, rx: 10 } }",
    );
    assert!(info_rules(&yaml).contains("V-23"));
    let rules = error_rules(&yaml);
    assert!(rules.is_empty(), "{rules:?}");
    // Valid: it saves and builds; updating carries the hub and seg only.
    assert!(check_str(&yaml).is_pushable());
    let (sub, skipped) = dagon_topology::updatable_with(
        dagon_topology::defs::Registry::builtin(),
        &dagon_topology::parse_str(&yaml).unwrap(),
    );
    assert_eq!(
        skipped,
        vec![("watch".to_string(), dagon_topology::Skip::Deep)]
    );
    assert_eq!(sub.update.order, ["seg", "hub"]);
    assert!(dagon_topology::compile_str(&yaml).is_ok());
}

#[test]
fn v23_several_coordinators_over_can() {
    let yaml = DEMO
        .replacen(
            "\nbuses:",
            "  - id: hub2\n    mcu: rp2040\n    role: coordinator\n    port: self-boot\n    tag: hub2\n\nbuses:",
            1,
        )
        .replacen(
            "links:\n",
            "links:\n  - kind: usb-cdc\n    ends:\n      - { node: hub2, port: usb }\n      - { node: hub, port: usb }\n",
            1,
        )
        .replacen("order: [seg, watch, hub]", "order: [seg, watch, hub2, hub]", 1);
    let report = check_str(&yaml);
    let v23: Vec<_> = report
        .issues
        .iter()
        .filter(|i| i.rule == "V-23" && i.severity == Severity::Info)
        .map(|i| i.path.as_str())
        .collect();
    assert!(v23.contains(&"nodes"), "{v23:?}");
    assert!(v23.contains(&"links[0].kind"), "{v23:?}");
    assert!(v23.contains(&"links[0].ends"), "{v23:?}");
    // The shape itself parses: no V-01, and the coordinator count is not V-03.
    let rules = error_rules(&yaml);
    assert!(rules.is_empty(), "{rules:?}");
    // The second coordinator is skipped: the compiled topology is the sample's.
    let (_, skipped) = dagon_topology::updatable_with(
        dagon_topology::defs::Registry::builtin(),
        &dagon_topology::parse_str(&yaml).unwrap(),
    );
    assert_eq!(
        skipped,
        vec![("hub2".to_string(), dagon_topology::Skip::SecondHub)]
    );
    assert_eq!(
        dagon_topology::compile_str(&yaml).unwrap(),
        dagon_topology::compile_str(DEMO).unwrap()
    );
}

#[test]
fn p1_coordinator_chosen_by_mcu_is_checked_by_its_gpio_range() {
    // Without a named board the hub is checked against RP2040 GPIO0-29, not a board header.
    let by_mcu = mutate("    board: waveshare-rp2040-touch-lcd-1.28\n", "");
    let r = check_str(&by_mcu);
    // Its only issues: its UART and its I2C controller run on the ring
    // oscillator (V-26, V-20).
    assert!(
        r.issues
            .iter()
            .all(|i| i.rule == "V-26" || i.rule == "V-20"),
        "{:?}",
        r.issues
    );
    assert!(!error_rules(&by_mcu.replacen("nrst: 18", "nrst: 20", 1)).contains("V-07"));
    assert_fires(&by_mcu.replacen("nrst: 18", "nrst: 30", 1), "V-07");
    assert_fires(&DEMO.replacen("nrst: 18", "nrst: 20", 1), "V-07");
}

#[test]
fn v05_one_link_per_node() {
    // watch left without a link, and two links joining hub and seg.
    assert_fires(
        &mutate(
            "{ node: watch, port: uart0 }",
            "{ node: seg, port: usart1 }",
        ),
        "V-05",
    );
}

#[test]
fn v06_port_matches_mcu() {
    assert_fires(&mutate("port: vendor-stage2", "port: self-boot"), "V-06");
}

#[test]
fn v07_pin_on_header() {
    assert_fires(&mutate("nrst: 18", "nrst: 5"), "V-07");
}

#[test]
fn v08_pin_used_twice() {
    assert_fires(&mutate("boot: 28", "boot: 18"), "V-08");
}

#[test]
fn v09_hw_uart0_pins() {
    assert_fires(
        &mutate("iface: pio-uart", "iface: hw-uart0").replacen(
            "port: pio-uart, pins: { tx: 26, rx: 27 }",
            "port: uart0, pins: { tx: 16, rx: 17 }",
            1,
        ),
        "V-09",
    );
}

#[test]
fn v10_pio_state_machines() {
    let mut nodes = String::new();
    let mut links = String::new();
    for i in 1..=4 {
        nodes.push_str(&format!(
            "  - id: w{i}\n    mcu: esp32s3\n    role: node\n    port: vendor-stage2\n    tag: w{i}\n"
        ));
        links.push_str(&format!(
            "  - kind: uart\n    iface: pio-uart\n    ends:\n      - {{ node: w{i}, port: uart0 }}\n      - {{ node: hub, port: pio-uart, pins: {{ tx: 26, rx: 27 }} }}\n    control: {{ kind: cooperative, rom_entry: force-download-boot }}\n"
        ));
    }
    let yaml = DEMO
        .replacen("\nbuses:", &format!("{nodes}\nbuses:"), 1)
        .replacen("\nrecovery:", &format!("{links}\nrecovery:"), 1);
    assert_fires(&yaml, "V-10");
}

#[test]
fn v11_cooperative_needs_rom_entry() {
    assert_fires(
        &mutate("      rom_entry: force-download-boot\n", ""),
        "V-11",
    );
}

#[test]
fn v12_tier_fits_control() {
    assert_fires(
        &mutate(
            "watch: [local, redistribute, rom-coop]",
            "watch: [local, redistribute, rom-forced]",
        ),
        "V-12",
    );
}

/// `rom-coop` on a self-boot node: its MCU's ROM serial loader rewrites
/// the boot core where the port has DAGON's own stage0 (the ESP32-S3's
/// `self-boot` profile); without one the tier is refused.
#[test]
fn v12_rom_coop_on_a_self_boot_node_needs_a_serial_rom_boot_core() {
    use dagon_topology::defs::Source;
    let watch = |yaml: &str| {
        let i = yaml.find("  - id: watch").unwrap();
        let end = yaml[i..].find("    port: ").unwrap() + i;
        let line_end = yaml[end..].find('\n').unwrap() + end;
        format!("{}    port: self-boot{}", &yaml[..end], &yaml[line_end..])
    };
    let yaml = watch(DEMO);
    let dir = std::env::temp_dir().join(format!("dagon-v12-self-boot-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let toml = dir.join("dagon.toml");
    std::fs::write(
        &toml,
        "format = 1\n[mcu_override.esp32s3]\nport = \"self-boot\"\n",
    )
    .unwrap();
    let reg = Registry::load(&[Source::Project(&toml)]).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    let rules = |reg: &Registry, yaml: &str| -> BTreeSet<&'static str> {
        check_str_with(reg, yaml).errors().map(|i| i.rule).collect()
    };
    assert!(
        !rules(&reg, &yaml).contains("V-12"),
        "{:?}",
        check_str_with(&reg, &yaml).issues
    );
    // The built-in definition runs the 2nd stage and keeps its agent.
    assert!(rules(Registry::builtin(), &yaml).contains("V-12"));
}

#[test]
fn v13_rom_pins() {
    assert_fires(
        &mutate(
            "node_pins: { sda: PB4, scl: PA8 }",
            "node_pins: { sda: PB9, scl: PB8 }",
        ),
        "V-13",
    );
}

#[test]
fn v14_update_order() {
    assert_fires(
        &mutate("order: [seg, watch, hub]", "order: [hub, seg, watch]"),
        "V-14",
    );
}

#[test]
fn v15_constraints_reference_nodes() {
    let yaml = format!("{DEMO}\nconstraints:\n  - lockstep: [hub, seg, cam]\n");
    assert_fires(&yaml, "V-15");
}

#[test]
fn v16_flash_map() {
    assert_fires(
        &mutate("flash_map: f401-default", "flash_map: esp32s3-16m"),
        "V-16",
    );
}

#[test]
fn v17_i2c_controller_pins() {
    assert_fires(&mutate("controller: i2c0", "controller: i2c1"), "V-17");
}

#[test]
fn v18_i2c_address() {
    assert_fires(&mutate("addr: 0x42", "addr: 0x39"), "V-18");
    assert_fires(&mutate("addr: 0x42", "addr: 0x78"), "V-18");
}

#[test]
fn v20_bus_speed_and_pullups() {
    assert_fires(&mutate("speed_hz: 400000", "speed_hz: 1000000"), "V-20");
    assert_fires(&mutate("pullups: external", "pullups: none"), "V-20");
}

fn messages(yaml: &str, rule: &str) -> Vec<String> {
    check_str(yaml)
        .errors()
        .filter(|i| i.rule == rule)
        .map(|i| i.message.clone())
        .collect()
}

#[test]
fn v18_v20_name_the_rom_loader_from_its_definition() {
    assert_eq!(
        messages(&mutate("addr: 0x42", "addr: 0x39"), "V-18"),
        ["0x39 is reserved for the STM32 ROM bootloader on this bus"]
    );
    assert_eq!(
        messages(&mutate("speed_hz: 400000", "speed_hz: 1000000"), "V-20"),
        ["speed_hz must be one of [100000, 400000] (STM32 ROM bootloader limit 400000)"]
    );
    // No node is reached through its ROM: no loader limit to name.
    let no_rom = mutate(
        "seg: [local, redistribute, rom-forced]",
        "seg: [local, redistribute]",
    );
    assert_eq!(
        messages(
            &no_rom.replacen("speed_hz: 400000", "speed_hz: 1000000", 1),
            "V-20"
        ),
        ["speed_hz must be one of [100000, 400000]"]
    );
    assert!(messages(&no_rom.replacen("addr: 0x42", "addr: 0x39", 1), "V-18").is_empty());
}

#[test]
fn v25_coordinator_mcu_needs_a_coordinator_section() {
    let hub = |mcu_port: &str| {
        mutate(
            "    mcu: rp2040\n    board: waveshare-rp2040-touch-lcd-1.28\n    role: coordinator\n    port: self-boot\n    flash_map: rp2040-4m",
            mcu_port,
        )
    };
    let f401_hub = hub("    mcu: stm32f401re\n    role: coordinator\n    port: self-boot");
    let r = check_str(&f401_hub);
    let v25: Vec<_> = r.errors().filter(|i| i.rule == "V-25").collect();
    assert_eq!(v25.len(), 1, "{:?}", r.issues);
    assert_eq!(v25[0].path, "nodes[0].mcu");
    assert_eq!(
        v25[0].message,
        "stm32f401re cannot be the coordinator: its MCU definition has no [coordinator] section"
    );
    // The ESP32-S3 defines an empty [coordinator] (its wifi-tcp uplink):
    // not V-25, though it relays to none of the sample's nodes.
    let esp_hub = hub("    mcu: esp32s3\n    role: coordinator\n    port: vendor-stage2");
    assert!(!error_rules(&esp_hub).contains("V-25"));
    // A second coordinator (here the F401) is V-23's shape, and its MCU is
    // checked as the first one's is: the F401 defines no [coordinator].
    let two_hubs = DEMO.replacen("role: node", "role: coordinator", 1);
    assert_eq!(error_rules(&two_hubs), BTreeSet::from(["V-25"]));
    assert_eq!(info_rules(&two_hubs), BTreeSet::from(["V-23"]));
    // An unknown MCU is V-06's alone.
    let unknown = mutate("    mcu: rp2040\n", "    mcu: nope\n");
    assert!(!error_rules(&unknown).contains("V-25"));
    assert!(error_rules(&unknown).contains("V-06"));
}

#[test]
fn v21_i2c_target() {
    assert_fires(
        &mutate(
            "kind: uart\n    iface: pio-uart\n    ends:\n      - { node: hub, port: pio-uart, pins: { tx: 26, rx: 27 } }\n      - { node: watch, port: uart0 }\n    baud: 115200",
            "kind: i2c\n    bus: i2c-main\n    ends:\n      - { node: hub, port: i2c0 }\n      - { node: watch, port: i2c0, addr: 0x43, node_pins: { sda: GPIO44, scl: GPIO43 } }",
        ),
        "V-21",
    );
}

#[test]
fn v22_missing_reset_pin_is_only_a_warning() {
    for pin in [", nrst: 18", ", boot: 28"] {
        let report = check_str(&mutate(pin, ""));
        assert!(report.is_pushable(), "{:?}", report.issues);
        let warnings: Vec<_> = report
            .warnings()
            .map(|i| (i.rule, i.path.as_str()))
            .collect();
        assert_eq!(warnings, [("V-22", "links[0].control")]);
        assert!(report
            .issues
            .iter()
            .all(|i| i.severity == Severity::Warning));
    }
}

#[test]
fn json_report_shape() {
    assert_eq!(
        check_str(DEMO).to_json(),
        r#"{"ok":true,"errors":0,"warnings":0,"issues":[],"format":1}"#
    );
    let json = check_str(&mutate(", nrst: 18", "")).to_json();
    assert!(json.starts_with(r#"{"ok":true,"errors":0,"warnings":1,"issues":[{"rule":"V-22","severity":"warning","path":"links[0].control","#));
}

#[test]
fn builtin_boards_are_the_board_packages() {
    let reg = Registry::builtin();
    let mut ids: Vec<String> = reg.boards().iter().map(|b| b.id.clone()).collect();
    ids.sort();
    // Each package folder's definition id (the set; order carries no meaning).
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../targets/boards");
    let mut want: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path().join("dagon-board.toml"))
        .filter(|p| p.is_file())
        .map(|p| {
            let t: toml::Table = std::fs::read_to_string(p).unwrap().parse().unwrap();
            t["id"].as_str().unwrap().to_string()
        })
        .collect();
    want.sort();
    assert_eq!(ids, want);
    let f401 = reg.board("nucleo-f401re").unwrap();
    for pin in ["NRST", "BOOT0"] {
        let h = f401.header.iter().find(|h| h.pin == pin).unwrap();
        assert_eq!(h.label, None, "{pin} position is not confirmed yet");
    }
}

/// sample with the hub's uplink set to `kind` (host `host`).
fn with_uplink(kind: &str, host: &str) -> String {
    mutate(
        "    tag: hub-rp2040-lcd
",
        &format!(
            "    tag: hub-rp2040-lcd
    uplink: {{ kind: {kind}, host: {host} }}
"
        ),
    )
}

fn warnings(yaml: &str) -> Vec<(String, String, String)> {
    check_str(yaml)
        .issues
        .into_iter()
        .filter(|i| i.severity == Severity::Warning)
        .map(|i| (i.rule.to_string(), i.path, i.message))
        .collect()
}

#[test]
fn every_link_kind_and_uplink_round_trips_through_the_schema() {
    for k in dagon_topology::schema::LinkKind::ALL {
        let t = dagon_topology::parse_str(&with_uplink(k.name(), "browser")).unwrap();
        let hub = t.node("hub").unwrap();
        let up = dagon_topology::Topology::uplink(hub);
        assert_eq!(
            (up.kind, up.host),
            (*k, dagon_topology::schema::UplinkHost::Browser)
        );
    }
    let t = dagon_topology::parse_str(DEMO).unwrap();
    let up = dagon_topology::Topology::uplink(t.node("hub").unwrap());
    assert_eq!(
        up.kind,
        dagon_topology::schema::LinkKind::UsbCdc,
        "omitted: usb-cdc"
    );
    assert!(check_str(&with_uplink("usb-cdc", "pc-cli"))
        .issues
        .is_empty());
}

#[test]
fn the_uplink_does_not_change_the_compiled_topology() {
    let golden = dagon_topology::compile_str(DEMO).unwrap();
    for k in ["usb-cdc", "uart", "wifi-tcp", "ble"] {
        assert_eq!(
            dagon_topology::compile_str(&with_uplink(k, "embedded")).unwrap(),
            golden,
            "{k}"
        );
    }
}

#[test]
fn v24_names_a_hop_its_firmware_cannot_do_yet_without_blocking() {
    let yaml = with_uplink("wifi-tcp", "browser");
    let w = warnings(&yaml);
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0].0, "V-24");
    assert!(
        w[0].1.ends_with("uplink.kind") && w[0].2.contains("hub") && w[0].2.contains("wifi-tcp"),
        "{w:?}"
    );
    assert!(check_str(&yaml).is_pushable(), "a warning only");
    // A link the coordinator or the node at its other end cannot do: V-24 names both ends, V-23 says
    // it cannot be updated.
    // The link's kind (the first `kind: i2c` is the bus's).
    let ble = mutate("  - kind: i2c\n    bus: ", "  - kind: ble\n    bus: ");
    let w = warnings(&ble);
    assert!(
        w.iter()
            .any(|x| x.0 == "V-24" && x.2.contains("'hub' and 'seg'") && x.2.contains("ble")),
        "{w:?}"
    );
    assert!(info_rules(&ble).contains("V-23"));
}

/// The shapes updating skips and the hops a firmware does not run, every
/// message V-23 and V-24 give and every skip reason: each says what DAGON
/// does, never a pending status ("yet"). Limits are on the limitations page.
#[test]
fn v23_v24_messages_and_skip_reasons_state_facts_only() {
    let grandchild = mutate(
        HUB_WATCH,
        "      - { node: seg, port: usart1, pins: { tx: 9, rx: 10 } }",
    );
    let two_hubs = DEMO
        .replacen(
            "\nbuses:",
            "  - id: hub2\n    mcu: rp2040\n    role: coordinator\n    port: self-boot\n    tag: hub2\n\nbuses:",
            1,
        )
        .replacen(
            "links:\n",
            "links:\n  - kind: usb-cdc\n    ends:\n      - { node: hub2, port: usb }\n      - { node: hub, port: usb }\n",
            1,
        )
        .replacen("order: [seg, watch, hub]", "order: [seg, watch, hub2, hub]", 1);
    let under_hub2 = two_hubs.replacen(
        HUB_WATCH,
        "      - { node: hub2, port: pio-uart, pins: { tx: 26, rx: 27 } }",
        1,
    );
    let ble = mutate("  - kind: i2c\n    bus: ", "  - kind: ble\n    bus: ");
    let wifi_uplink = with_uplink("wifi-tcp", "browser");
    let mut said: Vec<String> = [grandchild, two_hubs, under_hub2, ble, wifi_uplink]
        .iter()
        .flat_map(|y| check_str(y).issues)
        .filter(|i| i.rule == "V-23" || i.rule == "V-24")
        .map(|i| i.message)
        .collect();
    assert!(
        said.iter().any(|m| m.contains("second coordinator")),
        "every V-23 shape is reached: {said:?}"
    );
    use dagon_topology::Skip;
    said.extend(
        [
            Skip::SecondHub,
            Skip::Deep,
            Skip::LinkKind,
            Skip::Unreachable,
            Skip::CutInvalid,
        ]
        .map(|s| s.reason().to_string()),
    );
    let pending: Vec<_> = said.iter().filter(|m| m.contains("yet")).collect();
    assert!(pending.is_empty(), "{pending:?}");
}

#[test]
fn v24_an_uplink_belongs_to_a_coordinator() {
    let yaml = mutate(
        "    tag: seg-f401-7seg
",
        "    tag: seg-f401-7seg
    uplink: { kind: usb-cdc }
",
    );
    assert_fires(&yaml, "V-24");
}

#[test]
fn v07_refuses_node_pins_that_are_not_an_i2c_pair_of_the_board() {
    let got = messages(
        &mutate(
            "node_pins: { sda: PB4, scl: PA8 }",
            "node_pins: { sda: PZ9, scl: PZ8 }",
        ),
        "V-07",
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0].starts_with("PZ9/PZ8 is not an I2C pair of NUCLEO-F401RE"),
        "{}",
        got[0]
    );
}

#[test]
fn v26_refuses_a_baud_the_definitions_do_not_name_even_when_the_uart_makes_it() {
    // 115212 is 0.01 % off 115200, which both ends make; neither definition
    // names it, so it is refused: only a listed speed can be set or built.
    let got = messages(&mutate("baud: 115200", "baud: 115212"), "V-26");
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].starts_with("baud 115212: hub (RP2040) is not a speed its firmware runs the link at; its definition names [115200, 230400]"), "{}", got[0]);
    assert!(
        got[1].starts_with(
            "baud 115212: watch (ESP32-S3) is not a speed its firmware runs the link at"
        ),
        "{}",
        got[1]
    );
}

#[test]
fn v26_uart_baud_must_be_within_two_percent_on_both_ends() {
    // RP2040's link UART: 125 MHz / 8 / a whole divider; ESP32-S3's:
    // 40 MHz / (n + k/16).
    for ok in ["115200", "230400"] {
        let yaml = mutate("baud: 115200", &format!("baud: {ok}"));
        assert!(check_str(&yaml).issues.is_empty(), "{ok}");
    }
    assert_eq!(
        messages(&mutate("baud: 115200", "baud: 460800"), "V-26"),
        ["baud 460800: hub (RP2040) runs at 473485 bit/s, +2.75 %; each end of a UART link must be within 2 %"]
    );
    for bad in ["921600", "1000000"] {
        let r = check_str(&mutate("baud: 115200", &format!("baud: {bad}")));
        // The hub cannot run it; the watch may refuse it too, as a speed its definition does not name.
        let v26: Vec<_> = r
            .errors()
            .filter(|i| i.rule == "V-26" && i.message.contains("hub (RP2040)"))
            .collect();
        assert_eq!(v26.len(), 1, "{bad}: {:?}", r.issues);
        assert_eq!(v26[0].path, "links[1].baud");
        assert!(v26[0].message.contains("+"), "{}", v26[0].message);
    }
    // Neither end can divide its clock down to these.
    for none in ["0", "100000000"] {
        assert_eq!(
            messages(&mutate("baud: 115200", &format!("baud: {none}")), "V-26"),
            [
                format!("baud {none}: hub (RP2040) cannot make it"),
                format!("baud {none}: watch (ESP32-S3) cannot make it")
            ]
        );
    }
}

#[test]
fn v26_refuses_a_uart_end_whose_mcu_states_no_link_uart() {
    // An ESP32-S3 definition without [link_uart]: its firmware runs the
    // UART link, but no speed on it is known to work, so none is accepted,
    // the default included.
    let block = "[link_uart]\\nbauds = [115200, 230400, 460800, 921600]\\nclock_hz = 40000000\\nclocks_per_bit = 1\\nfast_ppm = 20000\\nfrac_bits = 4\\nslow_ppm = 20000\\n";
    let json = Registry::builtin().to_json();
    assert!(json.contains(block), "the esp32s3 [link_uart] block moved");
    let reg = Registry::from_json(&json.replacen(block, "", 1)).unwrap();
    assert!(reg.mcu("esp32s3").unwrap().link_uart.is_none());
    for baud in ["115200", "230400"] {
        let yaml = mutate("baud: 115200", &format!("baud: {baud}"));
        let got: Vec<_> = dagon_topology::check_str_with(&reg, &yaml)
            .errors()
            .filter(|i| i.rule == "V-26")
            .map(|i| i.message.clone())
            .collect();
        assert_eq!(
            got,
            [format!(
                "baud {baud}: watch (ESP32-S3) cannot be checked: its MCU definition has no [link_uart]"
            )]
        );
    }
    // An end whose firmware runs no UART link (STM32F401RE: I2C up only)
    // runs no speed: V-24 reports the link, not V-26.
    let yaml = mutate(
        "  - id: watch\n    mcu: esp32s3\n",
        "  - id: watch\n    mcu: stm32f401re\n",
    );
    assert!(messages(&yaml, "V-26").is_empty());
}

/// A registry of the built-in definitions with a project's `overrides`.
fn with_overrides(name: &str, overrides: &str) -> Registry {
    let dir = std::env::temp_dir().join(format!("dagon-rules-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let toml = dir.join("dagon.toml");
    std::fs::write(&toml, format!("format = 1\n{overrides}")).unwrap();
    let r = Registry::load(&[dagon_topology::defs::Source::Project(&toml)]).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    r
}

fn v26_with(reg: &Registry, yaml: &str) -> Vec<String> {
    check_str_with(reg, yaml)
        .errors()
        .filter(|i| i.rule == "V-26")
        .map(|i| i.message.clone())
        .collect()
}

/// Each UART end runs on the clock the definitions choose for its node's
/// app: the hub's board crystal (125 MHz), no board (the internal
/// oscillator, whose frequency no tolerance bounds: refused, naming the
/// node), and a project's overrides of the board or the MCU.
#[test]
fn v26_takes_each_ends_uart_clock_from_its_app_clock_setup() {
    // A crystal: the sample's hub on its board's 12 MHz crystal.
    assert!(messages(DEMO, "V-26").is_empty());
    // The internal setup: the hub named by MCU alone.
    let by_mcu = mutate("    board: waveshare-rp2040-touch-lcd-1.28\n", "");
    let got = messages(&by_mcu, "V-26");
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0].starts_with("baud 115200: hub (RP2040) runs its UART on the internal oscillator"),
        "{got:?}"
    );
    // A project override of the board: its clock input is internal.
    let reg = with_overrides(
        "v26-board",
        "[board_override.\"waveshare-rp2040-touch-lcd-1.28\".clock]\nsource = \"internal\"\n",
    );
    let got = v26_with(&reg, DEMO);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0].contains("hub (RP2040) runs its UART on the internal oscillator"),
        "{got:?}"
    );
    // A project override of the MCU: an internal app setup with a stated
    // tolerance of 1 %, which the check adds to the divider's error: 115200
    // (+0.76 %) runs, 230400 (+17.5 %) does not.
    let reg = with_overrides(
        "v26-mcu",
        "[[mcu_override.rp2040.app.clock]]\nsource = \"internal\"\nout_hz = 6_500_000\n\
         tolerance_ppm = 10_000\n\n\
         [board_override.\"waveshare-rp2040-touch-lcd-1.28\".clock]\nsource = \"internal\"\n",
    );
    assert_eq!(v26_with(&reg, DEMO), Vec::<String>::new());
    let got = v26_with(&reg, &mutate("baud: 115200", "baud: 230400"));
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0].starts_with("baud 230400: hub (RP2040) runs at"),
        "{got:?}"
    );
    assert!(got[0].contains("including its clock's 1.00 %"), "{got:?}");
}

fn v20_with(reg: &Registry, yaml: &str) -> Vec<String> {
    check_str_with(reg, yaml)
        .errors()
        .filter(|i| i.rule == "V-20")
        .map(|i| i.message.clone())
        .collect()
}

/// The bus controller makes SCL from the clock the definitions choose for
/// its node's app, as a UART end its bit rate (V-26): the hub's board
/// crystal, no board (the internal oscillator, whose frequency no tolerance
/// bounds), and a project's overrides of the MCU's clock and of its
/// `[link_i2c.controller]` bounds.
#[test]
fn v20_takes_the_bus_controllers_scl_from_its_app_clock_setup() {
    // A crystal: 125 MHz / 313 cycles = 399361 Hz at 400 kHz, 125 MHz /
    // 1250 = 100 kHz exactly.
    assert!(messages(DEMO, "V-20").is_empty());
    assert!(messages(&mutate("speed_hz: 400000", "speed_hz: 100000"), "V-20").is_empty());
    // The internal setup: the hub named by MCU alone.
    let by_mcu = mutate("    board: waveshare-rp2040-touch-lcd-1.28\n", "");
    assert_eq!(
        messages(&by_mcu, "V-20"),
        [
            "speed_hz 400000: hub (RP2040) runs its I2C controller on the internal oscillator, \
          whose frequency no tolerance bounds; a board that states its crystal ([clock] source) \
          can run the link"
        ]
    );
    // A project override of the MCU: the hub's app on an internal setup
    // bounded to 1 %. At 100 kHz SCL is exact on 6.5 MHz but may run 1 %
    // fast, past the mode's highest SCL; at 400 kHz a period is 16 cycles,
    // under the 20 the HAL takes.
    let internal = "[[mcu_override.rp2040.app.clock]]\nsource = \"internal\"\nout_hz = 6_500_000\n\
                    tolerance_ppm = 10_000\n\n\
                    [board_override.\"waveshare-rp2040-touch-lcd-1.28\".clock]\nsource = \"internal\"\n";
    let reg = with_overrides("v20-mcu", internal);
    let slow = mutate("speed_hz: 400000", "speed_hz: 100000");
    assert_eq!(
        v20_with(&reg, &slow),
        [
            "speed_hz 100000: hub (RP2040) runs SCL at 100000 Hz, +0.00 %, up to 1.00 % including \
          its clock's 1.00 %; the bus controller must run it from -100 % to +0 %"
        ]
    );
    assert_eq!(
        v20_with(&reg, DEMO),
        ["speed_hz 400000: hub (RP2040) cannot make it as the bus controller"]
    );
    // The bounds are the definition's: a project that lets SCL run 2 %
    // fast runs the bus at 100 kHz on that clock.
    let reg = with_overrides(
        "v20-bounds",
        &format!("{internal}\n[mcu_override.rp2040.link_i2c.controller]\nfast_ppm = 20_000\n"),
    );
    assert_eq!(v20_with(&reg, &slow), Vec::<String>::new());
}

#[test]
fn both_ends_of_a_uart_link_take_its_baud_from_the_topology() {
    let t = dagon_topology::parse_str(&mutate("baud: 115200", "baud: 230400")).unwrap();
    assert_eq!(t.uart_baud("hub"), Ok(Some(230_400)));
    assert_eq!(t.uart_baud("watch"), Ok(Some(230_400)));
    assert_eq!(t.uart_baud("seg"), Ok(None));
    // Left out: the default, the same on both ends.
    let t = dagon_topology::parse_str(&mutate("    baud: 115200\n", "")).unwrap();
    assert_eq!(
        t.uart_baud("hub"),
        Ok(Some(dagon_topology::schema::DEFAULT_BAUD))
    );
    assert_eq!(t.uart_baud("watch"), t.uart_baud("hub"));
}

#[test]
fn v07_judges_a_pin_by_the_named_board_only_and_the_uart0_choices_follow() {
    use dagon_topology::{pin_fault, uart0_choices};
    let reg = Registry::builtin();
    // A node named by MCU alone: its MCU's GPIO range, never a stand-in board's header.
    assert_eq!(pin_fault(reg, "rp2040", None, 2), None);
    assert!(pin_fault(reg, "rp2040", None, 40).is_some());
    // A named board: its header.
    let board = Some("waveshare-rp2040-touch-lcd-1.28");
    assert_eq!(pin_fault(reg, "rp2040", board, 16), None);
    assert!(pin_fault(reg, "rp2040", board, 0).is_some());
    // What a hw-uart0 link may use is what V-09 and V-07 accept together.
    let (tx, rx) = uart0_choices(reg, "rp2040", board);
    assert!(tx.contains(&16) && rx.contains(&17));
    assert!(!tx.contains(&0) && !rx.contains(&1));
    let (tx, rx) = uart0_choices(reg, "rp2040", None);
    assert_eq!((tx, rx), (vec![0, 12, 16, 28], vec![1, 13, 17, 29]));
}

/// `RULES` is every rule id the checker's source gives an issue, and
/// nothing else: a rule added to the checker fails here until it is listed
/// (and so until the page has its words).
#[test]
fn rules_lists_every_rule_the_checker_gives() {
    let src = concat!(
        include_str!("../src/check.rs"),
        include_str!("../src/reach.rs"),
    );
    let mut given = BTreeSet::new();
    for (i, _) in src.match_indices("\"V-") {
        let id = &src[i + 1..i + 5];
        if id[2..].bytes().all(|b| b.is_ascii_digit()) {
            given.insert(id);
        }
    }
    let listed: BTreeSet<&str> = dagon_topology::RULES.iter().copied().collect();
    assert_eq!(listed, given);
    assert!(dagon_topology::RULES.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn a_second_coordinator_and_a_node_that_relays_have_their_pins_checked() {
    // hub2, a second RP2040 coordinator, drives two links from GPIO 26.
    let rp = |id: &str, role: &str| {
        format!("  - id: {id}\n    mcu: rp2040\n    board: waveshare-rp2040-touch-lcd-1.28\n    role: {role}\n    port: self-boot\n    flash_map: rp2040-4m\n    tag: {id}\n")
    };
    let uart = |near: &str, tx: u8, rx: u8, far: &str| {
        format!("  - kind: uart\n    iface: pio-uart\n    ends:\n      - {{ node: {near}, port: pio-uart, pins: {{ tx: {tx}, rx: {rx} }} }}\n      - {{ node: {far}, port: uart0 }}\n    baud: 115200\n    control: {{ kind: cooperative, rom_entry: force-download-boot }}\n")
    };
    let yaml = |second: &str| {
        format!(
            "dagon: 2\nname: two\nnodes:\n{}{}{}{}links:\n{}{}{}update:\n  order: [a, b, hub2, hub]\n",
            rp("hub", "coordinator"),
            rp("hub2", "coordinator"),
            rp("a", "node"),
            rp("b", "node"),
            uart("hub", 26, 27, "hub2"),
            uart("hub2", 26, 27, "a"),
            second,
        )
    };
    let clash = yaml(&uart("hub2", 26, 28, "b"));
    let v08: Vec<_> = check_str(&clash)
        .errors()
        .filter(|i| i.rule == "V-08")
        .map(|i| (i.path.clone(), i.message.clone()))
        .collect();
    assert_eq!(
        v08,
        [(
            "links[2].ends[0].pins.tx".to_string(),
            "GPIO26 is already used by links[1].ends[0].pins.tx".to_string()
        )]
    );
    assert!(!error_rules(&yaml(&uart("hub2", 18, 28, "b"))).contains("V-08"));
}

#[test]
fn a_node_that_drives_more_pio_uarts_than_its_pio_runs_is_v10() {
    // A second RP2040 coordinator with five PIO UART links of its own.
    let mut nodes = String::from("  - id: hub2\n    mcu: rp2040\n    role: coordinator\n    port: self-boot\n    flash_map: rp2040-4m\n    tag: hub2\n");
    let mut links = String::new();
    for i in 0..5u8 {
        nodes.push_str(&format!(
            "  - id: w{i}\n    mcu: esp32s3\n    role: node\n    port: vendor-stage2\n    tag: w{i}\n"
        ));
        links.push_str(&format!(
            "  - kind: uart\n    iface: pio-uart\n    ends:\n      - {{ node: hub2, port: pio-uart, pins: {{ tx: {}, rx: {} }} }}\n      - {{ node: w{i}, port: uart0 }}\n    control: {{ kind: cooperative, rom_entry: force-download-boot }}\n",
            2 * i,
            2 * i + 1
        ));
    }
    let yaml = DEMO
        .replacen("\nbuses:", &format!("{nodes}\nbuses:"), 1)
        .replacen("\nrecovery:", &format!("{links}\nrecovery:"), 1);
    let v10: Vec<_> = check_str(&yaml)
        .errors()
        .filter(|i| i.rule == "V-10")
        .map(|i| i.message.clone())
        .collect();
    assert_eq!(
        v10,
        ["'hub2': 5 pio-uart links need 10 PIO state machines, 8 exist"]
    );
}
