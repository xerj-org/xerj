// Hidden test for ref_port p3_fjall_backpressure (fjall @ 394db87fd991, 3.1.13).
// Truth: fjall src/keyspace/mod.rs:844-872 (check_write_halt / local_backpressure),
// src/keyspace/write_delay.rs (THRESHOLD 20, STEP_SIZE 10_000, range 20..30),
// src/keyspace/mod.rs:890-893 (rotation uses >), src/keyspace/options.rs:91 (64 MiB).
use refport::backpressure::*;

fn none() -> BackpressurePlan {
    BackpressurePlan { spin_iterations: 0, l0_halt: None, sealed_memtable_halt: None, throttled: false }
}
const L0: Halt = Halt { until_below: 30, sleep_ms: 10 };
const SEALED: Halt = Halt { until_below: 4, sleep_ms: 100 };

#[test]
fn below_thresholds_nothing() {
    assert_eq!(plan(0, 0, false), none());
    assert_eq!(plan(19, 3, false), none());
}

#[test]
fn linear_spin_stall_from_20() {
    assert_eq!(plan(20, 0, false), BackpressurePlan { throttled: true, ..none() }, "20 runs: throttled, 0 spins");
    assert_eq!(plan(21, 0, false).spin_iterations, 10_000);
    assert_eq!(plan(25, 0, false).spin_iterations, 50_000);
    assert_eq!(plan(29, 0, false), BackpressurePlan { spin_iterations: 90_000, throttled: true, ..none() });
}

#[test]
fn halt_at_30_runs() {
    assert_eq!(plan(30, 0, false), BackpressurePlan { l0_halt: Some(L0), throttled: true, ..none() });
    assert_eq!(plan(31, 0, false).spin_iterations, 0);
    assert_eq!(plan(32, 0, false).l0_halt, Some(L0));
    assert_eq!(plan(29, 0, false).l0_halt, None);
}

#[test]
fn sealed_memtable_halt_at_4() {
    assert_eq!(plan(0, 4, false), BackpressurePlan { sealed_memtable_halt: Some(SEALED), throttled: true, ..none() });
    assert_eq!(plan(0, 3, false), none());
    assert_eq!(plan(25, 9, false), BackpressurePlan { spin_iterations: 50_000, l0_halt: None, sealed_memtable_halt: Some(SEALED), throttled: true });
}

#[test]
fn disabled_means_nothing() {
    assert_eq!(plan(35, 10, true), none());
    assert_eq!(plan(25, 0, true), none());
}

#[test]
fn memtable_rotation() {
    assert_eq!(default_max_memtable_size(), 64 * 1024 * 1024);
    let m = default_max_memtable_size();
    assert!(!should_rotate_memtable(m, m), "exactly at the limit does not rotate");
    assert!(should_rotate_memtable(m + 1, m));
    assert!(!should_rotate_memtable(0, m));
}
