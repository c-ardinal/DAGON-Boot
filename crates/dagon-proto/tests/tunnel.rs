//! The tunnel a relay offers over each of its links: the largest inner
//! frame it forwards, one hop and along a route, and the inner frames it
//! refuses before forwarding anything.

use dagon_proto::payload::{Relay, Route};
use dagon_proto::table::relay::MAX_HOPS;
use dagon_proto::{finish, frame_len, max_payload, Cmd, Frame, HEADER_LEN, PROTO_VERSION};

const SIZES: [usize; 6] = [
    0,
    8,
    64,
    max_payload::I2C,
    max_payload::UART,
    max_payload::USB,
];

/// A request frame of `len` bytes in all (command 0x7F, opaque payload).
fn frame(len: usize) -> Vec<u8> {
    let mut f = vec![0x5Au8; len];
    finish(&mut f, 0, 1, 0x7F, len - frame_len(0)).unwrap();
    f
}

/// The links of the samples: the sizes are checked, nothing is relayed.
const FIRST_LINK: u8 = 1;

fn relay(inner: &[u8]) -> Relay<'_> {
    Relay {
        link: FIRST_LINK,
        addr: 0x42,
        timeout_ms: Some(300),
        route: dagon_proto::payload::Route::EMPTY,
        inner,
    }
}

#[test]
fn one_hop_is_the_smallest_of_the_link_frame_the_request_and_the_response() {
    for ingress in SIZES {
        for egress in SIZES {
            let want = frame_len(egress)
                .min(ingress.saturating_sub(Relay::OVERHEAD_MAX))
                .min(ingress.saturating_sub(Relay::RESP_OVERHEAD));
            assert_eq!(
                Relay::tunnel_mtu(ingress, egress),
                want,
                "{ingress} {egress}"
            );
        }
    }
    // USB uplink, I2C link: one I2C frame.
    assert_eq!(
        Relay::tunnel_mtu(max_payload::USB, max_payload::I2C),
        frame_len(max_payload::I2C)
    );
    // I2C uplink, UART link: what a RELAY on the I2C link carries.
    assert_eq!(
        Relay::tunnel_mtu(max_payload::I2C, max_payload::UART),
        max_payload::I2C - Relay::OVERHEAD_MAX
    );
    // An OK response wraps the node's frame in its status and delimiter.
    assert_eq!(Relay::RESP_OVERHEAD, 2);
}

#[test]
fn the_tunnel_mtu_frame_fits_its_relay_request_and_response() {
    for ingress in [64, max_payload::I2C, max_payload::UART, max_payload::USB] {
        for egress in [64, max_payload::I2C, max_payload::UART] {
            let mtu = Relay::tunnel_mtu(ingress, egress);
            let inner = frame(mtu);
            let mut p = vec![0u8; ingress + 64];
            let n = relay(&inner).encode(&mut p).unwrap();
            assert!(n <= ingress, "request {n} > {ingress}");
            assert!(Relay::RESP_OVERHEAD + mtu <= ingress, "response");
            assert!(mtu <= frame_len(egress));
        }
    }
}

/// The RELAY each relay on the way sends, for `inner` along `links`
/// (nearest first): the PC's, then each [`Relay::onward`].
fn chain<'a>(inner: &'a [u8], route: &'a [u8]) -> Vec<Relay<'a>> {
    let mut all = vec![Relay {
        route: Route::new(route).unwrap(),
        ..relay(inner)
    }];
    while let Some(next) = all.last().unwrap().onward() {
        all.push(next);
    }
    all
}

/// Every chain of links up to the most hops, of the sizes a link takes.
fn chains() -> Vec<Vec<usize>> {
    let sizes = [64, max_payload::I2C, max_payload::UART];
    let mut all: Vec<Vec<usize>> = sizes.iter().map(|&s| vec![s]).collect();
    let mut last = all.clone();
    for _ in 1..MAX_HOPS {
        last = last
            .iter()
            .flat_map(|c| sizes.iter().map(move |&s| [c.clone(), vec![s]].concat()))
            .collect();
        all.extend(last.clone());
    }
    all
}

/// Along a route, an inner frame of [`Relay::route_mtu`] goes in every
/// RELAY on the way within its link, and every answer back within the
/// link it goes over; one byte more does not.
#[test]
fn the_route_mtu_frame_fits_every_relay_and_answer_on_the_way() {
    for ingress in [64, max_payload::I2C, max_payload::USB] {
        for links in chains() {
            let route: Vec<u8> = (1..links.len()).flat_map(|i| [i as u8, 0x42]).collect();
            let fits = |len: usize| {
                let inner = frame(len);
                let mut ups = vec![ingress];
                ups.extend(&links[..links.len() - 1]);
                let relays = chain(&inner, &route);
                assert_eq!(relays.len(), links.len());
                let mut p = vec![0u8; max_payload::USB + 64];
                relays
                    .iter()
                    .zip(&ups)
                    .zip(&links)
                    .all(|((r, &up), &egress)| {
                        let n = r.encode(&mut p).unwrap();
                        n <= up && Relay::RESP_OVERHEAD + len <= up && r.admits(up, egress)
                    })
                    && len <= frame_len(*links.last().unwrap())
            };
            let mtu = Relay::route_mtu(ingress, &links);
            if mtu < frame_len(0) {
                continue;
            }
            assert!(fits(mtu), "{ingress} {links:?}: {mtu}");
            assert!(!fits(mtu + 1), "{ingress} {links:?}: {mtu} + 1");
        }
    }
}

/// A hop takes its two route bytes out of the tunnel, never a frame and a
/// RELAY's fields as a RELAY inside a RELAY did.
#[test]
fn a_hop_takes_its_route_bytes_out_of_the_tunnel_not_a_frame() {
    let i2c = max_payload::I2C;
    let one = Relay::route_mtu(i2c, &[i2c]);
    for hops in 2..=MAX_HOPS {
        let mtu = Relay::route_mtu(i2c, &vec![i2c; hops]);
        assert_eq!(one - mtu, Relay::overhead(hops - 1) - Relay::OVERHEAD_MAX);
        assert!(one - mtu <= 2 + 2 * (hops - 1), "{hops}: {one} - {mtu}");
    }
    // Over the smallest links, as many bytes as one hop with the
    // longest route takes.
    let smallest = Relay::route_mtu(64, &[64; MAX_HOPS]);
    assert_eq!(smallest, 64 - Relay::overhead(MAX_HOPS - 1));
    assert_eq!(Relay::route_mtu(i2c, &[]), 0);
    assert_eq!(Relay::route_mtu(i2c, &[i2c; MAX_HOPS + 1]), 0);
}

#[test]
fn a_route_is_whole_hops_within_the_most() {
    assert_eq!(Route::new(&[1, 2]).unwrap().len(), 1);
    assert!(Route::new(&[1]).is_none());
    assert!(Route::new(&[0; 2 * MAX_HOPS]).is_none());
    assert!(Route::new(&[0; 2 * (MAX_HOPS - 1)]).is_some());
    // Without a route the field is left out: the bytes of a plain RELAY.
    let inner = frame(16);
    let mut a = vec![0u8; 64];
    let mut b = vec![0u8; 64];
    let n = relay(&inner).encode(&mut a).unwrap();
    let with = Relay {
        route: Route::new(&[2, 0x10]).unwrap(),
        ..relay(&inner)
    };
    let m = with.encode(&mut b).unwrap();
    assert_eq!(m, n + 4);
    assert_eq!(Relay::parse(&b[..m]), Ok(with));
    assert_eq!(Relay::parse(&a[..n]).unwrap().route, Route::EMPTY);
    // An odd route is refused, not read as hops.
    let mut odd = b[..m].to_vec();
    let at = odd.iter().position(|&x| x == 0x10).unwrap();
    odd.remove(at);
    assert!(Relay::parse(&odd).is_err());
    // The next RELAY names the route's first hop and keeps the rest.
    let next = with.onward().unwrap();
    assert_eq!((next.link, next.addr, next.route), (2, 0x10, Route::EMPTY));
    assert_eq!((next.timeout_ms, next.inner), (with.timeout_ms, with.inner));
    assert!(next.onward().is_none());
}

/// The next relay's answer gives the end node's frame, its refusal, or
/// E_FRAME for bytes that are not its answer.
#[test]
fn the_end_frame_comes_out_of_the_next_relays_answer() {
    let node = {
        let mut f = vec![0u8; frame_len(2)];
        finish(&mut f, dagon_proto::flags::RESP, 9, Cmd::Status as u8, 2).unwrap();
        f
    };
    let answer = |seq: u8, status: u8, bulk: &[u8]| {
        let mut f = vec![0u8; frame_len(2 + bulk.len())];
        f[HEADER_LEN] = status;
        let mut n = 1;
        if status == 0 {
            n += dagon_proto::payload::encode_bulk_resp(bulk, &mut f[HEADER_LEN + 1..]).unwrap();
        }
        let m = finish(&mut f, dagon_proto::flags::RESP, seq, Cmd::Relay as u8, n).unwrap();
        f.truncate(m);
        f
    };
    let max = max_payload::I2C;
    assert_eq!(
        Relay::end_frame(&answer(5, 0, &node), 5, max),
        Ok(&node[..])
    );
    let refused = answer(5, dagon_proto::Status::Timeout as u8, &[]);
    assert_eq!(
        Relay::end_frame(&refused, 5, max),
        Err(dagon_proto::Status::Timeout)
    );
    // Another seq, a request, a cut frame.
    let frame_err = Err(dagon_proto::Status::Frame);
    assert_eq!(Relay::end_frame(&answer(6, 0, &node), 5, max), frame_err);
    assert_eq!(Relay::end_frame(&node, 9, max), frame_err);
    let cut = answer(5, 0, &node);
    assert_eq!(Relay::end_frame(&cut[..cut.len() - 1], 5, max), frame_err);
}

#[test]
fn a_relay_admits_one_whole_frame_of_this_wire_within_the_tunnel() {
    let (ingress, egress) = (max_payload::I2C, max_payload::UART);
    let mtu = Relay::tunnel_mtu(ingress, egress);
    let ok = frame(mtu);
    assert!(Frame::decode(&ok, egress).is_ok());
    assert!(relay(&ok).admits(ingress, egress));
    assert!(relay(&frame(16)).admits(ingress, egress));

    // Over the tunnel, though within the link's frame.
    let over = frame(mtu + 1);
    assert!(over.len() <= frame_len(egress));
    assert!(!relay(&over).admits(ingress, egress));

    let bad = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut f = frame(32);
        edit(&mut f);
        relay(&f).admits(ingress, egress)
    };
    assert!(!bad(&|f| f[0] = 0), "start");
    assert!(!bad(&|f| f[2] = PROTO_VERSION + 1), "version");
    assert!(!bad(&|f| f[12] ^= 1), "CRC");
    assert!(!bad(&|f| f.push(0)), "a byte after the frame");
    assert!(
        !bad(&|f| {
            f.pop();
        }),
        "a frame cut short"
    );
    assert!(!bad(&|f| f.truncate(4)), "less than a header");
    assert!(!relay(&[]).admits(ingress, egress), "nothing");
}
