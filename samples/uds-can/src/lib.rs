//! A reference extension, not part of DAGON: UDS (ISO 14229-1) over
//! ISO-TP (ISO 15765-2) on classic CAN carrying DAGON's update session.
//! A tester's RequestDownload, TransferData, RequestTransferExit,
//! RoutineControl and ECUReset become DAGON's transfer, switch, confirm
//! and reboot requests; DAGON's session runs every guard on them as on
//! its own wire. Nothing of DAGON's wire changes.
//!
//! - [`isotp`]: the ISO-TP codec, a pure state machine over fixed buffers.
//! - [`UdsServer`]: one node's UDS server: the services that are UDS's own
//!   (session control, tester present, the block counter), and the
//!   staging of the others for the session ([`Session`]).
//! - [`UdsWire`]: the session's `UpdateProtocol` port for UDS.
//! - [`UdsApp`], [`UdsDiagnostics`]: the app's extension and its
//!   `Diagnostics` port (the data identifiers beyond DAGON's values).
//! - [`BootTrace`]: the boot core's extension that notes the slot it
//!   started, which the app reads back as a data identifier.
//!
//! It runs without isolation and in the simulator only (README.md).
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod ext;
pub mod isotp;
mod server;
pub mod uds;
mod wire;

pub use ext::{BootNote, BootNotes, BootTrace, UdsApp, UdsDiagnostics, Vehicle, RESPONSE_DRAIN_MS};
pub use server::{Session, UdsServer};
pub use wire::{stage_head, UdsWire, PROTOCOL_ID, RESPONSE_MAX, STAGED_AT, VALUE_MAX};

/// The payload the node's session takes per request over CAN (its
/// `Config::max_payload`): ISO-TP carries up to 4095 bytes, the sample
/// keeps the session's buffers at this.
pub const LINK_PAYLOAD: u16 = 256;
