//! Cooperative entry into the ESP32-S3 ROM download mode (ENTER_ROM).
//!
//! On boards without external reset or boot control (the strapping pins are
//! only latched at a chip reset) the node itself switches to the ROM loader
//! on request, after replying:
//!
//! | method | How | When it does not take |
//! |---|---|---|
//! | 1 | `RTC_CNTL_OPTION1_REG.FORCE_DOWNLOAD_BOOT`, then a software reset | normal software reset (the agent answers again) |
//! | 2 | the board's power manager restarts the chip in download mode (`board::BoardDef::pmic_download`); E_UNSUPPORTED when the board has none | normal software reset |
//!
//! They are DAGON's `Recovery` port paths on this MCU ([`RomEntry`]): a
//! request is answered by what a [`Recovery`] offers, and the method runs
//! through it. This module is the request side and is tested on the host;
//! the register work is in `node` ([`Steps`]), method 2 in the board crate.

use dagon_port::Recovery;
use dagon_proto::handler::{self, Ceiling, Handler};
use dagon_proto::payload::{rom_method, CmdSet};
use dagon_proto::{flags, Cmd, Frame, Status, HEADER_LEN};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    ForceDownloadBoot,
    Pmic,
}

/// One action of the switch to the ROM loader, run by `node` in order once
/// the OK reply has left the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Disable the RTC watchdog and keep the super watchdog auto-fed: both
    /// sit in the RTC domain, survive the software reset, and nothing in
    /// the ROM loader feeds them, so a running one would reset the loader
    /// (and with it FORCE_DOWNLOAD_BOOT) a few seconds into flashing.
    StopWatchdogs,
    ForceDownloadBoot,
    /// The board's power manager Download command (it pauses for it to act).
    PmicDownload,
    /// Software reset: into the ROM loader if the method took, otherwise
    /// back into the agent.
    Reset,
}

/// The actions for `method`, in order.
pub const fn steps(method: Method) -> &'static [Step] {
    match method {
        Method::ForceDownloadBoot => &[Step::StopWatchdogs, Step::ForceDownloadBoot, Step::Reset],
        Method::Pmic => &[Step::StopWatchdogs, Step::PmicDownload, Step::Reset],
    }
}

/// DAGON's path for ENTER_ROM `method`: 1 always, 2 when `pmic` (the
/// board's power manager can do it).
pub const fn method(method: u8, pmic: bool) -> Option<Method> {
    match method {
        rom_method::FORCE_DOWNLOAD_BOOT => Some(Method::ForceDownloadBoot),
        rom_method::PMIC if pmic => Some(Method::Pmic),
        _ => None,
    }
}

/// What runs the [`Step`]s of a method on the node.
pub trait Steps {
    /// The board's power manager can restart the chip in download mode.
    fn pmic(&self) -> bool;
    /// Runs `step` (never [`Step::Reset`]: the caller of
    /// [`Recovery::enter`] resets).
    fn run(&mut self, step: Step);
}

/// DAGON's recovery paths on this MCU (port `Recovery`): ENTER_ROM's
/// methods, run by `S`. `enter` runs the method's steps up to the reset
/// and returns; the caller then resets.
pub struct RomEntry<S>(pub S);

impl<S: Steps> Recovery for RomEntry<S> {
    fn offers(&self, m: u8) -> bool {
        method(m, self.0.pmic()).is_some()
    }

    fn enter(&mut self, m: u8) {
        let Some(m) = method(m, self.0.pmic()) else {
            return;
        };
        for &step in steps(m) {
            if step == Step::Reset {
                break;
            }
            self.0.run(step);
        }
    }
}

/// The command this MCU answers in front of the agent. What follows it
/// runs after the reply has left, so the row has no action:
/// [`enter_rom_request`] takes its typed request.
const TABLE: [Handler<(), ()>; 1] = [Handler::deferred(Cmd::EnterRom)];

/// What [`enter_rom_request`] answers: the node's HELLO names it with its
/// agent's commands.
pub const CMDS: CmdSet = handler::cmds(&TABLE);

/// Reply frame size of [`enter_rom_request`].
pub const REPLY_LEN: usize = dagon_proto::frame_len(dagon_proto::payload::REFUSAL_MAX);

/// Answers an ENTER_ROM request: OK with the method to enter through
/// `paths` after the reply has been sent, E_UNSUPPORTED for a method
/// `paths` does not offer (DAGON's: method 2 on a board without it), or
/// E_ARG (nothing to run either way). `None`: not an ENTER_ROM request.
pub fn enter_rom_request<R: Recovery + ?Sized>(
    request: &[u8],
    max_payload: usize,
    paths: &R,
    out: &mut [u8; REPLY_LEN],
) -> Option<(usize, Option<u8>)> {
    let (f, _) = Frame::decode(request, max_payload).ok()?;
    let row = handler::find(&TABLE, f.cmd)?;
    if f.flags & (flags::RESP | flags::EVENT) != 0 {
        return None;
    }
    let asked = row
        .request(f.payload, Ceiling::link(max_payload))
        .and_then(|r| r.enter_rom());
    let (status, method) = match asked.map(|r| r.method) {
        Ok(m) if paths.offers(m) => (Status::Ok, Some(m)),
        Ok(_) => (Status::Unsupported, None),
        Err(s) => (s, None),
    };
    let len = dagon_proto::payload::put_refusal(&mut out[HEADER_LEN..], status, f.cmd, f.payload);
    let n = dagon_proto::finish(out, flags::RESP, f.seq, f.cmd, len).ok()?;
    Some((n, method))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagon_proto::split_status;

    fn req(cmd: u8, payload: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 64];
        let n = Frame {
            flags: 0,
            seq: 9,
            cmd,
            payload,
        }
        .encode(&mut buf)
        .unwrap();
        buf.truncate(n);
        buf
    }

    /// The node's side of the steps: what ran, in order.
    #[derive(Default)]
    struct Ran {
        pmic: bool,
        steps: Vec<Step>,
    }

    impl Steps for Ran {
        fn pmic(&self) -> bool {
            self.pmic
        }
        fn run(&mut self, step: Step) {
            self.steps.push(step);
        }
    }

    fn dagon(pmic: bool) -> RomEntry<Ran> {
        RomEntry(Ran {
            pmic,
            steps: Vec::new(),
        })
    }

    fn answer(r: &[u8], pmic: bool) -> (Status, Option<u8>) {
        let mut out = [0u8; REPLY_LEN];
        let (n, m) = enter_rom_request(r, 1024, &dagon(pmic), &mut out).unwrap();
        let (f, _) = Frame::decode(&out[..n], 1024).unwrap();
        assert_eq!(
            (f.seq, f.cmd, f.flags),
            (9, Cmd::EnterRom as u8, flags::RESP)
        );
        (split_status(f.payload).unwrap().0, m)
    }

    #[test]
    fn methods_and_bad_arguments() {
        for pmic in [false, true] {
            assert_eq!(
                answer(&req(Cmd::EnterRom as u8, &[1]), pmic),
                (Status::Ok, Some(rom_method::FORCE_DOWNLOAD_BOOT))
            );
            for p in [&[][..], &[0], &[3], &[1, 0]] {
                assert_eq!(
                    answer(&req(Cmd::EnterRom as u8, p), pmic),
                    (Status::Arg, None)
                );
            }
        }
        // Method 2 only where the board has a power manager that can do it.
        assert_eq!(
            answer(&req(Cmd::EnterRom as u8, &[2]), true),
            (Status::Ok, Some(rom_method::PMIC))
        );
        assert_eq!(
            answer(&req(Cmd::EnterRom as u8, &[2]), false),
            (Status::Unsupported, None)
        );
    }

    /// ENTER_ROM is the one command answered here, and with an unknown
    /// must field, a field sent twice or a bad length it is refused with
    /// no method to run after the reply.
    #[test]
    fn enter_rom_is_read_before_anything_follows() {
        assert_eq!(CMDS, CmdSet::EMPTY.with(Cmd::EnterRom as u8));
        let mut served = CmdSet::EMPTY;
        dagon_proto::plant::each_probe(|n, p| {
            let mut out = [0u8; REPLY_LEN];
            if let Some((_, method)) = enter_rom_request(&req(n, p), 1024, &dagon(true), &mut out) {
                assert_eq!(method, None);
                served = served.with(n);
            }
        });
        assert_eq!(served, CMDS, "what answers is what it says");
        let commands = dagon_proto::plant::each(&CMDS, |n, plant, p| {
            assert_eq!(
                answer(&req(n, p), true),
                (plant.status(), None),
                "{plant:?}"
            );
        });
        assert_eq!(commands, 1);
    }

    #[test]
    fn watchdogs_stop_before_the_mode_switch_and_reset_comes_last() {
        for m in [Method::ForceDownloadBoot, Method::Pmic] {
            let s = steps(m);
            assert_eq!(s.first(), Some(&Step::StopWatchdogs), "{m:?}");
            assert_eq!(s.last(), Some(&Step::Reset), "{m:?}");
            assert_eq!(s.iter().filter(|&&x| x == Step::Reset).count(), 1);
        }
        assert_eq!(steps(Method::ForceDownloadBoot)[1], Step::ForceDownloadBoot);
        assert_eq!(steps(Method::Pmic)[1], Step::PmicDownload);
    }

    #[test]
    fn other_frames_pass_through() {
        let mut out = [0u8; REPLY_LEN];
        let hello = req(Cmd::Hello as u8, &[0; 6]);
        assert_eq!(
            enter_rom_request(&hello, 1024, &dagon(true), &mut out),
            None
        );
        let mut resp = req(Cmd::EnterRom as u8, &[1]);
        resp[3] = flags::RESP;
        let n = resp.len();
        dagon_proto::finish(&mut resp, flags::RESP, 9, Cmd::EnterRom as u8, n - 12).unwrap();
        assert_eq!(enter_rom_request(&resp, 1024, &dagon(true), &mut out), None);
    }

    /// DAGON's paths run their steps up to the reset, which the caller
    /// makes; a method not offered runs nothing.
    #[test]
    fn dagons_paths_run_their_steps_through_the_port() {
        for (m, pmic, ran) in [
            (
                rom_method::FORCE_DOWNLOAD_BOOT,
                false,
                &[Step::StopWatchdogs, Step::ForceDownloadBoot][..],
            ),
            (
                rom_method::PMIC,
                true,
                &[Step::StopWatchdogs, Step::PmicDownload],
            ),
            (rom_method::PMIC, false, &[]),
            (7, true, &[]),
        ] {
            let mut r = dagon(pmic);
            assert_eq!(r.offers(m), !ran.is_empty(), "{m} {pmic}");
            r.enter(m);
            assert_eq!(r.0.steps, ran, "{m} {pmic}");
        }
    }

    /// Paths an extension adds are answered and entered through the same
    /// port, and DAGON's stay: method 1 is still DAGON's.
    #[test]
    fn an_added_path_is_offered_beside_dagons() {
        struct Vendor(Option<u8>);
        impl Recovery for Vendor {
            fn offers(&self, m: u8) -> bool {
                m == rom_method::PMIC || m == rom_method::FORCE_DOWNLOAD_BOOT
            }
            fn enter(&mut self, m: u8) {
                self.0 = Some(m);
            }
        }
        let mut paths = dagon_port::AlsoRecovery {
            dagon: dagon(false),
            extension: Vendor(None),
        };
        let mut out = [0u8; REPLY_LEN];
        let (_, m) =
            enter_rom_request(&req(Cmd::EnterRom as u8, &[2]), 1024, &paths, &mut out).unwrap();
        assert_eq!(m, Some(rom_method::PMIC));
        paths.enter(rom_method::PMIC);
        assert_eq!(
            (paths.extension.0, &paths.dagon.0.steps[..]),
            (Some(2), &[][..])
        );
        paths.enter(rom_method::FORCE_DOWNLOAD_BOOT);
        assert_eq!(paths.extension.0, Some(2));
        assert_eq!(
            paths.dagon.0.steps,
            [Step::StopWatchdogs, Step::ForceDownloadBoot]
        );
    }
}
