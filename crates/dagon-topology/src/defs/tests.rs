//! Parity with the topology tables, validation, and loading new MCUs and
//! boards without code changes. Parity with signing, provisioning, the host
//! and the CLI is in `tests/defs_parity.rs`.

use std::path::{Path, PathBuf};

use super::load::{parse_board_dir, parse_mcu_dir, parse_mcu_text};
use super::*;
use crate::{mcu_id_of, port_kind_of};

fn reg() -> &'static Registry {
    Registry::builtin()
}

fn source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

// The values below are the port registry, flash maps and board table
// the topology checks held (boards.rs) before they read the definitions.

/// The ids of the definitions in the package folders under
/// `targets/<dir>`, in folder-name order: the builtin set as the tree has it.
pub(super) fn tree_ids(dir: &str, file: &str) -> Vec<String> {
    let mut folders: Vec<PathBuf> = std::fs::read_dir(source_root().join("targets").join(dir))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(file).is_file())
        .collect();
    folders.sort();
    folders
        .iter()
        .map(|f| {
            let t: toml::Table = std::fs::read_to_string(f.join(file))
                .unwrap()
                .parse()
                .unwrap();
            t["id"].as_str().unwrap().to_string()
        })
        .collect()
}

/// Folders under the builtin roots that are not definition packages.
const NOT_PACKAGES: &[(&str, &str)] = &[("mcu", "build"), ("mcu", "common"), ("mcu", "node")];

#[test]
fn every_folder_under_the_builtin_roots_is_a_package_or_listed_as_not_one() {
    for (dir, file) in [("mcu", "dagon-mcu.toml"), ("boards", "dagon-board.toml")] {
        for e in std::fs::read_dir(source_root().join("targets").join(dir))
            .unwrap()
            .flatten()
        {
            let name = e.file_name().to_string_lossy().to_string();
            if !e.path().is_dir() {
                continue;
            }
            let listed = NOT_PACKAGES.contains(&(dir, name.as_str()));
            assert_ne!(
                e.path().join(file).is_file(),
                listed,
                "targets/{dir}/{name}: a package needs {file}; a folder without one is listed in NOT_PACKAGES"
            );
        }
    }
}

#[test]
fn the_builtin_set_is_every_package_folder() {
    let mcus: Vec<&str> = reg().mcus().iter().map(|m| m.id.as_str()).collect();
    assert_eq!(mcus, tree_ids("mcu", "dagon-mcu.toml"));
    let boards: Vec<&str> = reg().boards().iter().map(|b| b.id.as_str()).collect();
    assert_eq!(boards, tree_ids("boards", "dagon-board.toml"));
}

#[test]
fn mcus_match_the_port_registry() {
    for (id, port, gpio_count) in [
        ("rp2040", "self-boot", 30),
        ("stm32f401re", "self-boot", 0),
        ("esp32s3", "vendor-stage2", 49),
    ] {
        let m = reg().mcu(id).unwrap();
        assert_eq!(m.port.as_str(), port, "{id}");
        assert_eq!(m.gpio_count, gpio_count, "{id}");
        assert_eq!(Some(m.mcu_id()), mcu_id_of(id), "{id}");
        assert_eq!(m.mcu_id(), McuId::of_name(id), "{id}");
        assert!(port_kind_of(m.port.as_str()).is_some());
        assert_eq!(reg().mcu_by_id(m.mcu_id()).unwrap().id, id);
        assert_eq!(reg().mcu_by_low16(m.mcu_id().low16()).unwrap().id, id);
    }
}

#[test]
fn flash_maps_match_the_table() {
    let all: Vec<(&str, &str, u32)> = reg()
        .mcus()
        .iter()
        .flat_map(|m| {
            m.flash_maps
                .iter()
                .map(move |f| (f.name.as_str(), m.id.as_str(), f.bytes))
        })
        .collect();
    let table = [
        ("esp32s3-16m", "esp32s3", 16 << 20),
        ("rp2040-4m", "rp2040", 4 << 20),
        ("f401-default", "stm32f401re", 512 << 10),
    ];
    for (name, mcu, bytes) in table {
        assert!(all.contains(&(name, mcu, bytes)), "{name}");
        let (m, f) = reg().flash_map(name).unwrap();
        assert_eq!((m.id.as_str(), f.bytes), (mcu, bytes));
        // The first map of an MCU is its default (one each here).
        assert_eq!(m.default_flash_map().name, name);
    }
}

fn pairs(p: &[I2cPair]) -> Vec<(&str, &str, &str)> {
    p.iter()
        .map(|p| (p.controller.as_str(), p.sda.as_str(), p.scl.as_str()))
        .collect()
}

type Pair = (&'static str, &'static str, &'static str);
type FormerLink = (
    LinkKind,
    Option<UartIface>,
    Option<u8>,
    Option<u32>,
    ControlKind,
    Option<&'static str>,
);

/// One board as the former table held it.
struct Former {
    id: &'static str,
    product: &'static str,
    mcu_name: &'static str,
    mcu: &'static str,
    header: &'static [(&'static str, Option<&'static str>)],
    i2c_pairs: &'static [Pair],
    rom_i2c_pairs: &'static [Pair],
    i2c_target: bool,
    flash_bytes: u32,
    default_link: Option<FormerLink>,
    drawing: &'static str,
}

const F401_ROM_I2C: &[Pair] = &[
    ("i2c3", "PB4", "PA8"),
    ("i2c1", "PB7", "PB6"),
    ("i2c2", "PB3", "PB10"),
];

const FORMER_BOARDS: [Former; 3] = [
    Former {
        id: "waveshare-rp2040-touch-lcd-1.28",
        product: "Waveshare RP2040-Touch-LCD-1.28",
        mcu_name: "RP2040",
        mcu: "rp2040",
        header: &[
            ("GPIO16", None),
            ("GPIO17", None),
            ("GPIO18", None),
            ("GPIO26", None),
            ("GPIO27", None),
            ("GPIO28", None),
        ],
        i2c_pairs: &[("i2c0", "GPIO16", "GPIO17")],
        rom_i2c_pairs: &[],
        i2c_target: true,
        flash_bytes: 4 << 20,
        default_link: None,
        drawing: "round-lcd",
    },
    Former {
        id: "nucleo-f401re",
        product: "NUCLEO-F401RE",
        mcu_name: "STM32F401RE",
        mcu: "stm32f401re",
        header: &[
            ("PB4", Some("D5")),
            ("PA8", Some("D7")),
            ("NRST", None),
            ("BOOT0", None),
        ],
        i2c_pairs: &[
            ("i2c3", "PB4", "PA8"),
            ("i2c1", "PB7", "PB6"),
            ("i2c2", "PB3", "PB10"),
            ("i2c1", "PB9", "PB8"),
        ],
        rom_i2c_pairs: F401_ROM_I2C,
        i2c_target: true,
        flash_bytes: 512 << 10,
        default_link: Some((
            LinkKind::I2c,
            None,
            Some(0x42),
            None,
            ControlKind::Full,
            Some("stm32-i2c-rom"),
        )),
        drawing: "nucleo-64",
    },
    Former {
        id: "m5stopwatch",
        product: "M5StopWatch",
        mcu_name: "ESP32-S3",
        mcu: "esp32s3",
        header: &[("GPIO43", Some("G43")), ("GPIO44", Some("G44"))],
        i2c_pairs: &[],
        rom_i2c_pairs: &[],
        i2c_target: false,
        flash_bytes: 16 << 20,
        default_link: Some((
            LinkKind::Uart,
            Some(UartIface::PioUart),
            None,
            Some(115_200),
            ControlKind::Cooperative,
            Some("force-download-boot"),
        )),
        drawing: "stopwatch",
    },
];

#[test]
fn boards_match_the_table_field_for_field() {
    let ids: Vec<&str> = reg().boards().iter().map(|b| b.id.as_str()).collect();
    for t in &FORMER_BOARDS {
        assert!(ids.contains(&t.id), "{}", t.id);
    }
    for t in &FORMER_BOARDS {
        let b = reg().board(t.id).unwrap();
        let m = reg().mcu(&b.mcu).unwrap();
        assert_eq!(b.product, t.product);
        assert_eq!(m.name, t.mcu_name);
        assert_eq!(b.mcu, t.mcu);
        let header: Vec<(&str, Option<&str>)> = b
            .header
            .iter()
            .map(|h| (h.pin.as_str(), h.label.as_deref()))
            .collect();
        assert_eq!(header, t.header, "{}", t.id);
        assert_eq!(pairs(&b.i2c_pairs), t.i2c_pairs, "{}", t.id);
        let rom = m.rom_i2c.as_ref().map_or(vec![], |r| pairs(&r.pairs));
        assert_eq!(rom, t.rom_i2c_pairs, "{}", t.id);
        assert_eq!(b.i2c_target, t.i2c_target);
        assert_eq!(b.flash_bytes, t.flash_bytes);
        assert_eq!(b.drawing, t.drawing);
        let link = b.default_link.as_ref().map(|l| {
            let entry = l.rom_entry.as_ref().map(RomEntry::name);
            (l.kind, l.iface, l.addr, l.baud, l.control, entry)
        });
        assert_eq!(link, t.default_link, "{}", t.id);
        // The first board of an MCU is its default (one each here).
        assert_eq!(reg().default_board(t.mcu).map(|b| &b.id[..]), Some(t.id));
    }
}

#[test]
fn coordinator_and_rom_rules_match_the_former_check_constants() {
    // The values check.rs held before it read them from the definitions.
    let c = reg().mcu("rp2040").unwrap().coordinator.as_ref().unwrap();
    assert_eq!(c.pio_state_machines, 8);
    assert_eq!(c.pio_uart_state_machines, 2);
    assert_eq!(c.uart0_tx, [0, 12, 16, 28]);
    assert_eq!(c.uart0_rx, [1, 13, 17, 29]);
    let rom = reg().mcu("stm32f401re").unwrap().rom_i2c.as_ref().unwrap();
    assert_eq!(rom.addr, 0x39);
    assert_eq!(rom.max_hz, 400_000);
    assert!(reg().mcu("stm32f401re").unwrap().coordinator.is_none());
    // The ESP32-S3 coordinates over its own uplinks alone: no PIO, no
    // hw-uart0 link.
    let c = reg().mcu("esp32s3").unwrap().coordinator.as_ref().unwrap();
    assert_eq!((c.pio_state_machines, c.pio_uart_state_machines), (0, 0));
    assert!(c.uart0_tx.is_empty() && c.uart0_rx.is_empty());
    for id in ["rp2040", "esp32s3"] {
        assert!(reg().mcu(id).unwrap().rom_i2c.is_none());
    }
}

#[test]
fn source_tree_loads_and_equals_builtin() {
    let tree = Registry::load(&[Source::Tree(&source_root())]).unwrap();
    let sorted = |r: &Registry| {
        let mut m = r.mcus().to_vec();
        m.sort_by(|a, b| a.id.cmp(&b.id));
        let mut b = r.boards().to_vec();
        b.sort_by(|a, b| a.id.cmp(&b.id));
        (m, b)
    };
    assert_eq!(sorted(&tree), sorted(reg()));
    assert_eq!(Registry::load(&[]).unwrap(), *reg());
}

pub(super) const FAKE_MCU: &str = r#"
format = 4
id = "fake-m0"
name = "FAKE-M0"
port = "self-boot"
gpio_count = 16

[[flash_map]]
name = "fake-1m"
base = 0x0010_0000
bytes = 0x10_0000
xip = true

[layout]
app_log = { faces = [0x0010_8000, 0x0010_9000], face_size = 0x1000 }

[[slot]]
image = "bootcore"
binding = "a"
header = "trailer"
at = 0x0010_0000
size = 0x8000

[[slot]]
image = "app"
binding = "a"
header = "inline"
at = 0x0011_0000
size = 0x4_0000

[[slot]]
image = "app"
binding = "b"
header = "inline"
at = 0x0015_0000
size = 0x4_0000

[writers]
app = ["app"]
bootcore = ["app"]

[writer]
kind = "probe-rs"
chip = "FAKE0"

[[part]]
name = "bootcore"
sub = "bootcore"

[connection]
label = "SWD"
hint = "SWD probe"

[[bootcore.clock]]
source = "internal"
out_hz = 1_000_000

[[app.clock]]
source = "internal"
out_hz = 1_000_000
"#;

pub(super) const FAKE_BOARD: &str = r#"
product = "Fake Board"
format = 4
mcu = "fake-m0"
flash_bytes = 0x20_0000
i2c_target = true
drawing = "nucleo-64"
header = [{ pin = "GPIO2", label = "D2" }]
i2c = [{ controller = "i2c0", sda = "GPIO2", scl = "GPIO3" }]
default_link = { kind = "i2c", addr = 0x44, control = "full" }
"#;

/// A fresh scratch folder under the system temp dir.
fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("dagon-defs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Writes `text` at `path`; a dagon.toml gets the project format line on top.
fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text = if path.ends_with("dagon.toml") {
        format!(
            "format = 1
{text}"
        )
    } else {
        text.to_string()
    };
    std::fs::write(path, text).unwrap();
}

/// The sample with its F401 node replaced by the fake MCU and board.
fn fake_sample(addr: &str) -> crate::Topology {
    let yaml = include_str!("../../../../topology/sample.yaml")
        .replace("mcu: stm32f401re", "mcu: fake-m0")
        .replace("board: nucleo-f401re", "board: fake-board")
        .replace("flash_map: f401-default", "flash_map: fake-1m")
        .replace("{ sda: PB4, scl: PA8 }", "{ sda: GPIO2, scl: GPIO3 }")
        .replace("port: i2c3", "port: i2c0")
        .replace("addr: 0x42", &format!("addr: {addr}"));
    crate::parse_str(&yaml).unwrap()
}

/// A registry with the fake MCU (its ROM I2C loader capped at `max_hz`).
fn fake_registry(name: &str, max_hz: u32) -> Registry {
    fake_registry_with(name, max_hz, "")
}

/// The fake MCU with a ROM loader capped at `max_hz`, and `extra` TOML after it.
fn fake_registry_with(name: &str, max_hz: u32, extra: &str) -> Registry {
    fake_load(name, max_hz, extra).unwrap()
}

/// [`fake_registry_with`], or why the definitions do not load.
fn fake_load(name: &str, max_hz: u32, extra: &str) -> Result<Registry, DefError> {
    fake_load_board(name, max_hz, extra, FAKE_BOARD)
}

/// [`fake_load`] with `board` as the fake board's definition.
fn fake_load_board(
    name: &str,
    max_hz: u32,
    extra: &str,
    board: &str,
) -> Result<Registry, DefError> {
    let dir = scratch(name);
    let rom = format!(
        "\n[rom_i2c]\nentry = \"stm32-i2c-rom\"\nname = \"Fake ROM loader\"\naddr = 0x3A\nmax_hz = {max_hz}\n\
         pairs = [{{ controller = \"i2c0\", sda = \"GPIO2\", scl = \"GPIO3\" }}]\n\
         \n[[link_port]]\nindex = 0\nname = \"i2c0\"\nkind = \"i2c\"\n"
    );
    write(
        &dir.join("m/dagon-mcu.toml"),
        &format!("{FAKE_MCU}{rom}{extra}"),
    );
    std::fs::create_dir_all(dir.join("m/bootcore")).unwrap();
    let board = board.replace("product", "[board.fake-board]\nproduct");
    write(
        &dir.join("dagon.toml"),
        &format!("mcu_files = [\"m/dagon-mcu.toml\"]\n{board}"),
    );
    let r = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]);
    std::fs::remove_dir_all(dir).unwrap();
    r
}

/// A ROM entry a project's definition names is checked and compiled with no
/// list of names in the code: the link carries the method the definition gives.
#[test]
fn a_rom_entry_a_definition_names_is_checked_and_compiled() {
    let entry =
        |name: &str, method: u8| format!("\n[[rom_entry]]\nname = \"{name}\"\nmethod = {method}\n");
    let reg = fake_registry_with("rom-entry", 400_000, &entry("fake-loader", 7));
    assert_eq!(reg.rom_entry_code("fake-loader"), Some(7));
    assert_eq!(reg.rom_entry_name(7), Some("fake-loader"));
    let mut t = fake_sample("0x42");
    let at = t
        .links
        .iter()
        .position(|l| l.control.rom_entry.is_some())
        .unwrap();
    t.links[at].control.rom_entry = Some(crate::schema::RomEntry("fake-loader".into()));
    assert_eq!(rules(&crate::check_with(&reg, &t)), Vec::<&str>::new());
    let bin = crate::compile_with(&reg, &t).unwrap();
    let compiled = dagon_format::topology::TopologyView::parse(&bin).unwrap();
    assert!((0..compiled.link_count()).any(|i| compiled.link(i).rom_entry == 7));
    // Definitions that do not name it refuse the link.
    let without = fake_registry("rom-entry-without", 400_000);
    assert_eq!(rules(&crate::check_with(&without, &t)), ["V-01"]);
    assert!(crate::compile_with(&without, &t).is_err());

    let refused = |name: &str, extra: &str| fake_load(name, 400_000, extra).unwrap_err().msg;
    let m = refused("rom-entry-none", &entry("fake-loader", 0));
    assert!(m.contains("method 0 is taken"), "{m}");
    let m = refused("rom-entry-loader", &entry("fake-loader", 3));
    assert!(m.contains("method 3 is taken"), "{m}");
    // A builtin definition names this one as method 1.
    let m = refused("rom-entry-twice", &entry("force-download-boot", 9));
    assert!(m.contains("a name has one code"), "{m}");
    // A project's names reach check messages and the page: plain words only.
    let m = refused("rom-entry-markup", &entry("<b>x</b>", 7));
    assert!(m.contains("rom_entry.name must be"), "{m}");
    let named = format!("{FAKE_BOARD}rom_entry = [{{ name = \"C:/x\", method = 7 }}]\n");
    let m = fake_load_board("rom-entry-board-markup", 400_000, "", &named)
        .unwrap_err()
        .msg;
    assert!(m.contains("rom_entry.name must be"), "{m}");
    // A board's default link names an entry a definition has.
    let board = FAKE_BOARD.replace(
        "control = \"full\"",
        "control = \"full\", rom_entry = \"absent\"",
    );
    let m = fake_load_board("rom-entry-default", 400_000, "", &board)
        .unwrap_err()
        .msg;
    assert!(
        m.contains("no definition names the ROM entry 'absent'"),
        "{m}"
    );
}

fn rules(r: &crate::Report) -> Vec<&'static str> {
    r.errors().map(|i| i.rule).collect()
}

#[test]
fn v20_bus_speeds_come_from_every_node_on_the_bus() {
    let t = fake_sample("0x42");
    let messages = |reg: &Registry| -> Vec<String> {
        crate::check_with(reg, &t)
            .errors()
            .filter(|i| i.rule == "V-20")
            .map(|i| i.message.clone())
            .collect()
    };
    // The fake MCU's firmware runs its I2C link at 100 kHz only: the sample's
    // 400 kHz bus is refused, and the message names what every node names.
    let slow = fake_registry_with(
        "v20-named",
        400_000,
        "[links]\nup = [\"i2c\"]\n[link_i2c]\nhzs = [100_000]\n",
    );
    assert_eq!(
        messages(&slow),
        ["speed_hz must be one of [100000] (Fake ROM loader limit 400000)"]
    );
    // Its firmware runs I2C links but its definition names no speed: nothing is known to work.
    let none = fake_registry_with("v20-none", 400_000, "[links]\nup = [\"i2c\"]\n");
    assert_eq!(
        messages(&none),
        ["speed_hz 400000: seg (FAKE-M0) cannot be checked: its MCU definition has no [link_i2c]"]
    );
}

#[test]
fn checks_and_compile_follow_a_project_registry() {
    let reg = fake_registry("check-with", 400_000);
    let t = fake_sample("0x42");
    assert_eq!(rules(&crate::check_with(&reg, &t)), Vec::<&str>::new());
    let bin = crate::compile_with(&reg, &t).unwrap();
    assert!(!bin.is_empty());
    // The builtin set does not know the fake MCU.
    assert!(rules(&crate::check_with(Registry::builtin(), &t)).contains(&"V-06"));
    assert!(crate::compile(&t).is_err());
    // Its ROM loader's address is reserved on the bus (from the definition).
    assert_eq!(
        rules(&crate::check_with(&reg, &fake_sample("0x3A"))),
        ["V-18"]
    );
    assert_eq!(
        rules(&crate::check_with(&reg, &fake_sample("0x39"))),
        Vec::<&str>::new()
    );
    // Its ROM loader caps the bus speed.
    let slow = fake_registry("check-with-slow", 100_000);
    assert_eq!(rules(&crate::check_with(&slow, &t)), ["V-20"]);
    // Messages name the loader from its definition.
    let msgs = |reg: &Registry, t: &crate::Topology| -> Vec<String> {
        crate::check_with(reg, t)
            .errors()
            .map(|i| i.message.clone())
            .collect()
    };
    assert_eq!(
        msgs(&reg, &fake_sample("0x3A")),
        ["0x3a is reserved for the Fake ROM loader on this bus"]
    );
    assert_eq!(
        msgs(&slow, &t),
        ["speed_hz must be one of [100000, 400000] (Fake ROM loader limit 100000)"]
    );
    // The fake MCU has no [coordinator] section: it cannot be the hub.
    let mut hub = fake_sample("0x42");
    hub.nodes[0].mcu = "fake-m0".into();
    hub.nodes[0].board = None;
    hub.nodes[0].flash_map = None;
    let r = crate::check_with(&reg, &hub);
    let v25: Vec<_> = r.errors().filter(|i| i.rule == "V-25").collect();
    assert_eq!(v25.len(), 1, "{r:?}");
    assert_eq!(v25[0].path, "nodes[0].mcu");
    assert_eq!(
        v25[0].message,
        "fake-m0 cannot be the coordinator: its MCU definition has no [coordinator] section"
    );
}

/// A project registry from `mcu` and `board` texts (the fake ones edited).
pub(super) fn project_registry(name: &str, mcu: &str, board: &str) -> Result<Registry, DefError> {
    let dir = scratch(name);
    write(&dir.join("m/dagon-mcu.toml"), mcu);
    std::fs::create_dir_all(dir.join("m/bootcore")).unwrap();
    let board = board.replace(
        "product",
        "[board.fake-board]
product",
    );
    write(
        &dir.join("dagon.toml"),
        &format!(
            "mcu_files = [\"m/dagon-mcu.toml\"]
{board}"
        ),
    );
    let r = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]);
    std::fs::remove_dir_all(dir).unwrap();
    r
}

#[test]
fn a_projects_words_are_made_safe_on_load_for_every_consumer() {
    let rom = "
[rom_i2c]
entry = \"stm32-i2c-rom\"
name = \"<b>Loader</b> at C:/Users/me\"
addr = 0x3A
max_hz = 400_000
               pairs = [{ controller = \"i2c0\", sda = \"GPIO2\", scl = \"GPIO3\" }]

[[link_port]]
index = 0
name = \"i2c0\"
kind = \"i2c\"
";
    let mcu = format!("{FAKE_MCU}{rom}")
        .replace("name = \"FAKE-M0\"", "name = \"FAKE <script>\"")
        .replace("label = \"SWD\"", "label = \"see C:/Users/me/notes\"");
    let board = FAKE_BOARD.replace("\"Fake Board\"", "\"Fake <i>Board</i>\"");
    let reg = project_registry("words", &mcu, &board).unwrap();
    let m = reg.mcu("fake-m0").unwrap();
    assert_eq!(
        (m.name.as_str(), m.connection.label.as_str()),
        (PROJECT_TEXT, PROJECT_TEXT)
    );
    assert_eq!(reg.board("fake-board").unwrap().product, PROJECT_TEXT);
    // Check messages read the stored words: none of the project's own reach them.
    let r = crate::check_with(&reg, &fake_sample("0x3A"));
    let msgs: Vec<_> = r.errors().map(|i| i.message.clone()).collect();
    assert_eq!(msgs, ["0x3a is reserved for the project-text on this bus"]);
    // Identifiers and writer parameters other text names must be plain.
    for (from, to) in [
        ("id = \"fake-m0\"", "id = \"fake m0 <x>\""),
        ("chip = \"FAKE0\"", "chip = \"C:/tools/chip\""),
        ("name = \"fake-1m\"", "name = \"fake/1m\""),
    ] {
        let e = project_registry("plain", &FAKE_MCU.replace(from, to), FAKE_BOARD).unwrap_err();
        assert!(e.msg.contains("must be at most 40 characters"), "{to}: {e}");
    }
    let e = project_registry(
        "pin",
        FAKE_MCU,
        &FAKE_BOARD.replace("pin = \"GPIO2\"", "pin = \"<GPIO2>\""),
    )
    .unwrap_err();
    assert!(e.msg.contains("header.pin"), "{e}");
    // The builtin set keeps its own (non-ASCII) words.
    assert!(!page_safe(
        &Registry::builtin().mcu("rp2040").unwrap().connection.hint
    ));
}

#[test]
fn fake_mcu_and_board_load_from_a_project_without_code_changes() {
    let dir = scratch("fake");
    write(&dir.join("defs/fake-m0/dagon-mcu.toml"), FAKE_MCU);
    std::fs::create_dir_all(dir.join("defs/fake-m0/bootcore")).unwrap();
    let board = FAKE_BOARD.replace("product", "[board.fake-board]\nproduct");
    write(
        &dir.join("dagon.toml"),
        &format!("topology = \"t.yaml\"\nmcu_files = [\"defs/fake-m0/dagon-mcu.toml\"]\n{board}"),
    );
    let r = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap();
    let m = r.mcu("fake-m0").unwrap();
    assert_eq!(m.default_flash_map().name, "fake-1m");
    let boot = r
        .slot("fake-m0", image_kind::BOOTCORE, slot_binding::A)
        .unwrap();
    assert_eq!(
        (
            boot.header_addr,
            boot.load_addr,
            boot.max_payload,
            boot.placement.wire()
        ),
        (0x0010_7E00, 0x0010_0000, 0x7E00, placement::TRAILER)
    );
    let app_b = r.slot("fake-m0", image_kind::APP, slot_binding::B).unwrap();
    assert_eq!(
        (app_b.header_addr, app_b.load_addr),
        (0x0015_0000, 0x0015_0200)
    );
    let b = r.default_board("fake-m0").unwrap();
    assert_eq!(b.id, "fake-board");
    assert_eq!(b.default_link.as_ref().unwrap().kind, LinkKind::I2c);
    // The builtin set is still there.
    assert!(r.board("nucleo-f401re").is_some());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn project_may_not_redefine_an_id() {
    let dir = scratch("redefine");
    std::fs::create_dir_all(dir.join("m/bootcore")).unwrap();
    let board = FAKE_BOARD.replace("product", "[board.nucleo-f401re]\nproduct");
    write(
        &dir.join("dagon.toml"),
        &board.replace("fake-m0", "stm32f401re"),
    );
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(e.msg.contains("already defined"), "{e}");

    write(
        &dir.join("m/dagon-mcu.toml"),
        &FAKE_MCU.replace("\"fake-m0\"", "\"rp2040\""),
    );
    write(
        &dir.join("dagon.toml"),
        "mcu_files = [\"m/dagon-mcu.toml\"]\n",
    );
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(e.msg.contains("already defined"), "{e}");

    // An MCU's identity is taken from its id, so two ids can meet. This
    // one's identity begins with the 16 bits rp2040's begins with (what a
    // HELLO answer carries): refused, naming both.
    let twin = "fake-m51917";
    assert_ne!(McuId::of_name(twin), McuId::of_name("rp2040"));
    assert_eq!(
        McuId::of_name(twin).low16(),
        McuId::of_name("rp2040").low16()
    );
    write(
        &dir.join("m/dagon-mcu.toml"),
        &FAKE_MCU.replace("fake-m0", twin),
    );
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(
        e.msg.contains("begins like") && e.msg.contains("MCU 'rp2040'"),
        "{e}"
    );

    // An identity whose HELLO bits are all zeros reads as none: refused.
    let none = "fake-m10515";
    assert_eq!(McuId::of_name(none).low16(), 0);
    write(
        &dir.join("m/dagon-mcu.toml"),
        &FAKE_MCU.replace("fake-m0", none),
    );
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(e.msg.contains("reads as none"), "{e}");

    // A definition of the format that assigned the MCU a number is refused
    // by that format's number.
    write(
        &dir.join("m/dagon-mcu.toml"),
        &FAKE_MCU
            .replace("format = 4", "format = 3\nwire_id = 9")
            .replace("fake-m0", "fake-m9"),
    );
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(e.msg.contains("definition format 3"), "{e}");

    write(&dir.join("dagon.toml"), "[board.x]\nid = \"x\"\n");
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(e.msg.contains("table name"), "{e}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn definitions_state_their_format_and_unknown_formats_are_refused() {
    for m in reg().mcus() {
        assert_eq!(m.format, Some(super::FORMAT), "{}", m.id);
    }
    for b in reg().boards() {
        assert_eq!(b.format, Some(super::FORMAT), "{}", b.id);
    }
    // Absent means format 1, which this reader refuses by number, as it
    // refuses a newer one even when it carries fields it does not know.
    let want = "definition format 1; this dagon reads definition format 4 ";
    let mcu = FAKE_MCU.replace("format = 4\n", "");
    let e = project_registry("format-absent", &mcu, FAKE_BOARD).unwrap_err();
    assert!(e.msg.contains(want), "{e}");
    let board = FAKE_BOARD.replace("format = 4\n", "");
    let e = project_registry("format-absent-board", FAKE_MCU, &board).unwrap_err();
    assert!(e.msg.contains(want), "{e}");
    let mcu = FAKE_MCU.replace("format = 4", "format = 5\nnew_key = 1");
    let e = project_registry("format-mcu", &mcu, FAKE_BOARD).unwrap_err();
    let want = "definition format 5; this dagon reads definition format 4 ";
    assert!(e.msg.contains(want), "{e}");
    let board = FAKE_BOARD.replace("format = 4", "format = 9");
    let e = project_registry("format-board", FAKE_MCU, &board).unwrap_err();
    let want = "definition format 9; this dagon reads definition format 4 ";
    assert!(e.msg.contains(want), "{e}");
    // Format 2 (without the flash write facts) is refused by number.
    let want = "definition format 2; this dagon reads definition format 4 ";
    let mcu = FAKE_MCU.replace("format = 4", "format = 2");
    let e = project_registry("format-mcu-2", &mcu, FAKE_BOARD).unwrap_err();
    assert!(e.msg.contains(want), "{e}");
    let board = FAKE_BOARD.replace("format = 4", "format = 2");
    let e = project_registry("format-board-2", FAKE_MCU, &board).unwrap_err();
    assert!(e.msg.contains(want), "{e}");
    // Format 1 (an MCU's `erase_unit`) is refused by number.
    let mcu = FAKE_MCU.replace("format = 4", "format = 1");
    let e = project_registry("format-mcu-1", &mcu, FAKE_BOARD).unwrap_err();
    let want = "definition format 1; this dagon reads definition format 4 ";
    assert!(e.msg.contains(want), "{e}");
    let board = FAKE_BOARD.replace("format = 4", "format = 1");
    let e = project_registry("format-board-1", FAKE_MCU, &board).unwrap_err();
    assert!(e.msg.contains(want), "{e}");
}

#[test]
fn a_board_table_is_a_whole_board_definition() {
    let dir = scratch("board-table");
    // A node's values alone are no board: refused, naming what is missing.
    write(
        &dir.join("dagon.toml"),
        "[board.seg]\nformat = 4\nflash_bytes = 524288\n",
    );
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(e.msg.contains("missing field `product`"), "{e}");
    assert!(e.at.contains("[board.seg]"), "{e}");

    write(
        &dir.join("dagon.toml"),
        "[board.my-f401]\nformat = 4\nproduct = \"My F401\"\nmcu = \"stm32f401re\"\n\
         flash_bytes = 524288\ndrawing = \"nucleo-64\"\n",
    );
    let r = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap();
    assert_eq!(r.board("my-f401").map(|b| b.flash_bytes), Some(524288));
    assert_eq!(r.board_origin("my-f401"), Some(Origin::Project));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn board_with_an_unknown_mcu_is_rejected() {
    let dir = scratch("nomcu");
    let board = FAKE_BOARD.replace("product", "[board.lone]\nproduct");
    write(&dir.join("dagon.toml"), &board);
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(e.msg.contains("MCU 'fake-m0' is not defined"), "{e}");
    std::fs::remove_dir_all(dir).unwrap();
}

pub(super) fn mcu_err(text: &str) -> String {
    parse_mcu_text(text, &[]).unwrap_err().to_string()
}

#[test]
fn unknown_fields_and_kinds_are_rejected_listing_the_known_values() {
    let e = mcu_err(&FAKE_MCU.replace("gpio_count", "gpio_cnt"));
    assert!(e.contains("unknown field `gpio_cnt`"), "{e}");
    let e = mcu_err(&FAKE_MCU.replace("\"self-boot\"", "\"rom-boot\""));
    assert!(
        e.contains("self-boot") && e.contains("vendor-stage2"),
        "{e}"
    );
    let e = mcu_err(&FAKE_MCU.replace("\"trailer\"", "\"footer\""));
    assert!(e.contains("inline") && e.contains("detached"), "{e}");
    let e = mcu_err(&FAKE_MCU.replace("\"probe-rs\"", "\"jlink\""));
    assert!(e.contains("uf2-drive") && e.contains("espflash"), "{e}");
    let e = mcu_err(&FAKE_MCU.replace("chip = \"FAKE0\"", "chip = \"FAKE0\"\nspeed = 4"));
    assert!(e.contains("unknown field `speed`"), "{e}");
    let bad = FAKE_BOARD.replace("kind = \"i2c\"", "kind = \"spi\"");
    let e = toml::from_str::<BoardDef>(&format!("id = \"x\"\n{bad}"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("i2c") && e.contains("ethernet"), "{e}");
}

#[test]
fn slots_must_fit_and_not_overlap() {
    let e = mcu_err(&FAKE_MCU.replace("at = 0x0015_0000", "at = 0x001E_0000"));
    assert!(e.contains("outside flash map 'fake-1m'"), "{e}");
    let e = mcu_err(&FAKE_MCU.replace("at = 0x0015_0000", "at = 0x0012_0000"));
    assert!(e.contains("overlaps"), "{e}");
    let e = mcu_err(&FAKE_MCU.replace("0x0010_9000]", "0x0010_7000]"));
    assert!(e.contains("overlaps"), "{e}");
    let e = mcu_err(&FAKE_MCU.replace("binding = \"b\"", "binding = \"any\""));
    assert!(e.contains("defined twice"), "{e}");
    let e = mcu_err(&FAKE_MCU.replace("size = 0x8000", "size = 0x200"));
    assert!(e.contains("cannot hold"), "{e}");
    let e = mcu_err(&FAKE_MCU.replace("[[flash_map]]", "[[flash_mapx]]"));
    assert!(e.contains("flash_mapx"), "{e}");
}

/// `[stage0]` goes with a stage0 region of its size and names a key place
/// stage0 can read; the key place defaults to stage0's flash.
#[test]
fn the_flash_write_facts_are_required_keys() {
    let mut seen = 0;
    for dir in std::fs::read_dir(source_root().join("targets/mcu"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(super::load::MCU_FILE).is_file())
    {
        let text = std::fs::read_to_string(dir.join(super::load::MCU_FILE)).unwrap();
        let csv = std::fs::read_to_string(dir.join("partitions.csv")).unwrap_or_default();
        let own = std::fs::read_to_string(dir.join(SELF_BOOT_CSV)).unwrap_or_default();
        let files = [
            ("partitions.csv", csv.as_str()),
            (SELF_BOOT_CSV, own.as_str()),
        ];
        let m = parse_mcu_text(&text, &files).unwrap();
        let mut keys = vec!["write_unit", "erased_value"];
        if m.stage0.is_some() {
            keys.push("head_bytes");
        }
        for key in keys {
            let line = text
                .lines()
                .find(|l| l.starts_with(&format!("{key} = ")))
                .unwrap_or_else(|| panic!("{}: no {key}", dir.display()));
            let e = parse_mcu_text(&text.replace(&format!("{line}\n"), ""), &files)
                .unwrap_err()
                .to_string();
            assert!(e.contains(&format!("missing field `{key}`")), "{e}");
            seen += 1;
        }
    }
    assert!(seen >= 3, "{seen}");
    let rp =
        std::fs::read_to_string(source_root().join("targets/mcu/rp2040/dagon-mcu.toml")).unwrap();
    for (from, to, want) in [
        (
            "write_unit = 1\n",
            "write_unit = 3\n",
            "write_unit 3 must be a power of two",
        ),
        (
            "write_unit = 1\n",
            "write_unit = 0x2000\n",
            "write_unit 8192 does not divide execution.erase_regions[0].unit 4096",
        ),
        (
            "head_bytes = 0x100\n",
            "head_bytes = 0x4000\n",
            "head_bytes 0x4000 leaves stage0 no room",
        ),
    ] {
        let e = mcu_err(&rp.replace(from, to));
        assert!(e.contains(want), "{e}");
    }
}

#[test]
fn stage0_states_its_region_and_a_key_place_it_can_read() {
    let with = |stage0: &str| {
        FAKE_MCU.replace(
            "[layout]\n",
            "[layout]\nstage0 = { at = 0x0010_A000, size = 0x4000 }\n",
        ) + stage0
    };
    let m = parse_mcu_text(
        &with(
            "\n[stage0]\nregion_bytes = 0x4000\nhead_bytes = 0\n\
             [[stage0.clock]]\nsource = \"internal\"\nout_hz = 1_000_000\n",
        ),
        &[],
    )
    .unwrap();
    let s = m.stage0.unwrap();
    assert_eq!((s.key.as_str(), s.region_bytes), ("flash", 0x4000));
    let e = mcu_err(&with(
        "\n[stage0]\nkey = \"otp\"\nregion_bytes = 0x4000\nhead_bytes = 0\n",
    ));
    assert!(
        e.contains("stage0.key \"otp\": this MCU's stage0 cannot read a key from that place"),
        "{e}"
    );
    let e = mcu_err(&with("\n[stage0]\nregion_bytes = 0x2000\nhead_bytes = 0\n"));
    assert!(
        e.contains("is not the 0x4000 bytes of layout.stage0"),
        "{e}"
    );
    let e = mcu_err(&with(""));
    assert!(e.contains("layout.stage0 needs a [stage0] table"), "{e}");
    let e =
        mcu_err(&(FAKE_MCU.to_string() + "\n[stage0]\nregion_bytes = 0x4000\nhead_bytes = 0\n"));
    assert!(e.contains("[stage0] needs layout.stage0"), "{e}");
    let e = mcu_err(&with(
        "\n[stage0]\nregion_bytes = 0x4000\nhead_bytes = 0\nverifies = true\n",
    ));
    assert!(e.contains("unknown field `verifies`"), "{e}");
}

#[test]
fn detached_headers_resolve_from_partitions_and_stay_inside() {
    let esp = reg().mcu("esp32s3").unwrap();
    let names: Vec<&str> = esp
        .partition_table
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(names, ["otadata", "factory", "ota_0", "ota_1", "dagon"]);
    let text = include_str!("../../../../targets/mcu/esp32s3/dagon-mcu.toml");
    let csv = include_str!("../../../../targets/mcu/esp32s3/partitions.csv");
    let e = parse_mcu_text(
        &text.replace("0x2000", "0xFF00"),
        &[("partitions.csv", csv)],
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("outside partition 'dagon'"), "{e}");
    let e = parse_mcu_text(text, &[]).unwrap_err().to_string();
    assert!(e.contains("not embedded"), "{e}");
    let e = parse_mcu_text(
        &text.replace("\"ota_0\"", "\"ota_9\""),
        &[("partitions.csv", csv)],
    )
    .unwrap_err()
    .to_string();
    assert!(e.contains("no partition 'ota_9'"), "{e}");
}

#[test]
fn referenced_files_exist_and_stay_inside_the_package() {
    let text = include_str!("../../../../targets/mcu/esp32s3/dagon-mcu.toml");
    let csv = include_str!("../../../../targets/mcu/esp32s3/partitions.csv");
    // TOML text: `vendor\\bootloader.bin` is the string `vendor\bootloader.bin`.
    for bad in [
        "../rp2040/Cargo.toml",
        "/etc/passwd",
        "C:/x",
        "vendor\\\\bootloader.bin",
        "",
    ] {
        let t = text.replace("vendor/bootloader.bin", bad);
        let e = parse_mcu_text(&t, &[("partitions.csv", csv)])
            .unwrap_err()
            .to_string();
        assert!(e.contains("inside the package"), "{bad}: {e}");
    }
    let dir = scratch("files");
    let pkg = dir.join("pkg");
    write(&pkg.join("dagon-mcu.toml"), text);
    write(
        &pkg.join("partitions.csv"),
        include_str!("../../../../targets/mcu/esp32s3/partitions.csv"),
    );
    write(&pkg.join("vendor/SHA256SUMS"), "");
    write(&pkg.join(SELF_BOOT_CSV), SELF_BOOT_TABLE);
    // The self-boot profile's parts build from these package folders.
    for sub in ["stage0", "bootcore"] {
        std::fs::create_dir_all(pkg.join(sub)).unwrap();
    }
    let e = parse_mcu_dir(&pkg).unwrap_err().to_string();
    assert!(e.contains("'vendor/bootloader.bin' is not a file"), "{e}");
    write(&pkg.join("vendor/bootloader.bin"), "");
    assert_eq!(parse_mcu_dir(&pkg).unwrap().id, "esp32s3");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Path escapes as TOML string bodies (`\\` is one backslash).
const ESCAPES: [&str; 7] = [
    "../../outside",
    "bootcore/../../x",
    "/abs",
    "C:/x",
    "C:x",
    "boot\\\\core",
    "./bootcore",
];

#[test]
fn part_folders_and_names_stay_inside_the_package() {
    for bad in ESCAPES {
        let t = FAKE_MCU.replace("sub = \"bootcore\"", &format!("sub = \"{bad}\""));
        let e = mcu_err(&t);
        assert!(e.contains("inside the package"), "{bad}: {e}");
    }
    for bad in ["../x", "a/b", "a\\\\b", "", "C:x"] {
        let t = FAKE_MCU.replace("name = \"bootcore\"", &format!("name = \"{bad}\""));
        let e = mcu_err(&t);
        assert!(e.contains("part name/bin"), "{bad}: {e}");
        let t = FAKE_MCU.replace("sub = \"bootcore\"", &format!("bin = \"{bad}\""));
        let e = mcu_err(&t);
        assert!(e.contains("part name/bin"), "{bad}: {e}");
    }
}

#[test]
fn part_folders_exist_on_disk_and_symlinks_cannot_leave() {
    let dir = scratch("parts");
    let pkg = dir.join("pkg");
    write(&pkg.join("dagon-mcu.toml"), FAKE_MCU);
    let e = parse_mcu_dir(&pkg).unwrap_err().to_string();
    assert!(e.contains("'bootcore' is not a folder"), "{e}");
    std::fs::create_dir_all(pkg.join("bootcore")).unwrap();
    assert_eq!(parse_mcu_dir(&pkg).unwrap().id, "fake-m0");

    let board = dir.join("board");
    let text = format!("id = \"b\"\n{FAKE_BOARD}\n[[part]]\nname = \"factory\"\nsub = \"fw\"\n");
    write(&board.join("dagon-board.toml"), &text);
    let e = parse_board_dir(&board).unwrap_err().to_string();
    assert!(e.contains("'fw' is not a folder"), "{e}");
    for bad in ESCAPES {
        write(
            &board.join("dagon-board.toml"),
            &text.replace("\"fw\"", &format!("\"{bad}\"")),
        );
        let e = parse_board_dir(&board).unwrap_err().to_string();
        assert!(e.contains("inside the package"), "{bad}: {e}");
    }

    // A folder link pointing out of the package (skipped where links need
    // privileges the test run lacks, e.g. Windows without developer mode).
    std::fs::create_dir_all(dir.join("outside")).unwrap();
    std::fs::remove_dir_all(pkg.join("bootcore")).unwrap();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(dir.join("outside"), pkg.join("bootcore"));
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(dir.join("outside"), pkg.join("bootcore"));
    match linked {
        Ok(()) => {
            let e = parse_mcu_dir(&pkg).unwrap_err().to_string();
            assert!(e.contains("'bootcore' is not a folder inside"), "{e}");
        }
        Err(e) => eprintln!("symlink case skipped: {e}"),
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn inline_project_boards_have_no_parts() {
    let dir = scratch("inline-parts");
    let board = FAKE_BOARD
        .replace("mcu = \"fake-m0\"", "mcu = \"rp2040\"")
        .replace("0x20_0000", "0x40_0000")
        .replace("product", "[board.mine]\nproduct");
    write(
        &dir.join("dagon.toml"),
        &format!("{board}\n[[board.mine.part]]\nname = \"factory\"\n"),
    );
    let e = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap_err();
    assert!(e.msg.contains("no parts"), "{e}");
    write(&dir.join("dagon.toml"), &board);
    let r = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap();
    assert_eq!(r.board("mine").unwrap().mcu, "rp2040");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn flash_maps_and_detached_headers_past_u32_are_rejected() {
    for (base, bytes) in [("0xFFF0_0000", "0x10_0000"), ("0xFFFF_0000", "0x2_0000")] {
        let t = FAKE_MCU.replace(
            "base = 0x0010_0000\nbytes = 0x10_0000",
            &format!("base = {base}\nbytes = {bytes}"),
        );
        let e = mcu_err(&t);
        assert!(
            e.contains("flash map 'fake-1m'") && e.contains("32-bit"),
            "{e}"
        );
    }
    let e = mcu_err(&FAKE_MCU.replace("bytes = 0x10_0000", "bytes = 0"));
    assert!(e.contains("is empty"), "{e}");
    let detached = |at: &str| {
        FAKE_MCU.replace(
            "header = \"inline\"\nat = 0x0015_0000",
            &format!("header = \"detached\"\nheader_at = {at}\nat = 0x0015_0000"),
        )
    };
    let e = mcu_err(&detached("0xFFFF_FF00"));
    assert!(e.contains("header at 0xffffff00 runs past"), "{e}");
    // Inside u32 but outside the map: the map check still catches it.
    let e = mcu_err(&detached("0xFFFF_FD00"));
    assert!(
        e.contains("header") && e.contains("outside flash map"),
        "{e}"
    );
    let ok = detached("0x0019_0000");
    assert_eq!(
        parse_mcu_text(&ok, &[]).unwrap().slots[2].header_addr,
        0x0019_0000
    );
}

#[test]
fn addresses_near_u32_max_are_errors_not_overflows() {
    let t = FAKE_MCU.replace("at = 0x0015_0000", "at = 0xFFFF_FF00");
    let e = mcu_err(&t);
    assert!(e.contains("32-bit address space"), "{e}");
    let t = FAKE_MCU.replace(
        "at = 0x0010_0000\nsize = 0x8000",
        "at = 0xFFFF_F000\nsize = 0x1000",
    );
    // Ends exactly at 2^32: one past the address space.
    let e = mcu_err(&t);
    assert!(e.contains("32-bit address space"), "{e}");
    let t = FAKE_MCU.replace(
        "at = 0x0010_0000\nsize = 0x8000",
        "at = 0xFFFF_E000\nsize = 0x1000",
    );
    let e = mcu_err(&t);
    assert!(e.contains("outside flash map"), "{e}");
    let text = include_str!("../../../../targets/mcu/esp32s3/dagon-mcu.toml");
    let csv = include_str!("../../../../targets/mcu/esp32s3/partitions.csv")
        .replace("0x710000, 64K", "0xFFFFF000, 0x4000");
    let e = parse_mcu_text(text, &[("partitions.csv", &csv)])
        .unwrap_err()
        .to_string();
    assert!(e.contains("32-bit address space"), "{e}");
}

#[test]
fn the_json_form_round_trips_and_is_validated_again() {
    // Doctor commands and package folders stay on this machine; everything
    // else comes back.
    let without_doctor = |r: &Registry| -> Vec<McuDef> {
        r.mcus()
            .iter()
            .map(|m| McuDef {
                doctor: Vec::new(),
                package: None,
                ..m.clone()
            })
            .collect()
    };
    let back = Registry::from_json(&reg().to_json()).unwrap();
    assert_eq!(back.mcus(), without_doctor(reg()));
    assert_eq!(back.boards(), reg().boards());
    // A project registry (MCU file + inline board) survives too.
    let project = fake_registry("json", 400_000);
    let back = Registry::from_json(&project.to_json()).unwrap();
    assert_eq!(back.mcus(), without_doctor(&project));
    assert_eq!(back.boards(), project.boards());
    // A project's entry is made safe again on receipt, whatever was sent.
    let board = "format = 4\nid = 'x'\nproduct = '<b>C:/Users/me</b>'\nmcu = 'rp2040'\n\
                 flash_bytes = 0x400000\ndrawing = 'pico'\n";
    let sent = serde_json::json!({
        "mcus": [{
            "label": "builtin MCU rp2040",
            "toml": include_str!("../../../../targets/mcu/rp2040/dagon-mcu.toml"),
        }],
        "boards": [{ "label": "project board x", "toml": board }],
    });
    let got = Registry::from_json(&sent.to_string()).unwrap();
    assert_eq!(got.board("x").unwrap().product, PROJECT_TEXT);
    // The builtin entry keeps its own words.
    assert!(!page_safe(&got.mcu("rp2040").unwrap().connection.hint));
    // Every definition is checked again: a bad sector in transit fails.
    let bad = reg().to_json().replace("sector = 4096", "sector = 128");
    let e = Registry::from_json(&bad).unwrap_err();
    assert!(e.msg.contains("UF2 builder"), "{e}");
    assert!(Registry::from_json("{\"mcus\": []}").is_err());
}

#[test]
fn each_mcu_records_where_its_definition_came_from() {
    assert_eq!(reg().mcu_origin("rp2040"), Some(Origin::Builtin));
    let project = fake_registry("origin", 400_000);
    assert_eq!(project.mcu_origin("rp2040"), Some(Origin::Builtin));
    assert_eq!(project.mcu_origin("fake-m0"), Some(Origin::Project));
    assert_eq!(project.mcu_origin("nope"), None);
    let tree = Registry::load(&[Source::Tree(&source_root())]).unwrap();
    assert_eq!(tree.mcu_origin("esp32s3"), Some(Origin::Tree));
    // Definitions received as JSON are never trusted to run commands.
    let back = Registry::from_json(&reg().to_json()).unwrap();
    assert_eq!(back.mcu_origin("rp2040"), Some(Origin::Project));
    assert_eq!(project.board_origin("fake-board"), Some(Origin::Project));
    assert_eq!(tree.board_origin("m5stopwatch"), Some(Origin::Tree));
    assert_eq!(reg().board_origin("nucleo-f401re"), Some(Origin::Builtin));
}

#[test]
fn page_safe_is_a_short_plain_name() {
    for ok in ["My Pico", "rp2040", "GPIO16", "v1.2_rev-B", &"x".repeat(40)] {
        assert!(page_safe(ok), "{ok}");
    }
    for bad in [
        "C:/Users/me",
        "a\\b",
        "sk-ant:123",
        "<b>",
        "USB（BOOT）",
        "",
        &"x".repeat(41),
    ] {
        assert!(bad.is_empty() || !page_safe(bad), "{bad}");
    }
}

#[test]
fn project_text_that_is_not_a_plain_name_leaves_as_a_generic_label() {
    let dir = scratch("scrub");
    let secret = "sk-ant-FAKE:TOKEN/9";
    write(
        &dir.join("dagon.toml"),
        &format!(
            "[board.my-pico]\nformat = 4\nproduct = \"C:/Users/me/{secret}\"\nmcu = \"rp2040\"\n\
             flash_bytes = 0x40_0000\ndrawing = \"pico\"\n\
             header = [{{ pin = \"GPIO4\", label = \"{secret}\" }}, {{ pin = \"GPIO5\", label = \"D5\" }}]\n\
             default_link = {{ kind = \"i2c\", addr = 0x44, control = \"full\" }}\n\
             [board.my-two]\nformat = 4\nproduct = \"My Two\"\nmcu = \"rp2040\"\n\
             flash_bytes = 0x40_0000\ndrawing = \"pico\"\n\
             default_link = {{ kind = \"i2c\", addr = 0x45, control = \"full\" }}\n"
        ),
    );
    let project = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    let json = project.to_json();
    assert!(
        !json.contains("sk-ant") && !json.contains("Users"),
        "{json}"
    );
    let back = Registry::from_json(&json).unwrap();
    let pico = back.board("my-pico").unwrap();
    assert_eq!(pico.product, PROJECT_TEXT);
    let labels: Vec<_> = pico.header.iter().map(|h| h.label.as_deref()).collect();
    assert_eq!(labels, [Some(PROJECT_TEXT), Some("D5")]);
    assert_eq!(back.board("my-two").unwrap().product, "My Two");
    // Builtin text (Japanese connection hints) is ours and stays as it is.
    assert_eq!(
        back.mcu("rp2040").unwrap().connection,
        reg().mcu("rp2040").unwrap().connection
    );
}

#[test]
fn a_projects_file_names_and_csv_fields_are_scrubbed_and_still_load() {
    let dir = scratch("files");
    let pkg = dir.join("m");
    write(&pkg.join("vendor/bootloader.bin"), "x");
    write(&pkg.join("vendor/SHA256SUMS"), "x");
    write(&pkg.join(SELF_BOOT_CSV), SELF_BOOT_TABLE);
    for sub in ["stage0", "bootcore"] {
        std::fs::create_dir_all(pkg.join(sub)).unwrap();
    }
    let long = "y".repeat(41);
    // Padded fields (tabs and spaces), an over-long padded one, a token.
    let csv = format!(
        "# private-token comment\n\
         otadata,\tdata, ota,  0x00D000, 0x2000\n\
         factory,  app,  factory, 0x010000, 1M,  {long}  \n\
         \tota_0\t,app,ota_0,0x110000,3M, sk-ant:TOKEN \n\
         ota_1,    app,  ota_1,   0x410000, 3M\n\
         dagon,    0x40, 0x00,    0x710000, 64K\n"
    );
    write(&pkg.join("private-token/partitions.csv"), &csv);
    let mcu = include_str!("../../../../targets/mcu/esp32s3/dagon-mcu.toml")
        .replace("id = \"esp32s3\"", "id = \"my-s3\"")
        .replace("name = \"esp32s3-16m\"", "name = \"my-s3-16m\"")
        .replace(
            "partitions = \"partitions.csv\"",
            "partitions = \"private-token/partitions.csv\"",
        );
    write(&pkg.join("dagon-mcu.toml"), &mcu);
    write(
        &dir.join("dagon.toml"),
        "mcu_files = [\"m/dagon-mcu.toml\"]\n",
    );
    let project = Registry::load(&[Source::Project(&dir.join("dagon.toml"))]).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let json = project.to_json();
    for never in ["private-token", "sk-ant", "TOKEN", &long, "\\t"] {
        assert!(!json.contains(never), "{never} in {json}");
    }
    let form: serde_json::Value = serde_json::from_str(&json).unwrap();
    let s3 = form["mcus"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["label"] == "project MCU my-s3")
        .unwrap();
    assert_eq!(s3["files"][0][0], "file-1");
    let sent = s3["files"][0][1].as_str().unwrap();
    assert_eq!(
        sent.lines().nth(1).unwrap(),
        "factory,app,factory,0x010000,1M,project-text"
    );
    assert_eq!(
        sent.lines().nth(2).unwrap(),
        "ota_0,app,ota_0,0x110000,3M,project-text"
    );
    // What the browser does (dagon-wasm's load_definitions): the scrubbed
    // form loads, with the same slots as on this machine.
    let back = Registry::from_json(&json).unwrap();
    let m = back.mcu("my-s3").unwrap();
    assert_eq!(m.partitions.as_deref(), Some("file-1"));
    assert_eq!(m.slots, project.mcu("my-s3").unwrap().slots);
    assert_eq!(
        m.partition_table,
        project.mcu("my-s3").unwrap().partition_table
    );
    // Builtin and source-tree definitions go out as before.
    let builtin = Registry::from_json(&reg().to_json()).unwrap();
    assert_eq!(
        builtin.mcu("esp32s3").unwrap().partitions.as_deref(),
        Some("partitions.csv")
    );
    let tree = Registry::load(&[Source::Tree(&source_root())]).unwrap();
    assert!(tree.to_json().contains("\"partitions.csv\""));
}

#[test]
fn the_json_form_carries_no_path_comment_or_command() {
    let dir = scratch("public");
    let secret = "sk-ant-FAKE-TOKEN-0123";
    let mcu = FAKE_MCU.replace(
        "id = \"fake-m0\"",
        &format!(
            "# kept at {} with {secret}\nid = \"fake-m0\"",
            dir.display()
        ),
    );
    let doctor = format!(
        "\n[[doctor]]\nwhat = \"tool\"\nprobe = [\"{}\", \"{secret}\"]\nexpect = \"runs\"\nhint = \"{secret}\"\n",
        dir.join("tool.exe").display().to_string().replace('\\', "/")
    );
    write(&dir.join("m/dagon-mcu.toml"), &format!("{mcu}{doctor}"));
    std::fs::create_dir_all(dir.join("m/bootcore")).unwrap();
    let board = FAKE_BOARD.replace("product", "[board.fake-board]\nproduct");
    write(
        &dir.join("dagon.toml"),
        &format!("mcu_files = [\"m/dagon-mcu.toml\"]\n{board}"),
    );
    let project = Registry::load(&[
        Source::Tree(&source_root()),
        Source::Project(&dir.join("dagon.toml")),
    ])
    .unwrap();
    assert!(!project.mcu("fake-m0").unwrap().doctor.is_empty());
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    for (what, json) in [("builtin", reg().to_json()), ("loaded", project.to_json())] {
        let plain = json.replace("\\\\", "\\");
        for local in [
            dir.display().to_string(),
            source_root().canonicalize().unwrap().display().to_string(),
            source_root().display().to_string(),
            home.clone(),
            "targets/mcu".into(),
            "dagon.toml".into(),
        ] {
            assert!(
                local.is_empty() || !plain.contains(&local),
                "{what} JSON has {local}"
            );
        }
        for word in [secret, "doctor", "rustup", "tool.exe", "# "] {
            assert!(!json.contains(word), "{what} JSON has {word}");
        }
    }
    // Labels say where a definition came from without saying where it is.
    let form: serde_json::Value = serde_json::from_str(&project.to_json()).unwrap();
    let labels: Vec<&str> = form["mcus"]
        .as_array()
        .unwrap()
        .iter()
        .chain(form["boards"].as_array().unwrap())
        .map(|d| d["label"].as_str().unwrap())
        .collect();
    assert!(labels.contains(&"source-tree MCU rp2040"), "{labels:?}");
    assert!(labels.contains(&"project MCU fake-m0"), "{labels:?}");
    assert!(labels.contains(&"project board fake-board"), "{labels:?}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// `targets/` of this tree copied under `to` (no build output).
fn copy_targets(to: &Path) {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let name = e.file_name();
            if name == "target" || name == "node_modules" {
                continue;
            }
            if e.path().is_dir() {
                copy(&e.path(), &to.join(&name));
            } else {
                std::fs::copy(e.path(), to.join(&name)).unwrap();
            }
        }
    }
    for dir in ["mcu", "boards"] {
        copy(
            &source_root().join("targets").join(dir),
            &to.join("targets").join(dir),
        );
    }
}

#[test]
fn a_board_added_in_an_earlier_folder_changes_no_default_and_no_check() {
    let root = scratch("new-board");
    copy_targets(&root);
    // A second STM32F401 board whose folder sorts before every other.
    let nucleo = include_str!("../../../../targets/boards/nucleo-f401re/dagon-board.toml")
        .replace("id = \"nucleo-f401re\"", "id = \"zz-new\"")
        .replace("default = true\n", "");
    write(&root.join("targets/boards/a-new/dagon-board.toml"), &nucleo);
    let tree = Registry::load(&[Source::Tree(&root)]).unwrap();
    assert_eq!(tree.boards()[0].id, "zz-new");
    for m in reg().mcus() {
        assert_eq!(
            tree.default_board(&m.id).map(|b| &b.id),
            reg().default_board(&m.id).map(|b| &b.id),
            "{}",
            m.id
        );
    }
    // Nodes that name only their MCU are checked exactly as before.
    let sample: String = include_str!("../../../../topology/sample.yaml")
        .lines()
        .filter(|l| !l.trim_start().starts_with("board:"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(
        crate::check_str_with(&tree, &sample).to_json(),
        crate::check_str_with(Registry::builtin(), &sample).to_json()
    );
    // Two defaults do not load.
    let marked = nucleo.replace(
        "drawing = \"nucleo-64\"\n",
        "drawing = \"nucleo-64\"\ndefault = true\n",
    );
    write(&root.join("targets/boards/a-new/dagon-board.toml"), &marked);
    let e = Registry::load(&[Source::Tree(&root)]).unwrap_err();
    assert!(e.msg.contains("at most one is the default"), "{e}");
    let plain = include_str!("../../../../targets/boards/nucleo-f401re/dagon-board.toml")
        .replace("default = true\n", "");
    write(
        &root.join("targets/boards/nucleo-f401re/dagon-board.toml"),
        &plain,
    );
    write(&root.join("targets/boards/a-new/dagon-board.toml"), &nucleo);
    // Several boards and none marked: no default, never the first folder.
    let none = Registry::load(&[Source::Tree(&root)]).unwrap();
    assert!(none.default_board("stm32f401re").is_none());
    // A node naming only that MCU is rejected, never checked against no board.
    let r = crate::check_str_with(&none, &sample);
    let v06: Vec<_> = r
        .errors()
        .filter(|d| d.rule == "V-06")
        .map(|d| (d.path.as_str(), d.message.as_str()))
        .collect();
    assert_eq!(v06.len(), 1, "{v06:?}");
    assert!(v06[0].0.ends_with("].board"), "{v06:?}");
    assert!(
        v06[0].1.contains("none is marked default = true"),
        "{v06:?}"
    );
    // Naming the board passes V-06.
    let named = sample.replacen("mcu: stm32f401re", "mcu: stm32f401re\n    board: zz-new", 1);
    assert!(rules(&crate::check_str_with(&none, &named))
        .iter()
        .all(|r| *r != "V-06"));
    let _ = std::fs::remove_dir_all(&root);
}

/// The partition table of the ESP32-S3's self-boot port profile.
const SELF_BOOT_CSV: &str = "partitions-self-boot.csv";
const SELF_BOOT_TABLE: &str =
    include_str!("../../../../targets/mcu/esp32s3/partitions-self-boot.csv");
