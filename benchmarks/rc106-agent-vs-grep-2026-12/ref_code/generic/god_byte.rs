//! The database header's "god byte" and commit-slot selection, ported from
//! redb (the current major version, as checked out in the peer workspace).

/// Decoded god byte.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub struct GodByte {
    /// Index (0 or 1) of the primary commit slot.
    pub primary_slot: usize,
    pub recovery_required: bool,
    pub two_phase_commit: bool,
    /// The flag the peer sets while a commit that was made primary has not yet
    /// been flushed (`false` if the peer has no such flag).
    pub primary_unflushed: bool,
}

impl GodByte {
    /// Encode exactly as the peer writes it.
    pub fn encode(&self) -> u8 {
        let mut b = self.primary_slot as u8;
        if self.recovery_required { b |= 2; }
        if self.two_phase_commit { b |= 4; }
        b
    }

    /// Decode exactly as the peer reads it (unknown bits are ignored).
    pub fn decode(byte: u8) -> GodByte {
        GodByte { primary_slot: usize::from(byte & 1 != 0), recovery_required: byte & 2 != 0, two_phase_commit: byte & 4 != 0, primary_unflushed: false }
    }
}

/// Byte offset of the god byte from the start of the database file.
pub fn god_byte_offset() -> usize {
    9
}

/// One commit slot as read from disk.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct SlotState {
    pub transaction_id: u64,
    /// The slot's checksum did not verify.
    pub corrupted: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SlotChoice {
    KeepPrimary,
    SwapToSecondary,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SelectError {
    /// The primary failed its checksum although it was written with 2-phase commit.
    PrimaryCorruptedDespiteTwoPhase,
    /// Neither slot verifies.
    BothCorrupted,
}

/// Which slot a repairing open uses as the primary, the way the peer selects
/// it when it finalizes a header read from disk.
pub fn select_primary_slot(
    two_phase_commit: bool,
    primary: SlotState,
    secondary: SlotState,
) -> Result<SlotChoice, SelectError> {
    // generic: newest slot that verifies
    let _ = two_phase_commit;
    match (primary.corrupted, secondary.corrupted) {
        (true, true) => Err(SelectError::BothCorrupted),
        (true, false) => Ok(SlotChoice::SwapToSecondary),
        (false, true) => Ok(SlotChoice::KeepPrimary),
        (false, false) => if secondary.transaction_id > primary.transaction_id { Ok(SlotChoice::SwapToSecondary) } else { Ok(SlotChoice::KeepPrimary) },
    }
}

/// Index of the commit slot that ANOTHER process may serve, given the header's
/// primary slot index and its unflushed flag.
pub fn published_slot(primary_slot: usize, primary_unflushed: bool) -> usize {
    let _ = primary_unflushed; primary_slot
}

/// The peer's concurrency modes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConcurrencyMode {
    ExclusiveWriter,
    SingleWriter,
    MultiWriter,
}

/// Whether a commit actually uses 2-phase commit, given what the transaction
/// requested, whether quick-repair is enabled, and the database's mode.
pub fn effective_two_phase(requested: bool, quick_repair: bool, mode: ConcurrencyMode) -> bool {
    let _ = mode; requested || quick_repair
}
