//! [`UdsServer`]: the UDS server of one node on one CAN ID pair. It takes
//! the ISO-TP frames, answers the services that are UDS's own (session
//! control, tester present, the block counter of TransferData) itself,
//! puts every other request in DAGON's form and hands it to the node's
//! update session ([`Session`]), which runs all of DAGON's guards and
//! whose `UdsWire` answers in UDS.

use dagon_agent::{AppChain, Diagnostics, Reply, Transition, Writer};
use dagon_format::{CryptoProvider, SigVerifier};
use dagon_port::SlotStore;
use dagon_proto::payload::{
    encode_confirm, encode_reboot, reboot_mode, target, SetPending, XferBegin, XferChunk,
    IMAGE_HDR_LEN,
};
use dagon_proto::Cmd;

use crate::isotp::{Fault, Frame, IsoTp, Rx};
use crate::uds::{
    did_source, nrc, reset, routine, sid, DiagSession, ADDRESS_AND_LENGTH, P2_MS, P2_STAR_MS,
    POSITIVE, S3_MS, SUPPRESS,
};
use crate::wire::{stage_head, UdsWire, STAGED_AT};

/// The node's update session as the server uses it: DAGON's agent built
/// with [`UdsWire`] (any writer, store, chain and ports), or a test's
/// stand-in.
pub trait Session {
    /// One staged request; `None`: dropped.
    fn handle(&mut self, message: &[u8]) -> Option<Reply<'_>>;
    /// Ends the transfer in progress, if any.
    fn abort(&mut self);
    /// Whether the session's transfer is in progress. The server's
    /// download follows it: a refusal that ended the transfer ends the
    /// download, whatever status (and so NRC) answered it.
    fn transfer_open(&self) -> bool;
}

impl<S, X, V, W, const L: usize, C, D> Session for dagon_agent::Agent<S, X, V, W, L, C, D, UdsWire>
where
    S: SlotStore<Transition = Transition>,
    X: AppChain,
    V: SigVerifier,
    W: Writer,
    C: CryptoProvider,
    D: Diagnostics,
{
    fn handle(&mut self, message: &[u8]) -> Option<Reply<'_>> {
        dagon_agent::Agent::handle(self, message)
    }

    fn abort(&mut self) {
        dagon_agent::Agent::abort(self);
    }

    fn transfer_open(&self) -> bool {
        dagon_agent::Agent::transfer_open(self)
    }
}

/// A download in progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Download {
    target: u8,
    slot: u8,
    total: u32,
    /// Bytes of the blocks accepted.
    done: u32,
    /// Bytes the session took: past `done` when a block was split at the
    /// header's end and only its first part went in.
    taken: u32,
    /// The last block sequence counter accepted, and whether there is one.
    counter: u8,
    any: bool,
}

/// One node's UDS server over `N`-byte buffers: the largest request and
/// response it takes, and its ISO-TP buffers.
pub struct UdsServer<const N: usize> {
    link: IsoTp<N>,
    req: [u8; N],
    stage: [u8; N],
    resp: [u8; N],
    session: DiagSession,
    seq: u8,
    download: Option<Download>,
    /// The image the last download wrote: what ACTIVATE sets pending.
    written: Option<(u8, u8)>,
    heard_ms: u64,
    reboot: Option<u32>,
    block_data: usize,
}

impl<const N: usize> UdsServer<N> {
    /// A server in the default session for a session whose link carries
    /// `max_payload` payload bytes (its `Config::max_payload`).
    pub const fn new(max_payload: u16) -> Self {
        let by_session = max_payload as usize - XferChunk::OVERHEAD;
        let by_buffer = N - STAGED_AT - XferChunk::OVERHEAD;
        let block_data = if by_session < by_buffer {
            by_session
        } else {
            by_buffer
        };
        UdsServer {
            link: IsoTp::new(0, 0),
            req: [0; N],
            stage: [0; N],
            resp: [0; N],
            session: DiagSession::Default,
            seq: 0,
            download: None,
            written: None,
            heard_ms: 0,
            reboot: None,
            block_data,
        }
    }

    /// The data bytes one TransferData takes at most.
    pub fn block_data(&self) -> usize {
        self.block_data
    }

    pub fn session(&self) -> DiagSession {
        self.session
    }

    /// Takes one frame from the request ID at `now_ms`; a whole request is
    /// served at once and its response starts going out
    /// ([`UdsServer::next_frame`]).
    pub fn on_frame<S: Session>(&mut self, data: &[u8], now_ms: u64, s: &mut S) -> Option<Fault> {
        let n = match self.link.on_frame(data, now_ms) {
            Rx::Message(m) => {
                let n = m.len();
                self.req[..n].copy_from_slice(m);
                n
            }
            Rx::Dropped(f) => return Some(f),
            Rx::Nothing => return None,
        };
        self.heard_ms = now_ms;
        let len = self.serve(n, s);
        if len > 0 {
            let sent = self.link.send(&self.resp[..len], now_ms);
            debug_assert!(sent, "a request is answered after its response left");
        }
        None
    }

    /// The next frame for the response ID at `now_us` (microseconds): a
    /// consecutive frame leaves only once the STmin the tester asked for
    /// has passed since the last one ([`UdsServer::next_due_us`]).
    pub fn next_frame(&mut self, now_us: u64) -> Option<Frame> {
        self.link.next_frame(now_us)
    }

    /// When the next frame of the response may leave, when one waits for
    /// the STmin the tester asked for (microseconds); the caller polls
    /// [`UdsServer::next_frame`] again then.
    pub fn next_due_us(&self) -> Option<u64> {
        self.link.next_due_us()
    }

    /// The reboot the session asked for, once its response has left: the
    /// delay before the reset. The caller resets the node.
    pub fn take_reboot(&mut self) -> Option<u32> {
        if self.link.tx_idle() {
            self.reboot.take()
        } else {
            None
        }
    }

    /// The time is `now_ms`: ISO-TP's timeouts, and S3 (a non-default
    /// session left without requests ends, with its download).
    pub fn tick<S: Session>(&mut self, now_ms: u64, s: &mut S) -> Option<Fault> {
        let fault = self.link.tick(now_ms);
        if self.session != DiagSession::Default && now_ms.saturating_sub(self.heard_ms) >= S3_MS {
            self.enter(DiagSession::Default, s);
        }
        fault
    }

    fn enter<S: Session>(&mut self, to: DiagSession, s: &mut S) {
        if self.session == DiagSession::Programming && to != DiagSession::Programming {
            if self.download.take().is_some() {
                s.abort();
            }
            self.written = None;
        }
        self.session = to;
    }

    /// The download as far as the session's transfer goes: none once the
    /// session ended its transfer (a refusal that ends it, its idle
    /// timeout).
    fn sync<S: Session>(&mut self, s: &S) {
        if !s.transfer_open() {
            self.download = None;
        }
    }

    fn negative(&mut self, service: u8, code: u8) -> usize {
        self.resp[..3].copy_from_slice(&[sid::NEGATIVE, service, code]);
        3
    }

    fn positive(&mut self, bytes: &[u8]) -> usize {
        self.resp[..bytes.len()].copy_from_slice(bytes);
        bytes.len()
    }

    /// Hands the payload of `len` bytes staged at `STAGED_AT` to the
    /// session as `cmd` of `service` with `context`: the response's length
    /// and whether it is positive.
    fn call<S: Session>(
        &mut self,
        s: &mut S,
        service: u8,
        context: [u8; 3],
        cmd: Cmd,
        len: usize,
    ) -> (usize, bool) {
        self.seq = self.seq.wrapping_add(1);
        self.stage[..STAGED_AT].copy_from_slice(&stage_head(service, context, self.seq, cmd as u8));
        let Some(r) = s.handle(&self.stage[..STAGED_AT + len]) else {
            return (self.negative(service, nrc::GENERAL_REJECT), false);
        };
        let Some(out) = self.resp.get_mut(..r.frame.len()) else {
            return (self.negative(service, nrc::GENERAL_REJECT), false);
        };
        out.copy_from_slice(r.frame);
        if r.reboot {
            self.reboot = Some(r.reboot_delay_ms);
        }
        let ok = r.frame.first() == Some(&(service + POSITIVE));
        (r.frame.len(), ok)
    }

    /// Serves the request of `n` bytes in `req`: the response's length (0:
    /// none).
    fn serve<S: Session>(&mut self, n: usize, s: &mut S) -> usize {
        let service = self.req[0];
        let sub = self.req.get(1).copied().unwrap_or(0);
        let quiet = sub & SUPPRESS != 0;
        let (len, ok) = match service {
            sid::SESSION_CONTROL => return self.session_control(n, s),
            sid::TESTER_PRESENT if n != 2 => (self.negative(service, nrc::BAD_LENGTH), false),
            sid::TESTER_PRESENT if sub & !SUPPRESS != 0 => (
                self.negative(service, nrc::SUB_FUNCTION_NOT_SUPPORTED),
                false,
            ),
            sid::TESTER_PRESENT => (self.positive(&[service + POSITIVE, 0]), true),
            sid::ECU_RESET => self.ecu_reset(n, s),
            sid::READ_DATA_BY_ID => self.read_data(n, s),
            sid::REQUEST_DOWNLOAD => self.request_download(n, s),
            sid::TRANSFER_DATA => return self.transfer_data(n, s),
            sid::TRANSFER_EXIT => return self.transfer_exit(n, s),
            sid::ROUTINE_CONTROL => self.routine_control(n, s),
            _ => (self.negative(service, nrc::SERVICE_NOT_SUPPORTED), false),
        };
        let subfunction = matches!(
            service,
            sid::TESTER_PRESENT | sid::ECU_RESET | sid::ROUTINE_CONTROL
        );
        if ok && quiet && subfunction {
            0
        } else {
            len
        }
    }

    fn session_control<S: Session>(&mut self, n: usize, s: &mut S) -> usize {
        let service = sid::SESSION_CONTROL;
        if n != 2 {
            return self.negative(service, nrc::BAD_LENGTH);
        }
        let sub = self.req[1];
        let Some(to) = DiagSession::of(sub & !SUPPRESS) else {
            return self.negative(service, nrc::SUB_FUNCTION_NOT_SUPPORTED);
        };
        self.enter(to, s);
        if sub & SUPPRESS != 0 {
            return 0;
        }
        let [p2h, p2l] = P2_MS.to_be_bytes();
        let [sh, sl] = (P2_STAR_MS / 10).to_be_bytes();
        self.positive(&[service + POSITIVE, to as u8, p2h, p2l, sh, sl])
    }

    fn ecu_reset<S: Session>(&mut self, n: usize, s: &mut S) -> (usize, bool) {
        let service = sid::ECU_RESET;
        if n != 2 {
            return (self.negative(service, nrc::BAD_LENGTH), false);
        }
        let kind = self.req[1] & !SUPPRESS;
        let mode = match kind {
            reset::HARD => reboot_mode::NORMAL,
            reset::TO_BOOT_CORE => reboot_mode::UPDATE,
            _ => {
                return (
                    self.negative(service, nrc::SUB_FUNCTION_NOT_SUPPORTED),
                    false,
                )
            }
        };
        let len = encode_reboot(mode, &mut self.stage[STAGED_AT..]).unwrap_or(0);
        self.call(s, service, [kind, 0, 0], Cmd::Reboot, len)
    }

    fn read_data<S: Session>(&mut self, n: usize, s: &mut S) -> (usize, bool) {
        let service = sid::READ_DATA_BY_ID;
        if n != 3 {
            return (self.negative(service, nrc::BAD_LENGTH), false);
        }
        let (hi, lo) = (self.req[1], self.req[2]);
        if did_source(u16::from_be_bytes([hi, lo])).is_none() {
            return (self.negative(service, nrc::OUT_OF_RANGE), false);
        }
        self.call(s, service, [hi, lo, 0], Cmd::Version, 0)
    }

    fn request_download<S: Session>(&mut self, n: usize, s: &mut S) -> (usize, bool) {
        let service = sid::REQUEST_DOWNLOAD;
        if self.session != DiagSession::Programming {
            return (self.negative(service, nrc::NOT_IN_SESSION), false);
        }
        if n != 11 {
            return (self.negative(service, nrc::BAD_LENGTH), false);
        }
        let word = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        let (addr, size) = (word(&self.req[3..7]), word(&self.req[7..11]));
        if self.req[1] != 0 || self.req[2] != ADDRESS_AND_LENGTH || addr & 0xFFFF != 0 {
            return (self.negative(service, nrc::OUT_OF_RANGE), false);
        }
        self.sync(s);
        if self.download.is_some() {
            return (self.negative(service, nrc::CONDITIONS_NOT_CORRECT), false);
        }
        let (t, slot) = ((addr >> 24) as u8, (addr >> 16) as u8);
        let begin = XferBegin {
            target: t,
            slot,
            total_len: size,
            hdr_len: IMAGE_HDR_LEN,
        };
        let len = begin.encode(&mut self.stage[STAGED_AT..]).unwrap_or(0);
        let [bh, bl] = ((self.block_data + 2) as u16).to_be_bytes();
        let (len, ok) = self.call(s, service, [bh, bl, 0], Cmd::XferBegin, len);
        if ok {
            self.written = None;
            self.download = Some(Download {
                target: t,
                slot,
                total: size,
                done: 0,
                taken: 0,
                counter: 0,
                any: false,
            });
        }
        (len, ok)
    }

    fn transfer_data<S: Session>(&mut self, n: usize, s: &mut S) -> usize {
        let service = sid::TRANSFER_DATA;
        if self.session != DiagSession::Programming {
            return self.negative(service, nrc::NOT_IN_SESSION);
        }
        self.sync(s);
        let Some(mut d) = self.download else {
            return self.negative(service, nrc::SEQUENCE_ERROR);
        };
        if n < 3 {
            return self.negative(service, nrc::BAD_LENGTH);
        }
        let counter = self.req[1];
        if d.any && counter == d.counter {
            // A repeat of the block accepted last: answered, not written.
            return self.positive(&[service + POSITIVE, counter]);
        }
        if counter != d.counter.wrapping_add(1) {
            return self.negative(service, nrc::WRONG_BLOCK_COUNTER);
        }
        let len = (n - 2) as u32;
        if n - 2 > self.block_data {
            return self.negative(service, nrc::BAD_LENGTH);
        }
        if d.done + len > d.total {
            return self.negative(service, nrc::TRANSFER_SUSPENDED);
        }
        let hdr = u32::from(IMAGE_HDR_LEN);
        let end = d.done + len;
        let mut out = 0;
        // The header's part goes as XFER_HDR, the body's as XFER_DATA;
        // a part a failed try of this block already wrote is skipped.
        while d.taken < end {
            let (cmd, offset, upto) = if d.taken < hdr {
                (Cmd::XferHdr, d.taken, end.min(hdr))
            } else {
                (Cmd::XferData, d.taken - hdr, end)
            };
            let from = 2 + (d.taken - d.done) as usize;
            let to = 2 + (upto - d.done) as usize;
            let chunk = XferChunk {
                offset,
                data: &self.req[from..to],
            };
            let staged = chunk.encode(&mut self.stage[STAGED_AT..]).unwrap_or(0);
            let (len, ok) = self.call(s, service, [counter, 0, 0], cmd, staged);
            out = len;
            if !ok {
                // A refusal that ended the session's transfer (a header
                // that does not check, a store that fails) ends the
                // download, and a new RequestDownload starts again.
                // Otherwise the transfer stands where the parts taken left
                // it, and a repeat of this block skips them.
                self.download = Some(d);
                self.sync(s);
                return out;
            }
            d.taken = upto;
        }
        d.done = end;
        d.counter = counter;
        d.any = true;
        self.download = Some(d);
        out
    }

    fn transfer_exit<S: Session>(&mut self, n: usize, s: &mut S) -> usize {
        let service = sid::TRANSFER_EXIT;
        if self.session != DiagSession::Programming {
            return self.negative(service, nrc::NOT_IN_SESSION);
        }
        self.sync(s);
        let Some(d) = self.download else {
            return self.negative(service, nrc::SEQUENCE_ERROR);
        };
        if n != 1 {
            return self.negative(service, nrc::BAD_LENGTH);
        }
        let (len, ok) = self.call(s, service, [0; 3], Cmd::XferEnd, 0);
        if ok {
            self.download = None;
            self.written = Some((d.target, d.slot));
        } else {
            // A body that does not verify ends the session's transfer.
            self.sync(s);
        }
        len
    }

    fn routine_control<S: Session>(&mut self, n: usize, s: &mut S) -> (usize, bool) {
        let service = sid::ROUTINE_CONTROL;
        if n < 4 {
            return (self.negative(service, nrc::BAD_LENGTH), false);
        }
        if self.req[1] & !SUPPRESS != routine::START {
            return (
                self.negative(service, nrc::SUB_FUNCTION_NOT_SUPPORTED),
                false,
            );
        }
        let (hi, lo) = (self.req[2], self.req[3]);
        let mut opt = [0u8; 2];
        let Some(o) = opt.get_mut(..n - 4) else {
            return (self.negative(service, nrc::BAD_LENGTH), false);
        };
        o.copy_from_slice(&self.req[4..n]);
        let option = &opt[..n - 4];
        let (cmd, len) = match u16::from_be_bytes([hi, lo]) {
            routine::ACTIVATE => {
                if self.session != DiagSession::Programming {
                    return (self.negative(service, nrc::NOT_IN_SESSION), false);
                }
                let image = match option {
                    &[t, slot] => Some((t, slot)),
                    [] => self.written,
                    _ => return (self.negative(service, nrc::BAD_LENGTH), false),
                };
                let Some((t, slot)) = image else {
                    return (self.negative(service, nrc::SEQUENCE_ERROR), false);
                };
                let p = SetPending { target: t, slot };
                (Cmd::SetPending, p.encode(&mut self.stage[STAGED_AT..]))
            }
            routine::CONFIRM => {
                if self.session == DiagSession::Default {
                    return (self.negative(service, nrc::NOT_IN_SESSION), false);
                }
                let t = match option {
                    &[t] => t,
                    [] => target::APP,
                    _ => return (self.negative(service, nrc::BAD_LENGTH), false),
                };
                (
                    Cmd::Confirm,
                    encode_confirm(t, &mut self.stage[STAGED_AT..]),
                )
            }
            _ => return (self.negative(service, nrc::OUT_OF_RANGE), false),
        };
        self.call(s, service, [hi, lo, 0], cmd, len.unwrap_or(0))
    }
}
