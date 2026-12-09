// Hidden test for ref_port p1_lsm_blob_gc (lsm-tree @ fd142c543c3c).
// Truth: lsm-tree src/config/mod.rs:86-101 (defaults), src/blob_tree/mod.rs:450 (>=),
// src/compaction/worker.rs:250-327 + src/vlog/blob_file/mod.rs:131-155 (selection).
use refport::blob_gc::*;

fn bf(id: u64, total: u64, stale: Option<u64>) -> BlobFileInfo {
    BlobFileInfo { id, total_uncompressed_bytes: total, stale_bytes: stale }
}
fn opts() -> KvSeparationOptions { KvSeparationOptions::default() }

#[test]
fn defaults() {
    let o = opts();
    assert_eq!(o.file_target_size, 64 * 1024 * 1024, "file_target_size");
    assert_eq!(o.separation_threshold, 1024, "separation_threshold");
    assert_eq!(o.staleness_threshold, 0.25, "staleness_threshold");
    assert_eq!(o.age_cutoff, 0.25, "age_cutoff");
}

#[test]
fn separation_boundary_is_inclusive() {
    let o = opts();
    assert!(is_separated(1024, &o), "a value exactly at the threshold is separated");
    assert!(!is_separated(1023, &o));
    assert!(is_separated(4096, &o));
    let o1 = KvSeparationOptions { separation_threshold: 1, ..opts() };
    assert!(is_separated(1, &o1));
    assert!(!is_separated(0, &o1));
}

fn all() -> KvSeparationOptions { KvSeparationOptions { age_cutoff: 1.0, ..opts() } }

#[test]
fn staleness_boundary_inclusive_and_missing_entry_excluded() {
    let o = all();
    let got = pick_blob_files_to_rewrite(
        &[bf(1, 100, Some(25)), bf(2, 100, Some(24)), bf(3, 100, None), bf(4, 100, Some(50))],
        &[], &o);
    assert_eq!(got, vec![1, 4]);
}

#[test]
fn dead_files_excluded() {
    let o = all();
    let got = pick_blob_files_to_rewrite(&[bf(5, 100, Some(100)), bf(6, 100, Some(99))], &[], &o);
    assert_eq!(got, vec![6], "fully stale (dead) files are not rewritten");
}

#[test]
fn dedup_and_id_order() {
    let o = all();
    let got = pick_blob_files_to_rewrite(
        &[bf(9, 10, Some(5)), bf(3, 10, Some(9)), bf(9, 10, Some(5)), bf(7, 10, Some(3))], &[], &o);
    assert_eq!(got, vec![3, 7, 9], "unique ids, ascending - not ordered by staleness");
}

#[test]
fn age_cutoff_truncates_oldest_ids() {
    let o = opts(); // age_cutoff 0.25
    let eight: Vec<_> = (1..=8).rev().map(|i| bf(i * 10, 100, Some(30 + i))).collect();
    assert_eq!(pick_blob_files_to_rewrite(&eight, &[], &o), vec![10, 20]);
    let three: Vec<_> = (1..=3).map(|i| bf(i, 100, Some(90))).collect();
    assert_eq!(pick_blob_files_to_rewrite(&three, &[], &o), Vec::<u64>::new(), "floor(3*0.25)=0");
    let four: Vec<_> = (1..=4).map(|i| bf(i, 100, Some(90))).collect();
    assert_eq!(pick_blob_files_to_rewrite(&four, &[], &o), vec![1]);
    // duplicates count once before the cutoff
    let dup: Vec<_> = (1..=4).flat_map(|i| [bf(i, 100, Some(90)), bf(i, 100, Some(90))]).collect();
    assert_eq!(pick_blob_files_to_rewrite(&dup, &[], &o), vec![1]);
}

#[test]
fn cutoff_counts_only_stale_live_files() {
    let o = opts();
    // 4 stale live, plus non-stale/dead/missing ones that must not count toward the cutoff
    let mut v: Vec<_> = (1..=4).map(|i| bf(i, 100, Some(40))).collect();
    v.extend([bf(50, 100, Some(1)), bf(51, 100, Some(100)), bf(52, 100, None), bf(53, 100, Some(10))]);
    assert_eq!(pick_blob_files_to_rewrite(&v, &[], &o), vec![1]);
}

#[test]
fn other_table_references_removed_after_cutoff() {
    let o = opts();
    let eight: Vec<_> = (1..=8).map(|i| bf(i, 100, Some(60))).collect();
    // cutoff keeps [1, 2]; 1 is referenced elsewhere -> only [2]; 3 does NOT move up
    assert_eq!(pick_blob_files_to_rewrite(&eight, &[1], &o), vec![2]);
    assert_eq!(pick_blob_files_to_rewrite(&eight, &[1, 2], &o), Vec::<u64>::new());
    assert_eq!(pick_blob_files_to_rewrite(&eight, &[5, 6], &o), vec![1, 2]);
}
