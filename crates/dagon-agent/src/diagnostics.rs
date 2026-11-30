//! The Diagnostics port: what a node answers beyond DAGON's own values.

/// Values a node answers beyond DAGON's own, through the session
/// ([`crate::Agent::with_ports`]): extra VERSION fields. DAGON's default is
/// [`NoDiagnostics`], which answers none. What it answers is never an input
/// to a decision; DAGON's own fields stay DAGON's.
pub trait Diagnostics {
    /// The VERSION field numbers this may answer, rising (the numbers of
    /// `dagon_proto::payload::version_id::TABLE` the session leaves out, or
    /// others below 32). A number the session sends itself
    /// (`dagon_proto::table::version::RESP`) is never asked; CAPS of VERSION
    /// says the others.
    const VERSION_IDS: &'static [u8];

    /// The value of VERSION field `id`, one of [`Diagnostics::VERSION_IDS`],
    /// written at the start of `out`: its length. `out` is what the reply
    /// has room for after the fields before it, so the reply stays within
    /// what the requester takes. `None`, or a length past `out`: the field
    /// is left out.
    fn version_field(&mut self, id: u8, out: &mut [u8]) -> Option<usize>;
}

/// DAGON's [`Diagnostics`]: nothing beyond DAGON's own values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoDiagnostics;

impl Diagnostics for NoDiagnostics {
    const VERSION_IDS: &'static [u8] = &[];

    fn version_field(&mut self, _id: u8, _out: &mut [u8]) -> Option<usize> {
        None
    }
}
