//! `sim`: the four simulator scenarios, end to end through dagon-host
//! against the simulated hub (RP2040) and F401, with the public RFC 8032
//! test key. Needs no hardware. A topology of one's own runs in
//! [`crate::simworld`].

use std::cell::RefCell;
use std::rc::Rc;

use dagon_format::bundle::{dest, BundleView};
use dagon_format::header::{image_kind, target_tag, HEADER_SIZE, SIGNED_LEN};
use dagon_format::statelog::reason;
use dagon_format::Version;
use dagon_host::{Error, Host, HostClock, Outcome, RecoverAssets, RecoverPath, Target, Transport};
use dagon_proto::payload::SlotState;
use dagon_proto::Status;
use dagon_sign::image::{self, sign_image, ImageSpec};
use dagon_sim::{block_on, demo_hub, CutPoint, SimRelay, TrialApp, NODE_I2C_ADDR, NODE_I2C_PORT};
use ed25519_compact::{KeyPair, Seed};

const YAML: &str = include_str!("../../../topology/sim-pair.yaml");

/// Node `id`'s tag in the sim topology: images are signed for it.
fn topology_tag(id: &str) -> String {
    let t = dagon_topology::parse_str(YAML).expect("sim topology parses");
    t.node(id).expect("node in the sim topology").tag.clone()
}
/// RFC 8032 section 7.1 TEST 1 key (public test data).
pub(crate) const SEED: [u8; 32] = [
    0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
    0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];
const SEG: u8 = 1;

/// The seg's target in the sim topology, from the hub and its relay table.
fn seg_at() -> Target {
    let t = dagon_topology::parse_str(YAML).expect("sim topology parses");
    crate::device::target_of(dagon_topology::defs::Registry::builtin(), &t, "seg")
        .expect("the hub reaches the seg")
}
const OLD: Version = Version::new(1, 0, 0);
const NEW: Version = Version::new(1, 1, 0);
/// Long enough for the trial watchdog to use up every boot attempt.
const TRIAL_RUNOUT_MS: u64 = 40_000;
/// The simulated node's trial watchdog period.
const TRIAL_STEP_MS: u64 = 10_000;

type R = Result<String, String>;
/// ID, title, scenario.
type Scenario = (&'static str, &'static str, fn() -> R);

/// The simulated relaying node as dagon-host's transport and clock.
#[derive(Clone)]
pub(crate) struct Sim {
    relay: Rc<RefCell<SimRelay>>,
    pending: Vec<u8>,
}

impl Sim {
    pub(crate) fn new(relay: SimRelay) -> Sim {
        Sim {
            relay: Rc::new(RefCell::new(relay)),
            pending: Vec::new(),
        }
    }

    /// The simulated wiring, to inject a fault into or to look at.
    pub(crate) fn relay(&self) -> std::cell::RefMut<'_, SimRelay> {
        self.relay.borrow_mut()
    }
}

impl Transport for Sim {
    type Error = ();
    fn max_payload(&self) -> usize {
        dagon_proto::max_payload::USB
    }
    fn reconnect_kind(&self) -> dagon_host::Reconnect {
        dagon_host::Reconnect::Reopen
    }
    async fn write(&mut self, bytes: &[u8]) -> Result<(), ()> {
        self.relay.borrow_mut().usb_write(bytes);
        Ok(())
    }
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        self.pending.extend(self.relay.borrow_mut().usb_read());
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }
    async fn reopen(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

impl HostClock for Sim {
    fn now_ms(&self) -> u64 {
        self.relay.borrow().now_ms()
    }
    async fn sleep_ms(&mut self, ms: u32) {
        self.relay.borrow_mut().advance_ms(ms as u64);
    }
}

struct World {
    key: KeyPair,
    sim: Sim,
    topology: Vec<u8>,
    release: Vec<u8>,
}

fn sign(
    key: &KeyPair,
    mcu: &str,
    kind: u8,
    tag: &str,
    slot: u8,
    v: Version,
    len: usize,
) -> Vec<u8> {
    let (flags, caps) = image::default_bits(kind);
    let spec = ImageSpec {
        image_kind: kind,
        port_kind: image::port_kind_of("self-boot").expect("known"),
        mcu_id: image::mcu_id_of(mcu).expect("known"),
        slot: image::slot(mcu, kind, slot).expect("known"),
        version: v,
        build_flags: flags,
        release_seq: 1,
        min_bootcore_version: Version::new(0, 0, 0),
        target_tag: target_tag(tag),
        proto_version: 1,
        capabilities: caps,
    };
    let body: Vec<u8> = (0..len).map(|i| (i * 7 + slot as usize) as u8).collect();
    sign_image(&spec, &body, key).expect("valid spec")
}

fn seg_img(key: &KeyPair, slot: u8, v: Version) -> Vec<u8> {
    sign(
        key,
        "stm32f401re",
        image_kind::APP,
        &topology_tag("seg"),
        slot,
        v,
        6000,
    )
}

fn hub_img(key: &KeyPair, slot: u8, v: Version) -> Vec<u8> {
    sign(
        key,
        "rp2040",
        image_kind::APP,
        &topology_tag("hub"),
        slot,
        v,
        8000,
    )
}

/// Hub and F401 on 1.0.0 (slot A, confirmed), release 1.1.0 for both.
fn world() -> Result<World, String> {
    let key = KeyPair::from_seed(Seed::new(SEED));
    let t = dagon_topology::parse_str(YAML).map_err(|e| e.to_string())?;
    let topology = dagon_topology::compile(&t).map_err(|e| e.to_string())?;
    let images = [
        seg_img(&key, 0, NEW),
        seg_img(&key, 1, NEW),
        hub_img(&key, 0, NEW),
        hub_img(&key, 1, NEW),
    ];
    let release = dagon_sign::release::build(
        dagon_topology::defs::Registry::builtin(),
        &t,
        &topology,
        &images,
        "sim-1.1",
        &key,
    )
    .map_err(|e| e.to_string())?
    .bundle;
    let mut hub = demo_hub(*key.pk, 1);
    hub.node
        .provision_core(|m| *key.sk.sign(m, None))
        .map_err(|e| format!("{e:?}"))?;
    hub.node
        .provision(&hub_img(&key, 0, OLD), 0)
        .map_err(|e| format!("{e:?}"))?;
    seg(&mut hub)
        .provision_core(|m| *key.sk.sign(m, None))
        .map_err(|e| format!("{e:?}"))?;
    seg(&mut hub)
        .provision(&seg_img(&key, 0, OLD), 0)
        .map_err(|e| format!("{e:?}"))?;
    let sim = Sim {
        relay: Rc::new(RefCell::new(hub)),
        pending: Vec::new(),
    };
    Ok(World {
        key,
        sim,
        topology,
        release,
    })
}

fn seg(relay: &mut SimRelay) -> &mut dagon_sim::SimNode {
    relay
        .i2c_node(NODE_I2C_PORT, NODE_I2C_ADDR)
        .expect("the demo has the F401")
}

impl World {
    /// A host with each node's limits from the built-in definitions.
    fn host(&self) -> Host<Sim, Sim> {
        let mut h = Host::new(self.sim.clone(), self.sim.clone());
        let t = dagon_topology::parse_str(YAML).expect("sim topology parses");
        let reg = dagon_topology::defs::Registry::builtin();
        h.timings = dagon_host::node_timings(reg, &t)
            .expect("the built-in definitions pass the timing rules");
        h.local = crate::device::local(reg, &t);
        h
    }

    fn apply(&self, bundle: &[u8]) -> Result<Vec<Outcome<()>>, Error<()>> {
        let r =
            block_on(
                self.host()
                    .apply(bundle, &self.topology, &self.key.pk, None, &mut |_| {}),
            )?;
        Ok(r.into_iter().map(|o| o.outcome).collect())
    }

    /// Fails unless `to` runs `v`, confirmed.
    fn expect(&self, to: Target, v: Version) -> Result<(), String> {
        let h = block_on(self.host().hello(to)).map_err(|e| format!("{to:?}: {e:?}"))?;
        if (h.active_version, h.trial) != (v, false) {
            return Err(format!(
                "{to:?} runs {} (trial {}), expected {v} confirmed",
                h.active_version, h.trial
            ));
        }
        Ok(())
    }
}

fn all_done(out: &[Outcome<()>]) -> bool {
    out.iter()
        .all(|o| matches!(o, Outcome::Done(v) if *v == NEW))
}

/// Update, with one power cut mid-transfer on the F401, then again.
fn s1() -> R {
    let w = world()?;
    {
        let mut relay = w.sim.relay.borrow_mut();
        let mut f = seg(&mut relay).flash();
        let at = f.ops().len() + 4;
        f.arm_cut(CutPoint::During(at));
    }
    let out = w.apply(&w.release).map_err(|e| format!("{e:?}"))?;
    if !matches!(out.first(), Some(Outcome::Failed(_))) {
        return Err(format!("power cut not noticed: {out:?}"));
    }
    {
        let mut relay = w.sim.relay.borrow_mut();
        let now = relay.now_ms();
        seg(&mut relay).power_on(now);
    }
    w.expect(seg_at(), OLD)?;
    let out = w.apply(&w.release).map_err(|e| format!("{e:?}"))?;
    if !all_done(&out) {
        return Err(format!("second apply: {out:?}"));
    }
    w.expect(seg_at(), NEW)?;
    w.expect(Target::Local, NEW)?;
    Ok("cut kept 1.0.0; resent, hub and seg on 1.1.0".into())
}

/// A new F401 app that never confirms rolls back.
fn s2() -> R {
    let w = world()?;
    seg(&mut w.sim.relay.borrow_mut()).trial_app = TrialApp::NeverConfirms;
    let out = w.apply(&w.release).map_err(|e| format!("{e:?}"))?;
    if !matches!(out.first(), Some(Outcome::Failed(_))) {
        return Err(format!("apply did not stop: {out:?}"));
    }
    // One watchdog reset per boot attempt: advance a trial period at a time.
    for _ in 0..TRIAL_RUNOUT_MS / TRIAL_STEP_MS {
        w.sim.relay.borrow_mut().advance_ms(TRIAL_STEP_MS);
    }
    let st = block_on(w.host().status(seg_at()))
        .map_err(|e| format!("{e:?}"))?
        .status;
    let ok = st.active == 0
        && st.slots[1].state == SlotState::Reverted
        && st.last_reason == reason::TRIAL_EXHAUSTED;
    if !ok {
        return Err(format!("not rolled back: {st:?}"));
    }
    w.expect(seg_at(), OLD)?;
    Ok("back on 1.0.0, TRIAL_EXHAUSTED".into())
}

/// One bit flipped in an image header, its payload, its signature.
fn s3() -> R {
    let w = world()?;
    let b = BundleView::parse(&w.release).map_err(|e| format!("{e:?}"))?;
    let seg_items: Vec<usize> = (0..b.item_count())
        .map(|i| b.item(i))
        .filter(|it| it.dest == dest::SUB_STORE)
        .map(|it| it.offset as usize)
        .collect();
    for (what, at, node_says) in [
        ("header", 0x20, Status::Signature),
        ("payload", HEADER_SIZE + 100, Status::Digest),
        ("signature", SIGNED_LEN + 5, Status::Signature),
    ] {
        let mut bad = w.release.clone();
        seg_items.iter().for_each(|&off| bad[off + at] ^= 0x01);
        match w.apply(&bad) {
            Err(Error::Format(_)) => {}
            r => return Err(format!("{what} flip accepted: {r:?}")),
        }
        // Without the PC-side check the node itself must refuse it.
        let out = block_on(
            w.host()
                .apply_unverified(&bad, &w.topology, None, &mut |_| {}),
        )
        .map_err(|e| format!("{what}, no host verify: {e:?}"))?;
        match out.first().map(|o| &o.outcome) {
            Some(Outcome::Failed(Error::Rejected { status, .. })) if *status == node_says => {}
            o => return Err(format!("{what}: node did not answer {node_says:?}: {o:?}")),
        }
    }
    w.expect(seg_at(), OLD)?;
    w.expect(Target::Local, OLD)?;
    Ok("3 tampered releases refused by the PC, and by the F401 (E_SIGNATURE, E_DIGEST) with no host verify".into())
}

/// The F401 fully erased, then rewritten through the ROM loader.
fn s4() -> R {
    let w = world()?;
    {
        let mut relay = w.sim.relay.borrow_mut();
        let now = relay.now_ms();
        let node = seg(&mut relay);
        node.flash().erase_all().map_err(|e| format!("{e:?}"))?;
        node.reset(now);
    }
    let boot = sign(
        &w.key,
        "stm32f401re",
        image_kind::BOOTCORE,
        &topology_tag("seg"),
        0,
        OLD,
        4000,
    );
    let roms = dagon_host::rom::rom_maps(dagon_topology::defs::Registry::builtin());
    let way =
        block_on(w.host().write_path(SEG, &w.topology, &roms)).map_err(|e| format!("{e:?}"))?;
    if way != dagon_host::WritePath::Rom {
        return Err(format!("expected the ROM path, got {way:?}"));
    }
    let assets = RecoverAssets {
        release: &w.release,
        topology: &w.topology,
        pubkey: &w.key.pk,
        bootcore: Some(&boot),
        stage0: Some(&[0x5A; 0x100]),
        roms: &roms,
        rom_confirmed: true,
    };
    let (path, v) =
        block_on(w.host().recover(SEG, &assets, &mut |_| {})).map_err(|e| format!("{e:?}"))?;
    let RecoverPath::Rom(stats) = path else {
        return Err(format!("expected the ROM path, got {path:?}"));
    };
    w.expect(seg_at(), v)?;
    // The line `dagon deploy` prints for the node: one session, no error.
    let line = crate::device::rom_stats_line("seg", &stats);
    let want = format!(
        "seg: ROM loader: attempts 1, frames {}, max round trip {} ms, elapsed {} ms",
        stats.frames, stats.max_rtt_ms, stats.elapsed_ms
    );
    if line != want || stats.frames == 0 {
        return Err(format!("the ROM loader's figures: {line}"));
    }
    Ok(format!(
        "ROM path: {} frames, max round trip {} ms, {} ms simulated",
        stats.frames, stats.max_rtt_ms, stats.elapsed_ms
    ))
}

/// The scenarios of [`crate::simfault::SCENARIOS`], in its order.
const RUNS: [fn() -> R; crate::simfault::SCENARIOS.len()] = [s1, s2, s3, s4];

/// Every scenario: its ID, its title and what runs it.
fn scenarios() -> impl Iterator<Item = Scenario> {
    crate::simfault::SCENARIOS
        .iter()
        .zip(RUNS)
        .map(|(&(id, title), run)| (id, title, run))
}

/// Runs the scenario `only` names, or every scenario.
pub fn run(only: Option<&str>) -> Result<(), String> {
    let chosen: Vec<Scenario> = scenarios()
        .filter(|(id, _, _)| only.is_none_or(|o| o == *id))
        .collect();
    if chosen.is_empty() {
        return Err(format!("no scenario {}", only.unwrap_or_default()));
    }
    let total = chosen.len();
    let mut failed = 0;
    for (id, name, f) in chosen {
        match f() {
            Ok(d) => println!("{id} PASS {name}: {d}"),
            Err(e) => {
                failed += 1;
                println!("{id} FAIL {name}: {e}");
            }
        }
    }
    if failed == 0 {
        Ok(())
    } else {
        Err(format!("{failed} of {total} scenarios failed"))
    }
}

#[cfg(test)]
// Tests set up and inspect their own scratch folders directly.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    /// One write of `seg` as `dagon deploy` runs it: files as `dagon flash`
    /// leaves them; `ask` answers the ROM question and counts it.
    fn write_seg(
        w: &World,
        roms: &[dagon_host::rom::RomMap],
        yes: bool,
        asked: &mut u32,
    ) -> Result<Vec<u8>, String> {
        let dir = provision_files(w, &["seg"]);
        let t = dagon_topology::parse_str(YAML).unwrap();
        let r = crate::device::write_silent_nodes(
            &mut w.host(),
            &t,
            &w.topology,
            &w.release,
            &w.key.pk,
            &["seg".to_string()],
            roms,
            &dir,
            &mut |_| {
                *asked += 1;
                yes
            },
        );
        let _ = std::fs::remove_dir_all(&dir);
        r
    }

    /// A folder of its own (tests run in parallel) with what `dagon flash`
    /// leaves for each of `nodes`.
    fn provision_files(w: &World, nodes: &[&str]) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("dagon-write-silent-{}-{n}", std::process::id()));
        for node in nodes {
            let d = dir.join(node);
            std::fs::create_dir_all(&d).unwrap();
            let boot = sign(
                &w.key,
                "stm32f401re",
                image_kind::BOOTCORE,
                &topology_tag("seg"),
                0,
                OLD,
                4000,
            );
            std::fs::write(d.join("bootcore.img"), &boot).unwrap();
            std::fs::write(d.join(crate::commands::STAGE0_FILE), [0x5A; 0x100]).unwrap();
        }
        dir
    }

    /// The simulated relaying node, recording every command sent to it.
    #[derive(Clone)]
    struct Recording(Sim, Rc<RefCell<Vec<u8>>>);

    impl Transport for Recording {
        type Error = ();
        fn max_payload(&self) -> usize {
            self.0.max_payload()
        }
        fn reconnect_kind(&self) -> dagon_host::Reconnect {
            self.0.reconnect_kind()
        }
        async fn write(&mut self, bytes: &[u8]) -> Result<(), ()> {
            if let Ok((f, _)) = dagon_proto::Frame::decode(bytes, dagon_proto::max_payload::USB) {
                self.1.borrow_mut().push(f.cmd);
            }
            self.0.write(bytes).await
        }
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
            self.0.read(buf).await
        }
        async fn reopen(&mut self) -> Result<(), ()> {
            self.0.reopen().await
        }
    }

    /// Two silent F401s with a ROM entry: seg, wiped, and seg2, not there.
    fn two_silent(
        w: &World,
        dir: &std::path::Path,
        yes: bool,
    ) -> (Result<Vec<u8>, String>, Vec<String>, Vec<u8>) {
        let yaml = YAML
            .replace(
                "buses:\n",
                "  - id: seg2\n    mcu: stm32f401re\n    board: nucleo-f401re\n    role: node\n    port: self-boot\n    flash_map: f401-default\n    max_attempts: 3\n    listen_window_ms: 50\n    tag: seg2-f401\nbuses:\n",
            )
            .replace(
                "recovery:\n",
                "  - kind: i2c\n    bus: i2c-main\n    ends:\n      - { node: hub, port: i2c0, nrst: 26, boot: 27 }\n      - { node: seg2, port: i2c3, addr: 0x43, node_pins: { sda: PB4, scl: PA8 } }\n    control:\n      kind: full\n      rom_entry: stm32-i2c-rom\nrecovery:\n",
            )
            .replace("  seg: [local, redistribute, rom-forced]\n", "  seg: [local, redistribute, rom-forced]\n  seg2: [local, redistribute, rom-forced]\n")
            .replace("order: [seg, hub]", "order: [seg, seg2, hub]");
        let t = dagon_topology::parse_str(&yaml).unwrap();
        let topology = dagon_topology::compile(&t).unwrap();
        let sent = Rc::new(RefCell::new(Vec::new()));
        let mut host = Host::new(Recording(w.sim.clone(), sent.clone()), w.sim.clone());
        host.local = crate::device::local(dagon_topology::defs::Registry::builtin(), &t);
        let mut asked = Vec::new();
        let r = crate::device::write_silent_nodes(
            &mut host,
            &t,
            &topology,
            &w.release,
            &w.key.pk,
            &["seg".to_string(), "seg2".to_string()],
            &all_roms(),
            dir,
            &mut |q| {
                asked.push(q.to_string());
                yes
            },
        );
        let cmds = sent.borrow().clone();
        (r, asked, cmds)
    }

    /// A node no target reaches stops a write before anything is sent.
    #[test]
    fn a_node_without_a_target_stops_the_write_before_anything_is_sent() {
        let w = world().unwrap();
        let t = dagon_topology::parse_str(YAML).unwrap();
        let topology = dagon_topology::compile(&t).unwrap();
        let sent = Rc::new(RefCell::new(Vec::new()));
        let mut host = Host::new(Recording(w.sim.clone(), sent.clone()), w.sim.clone());
        // The connected node's MCU relaying over no link.
        host.local = Ok(dagon_host::LocalNode {
            answers_on_spare: Vec::new(),
            index: 0,
            links: Vec::new(),
            relays: Vec::new(),
        });
        let r = crate::device::write_silent_nodes(
            &mut host,
            &t,
            &topology,
            &w.release,
            &w.key.pk,
            &["seg".to_string()],
            &all_roms(),
            &std::env::temp_dir(),
            &mut |_| true,
        );
        assert!(sent.borrow().is_empty(), "sent {:?}", sent.borrow());
        assert!(r.as_ref().is_err_and(|e| e.contains("seg")), "{r:?}");
    }

    fn wrote(cmds: &[u8]) -> bool {
        use dagon_proto::Cmd;
        cmds.iter()
            .any(|c| [Cmd::XferBegin as u8, Cmd::SubCtl as u8, Cmd::I2cRaw as u8].contains(c))
    }

    #[test]
    fn one_question_names_every_silent_node_and_a_cancel_sends_nothing() {
        let w = world().unwrap();
        wipe(&w);
        let dir = provision_files(&w, &["seg", "seg2"]);
        let (r, asked, cmds) = two_silent(&w, &dir, false);
        let _ = std::fs::remove_dir_all(&dir);
        let e = r.unwrap_err();
        assert!(e.contains("seg") && e.contains("seg2"), "{e}");
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(
            asked[0].contains("seg,") && asked[0].contains("seg2"),
            "{asked:?}"
        );
        assert!(!wrote(&cmds), "{cmds:?}");
        let mut relay = w.sim.relay.borrow_mut();
        assert!(seg(&mut relay).flash().ops().is_empty(), "nothing erased");
    }

    #[test]
    fn a_missing_boot_core_of_any_silent_node_stops_before_the_question() {
        let w = world().unwrap();
        wipe(&w);
        let dir = provision_files(&w, &["seg"]);
        let (r, asked, cmds) = two_silent(&w, &dir, true);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(r.unwrap_err().contains("seg2"));
        assert!(asked.is_empty(), "{asked:?}");
        assert!(!wrote(&cmds), "{cmds:?}");
    }

    /// The node of `mcu` the PC is connected to, running its sample app and
    /// relaying over its port `i2c` to an erased F401 ("seg") wired to its
    /// NRST and BOOT0: the topology and a release for the F401.
    fn rom_world(mcu: &str, i2c: &str) -> (World, Vec<dagon_port::RelayLinkDef>) {
        use dagon_format::topology::{self as topo, TopoEnd, TopoLink, TopoNode, NONE};
        use dagon_sim::{sample, Layout, SimFlash, SimNode};
        let key = KeyPair::from_seed(Seed::new(SEED));
        let pk = *key.pk;
        let mut def = dagon_topology::defs::Registry::builtin()
            .mcu(mcu)
            .unwrap()
            .clone();
        def.relay_links = vec![dagon_topology::defs::RelayLinkSpec {
            id: 1,
            port: i2c.into(),
            addressing: dagon_topology::defs::AddressingSpec::SevenBit,
            max_payload: dagon_proto::max_payload::I2C as u16,
        }];
        let (cfg, flash, layout, app) = match mcu {
            "rp2040" => (
                dagon_sim::hub_config(),
                SimFlash::rp2040_4m(1),
                Layout::of("rp2040"),
                sample::HUB_1_0_0,
            ),
            "stm32f401re" => (
                dagon_sim::f401_config(),
                SimFlash::stm32f401xe(1),
                Layout::of("stm32f401re"),
                sample::SEG_1_0_0,
            ),
            _ => (
                dagon_sim::watch_config(),
                SimFlash::esp32s3(1),
                Layout::of("esp32s3"),
                sample::WATCH_1_0_0,
            ),
        };
        let mut node = SimNode::new(cfg, pk, flash, layout);
        node.provision_core(|m| *key.sk.sign(m, None)).unwrap();
        node.provision(app, 0).unwrap();
        let mut f401 = SimNode::new(
            dagon_sim::f401_config(),
            pk,
            SimFlash::stm32f401xe(2),
            Layout::of("stm32f401re"),
        );
        f401.i2c_addr = Some(NODE_I2C_ADDR);
        let mut relay = SimRelay::with_definition(node, &def);
        relay.add_i2c(i2c, f401, true);

        let node = |index, mcu: &str, tag: &str| TopoNode {
            index,
            role: topo::role::NODE,
            mcu_id: image::mcu_id_of(mcu).unwrap(),
            port_kind: image::port_kind_of("self-boot").unwrap(),
            max_attempts: 3,
            recovery_tiers: [topo::tier::LOCAL, 0, 0],
            order_rank: index,
            target_tag: target_tag(tag),
            ..Default::default()
        };
        let nodes = [
            node(0, mcu, "conn"),
            node(SEG, "stm32f401re", &topology_tag("seg")),
        ];
        let end = |node, port, addr| TopoEnd { node, port, addr };
        let links = [TopoLink {
            ends: [
                end(0, def.port(i2c).unwrap().index, NONE),
                // The F401's i2c3.
                end(SEG, 3, NODE_I2C_ADDR),
            ],
            iface: topo::iface::I2C_BUS,
            control: topo::control::FULL,
            tx_pin: NONE,
            rx_pin: NONE,
            nrst_pin: 1,
            boot_pin: 2,
            baud: 400_000,
            rom_entry: topo::rom_entry::I2C_LOADER,
            bus_id: 0,
            gpio_end: 0,
        }];
        let mut topology = vec![0u8; topo::total_size(2, 1, 0)];
        topo::encode(&nodes, &links, &[], &mut topology).unwrap();
        let images = [seg_img(&key, 0, NEW), seg_img(&key, 1, NEW)];
        let items: Vec<_> = images
            .iter()
            .map(|image| dagon_sign::release::ReleaseItem {
                image,
                node_index: SEG,
                dest: dest::SUB_STORE,
            })
            .collect();
        let release = dagon_sign::release::assemble("rom", 1, &items, &topology, &key)
            .unwrap()
            .bundle;
        let w = World {
            key,
            sim: Sim::new(relay),
            topology,
            release,
        };
        (w, def.relay_link_defs())
    }

    /// The ROM write of a silent node as `dagon deploy` runs it, with an
    /// RP2040, an STM32F401 and an ESP32-S3 connected: nothing goes to the
    /// connected node but the ROM loader's lines and bytes, no topology and
    /// no SHOW.
    #[test]
    fn a_rom_write_sends_no_topology_and_no_show_whatever_node_is_connected() {
        for (mcu, i2c) in [
            ("rp2040", "i2c0"),
            ("stm32f401re", "i2c1"),
            ("esp32s3", "i2c0"),
        ] {
            let (w, links) = rom_world(mcu, i2c);
            // The nodes by name, in the order of the topology binary.
            let yaml = YAML.replace("mcu: rp2040", &format!("mcu: {mcu}"));
            let t = dagon_topology::parse_str(&yaml).unwrap();
            let sent = Rc::new(RefCell::new(Vec::new()));
            let mut host = Host::new(Recording(w.sim.clone(), sent.clone()), w.sim.clone());
            host.local = Ok(dagon_host::LocalNode {
                answers_on_spare: Vec::new(),
                index: 0,
                links,
                relays: Vec::new(),
            });
            let dir = provision_files(&w, &["seg"]);
            let r = crate::device::write_silent_nodes(
                &mut host,
                &t,
                &w.topology,
                &w.release,
                &w.key.pk,
                &["seg".to_string()],
                &all_roms(),
                &dir,
                &mut |_| true,
            );
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(r, Ok(Vec::new()), "{mcu}");
            let to = host.target(&w.topology, SEG).unwrap();
            let h = block_on(host.hello(to)).unwrap();
            assert_eq!((h.active_version, h.trial), (NEW, false), "{mcu}");
            let cmds = sent.borrow();
            use dagon_proto::Cmd;
            assert!(cmds.contains(&(Cmd::I2cRaw as u8)), "{mcu}: {cmds:?}");
            for c in [Cmd::XferBegin, Cmd::Show] {
                assert!(!cmds.contains(&(c as u8)), "{mcu}: {c:?} sent");
            }
        }
    }

    fn wipe(w: &World) {
        let mut relay = w.sim.relay.borrow_mut();
        let now = relay.now_ms();
        let node = seg(&mut relay);
        node.flash().erase_all().unwrap();
        node.reset(now);
        node.flash().clear_ops();
    }

    fn all_roms() -> Vec<dagon_host::rom::RomMap> {
        dagon_host::rom::rom_maps(dagon_topology::defs::Registry::builtin())
    }

    #[test]
    fn deploy_asks_then_rewrites_a_silent_node_through_its_rom() {
        let w = world().unwrap();
        wipe(&w);
        let mut asked = 0;
        assert_eq!(
            write_seg(&w, &all_roms(), true, &mut asked).unwrap(),
            Vec::<u8>::new()
        );
        assert_eq!(asked, 1);
        w.expect(seg_at(), NEW).unwrap();
    }

    #[test]
    fn deploy_cancelled_at_the_question_erases_nothing() {
        let w = world().unwrap();
        wipe(&w);
        let mut asked = 0;
        let e = write_seg(&w, &all_roms(), false, &mut asked).unwrap_err();
        assert!(e.contains("seg"), "{e}");
        assert_eq!(asked, 1);
        let mut relay = w.sim.relay.borrow_mut();
        let node = seg(&mut relay);
        assert!(!node.boot0(), "BOOT0 stays low");
        assert!(node.flash().ops().is_empty(), "nothing erased");
    }

    #[test]
    fn deploy_stops_at_a_silent_node_without_rom_entry_and_sends_nothing() {
        let w = world().unwrap();
        wipe(&w);
        let mut asked = 0;
        let e = write_seg(&w, &[], true, &mut asked).unwrap_err();
        assert!(
            e.contains("nothing was written") && e.contains("seg"),
            "{e}"
        );
        assert_eq!(asked, 0);
        let mut relay = w.sim.relay.borrow_mut();
        assert!(seg(&mut relay).flash().ops().is_empty(), "nothing erased");
    }

    /// A node that answered before and is off now (no ROM path) is named
    /// `lost`, as `dagon status` names it: its power, not a direct write.
    #[test]
    fn a_silent_node_that_answered_before_is_named_lost_not_sent_to_the_direct_write() {
        let w = world().unwrap();
        let mut host = w.host();
        block_on(host.hello(seg_at())).unwrap();
        wipe(&w);
        let line = crate::device::direct_stop(&mut host, &w.topology, SEG, "seg");
        assert!(line.starts_with("stopped: lost: "), "{line}");
        assert!(!line.contains("dagon flash"), "{line}");
    }

    #[test]
    fn deploy_leaves_an_answering_node_to_the_normal_transfer() {
        let w = world().unwrap();
        let mut asked = 0;
        assert_eq!(
            write_seg(&w, &all_roms(), true, &mut asked).unwrap(),
            vec![SEG]
        );
        assert_eq!(asked, 0);
    }

    /// `dagon status` and `dagon doctor` print these lines: every node's
    /// versions, and "unknown" for an agent that predates VERSION.
    #[test]
    fn version_lines_of_the_hub_and_its_nodes() {
        let w = world().unwrap();
        let nodes = [
            ("seg".to_string(), Ok(seg_at()), None),
            (
                "far".to_string(),
                Err("updating does not reach it".to_string()),
                None,
            ),
        ];
        let lines = crate::device::version_lines(&mut w.host(), &nodes);
        let s0 = dagon_sim::store::STAGE0_VERSION;
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[0].starts_with(&format!("hub: versions: stage0 {s0}; boot core A:")),
            "{lines:?}"
        );
        assert!(
            lines[0].ends_with(
                "; wire 2; mcu 644720c5da08d019; isolation none (armv6m-mpu, boot extensions); \
                 root replaceable (no protection offered); fuse clear"
            ),
            "{lines:?}"
        );
        assert!(
            lines[1].contains(&format!("app A:Confirmed {OLD} (running)")),
            "{lines:?}"
        );
        assert!(
            lines[1].ends_with(
                "mcu 5d5cf11b0a9a0c54; isolation none (armv7m-mpu, boot extensions); \
                 root replaceable (offers rdp1, rdp2, wrp); fuse clear"
            ),
            "{lines:?}"
        );
        assert_eq!(lines[2], "far: not reachable (updating does not reach it)");

        seg(&mut w.sim.relay.borrow_mut()).predates = vec![dagon_proto::Cmd::Version as u8];
        let lines = crate::device::version_lines(&mut w.host(), &nodes);
        assert_eq!(
            lines[1],
            "seg: versions unknown (its agent predates VERSION)"
        );
        assert!(
            lines[0].starts_with("hub: versions: stage0"),
            "the hub still answers"
        );
    }

    #[test]
    fn all_scenarios_pass() {
        super::run(None).unwrap();
    }

    #[test]
    fn one_scenario_runs_alone_and_an_unknown_id_is_refused() {
        super::run(Some("S3")).unwrap();
        assert!(super::run(Some("S9")).is_err());
        assert_eq!(super::scenarios().count(), 4);
    }

    #[test]
    fn rollback_command_returns_the_node_to_its_previous_version() {
        let w = world().unwrap();
        let out = w.apply(&w.release).unwrap();
        assert!(all_done(&out), "{out:?}");
        let t = dagon_topology::parse_str(YAML).unwrap();
        let mut events = Vec::new();
        let v = crate::device::rollback_node(
            &mut w.host(),
            dagon_topology::defs::Registry::builtin(),
            &t,
            "seg",
            &mut |e| events.push(e),
        )
        .unwrap();
        assert_eq!(v, OLD);
        w.expect(seg_at(), OLD).unwrap();
        let st = block_on(w.host().status(seg_at())).unwrap().status;
        assert_eq!((st.active, st.confirmed), (0, 0));
        assert_eq!(st.slots[0].state, SlotState::Confirmed);
        w.expect(Target::Local, NEW).unwrap();
        let unknown = crate::device::rollback_node(
            &mut w.host(),
            dagon_topology::defs::Registry::builtin(),
            &t,
            "nope",
            &mut |_| {},
        );
        assert!(unknown.is_err());
    }

    /// A package of the F401 app `app` and its boot core `core` (slots A
    /// and B, `len` bytes each).
    fn with_core(w: &World, app: Version, core: Version, len: usize) -> Vec<u8> {
        let t = dagon_topology::parse_str(YAML).unwrap();
        let tag = topology_tag("seg");
        let images = [
            seg_img(&w.key, 0, app),
            seg_img(&w.key, 1, app),
            sign(
                &w.key,
                "stm32f401re",
                image_kind::BOOTCORE,
                &tag,
                0,
                core,
                len,
            ),
            sign(
                &w.key,
                "stm32f401re",
                image_kind::BOOTCORE,
                &tag,
                1,
                core,
                len,
            ),
        ];
        dagon_sign::release::build(
            dagon_topology::defs::Registry::builtin(),
            &t,
            &w.topology,
            &images,
            "core",
            &w.key,
        )
        .unwrap()
        .bundle
    }

    /// The F401's running boot core: (version, digest16).
    fn running_core(w: &World) -> (Version, [u8; 16]) {
        let cs = block_on(w.host().boot_core_status(seg_at())).unwrap();
        let s = cs.slots[usize::from(cs.active)];
        (s.version, s.digest16)
    }

    #[test]
    fn a_boot_core_is_written_only_when_its_version_differs_from_the_running_one() {
        let w = world().unwrap();
        // A boot core of another version than the running one is written.
        let mut confirms = Vec::new();
        let out = block_on(w.host().apply(
            &with_core(&w, NEW, NEW, 4000),
            &w.topology,
            &w.key.pk,
            None,
            &mut |e| {
                if e.node == SEG && e.phase == dagon_proto::payload::phase::CONFIRM {
                    confirms.push(e.boot_core);
                }
            },
        ))
        .unwrap();
        assert!(
            matches!(out[0].outcome, Outcome::Done(v) if v == NEW),
            "{out:?}"
        );
        // The boot core's CONFIRM says it is the boot core's; the node's
        // write ends with its app's.
        assert_eq!(confirms, [true, false]);
        let (v, written) = running_core(&w);
        assert_eq!(v, NEW);
        // The same version, even with other bytes, is not written again.
        let app = Version::new(1, 2, 0);
        let out = w.apply(&with_core(&w, app, NEW, 4004)).unwrap();
        assert!(matches!(out[0], Outcome::Done(v) if v == app), "{out:?}");
        assert_eq!(
            running_core(&w),
            (NEW, written),
            "same version: not written"
        );
        // A raised version is written.
        let core = Version::new(1, 2, 0);
        let app = Version::new(1, 3, 0);
        let out = w.apply(&with_core(&w, app, core, 4004)).unwrap();
        assert!(matches!(out[0], Outcome::Done(v) if v == app), "{out:?}");
        assert_eq!(running_core(&w).0, core);
    }
}
