# dagon-mcu-esp32s3

DAGON on the ESP32-S3, the MCU layer: everything that depends on the chip
and not on the board. Kind V: the stock ESP-IDF 2nd stage with app rollback
(`targets/esp32s3-2ndstage`) picks the slot, this crate drives otadata.

| Module | Provides |
|---|---|
| `store` | the agent's receiver: OTA slots, detached headers, otadata (below) |
| `node` | `arm_watchdog`, `start` (the link task), `running_version`, `now_ms` |
| `liveness`, `trial` | watchdog policy: no feed before CONFIRM, then deadline-based |
| `rom`, `serve` | ENTER_ROM and what follows a reply |
| `link` | link UART settings (`uart_config(baud)`: 8N1 at the bit rate the board's definition gives) |
| `links` | the node's uplinks as `Link`s (`Uart`, `UsbCdc`) and `LINK_KINDS` |
| `flash`, `boot`, `sys` | `Flash`, `BootSelectV` over otadata, `Watchdog` / `Reset`, and DAGON's microsecond clock (`dagon_events::Clock`) |
| `layout`, `partitions.csv`, `otadata`, `framer` | partition table (needs 8 MB flash or more), otadata, frame cutter |
| `board` | the `BoardDef` trait a board crate implements |

Reset on panic is on by default (feature `panic-reset`), so a trial image
that panics rolls back. The firmware modules (`flash`, `boot`, `sys`,
`link`, `node`, `links`' uplinks) need the `hal` feature, also on by
default; stage0 builds without it and uses the pure modules only.

### Stage0 (in progress)

`stage0/` is DAGON's own first stage for this MCU, the image the ROM loads
from flash 0x0 in place of the ESP-IDF 2nd stage: it checks the boot core
and the app with the same verifier and decision as the other MCUs
(`dagon_core::bootcore::start_handed`, the app handed over by reset),
loads the ESP image (`app_image`) and maps it through the MMU. Its
layout (`src/under_stage0.rs`: the boot core slot, the two logs in the
dagon partition, the retained cell in the last two words of RTC slow
memory) was checked on the M5StopWatch by its measuring build (feature
`measure`, `samples/hardware-test/esp_stage0.py`, README "ESP32-S3
stage0 run"): an app left RTC slow memory unchanged, and the STORE
registers in use were the ROM's. The RTC watchdog counts on the ROM's
slow clock calibration in STORE1 (`rwdt::slow_cal`). It is not written
to nodes yet: the definition's port stays `vendor-stage2` until the
first write of a stage0 node and a rollback pass on the board. CI boots it
in Espressif's QEMU with the test images of `stage0-qemu/`
(`crates/dagon-cli/src/esp_image_qemu.rs`) and measures it against its
30 KiB budget (`stage0/budget.toml`, `scripts/stage0_size.py`).

`bootcore/` is the boot core behind that stage0: the image in the factory
partition that stage0 checks and starts at every reset, with the same
layout. It runs from RAM on the ROM's flash
driver and UART0. At its start (`dagon_node::handed::begin`) it
settles its own trial, then serves recovery mode when stage0's decision
started no app, update mode when the app handed over (an UPDATE_STAY in
the app log) or a STAY arrives within the definition's listen window, and
otherwise asks stage0 for the app (START_APP in the retained cell) and
resets. Its session is dagon-agent's with the boot core writer over the
shared state-log store (`dagon_node::log_store`). CI boots it behind
stage0 in QEMU and talks to it over UART0
(`crates/dagon-cli/src/esp_image_qemu_bootcore.rs`). Its session
reports the reset that started it; before it asks for the app it keeps
that cause in the RTC slow memory word below the cell, and the app (or
the core again, when stage0 started no app) reports it in place of the
software reset (`reset`, `dagon_node::handed::take_cause`).

An app built with the `stage0` feature runs under that stage0: its slot
store is the shared state-log store over stage0's app log and APP slots
(`under_stage0::UnderStage0`, each erase announced to the trial watchdog
through `under_stage0::Announced`), its running slot the partition the
image was mapped from (`boot::running_slot`), its HELLO port kind
`self-boot`. REBOOT mode 1 writes UPDATE_STAY and resets, and the boot
core serves update mode; the boot core slot is not written from the app.

There is no DAGON boot stage on this MCU: the vendor's 2nd stage starts
the app. Boot extensions therefore do not exist here, and `dagon gen`
refuses a node's `[extensions.nodes.<id>] boot` list with that reason
(site/src/content/docs/reference/extension-manifest.md); the app's extensions run as on every MCU.

## Links

Every hop carries whole DAGON frames through one interface,
`dagon_mcu_common::link::Link`; the serve loops are generic over it. The
kinds this package offers (`links::LINK_KINDS`):

| Kind | Up | Down |
|---|---|---|
| `usb-cdc` | Yes | No |
| `uart` | Yes | No |
| `i2c` | NotYet | No |
| `ble` | Yes | No |
| `wifi-tcp` | Yes | No |
| `ethernet` | NotYet | No |
| `can` | NotYet | No |

- Up `uart`: UART0, 8N1 at the board's link bit rate (`links::Uart`), and up `usb-cdc`: the
  chip's USB Serial/JTAG (`links::UsbCdc`, `Reconnect::Reenumerates`);
  the node serves both at once.
- Up `wifi-tcp` (`wifi::node_wifi::WifiTcp`, `Reconnect::Reenumerates`), in a build
  with the `wifi-tcp` feature, which `dagon gen` turns on for a coordinator whose
  uplink is wifi-tcp. The node joins a Wi-Fi network as a station (DHCP) and listens
  on one TCP port; the PC connects with `--port tcp://HOST:PORT`. The bytes on the
  connection are the frames of the other links, with no delimiter of their own.
  - Settings, read when the image is built (the image carries them, as it carries
    its tag): `DAGON_WIFI_SSID` (required), `DAGON_WIFI_PASSWORD` (WPA2; unset or
    empty for an open network), `DAGON_TCP_PORT` (default 4280).
  - One connection at a time: a new connection replaces the open one (a PC whose
    dagon stopped without closing it leaves one open), and a connection with nothing
    received or acknowledged for 20 s is dropped (keep-alive every 5 s). A
    connection made on the spare socket while the open one closes is kept.
  - A partial frame waits 5 s for its next segment (TCP delivers in order), not
    the UART's 20 ms, and a long synchronous section does not drop it.
  - The station joins again 2 s after the network drops it. The Wi-Fi driver runs
    on the app's thread-mode executor (`node::start_wifi_tcp` takes its spawner):
    the driver's calls block on the radio's own task, which an interrupt executor
    must not. The TCP/IP stack (embassy-net) and its two sockets run on the link
    executor with the link task.
  - The driver allocates from a heap of 72 KiB (esp-alloc), and the image grows by
    about 400 KB; the package's `.cargo/config.toml` builds `alloc` for it.
  - Not yet checked on hardware: joining and re-joining, the reconnect time after a
    restart (DHCP included), a power cut while the network is down, the throughput,
    and how flash erases (interrupts masked) affect the connection.
- Up `ble` (`ble::Ble`, `Reconnect::Reenumerates`), in a build with the `ble`
  feature, which `dagon gen` turns on for a coordinator whose uplink is ble. The
  node is a BLE peripheral advertising as `DAGON` with one GATT service; DAGON
  Console connects with Web Bluetooth (`host: browser`). `wifi-tcp` and `ble` are
  exclusive: one radio uplink per build.
  - Service `8b36d196-8771-47f6-91cc-7db14c7cb11f`: characteristic RX
    `8b36d197-...` (write, write without response; page to node) and TX
    `8b36d198-...` (notify; node to page), the same suffix as the service.
  - The bytes are the frames of the other links, cut into pieces of one ATT
    packet (20 to 244 bytes, by the connection's ATT MTU), with no delimiter of
    their own. The node holds two frames of received bytes and one reply; the
    largest payload is the UART one (1,024 bytes). Bytes beyond that, or a
    disconnect, drop the frame being received.
  - One central at a time; the node advertises again after it disconnects, with
    the service UUID in the advertisement (the page's chooser filters by it). A
    reply the page does not take within 500 ms fails (the link is then down).
  - A partial frame waits 4 s for its next packet (a connection interval may
    be up to 4 s), not the UART's 20 ms.
  - The controller and the host stack (trouble-host) run on the app's thread-mode
    executor (`node::start_ble` takes its spawner); the link task reads and writes
    through `ble::Shared` (pipes under a critical section). The controller
    allocates from a heap of 64 KiB (esp-alloc).
  - The CLI does not connect over BLE (a BLE stack would be a new dependency on
    every PC platform); `dagon` refuses a ble uplink.
  - Not yet checked on hardware: pairing with a browser, an update over BLE, the
    reconnect after a restart, the throughput, and how flash erases (interrupts
    masked) affect the connection.

- As the 構成's coordinator (`wiring::NODE.hub`), the node answers HELLO in
  the hub role: the templates pass `NodeConfig::app(..).hub(wiring::NODE.hub)`.

### Generator contract

The kind names are exactly the 構成's: `usb-cdc`, `uart`, `i2c`, `ble`,
`wifi-tcp`, `ethernet`, `can`. In a project template:

- `{{uplink}}` renders to one Rust path naming the node's uplink kind:
  `dagon_mcu_esp32s3::links::Kind::<Variant>`;
- `{{downlinks}}` renders to the downlink kinds, comma-separated (empty
  for a node without downlinks): `dagon_mcu_esp32s3::links::Kind::<Variant>, ...`.

Variants by name: `usb-cdc` `UsbCdc`, `uart` `Uart`, `i2c` `I2c`, `ble`
`Ble`, `wifi-tcp` `WifiTcp`, `ethernet` `Ethernet`, `can` `Can`. The
template checks them at compile time; a kind this package does not offer
in that direction stops the build with a message naming the hop, e.g.
`uplink i2c: not available yet on esp32s3`:

```rust
use dagon_mcu_esp32s3::links::{self, Kind};

#[rustfmt::skip]
const UPLINK: Kind = {{uplink}};
#[rustfmt::skip]
const DOWNLINKS: &[Kind] = &[{{downlinks}}];
const _: () = links::require_uplink(UPLINK);
const _: () = links::require_downlinks(DOWNLINKS);
```

The node serves UART and USB Serial/JTAG at once whichever is named the
uplink (the check above still stops a kind not offered); link types are
constructed as
`dagon_mcu_esp32s3::links::<Kind>::new(..)`.

## Board layer

Pins and wiring are not here. A board crate (`targets/boards/*`, e.g.
`dagon-board-m5stopwatch`) hands `node::start` a `NodePeripherals`: the link
UART already set up on its pins with `link::uart_config(baud)`, USB Serial/JTAG,
the flash, the RTC timer, and a `&'static mut dyn BoardDef`:

- `bring_up_port()`: the board's `BoardBringUp`, run once in the link task
  before it serves (IO expander pin routing for the link), then
  `app.bring_up` naming `id()`; a board without one emits nothing. Displays
  and other peripherals are the app's.
- `pmic_download_supported()` / `pmic_download()`: ENTER_ROM method 2
  through the board's power manager, if it has one.

All three have defaults, so an ESP32-S3 board without extras needs only its
link UART pins, its node tag (`NodePeripherals::target_tag`) and
`board::PlainBoard`.

## Project template

`template/` is what `dagon gen` writes for an ESP32-S3 node chosen by MCU
only (the package is found by `[package.metadata.dagon] mcu = "esp32s3"`):
the same files as a board template, with a `src/main.rs` that wires the link
UART itself (the TX / RX pins are set there) and uses `node::plain_board()`
and the node tag from the generated `wiring.rs`.

## API notes

- Task liveness is deadline based: a task announces work with
  `Lease::busy(now_ms, budget_ms)` (`now_ms` reads the clock) and ends it with `Lease::idle()`; there is no
  bare `feed()`. A task that waits without a deadline is not blamed, a task
  stuck past its budget stops the watchdog feeding.
- There is no `UserIo` bundle: the app keeps the peripherals returned by
  `esp_hal::init`, and the board package's macro (`dagon_pins!`) moves out
  only what DAGON takes.
- The ESP-IDF 2nd stage ships prebuilt and unmodified in `vendor/`
  (`vendor/bootloader.bin`; provenance and rebuild steps in
  `vendor/PROVENANCE.md`); the factory firmware is a binary of the board
  package, since it needs the board's pins.

## Flash layout (the built-in definition)

The slots DAGON receives into, as flash offsets in `partitions.csv`
(the table is the definition's; a test in `targets/mcu/build` writes it):

| Address | Size | Content |
|---|---|---|
| 0x00010000 | 1 MiB | agent slot factory, header at 0x00712000 |
| 0x00110000 | 3 MiB | app slot A, header at 0x00710000 |
| 0x00410000 | 3 MiB | app slot B, header at 0x00711000 |
| 0x0071F000 | 4 KiB | conformance scratch |

## Receiver (`store::EspStore`)

- Body: written to the OTA partition of the slot (A = ota_0, B = ota_1) from
  its start; only the erase units the body covers are erased (64 KiB block
  erases where aligned, the watchdog fed between them).
- Header: detached, 512 B at the start of its own sector in the `dagon`
  partition (type 0x40), at the address the flash layout below gives. It is
  erased before the body and written last.
- SET_PENDING: an otadata trial entry (state New) for the slot, including the
  slot of the previously confirmed version (going back needs no transfer).
  The slot's earlier entries are erased first, and the new entry replaces a
  New entry of the other slot: a selection the host replaced before a reset
  is never tried.
- CONFIRM: the running otadata entry becomes Valid (read back).
- STATUS from otadata: New = 2 pending, PendingVerify while running = 3
  trying, Valid / running = 4 confirmed, Aborted / Invalid = 5 reverted with
  last reason TRIAL_EXHAUSTED. On trial, `confirmed` is the slot the 2nd stage
  falls back to (factory when there is none). The 2nd stage tries once.
  An aborted trial keeps showing 5 after the other slot is selected, until
  its slot is erased or set pending again.
- otadata keeps no image digest, so an erase first takes the slot out of
  the selection: a slot re-received after a rollback shows 1 written.
- `src/tests_fold.rs` checks the agent's image machines against this STATUS
  for every sequence of transfers, SET_PENDING, CONFIRM and resets up to
  six steps (host test).
- `src/tests_cut.rs` cuts the power at every flash operation of those
  sequences (each slot's header erase, body erase, body and header; each
  otadata sector's erase and entry), not landed or half landed, and checks
  that what starts is a whole image, that STATUS names what the next reset
  starts, and that the host can still update to a confirmed image (host
  test; with the folder in `DAGON_POWERCUT_REPORT` it writes the cuts per
  flash operation). The otadata steps it cuts are the functions of
  `otadata` (`select_trial`, `confirm_running`, `withdraw_slot`) that
  `boot` runs on the flash.

## Factory recovery agent

`factory` (a binary of the board package, e.g. `dagon-board-m5stopwatch`) is the same agent over the same
receiver, answering HELLO with mode 3. The 2nd stage boots it when otadata selects nothing bootable (blank,
or the only trial aborted). It verifies each image like the app does (header
signature, key, `mcu_id`, `target_tag` at the last XFER_HDR, before
anything is erased; body SHA-256 at XFER_END, before the header is written)
and receives into ota_0 or ota_1; SET_PENDING, REBOOT and CONFIRM then hand
over to the app. Factory itself is never a receive target: it is only
rewritten through the ROM loader.

## ROM entry (ENTER_ROM, cmd 0x24)

Every image (app and factory) answers ENTER_ROM `method` u8 with OK, then
switches to the ESP32 ROM download mode (E_ARG for other methods, nothing
happens). The switch happens only once the OK has left the node (UART
transmitter idle, or USB written and flushed, within 500 ms); if it did not,
the node stays in the app and the host retries.

- First, for either method, the RTC watchdog is stopped and the super
  watchdog left on auto-feed: both survive the software reset and nothing in
  the ROM loader feeds them over UART0, so the 4 s trial watchdog would
  otherwise reset the loader in the middle of flashing.
- method 1: sets `RTC_CNTL_OPTION1_REG.FORCE_DOWNLOAD_BOOT` and does a
  software reset (the RTC domain keeps the bit). If it does not take, the
  same reset brings the agent back; there is no automatic fallback.
- method 2: the board's power manager restarts the chip in download mode
  (`BoardDef::pmic_download`); answered E_UNSUPPORTED when the board reports no
  support (the default). For the M5StopWatch see its board crate.

On boards without external reset (the strapping pins are only sampled at a
chip reset) this cooperative path is the way into the ROM loader. A broken
ESP-IDF 2nd stage cannot be recovered this way.

## Tasks, priorities and the watchdog

- `node::start` runs the link task on an esp-rtos interrupt executor at
  priority 2 (software interrupt 1). The link task is the only owner of the
  link UART, USB Serial/JTAG, the flash, the RTC and super watchdogs and the
  board's `BoardDef` (e.g. an internal I2C bus). It waits on both links with interrupt-driven async reads and
  serves requests one at a time, so the agent is only ever touched there.
- The app's tasks run on the thread-mode executor (`#[esp_rtos::main]`),
  below every interrupt: DAGON traffic preempts them and never waits on them.
- Trial: the RTC WDT (4 s) is started once, right after `esp_hal::init`
  (`node::arm_watchdog`, whose token `node::start` requires). It is neither
  fed nor restarted until the trial status has been read, and not at all
  while the image is on trial. The PC has to CONFIRM within about 4 s of the
  start; otherwise the watch resets and the 2nd stage rolls back (one
  attempt).
- Once confirmed the link task feeds it (every 500 ms and during long flash
  work), but only while every task in the `Liveness` registry is within the
  deadline it announced (`Lease::busy(now_ms, budget)` before a piece of work,
  `Lease::idle()` when waiting). A task stuck in its work stops the feeding
  and the watch resets instead of hanging. The link task announces a budget
  for each request and is registered as preempting: only while it holds the
  CPU in a synchronous section (handling a request, a slot erase of up to
  about 30 s, the CONFIRM check) the other tasks' deadlines are judged at
  the start of the section (one already passed stays passed), and afterwards
  they move later by that section's length.
  Time it spends awaiting (sending the reply, waiting for input) excuses
  nothing. ENTER_ROM stops the watchdogs before its reset (see above).
- Both receivers drop a partial frame after 20 ms or more without a byte and
  look for the next SOF. The bytes of one read share its completion time,
  and after a synchronous section of 20 ms or more any partial frame is
  dropped, since the FIFO may have collected bytes with gaps the read cannot
  see. Residual limit: a whole frame that arrived entirely during such a
  section is accepted even if its own bytes had gaps.

## Build and test

Build-time identity: `DAGON_PUBKEY` (path to the release public key file from
`dagon key gen`, or its 64 hex digits) and `DAGON_TARGET_TAG` (the topology
node tag; overrides the board's default). Without `DAGON_PUBKEY` the build fails, unless
`DAGON_ALLOW_TEST_KEY=1` is set: then the public RFC 8032 test key is built
in (TEST KEY, any image signed with its published secret is accepted) and
the build prints a warning. Use that only for test builds.

SET_PENDING while the running slot is on trial answers E_STATE. To go back
from a trial, REBOOT without CONFIRM: the 2nd stage rolls back.

```sh
# from this directory (espup toolchain)
cargo build --release                       # the library for Xtensa
# receiver, liveness, trial watchdog, ROM entry and factory flow on the host
# (test builds: the host tests sign with their own keys)
DAGON_ALLOW_TEST_KEY=1 cargo +1.95.0 test --lib --target x86_64-pc-windows-msvc
```

Features: `conform` answers CONF_RUN (CT-01/02/03/07/08) in front of the
agent, using the first erase unit of the OTA slot that is neither running
nor the fallback as scratch; `panic-reset` (default) resets on panic.

A board package's README covers its build, first install and
conformance runs (`targets/boards/m5stopwatch/README.md`).
