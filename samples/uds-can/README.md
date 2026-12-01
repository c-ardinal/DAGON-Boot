# uds-can (reference extension: UDS over CAN)

A sample, not part of DAGON. It shows how a protocol other than DAGON's wire
carries DAGON's update session through the agent's ports:

- UDS (ISO 14229-1) carried over ISO-TP (ISO 15765-2) on classic CAN.
- The UDS requests become DAGON's transfer, switch, confirm and reboot
  requests.
- DAGON's session runs every guard on them, as it does on its own wire.

DAGON's wire protocol is not changed.

**No isolation, simulator only.** The sample runs without isolated
execution: the extension runs with the same rights as the rest of the image
(the isolated execution it was first planned on was cancelled). It runs on
the host against DAGON's simulator only. No CAN board exists for it, so it
has never run on hardware, and none of the MCU definitions lists a CAN link.
A board that took it would have to provide what the sample leaves out
(below).

## What is in it

| File | What it is |
|---|---|
| `src/isotp.rs` | The ISO-TP codec: single, first and consecutive frames, flow control (continue, wait, overflow), BS and STmin, the N_Cr and N_Bs timeouts. 8-byte frames padded with 0xCC, normal addressing. A pure state machine over fixed buffers; the CAN IDs (for example 0x7E0/0x7E8) belong to the bus adapter |
| `src/server.rs` | `UdsServer`: one node's UDS server. It answers the services that are UDS's own (session control, tester present, the block counter of TransferData) and hands the others to the node's update session (`Session`, implemented for DAGON's `Agent` built with `UdsWire`) |
| `src/wire.rs` | `UdsWire`: the session's `UpdateProtocol` port |
| `src/ext.rs` | `UdsApp<V: Vehicle>`: the app's extension. `UdsDiagnostics`: the `Diagnostics` port. `BootTrace`: the boot core's extension |
| `tests/sim.rs` | A tester driving whole updates over simulated CAN frames against dagon-sim's slot store and flash |
| `tests/boot_trace.rs` | The boot hook on DAGON's real boot core run (DAGON's boot test bench) |

The library is `no_std` and has no unsafe code.

The task that serves the link gives the server its clock:

- `UdsServer::next_frame(now_us)` holds a consecutive frame back until the
  STmin the tester's flow control asked for has passed since the last one.
  `UdsServer::next_due_us` says when to poll again.
- The session keeps DAGON's own idle timeout: the task calls `Agent::tick`
  at every wake and `Agent::reply_left` once a response has left, as on
  DAGON's wire. `tests/sim.rs` drives both.

## UDS to DAGON

| UDS request | DAGON | Positive response |
|---|---|---|
| 0x10 01/02/03 DiagnosticSessionControl | none: the UDS server's own. Leaving the programming session, or S3 (5 s with no request), ends the download | 50 sub P2 P2* |
| 0x3E 00 TesterPresent | none | 7E 00 |
| 0x22 DID ReadDataByIdentifier | VERSION | 62 DID value |
| 0x34 00 44 addr size RequestDownload | XFER_BEGIN, header 512 bytes | 74 20 maxNumberOfBlockLength |
| 0x36 n data TransferData | XFER_HDR, then XFER_DATA (a block crossing byte 512 is split) | 76 n |
| 0x37 RequestTransferExit | XFER_END | 77 SHA-256 of the body |
| 0x31 01 FF01 [target slot] RoutineControl | SET_PENDING (the image just written, or the one named) | 71 01 FF 01 |
| 0x31 01 0201 [target] RoutineControl | CONFIRM (not in the default session) | 71 01 02 01 |
| 0x11 01 ECUReset | REBOOT | 51 01, then the reset |
| 0x11 60 ECUReset | REBOOT into update mode: the boot core serves the same UDS | 51 60, then the reset |

The address of RequestDownload is logical: the DAGON target in the top byte
and the slot in the next, the rest zero. The size is the whole image (its
512-byte header and its body). For TransferData, a repeat of the block
accepted last is answered without writing it again, and any other counter
than the next one is refused with 0x73. A block that crosses byte 512 goes
to the session in two parts; when its body part fails after its header part
was taken, a repeat of the block skips the part taken. The download follows
the session's transfer (`Agent::transfer_open`), not the NRC: a refusal that
ends the transfer (a header that does not check, whatever its status, a store
that fails, a body that does not verify) also ends the download, and a new
RequestDownload starts again.

Data identifiers:

| DID | Value |
|---|---|
| F189 | the running app's version, 4 bytes (major, minor, patch BE) |
| F180 | the running boot core's version, the same way |
| F188 | the part number (`UdsDiagnostics`, extra VERSION field 0x14) |
| FD00 | the boot note of this start: the slot and whether on trial (`UdsDiagnostics`, field 0x15) |

DAGON's refusals as negative responses (`7F sid NRC`):

| DAGON | NRC |
|---|---|
| state (a guard: the running slot, the extension's refusal, a confirm not on trial or unhealthy) | 0x22 conditionsNotCorrect; for 0x36 and 0x37, 0x24 requestSequenceError |
| argument, range, unsupported | 0x31 requestOutOfRange |
| flash, digest, signature, key, compatibility | 0x72 generalProgrammingFailure |

A download into the slot the app runs from is refused with 0x22 by DAGON's
guard, whichever protocol asks.

## How the ports are used

- **`UpdateProtocol` (`UdsWire`), app and boot core.** Both the app's session
  and the boot core's update-mode session are built with
  `Agent::with_ports(..., UdsDiagnostics, UdsWire)`.
- **Why the requests are staged first.** The port's `decode` lends the
  session a part of the message it was given, so it cannot turn UDS into
  DAGON's field form. `UdsServer` therefore stages each request first as
  `[sid, 3 context bytes, seq, cmd, DAGON payload]`. `UdsWire` keeps the
  SID and context from `decode` to `reply`, and `reply` rewrites the
  session's answer in place as the UDS response. A `decode` given a scratch
  buffer would let a protocol do this alone.
- **`Diagnostics` (`UdsDiagnostics`).** It answers the extra VERSION fields
  that F188 and FD00 read. They are never an input to a decision.
- **`Extension`, app layer (`UdsApp`).**
  - `accept_update` refuses while the vehicle moves (`Vehicle::stationary`).
  - `allow_reboot_now` delays the reset by `RESPONSE_DRAIN_MS`, so the
    ECUReset response leaves first.
  - `self_check` is the vehicle's own test.
- **`Extension`, boot layer (`BootTrace`).** It notes the slot the boot core
  chose (`boot.slot_chosen`) through a `BootNotes` port, and the app reads
  that note back as FD00. On a board the note would be RAM that both images
  keep through the jump. That is the board's, and not in this sample.

## The tests

```sh
cargo test
```

`tests/sim.rs` runs the sample topology's F401 node with dagon-sim's slot
store, flash and boot decision, and a tester ISO-TP end on the same
simulated bus. It covers:

- a full update with the confirm;
- the refused download into the running slot;
- the extension's refusal while the vehicle moves;
- a bad signature, refused when the header is complete;
- S3 ending the session and its download;
- a lost CAN frame, after which the tester sends the request again;
- a power cut during the write: the node starts its confirmed image again
  and the tester writes the image anew;
- an unhealthy trial: the confirm is refused and the image rolls back;
- a write through the boot core's update mode (ECUReset 0x60).
- a slow tester (a block every 4 s), whose download outlasts DAGON's idle
  timeout and still completes;
- the STmin a tester asks for, kept between consecutive frames.

dagon-sim's boot decision runs no boot extensions, so in `tests/sim.rs` the
harness writes the boot note as the hook would. `tests/boot_trace.rs` runs
the hook itself on DAGON's real boot core.

## Left out

- Functional addressing (0x7DF).
- The response-pending answer (NRC 0x78). The simulated erase is
  immediate; on a board a long erase has to answer 0x78 within P2.
- SecurityAccess (0x27). DAGON's signature check is what decides whether an
  image is taken.
- RequestUpload and the other UDS services.
- The CAN interrupt side. On a board the receive interrupt only copies each
  frame into a queue, and one task runs the codec, the server and the
  session. The queue between them is the board's.
