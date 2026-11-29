//! The sample's release over a watch link that loses and corrupts frames
//! (2 % of the frames each way lost, 2 % with a bit flipped), seed by
//! seed. Every run ends with the watch answering on a confirmed version,
//! never on a trial; a run the host reports applied has the watch on the
//! new version (a CONFIRM sent again after the trial watchdog took the
//! watch back is answered OK by the old version, which the host checks
//! for). Most runs get through: the host sends a request again after a
//! lost answer, whatever its time limit, and after a refusal of its wire
//! version (a flipped version byte). The rest roll the watch back when
//! the losses outlast its trial.
//!
//! `DAGON_LOSSY_SEEDS=<n>` runs more seeds, `DAGON_LOSSY_SHOW=1` (with
//! `--nocapture`) prints each run's outcomes.

use super::*;
use dagon_sim::{sample, sample_hub, WATCH_UART_PORT};

const SAMPLE: &str = include_str!("../../../../topology/sample.yaml");
const LOSS: f64 = 0.02;

fn seeds() -> u64 {
    std::env::var("DAGON_LOSSY_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(12)
}

/// One run on seed `seed`: whether the release was applied, and the
/// watch's confirmed version once the link is clean and every trial
/// watchdog has run out.
fn run(seed: u64) -> (bool, Version) {
    let mut hub = sample_hub(seed);
    let link = &mut hub.uart(WATCH_UART_PORT).unwrap().link;
    link.drop_p = LOSS;
    link.flip_p = LOSS;
    let s = sim_of(hub);
    let mut h = Host::new(s.clone(), s.clone());
    let topo = dagon_topology::parse_str(SAMPLE).unwrap();
    let reg = dagon_topology::defs::Registry::builtin();
    h.timings = dagon_host::node_timings(reg, &topo).unwrap();
    h.local = dagon_host::local_node(reg, &topo, "hub");
    let compiled = dagon_topology::compile_str(SAMPLE).unwrap();
    let out = block_on(h.apply(
        sample::RELEASE_1_1_0,
        &compiled,
        &sample::PUBKEY,
        None,
        &mut |_| {},
    ));
    if std::env::var("DAGON_LOSSY_SHOW").is_ok() {
        match &out {
            Ok(o) => o
                .iter()
                .for_each(|n| eprintln!("seed {seed}: node {} {:?}", n.node, n.outcome)),
            Err(e) => eprintln!("seed {seed}: {e:?}"),
        }
    }
    let applied = out
        .as_ref()
        .is_ok_and(|o| o.iter().all(|n| matches!(n.outcome, Outcome::Done(_))));
    {
        let mut r = s.relay.borrow_mut();
        let link = &mut r.uart(WATCH_UART_PORT).unwrap().link;
        link.drop_p = 0.0;
        link.flip_p = 0.0;
        r.advance_ms(60_000);
    }
    let st = block_on(h.status(target_of(&topo, "watch")))
        .unwrap_or_else(|e| panic!("seed {seed}: the watch does not answer: {e:?}"));
    assert!(!st.hello.trial, "seed {seed}: the watch is left on trial");
    assert_eq!(
        st.status.active, st.status.confirmed,
        "seed {seed}: the watch runs a slot it has not confirmed"
    );
    (applied, st.hello.active_version)
}

#[test]
fn a_lossy_watch_link_leaves_the_watch_on_a_confirmed_version() {
    let (old, new) = (Version::new(1, 0, 0), Version::new(1, 1, 0));
    let mut applied = 0;
    for seed in 0..seeds() {
        let (ok, v) = run(seed);
        assert!(v == old || v == new, "seed {seed}: on {v:?}");
        if ok {
            assert_eq!(
                v, new,
                "seed {seed}: reported applied, the watch is on {v:?}"
            );
            applied += 1;
        }
    }
    // 283 of 300 seeds applied when this was written.
    assert!(
        applied * 4 >= seeds() * 3,
        "{applied} of {} runs applied",
        seeds()
    );
}
