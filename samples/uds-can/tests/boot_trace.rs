//! The boot hook on DAGON's real boot core run (dagon-boot's `BootRun`
//! over DAGON's boot test bench): it notes the slot the boot core chose,
//! and the app's `Diagnostics` answers that note.

use std::cell::Cell;
use std::rc::Rc;

use critical_section as _;
use dagon_agent::Diagnostics;
use dagon_events::{compose_boot, BootExtension};
use uds_can::uds::field;
use uds_can::{BootNote, BootNotes, BootTrace, UdsDiagnostics};

// DAGON's boot test bench: an in-memory flash, signed test images and
// state logs.
#[path = "../../../crates/dagon-core/tests/bench/mod.rs"]
mod bench;
use bench::*;

#[derive(Clone, Default)]
struct Notes(Rc<Cell<Option<BootNote>>>);

impl BootNotes for Notes {
    fn put(&mut self, note: BootNote) {
        self.0.set(Some(note));
    }
    fn get(&self) -> Option<BootNote> {
        self.0.get()
    }
}

/// One real boot core run on `m` with the hook in its chain: the note it
/// left.
fn boot_with_hook(m: &mut Mem) -> Option<BootNote> {
    let notes = Notes::default();
    let every: &'static [u8] = &[1, 2, 3, 4, 5, 6, 7];
    let limits: &'static [BootExtension] = Box::leak(Box::new([BootExtension::new(1000, every)]));
    let mut t = 0;
    let clock = move || {
        t += 1;
        t
    };
    let mut chain = compose_boot(BootTrace::new(notes.clone()), clock, limits);
    let mut run =
        dagon_boot::BootRun::start(&mut chain, m, &LOG, &SLOTS, &cfg(), &verifier(), 8_000);
    run.before_jump(&mut chain);
    run.halt(&mut chain);
    notes.get()
}

#[test]
fn the_hook_notes_the_confirmed_slot() {
    let mut m = Mem::new();
    let a = install(&mut m, A, &image(A, 0));
    write_log(&mut m, 0, 1, &[(kind::PROVISION, a), (kind::CONFIRMED, a)]);
    assert_eq!(
        boot_with_hook(&mut m),
        Some(BootNote {
            slot: A,
            trial: false
        })
    );
}

#[test]
fn the_hook_notes_a_trial() {
    let mut m = with_pending_b();
    let note = boot_with_hook(&mut m);
    assert_eq!(
        note,
        Some(BootNote {
            slot: B,
            trial: true
        })
    );
    // The app answers it as its boot note field.
    let notes = Notes::default();
    notes.0.set(note);
    let mut d = UdsDiagnostics::new(b"P", notes);
    let mut out = [0u8; 8];
    assert_eq!(d.version_field(field::BOOT_NOTE, &mut out), Some(2));
    assert_eq!(out[..2], [B, 1]);
}

#[test]
fn nothing_to_start_leaves_no_note() {
    let mut m = Mem::new();
    assert_eq!(boot_with_hook(&mut m), None);
}
