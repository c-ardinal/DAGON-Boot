//! State log: a pure fold of records into [`LogState`], plus loading the
//! newest valid face from its [`LogStorage`] (DAGON's: the flash at a
//! [`LogLayout`]) and appending records to it. A log holds
//! the records of the APP slots and of the boot core slots; each target is
//! folded on its own ([`Log::state`], [`Log::core`]), so an MCU keeps both
//! in one face pair or in two.
//!
//! When the face is full or ends in a record failing its CRC (a write cut by
//! power loss), the next append first compacts: it erases the other face,
//! copies the folded state of each target there ([`LogState::carry`]: the
//! records whose fold is that state again, every field of it) and writes
//! that face's header with `generation + 1` last. Until that header is
//! written the old face stays the valid one, so a cut compaction is simply
//! redone. An unconsumed UPDATE_STAY is carried over too, so a hand-over
//! to the boot core's update mode survives a compaction.
//!
//! A node that relays also keeps here which of the nodes it relays to
//! answered at least once ([`Log::peers`], [`Log::note_peer`]): one
//! PEER_SEEN each, and the PEERS_KEPT of the log a first write made, all
//! carried over by a compaction.

use dagon_format::statelog::{
    kind, peer, reason, slot, target, FaceHeader, Record, FACE_HEADER_SIZE, RECORD_SIZE,
};
use dagon_format::Version;
use dagon_port::{Flash, FlashError};
use dagon_proto::payload::{Peer, PeerLog, SlotInfo, SlotState, StatusResp, MAX_PEERS};

/// The image a record refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotRef {
    pub slot: u8,
    pub version: Version,
    /// First 16 bytes of the SHA-256 of the image header.
    pub digest16: [u8; 16],
}

impl SlotRef {
    fn of(r: &Record) -> Self {
        SlotRef {
            slot: r.slot,
            version: r.version,
            digest16: r.digest16,
        }
    }
}

/// The boot state of one target's slots folded from the log, oldest record
/// first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogState {
    pub confirmed: Option<SlotRef>,
    /// Selected for trial and not yet confirmed or rolled back.
    pub pending: Option<SlotRef>,
    /// BOOT_ATTEMPT records written for `pending`.
    pub attempts: u8,
    /// The image last rolled back (never the confirmed one: a re-tried
    /// confirmed image that is rolled back stays the confirmed one).
    pub reverted: Option<SlotRef>,
    /// Reason of the last rollback (0 none).
    pub last_reason: u8,
}

impl LogState {
    /// Applies one APP record. Records for other targets and kinds this
    /// release does not write are ignored.
    pub fn apply(self, r: &Record) -> Self {
        self.apply_for(target::APP, r)
    }

    /// Applies one boot core record (`target::BOOTCORE`), as
    /// [`LogState::apply`].
    pub fn apply_core(self, r: &Record) -> Self {
        self.apply_for(target::BOOTCORE, r)
    }

    fn apply_for(self, t: u8, r: &Record) -> Self {
        if r.target != t {
            return self;
        }
        let this = SlotRef::of(r);
        let reverted = self.reverted.filter(|s| s.slot != r.slot);
        match r.kind {
            kind::PROVISION => LogState {
                confirmed: Some(this),
                ..LogState::default()
            },
            kind::CONFIRMED => LogState {
                confirmed: Some(this),
                pending: None,
                attempts: 0,
                reverted,
                ..self
            },
            kind::SLOT_PENDING => LogState {
                pending: Some(this),
                attempts: 0,
                reverted,
                ..self
            },
            kind::BOOT_ATTEMPT if self.pending.map(|p| p.slot) == Some(r.slot) => LogState {
                attempts: self.attempts.saturating_add(1),
                ..self
            },
            // ROLLBACK: `slot` is where the boot goes back to; the pending
            // image is the one reverted, unless it is the confirmed one.
            kind::ROLLBACK => LogState {
                pending: None,
                attempts: 0,
                reverted: self
                    .pending
                    .filter(|p| Some(*p) != self.confirmed)
                    .or(reverted),
                last_reason: r.reason,
                ..self
            },
            // SNAPSHOT (compaction): the confirmed slot, with `reason`
            // holding the attempts of the pending slot copied before it.
            kind::SNAPSHOT => LogState {
                confirmed: Some(this),
                attempts: if self.pending.is_some() { r.reason } else { 0 },
                reverted,
                ..self
            },
            _ => self,
        }
    }

    /// The records a compaction writes for this state, oldest first: their
    /// fold from an empty log is this state again, every field of it, for
    /// every state a fold of records reaches (`carry_is_exact` and the
    /// Kani proof `compaction_carries_the_whole_state`).
    ///
    /// - the confirmed image as SNAPSHOT, first: a later SNAPSHOT would
    ///   drop a rolled-back marker in the confirmed slot (one slot: the
    ///   image rolled back replaced the confirmed one there);
    /// - the rolled-back image as SLOT_PENDING, then a ROLLBACK with the
    ///   last reason (only the ROLLBACK when no image is rolled back);
    /// - the pending image as SLOT_PENDING, then one BOOT_ATTEMPT per
    ///   attempt.
    pub fn carry(&self) -> impl Iterator<Item = (u8, SlotRef, u8)> {
        let back = self.confirmed.unwrap_or(NO_SLOT);
        let rolled = self.reverted.is_some() || self.last_reason != reason::NONE;
        let pending = self.pending.unwrap_or(NO_SLOT);
        let attempts = if self.pending.is_some() {
            self.attempts
        } else {
            0
        };
        [
            self.confirmed.map(|c| (kind::SNAPSHOT, c, 0)),
            self.reverted.map(|r| (kind::SLOT_PENDING, r, reason::NONE)),
            rolled.then_some((kind::ROLLBACK, back, self.last_reason)),
            self.pending.map(|p| (kind::SLOT_PENDING, p, reason::NONE)),
        ]
        .into_iter()
        .flatten()
        .chain(core::iter::repeat_n(
            (kind::BOOT_ATTEMPT, pending, reason::NONE),
            usize::from(attempts),
        ))
    }

    /// True once the pending slot has been started at least once.
    pub fn on_trial(&self) -> bool {
        self.pending.is_some() && self.attempts > 0
    }

    /// True while `running`, the slot the caller runs from, is the pending
    /// slot on trial. The log alone cannot tell which slot runs: a boot core
    /// that cannot append its BOOT_ATTEMPT or ROLLBACK starts the confirmed
    /// slot while the log still names an open trial, so only the running
    /// image knows its own slot.
    pub fn trying(&self, running: u8) -> bool {
        self.on_trial() && self.pending.is_some_and(|p| p.slot == running)
    }

    /// STATUS of the slots of one image kind. `heads[s]`: the image header
    /// now in slot `s` as a reference (`slot = s`), `None` when it has none;
    /// one entry per slot the kind has, and a slot it does not have is sent
    /// as empty. A log reference counts for a slot only while that same
    /// header is there. `running`: the slot the image of this kind runs
    /// from, as the running image itself knows it ([`slot::NONE`]: none
    /// runs); the pending slot is Trying only while it is that slot, and
    /// Pending otherwise (its trial did not start this boot).
    pub fn status(&self, heads: &[Option<SlotRef>], running: u8, generation: u32) -> StatusResp {
        let mut st = StatusResp {
            active: running,
            confirmed: self.confirmed.map_or(slot::NONE, |c| c.slot),
            attempts: self.attempts,
            last_reason: self.last_reason,
            log_generation: generation,
            ..Default::default()
        };
        for (info, head) in st.slots.iter_mut().zip(heads.iter().copied()) {
            let Some(h) = head else { continue };
            let state = if self.pending == Some(h) {
                if self.trying(running) {
                    SlotState::Trying
                } else {
                    SlotState::Pending
                }
            } else if self.confirmed == Some(h) {
                SlotState::Confirmed
            } else if self.reverted == Some(h) {
                SlotState::Reverted
            } else {
                SlotState::Written
            };
            *info = SlotInfo {
                state,
                version: h.version,
                digest16: h.digest16,
            };
        }
        st
    }
}

/// Records a log must have room for when an image is set pending, so the
/// trials it starts complete without compacting (`max`: the boot attempts
/// a trial gets). An APP trial writes up to `max` BOOT_ATTEMPT, one
/// ROLLBACK and one CONFIRMED; a boot core trial one CONFIRMED or ROLLBACK;
/// with both trials open in one log and the SLOT_PENDING itself, twice
/// that bounds them.
pub const fn trial_room(max: u8) -> u32 {
    2 * (max as u32 + 3)
}

/// Records the app reserves beyond its own room when it writes an
/// UPDATE_STAY ([`Log::request_stay`]): the stay and the boot core's
/// UPDATE_DONE.
pub const STAY_ROOM: u32 = 2;

/// Records a compaction carries for the peers at most: PEERS_KEPT and
/// every PEER_SEEN.
pub const PEER_RECORDS: u32 = 1 + MAX_PEERS as u32;

/// The reference a PEER_SEEN names its peer with.
fn peer_ref(p: Peer) -> SlotRef {
    let mut digest16 = [0; 16];
    digest16[peer::LINK] = p.link;
    digest16[peer::ADDR] = p.addr;
    SlotRef {
        digest16,
        ..NO_SLOT
    }
}

/// The reference of a record that names no slot (UPDATE_STAY, UPDATE_DONE,
/// a carried ROLLBACK with no confirmed image to go back to).
pub const NO_SLOT: SlotRef = SlotRef {
    slot: slot::NONE,
    version: Version::new(0, 0, 0),
    digest16: [0; 16],
};

/// Where the two log faces live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogLayout {
    pub faces: [u32; 2],
    pub face_len: u32,
}

/// Where the state log lives (port `LogStorage`): two faces, 0 and 1, of
/// [`LogStorage::face_len`] bytes each on the medium `M`, addressed by
/// the byte offset from a face's start. [`Log`] reads and writes the
/// medium only through it.
///
/// The log writes each face header ([`FACE_HEADER_SIZE`] bytes, offset 0)
/// and record ([`RECORD_SIZE`] bytes, at the offsets after it) whole,
/// once between erases of the face, the header last; the write unit is
/// the medium's, within them. A write cut short must read back as erased
/// or failing its CRC, and an erased record as erased ([`Record::is_erased`]),
/// so a power cut leaves the log its last whole write.
///
/// DAGON's is [`LogLayout`] over a [`Flash`]: the faces at the MCU
/// definition's flash addresses. A storage is kept in the [`Log`] (so it
/// is `Copy`, a description of where the faces are) and handed the medium
/// on each call, as the log is handed the flash.
pub trait LogStorage<M: ?Sized> {
    /// Bytes in one face: its header and its records.
    fn face_len(&self) -> u32;
    /// Reads `buf.len()` bytes at `offset` of face `face`.
    fn read(
        &self,
        medium: &mut M,
        face: usize,
        offset: u32,
        buf: &mut [u8],
    ) -> Result<(), FlashError>;
    /// Erases face `face` whole.
    fn erase(&self, medium: &mut M, face: usize) -> Result<(), FlashError>;
    /// Writes `data` at `offset` of face `face`, erased there.
    fn write(
        &self,
        medium: &mut M,
        face: usize,
        offset: u32,
        data: &[u8],
    ) -> Result<(), FlashError>;
}

/// DAGON's: face `i` is the `face_len` bytes of the flash at `faces[i]`.
impl<F: Flash + ?Sized> LogStorage<F> for LogLayout {
    fn face_len(&self) -> u32 {
        self.face_len
    }
    fn read(
        &self,
        flash: &mut F,
        face: usize,
        offset: u32,
        buf: &mut [u8],
    ) -> Result<(), FlashError> {
        flash.read(self.faces[face] + offset, buf)
    }
    fn erase(&self, flash: &mut F, face: usize) -> Result<(), FlashError> {
        flash.erase(self.faces[face], self.face_len)
    }
    fn write(
        &self,
        flash: &mut F,
        face: usize,
        offset: u32,
        data: &[u8],
    ) -> Result<(), FlashError> {
        flash.write(self.faces[face] + offset, data)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogError {
    Flash(FlashError),
    /// Neither face has a valid header.
    NoValidFace,
    /// Even a freshly compacted face cannot take the record (face too small).
    Full,
}

impl From<FlashError> for LogError {
    fn from(e: FlashError) -> Self {
        LogError::Flash(e)
    }
}

/// The active log face and its folded state, in the [`LogStorage`] `S`
/// (DAGON's flash layout by default). Each call takes the storage's medium
/// (the flash), never keeping it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Log<S = LogLayout> {
    /// The APP slots.
    pub state: LogState,
    /// The boot core slots (empty in a log that holds no boot core records).
    pub core: LogState,
    /// An UPDATE_STAY no UPDATE_DONE has consumed: the boot core enters
    /// update mode at its start.
    pub update_stay: bool,
    /// The nodes this one relays to that answered at least once
    /// (PEER_SEEN), and whether the log kept every such record since the
    /// first write (PEERS_KEPT).
    pub peers: PeerLog,
    pub generation: u32,
    storage: S,
    /// Bytes of each face (`storage.face_len()` when loaded).
    face_len: u32,
    /// Index of the active face (0 or 1).
    face: usize,
    /// Offset in the active face of the next erased record, `None` when
    /// the face must be compacted before the next append.
    next: Option<u32>,
    next_seq: u32,
}

impl<S: Copy> Log<S> {
    /// Picks the face with a valid header and the largest generation, then
    /// folds its records up to the first erased one. A record failing its CRC
    /// ends the scan.
    pub fn load<M: ?Sized>(medium: &mut M, storage: &S) -> Result<Self, LogError>
    where
        S: LogStorage<M>,
    {
        let mut best: Option<(usize, u32)> = None;
        for i in 0..2 {
            let mut h = [0u8; FACE_HEADER_SIZE];
            storage.read(medium, i, 0, &mut h)?;
            if let Ok(fh) = FaceHeader::parse(&h) {
                if best.is_none_or(|(_, g)| fh.generation > g) {
                    best = Some((i, fh.generation));
                }
            }
        }
        let (face, generation) = best.ok_or(LogError::NoValidFace)?;
        let mut log = Log::empty(storage, storage.face_len(), face, generation);
        let mut at = FACE_HEADER_SIZE as u32;
        while at + RECORD_SIZE as u32 <= log.face_len {
            let mut b = [0u8; RECORD_SIZE];
            storage.read(medium, face, at, &mut b)?;
            if Record::is_erased(&b) {
                log.next = Some(at);
                break;
            }
            let Ok(r) = Record::parse(&b) else {
                // A torn or damaged record ends the scan. It, or one after
                // it, may have been a peer's: the log no longer says it
                // kept them all, and a compaction carries that.
                log.peers.kept = false;
                break;
            };
            log.fold(&r);
            log.next_seq = log.next_seq.max(r.seq.wrapping_add(1));
            at += RECORD_SIZE as u32;
        }
        Ok(log)
    }

    /// An empty log on face `face`, full until `next` is set.
    fn empty(storage: &S, face_len: u32, face: usize, generation: u32) -> Self {
        Log {
            state: LogState::default(),
            core: LogState::default(),
            update_stay: false,
            peers: PeerLog::new(false),
            generation,
            storage: *storage,
            face_len,
            face,
            next: None,
            next_seq: 1,
        }
    }

    /// [`Log::load`], or, only when neither face has a valid header, a new
    /// empty log in face 0 (erased, generation 1): what recovery mode
    /// writes into when the log itself was lost. A flash error is returned
    /// as it is, never taken as leave to erase.
    pub fn load_or_create<M: ?Sized>(medium: &mut M, storage: &S) -> Result<Self, LogError>
    where
        S: LogStorage<M>,
    {
        match Log::load(medium, storage) {
            Err(LogError::NoValidFace) => {
                storage.erase(medium, 0)?;
                storage.write(medium, 0, 0, &FaceHeader { generation: 1 }.to_bytes())?;
                Log::load(medium, storage)
            }
            other => other,
        }
    }

    /// A new log in face 0 holding the APP `records`, made only when
    /// neither face has a valid header (otherwise the log [`Log::load`]
    /// reads, with nothing erased or written): face 0 is erased,
    /// the records go in, and the face header (generation 1) is written
    /// last, so a cut creation leaves no valid face and is simply redone.
    /// The boot core rebuilds a lost log this way ([`crate::boot::rebuild`]).
    pub fn create<M: ?Sized>(
        medium: &mut M,
        storage: &S,
        records: impl IntoIterator<Item = (u8, SlotRef)>,
    ) -> Result<Self, LogError>
    where
        S: LogStorage<M>,
    {
        match Log::load(medium, storage) {
            Err(LogError::NoValidFace) => {}
            other => return other,
        }
        storage.erase(medium, 0)?;
        let mut log = Log::empty(storage, storage.face_len(), 0, 1);
        log.next = Some(FACE_HEADER_SIZE as u32);
        for (kind, at) in records {
            log.append_in_place(medium, target::APP, kind, at, reason::NONE)?;
        }
        storage.write(medium, 0, 0, &FaceHeader { generation: 1 }.to_bytes())?;
        Log::load(medium, storage)
    }

    /// Appends one APP record and folds it into `state`, compacting into the
    /// other face first when this one cannot take it.
    pub fn append<M: ?Sized>(
        &mut self,
        medium: &mut M,
        kind: u8,
        at: SlotRef,
        reason: u8,
    ) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        self.append_for(medium, target::APP, kind, at, reason)
    }

    /// Appends one boot core record and folds it into `core`, as
    /// [`Log::append`].
    pub fn append_core<M: ?Sized>(
        &mut self,
        medium: &mut M,
        kind: u8,
        at: SlotRef,
        reason: u8,
    ) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        self.append_for(medium, target::BOOTCORE, kind, at, reason)
    }

    /// Appends one record of target `t` into the room the active face has,
    /// never compacting (never erasing): `LogError::Full` when it has none.
    /// The boot path writes this way, so no erase runs under a trial
    /// watchdog; [`Log::reserve`] made the room before the trial began.
    pub fn append_in_place<M: ?Sized>(
        &mut self,
        medium: &mut M,
        t: u8,
        kind: u8,
        at: SlotRef,
        reason: u8,
    ) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        let off = self.next.ok_or(LogError::Full)?;
        let r = self.record(t, kind, at, reason);
        self.storage.write(medium, self.face, off, &r.to_bytes())?;
        self.fold(&r);
        self.advance(off);
        Ok(())
    }

    /// Records the active face still takes.
    pub fn room(&self) -> u32 {
        self.next
            .map_or(0, |a| (self.face_len - a) / RECORD_SIZE as u32)
    }

    /// Makes the active face take `records` more records without
    /// compacting, compacting now (outside any trial) when it would not.
    /// The agent calls it before it sets an image pending.
    pub fn reserve<M: ?Sized>(&mut self, medium: &mut M, records: u32) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        if self.room() >= records {
            return Ok(());
        }
        self.compact(medium)?;
        if self.room() >= records {
            Ok(())
        } else {
            Err(LogError::Full)
        }
    }

    /// The app's hand-over to its boot core's update mode (REBOOT mode
    /// 1): makes room for `keep` records (the room the store keeps for
    /// trials) and [`STAY_ROOM`], compacting now when the face lacks it
    /// (the app runs, no trial is waiting), then appends UPDATE_STAY. A
    /// stay already unconsumed is left as it is.
    pub fn request_stay<M: ?Sized>(&mut self, medium: &mut M, keep: u32) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        if self.update_stay {
            return Ok(());
        }
        self.reserve(medium, keep + STAY_ROOM)?;
        self.append_marker(medium, kind::UPDATE_STAY)
    }

    /// The boot core's start: `Ok(true)` when an UPDATE_STAY was waiting,
    /// now consumed by an UPDATE_DONE written into the room the app made
    /// for it. Never compacts or erases: a face without room is
    /// `LogError::Full` and the stay stays unconsumed.
    pub fn take_stay<M: ?Sized>(&mut self, medium: &mut M) -> Result<bool, LogError>
    where
        S: LogStorage<M>,
    {
        if !self.update_stay {
            return Ok(false);
        }
        self.append_marker(medium, kind::UPDATE_DONE)?;
        Ok(true)
    }

    /// Records that peer `p` answered: one PEER_SEEN, written only while
    /// `keep` records (the room the store keeps for trials) stay free
    /// after it, compacting first when the face lacks that (the app
    /// runs, no boot is waiting). `Ok(false)`, nothing written, for a
    /// peer already recorded and for a log that holds as many as it can
    /// ([`PeerLog::is_full`]: it then states nothing about the others).
    pub fn note_peer<M: ?Sized>(
        &mut self,
        medium: &mut M,
        p: Peer,
        keep: u32,
    ) -> Result<bool, LogError>
    where
        S: LogStorage<M>,
    {
        if self.peers.has(p) || self.peers.is_full() {
            return Ok(false);
        }
        self.reserve(medium, keep + 1)?;
        self.append_in_place(
            medium,
            target::APP,
            kind::PEER_SEEN,
            peer_ref(p),
            reason::NONE,
        )?;
        Ok(true)
    }

    /// Appends a node-wide record (UPDATE_STAY, UPDATE_DONE, PEERS_KEPT) in
    /// place.
    fn append_marker<M: ?Sized>(&mut self, medium: &mut M, k: u8) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        self.append_in_place(medium, target::APP, k, NO_SLOT, reason::NONE)
    }

    fn append_for<M: ?Sized>(
        &mut self,
        medium: &mut M,
        t: u8,
        kind: u8,
        at: SlotRef,
        reason: u8,
    ) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        if self.next.is_none() {
            self.compact(medium)?;
        }
        let off = self.next.ok_or(LogError::Full)?;
        let r = self.record(t, kind, at, reason);
        self.storage.write(medium, self.face, off, &r.to_bytes())?;
        self.fold(&r);
        self.advance(off);
        Ok(())
    }

    fn fold(&mut self, r: &Record) {
        self.state = self.state.apply(r);
        self.core = self.core.apply_core(r);
        match r.kind {
            kind::UPDATE_STAY => self.update_stay = true,
            kind::UPDATE_DONE => self.update_stay = false,
            kind::PEERS_KEPT => self.peers.kept = true,
            kind::PEER_SEEN => {
                self.peers.insert(Peer {
                    link: r.digest16[peer::LINK],
                    addr: r.digest16[peer::ADDR],
                });
            }
            _ => {}
        }
    }

    fn record(&self, t: u8, kind: u8, at: SlotRef, reason: u8) -> Record {
        Record {
            kind,
            target: t,
            slot: at.slot,
            reason,
            seq: self.next_seq,
            version: at.version,
            digest16: at.digest16,
        }
    }

    /// Moves past the record just written at offset `off`.
    fn advance(&mut self, off: u32) {
        self.next_seq = self.next_seq.wrapping_add(1);
        let after = off + RECORD_SIZE as u32;
        self.next = (after + RECORD_SIZE as u32 <= self.face_len).then_some(after);
    }

    /// Copies the folded state into the other face and makes it active. On
    /// any error the log stays on the current face, so a retry never erases
    /// the only valid face.
    fn compact<M: ?Sized>(&mut self, medium: &mut M) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        let old = *self;
        let result = self.copy_to_other_face(medium);
        if result.is_err() {
            *self = old;
        }
        result
    }

    fn copy_to_other_face<M: ?Sized>(&mut self, medium: &mut M) -> Result<(), LogError>
    where
        S: LogStorage<M>,
    {
        let carried = [(target::BOOTCORE, self.core), (target::APP, self.state)];
        let stay = self.update_stay;
        let peers = self.peers;
        let generation = self.generation.wrapping_add(1);
        self.face ^= 1;
        self.storage.erase(medium, self.face)?;
        self.next = Some(FACE_HEADER_SIZE as u32);
        self.state = LogState::default();
        self.core = LogState::default();
        self.update_stay = false;
        self.peers = PeerLog::new(false);
        for (t, s) in carried {
            for (kind, at, why) in s.carry() {
                let off = self.next.ok_or(LogError::Full)?;
                let r = self.record(t, kind, at, why);
                self.storage.write(medium, self.face, off, &r.to_bytes())?;
                self.fold(&r);
                self.advance(off);
            }
        }
        if stay {
            self.append_marker(medium, kind::UPDATE_STAY)?;
        }
        if peers.kept {
            self.append_marker(medium, kind::PEERS_KEPT)?;
        }
        for p in peers.peers() {
            self.append_in_place(
                medium,
                target::APP,
                kind::PEER_SEEN,
                peer_ref(*p),
                reason::NONE,
            )?;
        }
        let header = FaceHeader { generation }.to_bytes();
        self.storage.write(medium, self.face, 0, &header)?;
        self.generation = generation;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    fn rec(kind: u8, slot: u8) -> Record {
        Record {
            kind,
            target: target::APP,
            slot,
            reason: reason::NONE,
            seq: 0,
            version: Version::new(1, 0, slot as u16),
            digest16: [slot; 16],
        }
    }

    fn fold(rs: &[Record]) -> LogState {
        rs.iter().fold(LogState::default(), |s, r| s.apply(r))
    }

    fn head(slot: u8) -> Option<SlotRef> {
        Some(SlotRef::of(&rec(kind::PROVISION, slot)))
    }

    /// STATUS of `heads` as the app running from `running` reports it.
    fn states(s: &LogState, heads: [Option<SlotRef>; 2], running: u8) -> [SlotState; 2] {
        let st = s.status(&heads, running, 1);
        [st.slots[0].state, st.slots[1].state]
    }

    #[test]
    fn status_follows_log_and_headers() {
        let (a, b) = (head(0), head(1));
        let s = fold(&[rec(kind::PROVISION, 0)]);
        assert_eq!(
            states(&s, [a, None], 0),
            [SlotState::Confirmed, SlotState::Empty]
        );
        assert_eq!(s.status(&[a, None], 0, 1).confirmed, 0);
        let s = s.apply(&rec(kind::SLOT_PENDING, 1));
        assert_eq!(
            states(&s, [a, b], 0),
            [SlotState::Confirmed, SlotState::Pending]
        );
        let s = s.apply(&rec(kind::BOOT_ATTEMPT, 1));
        assert_eq!(
            states(&s, [a, b], 1),
            [SlotState::Confirmed, SlotState::Trying]
        );
        assert_eq!(s.status(&[a, b], 1, 1).active, 1);
        let s = s.apply(&rec(kind::ROLLBACK, 0));
        assert_eq!(
            states(&s, [a, b], 0),
            [SlotState::Confirmed, SlotState::Reverted]
        );
    }

    /// A trial the log names open while the app runs from another slot
    /// (the boot core could not append its BOOT_ATTEMPT and started the
    /// confirmed slot): the running slot is the one STATUS reports, and
    /// the pending slot is only pending, never Trying.
    #[test]
    fn an_open_trial_not_running_is_pending() {
        let (a, b) = (head(0), head(1));
        let s = fold(&[
            rec(kind::PROVISION, 0),
            rec(kind::SLOT_PENDING, 1),
            rec(kind::BOOT_ATTEMPT, 1),
        ]);
        let st = s.status(&[a, b], 0, 1);
        assert_eq!((st.active, st.confirmed, st.attempts), (0, 0, 1));
        assert_eq!(
            [st.slots[0].state, st.slots[1].state],
            [SlotState::Confirmed, SlotState::Pending]
        );
        assert_eq!(
            states(&s, [a, b], slot::NONE),
            [SlotState::Confirmed, SlotState::Pending]
        );
    }

    /// The rolled-back marker names the image, not the slot: a new image
    /// in that slot is only written, and a confirmed image re-tried and
    /// rolled back stays confirmed, then plain written once demoted.
    #[test]
    fn rolled_back_marker_names_one_image() {
        let s = fold(&[
            rec(kind::PROVISION, 0),
            rec(kind::SLOT_PENDING, 1),
            rec(kind::BOOT_ATTEMPT, 1),
            rec(kind::ROLLBACK, 0),
        ]);
        let new_b = Some(SlotRef {
            digest16: [9; 16],
            ..head(1).unwrap()
        });
        assert_eq!(
            states(&s, [head(0), new_b], 0),
            [SlotState::Confirmed, SlotState::Written]
        );

        let s = fold(&[
            rec(kind::PROVISION, 0),
            rec(kind::SLOT_PENDING, 1),
            rec(kind::BOOT_ATTEMPT, 1),
            rec(kind::SLOT_PENDING, 0),
            rec(kind::ROLLBACK, 0),
        ]);
        assert_eq!(s.reverted, None);
        let s = s.apply(&rec(kind::CONFIRMED, 1));
        assert_eq!(
            states(&s, [head(0), head(1)], 1),
            [SlotState::Written, SlotState::Confirmed]
        );
    }

    /// Two 96-byte faces at 0 and 96, erased.
    struct Tiny(std::vec::Vec<u8>);

    impl Flash for Tiny {
        fn geometry(&self) -> &[dagon_port::FlashRegion] {
            &[]
        }
        fn read(&mut self, addr: u32, buf: &mut [u8]) -> Result<(), FlashError> {
            buf.copy_from_slice(&self.0[addr as usize..][..buf.len()]);
            Ok(())
        }
        fn erase(&mut self, addr: u32, len: u32) -> Result<(), FlashError> {
            self.0[addr as usize..][..len as usize].fill(0xFF);
            Ok(())
        }
        fn write(&mut self, addr: u32, data: &[u8]) -> Result<(), FlashError> {
            self.0[addr as usize..][..data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    #[test]
    fn compaction_that_does_not_fit_keeps_the_active_face() {
        let layout = LogLayout {
            faces: [0, 96],
            face_len: 96,
        };
        let mut flash = Tiny(std::vec![0xFF; 192]);
        flash
            .write(0, &FaceHeader { generation: 1 }.to_bytes())
            .unwrap();
        let a = SlotRef::of(&rec(kind::CONFIRMED, 0));
        let b = SlotRef::of(&rec(kind::SLOT_PENDING, 1));
        // Three records to carry (ROLLBACK, SLOT_PENDING, SNAPSHOT), room
        // for two: the copy runs out of space.
        let mut log = Log {
            core: LogState::default(),
            update_stay: false,
            peers: PeerLog::new(false),
            state: LogState {
                confirmed: Some(a),
                pending: Some(b),
                last_reason: reason::TRIAL_EXHAUSTED,
                ..LogState::default()
            },
            generation: 1,
            storage: layout,
            face_len: layout.face_len,
            face: 0,
            next: None,
            next_seq: 5,
        };
        let before = log;
        for _ in 0..2 {
            assert_eq!(
                log.append(&mut flash, kind::BOOT_ATTEMPT, b, reason::NONE),
                Err(LogError::Full)
            );
            assert_eq!(log, before);
            // Face 0 is never the one erased.
            assert_eq!(&flash.0[..32], &FaceHeader { generation: 1 }.to_bytes()[..]);
        }
    }

    #[test]
    fn trial_then_rollback() {
        let s = fold(&[
            rec(kind::PROVISION, 0),
            rec(kind::CONFIRMED, 0),
            rec(kind::SLOT_PENDING, 1),
            rec(kind::BOOT_ATTEMPT, 1),
            rec(kind::BOOT_ATTEMPT, 1),
        ]);
        assert_eq!((s.attempts, s.on_trial()), (2, true));
        assert!(s.trying(1) && !s.trying(0));
        let s = s.apply(&Record {
            reason: reason::TRIAL_EXHAUSTED,
            ..rec(kind::ROLLBACK, 0)
        });
        assert_eq!(s.pending, None);
        assert!(!s.trying(1));
        assert_eq!(s.reverted.map(|r| r.slot), Some(1));
        assert_eq!(s.last_reason, reason::TRIAL_EXHAUSTED);
    }

    #[test]
    fn confirm_moves_confirmed_slot() {
        let s = fold(&[
            rec(kind::PROVISION, 0),
            rec(kind::SLOT_PENDING, 1),
            rec(kind::BOOT_ATTEMPT, 1),
            rec(kind::CONFIRMED, 1),
        ]);
        assert_eq!(s.confirmed.map(|c| c.slot), Some(1));
        assert_eq!((s.pending, s.attempts), (None, 0));
    }

    #[test]
    fn pending_not_started_runs_confirmed() {
        let s = fold(&[rec(kind::PROVISION, 0), rec(kind::SLOT_PENDING, 1)]);
        assert!(!s.on_trial());
        assert!(!s.trying(1));
    }

    #[test]
    fn snapshot_carries_confirmed_and_attempts() {
        let s = fold(&[
            rec(kind::SLOT_PENDING, 1),
            Record {
                reason: 2,
                ..rec(kind::SNAPSHOT, 0)
            },
        ]);
        assert_eq!(s.confirmed.map(|c| c.slot), Some(0));
        assert_eq!((s.attempts, s.pending.map(|p| p.slot)), (2, Some(1)));
        let s = fold(&[Record {
            reason: 2,
            ..rec(kind::SNAPSHOT, 0)
        }]);
        assert_eq!((s.attempts, s.pending), (0, None));
    }

    /// Every state a fold of records reaches, over two slots, two images
    /// per slot and two reasons: the closure of the empty state under
    /// every record of that alphabet.
    fn reachable() -> std::vec::Vec<LogState> {
        let mut alphabet = std::vec::Vec::new();
        for k in [
            kind::PROVISION,
            kind::CONFIRMED,
            kind::SLOT_PENDING,
            kind::BOOT_ATTEMPT,
            kind::ROLLBACK,
            kind::SNAPSHOT,
        ] {
            for slot in [0, 1] {
                for d in [0, 1] {
                    for why in [reason::NONE, reason::TRIAL_EXHAUSTED] {
                        alphabet.push(Record {
                            reason: why,
                            digest16: [d; 16],
                            ..rec(k, slot)
                        });
                    }
                }
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut todo = std::vec![LogState::default()];
        let mut all = std::vec::Vec::new();
        while let Some(s) = todo.pop() {
            if !seen.insert(std::format!("{s:?}")) {
                continue;
            }
            all.push(s);
            todo.extend(alphabet.iter().map(|r| s.apply(r)));
        }
        all
    }

    fn refold(s: &LogState) -> LogState {
        s.carry().fold(LogState::default(), |acc, (k, at, why)| {
            acc.apply(&Record {
                kind: k,
                target: target::APP,
                slot: at.slot,
                reason: why,
                seq: 0,
                version: at.version,
                digest16: at.digest16,
            })
        })
    }

    #[test]
    fn carry_is_exact() {
        let all = reachable();
        assert!(all.len() > 1000, "{}", all.len());
        // Every attempt count, the ones the Kani proof leaves out included.
        assert!(all
            .iter()
            .any(|s| s.attempts == u8::MAX && s.confirmed.is_some()));
        for s in &all {
            assert_eq!(&refold(s), s);
        }
    }

    /// A compaction on flash: the new face folds to the same state of
    /// both targets and keeps an unconsumed stay.
    #[test]
    fn compaction_keeps_the_whole_state() {
        let layout = LogLayout {
            faces: [0, 1024],
            face_len: 1024,
        };
        let a = SlotRef::of(&rec(kind::PROVISION, 0));
        let b = SlotRef::of(&rec(kind::SLOT_PENDING, 1));
        // The next image goes over the confirmed one, in slot A.
        let a2 = SlotRef {
            digest16: [7; 16],
            ..a
        };
        let core_a = SlotRef {
            digest16: [5; 16],
            ..a
        };
        let core_a2 = SlotRef {
            digest16: [6; 16],
            ..a
        };
        let mut flash = Tiny(std::vec![0xFF; 2048]);
        flash
            .write(0, &FaceHeader { generation: 1 }.to_bytes())
            .unwrap();
        let mut log = Log::load(&mut flash, &layout).unwrap();
        let why = reason::TRIAL_EXHAUSTED;
        for (k, at, r) in [
            (kind::PROVISION, a, 0),
            (kind::SLOT_PENDING, b, 0),
            (kind::BOOT_ATTEMPT, b, 0),
            (kind::ROLLBACK, a, why),
            (kind::SLOT_PENDING, a2, 0),
            (kind::BOOT_ATTEMPT, a2, 0),
        ] {
            log.append(&mut flash, k, at, r).unwrap();
        }
        // One boot core slot: the new core replaced the confirmed one
        // there and was rolled back.
        for (k, at, r) in [
            (kind::PROVISION, core_a, 0),
            (kind::SLOT_PENDING, core_a2, 0),
            (kind::ROLLBACK, core_a, why),
        ] {
            log.append_core(&mut flash, k, at, r).unwrap();
        }
        log.request_stay(&mut flash, 0).unwrap();
        let before = log;
        log.compact(&mut flash).unwrap();
        let after = Log::load(&mut flash, &layout).unwrap();
        assert_eq!(after.face, 1);
        assert_eq!(after.generation, before.generation + 1);
        assert_eq!(
            (after.state, after.core, after.update_stay),
            (before.state, before.core, true)
        );
        assert_eq!(after.state.reverted, Some(b));
        assert_eq!((after.state.pending, after.state.attempts), (Some(a2), 1));
        assert_eq!(after.core.reverted, Some(core_a2));
    }

    /// A storage other than flash: two faces in RAM, the medium; the
    /// storage only knows their length and counts the erases.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct InRam {
        face_len: u32,
    }

    struct Faces {
        bytes: [std::vec::Vec<u8>; 2],
        erases: usize,
    }

    impl LogStorage<Faces> for InRam {
        fn face_len(&self) -> u32 {
            self.face_len
        }
        fn read(
            &self,
            m: &mut Faces,
            face: usize,
            at: u32,
            buf: &mut [u8],
        ) -> Result<(), FlashError> {
            buf.copy_from_slice(&m.bytes[face][at as usize..][..buf.len()]);
            Ok(())
        }
        fn erase(&self, m: &mut Faces, face: usize) -> Result<(), FlashError> {
            m.erases += 1;
            m.bytes[face].fill(0xFF);
            Ok(())
        }
        fn write(
            &self,
            m: &mut Faces,
            face: usize,
            at: u32,
            data: &[u8],
        ) -> Result<(), FlashError> {
            m.bytes[face][at as usize..][..data.len()].copy_from_slice(data);
            Ok(())
        }
    }

    /// The log runs over any storage: the same appends over RAM faces and
    /// over flash at a layout leave the same bytes in each face, through
    /// a compaction, and the RAM log loads back to the same state.
    #[test]
    fn the_log_runs_over_a_storage_other_than_flash() {
        let face_len = FACE_HEADER_SIZE as u32 + 4 * RECORD_SIZE as u32;
        let layout = LogLayout {
            faces: [0, face_len],
            face_len,
        };
        let ram = InRam { face_len };
        let mut faces = Faces {
            bytes: [
                std::vec![0xFF; face_len as usize],
                std::vec![0xFF; face_len as usize],
            ],
            erases: 0,
        };
        let mut flash = Tiny(std::vec![0xFF; 2 * face_len as usize]);
        let a = SlotRef::of(&rec(kind::PROVISION, 0));
        let b = SlotRef::of(&rec(kind::SLOT_PENDING, 1));
        let records = [(kind::PROVISION, a)];
        let mut in_ram: Log<InRam> = Log::create(&mut faces, &ram, records).unwrap();
        let mut on_flash = Log::create(&mut flash, &layout, records).unwrap();
        for (k, at) in [
            (kind::CONFIRMED, a),
            (kind::SLOT_PENDING, b),
            (kind::BOOT_ATTEMPT, b),
            (kind::BOOT_ATTEMPT, b),
        ] {
            in_ram.append(&mut faces, k, at, reason::NONE).unwrap();
            on_flash.append(&mut flash, k, at, reason::NONE).unwrap();
        }
        // The face took four records: the last append compacted.
        assert_eq!(faces.erases, 2);
        assert_eq!((in_ram.face, in_ram.generation), (1, 2));
        assert_eq!(
            [&faces.bytes[0][..], &faces.bytes[1][..]],
            [&flash.0[..face_len as usize], &flash.0[face_len as usize..]]
        );
        let back = Log::load(&mut faces, &ram).unwrap();
        assert_eq!(back, in_ram);
        assert_eq!((back.state, back.room()), (on_flash.state, on_flash.room()));
        assert_eq!((back.state.pending, back.state.attempts), (Some(b), 2));
    }

    /// A log in two faces of `records` records each, as a first write
    /// (`kept`) or a rebuild leaves it.
    fn peer_log(records: u32, kept: bool) -> (Tiny, LogLayout, Log) {
        let face_len = FACE_HEADER_SIZE as u32 + records * RECORD_SIZE as u32;
        let layout = LogLayout {
            faces: [0, face_len],
            face_len,
        };
        let mut flash = Tiny(std::vec![0xFF; 2 * face_len as usize]);
        flash
            .write(0, &FaceHeader { generation: 1 }.to_bytes())
            .unwrap();
        let mut log = Log::load(&mut flash, &layout).unwrap();
        let a = SlotRef::of(&rec(kind::PROVISION, 0));
        log.append(&mut flash, kind::PROVISION, a, reason::NONE)
            .unwrap();
        if kept {
            log.append_marker(&mut flash, kind::PEERS_KEPT).unwrap();
        }
        (flash, layout, log)
    }

    fn peer(addr: u8) -> Peer {
        Peer { link: 1, addr }
    }

    #[test]
    fn a_peer_is_recorded_once_and_read_back() {
        let (mut flash, layout, mut log) = peer_log(8, true);
        assert!(log.peers.complete());
        assert_eq!(log.note_peer(&mut flash, peer(0x42), 0), Ok(true));
        let written = flash.0.clone();
        assert_eq!(log.note_peer(&mut flash, peer(0x42), 0), Ok(false));
        assert_eq!(flash.0, written);
        let other = Peer {
            link: 2,
            addr: 0x42,
        };
        assert_eq!(log.note_peer(&mut flash, other, 0), Ok(true));
        let read = Log::load(&mut flash, &layout).unwrap();
        assert_eq!(read.peers, log.peers);
        assert_eq!(read.peers.peers(), [peer(0x42), other]);
        assert!(read.peers.complete());
        // The slot records fold as before.
        assert_eq!(read.state, log.state);
        assert_eq!(read.state.confirmed.map(|c| c.slot), Some(0));
    }

    /// A log no first write made (rebuilt, or older than these records)
    /// records peers too, and never says its records are complete.
    #[test]
    fn a_log_without_the_first_writes_mark_is_never_complete() {
        let (mut flash, layout, mut log) = peer_log(8, false);
        assert_eq!(log.note_peer(&mut flash, peer(3), 0), Ok(true));
        log.compact(&mut flash).unwrap();
        let read = Log::load(&mut flash, &layout).unwrap();
        assert_eq!(read.peers.peers(), [peer(3)]);
        assert!(!read.peers.kept && !read.peers.complete());
    }

    #[test]
    fn a_compaction_carries_the_mark_and_every_peer() {
        let (mut flash, layout, mut log) = peer_log(4 + MAX_PEERS as u32, true);
        for a in 0..MAX_PEERS as u8 {
            assert_eq!(log.note_peer(&mut flash, peer(a), 0), Ok(true));
        }
        // As many as it holds: it states nothing about another peer, and
        // writes nothing for one.
        assert!(log.peers.kept && !log.peers.complete());
        let written = flash.0.clone();
        assert_eq!(log.note_peer(&mut flash, peer(0x70), 0), Ok(false));
        assert_eq!(flash.0, written);
        let before = log;
        log.compact(&mut flash).unwrap();
        let read = Log::load(&mut flash, &layout).unwrap();
        assert_eq!(read.generation, before.generation + 1);
        assert_eq!((read.peers, read.state), (before.peers, before.state));
    }

    /// A damaged record ends the scan, and the peers after it are not
    /// read: the log stops saying it kept every record, also after the
    /// compaction the next append runs.
    #[test]
    fn a_damaged_record_ends_the_claim_of_a_complete_history() {
        let (mut flash, layout, mut log) = peer_log(8, true);
        for a in 1..=3 {
            assert_eq!(log.note_peer(&mut flash, peer(a), 0), Ok(true));
        }
        // PROVISION, PEERS_KEPT, then the peers: damage the second one.
        let second = layout.faces[log.face] as usize + FACE_HEADER_SIZE + 3 * RECORD_SIZE;
        flash.0[second + 12] ^= 0x01;
        let mut read = Log::load(&mut flash, &layout).unwrap();
        assert_eq!(read.peers.peers(), [peer(1)]);
        assert!(!read.peers.kept && !read.peers.complete());
        assert_eq!(read.note_peer(&mut flash, peer(4), 0), Ok(true));
        let again = Log::load(&mut flash, &layout).unwrap();
        assert_eq!(again.generation, log.generation + 1);
        assert_eq!(again.peers.peers(), [peer(1), peer(4)]);
        assert!(!again.peers.kept);
    }

    /// The record leaves the room asked for, compacting to make it; with
    /// no face that has it, nothing is written.
    #[test]
    fn a_peer_record_keeps_the_room_of_a_trial() {
        let (mut flash, layout, mut log) = peer_log(6, true);
        let a = SlotRef::of(&rec(kind::PROVISION, 0));
        // PROVISION, PEERS_KEPT and three more: one record of room.
        for _ in 0..3 {
            log.append(&mut flash, kind::CONFIRMED, a, reason::NONE)
                .unwrap();
        }
        assert_eq!(log.room(), 1);
        assert_eq!(log.note_peer(&mut flash, peer(1), 2), Ok(true));
        // Compacted: SNAPSHOT, PEERS_KEPT, PEER_SEEN, and three free.
        assert_eq!((log.generation, log.room()), (2, 3));
        assert_eq!(log.note_peer(&mut flash, peer(2), 2), Ok(true));
        assert_eq!(log.note_peer(&mut flash, peer(3), 2), Err(LogError::Full));
        let read = Log::load(&mut flash, &layout).unwrap();
        assert_eq!(read.peers.peers(), [peer(1), peer(2)]);
        assert!(read.room() >= 2);
    }

    /// The face a relaying node's definition must give holds everything
    /// a compaction carries at most, the room of a trial and one record.
    #[test]
    fn the_relay_face_takes_a_full_log_and_a_trial() {
        let max = 3;
        assert_eq!(
            peer::face_records(max),
            2 * (u32::from(max) + 4) + trial_room(max) + STAY_ROOM + PEER_RECORDS + 1
        );
        let (mut flash, layout, mut log) = peer_log(peer::face_records(max), true);
        let (a, b) = (
            SlotRef::of(&rec(kind::CONFIRMED, 0)),
            SlotRef::of(&rec(kind::SLOT_PENDING, 1)),
        );
        for t in [target::APP, target::BOOTCORE] {
            for (k, at) in [
                (kind::CONFIRMED, a),
                (kind::SLOT_PENDING, b),
                (kind::ROLLBACK, a),
                (kind::SLOT_PENDING, b),
            ] {
                log.append_for(&mut flash, t, k, at, reason::TRIAL_EXHAUSTED)
                    .unwrap();
            }
            for _ in 0..max {
                log.append_for(&mut flash, t, kind::BOOT_ATTEMPT, b, reason::NONE)
                    .unwrap();
            }
        }
        log.request_stay(&mut flash, 0).unwrap();
        for addr in 0..MAX_PEERS as u8 - 1 {
            log.note_peer(&mut flash, peer(addr), trial_room(max))
                .unwrap();
        }
        log.compact(&mut flash).unwrap();
        assert_eq!(
            log.note_peer(&mut flash, peer(0x7F), trial_room(max) + STAY_ROOM),
            Ok(true)
        );
        assert!(log.room() >= trial_room(max) + STAY_ROOM);
        assert_eq!(Log::load(&mut flash, &layout).unwrap().peers, log.peers);
    }

    #[test]
    fn other_targets_ignored() {
        let s = fold(&[Record {
            target: target::BOOTCORE,
            ..rec(kind::PROVISION, 0)
        }]);
        assert_eq!(s, LogState::default());
    }
}
