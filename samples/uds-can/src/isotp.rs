//! ISO-TP (ISO 15765-2) on classic CAN: 8-byte frames padded with
//! [`PAD`], normal addressing. One [`IsoTp`] is one end of one pair of
//! CAN IDs; which IDs those are is the bus adapter's business, not the
//! codec's. The codec is a pure state machine over fixed buffers: frames
//! go in with the time they arrived, frames to send come out, and nothing
//! in it waits or touches hardware.

/// Bytes of a classic CAN frame.
pub const CAN_DL: usize = 8;
/// What the unused bytes of a frame are filled with.
pub const PAD: u8 = 0xCC;
/// N_Cr / N_Bs: the most a receiver waits for the next consecutive frame,
/// and a sender for a flow control, in ms.
pub const N_TIMEOUT_MS: u64 = 1000;
/// Flow-control WAITs a sender takes in a row before it gives up.
pub const MAX_WAITS: u8 = 8;

/// One CAN frame's data.
pub type Frame = [u8; CAN_DL];

/// Protocol control information of a frame (its first nibble).
mod pci {
    pub const SINGLE: u8 = 0x0;
    pub const FIRST: u8 = 0x1;
    pub const CONSECUTIVE: u8 = 0x2;
    pub const FLOW: u8 = 0x3;
}

/// Flow status of a flow-control frame.
mod flow {
    pub const CONTINUE: u8 = 0x0;
    pub const WAIT: u8 = 0x1;
    pub const OVERFLOW: u8 = 0x2;
}

/// Why a message was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A consecutive frame out of sequence.
    Sequence,
    /// A message longer than the receive buffer (answered with OVERFLOW).
    Overflow,
    /// N_Cr or N_Bs ran out.
    Timeout,
    /// The peer's flow control said OVERFLOW, or WAIT too often.
    Refused,
    /// A frame that is no ISO-TP frame of classic CAN.
    Malformed,
}

/// What one received frame did.
#[derive(Debug, PartialEq, Eq)]
pub enum Rx<'a> {
    /// Nothing to act on (a frame of a message still arriving, a flow
    /// control for the sender, or a stray frame).
    Nothing,
    /// A whole message.
    Message(&'a [u8]),
    /// A message was dropped.
    Dropped(Fault),
}

fn frame(head: &[u8], data: &[u8]) -> Frame {
    let mut f = [PAD; CAN_DL];
    f[..head.len()].copy_from_slice(head);
    f[head.len()..head.len() + data.len()].copy_from_slice(data);
    f
}

/// STmin as microseconds (ISO 15765-2 table: 0x00-0x7F ms, 0xF1-0xF9
/// 100-900 us, the reserved values as the longest, 127 ms).
pub fn st_min_us(code: u8) -> u32 {
    match code {
        0x00..=0x7F => u32::from(code) * 1000,
        0xF1..=0xF9 => u32::from(code - 0xF0) * 100,
        _ => 127_000,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RxState {
    Idle,
    /// A multi-frame message: `got` of `len` bytes, the next sequence
    /// number, consecutive frames left in this block (0: no limit).
    Receiving {
        len: usize,
        got: usize,
        sn: u8,
        left: u8,
        at_ms: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxState {
    Idle,
    /// The single or first frame is next.
    First,
    /// A flow control is awaited, since `at_ms` (`None`: since the next
    /// [`IsoTp::tick`], the clock unknown when a block ended).
    AwaitFlow {
        at_ms: Option<u64>,
        waits: u8,
    },
    /// Consecutive frames may go: `left` more in this block (0: no limit).
    Sending {
        left: u8,
        block: bool,
    },
}

/// One ISO-TP end: a receiver and a sender over `N`-byte buffers.
pub struct IsoTp<const N: usize> {
    rx: [u8; N],
    rx_state: RxState,
    tx: [u8; N],
    tx_len: usize,
    tx_sent: usize,
    tx_sn: u8,
    tx_state: TxState,
    /// When the message being sent was handed over.
    tx_at_ms: u64,
    /// When the last consecutive frame left (microseconds).
    tx_cf_us: Option<u64>,
    /// The peer's STmin from its last flow control.
    peer_st_min: u8,
    /// The flow control this end sends: its block size and STmin.
    block_size: u8,
    st_min: u8,
    /// A flow control to send before anything else.
    flow_out: Option<Frame>,
}

impl<const N: usize> IsoTp<N> {
    /// An end that asks its peer for blocks of `block_size` consecutive
    /// frames (0: all at once) at least `st_min` (STmin code) apart.
    pub const fn new(block_size: u8, st_min: u8) -> Self {
        IsoTp {
            rx: [0; N],
            rx_state: RxState::Idle,
            tx: [0; N],
            tx_len: 0,
            tx_sent: 0,
            tx_sn: 0,
            tx_state: TxState::Idle,
            tx_at_ms: 0,
            tx_cf_us: None,
            peer_st_min: 0,
            block_size,
            st_min,
            flow_out: None,
        }
    }

    fn flow(&self, status: u8) -> Frame {
        frame(
            &[pci::FLOW << 4 | status, self.block_size, self.st_min],
            &[],
        )
    }

    /// Takes one received frame (`data`: its 1 to 8 data bytes) at
    /// `now_ms`.
    pub fn on_frame(&mut self, data: &[u8], now_ms: u64) -> Rx<'_> {
        let Some(&first) = data.first() else {
            return Rx::Nothing;
        };
        if data.len() > CAN_DL {
            return Rx::Dropped(Fault::Malformed);
        }
        match first >> 4 {
            pci::SINGLE => {
                let len = usize::from(first & 0x0F);
                if len == 0 || len > data.len() - 1 || len > N {
                    return Rx::Dropped(Fault::Malformed);
                }
                // A new message ends one still arriving (ISO 15765-2 9.8.3).
                self.rx_state = RxState::Idle;
                self.rx[..len].copy_from_slice(&data[1..=len]);
                Rx::Message(&self.rx[..len])
            }
            pci::FIRST => {
                let [_, lo, part @ ..] = data else {
                    return Rx::Dropped(Fault::Malformed);
                };
                let len = usize::from(first & 0x0F) << 8 | usize::from(*lo);
                if len < CAN_DL || part.len() != CAN_DL - 2 {
                    return Rx::Dropped(Fault::Malformed);
                }
                self.rx_state = RxState::Idle;
                if len > N {
                    self.flow_out = Some(self.flow(flow::OVERFLOW));
                    return Rx::Dropped(Fault::Overflow);
                }
                self.rx[..part.len()].copy_from_slice(part);
                self.rx_state = RxState::Receiving {
                    len,
                    got: part.len(),
                    sn: 1,
                    left: self.block_size,
                    at_ms: now_ms,
                };
                self.flow_out = Some(self.flow(flow::CONTINUE));
                Rx::Nothing
            }
            pci::CONSECUTIVE => {
                let RxState::Receiving {
                    len, got, sn, left, ..
                } = self.rx_state
                else {
                    return Rx::Nothing;
                };
                if first & 0x0F != sn {
                    self.rx_state = RxState::Idle;
                    return Rx::Dropped(Fault::Sequence);
                }
                let n = (len - got).min(CAN_DL - 1);
                let Some(part) = data.get(1..=n) else {
                    self.rx_state = RxState::Idle;
                    return Rx::Dropped(Fault::Malformed);
                };
                self.rx[got..got + n].copy_from_slice(part);
                let got = got + n;
                if got == len {
                    self.rx_state = RxState::Idle;
                    return Rx::Message(&self.rx[..len]);
                }
                let mut left = left;
                if self.block_size != 0 {
                    left -= 1;
                    if left == 0 {
                        self.flow_out = Some(self.flow(flow::CONTINUE));
                        left = self.block_size;
                    }
                }
                self.rx_state = RxState::Receiving {
                    len,
                    got,
                    sn: (sn + 1) & 0x0F,
                    left,
                    at_ms: now_ms,
                };
                Rx::Nothing
            }
            pci::FLOW => {
                self.on_flow(data, now_ms);
                Rx::Nothing
            }
            _ => Rx::Nothing,
        }
    }

    fn on_flow(&mut self, data: &[u8], now_ms: u64) {
        let TxState::AwaitFlow { waits, .. } = self.tx_state else {
            return;
        };
        let [fc, bs, st, ..] = *data else {
            return;
        };
        match fc & 0x0F {
            flow::CONTINUE => {
                // STmin also runs across flow controls: the time of the
                // last consecutive frame is kept until the next message.
                self.peer_st_min = st;
                self.tx_state = TxState::Sending {
                    left: bs,
                    block: bs != 0,
                };
            }
            flow::WAIT if waits + 1 < MAX_WAITS => {
                self.tx_state = TxState::AwaitFlow {
                    at_ms: Some(now_ms),
                    waits: waits + 1,
                };
            }
            _ => self.tx_state = TxState::Idle,
        }
    }

    /// Starts sending `msg` (1 to `N` bytes, at most 4095); `false` when
    /// it does not fit or the previous message has not left yet.
    pub fn send(&mut self, msg: &[u8], now_ms: u64) -> bool {
        if msg.is_empty() || msg.len() > N || msg.len() > 0x0FFF || !self.tx_idle() {
            return false;
        }
        self.tx[..msg.len()].copy_from_slice(msg);
        self.tx_len = msg.len();
        self.tx_sent = 0;
        self.tx_sn = 1;
        self.tx_cf_us = None;
        self.tx_state = TxState::First;
        self.tx_at_ms = now_ms;
        true
    }

    /// Whether nothing is being sent.
    pub fn tx_idle(&self) -> bool {
        self.tx_state == TxState::Idle
    }

    /// The STmin the peer asked for, in microseconds: the gap a sender
    /// keeps between consecutive frames.
    pub fn peer_gap_us(&self) -> u32 {
        st_min_us(self.peer_st_min)
    }

    /// When the next consecutive frame may leave (microseconds): the
    /// last one's time plus [`IsoTp::peer_gap_us`]; `None` when no
    /// consecutive frame is waiting for its gap.
    pub fn next_due_us(&self) -> Option<u64> {
        match (self.tx_state, self.tx_cf_us) {
            (TxState::Sending { .. }, Some(at)) => Some(at + u64::from(self.peer_gap_us())),
            _ => None,
        }
    }

    /// The next frame to put on the bus at `now_us` (microseconds), if
    /// any: a flow control first, then the message being sent, as far as
    /// the peer's flow control lets it. A consecutive frame waits until
    /// [`IsoTp::peer_gap_us`] has passed since the last one
    /// ([`IsoTp::next_due_us`]).
    pub fn next_frame(&mut self, now_us: u64) -> Option<Frame> {
        if let Some(f) = self.flow_out.take() {
            return Some(f);
        }
        let len = self.tx_len;
        if self.tx_state == TxState::First {
            if len < CAN_DL {
                self.tx_sent = len;
                self.tx_state = TxState::Idle;
                return Some(frame(&[pci::SINGLE << 4 | len as u8], &self.tx[..len]));
            }
            self.tx_sent = CAN_DL - 2;
            self.tx_state = TxState::AwaitFlow {
                at_ms: Some(self.tx_at_ms),
                waits: 0,
            };
            let head = [pci::FIRST << 4 | (len >> 8) as u8, len as u8];
            return Some(frame(&head, &self.tx[..CAN_DL - 2]));
        }
        let TxState::Sending { left, block } = self.tx_state else {
            return None;
        };
        if self.next_due_us().is_some_and(|due| now_us < due) {
            return None;
        }
        self.tx_cf_us = Some(now_us);
        let n = (len - self.tx_sent).min(CAN_DL - 1);
        let f = frame(
            &[pci::CONSECUTIVE << 4 | self.tx_sn],
            &self.tx[self.tx_sent..self.tx_sent + n],
        );
        self.tx_sent += n;
        self.tx_sn = (self.tx_sn + 1) & 0x0F;
        self.tx_state = if self.tx_sent == len {
            TxState::Idle
        } else if block && left == 1 {
            TxState::AwaitFlow {
                at_ms: None,
                waits: 0,
            }
        } else {
            TxState::Sending {
                left: left.saturating_sub(1),
                block,
            }
        };
        Some(f)
    }

    /// The time is `now_ms`: a message whose next frame is overdue (N_Cr
    /// for one arriving, N_Bs for the flow control awaited) is dropped.
    pub fn tick(&mut self, now_ms: u64) -> Option<Fault> {
        let mut fault = None;
        if let RxState::Receiving { at_ms, .. } = self.rx_state {
            if now_ms.saturating_sub(at_ms) >= N_TIMEOUT_MS {
                self.rx_state = RxState::Idle;
                fault = Some(Fault::Timeout);
            }
        }
        match self.tx_state {
            TxState::AwaitFlow { at_ms: None, waits } => {
                self.tx_state = TxState::AwaitFlow {
                    at_ms: Some(now_ms),
                    waits,
                };
            }
            TxState::AwaitFlow {
                at_ms: Some(at), ..
            } if now_ms.saturating_sub(at) >= N_TIMEOUT_MS => {
                self.tx_state = TxState::Idle;
                fault = Some(Fault::Timeout);
            }
            _ => {}
        }
        fault
    }

    /// Drops what is being received and sent.
    pub fn reset(&mut self) {
        self.rx_state = RxState::Idle;
        self.tx_state = TxState::Idle;
        self.flow_out = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    /// Sends `msg` from `a` to `b`, frame by frame, flow control back;
    /// what `b` received.
    fn carry<const N: usize, const M: usize>(
        a: &mut IsoTp<N>,
        b: &mut IsoTp<M>,
        msg: &[u8],
    ) -> Option<Vec<u8>> {
        assert!(a.send(msg, 0));
        for _ in 0..1000 {
            let mut moved = false;
            if let Some(f) = a.next_frame(0) {
                moved = true;
                if let Rx::Message(m) = b.on_frame(&f, 0) {
                    return Some(m.to_vec());
                }
            }
            if let Some(f) = b.next_frame(0) {
                moved = true;
                a.on_frame(&f, 0);
            }
            if !moved {
                return None;
            }
        }
        None
    }

    #[test]
    fn a_short_message_is_one_padded_single_frame() {
        let mut a = IsoTp::<64>::new(0, 0);
        assert!(a.send(&[0x22, 0xF1, 0x89], 0));
        assert_eq!(
            a.next_frame(0),
            Some([0x03, 0x22, 0xF1, 0x89, PAD, PAD, PAD, PAD])
        );
        assert_eq!(a.next_frame(0), None);
        assert!(a.tx_idle());
    }

    #[test]
    fn long_messages_arrive_whole_in_any_block_size() {
        let msg: Vec<u8> = (0..300u32).map(|i| i as u8).collect();
        for bs in [0, 1, 2, 7] {
            let mut a = IsoTp::<512>::new(0, 0);
            let mut b = IsoTp::<512>::new(bs, 0);
            assert_eq!(
                carry(&mut a, &mut b, &msg).as_deref(),
                Some(&msg[..]),
                "{bs}"
            );
            assert!(a.tx_idle());
        }
        // Exactly 7 and 8 bytes: the edge between single and first frame.
        for n in [7usize, 8] {
            let msg: Vec<u8> = (0..n as u8).collect();
            let mut a = IsoTp::<64>::new(0, 0);
            let mut b = IsoTp::<64>::new(0, 0);
            assert_eq!(carry(&mut a, &mut b, &msg), Some(msg));
        }
    }

    #[test]
    fn the_first_frame_carries_the_length_and_waits_for_flow_control() {
        let mut a = IsoTp::<64>::new(0, 0);
        assert!(a.send(&[7; 20], 0));
        assert_eq!(a.next_frame(0), Some([0x10, 20, 7, 7, 7, 7, 7, 7]));
        assert_eq!(a.next_frame(0), None, "no flow control yet");
        a.on_frame(&[0x30, 0, 0x05], 0);
        assert_eq!(a.next_frame(100), Some([0x21, 7, 7, 7, 7, 7, 7, 7]));
        assert_eq!(a.peer_gap_us(), 5000);
        // STmin 5 ms: the next consecutive frame waits for its gap.
        assert_eq!(a.next_due_us(), Some(5100));
        assert_eq!(a.next_frame(5099), None);
        assert_eq!(a.next_frame(5100), Some([0x22, 7, 7, 7, 7, 7, 7, 7]));
        assert_eq!(a.next_frame(99_999), None);
        assert_eq!(a.next_due_us(), None);
        assert!(a.tx_idle());
    }

    #[test]
    fn the_stmin_gap_also_holds_across_flow_controls() {
        let mut a = IsoTp::<64>::new(0, 0);
        assert!(a.send(&[7; 20], 0));
        assert_eq!(a.next_frame(0), Some([0x10, 20, 7, 7, 7, 7, 7, 7]));
        // BS 1, STmin 5 ms: one consecutive frame per flow control.
        a.on_frame(&[0x30, 1, 0x05], 0);
        assert_eq!(a.next_frame(100), Some([0x21, 7, 7, 7, 7, 7, 7, 7]));
        assert_eq!(a.next_frame(100), None, "the block is over");
        a.on_frame(&[0x30, 1, 0x05], 0);
        assert_eq!(a.next_frame(100), None, "the gap still runs");
        assert_eq!(a.next_frame(5100), Some([0x22, 7, 7, 7, 7, 7, 7, 7]));
        assert!(a.tx_idle());
        // A new message starts without the old gap.
        assert!(a.send(&[8; 20], 5100));
        assert_eq!(a.next_frame(5100), Some([0x10, 20, 8, 8, 8, 8, 8, 8]));
        a.on_frame(&[0x30, 0, 0x05], 5100);
        assert_eq!(a.next_frame(5100), Some([0x21, 8, 8, 8, 8, 8, 8, 8]));
    }

    #[test]
    fn a_lost_consecutive_frame_drops_the_message() {
        let mut b = IsoTp::<64>::new(0, 0);
        assert_eq!(b.on_frame(&[0x10, 20, 1, 2, 3, 4, 5, 6], 0), Rx::Nothing);
        assert_eq!(b.next_frame(0), Some([0x30, 0, 0, PAD, PAD, PAD, PAD, PAD]));
        // SN 1 lost: SN 2 arrives.
        assert_eq!(
            b.on_frame(&[0x22, 0, 0, 0, 0, 0, 0, 0], 0),
            Rx::Dropped(Fault::Sequence)
        );
        // The rest is stray now.
        assert_eq!(b.on_frame(&[0x23, 0, 0, 0, 0, 0, 0, 0], 0), Rx::Nothing);
    }

    #[test]
    fn a_message_longer_than_the_buffer_is_refused_with_overflow() {
        let mut a = IsoTp::<512>::new(0, 0);
        let mut b = IsoTp::<16>::new(0, 0);
        assert!(a.send(&[1; 100], 0));
        let ff = a.next_frame(0).unwrap();
        assert_eq!(b.on_frame(&ff, 0), Rx::Dropped(Fault::Overflow));
        let fc = b.next_frame(0).unwrap();
        assert_eq!(fc[0], 0x32);
        a.on_frame(&fc, 0);
        assert!(a.tx_idle(), "the sender gives up");
        assert_eq!(a.next_frame(0), None);
    }

    #[test]
    fn silence_ends_a_message_after_n_cr_and_n_bs() {
        let mut b = IsoTp::<64>::new(0, 0);
        b.on_frame(&[0x10, 20, 1, 2, 3, 4, 5, 6], 100);
        assert_eq!(b.tick(100 + N_TIMEOUT_MS - 1), None);
        assert_eq!(b.tick(100 + N_TIMEOUT_MS), Some(Fault::Timeout));
        assert_eq!(b.on_frame(&[0x21, 0, 0, 0, 0, 0, 0, 0], 2000), Rx::Nothing);

        let mut a = IsoTp::<64>::new(0, 0);
        a.send(&[0; 20], 0);
        a.next_frame(0);
        assert_eq!(a.tick(N_TIMEOUT_MS), Some(Fault::Timeout));
        assert!(a.tx_idle());
    }

    #[test]
    fn waits_are_taken_up_to_a_limit() {
        let mut a = IsoTp::<64>::new(0, 0);
        a.send(&[0; 20], 0);
        a.next_frame(0);
        for _ in 0..MAX_WAITS - 1 {
            a.on_frame(&[0x31, 0, 0], 0);
            assert!(!a.tx_idle());
        }
        a.on_frame(&[0x31, 0, 0], 0);
        assert!(a.tx_idle());
    }

    #[test]
    fn st_min_codes() {
        assert_eq!(st_min_us(0), 0);
        assert_eq!(st_min_us(0x7F), 127_000);
        assert_eq!(st_min_us(0xF1), 100);
        assert_eq!(st_min_us(0xF9), 900);
        assert_eq!(st_min_us(0x80), 127_000);
    }

    #[test]
    fn malformed_frames_are_dropped() {
        let mut b = IsoTp::<64>::new(0, 0);
        assert_eq!(b.on_frame(&[0x00], 0), Rx::Dropped(Fault::Malformed));
        assert_eq!(b.on_frame(&[0x05, 1, 2], 0), Rx::Dropped(Fault::Malformed));
        assert_eq!(
            b.on_frame(&[0x10, 3, 1, 2, 3, 4, 5, 6], 0),
            Rx::Dropped(Fault::Malformed)
        );
        assert_eq!(b.on_frame(&[], 0), Rx::Nothing);
    }
}
