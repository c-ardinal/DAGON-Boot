//! SimNode: one board running dagon-agent over a SimStore, with its boot
//! decision at reset, an I2C target mailbox, the ROM loader (BOOT0 high) and
//! a configurable behaviour for images running on trial.

use crate::esp_rom::SimEspRom;
use crate::flash::SimFlash;
use crate::rom::SimRom;
use crate::store::{Boot, Layout, SimStore};
use dagon_port::{SlotStore, StoreError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard};

use dagon_agent::snapshot::AppSnapshot;
use dagon_agent::update_mode::EXIT_IDLE_MS;
use dagon_agent::writer::BootCore;
use dagon_agent::{Agent, Config};
use dagon_ed25519::Ed25519Compact;
use dagon_events::{
    compose, Bounds, Composed, Ctx, Extension, Health, Layer, Nop, Published, Reader, TrialInfo,
    Watchdog,
};
use dagon_format::statelog::slot;
use dagon_port::BusError;
use dagon_proto::mailbox::{State, STATE_LEN};
use dagon_proto::payload::{mode, role, EnterRom, SlotState, StatusResp};
use dagon_proto::{finish, flags, frame_len, max_payload, Cmd, Frame, Status, HEADER_LEN};

/// How an image running on trial behaves (confirmed images always work).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TrialApp {
    /// Answers and lets CONFIRM through.
    #[default]
    Confirms,
    /// Answers, but its self-check refuses CONFIRM.
    NeverConfirms,
    /// Answers; its self-check passes only this many ms after boot (an app
    /// whose tasks are still starting).
    ConfirmsAfter(u64),
    /// Resets right after start.
    CrashesAtBoot,
    /// Runs but never answers on the link.
    Silent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    /// Application running from this slot (`0xFF`: hub firmware without a
    /// recorded image).
    App(u8),
    /// ROM loader (BOOT0 was high at reset, or the chip switched itself
    /// to its serial loader on ENTER_ROM).
    Rom,
    /// NRST held low.
    Held,
    /// Nothing valid to run.
    Dead,
    /// The boot core serves its session in this HELLO mode
    /// (`payload::mode::UPDATE`: the app handed over; `RECOVERY`: no app
    /// to start), as `dagon_agent::update_mode::serve_in` does.
    BootCore(u8),
    /// Power was lost; see [`SimNode::power_on`].
    Off,
}

/// The simulated app's answer to `self_check`, set by the node as its
/// trial behaviour asks.
#[derive(Clone, Default)]
pub struct SimCheck(Arc<AtomicBool>);

impl SimCheck {
    fn set(&self, healthy: bool) {
        self.0.store(healthy, Ordering::Relaxed);
    }
}

impl Extension for SimCheck {
    fn id(&self) -> &'static str {
        "sim-app"
    }

    fn self_check(&mut self, _: &TrialInfo, _: &Ctx<'_>) -> Option<Health> {
        Some(if self.0.load(Ordering::Relaxed) {
            Health::Healthy
        } else {
            Health::Unhealthy
        })
    }
}

/// The app layer's chain of a simulated node.
pub type SimChain = Composed<&'static Published<AppSnapshot, 8>, Nop, SimCheck, fn() -> u64>;

/// The chain of a simulated node, made once with the node: its resets
/// restart the agent over the same chain, as the publisher outlives the
/// simulated app.
fn chain(check: SimCheck) -> SimChain {
    let events: &'static mut Published<AppSnapshot, 8> = Box::leak(Box::new(Published::new()));
    let now: fn() -> u64 = || 0;
    compose(
        Layer::App,
        events,
        Nop,
        check,
        Bounds::new(now, Watchdog::new(TRIAL_WDT_MS, TRIAL_WDT_MS)),
    )
}

/// The boot core's layer chain: no app events, no extensions.
type CoreChain = Composed<&'static Published<(), 4>, Nop, Nop, fn() -> u64>;

/// The boot core's session over the node's store.
type CoreAgent = Agent<SimStore, CoreChain, Ed25519Compact, BootCore>;

fn core_chain() -> CoreChain {
    let events: &'static mut Published<(), 4> = Box::leak(Box::new(Published::new()));
    let now: fn() -> u64 = || 0;
    compose(
        Layer::Boot,
        events,
        Nop,
        Nop,
        Bounds::new(now, Watchdog::new(TRIAL_WDT_MS, TRIAL_WDT_MS)),
    )
}

/// Trial watchdog period of the simulated layer (the default of
/// [`SimNode::trial_wdt_ms`]).
const TRIAL_WDT_MS: u32 = 10_000;

pub struct SimNode {
    agent: Agent<SimStore, SimChain, Ed25519Compact>,
    /// The boot core's session while [`Run::BootCore`] (made at its start,
    /// gone at the next reset).
    core: Option<CoreAgent>,
    /// When the boot core last served a request.
    core_served_ms: u64,
    /// What the app's display tasks read.
    events: Reader<AppSnapshot, 8>,
    /// The board's own handle on the flash the agent's store uses: its
    /// boot core, ROM loader and power.
    store: SimStore,
    check: SimCheck,
    cfg: Config,
    pub i2c_addr: Option<u8>,
    pub trial_app: TrialApp,
    /// A trial image not confirmed this long after boot is reset (trial
    /// watchdog).
    pub trial_wdt_ms: u64,
    /// 3-byte state reads answered BUSY before a response becomes READY.
    pub busy_reads: u32,
    /// Commands this node's agent was built before: it answers them
    /// `Unsupported`, as such an agent does.
    pub predates: Vec<u8>,
    pub rom: SimRom,
    /// Where its ROM loader answers on I2C: its MCU definition's
    /// `[rom_i2c] addr` (`None`: its MCU has none).
    pub rom_addr: Option<u8>,
    /// The ROM serial loader on its UART, while the chip is in download
    /// mode.
    esp_rom: Option<SimEspRom>,
    /// What the loader sent before it restarted the chip, still on the
    /// line.
    raw_sent: Vec<u8>,
    /// The ENTER_ROM methods its firmware takes: its MCU definition's
    /// `[[rom_entry]]`.
    rom_methods: Vec<u8>,
    run: Run,
    on_trial: bool,
    nrst_low: bool,
    boot0: bool,
    booted_ms: u64,
    boots: u32,
    mailbox: Option<Vec<u8>>,
    busy_left: u32,
    reboot_after_read: bool,
}

impl SimNode {
    /// Powers up and boots whatever the flash holds; its boot stages and
    /// its agent verify images under `pubkey`.
    pub fn new(cfg: Config, pubkey: [u8; 32], flash: SimFlash, layout: Layout) -> Self {
        let mut store = SimStore::new(flash, layout, pubkey);
        store.stage0_node = Some((cfg.mcu_id, cfg.target_tag));
        let check = SimCheck::default();
        let app = chain(check.clone());
        let events = app.reader();
        let mut n = SimNode {
            agent: Agent::new(cfg.clone(), Ed25519Compact::new(pubkey), store.clone(), app),
            events,
            core: None,
            core_served_ms: 0,
            store,
            check,
            cfg,
            i2c_addr: None,
            trial_app: TrialApp::default(),
            trial_wdt_ms: TRIAL_WDT_MS.into(),
            busy_reads: 1,
            predates: Vec::new(),
            rom: SimRom::default(),
            rom_addr: layout.definition().rom_i2c.as_ref().map(|r| r.addr),
            esp_rom: None,
            raw_sent: Vec::new(),
            rom_methods: layout
                .definition()
                .rom_entries
                .iter()
                .map(|e| e.method)
                .collect(),
            run: Run::Dead,
            on_trial: false,
            nrst_low: false,
            boot0: false,
            booted_ms: 0,
            boots: 0,
            mailbox: None,
            busy_left: 0,
            reboot_after_read: false,
        };
        n.reset(0);
        n
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The reply to the last request left at `now_ms` (after the node's own
    /// work on it): its boot core keeps the transfer, and update mode its
    /// stay, from then ([`Agent::reply_left`]).
    pub fn reply_left(&mut self, now_ms: u64) {
        if let Some(core) = self.core.as_mut() {
            core.reply_left(now_ms * 1_000);
            self.core_served_ms = self.core_served_ms.max(now_ms);
        }
    }

    /// Worst-case ms the erase for transfer `begin` takes on this node: the
    /// erase its MCU definition plans for it, each unit at its
    /// `unit_max_ms` (the wait a host allows, less its margin); 0 for a
    /// transfer the definition plans none for (the node refuses it).
    pub fn erase_ms(&self, begin: &dagon_proto::payload::XferBegin) -> u32 {
        let Some(layout) = self.store.layout.definition().erase_layout() else {
            return 0;
        };
        let body = begin.body_len().unwrap_or(0);
        layout
            .plan(begin.target, begin.slot, u32::from(begin.hdr_len), body)
            .map_or(0, |p| p.map(|op| op.max_ms).sum())
    }

    /// What a display task of the node's app reads now.
    pub fn app_snapshot(&self) -> AppSnapshot {
        self.events.latest().map(|l| l.state).unwrap_or_default()
    }

    pub fn run(&self) -> Run {
        self.run
    }

    /// Resets seen so far (each one is a boot decision).
    pub fn boots(&self) -> u32 {
        self.boots
    }

    /// The board's handle on the slot store's flash (provisioning, the
    /// boot core's view).
    pub fn store(&mut self) -> &mut SimStore {
        &mut self.store
    }

    pub fn flash(&self) -> MutexGuard<'_, SimFlash> {
        self.store.flash()
    }

    pub fn status(&mut self) -> StatusResp {
        self.store.status()
    }

    /// Writes the first install's boot core ([`SimStore::first_core`],
    /// signed by `sign`) into boot core slot A, as the factory does before
    /// [`SimNode::provision`]; nothing on a layout with no boot core slots.
    pub fn provision_core(
        &mut self,
        sign: impl FnOnce(&[u8]) -> [u8; 64],
    ) -> Result<(), StoreError> {
        match self.store.first_core(sign) {
            Some(core) => self.store.provision_core(&core),
            None => Ok(()),
        }
    }

    /// Writes a factory image into slot A as provisioned and confirmed, then
    /// resets.
    pub fn provision(&mut self, image: &[u8], now_ms: u64) -> Result<(), StoreError> {
        self.store.provision(slot::A, image)?;
        self.reset(now_ms);
        Ok(())
    }

    /// Reset: BOOT0 high starts the ROM loader, otherwise the boot decision
    /// runs. RAM state (agent session, mailbox) is lost.
    pub fn reset(&mut self, now_ms: u64) {
        self.boots += 1;
        self.esp_rom = None;
        self.raw_sent.clear();
        self.core = None;
        self.reboot_after_read = false;
        self.busy_left = 0;
        self.check.set(true);
        self.booted_ms = now_ms;
        self.on_trial = false;
        self.run = if !self.flash().is_powered() {
            Run::Off
        } else if self.nrst_low {
            Run::Held
        } else if self.boot0 {
            self.rom.restart(now_ms);
            Run::Rom
        } else {
            self.start(now_ms)
        };
        // The app starts over the store as the boot core left it.
        self.agent.restart();
    }

    /// The boot core's start: update mode when the app handed over
    /// (consuming its UPDATE_STAY), else the boot decision.
    fn start(&mut self, now_ms: u64) -> Run {
        let core = self.store.start_core();
        if !self.flash().is_powered() {
            return Run::Off;
        }
        if core && self.store.take_stay() {
            return self.serve_core(mode::UPDATE, now_ms);
        }
        let mut core = Some(core);
        match self.boot_app(&mut core) {
            // `core`: the boot core of the reset that found nothing.
            Run::Dead | Run::App(slot::NONE)
                if core == Some(true) && self.store.boot_core_receives() =>
            {
                self.serve_core(mode::RECOVERY, now_ms)
            }
            run => run,
        }
    }

    fn serve_core(&mut self, in_mode: u8, now_ms: u64) -> Run {
        let cfg = Config {
            mode: in_mode,
            ..self.cfg.clone()
        };
        self.store.run_no_app();
        let verifier = Ed25519Compact::new(self.store.pubkey());
        self.core = Some(Agent::for_writer(
            cfg,
            verifier,
            self.store.clone(),
            core_chain(),
        ));
        self.core_served_ms = now_ms;
        Run::BootCore(in_mode)
    }

    /// The boot decision at each reset until an app runs (an app on trial
    /// that crashes resets again); `core`: stage0's choice for the first
    /// one, then for the last one made.
    fn boot_app(&mut self, core: &mut Option<bool>) -> Run {
        for _ in 0..=self.store.layout.trial_attempts() + 1 {
            let chosen = match *core {
                Some(c) => c,
                None => self.store.start_core(),
            };
            *core = Some(chosen);
            let boot = self.store.boot_with(chosen);
            if !self.flash().is_powered() {
                return Run::Off;
            }
            let Boot::Run(s) = boot else {
                return self.idle_firmware();
            };
            self.on_trial = self.status().slots[s as usize].state == SlotState::Trying;
            if self.on_trial && self.trial_app == TrialApp::CrashesAtBoot {
                self.boots += 1;
                *core = None;
                continue;
            }
            self.check.set(
                !(self.on_trial
                    && matches!(
                        self.trial_app,
                        TrialApp::NeverConfirms | TrialApp::ConfirmsAfter(_)
                    )),
            );
            return Run::App(s);
        }
        self.idle_firmware()
    }

    /// The hub's firmware answers on USB even with no recorded image.
    fn idle_firmware(&self) -> Run {
        if self.cfg.role == role::HUB {
            Run::App(slot::NONE)
        } else {
            Run::Dead
        }
    }

    pub fn set_nrst_low(&mut self, low: bool, now_ms: u64) {
        let was = self.nrst_low;
        self.nrst_low = low;
        if low {
            self.run = Run::Held;
        } else if was {
            self.reset(now_ms);
        }
    }

    /// VERSION reports `i` as the node's isolation value.
    pub fn set_isolation(&mut self, i: Option<dagon_proto::payload::Isolation>) {
        self.store.set_isolation(i);
    }

    pub fn set_boot0(&mut self, high: bool) {
        self.boot0 = high;
    }

    pub fn boot0(&self) -> bool {
        self.boot0
    }

    /// Restores power after a cut and boots.
    pub fn power_on(&mut self, now_ms: u64) {
        self.flash().power_on();
        self.store.power_lost();
        self.reset(now_ms);
    }

    /// Advances time: notices a power cut and fires the trial watchdog.
    pub fn tick(&mut self, now_ms: u64) {
        if !matches!(self.run, Run::Off) && !self.flash().is_powered() {
            self.run = Run::Off;
            return;
        }
        if let Some(core) = self.core.as_mut() {
            core.tick(now_ms * 1_000);
        }
        if self.run == Run::BootCore(mode::UPDATE)
            && now_ms.saturating_sub(self.core_served_ms) >= u64::from(EXIT_IDLE_MS)
        {
            self.reset(now_ms);
            return;
        }
        if !matches!(self.run, Run::App(_)) || !self.on_trial {
            return;
        }
        if now_ms.saturating_sub(self.booted_ms) < self.trial_wdt_ms {
            return;
        }
        let st = self.status();
        if st
            .slots
            .get(st.active as usize)
            .is_some_and(|s| s.state == SlotState::Trying)
        {
            self.reset(now_ms);
        } else {
            self.on_trial = false;
        }
    }

    /// A node this one relays to answered: its agent records the peer
    /// (`dagon_agent::Agent::peer_answered`).
    pub fn peer_answered(&mut self, link: u8, addr: u8) -> bool {
        self.agent.peer_answered(link, addr)
    }

    /// The peers its state log records (`dagon_agent::Agent::peers`).
    pub fn peers(&mut self) -> Option<dagon_proto::payload::PeerLog> {
        self.agent.peers()
    }

    /// The node answers the commands of `front` before its agent does (a
    /// relay's): its agent's HELLO and CAPS name them too.
    pub fn also_serves(&mut self, front: dagon_proto::payload::CmdSet) {
        self.agent.also_serves(front);
    }

    /// The most payload bytes an answer to this node's requester may
    /// have (`Agent::ceiling`).
    pub fn ceiling(&self) -> dagon_proto::handler::Ceiling {
        self.agent.ceiling()
    }

    /// Whether the application answers on its link right now.
    pub fn responsive(&self) -> bool {
        match self.run {
            Run::App(_) => !(self.on_trial && self.trial_app == TrialApp::Silent),
            Run::BootCore(_) => true,
            _ => false,
        }
    }

    /// Whether it answers a request arriving at `now_ms`.
    pub fn answers_at(&mut self, now_ms: u64) -> bool {
        self.tick(now_ms);
        self.responsive()
    }

    /// Whether its boot core serves (update or recovery mode): no app runs,
    /// so nothing is relayed.
    pub fn in_boot_core(&self) -> bool {
        matches!(self.run, Run::BootCore(_))
    }

    /// One request, one response, no reboot yet. `None`: no answer.
    fn serve(&mut self, request: &[u8], now_ms: u64) -> Option<(Vec<u8>, bool)> {
        self.tick(now_ms);
        if !self.responsive() {
            return None;
        }
        if let (true, TrialApp::ConfirmsAfter(ms)) = (self.on_trial, self.trial_app) {
            self.check.set(now_ms.saturating_sub(self.booted_ms) >= ms);
        }
        let reply = if let Some(core) = self.core.as_mut() {
            self.core_served_ms = now_ms;
            core.handle(request).map(|r| (r.frame.to_vec(), r.reboot))
        } else {
            if let Some(old) = self.predated(request) {
                return Some((old, false));
            }
            self.agent
                .handle(request)
                .map(|r| (r.frame.to_vec(), r.reboot))
        };
        if !self.flash().is_powered() {
            self.run = Run::Off;
            return None;
        }
        reply
    }

    /// The `Unsupported` reply to a request in [`SimNode::predates`].
    fn predated(&self, request: &[u8]) -> Option<Vec<u8>> {
        let (f, _) = Frame::decode(request, max_payload::USB).ok()?;
        if !self.predates.contains(&f.cmd) || f.flags & flags::RESP != 0 {
            return None;
        }
        let mut out = vec![0u8; frame_len(1)];
        out[HEADER_LEN] = Status::Unsupported as u8;
        finish(&mut out, flags::RESP, f.seq, f.cmd, 1).ok()?;
        Some(out)
    }

    /// This node, as a relay, drove the lines of the recovery target on
    /// link `link` (`Agent::child_control`).
    pub fn child_control(&mut self, link: u8, nrst: u8, boot0: u8) {
        // The request arrived over the PC link, which the simulation
        // models as USB CDC and reports up no earlier than here.
        if !self.agent.pc_is_up() {
            self.agent.pc_up(dagon_port::LinkKind::UsbCdc.code(), 0);
        }
        self.agent.child_control(link, nrst, boot0);
    }

    /// Stream links (UART, USB): returns the response frame; a REBOOT reply
    /// is sent before the reset.
    pub fn handle_frame(&mut self, request: &[u8], now_ms: u64) -> Option<Vec<u8>> {
        if let Some(reply) = self.enter_rom(request, now_ms) {
            return Some(reply);
        }
        let (frame, reboot) = self.serve(request, now_ms)?;
        if reboot {
            self.reset(now_ms);
        }
        Some(frame)
    }

    /// The I2C mailbox: returns the response frame; a REBOOT resets the
    /// node once its reply was read ([`SimNode::hold`] keeps it).
    pub fn handle_held(&mut self, request: &[u8], now_ms: u64) -> Option<Vec<u8>> {
        if let Some(reply) = self.enter_rom(request, now_ms) {
            return Some(reply);
        }
        let (frame, reboot) = self.serve(request, now_ms)?;
        self.reboot_after_read |= reboot;
        Some(frame)
    }

    /// Holds `reply` in the I2C mailbox, as a write the node answered
    /// does; `None` clears it, and a reset after the read with it.
    pub fn hold(&mut self, reply: Option<Vec<u8>>) {
        if reply.is_none() {
            self.reboot_after_read = false;
        }
        self.mailbox = reply;
        self.busy_left = self.busy_reads;
    }

    /// Whether its ROM loader holds the bus (BOOT0 high at reset).
    pub fn in_rom(&self) -> bool {
        self.run == Run::Rom
    }

    /// ENTER_ROM with a method of the definition's `[[rom_entry]]`, to
    /// firmware that answers: the OK reply, and the chip is in its ROM
    /// serial loader from then on. `None`: any other frame.
    fn enter_rom(&mut self, request: &[u8], now_ms: u64) -> Option<Vec<u8>> {
        let max = request.len().saturating_sub(frame_len(0));
        let (f, _) = Frame::decode(request, max).ok()?;
        if f.cmd != Cmd::EnterRom as u8 || f.flags & (flags::RESP | flags::EVENT) != 0 {
            return None;
        }
        let asked = EnterRom::parse(f.payload).ok()?;
        self.tick(now_ms);
        if !self.responsive() || !self.rom_methods.contains(&asked.method) {
            return None;
        }
        let mut out = vec![0u8; frame_len(1)];
        let n = finish(&mut out, flags::RESP, f.seq, f.cmd, 1).ok()?;
        out.truncate(n);
        self.enter_download();
        // Method 1 (and the PMIC's) leaves FORCE_DOWNLOAD_BOOT set.
        self.esp_rom = Some(SimEspRom::forced(crate::esp_rom::BANNER));
        Some(out)
    }

    /// The chip restarts into its ROM serial loader (ENTER_ROM, or the
    /// user's buttons on a board that has them): what the loader prints
    /// first waits on the stream.
    pub fn enter_download(&mut self) {
        self.core = None;
        self.run = Run::Rom;
        self.esp_rom = Some(SimEspRom::started(crate::esp_rom::BANNER));
    }

    /// Whether its ROM serial loader holds its UART.
    pub fn in_download(&self) -> bool {
        self.esp_rom.is_some()
    }

    /// Raw bytes arriving on its UART: its ROM serial loader takes them
    /// while it runs (anything else drops them). A loader told to reboot
    /// answers, then resets the node.
    pub fn uart_raw_write(&mut self, data: &[u8], now_ms: &mut u64) {
        let Some(rom) = self.esp_rom.as_mut() else {
            return;
        };
        rom.write(&mut self.store.flash(), data, now_ms);
        if rom.rebooted() {
            let mut last = [0u8; 64];
            let n = rom.read(&mut last);
            if rom.force_download() {
                // FORCE_DOWNLOAD_BOOT still set: back into the loader.
                self.esp_rom = Some(SimEspRom::forced(crate::esp_rom::BANNER));
            } else {
                self.reset(*now_ms);
            }
            self.raw_sent = last[..n].to_vec();
        }
    }

    /// Takes up to `buf.len()` bytes its ROM serial loader sent; what is
    /// left over is lost, as on a receiver nobody reads.
    pub fn uart_raw_read(&mut self, buf: &mut [u8]) -> usize {
        let sent = core::mem::take(&mut self.raw_sent);
        if !sent.is_empty() {
            let n = buf.len().min(sent.len());
            buf[..n].copy_from_slice(&sent[..n]);
            return n;
        }
        let Some(rom) = self.esp_rom.as_mut() else {
            return 0;
        };
        let n = rom.read(buf);
        let mut rest = [0u8; 64];
        while rom.read(&mut rest) > 0 {}
        n
    }

    /// Whether `addr` ACKs on the I2C bus.
    pub fn i2c_present(&self, addr: u8) -> bool {
        match self.run {
            Run::Rom => self.rom_addr == Some(addr),
            _ => self.responsive() && self.i2c_addr == Some(addr),
        }
    }

    /// I2C write transaction to `addr`. An empty write is an address probe.
    pub fn i2c_write(&mut self, addr: u8, data: &[u8], now_ms: &mut u64) -> Result<(), BusError> {
        self.tick(*now_ms);
        if !self.i2c_present(addr) {
            return Err(BusError::Nack);
        }
        if data.is_empty() {
            return Ok(());
        }
        if self.run == Run::Rom {
            self.rom.write(&mut self.store.flash(), data, now_ms);
            return Ok(());
        }
        let served = self.serve(data, *now_ms);
        self.reboot_after_read = served.as_ref().is_some_and(|s| s.1);
        self.mailbox = served.map(|s| s.0);
        self.busy_left = self.busy_reads;
        Ok(())
    }

    /// I2C read transaction: a 3-byte read is the mailbox state, any other
    /// length takes the response frame.
    pub fn i2c_read(&mut self, addr: u8, buf: &mut [u8], now_ms: u64) -> Result<(), BusError> {
        self.tick(now_ms);
        if !self.i2c_present(addr) {
            return Err(BusError::Nack);
        }
        if self.run == Run::Rom {
            return self.rom.read(buf, now_ms);
        }
        if buf.len() == STATE_LEN {
            let state = match &self.mailbox {
                Some(f) if self.busy_left == 0 => State::Ready(f.len() as u16),
                _ => {
                    self.busy_left = self.busy_left.saturating_sub(1);
                    State::Busy
                }
            };
            buf.copy_from_slice(&state.to_bytes());
            return Ok(());
        }
        buf.fill(0);
        if let Some(f) = self.mailbox.take() {
            let n = f.len().min(buf.len());
            buf[..n].copy_from_slice(&f[..n]);
            if self.reboot_after_read {
                self.reset(now_ms);
            }
        }
        Ok(())
    }
}
