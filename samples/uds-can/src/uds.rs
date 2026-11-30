//! The UDS (ISO 14229-1) numbers this sample uses: the services it
//! serves, their negative response codes and the data identifiers it
//! answers.

use dagon_proto::Status;

/// Service identifiers of requests. A positive response is the request's
/// plus [`POSITIVE`].
pub mod sid {
    pub const SESSION_CONTROL: u8 = 0x10;
    pub const ECU_RESET: u8 = 0x11;
    pub const READ_DATA_BY_ID: u8 = 0x22;
    pub const ROUTINE_CONTROL: u8 = 0x31;
    pub const REQUEST_DOWNLOAD: u8 = 0x34;
    pub const TRANSFER_DATA: u8 = 0x36;
    pub const TRANSFER_EXIT: u8 = 0x37;
    pub const TESTER_PRESENT: u8 = 0x3E;
    /// The first byte of a negative response.
    pub const NEGATIVE: u8 = 0x7F;
}

/// Added to a request's SID in its positive response.
pub const POSITIVE: u8 = 0x40;
/// The sub-function bit that asks for no positive response.
pub const SUPPRESS: u8 = 0x80;

/// Negative response codes.
pub mod nrc {
    pub const GENERAL_REJECT: u8 = 0x10;
    pub const SERVICE_NOT_SUPPORTED: u8 = 0x11;
    pub const SUB_FUNCTION_NOT_SUPPORTED: u8 = 0x12;
    pub const BAD_LENGTH: u8 = 0x13;
    pub const CONDITIONS_NOT_CORRECT: u8 = 0x22;
    pub const SEQUENCE_ERROR: u8 = 0x24;
    pub const OUT_OF_RANGE: u8 = 0x31;
    pub const TRANSFER_SUSPENDED: u8 = 0x71;
    pub const PROGRAMMING_FAILURE: u8 = 0x72;
    pub const WRONG_BLOCK_COUNTER: u8 = 0x73;
    pub const NOT_IN_SESSION: u8 = 0x7F;
}

/// Diagnostic sessions (0x10 sub-functions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagSession {
    Default = 0x01,
    Programming = 0x02,
    Extended = 0x03,
}

impl DiagSession {
    pub fn of(sub: u8) -> Option<Self> {
        [Self::Default, Self::Programming, Self::Extended]
            .into_iter()
            .find(|s| *s as u8 == sub)
    }
}

/// ECU reset types (0x11 sub-functions).
pub mod reset {
    pub const HARD: u8 = 0x01;
    /// System-supplier specific: reset into the boot core's update session
    /// (DAGON's REBOOT in update mode).
    pub const TO_BOOT_CORE: u8 = 0x60;
}

/// RoutineControl: the one control type served and the routines.
pub mod routine {
    pub const START: u8 = 0x01;
    /// checkProgrammingDependencies: the written image is checked (DAGON
    /// did so at the transfer's end) and set pending for the next boot.
    pub const ACTIVATE: u16 = 0xFF01;
    /// Vehicle-manufacturer specific: confirm the image on trial.
    pub const CONFIRM: u16 = 0x0201;
}

/// The address and length format RequestDownload takes: 4-byte address,
/// 4-byte size.
pub const ADDRESS_AND_LENGTH: u8 = 0x44;
/// The length format of RequestDownload's positive response: a 2-byte
/// maxNumberOfBlockLength.
pub const BLOCK_LENGTH_FORMAT: u8 = 0x20;

/// The logical address RequestDownload takes for an image: its DAGON
/// target in the top byte, its slot in the next, the rest zero.
pub const fn download_address(target: u8, slot: u8) -> u32 {
    (target as u32) << 24 | (slot as u32) << 16
}

/// P2 and P2* server timings in the 0x10 positive response.
pub const P2_MS: u16 = 50;
pub const P2_STAR_MS: u16 = 5000;
/// S3: a non-default session with no request this long ends.
pub const S3_MS: u64 = 5000;

/// Where a data identifier's value comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DidSource {
    /// The running app's version (VERSION's app slots), 4 bytes BE.
    AppVersion,
    /// The running boot core's version (VERSION's boot core), 4 bytes BE.
    BootCoreVersion,
    /// An extra VERSION field the node's `Diagnostics` answers.
    Field(u8),
}

/// The data identifiers answered.
pub mod did {
    pub const BOOT_SOFTWARE: u16 = 0xF180;
    pub const PART_NUMBER: u16 = 0xF188;
    pub const APP_SOFTWARE: u16 = 0xF189;
    /// Vehicle-manufacturer specific: the boot record of this start.
    pub const BOOT_NOTE: u16 = 0xFD00;
}

/// The extra VERSION fields of [`crate::UdsDiagnostics`].
pub mod field {
    pub const PART_NUMBER: u8 = 0x14;
    pub const BOOT_NOTE: u8 = 0x15;
}

/// The source of data identifier `id`; `None`: not answered.
pub fn did_source(id: u16) -> Option<DidSource> {
    match id {
        did::APP_SOFTWARE => Some(DidSource::AppVersion),
        did::BOOT_SOFTWARE => Some(DidSource::BootCoreVersion),
        did::PART_NUMBER => Some(DidSource::Field(field::PART_NUMBER)),
        did::BOOT_NOTE => Some(DidSource::Field(field::BOOT_NOTE)),
        _ => None,
    }
}

/// The negative response code of service `service` refused by DAGON with
/// `refused`.
pub fn nrc_of(service: u8, refused: Option<Status>) -> u8 {
    let transfer = matches!(service, sid::TRANSFER_DATA | sid::TRANSFER_EXIT);
    match refused {
        Some(Status::State) if transfer => nrc::SEQUENCE_ERROR,
        Some(Status::State) => nrc::CONDITIONS_NOT_CORRECT,
        Some(Status::Arg | Status::Range | Status::Unsupported | Status::Field) => {
            nrc::OUT_OF_RANGE
        }
        Some(Status::Flash | Status::Digest | Status::Signature | Status::Key | Status::Compat) => {
            nrc::PROGRAMMING_FAILURE
        }
        _ => nrc::GENERAL_REJECT,
    }
}
