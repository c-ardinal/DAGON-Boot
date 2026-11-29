//! Time limits of the protocol, the per-link limits they depend on, and
//! each node's own limits ([`NodeTimings`]), which come from its MCU
//! definition: how long its erase may take and how long its trial lasts.
//!
//! | Stage | Limit |
//! |---|---|
//! | plain request (HELLO, STATUS, XFER_BEGIN, XFER_DATA, non-final XFER_HDR, REBOOT) | [`REQUEST_MS`] |
//! | the request the node erases on (final XFER_HDR, or XFER_BEGIN without header) | [`NodeTimings::erase_limit_ms`]: the planned erase ([`plan_erase`]) + [`ERASE_MARGIN_MS`]; [`ERASE_FALLBACK_MS`] without an erase layout |
//! | XFER_END, SET_PENDING, CONFIRM (verify or write state) | [`VERIFY_MS`] |
//! | a node-side conformance test, from CONF_RUN to its result | [`NodeTimings::conf_deadline_s`], asked for every [`CONF_POLL_MS`] |
//! | whole image transfer | [`transfer_ms`]: size / link floor ([`link_limits`]) + [`TRANSFER_MARGIN_MS`] |
//! | REBOOT until the expected HELLO (also covers a full rollback) | [`NodeTimings::reboot_wait_ms`]: the delay the app may ask, every trial boot and the boot after them ([`NodeTimings::start_ms`] each) + [`REBOOT_MARGIN_MS`] |
//!
//! The node and the host plan an erase with the same two functions
//! ([`erase_ranges`], [`plan_erase`]) on the same [`EraseLayout`], so the
//! erase a node performs and the wait a host allows for it cannot drift.

use crate::LinkKind;

pub const REQUEST_MS: u32 = 300;

/// How long a relay waits for a node when the RELAY request names no
/// timeout: the plain-response wait.
pub const RELAY_WAIT_MS: u16 = REQUEST_MS as u16;

/// How long a relay waits for the next node of a RELAY whose end node
/// waits `end_ms`, with `hops_after` relays between it and the end node
/// (the RELAY's route): one [`REQUEST_MS`] more for each, so each relay's
/// answer arrives while the one before it still waits. The requester
/// waits one more than the first relay.
pub const fn relay_wait_ms(end_ms: u16, hops_after: usize) -> u16 {
    let more = hops_after as u32 * REQUEST_MS;
    let all = end_ms as u32 + more;
    if all > u16::MAX as u32 {
        u16::MAX
    } else {
        all as u16
    }
}
/// How much longer than a RELAY's own timeout a relaying node waits for
/// its link worker before it answers E_TIMEOUT itself. A requester waits
/// [`REQUEST_MS`] longer than the timeout it names, so the relay's answer,
/// whatever its link worker does, arrives while the requester still waits:
/// a late answer would meet the requester's next request on a busy link.
pub const RELAY_ANSWER_MARGIN_MS: u32 = REQUEST_MS / 3;
pub const VERIFY_MS: u32 = 5_000;
/// Pause between CONF_RESULT polls while a node-side test runs.
pub const CONF_POLL_MS: u32 = 1_000;
/// Added to every conformance deadline.
pub const CONF_MARGIN_S: u32 = 10;
/// One flash write of a node-side test (at most 256 bytes).
pub const CONF_WRITE_MS: u32 = 500;
/// The signature checks of CT-07 in software on the slowest MCU.
pub const CONF_SIGN_MS: u32 = 20_000;
/// Added to a node's rollback in [`NodeTimings::reboot_wait_ms`]: the
/// reboot delay before the reset and a HELLO poll that just missed it.
pub const REBOOT_MARGIN_MS: u32 = 2_000;
/// A node's start ([`NodeTimings::start_ms`]) when its definition gives
/// none (`[watchdog] start_ms`).
pub const START_FALLBACK_MS: u32 = 2_000;
/// The longest a host waits for a node after REBOOT
/// ([`NodeTimings::reboot_wait_ms`]); a definition that needs more is
/// refused.
pub const REBOOT_WAIT_MAX_MS: u32 = 600_000;
pub const TRANSFER_MARGIN_MS: u32 = 30_000;
/// Lowest accepted effective transfer speed on I2C, bytes per second.
pub const I2C_FLOOR_BPS: u32 = 10_000;
/// Lowest accepted effective transfer speed on UART (and direct USB), bytes
/// per second.
pub const UART_FLOOR_BPS: u32 = 5_000;
/// Pause between HELLO polls while waiting for a node to come back.
pub const POLL_MS: u32 = 500;
/// The host's pause between a node's HELLO polls after REBOOT, so CONFIRM
/// lands well inside one trial (one poll costs at most two [`REQUEST_MS`]
/// round trips: RELAY's wait and the node's).
pub const NODE_POLL_MS: u32 = 300;
/// Pauses before CONFIRM is sent again after E_STATE: the image runs but
/// its self-check does not pass yet (its tasks are still starting). Together
/// they stay inside one trial ([`NodeTimings::check`]); an image whose
/// self-check never passes is still reset by its trial watchdog and rolls
/// back. A target that confirms at once never waits.
pub const CONFIRM_RETRY_MS: [u32; 5] = [100, 200, 400, 600, 800];
/// Erase limit of a node whose definition gives no erase layout.
pub const ERASE_FALLBACK_MS: u32 = 30_000;
/// Added to a planned erase's worst case: the request's own round trip.
pub const ERASE_MARGIN_MS: u32 = 1_000;

/// What the run judges a link kind by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkLimits {
    /// The payload limit an agent on the link announces in HELLO.
    pub max_payload: usize,
    /// Lowest accepted effective transfer speed, bytes per second.
    pub floor_bps: u32,
}

/// The limits of `link`; `None` for a kind there are no limits for, which
/// a caller refuses rather than judge it by another kind's.
pub const fn link_limits(link: LinkKind) -> Option<LinkLimits> {
    use dagon_proto::max_payload;
    let (max_payload, floor_bps) = match link {
        LinkKind::I2c => (max_payload::I2C, I2C_FLOOR_BPS),
        LinkKind::Uart => (max_payload::UART, UART_FLOOR_BPS),
        LinkKind::UsbCdc => (max_payload::USB, UART_FLOOR_BPS),
        _ => return None,
    };
    Some(LinkLimits {
        max_payload,
        floor_bps,
    })
}

/// Time allowed for transferring an image of `len` bytes (header included)
/// over a link with `limits`.
pub const fn transfer_ms(len: u32, limits: LinkLimits) -> u32 {
    (len as u64 * 1000 / limits.floor_bps as u64) as u32 + TRANSFER_MARGIN_MS
}

/// Flash erased in `unit`-byte operations from `start` for `len` bytes,
/// each taking at most `unit_max_ms` (`[execution] erase_regions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EraseRegion {
    pub start: u32,
    pub len: u32,
    pub unit: u32,
    pub unit_max_ms: u32,
}

impl EraseRegion {
    /// Regions from generated `(start, len, unit, unit_max_ms)` rows (a
    /// board's or a node's generated erase regions), in a constant.
    pub const fn table<const N: usize>(rows: [(u32, u32, u32, u32); N]) -> [EraseRegion; N] {
        let mut out = [EraseRegion {
            start: 0,
            len: 0,
            unit: 0,
            unit_max_ms: 0,
        }; N];
        let mut i = 0;
        while i < N {
            let (start, len, unit, unit_max_ms) = rows[i];
            out[i] = EraseRegion {
                start,
                len,
                unit,
                unit_max_ms,
            };
            i += 1;
        }
        out
    }
}

/// Where a slot keeps its image header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderPlace {
    /// At the slot start, the body after it.
    Inline,
    /// At `at`, outside the slot; the body from the slot start.
    Detached { at: u32 },
}

/// One XFER target and slot a node receives into (`[[slot_layout]]`):
/// where its bytes start, the largest body (header excluded) and where its
/// header goes. `slot` is the wire slot (0 = A, 1 = B, 2 = factory).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotLayout {
    pub target: u8,
    pub slot: u8,
    pub start: u32,
    pub capacity: u32,
    pub header: HeaderPlace,
}

/// A node's erase geometry and the slots it receives into: everything an
/// erase is planned from. `R` and `S` hold the lists (static tables on a
/// node, vectors on a host).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EraseLayout<R = &'static [EraseRegion], S = &'static [SlotLayout]> {
    pub regions: R,
    pub slots: S,
}

/// One erase operation: `len` bytes from `addr`, at most `max_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EraseOp {
    pub addr: u32,
    pub len: u32,
    pub max_ms: u32,
}

/// `len` bytes from `start` that a transfer erases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u32,
    pub len: u32,
}

/// Why no erase can be planned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// The layout has no slot for this target and slot.
    NoSlot,
    /// The body is larger than the slot's capacity.
    TooLong,
    /// No erase region holds this address.
    Uncovered { addr: u32 },
}

/// The byte ranges a transfer of `hdr_len` header and `body_len` body bytes
/// into `slot` of `target` erases: the slot from its start through the
/// body's last byte (the header first when inline), and a detached header's
/// own bytes.
pub fn erase_ranges(
    slots: &[SlotLayout],
    target: u8,
    slot: u8,
    hdr_len: u32,
    body_len: u32,
) -> Result<[Option<ByteRange>; 2], PlanError> {
    let s = slots
        .iter()
        .find(|s| s.target == target && s.slot == slot)
        .ok_or(PlanError::NoSlot)?;
    if body_len > s.capacity {
        return Err(PlanError::TooLong);
    }
    let range = |start: u32, len: u64| {
        (len > 0).then_some(ByteRange {
            start,
            len: u32::try_from(len).unwrap_or(u32::MAX),
        })
    };
    Ok(match s.header {
        HeaderPlace::Inline => [
            range(s.start, u64::from(hdr_len) + u64::from(body_len)),
            None,
        ],
        HeaderPlace::Detached { at } => {
            [range(at, hdr_len.into()), range(s.start, body_len.into())]
        }
    })
}

/// The erase operations covering `ranges`, in order: each whole erase unit
/// of the region holding the address, aligned to the region's start.
/// Fails when an address of a range lies in no region.
pub fn plan_erase(
    regions: &[EraseRegion],
    ranges: [Option<ByteRange>; 2],
) -> Result<Plan<'_>, PlanError> {
    let plan = Plan {
        regions,
        ranges,
        range: 0,
        at: ranges[0].map_or(0, |r| r.start.into()),
    };
    let mut check = plan.clone();
    while let Some(op) = check.step() {
        op?;
    }
    Ok(plan)
}

/// The erase limit of `plan`: the sum of its operations' worst cases and
/// [`ERASE_MARGIN_MS`], saturating at `u32::MAX`.
pub fn erase_limit_ms(plan: Plan<'_>) -> u32 {
    let ms = plan.fold(u64::from(ERASE_MARGIN_MS), |t, op| t + u64::from(op.max_ms));
    u32::try_from(ms).unwrap_or(u32::MAX)
}

/// The planned erase operations ([`plan_erase`]), in order.
#[derive(Clone, Debug)]
pub struct Plan<'r> {
    regions: &'r [EraseRegion],
    ranges: [Option<ByteRange>; 2],
    range: usize,
    at: u64,
}

impl Plan<'_> {
    fn step(&mut self) -> Option<Result<EraseOp, PlanError>> {
        let end = |r: ByteRange| u64::from(r.start) + u64::from(r.len);
        while !self
            .ranges
            .get(self.range)?
            .is_some_and(|r| self.at < end(r))
        {
            self.range += 1;
            self.at = self
                .ranges
                .get(self.range)
                .copied()
                .flatten()
                .map_or(0, |r| r.start.into());
        }
        {
            let at = self.at;
            let Some(g) = self
                .regions
                .iter()
                .find(|g| at >= u64::from(g.start) && at < u64::from(g.start) + u64::from(g.len))
            else {
                self.ranges = [None, None];
                return Some(Err(PlanError::Uncovered { addr: at as u32 }));
            };
            // `at` lies inside the region, so its offset fits 32 bits and
            // the division is a 32-bit one (no 64-bit divider is linked);
            // only the sums can pass 2^32.
            let unit = g.unit.max(1);
            let off = (at - u64::from(g.start)) as u32;
            let addr = u64::from(g.start) + u64::from(off / unit * unit);
            self.at = addr + u64::from(unit);
            Some(Ok(EraseOp {
                addr: addr as u32,
                len: g.unit,
                max_ms: g.unit_max_ms,
            }))
        }
    }
}

impl Iterator for Plan<'_> {
    type Item = EraseOp;

    fn next(&mut self) -> Option<EraseOp> {
        self.step()?.ok()
    }
}

impl<R: AsRef<[EraseRegion]>, S: AsRef<[SlotLayout]>> EraseLayout<R, S> {
    /// The erase of a transfer of `hdr_len` + `body_len` bytes into `slot`
    /// of `target`: [`erase_ranges`] then [`plan_erase`].
    pub fn plan(
        &self,
        target: u8,
        slot: u8,
        hdr_len: u32,
        body_len: u32,
    ) -> Result<Plan<'_>, PlanError> {
        let ranges = erase_ranges(self.slots.as_ref(), target, slot, hdr_len, body_len)?;
        plan_erase(self.regions.as_ref(), ranges)
    }

    /// The same layout, borrowed.
    pub fn borrowed(&self) -> EraseLayout<&[EraseRegion], &[SlotLayout]> {
        EraseLayout {
            regions: self.regions.as_ref(),
            slots: self.slots.as_ref(),
        }
    }
}

/// A node's own time limits, from its MCU definition: its erase layout
/// (`[execution] erase_regions` and `[[slot_layout]]`), its trial period
/// (`[watchdog] trial_ms`), the boots a pending image gets
/// (`[watchdog] trial_attempts`) and how long one start takes
/// (`[watchdog] start_ms`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeTimings<L = EraseLayout> {
    pub erase: Option<L>,
    pub trial_ms: u32,
    pub trial_attempts: u8,
    /// The longest from a reset until the image the boot stages start
    /// answers: stage0's and the boot core's checks and the image's own
    /// start ([`START_FALLBACK_MS`] without a definition value).
    pub start_ms: u32,
}

/// The [`NodeTimings::check`] rule a node's timings break.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingError {
    /// `NODE_POLL_MS + 2 * REQUEST_MS < trial_ms`: a poll pause plus a
    /// missed poll must fit one trial.
    PollMissesTrial,
    /// `sum(CONFIRM_RETRY_MS) + NODE_POLL_MS + 2 * REQUEST_MS < trial_ms`:
    /// the CONFIRM retries must fit one trial.
    ConfirmMissesTrial,
    /// [`NodeTimings::reboot_wait_ms`] `<= REBOOT_WAIT_MAX_MS`: the wait
    /// for the new HELLO, which covers a full rollback, must end.
    RebootWaitTooLong,
}

impl core::fmt::Display for TimingError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::PollMissesTrial => {
                "NODE_POLL_MS + 2 x REQUEST_MS must be below watchdog.trial_ms"
            }
            Self::ConfirmMissesTrial => {
                "the CONFIRM retries + NODE_POLL_MS + 2 x REQUEST_MS must be below watchdog.trial_ms"
            }
            Self::RebootWaitTooLong => {
                "watchdog.trial_ms / 2 + watchdog.trial_attempts x (watchdog.trial_ms + watchdog.start_ms) + watchdog.start_ms + REBOOT_MARGIN_MS must be at most REBOOT_WAIT_MAX_MS"
            }
        })
    }
}

impl<L> NodeTimings<L> {
    /// A node no definition describes: the erase limit is
    /// [`ERASE_FALLBACK_MS`]; the trial is the longest and the attempts the
    /// most of the built-in MCU definitions.
    pub const FALLBACK: Self = NodeTimings {
        erase: None,
        trial_ms: 8_000,
        trial_attempts: 3,
        start_ms: START_FALLBACK_MS,
    };

    /// How long a host waits after REBOOT for the node's HELLO: the delay
    /// the app may ask before the reset (at most half the shorter watchdog
    /// period, `dagon_events::Watchdog::reboot_delay_max_ms`, so at most
    /// `trial_ms` / 2), every boot of a full rollback, each trial ended by
    /// the watchdog (`trial_attempts` x (`trial_ms` + `start_ms`)), then the
    /// start of the image it goes back to (`start_ms`), plus
    /// [`REBOOT_MARGIN_MS`]. `None` past `u32`.
    pub fn reboot_wait(&self) -> Option<u32> {
        let trial = u64::from(self.trial_ms) + u64::from(self.start_ms);
        let ms = trial
            .checked_mul(self.trial_attempts.into())?
            .checked_add(u64::from(self.trial_ms / 2))?
            .checked_add(u64::from(self.start_ms))?
            .checked_add(u64::from(REBOOT_MARGIN_MS))?;
        u32::try_from(ms).ok()
    }

    /// [`NodeTimings::reboot_wait`], at most [`REBOOT_WAIT_MAX_MS`] (the
    /// most a definition that passes [`NodeTimings::check`] needs).
    pub fn reboot_wait_ms(&self) -> u32 {
        self.reboot_wait()
            .map_or(REBOOT_WAIT_MAX_MS, |ms| ms.min(REBOOT_WAIT_MAX_MS))
    }

    /// Whether the host's fixed waits fit this node's trial: each rule in
    /// `u64`, an overflow failing the rule it occurs in.
    pub fn check(&self) -> Result<(), TimingError> {
        let trial = u64::from(self.trial_ms);
        let poll = u64::from(NODE_POLL_MS) + 2 * u64::from(REQUEST_MS);
        if poll >= trial {
            return Err(TimingError::PollMissesTrial);
        }
        let retries: u64 = CONFIRM_RETRY_MS.iter().map(|&ms| u64::from(ms)).sum();
        if retries + poll >= trial {
            return Err(TimingError::ConfirmMissesTrial);
        }
        match self.reboot_wait() {
            Some(ms) if ms <= REBOOT_WAIT_MAX_MS => Ok(()),
            _ => Err(TimingError::RebootWaitTooLong),
        }
    }
}

impl<R: AsRef<[EraseRegion]>, S: AsRef<[SlotLayout]>> NodeTimings<EraseLayout<R, S>> {
    /// The limit for the request a transfer of `hdr_len` + `body_len` bytes
    /// into `slot` of `target` erases on. Without a layout, or for a slot it
    /// has no plan for (which the node refuses anyway),
    /// [`ERASE_FALLBACK_MS`].
    pub fn erase_limit_ms(&self, target: u8, slot: u8, hdr_len: u32, body_len: u32) -> u32 {
        self.erase
            .as_ref()
            .and_then(|l| l.plan(target, slot, hdr_len, body_len).ok())
            .map_or(ERASE_FALLBACK_MS, erase_limit_ms)
    }

    /// The slowest single erase operation of the node, with
    /// [`ERASE_MARGIN_MS`]; [`ERASE_FALLBACK_MS`] without a layout.
    fn erase_unit_ms(&self) -> u32 {
        self.erase
            .as_ref()
            .and_then(|l| l.regions.as_ref().iter().map(|r| r.unit_max_ms).max())
            .map_or(ERASE_FALLBACK_MS, |ms| ms.saturating_add(ERASE_MARGIN_MS))
    }

    /// Seconds from CONF_RUN until node-side test `test_id` has its result,
    /// asked for over a link with `limits`: the test's own work (the table
    /// below), its last answer on the link (the longest frame at the
    /// link's floor speed plus one plain round trip), rounded up to
    /// seconds, plus [`CONF_MARGIN_S`]. Saturates at `u16::MAX`. `None`
    /// for a test that does not run in the node.
    ///
    /// | Test | Work |
    /// |---|---|
    /// | CT-01, CT-08 | none that counts |
    /// | CT-02 | two erases of one unit and one write |
    /// | CT-03 | two erases of one unit and two writes |
    /// | CT-07 | [`CONF_SIGN_MS`] |
    pub fn conf_deadline_s(&self, test_id: u8, limits: LinkLimits) -> Option<u16> {
        let erase = u64::from(self.erase_unit_ms());
        let write = u64::from(CONF_WRITE_MS);
        let work = match test_id {
            1 | 8 => 0,
            2 => 2 * erase + write,
            3 => 2 * erase + 2 * write,
            7 => u64::from(CONF_SIGN_MS),
            _ => return None,
        };
        let frame = dagon_proto::frame_len(limits.max_payload) as u64;
        let link = frame * 1000 / u64::from(limits.floor_bps.max(1)) + u64::from(REQUEST_MS);
        let s = (work + link).div_ceil(1000) + u64::from(CONF_MARGIN_S);
        Some(s.min(u64::from(u16::MAX)) as u16)
    }

    /// The same timings, borrowed.
    pub fn borrowed(&self) -> NodeTimings<EraseLayout<&[EraseRegion], &[SlotLayout]>> {
        NodeTimings {
            erase: self.erase.as_ref().map(EraseLayout::borrowed),
            trial_ms: self.trial_ms,
            trial_attempts: self.trial_attempts,
            start_ms: self.start_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_relay_answers_while_the_requester_still_waits() {
        const { assert!(super::RELAY_ANSWER_MARGIN_MS < super::REQUEST_MS) };
    }

    use super::*;

    fn erasing(unit_max_ms: u32) -> NodeTimings<EraseLayout<[EraseRegion; 1], [SlotLayout; 0]>> {
        NodeTimings {
            erase: Some(EraseLayout {
                regions: EraseRegion::table([(0, 1 << 20, 4096, unit_max_ms)]),
                slots: [],
            }),
            trial_ms: 8_000,
            trial_attempts: 3,
            start_ms: START_FALLBACK_MS,
        }
    }

    #[test]
    fn a_conformance_deadline_is_the_tests_work_the_link_and_the_margin() {
        let usb = link_limits(LinkKind::UsbCdc).unwrap();
        let i2c = link_limits(LinkKind::I2c).unwrap();
        let t = erasing(400);
        // USB: a 1,100-byte frame at 5,000 B/s is 220 ms, plus 300 ms.
        assert_eq!(t.conf_deadline_s(1, usb), Some(1 + 10));
        assert_eq!(t.conf_deadline_s(8, usb), Some(1 + 10));
        // Two erases of 400 + 1,000 ms and one write of 500 ms: 3,300 ms.
        assert_eq!(t.conf_deadline_s(2, usb), Some(4 + 10));
        assert_eq!(t.conf_deadline_s(3, usb), Some(5 + 10));
        assert_eq!(t.conf_deadline_s(7, usb), Some(21 + 10));
        // I2C: a 268-byte frame at 10,000 B/s is 26 ms.
        assert_eq!(t.conf_deadline_s(2, i2c), Some(4 + 10));
        assert_eq!(t.conf_deadline_s(4, usb), None, "CT-04 runs from the PC");
        // Without a layout the erase is the fallback.
        let none = NodeTimings::<EraseLayout<[EraseRegion; 0], [SlotLayout; 0]>>::FALLBACK;
        assert_eq!(none.conf_deadline_s(2, usb), Some(62 + 10));
    }

    /// The largest declared times and the slowest link: every formula is
    /// computed without overflow and saturates at `u16::MAX` seconds.
    #[test]
    fn conformance_deadlines_saturate() {
        let slow = LinkLimits {
            max_payload: usize::from(u16::MAX),
            floor_bps: 1,
        };
        for id in [1, 2, 3, 7, 8] {
            let s = erasing(u32::MAX).conf_deadline_s(id, slow).unwrap();
            assert_eq!(s, u16::MAX, "CT-{id:02}");
        }
        let none = LinkLimits {
            max_payload: 256,
            floor_bps: 0,
        };
        assert!(erasing(0).conf_deadline_s(1, none).is_some());
    }

    #[test]
    fn transfer_limit_follows_link_floor() {
        let limits = |k| link_limits(k).unwrap();
        assert_eq!(
            transfer_ms(64 * 1024 + 512, limits(LinkKind::I2c)),
            6_604 + 30_000
        );
        assert_eq!(transfer_ms(10_000, limits(LinkKind::Uart)), 32_000);
    }

    const REGIONS: [EraseRegion; 2] = [
        EraseRegion {
            start: 0x1000,
            len: 0x4000,
            unit: 0x1000,
            unit_max_ms: 100,
        },
        EraseRegion {
            start: 0x5000,
            len: 0x2_0000,
            unit: 0x1_0000,
            unit_max_ms: 900,
        },
    ];
    const SLOTS: [SlotLayout; 2] = [
        SlotLayout {
            target: 1,
            slot: 0,
            start: 0x3000,
            capacity: 0x1_0000,
            header: HeaderPlace::Inline,
        },
        SlotLayout {
            target: 1,
            slot: 1,
            start: 0x1_6000,
            capacity: 0x1_0000,
            header: HeaderPlace::Detached { at: 0x1000 },
        },
    ];
    const LAYOUT: EraseLayout = EraseLayout {
        regions: &REGIONS,
        slots: &SLOTS,
    };

    fn ops(p: Plan<'_>) -> [(u32, u32); 4] {
        let mut out = [(0, 0); 4];
        for (o, op) in out.iter_mut().zip(p) {
            *o = (op.addr, op.len);
        }
        out
    }

    #[test]
    fn a_range_across_regions_takes_each_regions_unit() {
        // 0x3000 + 512 + 0x2000: two small units, then the large unit
        // holding 0x5000.
        let p = LAYOUT.plan(1, 0, 512, 0x2200).unwrap();
        assert_eq!(
            ops(p.clone()),
            [
                (0x3000, 0x1000),
                (0x4000, 0x1000),
                (0x5000, 0x1_0000),
                (0, 0)
            ]
        );
        assert_eq!(erase_limit_ms(p), 100 + 100 + 900 + ERASE_MARGIN_MS);
    }

    #[test]
    fn a_detached_header_is_erased_apart_from_the_body() {
        let p = LAYOUT.plan(1, 1, 512, 10).unwrap();
        assert_eq!(
            ops(p),
            [(0x1000, 0x1000), (0x1_5000, 0x1_0000), (0, 0), (0, 0)]
        );
    }

    #[test]
    fn an_unplannable_transfer_is_refused() {
        assert_eq!(LAYOUT.plan(1, 2, 512, 10).err(), Some(PlanError::NoSlot));
        assert_eq!(
            LAYOUT.plan(1, 0, 512, 0x1_0001).err(),
            Some(PlanError::TooLong)
        );
        // Slot B's body runs past the last region.
        assert_eq!(
            LAYOUT.plan(1, 1, 512, 0x1_0000).err(),
            Some(PlanError::Uncovered { addr: 0x2_5000 })
        );
    }

    /// `Plan::step` as written with 64-bit offsets and division: the
    /// definition its 32-bit form must reproduce bit for bit.
    fn step_wide(
        regions: &[EraseRegion],
        ranges: &mut [Option<ByteRange>; 2],
        range: &mut usize,
        at: &mut u64,
    ) -> Option<Result<EraseOp, PlanError>> {
        let end = |r: ByteRange| u64::from(r.start) + u64::from(r.len);
        while !ranges.get(*range)?.is_some_and(|r| *at < end(r)) {
            *range += 1;
            *at = ranges
                .get(*range)
                .copied()
                .flatten()
                .map_or(0, |r| r.start.into());
        }
        let a = *at;
        let Some(g) = regions
            .iter()
            .find(|g| a >= u64::from(g.start) && a < u64::from(g.start) + u64::from(g.len))
        else {
            *ranges = [None, None];
            return Some(Err(PlanError::Uncovered { addr: a as u32 }));
        };
        let unit = u64::from(g.unit.max(1));
        let addr = u64::from(g.start) + (a - u64::from(g.start)) / unit * unit;
        *at = addr + unit;
        Some(Ok(EraseOp {
            addr: addr as u32,
            len: g.unit,
            max_ms: g.unit_max_ms,
        }))
    }

    /// At the ends of the 32-bit address space, with units of 0, 1 and
    /// `u32::MAX` and ranges of the largest length, every step equals
    /// the 64-bit definition's.
    #[test]
    fn plan_steps_match_the_wide_definition_at_the_range_limits() {
        const TOP: u32 = u32::MAX;
        let region = |start, len, unit| EraseRegion {
            start,
            len,
            unit,
            unit_max_ms: 7,
        };
        let layouts: [&[EraseRegion]; 6] = [
            &[region(0, TOP, 0x1000)],
            &[region(0, TOP, 0)],
            &[region(0, TOP, TOP)],
            &[region(TOP - 0x2fff, 0x3000, 0x1000)],
            &[region(TOP - 0xfff, TOP, 0x1000), region(0, 0x1000, 3)],
            &[region(0x8000_0000, 0x8000_0000, 0x3)],
        ];
        let range = |start, len| Some(ByteRange { start, len });
        let ranges = [
            [range(0, TOP), None],
            [range(TOP - 0x1fff, 0x2000), range(0, 5)],
            [range(TOP, 1), None],
            [range(TOP - 2, TOP), range(TOP - 1, TOP)],
            [None, range(0x8000_0001, 0x10)],
            [range(0x7fff_ffff, 2), None],
            [None, None],
        ];
        for regions in layouts {
            for r in ranges {
                let mut plan = Plan {
                    regions,
                    ranges: r,
                    range: 0,
                    at: r[0].map_or(0, |r| r.start.into()),
                };
                let (mut wr, mut wi, mut wa) = (r, 0, plan.at);
                for n in 0..64 {
                    let wide = step_wide(regions, &mut wr, &mut wi, &mut wa);
                    assert_eq!(plan.step(), wide, "{regions:?} {r:?} step {n}");
                    if wide.is_none() {
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn the_limit_saturates() {
        let regions = [EraseRegion {
            start: 0,
            len: u32::MAX,
            unit: 1,
            unit_max_ms: u32::MAX,
        }];
        let range = Some(ByteRange { start: 0, len: 3 });
        let p = plan_erase(&regions, [range, None]).unwrap();
        assert_eq!(erase_limit_ms(p), u32::MAX);
    }

    #[test]
    fn without_a_layout_the_erase_limit_is_the_fallback() {
        let t: NodeTimings = NodeTimings::FALLBACK;
        assert_eq!(t.erase_limit_ms(1, 0, 512, 10), ERASE_FALLBACK_MS);
        let t = NodeTimings {
            erase: Some(LAYOUT),
            ..t
        };
        assert_eq!(t.erase_limit_ms(1, 0, 512, 10), 100 + ERASE_MARGIN_MS);
        assert_eq!(t.erase_limit_ms(9, 0, 512, 10), ERASE_FALLBACK_MS);
    }

    fn timings(trial_ms: u32, trial_attempts: u8) -> NodeTimings<()> {
        NodeTimings {
            erase: None,
            trial_ms,
            trial_attempts,
            start_ms: START_FALLBACK_MS,
        }
    }

    #[test]
    fn the_fallback_passes_the_check() {
        assert_eq!(NodeTimings::<()>::FALLBACK.check(), Ok(()));
    }

    #[test]
    fn each_rule_holds_at_its_limit() {
        let poll = NODE_POLL_MS + 2 * REQUEST_MS;
        let retries: u32 = CONFIRM_RETRY_MS.iter().sum();
        assert_eq!(timings(poll, 1).check(), Err(TimingError::PollMissesTrial));
        assert_eq!(
            timings(poll + 1, 1).check(),
            Err(TimingError::ConfirmMissesTrial)
        );
        assert_eq!(
            timings(retries + poll, 1).check(),
            Err(TimingError::ConfirmMissesTrial)
        );
        assert_eq!(timings(retries + poll + 1, 1).check(), Ok(()));
        // trial / 2 + 4 x (trial + start) + start + margin: the longest
        // trial within the most, and one ms more past it.
        let start = START_FALLBACK_MS;
        let trial = (REBOOT_WAIT_MAX_MS - REBOOT_MARGIN_MS - 5 * start) * 2 / 9;
        assert!(timings(trial, 4).reboot_wait_ms() <= REBOOT_WAIT_MAX_MS);
        assert_eq!(timings(trial, 4).check(), Ok(()));
        assert_eq!(
            timings(trial + 1, 4).check(),
            Err(TimingError::RebootWaitTooLong)
        );
        assert_eq!(
            timings(trial, 5).check(),
            Err(TimingError::RebootWaitTooLong)
        );
    }

    /// The wait after REBOOT covers a full rollback of the node's own
    /// definition: each trial and each start, the last start included.
    #[test]
    fn the_reboot_wait_covers_every_start_of_a_rollback() {
        let t = NodeTimings {
            start_ms: 2_500,
            ..timings(8_000, 3)
        };
        assert_eq!(
            t.reboot_wait_ms(),
            4_000 + 3 * (8_000 + 2_500) + 2_500 + REBOOT_MARGIN_MS
        );
        // A slower start waits longer: the wait is the definition's.
        let slower = NodeTimings {
            start_ms: 5_000,
            ..t
        };
        assert!(slower.reboot_wait_ms() > t.reboot_wait_ms());
        assert_eq!(
            timings(u32::MAX, u8::MAX).reboot_wait_ms(),
            REBOOT_WAIT_MAX_MS
        );
    }

    #[test]
    fn the_largest_values_a_definition_accepts_fail_without_overflow() {
        assert_eq!(
            timings(u32::MAX, u8::MAX).check(),
            Err(TimingError::RebootWaitTooLong)
        );
        assert_eq!(
            timings(u32::MAX, 1).check(),
            Err(TimingError::RebootWaitTooLong)
        );
        assert_eq!(
            timings(8_000, u8::MAX).check(),
            Err(TimingError::RebootWaitTooLong)
        );
    }
}
