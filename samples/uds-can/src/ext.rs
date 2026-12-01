//! What the sample plugs into DAGON's ports besides the protocol: the
//! app's extension ([`UdsApp`]), the extra VERSION fields the UDS data
//! identifiers read ([`UdsDiagnostics`]) and the boot core's hook that
//! records which slot this start runs ([`BootTrace`]).

use dagon_agent::Diagnostics;
use dagon_boot::sequence;
use dagon_events::{
    Accept, Ctx, Delay, Event, Extension, Health, RebootRequest, TrialInfo, UpdateOffer,
};

use crate::uds::field;

/// The vehicle as the app sees it: the conditions an update and a
/// confirm depend on. The board's app provides it (its own signals);
/// tests inject theirs.
pub trait Vehicle {
    /// Whether the vehicle stands still: an update is taken only then.
    fn stationary(&self) -> bool;
    /// The new image's own check while it is on trial.
    fn self_test(&self) -> Health;
}

/// How long the reset waits after a reboot was accepted, so the positive
/// response's frames leave first.
pub const RESPONSE_DRAIN_MS: u32 = 20;

/// The app's extension: DAGON's decision points answered from the
/// vehicle's conditions.
pub struct UdsApp<V: Vehicle> {
    vehicle: V,
}

impl<V: Vehicle> UdsApp<V> {
    pub const fn new(vehicle: V) -> Self {
        UdsApp { vehicle }
    }
}

impl<V: Vehicle> Extension for UdsApp<V> {
    fn id(&self) -> &'static str {
        "uds-can"
    }

    /// An update is taken while the vehicle stands still; otherwise the
    /// session refuses it (UDS: conditionsNotCorrect).
    fn accept_update(&mut self, _o: &UpdateOffer, _ctx: &Ctx<'_>) -> Option<Accept> {
        Some(if self.vehicle.stationary() {
            Accept::Yes
        } else {
            Accept::No
        })
    }

    fn allow_reboot_now(&mut self, _r: &RebootRequest, _ctx: &Ctx<'_>) -> Option<Delay> {
        Some(Delay::After(RESPONSE_DRAIN_MS))
    }

    fn self_check(&mut self, _t: &TrialInfo, _ctx: &Ctx<'_>) -> Option<Health> {
        Some(self.vehicle.self_test())
    }
}

/// What the boot core recorded of this start: the slot it started and
/// whether on trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootNote {
    pub slot: u8,
    pub trial: bool,
}

impl BootNote {
    pub const LEN: usize = 2;

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        [self.slot, u8::from(self.trial)]
    }
}

/// Where the boot core leaves its [`BootNote`] for the app: on a board,
/// a word of RAM both keep through the jump (the board's own, outside
/// this sample); in tests, a shared cell.
pub trait BootNotes {
    fn put(&mut self, note: BootNote);
    fn get(&self) -> Option<BootNote>;
}

/// The boot core's extension: records the slot the boot core chose. It
/// only observes; nothing it does changes the decision.
pub struct BootTrace<B: BootNotes> {
    notes: B,
}

impl<B: BootNotes> BootTrace<B> {
    pub const fn new(notes: B) -> Self {
        BootTrace { notes }
    }
}

impl<B: BootNotes> Extension for BootTrace<B> {
    fn id(&self) -> &'static str {
        "uds-can-boot"
    }

    fn on_event(&mut self, e: &Event<'_>, _ctx: &Ctx<'_>) {
        if let Some(c) = e.get::<sequence::SlotChosen>() {
            self.notes.put(BootNote {
                slot: c.slot,
                trial: c.trial,
            });
        }
    }
}

/// The node's values beyond DAGON's, as extra VERSION fields: its part
/// number and the boot core's note of this start. Never an input to a
/// decision.
pub struct UdsDiagnostics<B: BootNotes> {
    part_number: &'static [u8],
    notes: B,
}

impl<B: BootNotes> UdsDiagnostics<B> {
    pub const fn new(part_number: &'static [u8], notes: B) -> Self {
        UdsDiagnostics { part_number, notes }
    }
}

impl<B: BootNotes> Diagnostics for UdsDiagnostics<B> {
    const VERSION_IDS: &'static [u8] = &[field::PART_NUMBER, field::BOOT_NOTE];

    fn version_field(&mut self, id: u8, out: &mut [u8]) -> Option<usize> {
        let note;
        let value: &[u8] = match id {
            field::PART_NUMBER => self.part_number,
            field::BOOT_NOTE => {
                note = self.notes.get()?.to_bytes();
                &note
            }
            _ => return None,
        };
        out.get_mut(..value.len())?.copy_from_slice(value);
        Some(value.len())
    }
}
