//! The sample: three nodes on 1.0.0 and the pre-signed 1.1.0 release.

use dagon_format::bundle::BundleView;
use dagon_format::header::{ImageHeader, McuId, HEADER_SIZE};
use dagon_format::{sha256, Version};
use dagon_proto::payload::{self, *};
use dagon_proto::{max_payload, split_status, Cmd, Frame, Status};
use dagon_sim::*;

struct Pc {
    relay: SimRelay,
    seq: u8,
}

impl Pc {
    fn frame(&mut self, cmd: Cmd, p: &[u8]) -> Vec<u8> {
        self.seq = self.seq.wrapping_add(1);
        let mut b = vec![0u8; 12 + p.len()];
        let n = Frame {
            flags: 0,
            seq: self.seq,
            cmd: cmd as u8,
            payload: p,
        }
        .encode(&mut b)
        .unwrap();
        b.truncate(n);
        b
    }

    fn body(resp: &[u8]) -> (Status, Vec<u8>) {
        let (f, _) = Frame::decode(resp, max_payload::USB).unwrap();
        let (s, b) = split_status(f.payload).unwrap();
        let b = bulk_of(f.cmd, s, b);
        (s, b.to_vec())
    }

    /// `None` = the node the PC is connected to, `Some(link, addr)` =
    /// through RELAY.
    fn call(&mut self, to: Option<(u8, u8)>, cmd: Cmd, p: &[u8]) -> Vec<u8> {
        let inner = self.frame(cmd, p);
        let req = match to {
            None => inner,
            Some((link, addr)) => {
                let mut rp = vec![0u8; 9 + inner.len()];
                let r = Relay {
                    link,
                    addr,
                    timeout_ms: Some(500),
                    route: dagon_proto::payload::Route::EMPTY,
                    inner: &inner,
                };
                let n = r.encode(&mut rp).unwrap();
                self.frame(Cmd::Relay, &rp[..n])
            }
        };
        let (s, body) = Pc::body(&self.relay.request(&req).expect("the node answers"));
        assert_eq!(s, Status::Ok, "{cmd:?} via the relay");
        let body = if to.is_some() {
            Pc::body(&body)
        } else {
            (s, body)
        };
        assert_eq!(body.0, Status::Ok, "{cmd:?}");
        body.1
    }
}

/// The nodes behind the sample's relaying node, as (link, addr): the link
/// ids its MCU definition gives the ports they are on.
fn seg() -> Option<(u8, u8)> {
    Some((link_on(NODE_I2C_PORT), NODE_I2C_ADDR))
}

fn watch() -> Option<(u8, u8)> {
    Some((link_on(WATCH_UART_PORT), payload::link::UART_ADDR))
}

fn link_on(port: &str) -> u8 {
    store::relay_link_id(store::Layout::of("rp2040").mcu, port)
}

fn hello() -> Vec<u8> {
    let mut b = [0u8; 6];
    let req = HelloReq {
        proto_ver: 1,
        max_payload: max_payload::I2C as u16,
    };
    let n = req.encode(&mut b).unwrap();
    b[..n].to_vec()
}

#[test]
fn three_nodes_on_1_0_0() {
    let mut pc = Pc {
        relay: sample_hub(1),
        seq: 0,
    };
    let v = Version::new(1, 0, 0);
    for (to, mcu, role) in [
        (None, McuId::of_name("rp2040"), role::HUB),
        (seg(), McuId::of_name("stm32f401re"), role::NODE),
        (watch(), McuId::of_name("esp32s3"), role::NODE),
    ] {
        let h = HelloResp::parse(&pc.call(to, Cmd::Hello, &hello())).unwrap();
        assert_eq!(
            (h.mcu_id, h.role, h.active_version, h.trial),
            (mcu.low16(), role, v, false)
        );
        let st = StatusResp::parse(&pc.call(to, Cmd::Status, &[])).unwrap();
        assert_eq!((st.active, st.confirmed), (0, 0));
        assert_eq!(st.slots[0].state, SlotState::Confirmed);
    }
    let st = StatusResp::parse(&pc.call(watch(), Cmd::Status, &[])).unwrap();
    assert_eq!(st.slots[2].state, SlotState::Written, "factory slot");
    assert_eq!(st.slots[2].version, v);
}

#[test]
fn release_verifies_and_updates_the_watch() {
    let bundle = BundleView::parse(sample::RELEASE_1_1_0).unwrap();
    bundle
        .verify(&dagon_ed25519::Ed25519Compact::new(sample::PUBKEY))
        .unwrap();
    let watch_img = (0..bundle.item_count())
        .map(|i| bundle.item_bytes(i))
        .find(|b| {
            let h: Option<&[u8; HEADER_SIZE]> =
                b.get(..HEADER_SIZE).and_then(|h| h.try_into().ok());
            h.and_then(|h| ImageHeader::parse(h).ok())
                .is_some_and(|h| h.mcu_id == McuId::of_name("esp32s3"))
        })
        .expect("watch image in the release");

    let mut pc = Pc {
        relay: sample_hub(2),
        seq: 0,
    };
    let mut b = [0u8; 32];
    let begin = XferBegin {
        target: target::APP,
        slot: 1,
        total_len: watch_img.len() as u32,
        hdr_len: IMAGE_HDR_LEN,
    };
    let n = begin.encode(&mut b).unwrap();
    pc.call(watch(), Cmd::XferBegin, &b[..n]);
    let (hdr, body) = watch_img.split_at(HEADER_SIZE);
    for (cmd, part) in [(Cmd::XferHdr, hdr), (Cmd::XferData, body)] {
        for (i, c) in part.chunks(1000).enumerate() {
            let mut p = vec![0u8; 16 + c.len()];
            let n = XferChunk {
                offset: (i * 1000) as u32,
                data: c,
            }
            .encode(&mut p)
            .unwrap();
            pc.call(watch(), cmd, &p[..n]);
        }
    }
    assert_eq!(
        dagon_proto::payload::parse_digest(&pc.call(watch(), Cmd::XferEnd, &[])),
        Ok(sha256(body))
    );
    pc.call(
        watch(),
        Cmd::SetPending,
        &wire(|b| {
            dagon_proto::payload::SetPending {
                target: target::APP,
                slot: 1,
            }
            .encode(b)
        }),
    );
    pc.call(
        watch(),
        Cmd::Reboot,
        &wire(|b| dagon_proto::payload::encode_reboot(reboot_mode::NORMAL, b)),
    );
    let h = HelloResp::parse(&pc.call(watch(), Cmd::Hello, &hello())).unwrap();
    assert_eq!((h.active_version, h.trial), (Version::new(1, 1, 0), true));
    pc.call(
        watch(),
        Cmd::Confirm,
        &wire(|b| dagon_proto::payload::encode_confirm(target::APP, b)),
    );
    let st = StatusResp::parse(&pc.call(watch(), Cmd::Status, &[])).unwrap();
    assert_eq!((st.active, st.confirmed), (1, 1));
}

/// The request payload `enc` writes.
#[allow(dead_code)]
fn wire(enc: impl FnOnce(&mut [u8]) -> Result<usize, dagon_proto::FrameError>) -> Vec<u8> {
    let mut b = vec![0u8; 1100];
    let n = enc(&mut b).unwrap();
    b.truncate(n);
    b
}

/// The bulk of an OK RELAY or I2C_RAW response; any other body as it is.
#[allow(dead_code)]
fn bulk_of(cmd: u8, status: dagon_proto::Status, body: &[u8]) -> &[u8] {
    match dagon_proto::Cmd::from_u8(cmd) {
        Some(c @ (dagon_proto::Cmd::Relay | dagon_proto::Cmd::I2cRaw))
            if status == dagon_proto::Status::Ok =>
        {
            dagon_proto::payload::parse_bulk_resp(c, body).unwrap()
        }
        _ => body,
    }
}
