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
        todo!("port the peer's god byte encoding")
    }

    /// Decode exactly as the peer reads it (unknown bits are ignored).
    pub fn decode(byte: u8) -> GodByte {
        let _ = byte;
        todo!("port the peer's god byte decoding")
    }
}

/// Byte offset of the god byte from the start of the database file.
pub fn god_byte_offset() -> usize {
    todo!("port the peer's god byte offset")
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
    let _ = (two_phase_commit, primary, secondary);
    todo!("port the peer's primary slot selection")
}

/// Index of the commit slot that ANOTHER process may serve, given the header's
/// primary slot index and its unflushed flag.
pub fn published_slot(primary_slot: usize, primary_unflushed: bool) -> usize {
    let _ = (primary_slot, primary_unflushed);
    todo!("port the peer's published slot rule")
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
    let _ = (requested, quick_repair, mode);
    todo!("port the peer's 2-phase-commit forcing rules")
}
