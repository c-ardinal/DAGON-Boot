//! The DAGON side of a running image: [`start`] takes the peripherals DAGON
//! owns and runs the link task on a high-priority interrupt executor.
//!
//! - The link task is the only owner of the link UART (on the board's pins),
//!   USB Serial/JTAG, the flash, the RTC/super watchdogs and whatever the
//!   board's `BoardDef` implementation holds (e.g. an internal I2C bus). It runs
//!   the board's `BoardBringUp` port once before serving (`app.bring_up`;
//!   a board without one emits nothing) and, with `Confirm::Own`, confirms
//!   the app's trial.
//!   It waits on both links with interrupt-driven async reads (no polling),
//!   serves each request (the conformance session in a conformance build,
//!   ENTER_ROM, the agent) and replies on the link the request came in on. Agent access is
//!   serialized here.
//! - It runs at [`LINK_PRIORITY`], above the thread-mode executor where the
//!   app's own tasks run, so the app's work never delays DAGON traffic.
//! - Watchdog: the RTC WDT (4 s from start) is not fed at all while on
//!   trial, so an image that is not confirmed in time is reset and rolled
//!   back. Once confirmed it is fed only while every task registered in the
//!   [`Liveness`] registry is within its deadline; the link task registers
//!   too and announces a budget for every request. The link task holds the
//!   watchdog; the slot store feeds it through a handle while it erases.
//! - REBOOT: the reset follows the reply after the delay `allow_reboot_now`
//!   asked for, the link task idle and feeding meanwhile.
//! - With the `wifi-tcp` feature ([`start_wifi_tcp`]) a third uplink, one
//!   TCP connection over Wi-Fi (`crate::wifi`), is served the same way; with
//!   the `ble` feature ([`start_ble`]) the third is a GATT service
//!   (`crate::ble`). One radio uplink per build.
//! - UART and USB receivers drop a partial frame after 20 ms without a byte
//!   (inclusive). Bytes of one read share its completion time; after a
//!   synchronous section of 20 ms or more any partial frame is dropped, since
//!   the FIFO may have collected bytes with gaps the read cannot see. Residual
//!   limit: a whole frame that arrived entirely during such a section is
//!   accepted even if its own bytes had gaps.
//! - Liveness: the link lease holds the CPU only around synchronous work
//!   (decide the reply, flash, CONFIRM check), not across awaits.
//! - ENTER_ROM: the ROM switch happens only after the OK has left the node;
//!   otherwise the node stays in the app ([`ROM_REPLY_LOST`] counts it).

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use dagon_port::SlotStore;

use crate::{
    board::{BoardDef, PlainBoard},
    flash::EspFlash,
    framer::{INTER_BYTE_TIMEOUT_MS, MAX_UART_FRAME},
    links::{self, Kind},
    sys::{EspClock, EspReset, RtcWatchdog},
    CONFIRMED_WDT_MS, TRIAL_WDT_MS,
};
use dagon_agent::{reply_status, Agent, TrialPolicy, NO_ADDR};
use dagon_ed25519::Ed25519Compact;
use dagon_events::Watchdog as Periods;
use dagon_mcu_common::link::Link as DagonLink;
pub use dagon_node::hooks::BoardExtension;
pub use dagon_node::hooks::{always, App, AppEvents, Confirm, NodeChain, SelfCheck};
use dagon_node::hooks::{node_chain, published, run_start, Events, Taken};
use dagon_port::timeout::EraseRegion;
use dagon_port::{Recovery, Reset, Watchdog};
use dagon_proto::payload::SlotState;
use embassy_executor::{SendSpawner, Spawner};
use embassy_futures::select::{select4, Either4};
use embassy_time::{Duration, Instant, Timer};
use esp_bootloader_esp_idf::partitions::FlashStorage;
use esp_hal::{
    interrupt::Priority,
    peripherals::{FLASH, FROM_CPU_INTR1, LPWR, RTC_TIMER, USB_DEVICE},
    rtc_cntl::{Rtc, Swd},
    uart::Uart,
    usb::usb_serial_jtag::UsbSerialJtag,
    Blocking,
};
use esp_rtos::embassy::InterruptExecutor;
use static_cell::StaticCell;

use crate::liveness::{Lease, Liveness, Renewal};
use crate::rom::{self, RomEntry, Step};
use crate::serve::{self, Next, Then};
use crate::trial::TrialWatchdog;
use crate::Version;
#[cfg(not(feature = "stage0"))]
use crate::{
    boot::EspBootSelect,
    otadata::ENTRY_LEN,
    store::{EspStore, Otadata},
};
#[cfg(not(feature = "stage0"))]
use dagon_port::{BootSelectV, StoreError};

/// Priority of the link executor (the app's tasks run in thread mode, below).
pub const LINK_PRIORITY: Priority = Priority::Priority2;
/// The link task wakes at least this often to feed the watchdog.
const FEED_PERIOD: Duration = Duration::from_millis(500);
/// Time one request may take; each planned erase inside it adds its own
/// worst case ([`crate::trial::TrialWatchdog::erasing`]).
const REQUEST_BUDGET_MS: u32 = 120_000;

/// Everything DAGON owns on the chip, handed over by the board crate.
pub struct NodePeripherals<'d> {
    pub rtc_timer: RTC_TIMER<'d>,
    /// The link UART on the board's pins, configured with
    /// `link::uart_config(baud)` (8N1 at the board's link bit rate).
    pub uart: Uart<'d, Blocking>,
    pub usb_device: USB_DEVICE<'d>,
    pub flash: FLASH<'d>,
    /// The board's default node tag (`DAGON_TARGET_TAG` overrides it).
    pub target_tag: &'static str,
    /// Board extras (bring-up, optional PMIC ROM entry).
    pub board: &'d mut dyn BoardDef,
    /// The board package's extension, which the start puts in the node's
    /// chain after the publisher and before the app's: it observes every
    /// event and answers the decision points before the app.
    pub board_extension: Option<BoardExtension>,
}

/// How the node identifies itself, and what the app hands DAGON (its
/// self-check, extensions and who confirms).
pub struct NodeConfig {
    /// HELLO mode: `payload::mode::APP` (ota_0/ota_1) or `AGENT` (factory).
    pub mode: u8,
    pub app: App,
    /// HELLO role: `payload::role::NODE`, or `HUB` for the 構成's
    /// coordinator ([`NodeConfig::hub`]).
    pub role: u8,
}

impl NodeConfig {
    /// App image (ota_0/ota_1): HELLO mode app.
    pub const fn app(app: App) -> Self {
        Self {
            mode: dagon_proto::payload::mode::APP,
            app,
            role: dagon_proto::payload::role::NODE,
        }
    }

    /// Factory recovery agent: HELLO mode agent, confirms without a check.
    pub const fn factory() -> Self {
        Self {
            mode: dagon_proto::payload::mode::AGENT,
            app: App::new(always),
            role: dagon_proto::payload::role::NODE,
        }
    }

    /// Answers HELLO as the node connected to the PC (`role::HUB`) when
    /// `hub`: the 構成's coordinator (wiring.rs `NODE.hub`).
    pub const fn hub(self, hub: bool) -> Self {
        Self {
            role: if hub {
                dagon_proto::payload::role::HUB
            } else {
                dagon_proto::payload::role::NODE
            },
            ..self
        }
    }
}

/// Proof that the RTC WDT runs; [`start`] requires it.
pub struct WatchdogArmed(());

/// Starts the RTC WDT with the trial period (`[watchdog] trial_ms`) right
/// away. Call it first, right after `esp_hal::init` (which stops every
/// watchdog), so an image that stalls before [`start`] still resets and, on
/// trial, rolls back. The link task restarts it only once, with the
/// confirmed period, when it knows the image is confirmed, and feeds it
/// only from then on.
pub fn arm_watchdog(rtc_timer: RTC_TIMER<'_>) -> WatchdogArmed {
    RtcWatchdog::new(Rtc::new(rtc_timer).rwdt).start(TRIAL_WDT_MS);
    WatchdogArmed(())
}

/// Version of the running image from the startup STATUS (its header in the
/// dagon partition); `None` before the link task has read it, or when the
/// running slot has no header.
pub fn running_version() -> Option<Version> {
    VERSION_KNOWN
        .load(Ordering::Acquire)
        .then(|| Version::from_raw(RUNNING_VERSION.load(Ordering::Acquire)))
}

static RUNNING_VERSION: AtomicU32 = AtomicU32::new(0);
static VERSION_KNOWN: AtomicBool = AtomicBool::new(false);

fn publish_startup(store: &mut Store) {
    let st = store.status();
    let has_header = st
        .slots
        .get(st.active as usize)
        .is_some_and(|s| s.digest16 != [0; 16]);
    if has_header {
        let v = st.slots[st.active as usize].version;
        RUNNING_VERSION.store(v.raw(), Ordering::Release);
        VERSION_KNOWN.store(true, Ordering::Release);
    }
}

/// The board definition of a board without extras (`board::PlainBoard`), for
/// `NodePeripherals::board` when the app wires the link itself, erasing in
/// `regions` (the node's generated wiring.rs `ERASE_REGIONS`). Call once;
/// a second call resets the chip (there is only one link task).
pub fn plain_board(
    regions: &'static [dagon_port::timeout::EraseRegion],
) -> &'static mut PlainBoard {
    static PLAIN: StaticCell<PlainBoard> = StaticCell::new();
    PLAIN
        .try_init(PlainBoard(regions))
        .unwrap_or_else(|| esp_hal::system::software_reset())
}

/// Milliseconds since boot, wrapping: the time base of [`Liveness`] deadlines
/// (the one the watchdog checks them against).
pub use crate::sys::now_ms;

/// What the link task starts with besides the peripherals.
struct Start {
    mode: u8,
    role: u8,
    confirm: Confirm,
    chain: NodeChain,
}

/// Starts the DAGON side: the link task on a high-priority interrupt
/// executor driven by software interrupt 1 (`esp_rtos::start` takes 0).
/// Call once, after `esp_rtos::start`. Returns the node's events (the
/// app's extensions in `cfg.app` see the same ones). If the flashed
/// partition table does not match, the task stops and the watchdog resets
/// the chip.
pub fn start(
    armed: WatchdogArmed,
    p: NodePeripherals<'static>,
    link_irq: FROM_CPU_INTR1<'static>,
    cfg: NodeConfig,
    liveness: &'static Liveness,
) -> AppEvents {
    start_links(armed, p, link_irq, cfg, liveness, Radio::default())
}

/// [`start`] with the wifi-tcp uplink besides the UART and USB ones: the
/// station starts first, on the app's thread-mode executor
/// (`wifi.station`); the TCP/IP stack then runs on the link executor. If
/// the Wi-Fi driver does not start, the node serves its other links.
#[cfg(feature = "wifi-tcp")]
pub fn start_wifi_tcp(
    armed: WatchdogArmed,
    p: NodePeripherals<'static>,
    link_irq: FROM_CPU_INTR1<'static>,
    cfg: NodeConfig,
    liveness: &'static Liveness,
    wifi: WifiPeripherals,
) -> AppEvents {
    let radio = crate::wifi::node_wifi::start(wifi);
    start_links(armed, p, link_irq, cfg, liveness, radio)
}

#[cfg(feature = "wifi-tcp")]
pub use crate::wifi::node_wifi::WifiPeripherals;

/// [`start`] with the ble uplink besides the UART and USB ones: the
/// controller and the GATT server run on the app's thread-mode executor
/// (`ble.station`), the link on the link executor. If the controller does
/// not start, the node serves its other links.
#[cfg(feature = "ble")]
pub fn start_ble(
    armed: WatchdogArmed,
    p: NodePeripherals<'static>,
    link_irq: FROM_CPU_INTR1<'static>,
    cfg: NodeConfig,
    liveness: &'static Liveness,
    ble: BlePeripherals,
) -> AppEvents {
    let radio = crate::ble::start(ble);
    start_links(armed, p, link_irq, cfg, liveness, radio)
}

#[cfg(feature = "ble")]
pub use crate::ble::BlePeripherals;

/// What the link task builds the radio uplink from, if any: the Wi-Fi
/// station's interface, or the ble link itself.
#[cfg(feature = "wifi-tcp")]
type Radio = Option<crate::wifi::node_wifi::Radio>;
#[cfg(feature = "ble")]
type Radio = Option<crate::ble::Ble>;
#[cfg(not(feature = "radio"))]
type Radio = NoRadio;
/// No radio: a build without a radio uplink.
#[cfg(not(feature = "radio"))]
#[derive(Default)]
struct NoRadio;

fn start_links(
    _armed: WatchdogArmed,
    mut p: NodePeripherals<'static>,
    link_irq: FROM_CPU_INTR1<'static>,
    cfg: NodeConfig,
    liveness: &'static Liveness,
    radio: Radio,
) -> AppEvents {
    static EXECUTOR: StaticCell<InterruptExecutor<1>> = StaticCell::new();
    static EVENTS: StaticCell<Events> = StaticCell::new();
    let now_us: fn() -> u64 = || {
        use dagon_events::Clock;
        EspClock.now_us()
    };
    let periods = Periods::new(TRIAL_WDT_MS, CONFIRMED_WDT_MS);
    let events = EVENTS.init(published(|| embassy_time::Instant::now().as_micros()));
    let board = p.board_extension.take();
    let (chain, events) = node_chain(
        events,
        board,
        cfg.app.exts,
        cfg.app.self_check,
        now_us,
        periods,
    );
    let start = Start {
        mode: cfg.mode,
        role: cfg.role,
        confirm: cfg.app.confirm,
        chain,
    };
    let spawner: SendSpawner = EXECUTOR
        .init(InterruptExecutor::new(link_irq))
        .start(LINK_PRIORITY);
    spawner.spawn(bootstrap(p, start, liveness, radio).expect("link bootstrap spawned once"));
    events
}

/// Hands the link task its peripherals on the link executor itself: the
/// link task holds non-`Send` state, so it is spawned from there.
#[embassy_executor::task]
async fn bootstrap(
    p: NodePeripherals<'static>,
    start: Start,
    liveness: &'static Liveness,
    radio: Radio,
) {
    // SAFETY: awaited inside an embassy task, so the context comes from the
    // embassy executor (the documented way to spawn on an InterruptExecutor).
    let spawner = unsafe { Spawner::for_current_executor() }.await;
    let air = air_link(radio, &spawner);
    spawner.spawn(link_task(p, start, liveness, air).expect("link task spawned once"));
    #[cfg(feature = "usb-reattach")]
    spawner.spawn(crate::usb_reattach::run().expect("re-attach spawned once"));
}

/// The radio uplink: the wifi-tcp link on its TCP/IP stack, which runs on
/// `spawner` (the link executor), or the ble link; `None` without a radio.
#[cfg(feature = "wifi-tcp")]
fn air_link(radio: Radio, spawner: &Spawner) -> Air {
    crate::wifi::node_wifi::link(radio?, spawner)
}
#[cfg(feature = "ble")]
fn air_link(radio: Radio, _: &Spawner) -> Air {
    radio
}
#[cfg(not(feature = "radio"))]
fn air_link(_: Radio, _: &Spawner) -> Air {
    NoAir
}

/// The radio uplink, if the build and the radio have one.
#[cfg(feature = "wifi-tcp")]
type Air = Option<crate::wifi::node_wifi::WifiTcp>;
#[cfg(feature = "ble")]
type Air = Option<crate::ble::Ble>;
#[cfg(not(feature = "radio"))]
type Air = NoAir;
/// No radio uplink: a build without one.
#[cfg(not(feature = "radio"))]
struct NoAir;

/// The next frame on the radio uplink; never, without one.
#[cfg(feature = "radio")]
async fn air_frame(air: &mut Air) -> Result<&[u8], links::LinkError> {
    match air {
        Some(l) => l.read_frame().await,
        None => core::future::pending().await,
    }
}
#[cfg(not(feature = "radio"))]
async fn air_frame(_: &mut Air) -> Result<&[u8], links::LinkError> {
    core::future::pending().await
}

/// The radio uplink's kind.
#[cfg(feature = "wifi-tcp")]
const AIR_KIND: Kind = Kind::WifiTcp;
#[cfg(feature = "ble")]
const AIR_KIND: Kind = Kind::Ble;

#[embassy_executor::task]
async fn link_task(
    p: NodePeripherals<'static>,
    start: Start,
    liveness: &'static Liveness,
    air: Air,
) {
    if let Some(link) = Link::new(p, start, liveness, air) {
        link.run().await;
    }
    // No link: the RTC WDT, already running, resets the chip.
}

type Wdt = TrialWatchdog<RtcWatchdog, EspClock>;

/// The slot store's handle on the trial watchdog the link task holds, and
/// on that task's lease.
#[derive(Clone, Copy)]
struct SharedWdt(&'static RefCell<Wdt>, Renewal);

impl Watchdog for SharedWdt {
    fn start(&mut self, timeout_ms: u32) {
        self.0.borrow_mut().start(timeout_ms);
    }
    fn feed(&mut self) {
        self.0.borrow_mut().feed();
    }
}

impl crate::store::StoreWatchdog for SharedWdt {
    fn erasing(&mut self, max_ms: u32) {
        self.0
            .borrow_mut()
            .erasing(self.1, max_ms, REQUEST_BUDGET_MS);
    }
}

#[cfg(not(feature = "stage0"))]
type Store = EspStore<EspFlash<'static, 'static>, EspBootSelect<'static, 'static>, SharedWdt>;
/// Under stage0: the shared log store over stage0's app log and APP slots,
/// each erase announced to the watchdog.
#[cfg(feature = "stage0")]
type Store = dagon_node::log_store::LogStore<
    crate::under_stage0::Announced<EspFlash<'static, 'static>, SharedWdt>,
    crate::under_stage0::UnderStage0,
>;
/// The session of a node served over [`LINKS`] links, numbered as [`Via`].
type Node = Agent<Store, NodeChain, Ed25519Compact, dagon_agent::writer::App, LINKS>;

#[cfg(not(feature = "stage0"))]
impl Otadata for EspBootSelect<'_, '_> {
    fn running(&self) -> u8 {
        self.current_slot()
    }
    fn entries(&self) -> Result<[[u8; ENTRY_LEN]; 2], StoreError> {
        EspBootSelect::entries(self).map_err(|_| StoreError::Flash)
    }
    fn set_next(&mut self, slot: u8) -> Result<(), StoreError> {
        BootSelectV::set_next(self, slot).map_err(|_| StoreError::Flash)
    }
    fn confirm(&mut self) -> Result<(), StoreError> {
        EspBootSelect::confirm(self).map_err(|_| StoreError::Flash)
    }
    fn withdraw(&mut self, slot: u8) -> Result<(), StoreError> {
        EspBootSelect::withdraw(self, slot).map_err(|_| StoreError::Flash)
    }
}

/// What ENTER_ROM's steps run on: both watchdogs and the board (method
/// 2). DAGON's `Recovery` paths are [`RomEntry`] over it.
struct RomBoard {
    swd: Swd,
    board: &'static mut dyn BoardDef,
    wdt: &'static RefCell<Wdt>,
}

impl rom::Steps for RomBoard {
    fn pmic(&self) -> bool {
        self.board.pmic_download_supported()
    }

    fn run(&mut self, step: Step) {
        match step {
            Step::StopWatchdogs => {
                self.wdt.borrow_mut().inner().stop();
                // `Swd::disable` turns the super watchdog's auto-feed on.
                self.swd.disable();
            }
            Step::ForceDownloadBoot => {
                LPWR::regs()
                    .option1()
                    .modify(|_, w| w.force_download_boot().set_bit());
            }
            Step::PmicDownload => self.board.pmic_download(),
            Step::Reset => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Via {
    Uart,
    Usb,
    #[cfg(feature = "radio")]
    Air,
}

/// The links the node is served over: the variants of [`Via`].
#[cfg(not(feature = "radio"))]
const LINKS: usize = 2;
#[cfg(feature = "radio")]
const LINKS: usize = 3;

impl Via {
    /// The link kind's code in events.
    fn code(self) -> u8 {
        match self {
            Via::Uart => Kind::Uart.code(),
            Via::Usb => Kind::UsbCdc.code(),
            #[cfg(feature = "radio")]
            Via::Air => AIR_KIND.code(),
        }
    }
}

/// The link task: the uplinks (common [`DagonLink`]s), the agent and
/// the trial watchdog.
struct Link {
    agent: Node,
    /// Whether each uplink (`Via` order) carries frames: up from its first
    /// frame, down when a reply cannot be sent on it.
    up: [bool; LINKS],
    wdt: &'static RefCell<Wdt>,
    /// The flash, for a conformance build's tests.
    #[cfg(feature = "conform")]
    storage: &'static RefCell<FlashStorage<'static>>,
    /// The conformance session: the test taken and the results.
    #[cfg(feature = "conform")]
    session: dagon_conform::node::Session,
    uart: links::Uart,
    usb: links::UsbCdc,
    air: Air,
    board: RomEntry<RomBoard>,
    lease: Lease,
}

/// The slot store over the flash: the otadata store behind the ESP-IDF 2nd
/// stage.
#[cfg(not(feature = "stage0"))]
fn open_store(
    storage: &'static RefCell<FlashStorage<'static>>,
    wdt: SharedWdt,
    regions: &'static [EraseRegion],
) -> Option<Store> {
    let boot = EspBootSelect::new(storage).ok()?;
    Some(EspStore::new(EspFlash::new(storage), boot, wdt, regions))
}

/// The slot store over the flash: under stage0, stage0's app log and APP
/// slots, the running slot the one the image was mapped from, and on the
/// stage0 port the boot core slots. REBOOT mode 1 hands over to the boot
/// core, which receives on UART0.
#[cfg(feature = "stage0")]
fn open_store(
    storage: &'static RefCell<FlashStorage<'static>>,
    wdt: SharedWdt,
    regions: &'static [EraseRegion],
) -> Option<Store> {
    use crate::under_stage0::{Announced, APP_LOG, APP_PLACES};
    let running = crate::boot::running_slot(storage).ok()?;
    let flash = Announced {
        flash: EspFlash::new(storage),
        wdt,
        regions,
    };
    let slots = dagon_core::boot::SlotLayout { slots: &APP_PLACES };
    let store = Store::load(flash, &APP_LOG, slots, regions, running)
        .ok()?
        .with_update_mode(true);
    // The boot core slots of the stage0 port, taken while the trial cell
    // holds (stage0 counts a core's starts in it).
    #[cfg(core_slot_bootcore)]
    let store = store.with_core_places(
        &crate::under_stage0::CORE_PLACES,
        &crate::under_stage0::CORE_LOG,
        cell_holds(),
    );
    Some(store)
}

/// Stage0's retained cell holds what is written to it
/// (`dagon_core::bootcore::cell_holds`).
#[cfg(all(feature = "stage0", core_slot_bootcore))]
fn cell_holds() -> bool {
    use crate::under_stage0::CELL;
    dagon_core::bootcore::cell_holds(
        // SAFETY: retained RTC slow memory words, read and written as
        // words; no app segment loads over them (`under_stage0::KEPT`).
        || CELL.map(|a| unsafe { core::ptr::read_volatile(a as *const u32) }),
        |i, w| unsafe { core::ptr::write_volatile(CELL[i] as *mut u32, w) },
    )
}

fn trying(store: &mut Store) -> bool {
    let st = store.status();
    st.slots
        .get(st.active as usize)
        .is_some_and(|s| s.state == SlotState::Trying)
}

impl Link {
    fn new(
        p: NodePeripherals<'static>,
        start: Start,
        liveness: &'static Liveness,
        air: Air,
    ) -> Option<Self> {
        static STORAGE: StaticCell<RefCell<FlashStorage<'static>>> = StaticCell::new();
        static WDT: StaticCell<RefCell<Wdt>> = StaticCell::new();
        // Armed by `arm_watchdog`; not restarted here (a start feeds it).
        let rtc = Rtc::new(p.rtc_timer);
        let rwdt = RtcWatchdog::new(rtc.rwdt);

        let storage = STORAGE.init(RefCell::new(FlashStorage::new(p.flash)));
        let wdt = WDT.init(RefCell::new(
            TrialWatchdog::new(rwdt, EspClock, CONFIRMED_WDT_MS).with_liveness(liveness),
        ));
        let regions = p.board.erase_regions();
        let lease = liveness.register_preempting()?;
        let mut store = open_store(storage, SharedWdt(wdt, lease.renewal()), regions)?;
        let trial = trying(&mut store);
        if trial {
            wdt.borrow_mut().begin_trial();
        } else {
            wdt.borrow_mut().end_trial();
        }
        publish_startup(&mut store);
        let mut agent = Node::with_links(
            crate::config_as(start.mode, crate::target_tag(p.target_tag), start.role),
            Ed25519Compact::new(crate::PUBKEY),
            store,
            start.chain,
        );
        agent.also_serves(rom::CMDS);
        // A measuring build's records in VERSION (`erase-time`,
        // `masked-time`): read over the node's own link.
        agent.report_measures(dagon_node::measured::insert);
        #[cfg(feature = "conform")]
        if crate::CONFORM_SCRATCH.is_some() {
            agent.also_serves(dagon_conform::node::CMDS);
        }
        let taken = Taken {
            // The SoC logs the cause of each reset itself: nothing to clear,
            // but the boot core's request for the app is a software reset
            // that carries the cause before it.
            reset: crate::reset::taken(EspReset.reset_cause()),
            // The trial watchdog never feeds while on trial; a confirmed
            // image runs the confirmed period.
            watchdog_ms: if trial {
                TRIAL_WDT_MS
            } else {
                CONFIRMED_WDT_MS
            },
            trial: TrialPolicy::NeverFeed,
        };
        // Board bring-up, once, before the links open and anything is
        // served; then the app's own confirm, if it asked.
        let id = p.board.id();
        let board = id.zip(p.board.bring_up_port());
        if !run_start(&mut agent, taken, board, start.confirm) {
            wdt.borrow_mut().end_trial();
        }
        let board = RomEntry(RomBoard {
            swd: rtc.swd,
            board: p.board,
            wdt,
        });
        let uart = links::Uart::new(p.uart.into_async());
        let usb = links::UsbCdc::new(UsbSerialJtag::new(p.usb_device).into_async());
        Some(Self {
            agent,
            up: [false; LINKS],
            wdt,
            #[cfg(feature = "conform")]
            storage,
            #[cfg(feature = "conform")]
            session: dagon_conform::node::Session::new(),
            uart,
            usb,
            air,
            board,
            lease,
        })
    }

    async fn run(mut self) {
        let mut req = [0u8; MAX_UART_FRAME];
        loop {
            self.wdt.borrow_mut().feed();
            let ev = select4(
                self.uart.read_frame(),
                self.usb.read_frame(),
                air_frame(&mut self.air),
                Timer::after(FEED_PERIOD),
            )
            .await;
            // The transfer's idle deadline runs on its own link only.
            self.agent.tick(Instant::now().as_micros());
            let (n, via) = match ev {
                Either4::First(Ok(f)) => (copy(&mut req, f), Via::Uart),
                Either4::Second(Ok(f)) => (copy(&mut req, f), Via::Usb),
                #[cfg(feature = "radio")]
                Either4::Third(Ok(f)) => (copy(&mut req, f), Via::Air),
                _ => continue,
            };
            if self.serve(&req[..n], via).await >= INTER_BYTE_TIMEOUT_MS {
                // Bytes that came in meanwhile wait in the FIFO and read as
                // one batch with one time: no partial frame may run across
                // that section.
                self.uart.drop_partial();
                self.usb.drop_partial();
                #[cfg(feature = "radio")]
                if let Some(t) = &mut self.air {
                    t.drop_partial();
                }
            }
        }
    }

    /// Answers one request; resets after the reply to REBOOT, switches to the
    /// ROM loader after the reply to ENTER_ROM if that reply left the node.
    /// Returns the longest synchronous section (ms) it ran.
    async fn serve(&mut self, frame: &[u8], via: Via) -> u32 {
        // Every request starts with a gated feed (execution model, section
        // 12, rule 4); on trial the trial watchdog feeds nothing.
        self.wdt.borrow_mut().feed();
        // Another TCP connection or BLE central: another requester, whose
        // session starts afresh (no HELLO, cached reply or transfer of the
        // last one).
        #[cfg(feature = "radio")]
        if matches!(via, Via::Air)
            && self.air.as_mut().is_some_and(|t| t.take_new_peer())
            && core::mem::take(&mut self.up[via as usize])
        {
            self.agent.link_down_on(via as usize, via.code(), NO_ADDR);
        }
        let start = now_ms();
        let up = &mut self.up[via as usize];
        if !*up {
            *up = true;
            self.agent.link_up(via.code(), NO_ADDR);
        }
        self.agent.request(frame, via.code());
        self.lease.busy(|| start, REQUEST_BUDGET_MS);
        self.lease.hold_cpu(start);
        let mut out = [0u8; REPLY_MAX];
        let decided = self.decide(frame, via, &mut out);
        let mut held = self.lease.release_cpu(now_ms());
        if let Some((n, then)) = decided {
            let sent = match via {
                Via::Uart => self.uart.write_frame(&out[..n]).await,
                Via::Usb => self.usb.write_frame(&out[..n]).await,
                #[cfg(feature = "radio")]
                Via::Air => match &mut self.air {
                    Some(t) => t.write_frame(&out[..n]).await,
                    None => Err(links::LinkError::Closed),
                },
            }
            .is_ok();
            if !sent {
                self.up[via as usize] = false;
                self.agent.link_down_on(via as usize, via.code(), NO_ADDR);
            } else {
                // The idle deadline runs from the reply: the request's own
                // work (an erase) is not silence.
                self.agent.reply_left(Instant::now().as_micros());
                #[cfg(feature = "erase-time")]
                dagon_node::erase_time::replied(u64::from(now_ms()));
                if let Some(status) = reply_status(&out[..n]) {
                    self.agent.replied(status, now_ms().wrapping_sub(start));
                }
            }
            held = held.max(self.after_reply(serve::next(then, sent)).await);
        }
        self.lease.idle();
        held
    }

    /// The synchronous part: the reply to send to the requester on `via`
    /// and what follows it.
    fn decide(
        &mut self,
        frame: &[u8],
        via: Via,
        out: &mut [u8; REPLY_MAX],
    ) -> Option<(usize, Then)> {
        let max = dagon_proto::max_payload::UART;
        let mut rom_reply = [0u8; rom::REPLY_LEN];
        if let Some((n, method)) = rom::enter_rom_request(frame, max, &self.board, &mut rom_reply) {
            out[..n].copy_from_slice(&rom_reply[..n]);
            return Some((n, method.map_or(Then::Nothing, Then::Rom)));
        }
        #[cfg(feature = "conform")]
        if let Some(n) = self.conform(frame, via, &mut out[..]) {
            return Some((n, Then::Nothing));
        }
        let agent = &mut self.agent;
        let mut refusal = [0u8; crate::REFUSAL_LEN];
        let st = agent.images().status();
        if let Some(n) = crate::refuse_set_pending_on_trial(st, frame, &mut refusal) {
            out[..n].copy_from_slice(&refusal[..n]);
            return Some((n, Then::Nothing));
        }
        let reply = agent.handle_on(via as usize, frame)?;
        let n = reply.frame.len();
        out.get_mut(..n)?.copy_from_slice(reply.frame);
        let then = if reply.reboot {
            Then::Reboot(reply.reboot_delay_ms)
        } else {
            Then::CheckTrial
        };
        Some((n, then))
    }

    /// Runs the step after a reply; returns how long it kept the CPU (ms).
    async fn after_reply(&mut self, next: Next) -> u32 {
        match next {
            Next::Stay => 0,
            Next::EnterRom(m) => enter_rom(m, &mut self.board),
            Next::RomReplyLost => {
                ROM_REPLY_LOST.fetch_add(1, Ordering::Relaxed);
                0
            }
            Next::Reset(ms) => self.reset_after(ms).await,
            Next::CheckTrial => {
                self.lease.hold_cpu(now_ms());
                let mut wdt = self.wdt.borrow_mut();
                if wdt.on_trial() && !self.agent.images().on_trial() {
                    wdt.end_trial();
                }
                drop(wdt);
                self.lease.release_cpu(now_ms())
            }
        }
    }

    /// Waits `ms` (capped below the watchdog period by the chain), idle
    /// and feeding, then resets.
    async fn reset_after(&mut self, ms: u32) -> ! {
        self.lease.idle();
        let until = Instant::now() + Duration::from_millis(ms.into());
        while Instant::now() < until {
            self.wdt.borrow_mut().feed();
            Timer::at(until.min(Instant::now() + FEED_PERIOD)).await;
        }
        self.agent.before_reboot();
        EspReset.reset()
    }

    /// CONF_LIST, CONF_RUN and CONF_RESULT in a conformance build, on the
    /// definition's scratch (`[conformance] scratch`: no image, header or
    /// selection data is there); without one the request falls through to
    /// the agent (E_UNSUPPORTED). The test CONF_RUN took runs first, when
    /// the next request arrives: CONF_RUN's answer has left by then.
    #[cfg(feature = "conform")]
    fn conform(&mut self, frame: &[u8], via: Via, out: &mut [u8]) -> Option<usize> {
        use crate::layout::REGIONS;
        use dagon_conform::node::NodeSetup;

        let max = dagon_proto::max_payload::UART;
        let (scratch, _) = crate::CONFORM_SCRATCH?;
        let setup = NodeSetup {
            declared: &REGIONS,
            scratch,
        };
        let mut flash = EspFlash::new(self.storage);
        let wdt = self.wdt;
        self.session
            .run_pending(&mut flash, &setup, &mut || wdt.borrow_mut().feed());
        let ceiling = self.agent.ceiling_on(via as usize).within(max);
        self.session.handle_frame(frame, ceiling, out)
    }
}

/// ENTER_ROM requests not acted on because their OK did not leave the node.
pub static ROM_REPLY_LOST: AtomicU32 = AtomicU32::new(0);

/// Room for the largest reply frame (agent STATUS 84 B, CONF_RESULT 93 B).
const REPLY_MAX: usize = 128;
#[cfg(feature = "conform")]
const _: () = assert!(dagon_conform::node::RESPONSE_MAX <= REPLY_MAX);

/// Copies a received frame out of its link (the link task answers on it).
fn copy(req: &mut [u8; MAX_UART_FRAME], f: &[u8]) -> usize {
    let n = f.len().min(MAX_UART_FRAME);
    req[..n].copy_from_slice(&f[..n]);
    n
}

/// Enters `method` through the `Recovery` port after the reply has been
/// sent (watchdogs off, the method), then resets: into the ROM loader if
/// the method took, otherwise back into the agent.
fn enter_rom(method: u8, paths: &mut impl Recovery) -> ! {
    paths.enter(method);
    esp_hal::system::software_reset()
}
