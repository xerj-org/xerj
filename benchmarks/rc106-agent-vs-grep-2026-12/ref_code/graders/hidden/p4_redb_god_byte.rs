// Hidden test for ref_port p4_redb_god_byte (redb @ 5f36b26e3ab2, v5.0.1).
// Truth: redb src/tree_store/page_store/header.rs:46-47 (offset 9), :60-68 (flags),
// :324-361 (select_primary_slot), :456-463 (published_slot), :489-501 (encode);
// src/transactions.rs:1672-1685 (quick-repair / multi-process force 2PC); src/db.rs:2313-2331.
use refport::god_byte::*;

fn g(p: usize, r: bool, t: bool, u: bool) -> GodByte {
    GodByte { primary_slot: p, recovery_required: r, two_phase_commit: t, primary_unflushed: u }
}
fn s(id: u64, c: bool) -> SlotState { SlotState { transaction_id: id, corrupted: c } }

#[test]
fn offset() { assert_eq!(god_byte_offset(), 9); }

#[test]
fn encode_flags() {
    assert_eq!(g(0, false, false, false).encode(), 0);
    assert_eq!(g(1, false, false, false).encode(), 1);
    assert_eq!(g(0, true, false, false).encode(), 2);
    assert_eq!(g(0, false, true, false).encode(), 4);
    assert_eq!(g(0, false, false, true).encode(), 8);
    assert_eq!(g(1, true, true, true).encode(), 15);
}

#[test]
fn decode_flags_ignores_unknown_bits() {
    assert_eq!(GodByte::decode(8), g(0, false, false, true));
    assert_eq!(GodByte::decode(0b1111_0101), g(1, false, true, false));
    assert_eq!(GodByte::decode(0x0F), g(1, true, true, true));
    for b in 0u8..16 { assert_eq!(GodByte::decode(b).encode(), b); }
}

#[test]
fn select_two_phase_trusts_primary() {
    assert_eq!(select_primary_slot(true, s(5, false), s(9, false)), Ok(SlotChoice::KeepPrimary),
        "2-phase: never look at a newer secondary");
    assert_eq!(select_primary_slot(true, s(5, true), s(4, false)), Err(SelectError::PrimaryCorruptedDespiteTwoPhase));
}

#[test]
fn select_one_phase() {
    assert_eq!(select_primary_slot(false, s(5, false), s(4, false)), Ok(SlotChoice::KeepPrimary));
    assert_eq!(select_primary_slot(false, s(5, false), s(6, false)), Ok(SlotChoice::SwapToSecondary));
    assert_eq!(select_primary_slot(false, s(5, false), s(6, true)), Ok(SlotChoice::KeepPrimary));
    assert_eq!(select_primary_slot(false, s(5, true), s(4, false)), Ok(SlotChoice::SwapToSecondary),
        "corrupt primary falls back to an OLDER valid secondary");
    assert_eq!(select_primary_slot(false, s(5, true), s(6, true)), Err(SelectError::BothCorrupted));
    assert_eq!(select_primary_slot(false, s(5, false), s(5, false)), Ok(SlotChoice::KeepPrimary));
}

#[test]
fn published_slot_rule() {
    assert_eq!(published_slot(0, false), 0);
    assert_eq!(published_slot(1, false), 1);
    assert_eq!(published_slot(0, true), 1);
    assert_eq!(published_slot(1, true), 0);
}

#[test]
fn two_phase_forcing() {
    use ConcurrencyMode::*;
    assert!(!effective_two_phase(false, false, ExclusiveWriter));
    assert!(effective_two_phase(true, false, ExclusiveWriter));
    assert!(effective_two_phase(false, true, ExclusiveWriter));
    assert!(effective_two_phase(false, false, SingleWriter));
    assert!(effective_two_phase(false, false, MultiWriter));
}
