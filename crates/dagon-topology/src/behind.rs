//! The nodes behind a relaying node: what the rules and the part updating
//! reaches both read.

use std::collections::{BTreeMap, BTreeSet};

use crate::defs::Registry;
use crate::schema::{Role, Topology};

/// The relaying nodes a request goes through at most, the coordinator
/// among them: what the host's route holds (`dagon_host::MAX_HOPS`).
pub const MAX_RELAYS: usize = 4;

/// Each node behind a relaying node, with that node: the nodes two or more
/// links from the first coordinator that a chain of I2C/UART links reaches
/// through nodes whose MCU relays as a node. Of two chains the shorter, then
/// the one whose relaying node is listed first. A node with a link of its
/// own to the coordinator is reached over that link or not at all.
pub(crate) fn relayed<'t>(
    reg: &Registry,
    t: &'t Topology,
    first: Option<&'t str>,
) -> BTreeMap<&'t str, &'t str> {
    let mut via = BTreeMap::new();
    let Some(first) = first else { return via };
    let next_to = |at: &'t str| {
        t.links_at(at)
            .filter(|(_, l)| l.kind.compiles())
            .filter_map(move |(_, l)| l.other(at).and_then(|e| t.node(&e.node)))
            .filter(|n| n.role == Role::Node)
    };
    let straight: BTreeSet<&str> = t
        .links_at(first)
        .filter_map(|(_, l)| l.other(first).map(|e| e.node.as_str()))
        .collect();
    let relays = |id: &str| {
        t.node(id)
            .and_then(|n| reg.mcu(&n.mcu))
            .is_some_and(|m| m.relays_as_node())
    };
    let mut frontier: Vec<&str> = t
        .nodes
        .iter()
        .map(|n| n.id.as_str())
        .filter(|id| next_to(first).any(|n| n.id == *id))
        .collect();
    // The coordinator is the first relaying node of every chain.
    for _ in 1..MAX_RELAYS {
        let mut next = Vec::new();
        for at in frontier.into_iter().filter(|at| relays(at)) {
            for n in next_to(at) {
                let id = n.id.as_str();
                if !straight.contains(id) && !via.contains_key(id) {
                    via.insert(id, at);
                    next.push(id);
                }
            }
        }
        frontier = next;
    }
    via
}

/// The ends of link `l` that relay over it as a node when `l` closes a ring: a link
/// of a kind updating uses between two nodes each linked straight to the
/// first coordinator over such a link. Through a relaying end, `l` is a
/// second way to the node at its other end, used only when that node's own
/// link to the coordinator does not answer, when that node answers over `l`
/// (`[relay] answers_on_spare`). Empty when `l` is no such link or no end
/// relays to a node that answers over it. In the link's end order.
pub(crate) fn spare_relays<'t>(
    reg: &Registry,
    t: &'t Topology,
    first: Option<&str>,
    l: &'t crate::schema::Link,
) -> Vec<&'t str> {
    let Some(first) = first else {
        return Vec::new();
    };
    let straight = |id: &str| {
        t.node(id).is_some_and(|n| n.role == Role::Node)
            && t.link_between(id, first).is_some_and(|d| d.kind.compiles())
    };
    if !l.kind.compiles() || !l.ends.iter().all(|e| straight(&e.node)) {
        return Vec::new();
    }
    let mcu = |id: &str| t.node(id).and_then(|n| reg.mcu(&n.mcu));
    // An end relays over the link when its MCU relays as a node over its
    // port there (a `[[relay_link]]` for it), and the node at the other end
    // answers over the link (`[relay] answers_on_spare`).
    l.ends
        .iter()
        .filter(|e| {
            l.other(&e.node)
                .and_then(|o| mcu(&o.node))
                .is_some_and(|m| m.answers_on_spare())
        })
        .filter(|e| {
            t.node(&e.node)
                .and_then(|n| reg.mcu(&n.mcu))
                .filter(|m| m.relays_as_node())
                .and_then(|m| m.port(&e.port).map(|p| (m, p.index)))
                .is_some_and(|(m, port)| m.relay_link_defs().iter().any(|d| d.port == port))
        })
        .map(|e| e.node.as_str())
        .collect()
}
