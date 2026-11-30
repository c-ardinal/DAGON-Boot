# dagon-mcu-stm32f401re

DAGON for STM32F401RE firmware: the flash layout and linker map, the boot
core, clocks, the flash port, the liveness-gated IWDG, the kind S slot
store, and the DAGON link as an I2C target with the mailbox (the coordinator reaches
the node over I2C). Topology MCU id `stm32f401re`, flash map
`f401-default`.

Board-specific values (the link's I2C peripheral, pins and address, flash
size, LEDs and displays) live in a board package that implements two
traits: [`BoardCore`] (`../common/src/hooks.rs`: board id, flash size,
bring-up, extension), which every MCU package shares, and [`BoardDef`]
(`src/node.rs`: the DAGON link and the peripheral split), for example
`../../boards/nucleo-f401re`. A board without a package needs only its own
`BoardCore` and `BoardDef`.

## A minimal app

`Cargo.toml` (paths, or git dependencies on a release tag):

```toml
[features]
slot-b = ["dagon-board-nucleo-f401re/slot-b"]

[dependencies]
dagon-board-nucleo-f401re = { path = ".../targets/boards/nucleo-f401re" }
dagon-mcu-stm32f401re = { path = ".../targets/mcu/stm32f401re", features = ["node"] }
embassy-stm32 = { version = "0.6.0", features = ["stm32f401re", "time-driver-any"] }
embassy-executor = { version = "0.10", features = ["platform-cortex-m", "executor-thread"] }
embassy-time = "0.5"
cortex-m = { version = "0.7", features = ["critical-section-single-core"] }
cortex-m-rt = "0.7"
defmt-rtt = "1"
panic-probe = "1"
```

`.cargo/config.toml`:

```toml
[build]
target = "thumbv7em-none-eabihf"

[target.thumbv7em-none-eabihf]
rustflags = ["-C", "link-arg=--nmagic", "-C", "link-arg=-Tlink.x", "-C", "link-arg=-Tdefmt.x"]
```

`src/main.rs` (no build.rs: the memory map comes from this package; this
is what `dagon new` generates, see `../../boards/nucleo-f401re/template`):

```rust
#![no_std]
#![no_main]

mod app;
mod wiring;

use dagon_board_nucleo_f401re::{self as board, Board, BoardDef};
use dagon_mcu_stm32f401re::clock::Setup;
use dagon_mcu_stm32f401re::links::{self, Kind};
use dagon_mcu_stm32f401re::node;
use dagon_mcu_stm32f401re::watchdog::{now_ms, Guard, Trial};
use embassy_executor::Spawner;
use {defmt_rtt as _, panic_probe as _};

// DAGON's link is guard task 0, app.rs's tasks follow. Unconfirmed images
// never feed: they reset after the boot core's trial period unless the
// node nearer the PC confirmed them.
// The hops, as dagon gen writes them from the 構成.
const UPLINK: Kind = Kind::I2c;
const DOWNLINKS: &[Kind] = &[];
const _: () = links::require_uplink(UPLINK);
const _: () = links::require_downlinks(DOWNLINKS);

// The clock the definitions choose for an app on the board (the MCU's
// [[app.clock]] for the board's [clock]; dagon gen writes a node's into its
// wiring.rs).
const CLOCK: Setup = dagon_mcu_stm32f401re::clock_setup!(board::def::app_clock);

const TASKS: usize = node::APP_TASKS + app::TASKS;
static GUARD: Guard<TASKS> = Guard::new(node::levels::<TASKS>(), Trial::NeverFeed, now_ms);

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    let (dagon, io) = Board::split(embassy_stm32::init(CLOCK.hal_config()));
    let tag = dagon_mcu_stm32f401re::target_tag!();
    // The node's I2C address from the 構成 (dagon gen writes it into
    // wiring.rs), else the board's [default_link] addr.
    board::start(spawner, dagon, &GUARD, tag, app::dagon(), UPLINK, wiring::LINK_ADDR).ok();
    app::start(spawner, io, &GUARD, node::APP_TASKS);
}
```

`src/app.rs` holds `TASKS`, `self_check()`, `dagon()` (the `node::App` the
start takes: the self-check, the app's extensions, who confirms) and
`start()`, which spawns the
app's tasks, each with a `Lease` (`lease.busy(budget_ms)` before a piece of
work, `lease.idle()` when waiting).

`board::start` (`node::start` for this board) opens the slot store (it
fails if the state log is unreadable), takes over the IWDG with the boot
core's period, opens the board's I2C target, spawns the serving task (guard
task `node::DAGON_TASK`, 0, `Preempting`) on DAGON's high-priority executor
(`exec`, an interrupt executor on the unused USART6 vector at P6) and the
feeder on `spawner`. The app's tasks run in thread mode below it, so the
node nearer the PC is answered whatever they do. The node's tag comes from
`DAGON_TARGET_TAG` in `.cargo/config.toml`
(`DAGON_TARGET_TAG = { value = "my-node", force = true }` under `[env]`);
the `App` gives the self-check (whether a version on trial may be
confirmed), the app's extensions (`exts`: they observe every `app.*` event
and answer the decision points, after the board package in the chain) and
`confirm` (`Confirm::Own`: the start confirms a trial itself before the
link serves). The board's `BoardCore::bring_up_port` runs before the link
serves (`app.bring_up`); a board without one emits nothing. `start`
returns the node's events (`AppEvents`) for display and log tasks. An app
that keeps `embassy_stm32::Peripherals` itself passes `dagon_pins!(p)`
instead of splitting. Build with `DAGON_PUBKEY` set (below);
`--features slot-b` links the same app for slot B. The agent is the
start's and its serving task's only: no public function hands it out, so
application code reaches DAGON through `AppEvents`, its extensions and
`Confirm`. The board definition's `BoardCore::extension` is the board
package's place in the chain (after the publisher, before the app's
extensions). A REBOOT reply
is followed by the delay the app's `allow_reboot_now` asked for, the
serving task idle under the guard, then the reset.

## Links

Every hop carries whole DAGON frames through one interface,
`dagon_mcu_common::link::Link`; the serve loops are generic over it. The
kinds this package offers (`links::LINK_KINDS`):

| Kind | Up | Down |
|---|---|---|
| `usb-cdc` | NotYet | No |
| `uart` | NotYet | No |
| `i2c` | Yes | No |
| `ble` | NotYet | No |
| `wifi-tcp` | NotYet | No |
| `ethernet` | NotYet | No |
| `can` | NotYet | No |

- Up `i2c`: the I2C target with the DAGON mailbox (`links::I2c`); the board
  package names the peripheral, pins and address (`uplink_i2c()`).

### Generator contract

The kind names are exactly the 構成's: `usb-cdc`, `uart`, `i2c`, `ble`,
`wifi-tcp`, `ethernet`, `can`. In a project template:

- `{{uplink}}` renders to one Rust path naming the node's uplink kind:
  `dagon_mcu_stm32f401re::links::Kind::<Variant>`;
- `{{downlinks}}` renders to the downlink kinds, comma-separated (empty
  for a node without downlinks): `dagon_mcu_stm32f401re::links::Kind::<Variant>, ...`.

Variants by name: `usb-cdc` `UsbCdc`, `uart` `Uart`, `i2c` `I2c`, `ble`
`Ble`, `wifi-tcp` `WifiTcp`, `ethernet` `Ethernet`, `can` `Can`. The
template checks them at compile time; a kind this package does not offer
in that direction stops the build with a message naming the hop, e.g.
`uplink ble: not available yet on stm32f401re`:

```rust
use dagon_mcu_stm32f401re::links::{self, Kind};

#[rustfmt::skip]
const UPLINK: Kind = {{uplink}};
#[rustfmt::skip]
const DOWNLINKS: &[Kind] = &[{{downlinks}}];
const _: () = links::require_uplink(UPLINK);
const _: () = links::require_downlinks(DOWNLINKS);
```

The board package's `start` takes `UPLINK` (this node has no downlinks) and
builds the link on the board's pins; link types are constructed as
`dagon_mcu_stm32f401re::links::<Kind>::new(..)`.

## Features

| Feature | Adds |
|---|---|
| (none) | layout, slot store, mailbox, `clock` (the clock setup a boot loader or an app runs on, from the definitions) (host-testable) |
| `hal` | `flash`, `watchdog`, the embassy-stm32 configuration of a `clock::Setup`; `PUBKEY` / `TEST_KEY` (the boot core stops here) |
| `node` (default) | `node` (board definition, start-up, serving loop) and `exec` (binds USART6's vector); logs through defmt |
| `conform` | the conformance build's CONF_RUN in front of the agent |
| `slot-b` | link the app for APP slot B (the boot core for boot core slot B) |
| `image-stage0`, `image-bootcore` | link the boot images instead of an app |

## Flash layout (the built-in definition; needs 512 KiB)

These are the built-in definition's slots. A project's definition may
move them or give the boot core one slot; the app keeps two here,
since only the app writes the app on this MCU (`[writers]`).

The board's flash size is check-only: a board with less fails to build.

| Address | Size | Content |
|---|---|---|
| 0x08000000 | 16 KiB | stage0 |
| 0x08004000 | 2 x 16 KiB | state log faces A/B (app and boot core records) |
| 0x0800C000 | 16 KiB | conformance scratch |
| 0x08010000 | 64 KiB | boot core slot A: 512-byte header, body at 0x08010200 |
| 0x08020000 | 128 KiB | app slot A: 512-byte header, body at 0x08020200 |
| 0x08040000 | 128 KiB | app slot B: 512-byte header, body at 0x08040200 |
| 0x08060000 | 128 KiB | boot core slot B: 512-byte header, body at 0x08060200 |

The table is the definition's (a test in `targets/mcu/build` writes it).
Stage0 (`stage0/`) is never updated: the reset vector is in it. The boot
core is built from `bootcore/`.

Stage0 starts the boot core: the pending one (written by the running app's
agent from a release) on trial, up to 3 starts counted in the RTC backup
registers BKP0R/BKP1R, else the confirmed one. The new core confirms
itself once it can start a verified app; one that cannot is reset and,
after its starts run out, the old core runs again and records the
rollback. Stage0 starts a core only as a record names it: never a core no record
names, nor a pending one whose starts ran out. When no core may start
(with one boot core slot, a new core cut by a power loss or one that
failed its trial), stage0 starts the app of the state log's confirmed
APP record after checking it as the boot core would (signature, kind,
MCU, target tag, slot, load range, body digest, entry point inside the
body); that app writes the boot core again. With one boot core slot the
app's agent refuses a boot core transfer while the app is on trial.
Stage0 halts only when there is no such app. The boot core tries a pending APP slot up to 3 times (signature
+ SHA-256, BOOT_ATTEMPT before each start, 4 s watchdog) and then rolls
back; otherwise it starts the confirmed slot (8 s watchdog). The boot core
and the app run on the clock the definitions choose for the node: the
MCU's `[[bootcore.clock]]` and `[[app.clock]]` setups for its board's
`[clock]`, the HSI through the PLL to 84 MHz without one
(`clock::Setup::hal_config`). The ROM loader's full rewrite (the last
resort) writes stage0, boot core A, the state log and APP-A.

## Boot images

Built for one node of a project, after `dagon gen`:

```sh
export DAGON_PUBKEY=/path/outside/the/repo/dagon-signing.pub
(cd targets/mcu/stm32f401re/stage0 && DAGON_BOOT_CRATE=<project>/boot/<node> cargo build --release)
(cd <project>/boot/<node> && cargo build --release)
```

`--features slot-b` links the boot core for boot core slot B; a release
carries one for each boot core slot the node's MCU definition gives.

`dagon gen` writes the node's boot crate into `boot/<node>/` of the
project from `bootcore/template/`: it links `bootcore` (a library) with
the node's boot extensions (`nodes/<node>/dagon/boot_wiring.rs`, each
declared trusted in dagon.toml, see site/src/content/docs/reference/extension-manifest.md) and sets
`DAGON_BOOT_CRATE` (that folder) and `DAGON_TARGET_TAG` (the node's tag)
for its build. It accepts only app images tagged with the node's tag.
With nothing startable it serves recovery mode on the node's DAGON I2C
bus; a node without that bus shows the halt pattern on the boot LED of
its board instead (`[boot] led` and `halt`; a node without a board has
none).
Builds without `DAGON_BOOT_CRATE` fail, and a boot crate that links
anything else than DAGON's packages and its trusted extensions with the
source hash dagon.toml declares does not build. The boot core must fit
boot core slot A's 65,024-byte body: the boot extensions share that
budget with it.

The addresses and lengths every image links for (slots, logs, stage0)
and the watchdog and trial values come from the node's MCU definition in
that folder, `mcu.toml`, which `dagon gen` writes with the project's
overrides applied (the app's `.cargo/config.toml` names the same folder),
so a project that moves its slots gets matching firmware without a code
edit. `DAGON_BOOT_CRATE` is an absolute path; an `mcu.toml` of another MCU
or another definition format is refused, and a build without the variable
uses this package's `dagon-mcu.toml`.


## Keys

`DAGON_PUBKEY` is the public key file of `dagon key gen` (or its 64 hex
digits) and is embedded at build time. Unset, the build fails, unless
`DAGON_ALLOW_TEST_KEY=1` asks for the public RFC 8032 test key
(`TEST_KEY` is then true; apps should show it).

## Tests

```sh
cargo test --no-default-features --target <host triple>
```

[`BoardCore`]: ../common/src/hooks.rs
[`BoardDef`]: src/node.rs
