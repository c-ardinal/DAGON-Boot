//! [`UdsWire`]: DAGON's `UpdateProtocol` port for UDS. The port's
//! `decode` lends the session a part of the message it was given, so a
//! UDS request (not in DAGON's field form) is put in DAGON's form before
//! the session sees it: [`crate::UdsServer`] stages it as
//! `[sid, context (3 bytes), seq, cmd, DAGON payload]`. `UdsWire` reads
//! that, keeps the SID and the context, and turns the session's answer
//! into the UDS response in place: `[sid + 0x40, echoed bytes, data]`, or
//! `[0x7F, sid, NRC]` when the session refused.

use dagon_agent::{Decoded, UpdateProtocol};
use dagon_proto::field::{read, FieldSpec, MsgSpec};
use dagon_proto::payload::{parse_digest, VersionResp};
use dagon_proto::Status;

use crate::uds::{did_source, field, nrc, nrc_of, sid, DidSource, POSITIVE};

/// Bytes of a staged message before the DAGON payload.
pub const STAGED_AT: usize = 6;
/// The longest UDS response this protocol writes.
pub const RESPONSE_MAX: usize = 3 + VALUE_MAX;
/// The longest data identifier value answered.
pub const VALUE_MAX: usize = 32;

/// `app.request`'s protocol code of this sample's UDS.
pub const PROTOCOL_ID: u8 = 0x80;

/// The header of a staged message: `service`, its context, the session's
/// `seq` and `cmd`.
pub fn stage_head(service: u8, context: [u8; 3], seq: u8, cmd: u8) -> [u8; STAGED_AT] {
    let [a, b, c] = context;
    [service, a, b, c, seq, cmd]
}

/// What a request's response needs: its SID and context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    service: u8,
    context: [u8; 3],
}

/// DAGON's update protocol port for UDS.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UdsWire {
    pending: Option<Pending>,
}

fn served(service: u8) -> bool {
    matches!(
        service,
        sid::READ_DATA_BY_ID
            | sid::REQUEST_DOWNLOAD
            | sid::TRANSFER_DATA
            | sid::TRANSFER_EXIT
            | sid::ROUTINE_CONTROL
            | sid::ECU_RESET
    )
}

const PART_SPEC: MsgSpec = MsgSpec {
    core: 0,
    fields: &[FieldSpec::opt(field::PART_NUMBER as u16, 0, 0x7F)],
    bulk: false,
};
const NOTE_SPEC: MsgSpec = MsgSpec {
    core: 0,
    fields: &[FieldSpec::opt(field::BOOT_NOTE as u16, 0, 0x7F)],
    bulk: false,
};

/// The value of data identifier `id` from a VERSION body, into `out`.
fn did_value(id: u16, body: &[u8], out: &mut [u8; VALUE_MAX]) -> Option<usize> {
    let raw: &[u8] = match did_source(id)? {
        DidSource::AppVersion => {
            let slots = VersionResp::parse(body).ok()?.app_slots?;
            let v = slots.slots.get(usize::from(slots.active))?.version;
            out[..4].copy_from_slice(&v.raw().to_be_bytes());
            return Some(4);
        }
        DidSource::BootCoreVersion => {
            let v = VersionResp::parse(body).ok()?.boot_core?;
            out[..4].copy_from_slice(&v.raw().to_be_bytes());
            return Some(4);
        }
        DidSource::Field(field::PART_NUMBER) => {
            read(body, &PART_SPEC).ok()?.field(&PART_SPEC.fields[0])?
        }
        DidSource::Field(field::BOOT_NOTE) => {
            read(body, &NOTE_SPEC).ok()?.field(&NOTE_SPEC.fields[0])?
        }
        DidSource::Field(_) => return None,
    };
    out.get_mut(..raw.len())?.copy_from_slice(raw);
    Some(raw.len())
}

/// The positive response to `p` from the session's answer `body`, into
/// `out`; `None`: the answer has no value for it.
fn positive(p: Pending, body: &[u8], out: &mut [u8; RESPONSE_MAX]) -> Option<usize> {
    let [a, b, _] = p.context;
    out[0] = p.service + POSITIVE;
    let head = match p.service {
        sid::READ_DATA_BY_ID => {
            let mut v = [0u8; VALUE_MAX];
            let n = did_value(u16::from_be_bytes([a, b]), body, &mut v)?;
            out[1..3].copy_from_slice(&[a, b]);
            out[3..3 + n].copy_from_slice(&v[..n]);
            return Some(3 + n);
        }
        sid::TRANSFER_EXIT => {
            let digest = parse_digest(body).ok()?;
            out.get_mut(1..33)?.copy_from_slice(&digest);
            return Some(33);
        }
        sid::REQUEST_DOWNLOAD => [crate::uds::BLOCK_LENGTH_FORMAT, a, b],
        sid::ROUTINE_CONTROL => [crate::uds::routine::START, a, b],
        // TransferData and ECUReset echo one byte.
        _ => {
            out[1] = a;
            return Some(2);
        }
    };
    out[1..4].copy_from_slice(&head);
    Some(4)
}

impl UpdateProtocol for UdsWire {
    const ID: u8 = PROTOCOL_ID;
    /// The response is written from the start of the buffer, after the
    /// session's answer there was read.
    const PAYLOAD_AT: usize = 0;

    fn decode<'a>(&mut self, message: &'a [u8], max_payload: usize) -> Decoded<'a> {
        match message {
            [service, a, b, c, seq, cmd, rest @ ..] if served(*service) => {
                if rest.len() > max_payload {
                    return Decoded::Dropped;
                }
                self.pending = Some(Pending {
                    service: *service,
                    context: [*a, *b, *c],
                });
                Decoded::Request {
                    seq: *seq,
                    cmd: *cmd,
                    payload: rest,
                }
            }
            [_, ..] => Decoded::Refused,
            [] => Decoded::Dropped,
        }
    }

    /// serviceNotSupported for a SID it does not carry.
    fn refusal(&mut self, message: &[u8], out: &mut [u8]) -> Option<usize> {
        let service = *message.first()?;
        out.get_mut(..3)?
            .copy_from_slice(&[sid::NEGATIVE, service, nrc::SERVICE_NOT_SUPPORTED]);
        Some(3)
    }

    fn reply(&mut self, _seq: u8, _cmd: u8, out: &mut [u8], len: usize) -> Option<usize> {
        let p = self.pending?;
        let (&first, body) = out.get(..len)?.split_first()?;
        let refused = Status::from_u8(first).filter(|s| *s != Status::Ok);
        let mut resp = [0u8; RESPONSE_MAX];
        let n = match refused {
            None => positive(p, body, &mut resp),
            Some(_) => None,
        };
        let n = n.unwrap_or_else(|| {
            let code = match refused {
                Some(_) => nrc_of(p.service, refused),
                None => nrc::CONDITIONS_NOT_CORRECT,
            };
            resp[..3].copy_from_slice(&[sid::NEGATIVE, p.service, code]);
            3
        });
        out.get_mut(..n)?.copy_from_slice(&resp[..n]);
        Some(n)
    }
}
