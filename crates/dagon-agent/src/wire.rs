//! The UpdateProtocol port: how a link's messages become the session's
//! requests and its answers become messages.

use dagon_proto::{flags, Frame, FrameError, HEADER_LEN};

/// What a protocol made of one message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decoded<'a> {
    /// A request for the session: command `cmd` (a `dagon_proto::Cmd`
    /// number) with its payload in DAGON's field form. `seq` tells a
    /// repeat from a new request.
    Request { seq: u8, cmd: u8, payload: &'a [u8] },
    /// Not one the session takes, and answered by the protocol itself
    /// ([`UpdateProtocol::refusal`]): a message of another wire version.
    Refused,
    /// Not a request: dropped without an answer.
    Dropped,
}

/// The update protocol: a link's messages mapped onto the session's
/// triggers (identity, status, transfer, switch, reboot, confirm) and its
/// answers mapped back. DAGON's default is [`DagonWire`]; another goes in
/// through [`crate::Agent::with_ports`]. It cannot skip a guard: the
/// session runs the guards on every request, whatever protocol brought it.
pub trait UpdateProtocol {
    /// The protocol's `app.request` code ([`crate::protocol`]).
    const ID: u8;
    /// Where the answer's payload (the status, then the body) starts in
    /// the reply buffer; [`HEADER_LEN`] at most. The buffer has the room
    /// of a DAGON frame of the longest answer.
    const PAYLOAD_AT: usize;

    /// The request in `message`, for links that carry `max_payload`
    /// payload bytes.
    fn decode<'a>(&mut self, message: &'a [u8], max_payload: usize) -> Decoded<'a>;

    /// The protocol's own answer to a `message` [`UpdateProtocol::decode`]
    /// said [`Decoded::Refused`], written to `out` (room for a status and
    /// one field): its length. `None`: no answer.
    fn refusal(&mut self, message: &[u8], out: &mut [u8]) -> Option<usize>;

    /// The message answering request `seq`, `cmd`: frames the `len`
    /// payload bytes the session wrote at [`UpdateProtocol::PAYLOAD_AT`]
    /// of `out`, in place, and returns the message's length from the
    /// start of `out`. `None`: they do not fit.
    fn reply(&mut self, seq: u8, cmd: u8, out: &mut [u8], len: usize) -> Option<usize>;
}

/// DAGON's [`UpdateProtocol`]: the DAGON wire (`dagon_proto` frames).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DagonWire;

impl UpdateProtocol for DagonWire {
    const ID: u8 = crate::protocol::DAGON;
    const PAYLOAD_AT: usize = HEADER_LEN;

    fn decode<'a>(&mut self, message: &'a [u8], max_payload: usize) -> Decoded<'a> {
        match Frame::decode(message, max_payload) {
            Ok((f, _)) if f.flags & (flags::RESP | flags::EVENT) == 0 => Decoded::Request {
                seq: f.seq,
                cmd: f.cmd,
                payload: f.payload,
            },
            Err(FrameError::BadVersion) => Decoded::Refused,
            _ => Decoded::Dropped,
        }
    }

    /// `dagon_proto::version_refusal`.
    fn refusal(&mut self, message: &[u8], out: &mut [u8]) -> Option<usize> {
        dagon_proto::version_refusal(message, out)
    }

    fn reply(&mut self, seq: u8, cmd: u8, out: &mut [u8], len: usize) -> Option<usize> {
        dagon_proto::finish(out, flags::RESP, seq, cmd, len).ok()
    }
}
