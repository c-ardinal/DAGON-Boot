//! Host-side procedures shared by the CLI and the browser: discover, status,
//! apply, rollback, confirm, recover.
//!
//! Everything runs through two small traits the caller supplies: a
//! [`Transport`] carrying the byte stream to the hub (serial port, Web
//! Serial, simulator) and a [`HostClock`]. No std I/O and no async runtime,
//! so the crate builds for WASM unchanged.
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod jobs;
mod ops;
mod percent;
pub mod ports;
mod progress;
pub mod realign;
pub mod rom;
mod routes;
pub mod serial_rom;
#[cfg(feature = "std")]
pub mod tcp;
mod timings;

pub use dagon_romlink::esp::{EspError, Stats as SerialRomStats};
pub use dagon_romlink::{RomError, Stats as RomStats};
pub use ops::{
    agent_digest, app_digest, check_release, reason, rom_map, AgentAssets, ConfirmOutcome,
    Discovery, Heard, NodeHeard, NodeOutcome, NodeState, Outcome, PeerRecords, RecoverAssets,
    RecoverPath, Silence, WritePath, HUB_RECONNECT_MS, REASONS,
};
pub use percent::{transfer_percent, trial_percent};
pub use ports::{Agent, Prompt};
#[cfg(feature = "std")]
pub use ports::{BuildJob, BuildRunner};
pub use progress::{Event, XferTimes};
#[cfg(feature = "defs")]
pub use routes::{local_node, node_targets};
pub use routes::{Hop, LocalNode, NodeTargets, Route, RouteError, Target, MAX_HOPS};
#[cfg(feature = "defs")]
pub use timings::{mcu_timings, node_timings};
pub use timings::{HostTimings, NodeTimingError};

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use dagon_format::{FormatError, Version};
use dagon_port::timeout::{EraseLayout, EraseRegion, NodeTimings, SlotLayout, REQUEST_MS};
use dagon_proto::payload::{self, HelloReq, HelloResp, Relay};
use dagon_proto::{find_sof, flags, max_payload, split_status, Cmd, Frame, FrameError, Status};

/// What becomes of the link to the hub while the hub reboots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reconnect {
    /// The link goes away with the hub (USB CDC, a TCP connection) and is
    /// opened again ([`Transport::reopen`]) until the hub answers.
    Reopen,
    /// The link stays (a UART adapter): the hub is polled until it answers.
    Stays,
}

/// Byte stream to the hub over its uplink (USB CDC, a UART adapter, a TCP
/// connection, ...). The link's own properties come from here, not from
/// USB constants.
#[allow(async_fn_in_trait)]
pub trait Transport {
    type Error: core::fmt::Debug;
    /// Largest frame payload this link carries to and from the hub.
    fn max_payload(&self) -> usize;
    /// What the link does while the hub reboots.
    fn reconnect_kind(&self) -> Reconnect;
    /// Sends all of `bytes`.
    async fn write(&mut self, bytes: &[u8]) -> core::result::Result<(), Self::Error>;
    /// Bytes received so far, up to `buf.len()`; may wait briefly. `Ok(0)`
    /// means nothing has arrived yet.
    async fn read(&mut self, buf: &mut [u8]) -> core::result::Result<usize, Self::Error>;
    /// Closes and opens the link again: the hub's USB device disappears on
    /// REBOOT. Called repeatedly until the hub answers.
    async fn reopen(&mut self) -> core::result::Result<(), Self::Error>;
}

/// Monotonic time source (the same trait the ROM procedure uses).
pub use dagon_romlink::HostClock;

#[derive(Debug)]
pub enum Error<E> {
    Transport(E),
    /// No matching response in time.
    Timeout,
    /// The hub answered RELAY with this status (`Timeout`: the node did not
    /// answer).
    Relay(Status),
    /// The target answered `cmd` with a non-OK status.
    Rejected {
        cmd: Cmd,
        status: Status,
    },
    /// The peer reads another wire version: it refused the request frame
    /// (`dagon_proto::version_refusal`). `peer` is the version it reads;
    /// this host speaks `dagon_proto::PROTO_VERSION`.
    WireVersion {
        peer: u8,
    },
    /// A response that does not parse.
    BadResponse,
    /// The release or topology binary failed its checks.
    Format(FormatError),
    /// The release was built for another topology; nothing was sent.
    TopologyMismatch {
        release: [u8; 32],
        local: [u8; 32],
    },
    /// XFER_END digest differs from what was sent.
    DigestMismatch,
    /// The release has no image for the node's free slot.
    NoImage {
        node: u8,
    },
    /// The topology gives no relay route to the node.
    Unreachable {
        node: u8,
    },
    /// The node does not answer and the relaying node's records say it
    /// answered before ([`Silence::Lost`]); nothing was sent to it.
    Lost {
        node: u8,
    },
    /// The node does not answer and the relaying node's records cannot say
    /// whether it ever did ([`Silence::HistoryUnknown`]); nothing was sent
    /// to it.
    HistoryUnknown {
        node: u8,
    },
    /// No target reaches this node ([`Target::of_node`] from
    /// [`Host::local`]); nothing was sent.
    Route(RouteError),
    /// The node does not answer and its ROM path was not confirmed; nothing
    /// was touched.
    RomNotConfirmed {
        node: u8,
    },
    /// No valid image in the other slot to go back to.
    NoPreviousVersion,
    /// The target came back running another version.
    WrongVersion {
        expected: Version,
        running: Version,
        trial: bool,
    },
    /// The ROM loader session failed (after its retries).
    Rom(dagon_romlink::RomError),
    /// The ROM serial loader path failed ([`Host::rewrite_agent`]).
    SerialRom(dagon_romlink::esp::EspError),
    /// The node takes no boot core: it refused XFER_BEGIN with target
    /// BOOTCORE as unsupported (its trial cell does not hold, so stage0
    /// could not count a new core's starts).
    BootCoreRefused,
    /// The new boot core did not take over: stage0 fell back to the core
    /// running `running` (the new one failed its own check or its image
    /// check; `reason` is the boot core log's state log reason code).
    /// `running` is 0.0.0 when no core runs: on an MCU with one boot core
    /// slot stage0 then starts the confirmed app, which can write the core
    /// again.
    BootCoreRolledBack {
        expected: Version,
        running: Version,
        reason: u8,
    },
    /// The node's app (`running`) is on trial and its MCU has one boot
    /// core slot: its boot core is not written until the app is confirmed
    /// ([`Host::confirm`]) or rolled back ([`Host::rollback`]), since a
    /// power loss while the only core is rewritten during an app trial
    /// leaves nothing to start. Neither a boot core slot nor the boot core
    /// log was written.
    AppOnTrial {
        running: Version,
    },
    /// The node's app was asked to hand over to its boot core (REBOOT
    /// mode 1) to write the one slot it runs from, and kept answering in
    /// HELLO mode `mode` instead of update mode.
    NotHandedOver {
        mode: u8,
    },
    Unsupported,
}

impl<E> From<FormatError> for Error<E> {
    fn from(e: FormatError) -> Self {
        Error::Format(e)
    }
}

pub type Result<T, E> = core::result::Result<T, Error<E>>;

/// PC requests use seq 0x00..=0x7F; the hub's own polling uses the rest.
const SEQ_MASK: u8 = 0x7F;
const READ_CHUNK: usize = 1024;
/// Reads that clearing out what the link still holds may take (each
/// returns at once or after the transport's short read wait).
const DRAIN_READS: usize = 64;

/// Receives [`Host::note`] lines.
pub type Note = Box<dyn FnMut(&str) + Send>;

/// A session with one hub. Remembers the versions it applied, for the
/// confirm rule after a manual reconnect.
pub struct Host<T: Transport, C: HostClock> {
    pub transport: T,
    pub clock: C,
    seq: u8,
    rx: Vec<u8>,
    applied: Vec<(Target, Version)>,
    /// Targets that answered this session's opening HELLO.
    opened: Vec<Target>,
    /// What the link holds may predate this session (a new session, or
    /// the port reopened): it is read away before the next request.
    stale: bool,
    /// Pause between a node's HELLO polls after REBOOT
    /// ([`NODE_POLL_MS`](dagon_port::timeout::NODE_POLL_MS); tests show a
    /// longer one misses the trial).
    pub node_poll_ms: u32,
    /// A node's boot core is being written: the events say so.
    core_write: bool,
    /// The node being written, for its one progress number.
    write: percent::WriteTrack,
    /// Each node's own time limits by topology index, from its MCU
    /// definition ([`node_timings`] under the `defs` feature): the wait for
    /// the request it erases on, and its trial period, which also weighs in
    /// its progress number. A node with no entry gets
    /// [`NodeTimings::FALLBACK`].
    pub timings: Vec<(u8, HostTimings)>,
    /// The node the PC is connected to and its MCU's relay table, which a
    /// node's target is found from ([`Target::of_node`]; [`local_node`]
    /// under the `defs` feature). [`RouteError::NoConfiguration`] (the
    /// default): only the connected node is reached.
    pub local: core::result::Result<LocalNode, RouteError>,
    /// Lines about steps that are retried (a CONFIRM sent again), for the
    /// caller's log; `None`: not shown.
    pub note: Option<Note>,
}

impl<T: Transport, C: HostClock> Host<T, C> {
    pub fn new(transport: T, clock: C) -> Self {
        Host {
            transport,
            clock,
            seq: 0,
            rx: Vec::new(),
            applied: Vec::new(),
            opened: Vec::new(),
            stale: true,
            node_poll_ms: dagon_port::timeout::NODE_POLL_MS,
            core_write: false,
            write: percent::WriteTrack::default(),
            timings: Vec::new(),
            local: Err(RouteError::NoConfiguration),
            note: None,
        }
    }

    /// Topology node `node`'s timings ([`Host::timings`], or
    /// [`NodeTimings::FALLBACK`]).
    pub fn timings_of(&self, node: u8) -> NodeTimings<EraseLayout<&[EraseRegion], &[SlotLayout]>> {
        self.timings
            .iter()
            .find(|(n, _)| *n == node)
            .map_or(NodeTimings::FALLBACK, |(_, t)| t.borrowed())
    }

    /// How long node `node` may take to answer the request it erases on,
    /// for `hdr_len` + `body_len` bytes into `slot` of `target`
    /// ([`NodeTimings::erase_limit_ms`]).
    pub fn erase_wait_ms(
        &self,
        node: u8,
        target: u8,
        slot: u8,
        hdr_len: u32,
        body_len: u32,
    ) -> u32 {
        self.timings_of(node)
            .erase_limit_ms(target, slot, hdr_len, body_len)
    }

    fn note(&mut self, line: &str) {
        if let Some(f) = self.note.as_mut() {
            f(line);
        }
    }

    /// Drops everything received so far and what the link still holds:
    /// none of it can answer a request not sent yet.
    async fn drain(&mut self) -> Result<(), T::Error> {
        self.rx.clear();
        let mut buf = [0u8; READ_CHUNK];
        for _ in 0..DRAIN_READS {
            let n = self
                .transport
                .read(&mut buf)
                .await
                .map_err(Error::Transport)?;
            if n == 0 {
                break;
            }
        }
        self.stale = false;
        Ok(())
    }

    /// Closes and opens the link again (the hub's USB device comes back
    /// after REBOOT); what the old link held is not read as an answer.
    pub async fn reopen(&mut self) -> Result<(), T::Error> {
        self.transport.reopen().await.map_err(Error::Transport)?;
        self.stale = true;
        Ok(())
    }

    /// Largest payload a request to `to` may carry: the uplink's, and for a
    /// linked node what the tunnel along its route carries
    /// ([`Relay::route_mtu`]).
    pub(crate) fn link_max(&self, to: Target) -> usize {
        let up = self.transport.max_payload();
        let egress: Vec<usize> = to
            .hops()
            .iter()
            .map(|h| usize::from(h.max_payload))
            .collect();
        if egress.is_empty() {
            return up;
        }
        Relay::route_mtu(up, &egress).saturating_sub(dagon_proto::frame_len(0))
    }

    /// The target of topology node `node` of `topo` from [`Host::local`].
    pub(crate) fn target_of(
        &self,
        topo: &dagon_format::topology::TopologyView<'_>,
        node: u8,
    ) -> core::result::Result<Target, RouteError> {
        let me = self.local.as_ref().map_err(Clone::clone)?;
        Target::of_node_through(routes::links_of(topo), me, node)
    }

    /// The spare way to topology node `node` of `topo` from
    /// [`Host::local`] ([`Target::spare_of`]); `None` without one.
    pub(crate) fn spare_of(
        &self,
        topo: &dagon_format::topology::TopologyView<'_>,
        node: u8,
    ) -> Option<Target> {
        let me = self.local.as_ref().ok()?;
        Target::spare_of(routes::links_of(topo), me, node)
    }

    /// The target of topology node `node` of the canonical binary
    /// `topology`, from [`Host::local`]; sends nothing.
    pub fn target(&self, topology: &[u8], node: u8) -> Result<Target, T::Error> {
        let topo = dagon_format::topology::TopologyView::parse(topology)?;
        self.target_of(&topo, node).map_err(Error::Route)
    }

    /// Version this session last applied to `to`.
    pub fn applied(&self, to: Target) -> Option<Version> {
        self.applied.iter().find(|a| a.0 == to).map(|a| a.1)
    }

    fn set_applied(&mut self, to: Target, v: Version) {
        self.applied.retain(|a| a.0 != to);
        self.applied.push((to, v));
    }

    fn next_seq(&mut self) -> u8 {
        self.seq = (self.seq + 1) & SEQ_MASK;
        self.seq
    }

    /// Next response frame for (`seq`, `cmd`) in the receive buffer; other
    /// frames and noise are dropped. An answer to it in another wire
    /// version is the peer's refusal: `Err` with the version it reads.
    fn take_response(&mut self, seq: u8, cmd: Cmd) -> Option<core::result::Result<Vec<u8>, u8>> {
        loop {
            let Some(start) = find_sof(&self.rx, 0) else {
                self.rx.clear();
                return None;
            };
            self.rx.drain(..start);
            match Frame::decode(&self.rx, self.transport.max_payload()) {
                Ok((f, n)) => {
                    let hit = f.flags & flags::RESP != 0 && f.seq == seq && f.cmd == cmd as u8;
                    let payload = hit.then(|| f.payload.to_vec());
                    self.rx.drain(..n);
                    if let Some(p) = payload {
                        return Some(Ok(p));
                    }
                }
                Err(FrameError::Incomplete) => return None,
                Err(FrameError::BadVersion) => {
                    let peer = dagon_proto::refusing_version(&self.rx, seq, cmd as u8);
                    self.rx.drain(..1);
                    if let Some(v) = peer {
                        return Some(Err(v));
                    }
                }
                Err(_) => {
                    self.rx.drain(..1);
                }
            }
        }
    }

    /// Sends one request frame to the hub and waits for its response
    /// payload (status first).
    async fn exchange(
        &mut self,
        seq: u8,
        cmd: Cmd,
        frame: &[u8],
        wait_ms: u32,
    ) -> Result<Vec<u8>, T::Error> {
        self.transport
            .write(frame)
            .await
            .map_err(Error::Transport)?;
        let deadline = self.clock.now_ms() + wait_ms as u64;
        let mut buf = [0u8; READ_CHUNK];
        loop {
            match self.take_response(seq, cmd) {
                Some(Ok(p)) => return Ok(p),
                Some(Err(peer)) => return Err(Error::WireVersion { peer }),
                None => {}
            }
            if self.clock.now_ms() >= deadline {
                return Err(Error::Timeout);
            }
            let n = self
                .transport
                .read(&mut buf)
                .await
                .map_err(Error::Transport)?;
            if n == 0 {
                self.clock.sleep_ms(1).await;
            }
            self.rx.extend_from_slice(&buf[..n]);
        }
    }

    /// One request to `to` (through RELAY for nodes) with `timeout_ms` for
    /// the target to answer; returns the body after an OK status.
    ///
    /// A request in the plain-response class (`timeout_ms` =
    /// [`REQUEST_MS`]), or a CONFIRM, of a command that is safe to repeat is
    /// sent again
    /// when nothing answers, the node NACKs (RELAY E_TIMEOUT) or the wire
    /// version is refused, up to
    /// [`RETRY_BACKOFF_MS`]`.len()` times. A resend keeps the seq (outer and
    /// inner) and sets the RETRY flag; receivers keep the last seq and reply
    /// and answer a repeat with that reply instead of running it again, so
    /// a request that did run is not run twice.
    pub async fn call(
        &mut self,
        to: Target,
        cmd: Cmd,
        payload: &[u8],
        timeout_ms: u32,
    ) -> Result<Vec<u8>, T::Error> {
        let retries = if repeatable(cmd) {
            RETRY_BACKOFF_MS.len()
        } else {
            0
        };
        self.call_with(to, cmd, payload, timeout_ms, retries).await
    }

    /// [`Host::call`] without resending (polls that repeat by themselves).
    pub async fn call_once(
        &mut self,
        to: Target,
        cmd: Cmd,
        payload: &[u8],
        timeout_ms: u32,
    ) -> Result<Vec<u8>, T::Error> {
        self.call_with(to, cmd, payload, timeout_ms, 0).await
    }

    /// Opens the session with `to` on first use, then sends the request.
    ///
    /// Receivers keep the last (seq, cmd) and its reply across host
    /// sessions, and a new session restarts its seq count, so its first
    /// request could match the previous session's last one and get that
    /// stored reply. The first request to each target in a session is
    /// therefore an opening HELLO whose reply is dropped; only after the
    /// target has answered it does the caller's request go out, with a seq
    /// different from the HELLO's, so it cannot match what the target keeps.
    ///
    /// Replies of the previous session can also still be on the link. The
    /// target answers in order, so they come before this session's HELLO
    /// reply; but one of them could be taken for it (the same seq and
    /// command). What arrived with or after that reply, and anything left
    /// from before the session or a reopen, is read away before the
    /// caller's request is sent.
    async fn call_with(
        &mut self,
        to: Target,
        cmd: Cmd,
        payload: &[u8],
        timeout_ms: u32,
        retries: usize,
    ) -> Result<Vec<u8>, T::Error> {
        if self.stale {
            self.drain().await?;
        }
        // A relaying node behind another keeps a last request too: each one
        // on the way is opened before a RELAY goes through it.
        let hops = to.hops();
        for n in (1..hops.len()).chain([hops.len()]) {
            let at = Target::through(&hops[..n]).expect("a target's own hops");
            if self.opened.contains(&at) {
                continue;
            }
            let hello = hello_request(self.link_max(at));
            self.attempts(at, Cmd::Hello, &hello, timeout_ms.min(REQUEST_MS), retries)
                .await
                .or_else(|e| match e {
                    // An answer, even a refusal, means the target now keeps
                    // this session's seq.
                    Error::Rejected { .. } | Error::BadResponse => Ok(Vec::new()),
                    e => Err(e),
                })?;
            self.opened.push(at);
            self.drain().await?;
        }
        self.attempts(to, cmd, payload, timeout_ms, retries).await
    }

    /// One request, sent up to `retries` more times when unanswered.
    async fn attempts(
        &mut self,
        to: Target,
        cmd: Cmd,
        payload: &[u8],
        timeout_ms: u32,
        retries: usize,
    ) -> Result<Vec<u8>, T::Error> {
        let hops = to.hops();
        let seq = self.next_seq();
        // One RELAY to the nearest relaying node, its route the hops after
        // it: each relay sends the next one a RELAY of the same frame
        // under this seq, and answers with the node's frame alone.
        let relay_seq = (!hops.is_empty()).then(|| self.next_seq());
        let route: Vec<u8> = hops.iter().skip(1).flat_map(|h| [h.link, h.addr]).collect();
        let mut attempt = 0;
        loop {
            let fl = if attempt == 0 { 0 } else { flags::RETRY };
            let frame = encode(fl, seq, cmd as u8, payload);
            let r = match (hops.first(), hops.last(), relay_seq) {
                (Some(first), Some(last), Some(relay_seq)) => {
                    let relay = Relay {
                        link: first.link,
                        addr: first.addr,
                        timeout_ms: Some(timeout_ms.min(u32::from(u16::MAX)) as u16),
                        route: payload::Route::new(&route).expect("a target's hops fit a route"),
                        inner: &frame,
                    };
                    let p = request(|b| relay.encode(b));
                    let outer = encode(fl, relay_seq, Cmd::Relay as u8, &p);
                    // Each relay waits one request longer than the one
                    // after it, and the PC one longer than the first.
                    let wait_ms = timeout_ms + hops.len() as u32 * REQUEST_MS;
                    let max = usize::from(last.max_payload);
                    self.exchange(relay_seq, Cmd::Relay, &outer, wait_ms)
                        .await
                        .and_then(|resp| relayed(&resp, max, seq, cmd))
                }
                _ => self.exchange(seq, cmd, &frame, timeout_ms).await,
            };
            let r = r.and_then(|p| ok_body(cmd, &p));
            // A refusal of the wire version is sent again too: a bit the
            // link flipped in the version byte of the request (the node
            // refuses it naming its own version) or of the answer reads the
            // same as a peer of another version, which refuses each resend.
            let again = matches!(
                r,
                Err(Error::Timeout | Error::Relay(Status::Timeout) | Error::WireVersion { .. })
            );
            // A refusal naming this side's own version: the request reached
            // the node with its version byte changed and did not run, so
            // even a command that is not safe to repeat goes again.
            let not_run =
                matches!(r, Err(Error::WireVersion { peer }) if peer == dagon_proto::PROTO_VERSION);
            let limit = if not_run {
                RETRY_BACKOFF_MS.len()
            } else {
                retries
            };
            if !again || attempt >= limit {
                return r;
            }
            self.clock.sleep_ms(RETRY_BACKOFF_MS[attempt]).await;
            attempt += 1;
        }
    }

    async fn hello_with(
        &mut self,
        to: Target,
        timeout_ms: u32,
        retry: bool,
    ) -> Result<HelloResp, T::Error> {
        let b = hello_request(self.link_max(to));
        let body = if retry {
            self.call(to, Cmd::Hello, &b, timeout_ms).await?
        } else {
            self.call_once(to, Cmd::Hello, &b, timeout_ms).await?
        };
        HelloResp::parse(&body).map_err(|_| Error::BadResponse)
    }

    /// One HELLO with no resend (discovery probes, polls after REBOOT).
    async fn hello_within(&mut self, to: Target, timeout_ms: u32) -> Result<HelloResp, T::Error> {
        self.hello_with(to, timeout_ms, false).await
    }

    pub async fn hello(&mut self, to: Target) -> Result<HelloResp, T::Error> {
        self.hello_with(to, REQUEST_MS, true).await
    }
}

fn hello_request(max: usize) -> Vec<u8> {
    let hello = HelloReq {
        proto_ver: dagon_proto::PROTO_VERSION as u32,
        max_payload: max.min(u16::MAX as usize) as u16,
    };
    request(|b| hello.encode(b))
}

/// The request payload `enc` writes.
pub(crate) fn request(
    enc: impl FnOnce(&mut [u8]) -> core::result::Result<usize, FrameError>,
) -> Vec<u8> {
    let mut p = vec![0u8; max_payload::USB];
    let n = enc(&mut p).expect("a request fits the largest payload");
    p.truncate(n);
    p
}

/// Waits before each resend of a plain request.
pub const RETRY_BACKOFF_MS: [u32; 3] = [50, 100, 200];

/// Commands a resend cannot harm: reads, SHOW, and the transfer
/// and state steps the receiver deduplicates by seq (CONFIRM among them).
/// The command table says which (`dagon_proto::table::CmdSpec::idempotent`).
fn repeatable(cmd: Cmd) -> bool {
    cmd.spec().idempotent
}

fn encode(fl: u8, seq: u8, cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; dagon_proto::frame_len(payload.len())];
    let f = Frame {
        flags: fl,
        seq,
        cmd,
        payload,
    };
    f.encode(&mut out).expect("sized for the payload");
    out
}

/// The node's response payload inside a RELAY response.
/// `max`: the largest payload of the node's link.
fn relayed<E>(resp: &[u8], max: usize, seq: u8, cmd: Cmd) -> Result<Vec<u8>, E> {
    let (status, body) = split_status(resp).ok_or(Error::BadResponse)?;
    if status != Status::Ok {
        return Err(Error::Relay(status));
    }
    let inner = payload::parse_bulk_resp(Cmd::Relay, body).map_err(|_| Error::BadResponse)?;
    // The node's refusal of a frame in another wire version comes back as it left.
    if let Some(peer) = dagon_proto::refusing_version(inner, seq, cmd as u8) {
        return Err(Error::WireVersion { peer });
    }
    let (f, _) = Frame::decode(inner, max).map_err(|_| Error::BadResponse)?;
    if f.flags & flags::RESP == 0 || f.seq != seq || f.cmd != cmd as u8 {
        return Err(Error::BadResponse);
    }
    Ok(f.payload.to_vec())
}

fn ok_body<E>(cmd: Cmd, payload: &[u8]) -> Result<Vec<u8>, E> {
    match split_status(payload) {
        Some((Status::Ok, body)) => Ok(body.to_vec()),
        Some((Status::Frame, body)) if payload::refused_wire(body).is_some() => {
            let peer = payload::refused_wire(body).unwrap_or_default();
            Err(Error::WireVersion { peer })
        }
        Some((status, _)) => Err(Error::Rejected { cmd, status }),
        None => Err(Error::BadResponse),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commands_a_resend_cannot_harm_are_resent() {
        let never = [
            Cmd::Reboot,
            Cmd::EnterRom,
            Cmd::ConfRun,
            Cmd::SubCtl,
            Cmd::I2cRaw,
            Cmd::UartRaw,
        ];
        for c in Cmd::ALL {
            assert_eq!(repeatable(c), !never.contains(&c), "{c:?}");
        }
        // The rest are reads, SHOW and steps the receiver
        // deduplicates by seq.
        for c in [
            Cmd::Hello,
            Cmd::Status,
            Cmd::Version,
            Cmd::XferBegin,
            Cmd::XferData,
            Cmd::XferEnd,
            Cmd::XferHdr,
            Cmd::SetPending,
            Cmd::Confirm,
            Cmd::Show,
            Cmd::Relay,
        ] {
            assert!(repeatable(c), "{c:?}");
        }
    }

    /// A non-OK RELAY status is the relay's own refusal; an OK one carries
    /// the node's answer, whose status is the node's result.
    #[test]
    fn the_relays_refusal_and_the_nodes_answer_are_told_apart() {
        let (seq, cmd) = (3, Cmd::Status);
        let relay_refused = [Status::Arg as u8];
        assert!(matches!(
            relayed::<()>(&relay_refused, max_payload::I2C, seq, cmd),
            Err(Error::Relay(Status::Arg))
        ));

        let mut node = [0u8; dagon_proto::frame_len(1)];
        node[dagon_proto::HEADER_LEN] = Status::Arg as u8;
        let n = dagon_proto::finish(&mut node, flags::RESP, seq, cmd as u8, 1).unwrap();
        let mut outer = vec![0u8; 1 + Relay::RESP_OVERHEAD + n];
        outer[0] = Status::Ok as u8;
        let m = payload::encode_bulk_resp(&node[..n], &mut outer[1..]).unwrap();
        let answer = relayed::<()>(&outer[..1 + m], max_payload::I2C, seq, cmd).unwrap();
        assert!(matches!(
            ok_body::<()>(cmd, &answer),
            Err(Error::Rejected {
                cmd: Cmd::Status,
                status: Status::Arg
            })
        ));
    }
}
