//! DAGON for the ESP32-S3 (MCU layer): kind V node behind the stock ESP-IDF
//! 2nd stage with app rollback.
//!
//! - [`store::EspStore`]: the agent's `SlotStore` (OTA partitions, detached
//!   headers in the dagon partition, otadata)
//! - [`trial::TrialWatchdog`] and [`liveness`]: no feeding before CONFIRM,
//!   then only while every task is within its announced deadline
//! - [`rom`], [`serve`]: ENTER_ROM and what follows a reply
//! - [`layout`]: the partition table (`partitions.csv`), [`otadata`],
//!   [`framer`]
//! - Xtensa with the `hal` feature (default): `flash::EspFlash` (`Flash`), `boot::EspBootSelect`
//!   (`BootSelectV`), `sys` (`Clock`, `Watchdog`, `Reset`), `link` (UART
//!   settings), and `node`: `node::start` runs the link task on a
//!   high-priority interrupt executor; [`links`]: the node's uplinks as
//!   `dagon_mcu_common::link::Link`s
//! - [`board::BoardDef`]: what a board crate supplies (bring-up, optional PMIC
//!   ROM entry); pins and wiring live there, not here
//!
//! Build-time identity: `DAGON_PUBKEY` (path to the `.pub` file, or 64 hex
//! digits; unset: the build fails unless `DAGON_ALLOW_TEST_KEY=1` opts in to
//! the RFC 8032 test key, with a build warning) and `DAGON_TARGET_TAG` (the
//! topology node tag; overrides the board crate's default).
#![cfg_attr(not(test), no_std)]

#[cfg(all(feature = "wifi-tcp", feature = "ble"))]
compile_error!("wifi-tcp and ble are exclusive: one radio uplink per build");

pub mod app_image;
pub mod ble;
pub mod board;
pub mod framer;
pub mod layout;
pub mod links;
pub mod liveness;
pub mod otadata;
pub mod reset;
pub mod rom;
pub mod rwdt;
pub mod serve;
pub mod store;
pub mod trial;
pub mod under_stage0;
pub mod wifi;

#[cfg(all(target_arch = "xtensa", feature = "hal"))]
pub mod boot;
#[cfg(all(target_arch = "xtensa", feature = "hal"))]
pub mod flash;
#[cfg(all(target_arch = "xtensa", feature = "hal"))]
pub mod link;
#[cfg(all(target_arch = "xtensa", feature = "hal"))]
pub mod node;
#[cfg(all(target_arch = "xtensa", feature = "hal"))]
pub mod sys;
#[cfg(all(target_arch = "xtensa", feature = "usb-reattach"))]
mod usb_reattach;

// The constants this package's MCU definition states (`dagon-mcu.toml`):
// `TRIAL_ATTEMPTS`, `TRIAL_WDT_MS` (an unconfirmed app is reset after this
// long without a feed, and the 2nd stage then rolls back to the previous
// slot), `CONFIRMED_WDT_MS`, `MASKED_MAX_US` (`None` while unmeasured), `ERASE_REGIONS` (the MCU's
// default erase regions; a node's own come from its board's generated rows),
// `SLOT_LAYOUTS`,
// `ERASE_UNIT_MAX_MS` (the longest single erase), the `_KNOWN` flags (checked against their source),
// `CONFORM_SCRATCH`. The boot stage and the app layer read these.
include!(concat!(env!("OUT_DIR"), "/definition.rs"));

/// This MCU's identity in image headers and answers, taken from its
/// definition's id.
pub const MCU_ID: dagon_format::header::McuId = dagon_format::header::McuId(MCU_ID_BYTES);

/// An erase region, for a board's `BoardDef` (`EraseRegion::table` turns its
/// generated `ERASE_REGIONS` rows into them).
pub use dagon_port::timeout::EraseRegion;

/// A panic resets the chip: a hung image would never let the 2nd stage roll
/// back. Turn off the `panic-reset` feature to bring your own handler.
#[cfg(all(target_arch = "xtensa", feature = "panic-reset", not(test)))]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    esp_hal::system::software_reset()
}

use dagon_agent::Config;
use dagon_format::header::port_kind;
/// Image version (re-exported for `node::running_version`).
pub use dagon_format::Version;
use dagon_proto::payload::role;

// `PUBKEY`, the release public key the agent accepts, and `TEST_KEY`.
include!(concat!(env!("OUT_DIR"), "/pubkey.rs"));

/// `DAGON_TARGET_TAG` at build time, if set: it overrides the board's tag.
pub const TARGET_TAG_OVERRIDE: Option<&str> = option_env!("DAGON_TARGET_TAG");

/// Image header `target_tag` this node accepts (the topology node's tag):
/// `DAGON_TARGET_TAG` if set at build time, else the board's default.
pub const fn target_tag(board_default: &str) -> [u8; 16] {
    tag16(match TARGET_TAG_OVERRIDE {
        Some(t) => t,
        None => board_default,
    })
}

/// The port the node's images boot through: DAGON's stage0 and boot core
/// (the `stage0` feature, `under_stage0`) or the ESP-IDF 2nd stage.
pub const PORT_KIND: u8 = if cfg!(feature = "stage0") {
    port_kind::SELF_BOOT
} else {
    port_kind::VENDOR_STAGE2
};

/// Agent identity of a node that is not the coordinator; `mode` is
/// `payload::mode::APP` or `AGENT`.
pub fn config(mode: u8, target_tag: [u8; 16]) -> Config {
    config_as(mode, target_tag, role::NODE)
}

/// [`config`] answering HELLO in `role` (`role::HUB` for the coordinator).
pub fn config_as(mode: u8, target_tag: [u8; 16], role: u8) -> Config {
    Config {
        mcu_id: MCU_ID,
        port_kind: PORT_KIND,
        target_tag,
        role,
        mode,
        max_payload: dagon_proto::max_payload::UART as u16,
        trial_attempts: TRIAL_ATTEMPTS,
    }
}

/// Response frame size of [`refuse_set_pending_on_trial`].
pub const REFUSAL_LEN: usize = dagon_proto::frame_len(1);

/// E_STATE for SET_PENDING while the running slot is on trial; `None` lets
/// the request through to the agent. Writing a trial entry then would end
/// the trial watchdog window and could replace the fallback's Valid entry.
/// Going back from a trial needs no SET_PENDING: a REBOOT without CONFIRM
/// rolls back.
pub fn refuse_set_pending_on_trial(
    st: &dagon_proto::payload::StatusResp,
    request: &[u8],
    out: &mut [u8; REFUSAL_LEN],
) -> Option<usize> {
    use dagon_proto::{flags, Cmd, Frame, Status, HEADER_LEN};
    let (f, _) = Frame::decode(request, dagon_proto::max_payload::UART).ok()?;
    if f.cmd != Cmd::SetPending as u8 || f.flags & (flags::RESP | flags::EVENT) != 0 {
        return None;
    }
    // A request that does not read is the agent's to refuse.
    dagon_proto::payload::SetPending::parse(f.payload).ok()?;
    if st.slots.get(st.active as usize)?.state != dagon_proto::payload::SlotState::Trying {
        return None;
    }
    out[HEADER_LEN] = Status::State as u8;
    dagon_proto::finish(out, flags::RESP, f.seq, f.cmd, 1).ok()
}

const fn tag16(s: &str) -> [u8; 16] {
    let b = s.as_bytes();
    assert!(b.len() <= 16, "target tag: at most 16 bytes");
    let mut out = [0u8; 16];
    let mut i = 0;
    while i < b.len() {
        out[i] = b[i];
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_app_image;
#[cfg(test)]
mod tests_cut;
#[cfg(test)]
mod tests_factory;
#[cfg(test)]
mod tests_flash_board;
#[cfg(test)]
mod tests_fold;
