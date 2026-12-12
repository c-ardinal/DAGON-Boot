//! Starting DAGON on an STM32F401RE node: the board definition
//! ([`BoardDef`]), the slot store, taking over the watchdog, and the
//! serving loop of the DAGON link (an I2C target with the mailbox). A node
//! calls [`start`] with its [`App`] (self-check, extensions, who confirms)
//! and gets its published events back. The agent is the start's and its
//! serving task's only: no public function hands it out.
//!
//! The flash has one driver: the slot store holds one [`SharedFlash`]
//! handle on it, the serving loop another (a conformance build runs its
//! flash tests through it); both are used by the serving task only. No
//! flash operation runs with interrupts masked (the execution model of
//! site/src/content/docs/en/explanation/lifecycle-events.md): an erase or program stalls instruction
//! fetch for at most `ERASE_UNIT_MAX_MS` (the definition's longest sector
//! erase, 128 KiB; `ERASE_UNIT_MAX_MS_KNOWN` says whether it is checked
//! against the datasheet), below the confirmed IWDG period; every request starts
//! with a gated feed, and the own I2C address is NACKed while a request
//! runs, so the parent retries instead of meeting a stretched clock.
//!
//! Flash size is check-only: the layout is fixed (`layout`, the topology's
//! `f401-default` flash map) and needs [`MIN_FLASH_SIZE`] bytes.

use dagon_agent::{Agent, Config};
pub use dagon_core::log::LogError;
use dagon_ed25519::Ed25519Compact;
use dagon_events::Watchdog as Periods;
use dagon_format::header::{port_kind, target_tag, ImageHeader, HEADER_SIZE};
use dagon_format::Version;
use dagon_mcu_common::link::LinkError;
pub use dagon_node::hooks::{always, App, AppEvents, BoardCore, Confirm, NodeChain, SelfCheck};
use dagon_node::hooks::{
    node_chain, published, run_start, BoardExtension, Events, Taken, UserExtensions,
};
use dagon_node::serve::{serve as dagon_serve, Exit, ServeHost};
use dagon_port::{SlotStore, Watchdog};
use dagon_proto::max_payload;
use dagon_proto::payload::{mode, role};
use defmt::{info, warn};
use embassy_executor::Spawner;
use embassy_stm32::peripherals::{FLASH, IWDG};
use embassy_stm32::{pac, Peri, Peripherals};
use embassy_time::{Duration, Instant, Timer};
use static_cell::StaticCell;

use crate::flash::F401Flash;
use crate::layout::{self, MIN_FLASH_SIZE};
use crate::links;
use crate::store::KindSStore;
use crate::watchdog::{Guard, Iwdg, PeriodDog, Watch};
use dagon_port::timeout::EraseRegion;

pub use crate::links::I2cTarget;
pub type Store = KindSStore<SharedFlash>;
/// The agent of a node on this MCU; its chain holds the app's extensions
/// and CONFIRM check.
pub type AppAgent = Agent<Store, NodeChain, Ed25519Compact>;

/// The guard task [`start`] gives DAGON's serving task; the app's tasks
/// take the others.
pub const DAGON_TASK: usize = 0;
/// The first guard task of the app's own tasks.
pub const APP_TASKS: usize = DAGON_TASK + 1;

/// Liveness levels for a guard with DAGON's serving task and `N - 1` app
/// tasks in thread mode.
pub const fn levels<const N: usize>() -> [crate::watchdog::Level; N] {
    crate::watchdog::levels::<N>(APP_TASKS)
}

/// Slot this build is linked for (`slot-b`).
pub const ACTIVE: u8 = if cfg!(feature = "slot-b") { 1 } else { 0 };

/// Requests taking longer are timed on RTT (sizes the hub's wait windows).
const SLOW_REQUEST_MS: u64 = 20;
/// Feeding interval of [`start`]'s feeder.
pub const FEED_EVERY: Duration = Duration::from_millis(500);

/// What DAGON takes from the chip on every STM32F401RE node; `L` is the
/// board's DAGON link before it is opened ([`BoardDef::open_link`]).
pub struct DagonParts<L> {
    pub flash: Peri<'static, FLASH>,
    pub iwdg: Peri<'static, IWDG>,
    pub link: L,
}

/// A board with an STM32F401RE: on top of its [`BoardCore`] (identity,
/// flash size, bring-up, extension), its DAGON link and how the chip's
/// peripherals split between DAGON and the app. A board package (or a
/// generated `wiring.rs` for a board without one) implements both.
pub trait BoardDef: BoardCore {
    /// The DAGON link's peripherals and pins.
    type Link;
    /// Everything the app gets (pins and peripherals DAGON does not use).
    type UserIo;
    /// Splits the chip's peripherals.
    fn split(p: Peripherals) -> (DagonParts<Self::Link>, Self::UserIo);
    /// Opens the DAGON link: the I2C target at the node's 7-bit address
    /// `addr`, and its registers (the address is NACKed while a request
    /// runs).
    fn open_link(link: Self::Link, addr: u8) -> (I2cTarget, pac::i2c::I2c);
    /// The flash this board's nodes erase in: the erase regions its build
    /// generated (`ERASE_REGIONS` rows in a board package's def.rs, or in a
    /// node's wiring.rs), which are the board's `[flash] erase_regions`
    /// when it carries its own flash part, else the MCU's. Required, so no
    /// board leaves them out:
    /// `const ERASE_REGIONS: &'static [EraseRegion] = &EraseRegion::table(def::ERASE_REGIONS);`.
    /// The slot store plans every erase over these and the MCU's slot
    /// layouts.
    const ERASE_REGIONS: &'static [EraseRegion];
    /// Whether the node's boot core receives: it does on the board's DAGON
    /// I2C bus (`[[bus]]` with `dagon = true`, `DAGON_I2C_BUS` in a board
    /// package's def.rs and in a node's wiring.rs), and on nothing else.
    /// With it the app hands over to the boot core's update mode (REBOOT
    /// mode 1); without it the app refuses that with E_UNSUPPORTED, so a
    /// node would never wait in a boot core that cannot hear the hub. A
    /// board that leaves it out keeps that refusal.
    const BOOT_CORE_RECEIVES: bool = false;
}

/// A handle on the one flash driver (see the module docs).
pub type SharedFlash = dagon_mcu_common::shared::SharedFlash<F401Flash<'static>>;

/// Opens the slot store over the state log; returns it with the serving
/// loop's handle on the flash. Call once.
pub(crate) fn open_store(
    flash: Peri<'static, FLASH>,
    regions: &'static [EraseRegion],
    boot_core_receives: bool,
) -> Result<(Store, SharedFlash), LogError> {
    use dagon_mcu_common::shared::{driver, FlashDriver};
    static FLASH_DRIVER: StaticCell<FlashDriver<F401Flash<'static>>> = StaticCell::new();
    let driver = FLASH_DRIVER.init(driver(F401Flash::new(flash)));
    let flash = SharedFlash::new(driver, &layout::FLASH_REGIONS);
    let store = KindSStore::load(flash, &layout::LOG, layout::SLOTS, regions, ACTIVE)?
        .with_cores(&layout::CORE_SLOTS, crate::trial::holds())
        .with_update_mode(boot_core_receives);
    Ok((store, flash))
}

/// The running image's own header.
pub fn own_header(store: &mut Store) -> Option<[u8; HEADER_SIZE]> {
    let mut h = [0u8; HEADER_SIZE];
    store.read_header(ACTIVE, &mut h).ok().map(|_| h)
}

/// The running image's version (default if its header is unreadable).
pub fn own_version(store: &mut Store) -> Version {
    own_header(store)
        .and_then(|h| ImageHeader::parse(&h).ok())
        .map(|h| h.version)
        .unwrap_or_default()
}

/// Whether the running image is on trial.
pub fn on_trial(store: &Store) -> bool {
    store.log_state().trying(ACTIVE)
}

/// The IWDG period the app keeps: the boot core's for this boot (trial or
/// confirmed), or the conformance build's.
pub fn watchdog_period_ms(on_trial: bool) -> u32 {
    if cfg!(feature = "conform") {
        conform::WDT_MS
    } else if on_trial {
        layout::TRIAL_WDT_MS
    } else {
        layout::CONFIRMED_WDT_MS
    }
}

/// Takes over the IWDG with `period_ms` and hands it to `guard`, which
/// learns whether the image runs on trial.
pub fn install_watchdog<const N: usize>(
    iwdg: Peri<'static, IWDG>,
    guard: &Guard<N>,
    period_ms: u32,
    store: &Store,
) {
    let mut iwdg = Iwdg::new(iwdg);
    Watchdog::start(&mut iwdg, period_ms);
    let dog = PeriodDog::new(iwdg, watchdog_period_ms(true), watchdog_period_ms(false));
    guard.install(dog, on_trial(store));
}

/// The agent configuration of a node on this MCU reached over I2C. `tag`
/// is the node's image target tag.
pub fn config(tag: &str) -> Config {
    Config {
        mcu_id: layout::MCU_ID,
        port_kind: port_kind::SELF_BOOT,
        target_tag: target_tag(tag),
        role: role::NODE,
        mode: mode::APP,
        max_payload: max_payload::I2C as u16,
        trial_attempts: crate::TRIAL_ATTEMPTS,
    }
}

/// The agent over `store`, with the app layer's chain: the published
/// events, the board's extension `board`, the app's extensions `exts` and
/// `self_check` as the CONFIRM decision; returns it with the app's read
/// access to the events. Only [`start`] holds the agent. Call
/// once.
fn agent(
    tag: &str,
    store: Store,
    board: Option<BoardExtension>,
    exts: Option<UserExtensions>,
    self_check: fn() -> bool,
) -> (AppAgent, AppEvents) {
    static EVENTS: StaticCell<Events> = StaticCell::new();
    let periods = Periods::new(layout::TRIAL_WDT_MS, layout::CONFIRMED_WDT_MS);
    let now_us: fn() -> u64 = || Instant::now().as_micros();
    let events = EVENTS.init(published(now_us));
    let (chain, reader) = node_chain(events, board, exts, self_check, now_us, periods);
    let verifier = Ed25519Compact::new(crate::PUBKEY);
    let mut agent = Agent::new(config(tag), verifier, store, chain);
    // What a measuring stage0 or boot core left, and this build's records,
    // in VERSION.
    dagon_node::measured::take_boot(
        crate::trial::measure_cell::read,
        crate::trial::measure_cell::write,
    );
    agent.report_measures(dagon_node::measured::insert);
    #[cfg(feature = "conform")]
    agent.also_serves(dagon_conform::node::CMDS);
    (agent, reader)
}

/// Starts DAGON: opens the store, takes over the watchdog, opens the link,
/// spawns the serving task (guard task [`DAGON_TASK`]; declare it
/// `Preempting`) on DAGON's high-priority executor (`crate::exec`) and the
/// feeder on `spawner` (the app's executor). Before the link serves, the
/// board's bring-up runs and, with [`Confirm::Own`], the app's trial is
/// confirmed ([`run_start`]). `tag` is the node's image target tag;
/// `app` holds the self-check, the app's extensions and who confirms;
/// `addr` is the node's I2C target address (its end in the topology,
/// `LINK_ADDR` of the generated wiring, else its board's default).
/// Returns the app's read access to the node's events. Fails if the state
/// log is unreadable (nothing is started then; the watchdog resets the
/// chip).
pub fn start<B: BoardDef, const N: usize>(
    spawner: Spawner,
    parts: DagonParts<B::Link>,
    guard: &'static Guard<N>,
    tag: &str,
    app: App,
    uplink: links::Kind,
    addr: u8,
) -> Result<AppEvents, LogError> {
    // The only uplink this MCU offers (`require_uplink` checks it at
    // compile time): the board's I2C target.
    assert!(uplink == links::Kind::I2c, "uplink: only i2c on this MCU");
    let task = DAGON_TASK;
    const {
        assert!(
            B::FLASH_SIZE >= MIN_FLASH_SIZE,
            "the DAGON F401 layout needs 512 KiB of flash"
        )
    };
    #[cfg(feature = "masked-time")]
    guard.time_masking(|| embassy_time::Instant::now().as_micros());
    #[cfg(feature = "erase-time")]
    crate::erase_clock::start();
    let (store, flash) = open_store(parts.flash, B::ERASE_REGIONS, B::BOOT_CORE_RECEIVES)?;
    let period = watchdog_period_ms(on_trial(&store));
    install_watchdog(parts.iwdg, guard, period, &store);
    let taken = Taken {
        reset: crate::reset::take(),
        watchdog_ms: period,
        trial: guard.trial_policy(),
    };
    let (mut agent, events) = agent(tag, store, B::extension(), app.exts, app.self_check);
    let board = B::bring_up_port().map(|p| (B::BOARD_ID, p));
    guard.set_trial(run_start(&mut agent, taken, board, app.confirm));
    let (target, regs) = B::open_link(parts.link, addr);
    let link = links::I2c::new(target, regs);
    let high = crate::exec::start();
    high.spawn(serve(agent, flash, link, guard, task).expect("task pool"));
    spawner.spawn(feed(guard).expect("task pool"));
    Ok(events)
}

#[embassy_executor::task]
async fn feed(watch: &'static dyn Watch) -> ! {
    loop {
        watch.feed();
        Timer::after(FEED_EVERY).await;
    }
}

/// The serving loop over the I2C target link (the generic loop of
/// `dagon_node::serve`). Requests are handled synchronously with the
/// own address NACKed, so a hub poll during an erase or write never meets
/// a stretched clock (instruction fetch from flash stalls while it is
/// busy). Run it on an executor that preempts the app's (guard task
/// `task` at preempting level) when the app has long-running work. A
/// reboot waits the delay `allow_reboot_now` asked for, idle under the
/// guard, then resets.
#[embassy_executor::task]
async fn serve(
    mut agent: AppAgent,
    flash: SharedFlash,
    link: links::I2c,
    watch: &'static dyn Watch,
    task: usize,
) -> ! {
    let mut host = Host {
        watch,
        task,
        flash,
        started: Instant::now(),
        session: conform::Session::new(),
        out: [0; conform::OUT_MAX],
    };
    // An `erase-time` build notes each reply sent whole: the end of the
    // recovery after an erase.
    #[cfg(not(feature = "erase-time"))]
    let mut link = link;
    #[cfg(feature = "erase-time")]
    let mut link = dagon_node::erase_time::Replies::new(link, || Instant::now().as_millis());
    loop {
        if dagon_serve(&mut link, &mut agent, &mut host).await == Exit::Reboot {
            host.watch.reboot();
        }
    }
}

/// The serving loop's view of this node.
struct Host {
    watch: &'static dyn Watch,
    task: usize,
    flash: SharedFlash,
    started: Instant,
    session: conform::Session,
    out: [u8; conform::OUT_MAX],
}

impl ServeHost<Store, NodeChain, Ed25519Compact> for Host {
    fn now_ms(&self) -> u64 {
        Instant::now().as_millis()
    }
    fn idle(&mut self) {
        self.watch.idle(self.task);
    }
    fn busy(&mut self) {
        self.watch.busy(self.task);
    }
    fn feed(&mut self) {
        self.watch.feed();
    }
    fn on_request(&mut self) {
        self.started = Instant::now();
    }
    fn intercept(&mut self, agent: &mut AppAgent, request: &[u8]) -> Option<&[u8]> {
        let n = conform::serve(
            &mut self.session,
            &mut self.flash,
            agent.ceiling(),
            request,
            &mut self.out,
            self.watch,
            self.task,
        )?;
        Some(&self.out[..n])
    }
    fn after(&mut self, agent: &mut AppAgent, cmd: u8) {
        self.watch.set_trial(agent.images().on_trial());
        let ms = self.started.elapsed().as_millis();
        if ms >= SLOW_REQUEST_MS {
            info!("cmd {=u8:#04x}: {} ms", cmd, ms);
        }
    }
    fn on_error(&mut self, e: LinkError) {
        warn!("i2c: {}", defmt::Debug2Format(&e));
    }
    async fn wait_ms(&mut self, ms: u32) {
        Timer::after_millis(ms.into()).await;
    }
}

/// Conformance build (`conform`): dagon-conform's session answers
/// CONF_LIST, CONF_RUN and CONF_RESULT in front of the agent and runs the
/// node-side tests.
#[cfg(feature = "conform")]
mod conform {
    use super::*;
    pub use dagon_conform::node::Session;
    use dagon_conform::node::{NodeSetup, RESPONSE_MAX};

    /// IWDG timeout for this build. The HAL assumes a 32 kHz LSI; the F401's
    /// LSI may run at up to 47 kHz, which shortens this to about 8.2 s, still
    /// above the 4 s a 128 KiB sector erase may take between two feeds.
    pub const WDT_MS: u32 = 12_000;
    const _: () = assert!(
        WDT_MS >= crate::WATCHDOG_RANGE_MS.0 && WDT_MS <= crate::WATCHDOG_RANGE_MS.1,
        "the conformance IWDG period is outside [watchdog] range_ms"
    );
    pub const OUT_MAX: usize = RESPONSE_MAX;

    /// Answers a conformance request into `out`; `None` for any other
    /// frame. The test CONF_RUN took runs first, when the next request
    /// arrives: an I2C answer waits in the mailbox until the hub reads it,
    /// which the serving loop does between requests, so CONF_RUN's answer
    /// has left by then.
    pub fn serve(
        session: &mut Session,
        flash: &mut SharedFlash,
        ceiling: dagon_proto::handler::Ceiling,
        request: &[u8],
        out: &mut [u8; OUT_MAX],
        watch: &dyn Watch,
        task: usize,
    ) -> Option<usize> {
        let setup = NodeSetup {
            declared: &layout::FLASH_REGIONS,
            scratch: crate::conform_scratch(),
        };
        let ceiling = ceiling.within(max_payload::I2C);
        // Long tests feed through this hook and count as progress.
        let mut feed = || watch.progress(task);
        session.run_pending(flash, &setup, &mut feed);
        session.handle_frame(request, ceiling, out)
    }
}

#[cfg(not(feature = "conform"))]
mod conform {
    use super::*;

    pub const WDT_MS: u32 = 0;
    pub const OUT_MAX: usize = 0;

    pub struct Session;

    impl Session {
        pub const fn new() -> Self {
            Session
        }
    }

    pub fn serve(
        _: &mut Session,
        _: &mut SharedFlash,
        _: dagon_proto::handler::Ceiling,
        _: &[u8],
        _: &mut [u8; OUT_MAX],
        _: &dyn Watch,
        _: usize,
    ) -> Option<usize> {
        None
    }
}
