//! Start-up written by `dagon gen`: the board, the DAGON node (link, update
//! receiver, trial and confirm) and your application in app.rs. You do not
//! need to change this file.
#![no_std]
#![no_main]

mod app;
mod wiring;

use dagon_board_m5stopwatch::{self as board, dagon_pins};
use dagon_mcu_esp32s3::links::{self, Kind};
use dagon_mcu_esp32s3::liveness::Liveness;
use dagon_mcu_esp32s3::node::{self, NodeConfig};
use embassy_executor::Spawner;
use esp_hal::timer::timg::TimerGroup;

esp_bootloader_esp_idf::esp_app_desc!();

/// The hops of this node, from the 構成 (dagon gen writes them): the
/// build stops here, naming the hop, if a kind is not available yet. The
/// node serves UART and USB Serial/JTAG at once, whichever is the uplink.
#[rustfmt::skip]
const UPLINK: Kind = {{uplink}};
#[rustfmt::skip]
const DOWNLINKS: &[Kind] = &[{{downlinks}}];
const _: () = links::require_uplink(UPLINK);
const _: () = links::require_downlinks(DOWNLINKS);
const _: () = assert!(
    !matches!(UPLINK, Kind::WifiTcp) || cfg!(feature = "wifi-tcp"),
    "the wifi-tcp uplink needs the crate's wifi-tcp feature (dagon gen lists it in Cargo.toml)"
);
const _: () = assert!(
    !matches!(UPLINK, Kind::Ble) || cfg!(feature = "ble"),
    "the ble uplink needs the crate's ble feature (dagon gen lists it in Cargo.toml)"
);

/// Every task of the application registers here; the watchdog is fed only
/// while none of them is overdue.
static LIVENESS: Liveness = Liveness::new();

#[esp_rtos::main]
async fn main(spawner: Spawner) {
    let mut p = esp_hal::init(esp_hal::Config::default());
    let armed = node::arm_watchdog(p.RTC_TIMER.reborrow());
    esp_rtos::start(TimerGroup::new(p.TIMG0).timer0, p.FROM_CPU_INTR0);
    #[cfg(not(any(feature = "wifi-tcp", feature = "ble")))]
    board::start(
        armed,
        dagon_pins!(p),
        NodeConfig::app(app::dagon()).hub(wiring::NODE.hub),
        &LIVENESS,
    );
    // The wifi-tcp uplink too: the Wi-Fi station runs on this executor.
    #[cfg(feature = "wifi-tcp")]
    board::start_wifi_tcp(
        armed,
        dagon_pins!(p),
        NodeConfig::app(app::dagon()).hub(wiring::NODE.hub),
        &LIVENESS,
        node::WifiPeripherals {
            wifi: p.WIFI,
            station: spawner,
        },
    );
    // The ble uplink too: the controller and the GATT server run on this
    // executor.
    #[cfg(feature = "ble")]
    board::start_ble(
        armed,
        dagon_pins!(p),
        NodeConfig::app(app::dagon()).hub(wiring::NODE.hub),
        &LIVENESS,
        node::BlePeripherals {
            bt: p.BT,
            station: spawner,
        },
    );
    app::start(spawner, &LIVENESS);
}
