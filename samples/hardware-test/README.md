# Sample hardware test

Drives the sample through the `dagon` CLI and checks every node after
each step. This tests DAGON together with the sample apps on this one setup
configuration; it is a sample, not part of DAGON. Python 3.11+ standard
library only; Windows (the coordinator identity check uses PowerShell).

The setup: a Waveshare RP2040-Touch-LCD-1.28 on USB (`hub`), NUCLEO-F401RE
+ X-NUCLEO-53L0A1 on I2C 0x42 (`seg`), M5StopWatch on UART (`watch`), all
connected; a DAGON project for it (`topology.yaml` as
`topology/sample.yaml`, `dagon.toml` with `[build.hub]`, `[build.seg]`,
`[build.watch]`).

## Files

- `hwt.py`: the runner (`sync`, `run`, `selftest`).
- `hwt.toml`: the setup's data (`[setup]`: nodes, coordinator, hub USB id,
  self-check switch name, settle timing, which sample feeds which node) and
  the scenarios, in order.
- `hwt-one-slot.toml`: a second setup, hub and seg with one app slot
  each (see One app slot).
- `hwt-esp-stage0.toml`: the watch on DAGON's stage0 port with the hub
  (see ESP32-S3 on the stage0 port).
- `deploy-plan.txt`: the plan `dagon deploy` prints before it asks, as the
  CLI printed it (two nodes on 2.0.7, the package path shown as
  `<release>`); `selftest` checks the plan reader against it. DAGON's own
  test of that plan is `the_plan_names_the_package_and_each_node_s_old_and_new_version`
  (`cargo test -p dagon-cli -- the_plan_names --nocapture` prints it).
- `hwt-fan.toml`: a setup of more than three nodes, every child linked
  to the coordinator (see More than three nodes).
- `measure.py`: the measurements the firmware has a measuring build for
  (see Measurements); `test_measure.py` its tests without hardware.
- `esp_stage0.py`: the ESP32-S3 stage0 run (see ESP32-S3 stage0 run);
  `test_esp_stage0.py` its tests without hardware.
- `usb_seen.py`: whether a USB device comes back after each restart
  without replugging (see USB re-attach of the ESP32-S3);
  `test_usb_seen.py` its tests without hardware.
- `test_hwt.py`: runs `hwt.py selftest` under unittest (CI runs it).

## Usage

```sh
# 1. once per code change: refresh the node crates from this repo's samples
#    (seg = samples/f401-app, watch = samples/esp32s3-app, paths to this
#    repo), give the coordinator app the self-check switch, dagon gen hub.
#    Point [dagon] path in the project's dagon.toml at this repo first.
python samples/hardware-test/hwt.py sync --project <project> --repo <this repo> --dagon <dagon.exe>
#    the coordinator on the LCD sample too (it draws the round LCD; its
#    no-confirm feature is the self-check switch, so its app is not patched)
python samples/hardware-test/hwt.py sync ... --sample hub=rp2040-round-lcd/app

# 2. every scenario
python samples/hardware-test/hwt.py run --project <project> --dagon <dagon.exe> --key <secret key file> --port <COMn> [--out <log dir>]

# some scenarios, or resume from one (unknown or missing ids are an error)
python samples/hardware-test/hwt.py run ... --only status batch final
python samples/hardware-test/hwt.py run ... --from interrupt-seg

# with the F401 ROM recovery (erases the seg whole through its ST-LINK)
python samples/hardware-test/hwt.py run ... --erase-probe <VID:PID:serial>

# with a person beside the nodes who turns the watch off and on when asked
python samples/hardware-test/hwt.py run ... --only silent-watch --operator

# no hardware: status parsing, plan check (deploy-plan.txt), crate versions,
# --only, tampering, key cleanup, restore
python samples/hardware-test/hwt.py selftest
```

`--key` is passed to `dagon` as a path; the harness never opens it.

## Safety

- `--port` is required and passed to every CLI call that talks to the
  hub. At the start of each scenario the port must still be the same device
  (Windows PnP id with `hub_usb`, and the coordinator's MCU id).
- `dagon deploy` is never answered in advance: its plan (each node and the
  version it goes to, and the package file) is read first and must be
  exactly the step's; otherwise the harness answers `n` and fails. Its ROM
  question is answered `y` only when it names exactly the step's `rom`
  nodes.
- The one write outside the CLI is the `erase` step: only with
  `--erase-probe`, only a `[setup.erase]` node, only through that probe,
  and only when the node is confirmed and its first write's boot core and
  stage0 are on disk.
- `dagon rollback` and `apply` ask nothing; the harness checks
  what they will do before calling them (rollback: the other slot holds a
  confirmed version; apply: only the deliberately bad releases, which must
  be refused).
- The throwaway key of the foreign-key scenario is made in a temporary
  folder and deleted as soon as its release is built; only its key_id is
  recorded.
- The status of every node at the start of the run is recorded
  (`start_state` in results.json).
- On any failure (Ctrl-C included) the run stops and restores: it waits
  out trials (reads only), checks the port is still the same coordinator (if not,
  it writes nothing), then
  - applies the last release that reached every node in this run (only
    the recorded copy `known-good-v<version>.dgb`, unchanged since: its
    SHA-256 is checked) and checks every node is confirmed on it; or,
  - with no such release yet, rolls each changed node back to its start
    version with `dagon rollback` (only when its other slot holds that
    version, all checked before the first write) and checks every node is
    on its start version, confirmed.
  A failed or unverified restore (no start state could be read) exits
  with code 2 and prints the exact state.

## Output

`<out>/<yyyymmdd-hhmmss>/` (default `~/dagon-hwt/`):

- `steps.jsonl`: one record per step: time, scenario, command, exit code,
  the status of every node (version, on trial, MCU, active and confirmed
  slot, attempts, last reason, the reset cause it reports and a relay's
  reset line counts per link, each slot's state and version), the verdict;
- `NNN-<scenario>-<step>-<kind>.log`: each CLI call's full output,
  including the harness's answer to the prompt;
- `results.json`: port and hub identity, PASS / FAIL / SKIPPED per
  scenario, the restore record and the final status; under `times`, per
  node, the number of image writes the CLI timed and the longest erase,
  data and verify among them in milliseconds, each with the log it is in.
  The erase is the round trip of the request the node erases before
  answering, so it is the slot's whole erase plus one exchange over the
  links: an upper figure to hold against the erase times of the MCU
  definition (`[execution] erase_regions`, `unit_max_ms`).

Exit code: 0 all passed, 1 a scenario failed and the restore succeeded,
2 the restore failed or could not be verified.

### Request time

The verify under `times` is the round trip of XFER_END: the node's digest
over the image it wrote, plus one exchange over the links. It is the
longest request that erases nothing (SET_PENDING runs the same digest
and adds one record to the state log), and it grows with the image. The
value for the MCU definition's `[execution] request_max_ms` is that
figure for a full slot: the longest verify times the slot's capacity
(`[[slot_layout]] capacity`) divided by the length of the image written,
rounded up. It is an upper figure, as the erase is.

## Scenarios

status; batch update of all three; seg alone; watch alone; manual rollback
of each node; a failing self-check image on each MCU (the deploy fails, the
node rolls back by itself; the coordinator takes about 3.5 min); a transfer
interrupted by killing the CLI at 30 % on each node (old version keeps
running, the retry succeeds); a tampered release (plain, and with the item
CRC recomputed) and a release signed with a throwaway key (refused by
`dagon apply` before any write; every slot unchanged); A/B back and forth
three times; each boot core with a release, for seg and the coordinator (`core-seg`,
`core-hub`): raised, it goes to the idle slot and is confirmed; raised again,
back to the other slot; a failing one goes back to the confirmed slot and the
node still answers, all read from `dagon status`' versions lines; the F401
erased whole and written again through the hub's ROM path (`rom-recovery`,
only with `--erase-probe`, else SKIPPED); the F401's running boot core, then
its app, given a signature that does not verify (`spoiled-core`, only with
`--erase-probe`); the hub updating itself ten times
(`hub-x10`); the watch written ten times over its UART link (`watch-x10`);
the watch's recovery agent rewritten through its ROM serial loader over
the hub's UART link (`recover-watch`: `dagon recover` with the signed agent
the first write left in `out/provision/watch/factory.img`; the watch must
answer again on its app, confirmed, with nothing else changed; the watch
needs one first write with this DAGON before, for that file);
the watch turned off by a person when asked (`silent-watch`, only with
`--operator`): `dagon status` names it `lost` (the hub recorded an answer
from it before), an update to it stops with `watch: stopped: lost: ...` and
nothing changed on any node, and turned back on it is on the version it
ran; a final good deploy.

Test versions are 2.0.N (the format is major.minor.patch only, no
pre-release tags). A node's version is its crate's: before each deploy step
`run` sets `[package] version` in the Cargo.toml of each node it deploys
(the `[build.<id>]` package) to the step's version, and the crates keep the
last one. A crate whose version is inherited from a workspace is refused;
set it in the crate itself.

## Test switches

`no-confirm` makes the node's self-check fail: `samples/f401-app` and
`samples/esp32s3-app` (cargo feature), and the coordinator app (`sync` patches the
generated `self_check()` in the coordinator's `src/app.rs` and adds the feature).
`run` builds failing images through a copy of dagon.toml,
`dagon.hwt-fail.toml`, with `features = ["no-confirm"]` for the node.

The same feature in a boot crate makes the core fail its own check, so stage0
falls back to the confirmed core; `dagon gen` writes it into `boot/<id>/` and
the core is built with it through `boot_features = ["no-confirm"]` in the same
copy. A first write never builds a core with it. The `core` steps need boot
crates from this DAGON: run `dagon gen` first.

## Not automated

- A pending boot core whose signature does not verify, so that stage0 goes
  back to the confirmed one: nothing writes such a core through the CLI
  (`dagon apply` refuses it), and the probe cannot write it between the
  record and the reset. The choice is tested on the host
  (`dagon_core::bootcore`); on hardware, `core-seg` and `core-hub` show the
  way back from a core that fails its own check.
- The number of blinks of a halt code: on the NUCLEO-F401RE one blink
  lasts 20 ms (`[boot] halt` period 100 ms), too short to count by eye or
  through the probe. `spoiled-core` shows that the light blinks; a logic
  analyser on PA5 shows the count (7: the signature).
- Interrupting by resetting the coordinator: the CLI has no command that resets the
  coordinator on its own; the interrupt is the CLI killed mid-transfer.

## F401 ROM recovery

`dagon deploy` writes a node through its ROM loader only when the node
answers nothing: the hub drives the F401's NRST and BOOT0 and talks to the
STM32 system-memory loader over I2C (`dagon-romlink`). `rom-recovery` makes
the seg silent first: its `erase` step erases the whole flash through the
NUCLEO's ST-LINK (`probe-rs erase --chip STM32F401RETx --probe <sel>`, chip
from `[setup.erase]`). The step runs only with `--erase-probe`, the probe
selector `probe-rs list` prints, and only when the seg is confirmed and
`out/provision/seg/bootcore.img` and `stage0.bin` from its first write
exist (the ROM write needs both). After the erase, `dagon status` must show the seg
answering nothing.

The deploy step then answers the plan and the ROM question (`No answer from
seg ...`) y only when they name exactly the seg. It passes when the seg is
on the new version in slot A, confirmed, and the hub and watch unchanged.
`<nn>-rom-recovery-1-deploy-rom.json` holds, per ROM write:

- `write_ms`: from the node's first progress line to `rewritten through
  the ROM loader`;
- `stats`: the loader session's attempts, frames, longest round trip and
  elapsed time, when the CLI prints them (issue #17: `<node>: ROM loader: attempts
  <a>, frames <f>, max round trip <ms> ms, elapsed <ms> ms`); `null` when
  it does not;
- `limits`: `FRAME_TIMEOUT_MS`, `FRAME_GAP_MS` and `ATTEMPTS` read from
  `crates/dagon-romlink/src/lib.rs`. The step fails when the longest round
  trip reaches `FRAME_TIMEOUT_MS` or the attempts exceed `ATTEMPTS`.

A failure after the erase leaves the seg silent; the restore then writes
nothing and exits 2. Write the seg again with `dagon deploy seg` (ROM
loader) or `dagon flash seg` (ST-LINK).

## A boot core that does not verify

Stage0 starts a boot core only when its header's signature verifies under
the key in stage0's own flash. `spoiled-core` shows it on the seg, with the
same probe and the same conditions as `rom-recovery` (`--erase-probe`, a
confirmed seg, `bootcore.img` and `stage0.bin` of its first write):

1. `spoil` with `what = "core"` writes 512 bytes over the start of the boot
   core slot the seg runs from (`probe-rs download`, which erases that
   slot's sector first) and resets it: the header of `bootcore.img` with
   one byte of its signature flipped. Stage0 must not start that core. The
   seg still answers, on the same confirmed app in the same slot: stage0
   started the app itself.
2. `spoil` with `what = "app"` does the same to the confirmed app slot.
   Stage0 has nothing to start: the seg answers nothing, and its halt
   light (PA5, read through the probe as bit 5 of GPIOA's output register,
   40 times) is seen both on and off. `<nn>-spoiled-core-1-spoil-light.json`
   holds the levels read.
3. The ROM deploy of `rom-recovery` writes the seg whole again.

The slots and the light are `[setup.spoil.seg]` of `hwt.toml`; the selftest
compares the slots with the MCU definition. A failure after step 1 leaves a
seg that answers without a boot core that checks out: the restore writes
nothing and exits 2; write the seg again with `dagon flash seg`. After step
2 it is as after an erase.

## More than three nodes

The 構成 limit is `MAX_NODES` (32 nodes). The simulator writes all 32 in one
release (`cargo test -p dagon-host --test sim one_write_reaches_every_node_of_a_topology_at_the_limit`);
`hwt-fan.toml` is the boards' part: `seg`, `seg2` (a second NUCLEO-F401RE on
the same I2C bus at its own address), `watch` and `hub`. Add a child per
board on hand, up to seven under the coordinator, to the project's 構成,
its `[build.<id>]` packages and `[setup] nodes` / `sync`.

```sh
python samples/hardware-test/hwt.py sync --setup samples/hardware-test/hwt-fan.toml --project <fan project> --repo <this repo> --dagon <dagon.exe>
python samples/hardware-test/hwt.py run --setup samples/hardware-test/hwt-fan.toml --project <fan project> --dagon <dagon.exe> --key <key> --port <COMn>
```

The scenarios: status, a batch update of every node, the added node alone,
every child in one release, a manual rollback of each child, A/B three
times, a final good deploy. The limitations page's node count line is
generated from `hwt.toml` and `hwt-fan.toml` (`python site/scripts/gen.py`).

## The hub seen again after it updates itself

An RP2040 hub reboots by its watchdog after each update; the PC must see it
again, without replugging, for the update to reach confirm. `hub-x10`
updates the hub alone ten times; each step passes only when the hub is back
and confirmed on the new version. Run it twice: with the hub behind a USB
hub, then plugged directly into the PC.

```sh
python samples/hardware-test/hwt.py run ... --only hub-x10 --out <log dir>   # through a USB hub
python samples/hardware-test/hwt.py run ... --only hub-x10 --out <log dir>   # directly
```

Both `results.json` show `hub-x10` PASS (20 of 20 updates confirmed). Turn
off Windows' USB selective suspend for the run, so a suspended port is not
mistaken for the node's fault. If a step stays unseen, before replugging
note what USBView shows for the port, then try Device Manager's "Scan for
hardware changes", and record which one brought the hub back.

To tell where a lost reconnect comes from, the same three restarts can be
tried by hand through the USB hub on a build from before the node
re-attaches by itself (the first parent of merge 337eeaaf): a reset by the
RUN pin, and the restart after `dagon rollback --node hub`; for each, whether the
PC sees the hub again. (A REBOOT without an update has no CLI command.)

## USB re-attach of the ESP32-S3

The RP2040 drops and restores its USB pull-up when the PC does not reset
the bus after a restart (behind some USB hubs the PC otherwise never sees
it again). Whether the ESP32-S3's USB Serial/JTAG needs the same is
checked here: its app has the same re-attach behind the feature
`usb-reattach` (targets/mcu/esp32s3/src/usb_reattach.rs), off by default.

1. Plug the watch's USB into a USB hub on the PC (the link to the hub
   stays the UART). Turn off Windows' USB selective suspend.
2. With the app built without the feature, run ten restarts and keep the
   log:

   ```sh
   python samples/hardware-test/usb_seen.py --vid 303a --pid 1001 --rounds 10 \
       --restart "<dagon> rollback --node watch --config <dir>/dagon.toml" --out <log dir>
   ```

   `dagon rollback --node watch` switches the watch to its other app slot and
   restarts it, so both slots must hold a version (after `batch`, for
   example). Each round waits for the command to exit before the next one
   starts (at most 120 s), and a round whose command fails counts as a
   failed round, with the exit code in the JSON (`command`). Without
   `--restart` each round waits for a restart by hand (the power button).
3. Repeat with the watch plugged straight into the PC.
4. If a round fails behind the hub (the port stays away), build the watch
   with `--features usb-reattach` (samples/esp32s3-app forwards it), write
   it, and repeat step 2.

The result for each run is the summary line (`10 of 10 restarts passed
(N came back, M stayed present), longest absence N s`) and the JSON in the
log folder. A round where the port stayed present (the PC never lost the
device, `stayed` in the JSON) passes when the restart command succeeded:
there was no re-enumeration to come back from. By hand it fails, as nothing
shows the restart happened. All rounds passing
without the feature: the ESP32-S3 does not need it. A failure without it
and none with it: the feature becomes the default.

## One app slot

A node whose MCU definition gives the app one slot cannot have its app
write the slot it runs from: the host asks the app to hand over (REBOOT
mode 1), the boot core starts in update mode, writes the slot and sets it
pending, and the new app is tried and confirmed as usual. In the simulator
`cargo test -p dagon-host --test sim hand_over` checks this, a power cut
at every flash step included; `hwt-one-slot.toml` checks it on the boards.

Setup: a copy of the project whose `dagon.toml` leaves app slot B out on
both MCUs, then `dagon gen` and a first write of every node (their flash
layout changes). The `[build.<id>]` tables may keep the `slot_b_feature`
they were written with: `dagon build` reads from the MCU definition (the
override applied) that the app has one slot, builds slot A alone and says
the feature is left unused:

```toml
[[mcu_override.rp2040.slot]]
image = "app"
binding = "b"
dagon-remove = true
[[mcu_override.rp2040.slot_layout]]
target = "app"
slot = "b"
dagon-remove = true
[[mcu_override.stm32f401re.slot]]
image = "app"
binding = "b"
dagon-remove = true
[[mcu_override.stm32f401re.slot_layout]]
target = "app"
slot = "b"
dagon-remove = true
```

```sh
python samples/hardware-test/hwt.py run --setup samples/hardware-test/hwt-one-slot.toml --project <one-slot project> --dagon <dagon.exe> --key <key> --port <COMn>
```

Each deploy passes when the node is confirmed on the new version in the
same slot (`active` unchanged). The hub re-enumerates twice per update
(into its boot core, then into the new app). Restoring after a failure
uses the last release every node took; there is no other slot to roll
back to.

## ESP32-S3 on the stage0 port

The watch runs DAGON's stage0 in place of the ESP-IDF 2nd stage: stage0 at
flash 0x0 checks and starts the boot core (in `factory`) and the app, and
rolls a failed trial back to the confirmed app with no otadata.
`hwt-esp-stage0.toml` checks an update, a manual rollback, a self-check
that fails, an interrupted transfer and three writes in a row on that port.

Setup: a copy of the project whose `dagon.toml` picks the port profile of
the ESP32-S3 definition and builds the watch's app for it, then `dagon gen`
and `dagon flash watch` (stage0, the partition table, the boot core, app
slot A, their headers and both state logs; the dagon partition is erased
first):

```toml
[mcu_override.esp32s3]
port = "self-boot"

[build.watch]
# as in the project, with the app on stage0's port
features = ["stage0"]
```

The topology's watch says `port: self-boot`, and its `recovery` tiers
leave out `rom-coop` (the factory agent's tier, on the vendor-stage2 port
only).

```sh
python samples/hardware-test/hwt.py run --setup samples/hardware-test/hwt-esp-stage0.toml --project <stage0 project> --dagon <dagon.exe> --key <key> --port <COMn>
```

The records of the `status` scenario show the watch's reset cause (the
boot core passes it to the app). To go back to the ESP-IDF 2nd stage,
`dagon flash watch` from the project without the override.

## The factory header with the dagon partition erased

Not in `run` (it needs espflash on the watch's own USB port). The first
write keeps a copy of the recovery agent's signed header at the end of the
factory partition (0x10F000), so that `dagon status` still names the agent
when the `dagon` partition is lost.

1. Write the watch once with this DAGON (`dagon flash watch`) and let it
   settle, confirmed.
2. Erase the `dagon` partition (0x710000, 64 KiB) through the watch's USB:

   ```sh
   espflash erase-region 0x710000 0x10000 --port <watch COMn>
   ```

3. Reset the watch (power button) and run `dagon status --port <hub COMn>`.
   The watch's line shows `F:` with the agent's version, not `F:Empty`.
4. Write the watch again (`dagon flash watch`) to put it back.

A missing `F:` version (with the copy written) is a failure of the copy; a
copy that espflash wrote differently from `save-image` hides it without a
wrong version (the body's SHA-256 is checked first).

## The UART link at another bit rate

The link's bit rate is the project's: `baud` on the watch's link in the
project's topology file (115200 when left out; the MCU definitions' `bauds`
list what each end runs, 230400 on both). The harness reads no bit rate, so
the same scenarios test it:

1. set `baud: 230400` on the watch's link, run `dagon gen`, and write the
   hub and the watch again the way the setup was first written: each end
   runs the link at the bit rate it was built with, so both must change
   before the first scenario;
2. `hwt.py run ... --only status batch watch-alone interrupt-watch watch-x10 final`;
3. keep the log folder as the record, with the bit rate in its name
   (`--out <dir>-230400`).

`watch-x10` writes the watch ten times in a row; a write that fails once in
several shows there (`results.json` names the failing step, its log holds
the CLI's whole output).

## Measurements

`measure.py` takes the values the firmware has a measuring build for. It
writes the node with that build through `dagon flash` (its plan and
question come up as usual), reads the value, checks it against its limit,
then writes the node's normal build back through `dagon flash` again. The
node is erased by both writes: it comes back on its first-install state, so
run `hwt.py` after measuring, not in between.

```sh
# stage0's signature check of the boot core (each built-in MCU with a stage0)
python samples/hardware-test/measure.py stage0-verify --project <project> --dagon <dagon.exe> --node seg --key <secret key file> [--probe <sel>]
python samples/hardware-test/measure.py stage0-verify --project <project> --dagon <dagon.exe> --node hub --key <secret key file> --drive <UF2 drive>
python samples/hardware-test/measure.py stage0-verify ... --node hub --drive <UF2 drive> --probe <sel> --chip RP2040

# each boot core's listen window and its boot decision
python samples/hardware-test/measure.py listen-time --project <project> --dagon <dagon.exe> --node seg --key <secret key file> [--probe <sel>]
python samples/hardware-test/measure.py decide-time --project <project> --dagon <dagon.exe> --node seg --key <secret key file> [--probe <sel>]
python samples/hardware-test/measure.py listen-time ... --node hub --drive <UF2 drive>
python samples/hardware-test/measure.py decide-time ... --node hub --drive <UF2 drive> [--probe <sel> --chip RP2040]

# the longest time DAGON's own code masks interrupts (a probe reads it)
python samples/hardware-test/measure.py masked-time --project <project> --dagon <dagon.exe> --node seg --key <secret key file> [--probe <sel>]
python samples/hardware-test/measure.py masked-time ... --node hub --drive <UF2 drive>

# what one flash erase costs: its time, the watchdog margin, the link's recovery
python samples/hardware-test/measure.py erase-time --project <project> --dagon <dagon.exe> --node seg --key <secret key file> [--probe <sel>]
python samples/hardware-test/measure.py erase-time ... --node hub --drive <UF2 drive>
python samples/hardware-test/measure.py erase-time ... --node watch --probe <sel> --chip esp32s3 --port <COMn>

# the execution model's budgets per MCU from the records of those runs
python samples/hardware-test/measure.py budgets ~/dagon-measure

# the time the image checks of a boot take, per node
python samples/hardware-test/measure.py boot-time ~/dagon-measure

# a run stopped before it put a Cargo.toml back
python samples/hardware-test/measure.py restore --project <project>

# a Cortex-M node a debug session left halted (vector catch in DEMCR)
python samples/hardware-test/measure.py release --chip STM32F401RETx [--probe <sel>]

# no hardware
python samples/hardware-test/measure.py selftest
```

- `stage0-verify`: stage0 with `verify-time` times its check of the boot
  core and starts no core. Through a debug probe (the node's writer is
  probe-rs, or `--probe` with `--chip`, e.g. `--chip RP2040`, on a UF2
  node: the write still goes to `--drive`, the probe only reads) it reads
  `DAGON_VERIFY_CYCLES` and
  `DAGON_VERIFY_COUNT` and gives the seconds at the clock the build chose
  (`clock.rs` of the build). Without one it asks for the blink code on the
  board's diagnostic output: the fast blinks between two dark pauses, in
  tenths of a second, rounded up. The project must build from a DAGON clone
  (`[dagon] path`): the feature goes into that clone's stage0 Cargo.toml.
- `boot-time`: no hardware. From the records of `stage0-verify` and
  `decide-time` runs, each node's longest stage0 check of its boot core
  and longest boot decision, and their sum: the node's boot check time.
  Every boot checks the image it starts by its signature (V2); the
  design's first target of 100 ms for a boot of a confirmed slot cannot be
  kept even by the SHA-256 alone (V1: the verify step of a write takes
  0.7 s to 1.3 s on the boards), so V2 stays and each node's measured sum
  is its target. A blink code counts as its upper bound. The sum uses the
  unrounded values (stage0's cycles over its clock where the record has
  them); the table shows the values to 0.01 ms. A node that lacks either
  record has no sum.
- `listen-time`: the boot core with `listen-time` keeps the microseconds
  from its start to the end of the listen window in `DAGON_LISTEN_US` and
  stays there. PASS when it is at most the node's `listen_window_ms` + 10 ms
  (`boot/<id>/mcu.toml`, 50 when left out).
- `decide-time`: the boot core with `decide-time` keeps the microseconds
  its boot decision took, the signature check of the app it starts
  included, in `DAGON_DECIDE_US` and stays there: the time the boot core's
  check adds to every boot. It has no limit of its own (the check feeds the
  watchdog); PASS when a decision was taken, with the seconds recorded.
- Both boot core measurements read the value through a debug probe (on a
  UF2 node `--probe` with `--chip`). Without one, an RP2040 boot core
  blinks it on the light its board names in `[boot] led` (on the Waveshare
  RP2040-Touch-LCD-1.28 that is the display backlight, GPIO25, not a
  separate LED; a board without `[boot] led` shows nothing and is read
  only by a probe): the milliseconds,
  rounded up, one blink group per decimal digit, most significant first,
  ten blinks for a 0, groups apart by a short dark gap and the whole
  number repeated after a long dark pause. The script asks for the counts
  in order (`5 2` is 52 ms). Their feature goes into the default line of
  the node's boot crate (`boot/<id>/Cargo.toml`), which declares
  `listen-time` and `decide-time` itself: such a line keeps the boot
  crate's checked dependency graph (`graph.stamp`), as the check covered
  every feature. A boot crate written before it declared them is refused
  before any write: run `dagon gen` first. They wait out stage0's check
  first, which takes seconds on an RP2040 without a crystal.

- `masked-time`: the node's app (dagon.toml `[build.<id>] package`) with
  its MCU package's `masked-time` times every critical section of DAGON's
  watchdog guard and of the push into the ring of recent events, the two
  places DAGON's own code masks interrupts (an ESP32-S3 has no guard, so
  only the push), and
  keeps the longest in `DAGON_MASKED_MAX_US` (the number timed in
  `DAGON_MASKED_COUNT`). Once the node runs, the script asks you to talk
  to it for a while without writing it (`dagon status` a few times), then
  reads both by probe. Without one, an RP2040 app blinks the microseconds
  on its board's diagnostic LED 180 s after it starts (the display
  backlight on the Waveshare hub; the groups the boot core
  measurements blink, the app still running) and the script asks for
  the counts. An ESP32-S3 app blinks nothing: read it with `--probe` and
  `--chip esp32s3` over the chip's built-in USB JTAG (the USB connector
  the node's usb-cdc link uses), and name the serial port the node is
  written through with `--port` (without a terminal `dagon flash` chooses
  none among several). The firmware times the work inside each section, not the
  masking around it, so the value to write is the worst plus a margin:
  twice the worst, at least 10 us more. PASS when a section was timed and
  that value is at most 1000 us; the record gives the
  `[execution] masked_max_us` line for the MCU definition.

- `erase-time`: the node's app with its MCU package's `erase-time` times
  every flash erase operation (one erase unit) and keeps, for the
  budgets of the execution model (lifecycle-events 11.3):
  `DAGON_ERASE_MAX_US`, the longest erase, with `DAGON_ERASE_COUNT` the
  operations timed; `DAGON_ERASE_LOST_MAX_US`, the most the app's
  `embassy-time` clock fell behind over one erase (the F401 times on its
  cycle counter, which counts through the flash stall, so this is the
  timer's continuation; the RP2040 and ESP32-S3 time on the timer itself,
  0); `DAGON_FEED_GAP_MAX_MS`, the longest time between two feeds of the
  hardware watchdog; and `DAGON_RECOVER_MAX_MS`, the longest time from the
  end of an erase to the reply after it having left (the parent's retry
  answered). Once the node runs confirmed (`dagon status`), start writing
  an image to it from another terminal (`dagon deploy` or the usual write)
  and stop that write with Ctrl-C once it shows the node's transfer: the
  erase is done by then, and a write that finishes restarts the node,
  which loses the records. Then press Enter for the probe read. Without a
  probe, an RP2040 app blinks seven values on its diagnostic LED 30 s after
  the last erase, each after a dark pause (6 s before the first, 2 s
  before the others): the longest erase in ms, the clock lost in ms, the
  longest feed gap, the recovery, and the three bytes of the flash chip's
  JEDEC ID (maker, memory type, capacity; `DAGON_FLASH_JEDEC`); the script
  asks for the groups of each and records the ID as `flash_jedec` (for
  example `EF4018`, a Winbond W25Q128JV) with the capacity it names
  (`flash_capacity_bytes`). That ID names the board's flash part, whose
  datasheet tSE (sector erase, maximum) is the `unit_max_ms` to write in
  the board's `[flash]`. An ESP32-S3 is read with `--probe` and `--chip esp32s3` as for
  `masked-time`. PASS when an erase was timed, the longest is at most the
  definition's `unit_max_ms` (the board's `[flash] erase_regions` over the
  MCU's, `boot/<id>/board.toml` and `mcu.toml`), the watchdog's confirmed
  period less the longest feed gap (recorded with the clock the erases
  between the two feeds lost added back) leaves a
  margin, and a reply followed an erase. The record gives the margin, the
  recovery and `clock_continues`; for an `unit_max_ms` marked
  `unverified` it is the evidence for the value, which is stated as
  checked only with the part's datasheet.

- `budgets`: reads every `result.json` under the folders given and prints
  one row per MCU from the PASS runs of `masked-time` and `erase-time`:
  the worst of each value over the nodes and runs, the `masked_max_us`
  line, the watchdog margin left at the confirmed period, and the period
  the board needs (twice the longest feed gap, and at least twice the
  slowest erase unit, as the definition check requires).

The feature is named in the package's `default` features for the one
write; the file is put back byte for byte afterwards, also on a failure or
Ctrl-C (`Cargo.toml.measure-backup` holds the original until then).
A measurement that fails part way still writes the normal build back.
Records go to `<out>/<yyyymmdd-hhmmss>/` (default `~/dagon-measure/`):
`steps.json` (each command, the ELF and the symbol addresses, the words
read) and `result.json` (the value, its limit, PASS / FAIL, whether the
normal build went back). Exit code: 0 PASS, 1 FAIL with the normal build
back, 2 the normal build could not be written back.

After a run on a Cortex-M chip (`--chip` or a probe-rs writer) the core is
let go through the probe whatever the result: no vector catch (DEMCR 0)
and debug off (DHCSR). A debug session stopped by force (a `probe-rs
attach` killed by a timeout) was seen to leave the catch on reset and the
core halted, so the node answered nothing after its next reset (issue
#161); `measure.py release` does the same by hand, then `probe-rs reset`
restarts the node.

## ESP32-S3 stage0 run

DAGON's own ESP32-S3 stage0 (`targets/mcu/esp32s3/stage0`) boots in
Espressif's QEMU in CI; its layout (`stage0/src/layout.rs`) was checked
by this run on the M5StopWatch: the real CPU clock while stage0 runs, the
RTC slow clock's rate, the time of the signature check and of the body
hash, where the ROM's text output appears, and which RTC STORE registers
and which RTC slow memory an app leaves alone (the place of the retained
cell).
`esp_stage0.py` runs stage0's measuring build (feature `measure`) on the
M5StopWatch with the test boot core and app of the emulator test, which
write what stage0 recorded on the ROM's text output.

```sh
# once: stage0's measuring build, the test images and the flash images
# (needs the esp toolchain, as for the node's own firmware); with
# --app-image, your app as an ESP app image (espflash save-image) as well
python samples/hardware-test/esp_stage0.py prepare [--app-image <file>]
# the run: backup, each image, the backup written back
python samples/hardware-test/esp_stage0.py run --port <COMn> [--manual-reset]
# after a stopped run: the backup written back
python samples/hardware-test/esp_stage0.py restore --port <COMn>
# no hardware
python samples/hardware-test/esp_stage0.py selftest
```

It needs `espflash` and pyserial (`pip install pyserial`). The node is
connected by its USB connector alone; nothing else is wired.

- First the whole flash is read into `backup.bin` (`espflash read-flash`,
  the size `espflash board-info` gives); an existing backup is kept, so a
  second run never backs up the test images.
- Each image is written raw from 0x0 (`espflash write-bin`): `good` (the
  test boot core asks for the test app, which starts), `bad-signature`
  (the app's signature broken: stage0 refuses it and the boot core stays
  in recovery mode) and, with `--app-image`, `own-app` (your app in APP
  slot A, signed with the test key). After each write the node is reset
  through the USB Serial/JTAG lines (with `--manual-reset` you press the
  board's reset when asked) and its output is read for 8 s. `good` and
  `own-app` are started twice: the second start's record shows what the
  first left (the STORE registers, the RTC slow memory changed below the
  record), and with `own-app` your app runs 20 s before that reset. Your
  app runs under the confirmed watchdog period (4 s): an app that does not
  feed the RTC watchdog is reset after it.
- At the end the backup is written back, also on a failure or Ctrl-C.
- `prepare` and `run` refuse images whose test app enters outside IRAM
  (an image from an old test app build): the emulator models no cache, so
  such an app runs there, but on the board its first instruction comes
  through an instruction cache nothing has set up yet (#162). `run`
  checks before it writes anything and records the entry point in
  `result.json` (`app_entry`).

PASS when stage0 is at most 30 KiB, the test app starts with its start
within the trial watchdog period (4 s) and the app with a broken
signature is refused. Records go to `<out>/<yyyymmdd-hhmmss>/` (default
`~/dagon-measure/esp-stage0/`): each start's output (`good.txt`,
`good-2.txt`, ...) and `result.json` (each record with the CPU clock and
the RTC slow clock against the 16 MHz system timer, the times of the
checks, the hash time of a full 3 MiB slot at the measured rate, the STORE
registers in use, and the verdict). No output at all is a result too: the
ROM then writes on UART0 only (GPIO43 TX, GPIO44 RX), which needs a
USB-serial adapter. Exit code: 0 PASS, 1 FAIL with the backup back, 2
the backup could not be written back.

The images carry the RFC 8032 test key and the test boot core and app
(`stage0-qemu`), so they serve this run only.
