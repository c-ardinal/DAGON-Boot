//! A ring: the hub linked straight to two RP2040 nodes, which are linked to
//! each other too. With the link from the hub to one of them down, the host
//! writes it through the other over the link that closes the ring.

use super::*;
use dagon_host::Outcome;

const V1: Version = Version::new(1, 0, 0);
const V2: Version = Version::new(1, 1, 0);

fn rp(id: &str, role: &str) -> String {
    format!("  - id: {id}\n    mcu: rp2040\n    board: waveshare-rp2040-touch-lcd-1.28\n    role: {role}\n    port: self-boot\n    flash_map: rp2040-4m\n    tag: {id}\n")
}

/// A UART link from `near`'s `port` (with its pins) to `far`'s `far_port`.
fn uart(near: &str, port: &str, pins: (u8, u8), far: &str, far_port: &str) -> String {
    let iface = if port.starts_with("pio") {
        "pio-uart"
    } else {
        "hw-uart0"
    };
    format!("  - kind: uart\n    iface: {iface}\n    ends:\n      - {{ node: {near}, port: {port}, pins: {{ tx: {}, rx: {} }} }}\n      - {{ node: {far}, port: {far_port} }}\n    baud: 115200\n    control:\n      kind: cooperative\n      rom_entry: force-download-boot\n", pins.0, pins.1)
}

/// hub - a, hub - n and a - n.
fn ring() -> dagon_topology::Topology {
    let yaml = format!(
        "dagon: 2\nname: ring\nnodes:\n{}{}{}links:\n{}{}{}update:\n  order: [a, n, hub]\n",
        rp("hub", "coordinator"),
        rp("a", "node"),
        rp("n", "node"),
        uart("hub", "pio-uart", (26, 27), "a", "uart0"),
        uart("hub", "pio-uart1", (18, 28), "n", "uart0"),
        uart("a", "pio-uart", (26, 27), "n", "uart1"),
    );
    dagon_topology::parse_str(&yaml).unwrap()
}

/// The built-in definitions with the RP2040 answering over a link that
/// closes a ring (`[relay] answers_on_spare`), which no built-in firmware
/// does yet.
fn reg() -> &'static dagon_topology::defs::Registry {
    use dagon_topology::defs::{Registry, Source};
    static REG: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();
    REG.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("dagon-host-ring-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml = dir.join("dagon.toml");
        std::fs::write(
            &toml,
            "format = 1\n[mcu_override.rp2040.relay]\nanswers_on_spare = true\n",
        )
        .unwrap();
        let reg = Registry::load(&[Source::Project(&toml)]).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        reg
    })
}

/// The world of [`ring`], every node running 1.0.0, the host on the hub,
/// the compiled topology and a release of 1.1.0 for all three.
fn world() -> (Sim, Host<Sim, Sim>, Vec<u8>, Vec<u8>) {
    let reg = reg();
    let t = ring();
    let (mut relay, _) = dagon_sim::world::build(reg, &t, *key().pk, 5).unwrap();
    let targets = dagon_host::node_targets(reg, &t, "hub").unwrap();
    let mut images = Vec::new();
    for id in ["hub", "a", "n"] {
        let (_, to) = targets.iter().find(|(n, _)| n == id).unwrap();
        let hops: Vec<(u8, u8)> = to
            .clone()
            .unwrap()
            .hops()
            .iter()
            .map(|h| (h.link, h.addr))
            .collect();
        let node = relay.node_through(&hops).unwrap();
        node.provision_core(|m| *key().sk.sign(m, None)).unwrap();
        node.provision(&img("rp2040", id, 0, V1, 0x21), 0).unwrap();
        images.push(img("rp2040", id, 0, V2, 0x31));
        images.push(img("rp2040", id, 1, V2, 0x32));
    }
    let topology = dagon_topology::compile_with(reg, &t).unwrap();
    let bundle = dagon_sign::release::build(reg, &t, &topology, &images, "r1.1", &key())
        .unwrap()
        .bundle;
    let sim = sim_of(relay);
    let mut h = Host::new(sim.clone(), sim.clone());
    h.local = dagon_host::local_node(reg, &t, "hub");
    (sim, h, topology, bundle)
}

fn index(id: &str) -> u8 {
    ring().nodes.iter().position(|n| n.id == id).unwrap() as u8
}

#[test]
fn the_link_that_closes_the_ring_is_a_spare_way_through_the_node_that_relays_over_it() {
    let reg = reg();
    let t = ring();
    let spares = dagon_topology::spares_with(reg, &t);
    assert_eq!(spares.len(), 1);
    // Only a relays over its end (its PIO UART); n's UART1 is no relay link.
    assert_eq!(spares[0].1, ["a"]);
    let (_, h, topology, _) = world();
    let topo = dagon_format::topology::TopologyView::parse(&topology).unwrap();
    let me = h.local.clone().unwrap();
    let links = || (0..topo.link_count()).map(|i| topo.link(i));
    let spare = Target::spare_of(links(), &me, index("n")).unwrap();
    assert_eq!(spare.hops().len(), 2);
    assert_eq!(Target::spare_of(links(), &me, index("a")), None);
    assert_eq!(Target::spare_of(links(), &me, index("hub")), None);
}

#[test]
fn a_ring_link_is_no_spare_while_the_node_at_its_far_end_answers_only_toward_the_coordinator() {
    let builtin = dagon_topology::defs::Registry::builtin();
    assert!(dagon_topology::spares_with(builtin, &ring()).is_empty());
}

#[test]
fn a_node_whose_own_link_is_down_is_written_over_the_spare() {
    let (sim, mut h, topology, bundle) = world();
    sim.relay.borrow_mut().set_down("pio-uart1", 0, true);
    let out = block_on(h.apply(&bundle, &topology, &key().pk, None, &mut |_| {})).unwrap();
    for r in &out {
        assert!(matches!(r.outcome, Outcome::Done(v) if v == V2), "{r:?}");
    }
    let spare: Vec<(u8, u8)> = out
        .iter()
        .filter_map(|r| r.spare.map(|via| (r.node, via)))
        .collect();
    assert_eq!(spare, [(index("n"), index("a"))]);
    let n = out.iter().find(|r| r.node == index("n")).unwrap();
    assert_eq!(n.target.hops().len(), 2);
}

#[test]
fn a_node_whose_own_link_answers_is_written_over_it() {
    let (_, mut h, topology, bundle) = world();
    let out = block_on(h.apply(&bundle, &topology, &key().pk, None, &mut |_| {})).unwrap();
    assert!(
        out.iter()
            .all(|r| r.spare.is_none() && matches!(r.outcome, Outcome::Done(_))),
        "{out:?}"
    );
}

#[test]
fn with_both_ways_down_the_node_is_not_written() {
    let (sim, mut h, topology, bundle) = world();
    {
        let mut relay = sim.relay.borrow_mut();
        relay.set_down("pio-uart1", 0, true);
        relay.set_down("pio-uart", 0, true);
    }
    let out = block_on(h.apply(&bundle, &topology, &key().pk, None, &mut |_| {})).unwrap();
    assert!(
        out.iter()
            .all(|r| !matches!(r.outcome, Outcome::Done(_)) || r.node == index("hub")),
        "{out:?}"
    );
}
