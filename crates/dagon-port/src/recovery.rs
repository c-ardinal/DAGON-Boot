//! The `Recovery` port: a way into a loader other than DAGON's agent.

/// Recovery paths a node offers (port `Recovery`): ways into a loader
/// other than its DAGON agent, such as a vendor download mode, each named
/// by its ENTER_ROM method (`dagon_proto::payload::rom_method`, the
/// definition's `[[rom_entry]]`). DAGON's own are those the MCU and board
/// definitions name, implemented by the MCU package; BOOTSEL/UF2, the
/// factory image and a host-driven ROM entry need no code on the node.
///
/// Additive: an extension adds a path, never removes DAGON's. Combine
/// them with [`AlsoRecovery`], which keeps every path DAGON offers as
/// DAGON's.
pub trait Recovery {
    /// Whether `method` can be entered now (a request for one that cannot
    /// is refused before anything runs).
    fn offers(&self, method: u8) -> bool;

    /// Enters `method`, called once the request's OK has left the node.
    /// Returns when the path did not take or ends in a reset the caller
    /// makes (the caller then resets, into the loader if it took).
    fn enter(&mut self, method: u8);
}

/// No recovery path.
impl Recovery for () {
    fn offers(&self, _: u8) -> bool {
        false
    }
    fn enter(&mut self, _: u8) {}
}

/// DAGON's recovery paths with an extension's: a method DAGON offers is
/// always DAGON's, so the extension only adds the methods DAGON lacks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlsoRecovery<D, E> {
    pub dagon: D,
    pub extension: E,
}

impl<D: Recovery, E: Recovery> Recovery for AlsoRecovery<D, E> {
    fn offers(&self, method: u8) -> bool {
        self.dagon.offers(method) || self.extension.offers(method)
    }

    fn enter(&mut self, method: u8) {
        if self.dagon.offers(method) {
            self.dagon.enter(method);
        } else if self.extension.offers(method) {
            self.extension.enter(method);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Offers `methods`; records what it entered.
    #[derive(Default)]
    struct Paths {
        methods: &'static [u8],
        entered: Option<u8>,
    }

    impl Recovery for Paths {
        fn offers(&self, method: u8) -> bool {
            self.methods.contains(&method)
        }
        fn enter(&mut self, method: u8) {
            self.entered = Some(method);
        }
    }

    fn paths(methods: &'static [u8]) -> Paths {
        Paths {
            methods,
            entered: None,
        }
    }

    #[test]
    fn an_extension_adds_a_path_and_never_takes_dagons() {
        let mut r = AlsoRecovery {
            dagon: paths(&[1]),
            extension: paths(&[1, 7]),
        };
        assert!(r.offers(1) && r.offers(7) && !r.offers(2));
        r.enter(1);
        assert_eq!((r.dagon.entered, r.extension.entered), (Some(1), None));
        r.enter(7);
        assert_eq!(r.extension.entered, Some(7));
        r.dagon.entered = None;
        r.extension.entered = None;
        r.enter(2);
        assert_eq!((r.dagon.entered, r.extension.entered), (None, None));
    }

    #[test]
    fn none_offers_nothing() {
        assert!((0..=u8::MAX).all(|m| !().offers(m)));
    }
}
