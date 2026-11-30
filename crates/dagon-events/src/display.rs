//! The `Display` port: what a phase or a boot outcome looks like.
//!
//! At boot the boot core hands its halt (no startable slot) to
//! [`Display::halt`], after the halt's event and with nothing else left
//! to run; DAGON's there is the boot core's own, from the board
//! definition's `[boot] led` and `halt`. In the app and the relay a
//! display task hands the layer's latest state, read through
//! [`crate::Reader`], to [`Display::show`]; DAGON's there is
//! [`NoDisplay`], and no task.

use crate::published::{Latest, Snapshot};

/// What a layer shows of its phase and of the boot outcome. `S` is the
/// layer's [`Snapshot`].
pub trait Display<S: Snapshot = ()> {
    /// Shows a phase: the layer's latest state. Called from a task, never
    /// with interrupts masked. Default: nothing.
    fn show(&mut self, _latest: &Latest<S>) {}

    /// Shows that the boot core halts, until reset. The watchdog no
    /// longer runs and nothing else does.
    fn halt(self) -> !;
}

/// DAGON's [`Display`] in the app and the relay: shows nothing, and a
/// halt (which these layers never ask for) only waits.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoDisplay;

impl<S: Snapshot> Display<S> for NoDisplay {
    fn halt(self) -> ! {
        loop {
            core::hint::spin_loop();
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::cell::RefCell;
    use std::rc::Rc;
    use std::vec::Vec;

    use super::*;
    use crate::event::EventRecord;

    #[derive(Debug, PartialEq, Eq)]
    enum Shown {
        Phase(u32),
        Halt,
    }

    /// A display that records what it was asked to show; its halt ends
    /// the test's thread instead of waiting for a reset.
    struct Recording(Rc<RefCell<Vec<Shown>>>);

    impl Display for Recording {
        fn show(&mut self, latest: &Latest<()>) {
            self.0.borrow_mut().push(Shown::Phase(latest.last.seq));
        }
        fn halt(self) -> ! {
            self.0.borrow_mut().push(Shown::Halt);
            std::panic::panic_any(Shown::Halt)
        }
    }

    /// What a boot core does with its display at the end of a boot that
    /// halts, generic as the boot cores' code is.
    fn end_in_halt<D: Display>(mut d: D, phases: &[u32]) -> ! {
        for &seq in phases {
            d.show(&Latest {
                state: (),
                last: EventRecord {
                    seq,
                    ..EventRecord::default()
                },
            });
        }
        d.halt()
    }

    #[test]
    fn a_display_shows_the_phases_and_the_halt_it_is_given() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let d = Recording(log.clone());
        let ended =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| end_in_halt(d, &[1, 2])));
        let why = ended.expect_err("a halt never returns");
        assert_eq!(why.downcast_ref::<Shown>(), Some(&Shown::Halt));
        assert_eq!(
            *log.borrow(),
            [Shown::Phase(1), Shown::Phase(2), Shown::Halt]
        );
    }

    #[test]
    fn no_display_shows_nothing() {
        let mut d = NoDisplay;
        Display::<()>::show(&mut d, &Latest::default());
        assert_eq!(core::mem::size_of::<NoDisplay>(), 0);
    }
}
