---
title: "Limitations"
description: "What DAGON does not do by design, what the user is responsible for, and where the code differs from the design."
---

For application developers, extension authors and DAGON contributors. The last section of this page is the one place that says where the code differs from the design.

## By design

- An MCU definition gives each image kind one slot or two (`[[slot]]`), and one slot loads only when `[writers]` names another kind that writes it. A kind with one slot cannot do this:

| Image kind | Previous version | A power cut during a write | What recovers it |
|---|---|---|---|
| `app` | None. A new version that fails its trial has none to go back to; `dagon rollback` answers that there is no previous version, and DAGON Console offers no rollback for the node. | No app is left to start in the slot. | The kind that writes the app (`[writers] app`) starts and receives the app again; on the ESP32-S3 the 2nd stage starts the factory recovery agent. |
| `bootcore` | None. A new boot loader that fails its trial has no previous one to go back to. | Stage0 has no boot loader it may start and starts the app the state log's confirmed APP record names, after checking it. While an app is pending or on trial, its agent refuses a boot loader transfer and its pending setting, and while the boot loader is not confirmed (pending, or its slot left empty by a cut write) it refuses an app's pending setting, so neither this cut nor a boot loader trial ever meets an app trial. | That confirmed app (`[writers] bootcore`) writes the boot loader again. Only without a confirmed app does stage0 start nothing and wait for recovery through the ROM loader. |
| `agent` | None. | The confirmed app keeps running; the recovery agent cannot be used until it is written again. | The confirmed app (`[writers] agent`) writes it again. |
| `stage0` | None: DAGON never writes stage0 in the field. | Does not arise: stage0 is not written in the field. | The MCU's ROM loader (`dagon flash`). |

- The boot loader does not relay. A node reached only through a node whose boot loader holds it in update or recovery mode is reached again once that node runs an app: write that node first.

- The ESP32-S3 boots through the official ESP-IDF 2nd stage (the port `vendor-stage2` in compat.toml). A broken 2nd stage is outside what DAGON recovers: it has to be rewritten over USB with the vendor tools. A project may pick the definition's `self-boot` port profile instead (`[mcu_override.esp32s3] port = "self-boot"`): DAGON's stage0 at flash 0x0 in place of the 2nd stage.
- `dagon recover` rewrites the ESP32-S3's recovery agent through the chip's ROM serial loader, over the UART link of the relaying node (UART_RAW). On the `self-boot` port, which has no recovery agent, it rewrites the boot core in slot A (an image signed for slot A) and writes the boot core's state log afresh, so stage0 starts that boot core. A node that does not answer has to be brought into its loader by hand within 60 s.
- On the RP2040 a boot takes about 15 s on a board without a crystal (the ring oscillator, nominally 6.5 MHz) and about 0.8 s with a 12 MHz crystal: stage0 and the boot loader each check one signature with `Ed25519Small` on every boot. The boot loader keeps its watchdog fed through its check. This is by design: the small verifier leaves the boot loader room for the update session.
- On a board running on the ring oscillator, the RP2040's boot loader makes its UART bit rate from the nominal 6.5 MHz, so the rate may be off, and its I2C target follows a 400 kHz bus only with a crystal; on the ring oscillator use 100 kHz.
- DAGON Console writes the topology file back in its own layout. It keeps a hand-written comment only on a line whose content did not change (indentation aside): the comments of lines changed or removed in DAGON Console, and of lines written in another style than its own (quotes, flow style), are not kept, and blank lines follow its layout. Keeping every comment would take a YAML library that keeps the syntax tree, which DAGON Console does not carry.

## The user's responsibility

- How to protect the signing key is the user's choice. DAGON does not decide it. Whether to use a hardware root of trust (secure boot fuses, key storage in hardware) is part of that choice.
- An extension is the user's own trusted code and runs in the app and the host only. DAGON does not isolate it. Reviewing an extension's content, the crates it depends on and the source it takes in is the user's responsibility.
- An AI agent (a command agent connected through the serve API) runs with the user's rights. DAGON puts no sandbox around it; running it in an OS sandbox is the user's responsibility (see [Agent link: serve API](/en/reference/agent-api/)).
- The USB VID:PID `c0de:cafe` is a test ID, fixed in the code. It is not an assigned one. Whether it may be used in a product is the user's decision.
- Through some USB hubs, the PC does not see the hub again after it updates itself and restarts. Connect the hub directly to a USB port of the PC.

## Where the code differs from the design

The hub and the boot:

- The relay (`dagon-relay`) does not depend on the MCU, and the `[coordinator]` section of an MCU definition decides whether that MCU may relay. A node relays over the links its MCU definition lists in `[[relay_link]]`, and the topology routes each node to one of them. The RP2040 is the only MCU with both that section and the code that runs the relay. The RP2040 relays over up to four links, I2C0, I2C1 and a PIO UART on each of PIO0 and PIO1, and uses the ones its board wires.
- DAGON writes the hub and the children beyond it. Nothing beyond a child can be written.
- Updating reaches the first coordinator and the nodes linked to it over I2C or UART. It skips a second coordinator and the nodes beyond it, and nodes linked by any other kind of link. The 構成 check tells them as information (◇).
- A node takes links from several nodes, so a star and a ring can be defined. One link joins a pair of nodes. Updating uses the links that join the coordinator straight to each node, and the UART links from a node that relays (one whose MCU definition gives `relays_as_node = true` in `[relay]`) to the nodes behind it. Of the built-in MCU definitions only the RP2040 sets `relays_as_node = true`: an RP2040 node serves its UART, or its I2C target on a bus of the node nearer the PC, as the relay's PC link and relays to the nodes behind it. A board package names the I2C target with `Uplink::i2c0` or `Uplink::i2c1`, on a bus the node does not also drive; the generic template has no I2C uplink. This relaying is to be confirmed on hardware. On an RP2040 node without a board package the boot core does not receive on the UART, so its boot core cannot be recovered over that UART (its app is still written and rolled back). A request goes through four relaying nodes at most, the coordinator among them. The PC sends the first relaying node one RELAY whose route names the hops after it, and each relaying node sends the next one RELAY of the same frame along the rest of the route: a hop takes two bytes of route out of what a node is sent, never another frame around it. A link between two nodes it already reaches (a link that closes a ring) is a spare when both nodes are linked straight to the coordinator, at least one end is a node that relays over its end of the link (its MCU definition lists that port among its relay links), and the node at the other end answers over the link (its MCU definition gives `answers_on_spare = true` in `[relay]`). No built-in MCU definition sets `answers_on_spare` yet, so with the built-in definitions no link is a spare. The RP2040 firmware answers over a spare when its board wires one (`Links::spare` in targets/mcu/rp2040: the reply leaves on the link its request came on); this is to be confirmed on hardware before its definition sets `answers_on_spare`. The other MCUs' firmware answers only over its link toward the coordinator. An update uses a spare only for a node whose own link does not answer at the start of its session: it then writes the node through the node at the other end, and the result names that node. The way is chosen once per node and is not switched during the write. In the simulator the node in between must be answering. Any other link that closes a ring carries no update. The 構成 check lists every link that closes a ring as information (◇) and says which node a spare goes through.
- The boot loader of the STM32F401 receives only on its board's DAGON I2C bus (`[[bus]]` with `dagon = true`). A node without a board, or on a board without such a bus, gets a boot loader that opens no listen window and has no update mode. It enters update mode by a STAY within the listen window or by an UPDATE_STAY, and with no app to start it serves recovery mode on that bus instead of halting; recovery mode is to be confirmed on hardware. Its app hands over to update mode on REBOOT mode 1 (an UPDATE_STAY in the state log) when its board has that bus, and answers it with `E_UNSUPPORTED` when it has none (`BoardDef::BOOT_CORE_RECEIVES`). This hand-over is to be confirmed on hardware. The ESP32-S3's recovery agent receives only when the 2nd stage starts it because no app slot starts: it opens no listen window and answers HELLO with mode 3, not 1 or 2. The boot loader that takes its place behind DAGON's own stage0 (targets/mcu/esp32s3/bootcore: a listen window on UART0, the app's hand-over and recovery mode) runs on a project that picks the definition's `self-boot` port profile, with the app built with its `stage0` feature (REBOOT mode 1 hands over); on hardware this port is to be confirmed. On that port the boot core has two slots in place of `factory` (`core_a` and `core_b`): the first write (`dagon flash`) writes slot A, and the app writes the slot the boot core does not run from. Stage0 starts the new boot core on trial, and it confirms itself or rolls back as on the RP2040 and STM32F401; this update is to be confirmed on hardware. That boot core is a standalone package, so `dagon gen` writes no `boot/<id>/Cargo.toml` for the node and it runs no boot extensions.
- The measured worst-case verify time of stage0 on the built-in MCUs is not recorded. [Stage0's clock and its verify time](/en/explanation/lifecycle-events/) gives an emulator's estimate for the Cortex-M0+; there is no estimate for the STM32F401's Cortex-M4.
- Of the time one request stops the app's tasks, the longest time of a request that erases nothing (`[execution] request_max_ms`: the digest over a full slot in XFER_END or SET_PENDING) is not measured on a full slot. Each built-in MCU definition gives the longest verify the hardware test recorded on one board, scaled from the image written (120 to 390 KB) to the slot's capacity (`samples/hardware-test/README.md`, "Request time"). Rule 8 of the [execution model](/en/explanation/lifecycle-events/) gives the limit of an erase.
- On the RP2040, stage0, the boot loader and the app take their clock from a crystal or from the ring oscillator; they do not take an external clock driven into XIN.
- The app's session reports the reset cause (`reset` in `dagon status`), and so do the boot loader's sessions (update and recovery mode) on the STM32F401, the RP2040 and the ESP32-S3. The STM32F401 boot loader leaves the reset flags set, so it reports the most telling cause of every reset since the app last started. The only record of the hub driving a node's NRST is a count since the hub started (`child resets` in `dagon status`: up to 255 per link, on up to 4 links). Neither the time nor the order of the operations is kept.

Parts the design no longer has that the code still declares:

- In `dagon_events::PORTS`: the boot layer, the trust policy (`trusted only` and so on) and services columns, the note that `Display` runs in the sandbox at boot, and the `BootRecord` and `Sandbox` records. The table of section 2.1 of [Lifecycle events and extensions](/en/explanation/lifecycle-events/) is generated from them.
- VERSION ids 0x07, 0x08, 0x09, 0x11 and 0x12 in `version_id::TABLE`. The table of section 5.4 equals it.
- Boot-stage extensions: the `boot_extensions` machine (`boot.extension_overran`), `targets/boot-extension-template`, the manifest's `trusted`, `stack_bytes` and `ram_bytes`, and `dagon-extension`'s protection map generation and trusted-extension checks.
- The MCU definitions' `[isolation]` and `[[peripheral]]`. The design's `root_protection` is a table of its own; the code keeps it as a field of `[isolation]` and moves it to its own table with the code change.

Links:

<!-- generated from the MCU definitions' [links]: python site/scripts/gen.py -->
- Firmware exists only for the link kinds `usb-cdc`, `uart`, `i2c`, `ble` and `wifi-tcp`. `ethernet` and `can` have none.
<!-- end of generated table -->

Identity and VERSION:

- VERSION answers only ids 0x01, 0x06, 0x0A, 0x0B, 0x0C and 0x0D, and refuses a non-empty request.

Values:

<!-- generated from MAX_NODES and the sample hardware test setups: python site/scripts/gen.py -->
- A 構成 holds at most `MAX_NODES`, 32 nodes. The base setup of the sample test that writes boards (`samples/hardware-test/hwt.toml`) has 3 nodes. Writes to 4 or more nodes are tested by a simulator test of 32 nodes (`one_write_reaches_every_node_of_a_topology_at_the_limit` in `dagon-host`) and by a board setup of 4 nodes (`hwt-fan.toml`).
<!-- end of generated table -->
- DAGON's own MCU definitions hold values marked `unverified`. `dagon release` and `dagon deploy` warn of each such value the firmware of a node in the release is built with (the interrupt masking budget and the erase times); `dagon release --checked-facts` refuses a release that still has one (RB-06).
- Of the execution model's budgets ([section 11](/en/explanation/lifecycle-events/#11-execution-model)), the RP2040's erase time is not set the way 11.3 says: the flash part of the Waveshare RP2040-Touch-LCD-1.28 is not identified, and the MCU definition's default (the largest of the candidate parts) is used. The STM32F401 and the M5StopWatch's ESP32-S3 have the values measured by the steps of 11.3 in their definitions' comments.

Parts of the design the code lacks, in whole or in part:

<!-- generated from dagon_events::PORTS: DAGON_BLESS=1 cargo test -p dagon-catalog --test docs -->
- `BootRecord`: The firmware writes no boot record.
- `Sandbox`: There is no sandbox at run time (Service ABI, Entry Gate, Operation Cancellation, Fault Unwind, Lockup Fuse, Reset Cleanup, SandboxArch). Definitions are checked and protection maps are generated.
<!-- end of generated list -->
<!-- generated from site/scripts/architecture.py: python site/scripts/gen.py -->
- AI Agent Link: A port starts from the DAGON Console menu, the CLI (`dagon ai port`) or `POST /v1/ai/port`. The run is tested against a stand-in program and by starting it without hardware; a port run to its end on hardware is to be confirmed.
- Boot Action Interpreter: Not in the code.
- Retained Codecs: The firmware has none of the retained codecs: the topology body is `dagon-format`'s (a 32-byte head, 40-byte nodes), as section 3.1 of [Retained and persistent formats](/en/explanation/retained-formats/) gives it. No node stores the topology: it stays in the host's package, and target 3 (where a node once stored it) stays a reserved number no node takes.
- ROM Loader Client: The write through the ESP32-S3's ROM serial loader (`dagon recover`) is tested against the simulated loader only. On hardware it is to be confirmed that the loader listens on the link's UART after ENTER_ROM and that the relaying node's UART keeps up with the loader's answers.
<!-- end of generated table -->
